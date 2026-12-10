// SPDX-License-Identifier: GPL-2.0

//! The stripe update: a block's extents pointed at a new stripe - an old
//! stripe's, for the blocks the new one carries - as a logged op, resumed
//! after a crash.
//!
//! A block's extents are found by its bucket's backpointers, or for a block on
//! a device that's gone, by those they were re-keyed on when it went
//! ((stripe idx << 8) | block, in stripe_backpointers). Walked a backpointer at
//! a time, committing after each extent: a block's extents won't fit in one
//! transaction.

use crate::alloc::{backpointers::{backpointer_get_key, BackpointerPos}, capacity::{DiskReservation, DiskReserved}};
use crate::btree::bkey::{pos, BkeyI, BkeySC, BkeyV, POS_MIN};
use sum_refinements::Form;
use crate::util::{vstructs::{Unvalidated, Validated}, Join, Printbuf, ToText};
use crate::data_structures::enum_array::{ArrayEnum, EnumArray};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts, TransAttempt,
                         UpdateTriggerFlags, Watermark};
use crate::btree::write_buffer::{WbFlush, WbMaybeFlush};
use crate::data::ec::format::Stripe;
use crate::data::extents_format::{ExtentStripePtr, BKEY_EXTENT_U64s_MAX};
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::posix::{logged_ops_format::LoggedOpStripeUpdate, inode_opts::get_io_opts, logged_ops};
use crate::data::durability::drop_extra_durability;
use crate::data::ec::stripe::{check_block_map, ptr_in_block, Block};
use crate::data::ptrs::{brand, BkeyVPtrs, BkeyVPtrsEdit, ExtentEntry, Ptrs, PtrsMut};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::debug::trace::{events, TraceEvent};
use crate::sb::errors::FsckFlags;
use crate::{message, fs_inconsistent, fsck_err_flags, prt};
use core::mem::size_of;
use core::ops::{ControlFlow, RangeInclusive};
use crate::format::{Bpos, Btree, BkeyType, Backpointer};

/// None for a backpointer that resolves to none, gone or a btree node.
pub(crate) type Extent<'k, 'a> = Option<(&'k BtreeIter<'a>, BkeySC<'k>)>;

fn block_bps(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, block: u32) -> (Btree, RangeInclusive<Bpos>) {
    let ptr = &s.v().block_ptrs()[block as usize];

    // dev_bkey_tryget()'s error scheduling a repair is dropped, as C's
    match fs.dev_bkey_tryget(s.into(), ptr.dev().into()).unwrap_or(None) {
        Some(ca) => (Btree::backpointers, BackpointerPos::bucket_range(&ca, ca.ptr_bucket_pos(ptr))),
        None => {
            let dev = BackpointerPos::ec_removed_dev(s.k.p.offset, block);
            (Btree::stripe_backpointers, pos(dev, 0)..=pos(dev, u64::MAX))
        }
    }
}

/// @f on backpointer @bp_k, one of a block's, and the extent it points to,
/// looked up with @flags; None for the stripe's own.
fn block_bp<'k, 't, R>(t: &'k TransAttempt<'_, 't>, bp_k: BkeySC<'k>, flags: BtreeIterFlags,
                       mut last_flushed: WbFlush<'_>,
                       f: impl for<'a, 'j, 'e> FnOnce(&'j TransAttempt<'a, 't>, BkeySC<'j, Backpointer>, Extent<'e, 'a>)
                              -> Result<R, BchError>)
    -> Result<Option<R>, BchError>
{
    let Some(bp) = bp_k.arm::<Backpointer>().filter(|bp| bp.v().target().btree != Btree::stripes) else {
        return Ok(None);
    };
    // a btree node: not erasure coded, so the caller decides how bad
    if bp.v().level != 0 {
        return f(t, bp, None).map(Some);
    }

    last_flushed.inc();
    let mut iter = BtreeIter::uninit(t.trans());
    let k = backpointer_get_key(t, bp, &mut iter, flags, last_flushed)?;
    f(t, bp, k).map(Some)
}

/// A commit after each, and @res put before each.
pub(crate) fn block_for_each_extent<'t, F>(trans: &'t BtreeTrans<'t>, s: BkeySC<'_, Stripe<Validated>>, block: u32,
                                res: Option<&DiskReserved>, flags: CommitOpts, mut f: F)
    -> Result<(), BchError>
where
    F: for<'a, 'k, 'e> FnMut(&'k TransAttempt<'a, 't>, BkeySC<'k, Backpointer>, Extent<'e, 'a>) -> Result<(), BchError>,
{
    let fs = trans.fs();
    let (btree, range) = block_bps(fs, s, block);
    let mut last_flushed = WbMaybeFlush::new();

    BtreeIter::new(trans, btree, *range.start(), BtreeIterFlags::empty())
        .for_each_max_commit(trans, *range.end(), BtreeIterFlags::empty(), res, flags, |t, _, bp_k| {
            if let Some(res) = res {
                res.put(fs);
            }
            block_bp(t, bp_k, BtreeIterFlags::INTENT, last_flushed.borrow(), &mut f).map(|_| ())
        })
}

/// block_for_each_extent(), an attempt each and no commit: for @f's that
/// unlock, as a move does to issue its read.
pub(crate) fn block_for_each_extent_nocommit<'t, F>(trans: &'t BtreeTrans<'t>, s: BkeySC<'_, Stripe<Validated>>,
                                                    block: u32, mut f: F) -> Result<(), BchError>
where
    F: for<'a, 'k, 'e> FnMut(&'k TransAttempt<'a, 't>, BkeySC<'k, Backpointer>, Extent<'e, 'a>) -> Result<(), BchError>,
{
    let (btree, range) = block_bps(trans.fs(), s, block);
    let mut last_flushed = WbMaybeFlush::new();

    BtreeIter::new(trans, btree, *range.start(), BtreeIterFlags::empty())
        .for_each_max(trans, *range.end(), |t, _, bp_k| {
            block_bp(t, bp_k, BtreeIterFlags::INTENT, last_flushed.borrow(), &mut f).map(|_| ())
        })
}

/// block_for_each_extent(), read only, in attempt @t: until @f breaks.
pub(crate) fn block_for_each_extent_norestart<'t, F>(t: &TransAttempt<'_, 't>, s: BkeySC<'_, Stripe<Validated>>,
                                                     block: u32, mut last_flushed: WbFlush<'_>, mut f: F)
    -> Result<(), BchError>
where
    F: for<'a, 'k, 'e> FnMut(&'k TransAttempt<'a, 't>, BkeySC<'k, Backpointer>, Extent<'e, 'a>)
           -> Result<ControlFlow<()>, BchError>,
{
    let (btree, range) = block_bps(t.fs(), s, block);

    BtreeIter::new(t, btree, *range.start(), BtreeIterFlags::empty())
        .for_each_max_norestart(t, *range.end(), |_, bp_k| {
            Ok(block_bp(t, bp_k, BtreeIterFlags::empty(), last_flushed.reborrow(), &mut f)?
                .unwrap_or(ControlFlow::Continue(())))
        })?;
    Ok(())
}

/// What became of a backpointer to the old block.
#[derive(Clone, Copy, ToText, ArrayEnum)]
#[allow(non_camel_case_types)]
enum BpOutcome {
    bp_to_deleted,
    no_match,
    cached,
    done,
}

/// Of the same stripe, for a new stripe's own blocks.
struct BlockUpdate<'o, 'n> {
    old:   Block<'o>,
    new:   Block<'n>,
    /* backpointers, and their sectors */
    stats: EnumArray<BpOutcome, (u32, u32)>,
}

impl BlockUpdate<'_, '_> {
    fn count(&mut self, o: BpOutcome, bp: BkeySC<'_, Backpointer>) {
        let c = &mut self.stats[o];
        c.0 += 1;
        c.1 += bp.v().bucket_len;
    }
}

/// Its stripe pointer dropped, its pointer moved to the new block with the new
/// stripe's, then the replicas that's made extra dropped, keeping the new one.
fn stripe_update_extent(t: &TransAttempt<'_, '_>, u: &mut BlockUpdate<'_, '_>, bp: BkeySC<'_, Backpointer>,
                        ext: Extent<'_, '_>) -> Result<(), BchError> {
    let fs = t.fs();
    let (old, new) = (u.old.stripe(), u.new.stripe());
    let (old_idx, new_idx) = (old.k.p.offset, new.k.p.offset);
    let (old_block, new_block) = (u.old.ptr(), u.new.ptr());
    let (old_dev, new_dev) = (u32::from(old_block.dev()), u32::from(new_block.dev()));

    if bp.v().level != 0 {
        fs_inconsistent!(fs, "found btree node in erasure coded bucket:\n{}", bp.to_text(fs));
        return fs.throw(Errcode::erasure_coding_found_btree_node);
    }

    let Some((iter, k)) = ext else {
        u.count(BpOutcome::bp_to_deleted, bp);
        fs.event_inc_trace(events::stripe_update_extent_fail, |out| {
            prt!(out, "backpointer race\n{}\n{}", bp.to_text(fs), new.to_text(fs));
        });
        return Ok(());
    };

    let p = k.arm::<Ptrs>().and_then(|kp| kp.has_device_decode(fs, old_dev).map(|d| d.p))
        .filter(|p| ptr_in_block(&old_block, &p.ptr, old.v().sectors.get().into()));
    let Some(p) = p else {
        u.count(BpOutcome::no_match, bp);
        fs.event_inc_trace(events::stripe_update_extent_fail, |out| {
            prt!(out, "block {}: nomatch\n{}\n{}\n{}", u.new.idx(), bp.to_text(fs), k.to_text(fs),
                 new.to_text(fs));
        });
        return Ok(());
    };

    if p.has_ec {
        if p.ec.idx() == new_idx {
            return Ok(());
        }
        // only a carried extent has a stripe pointer to drop
        if p.ec.idx() != old_idx {
            fsck_err_flags!(t, POS_MIN, FsckFlags::CAN_IGNORE, stripe_update_stale_stripe_ptr,
                            "dropping stale stripe pointer (idx {}) while updating extent\n{}",
                            p.ec.idx(), k.to_text(fs))?;
        }
    }

    if p.ptr.cached() != 0 {
        assert!(!p.has_ec, "a cached pointer with a stripe");
        u.count(BpOutcome::cached, bp);
        fs.event_inc_trace(events::stripe_update_extent_fail, |out| {
            prt!(out, "block {}: cached pointer\n{}\n{}", u.new.idx(), k.to_text(fs), new.to_text(fs));
        });
        return Ok(());
    }

    let opts = get_io_opts(t, None, k)?;
    let mut n = t.bkey_reassemble_room(k, BKEY_EXTENT_U64s_MAX * size_of::<u64>())?;
    {
        let mut kp = n.reborrow().arm::<PtrsMut>().expect("a key with pointers, as it had one to the block");

        if p.has_ec {
            // by (idx, block), not idx alone: an extent can have two blocks in
            // one stripe, and dropping the sibling's would leave the moved
            // pointer two stripe entries, which fails validate
            let at = kp.extent_entries_at(fs).find_map(|(at, e)| match e {
                ExtentEntry::stripe_ptr(sp) if sp.idx() == p.ec.idx() && sp.block() == p.ec.block() => Some(at),
                _ => None,
            });
            if let Some(at) = at {
                kp.drop_entry(fs, at);
            }
        }

        if old_dev != new_dev {
            kp.drop_device_noerror(fs, new_dev);
        }

        let ptr = kp.ptrs_mut(fs).find(|ptr| u32::from(ptr.dev()) == old_dev).expect("the pointer to the old block");
        ptr.set_dev(new_block.dev());
        ptr.set_offset(ptr.offset() - old_block.offset() + new_block.offset());
        ptr.set_generation(new_block.generation());

        let at = kp.ptrs_decoded(fs).find(|d| u32::from(d.ptr.dev()) == new_dev).map(|d| d.pos)
            .expect("the pointer just moved");
        let stripe_ptr = ExtentStripePtr::new()
            .with_block(u.new.idx())
            .with_redundancy(new.v().nr_redundant)
            .with_idx(new_idx);
        kp.insert_entry(at, &[stripe_ptr.into_bits()]).expect("room: the copy's made with an extent's");

        brand(kp.reborrow(), |k| {
            let moved = k.where_(fs, |d| u32::from(d.ptr.dev()) == new_dev);
            let others = k.except(fs, moved);
            drop_extra_durability(t, &opts, k, others, true).map(drop)
        })?;
    }

    n.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other, 0)?;
    let traced = <events::stripe_update_extent as TraceEvent>::trace_enabled()
        .then(|| BkeyBuf::from_key(n.as_sc()));
    t.update(iter, n, UpdateTriggerFlags::SET_NEEDS_RECONCILE_DONE)?;

    u.count(BpOutcome::done, bp);
    fs.event_inc_trace(events::stripe_update_extent, |out| if let Some(n) = &traced {
        prt!(out, "{}", BkeySC::from(n).to_text(fs));
    });
    Ok(())
}

fn stripe_update_bucket(trans: &BtreeTrans<'_>, old: Block<'_>, new: Block<'_>, watermark: Watermark)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    let mut u = BlockUpdate { old, new, stats: EnumArray::default() };
    let res = DiskReservation::new(fs);

    block_for_each_extent(trans, old.stripe(), old.idx().into(), Some(&res),
                          CommitOpts::new().watermark(watermark).flags(CommitFlags::NO_CHECK_RW | CommitFlags::NO_ENOSPC),
                          |t, bp, ext| stripe_update_extent(t, &mut u, bp, ext))?;

    fs.event_inc_trace(events::stripe_update_bucket, |out| {
        prt!(out, "Updating block {}\n{}\n", new.idx(), new.stripe().to_text(fs));
        for (o, (nr, sectors)) in u.stats.iter() {
            prt!(out, "{o}:\t{nr} {sectors}\n");
        }
    });
    Ok(())
}

/// logged_op_fail_next=stripe_update stops a reuse after its carried blocks,
/// when the old stripe is empty and recovery may delete it before the op
/// resumes. A running filesystem would reuse the half-built stripe at once,
/// so it stands in for a crash: flush the journal and go read-only.
fn stripe_update_inject_crash(trans: &BtreeTrans<'_>) -> Result<(), BchError> {
    let fs = trans.fs();
    let ret = logged_ops::inject_fail(fs, BkeyType::logged_op_stripe_update);

    if ret.is_err() {
        trans.unlock();
        let _ = fs.journal_flush();

        let mut msg = fs.log().msg();
        // printed once, when we go emergency read-only
        msg.set_suppressed(true);
        write!(msg, "logged_op_fail_next: stripe update stopped after its carried blocks\n");
        fs.emergency_read_only(&mut msg);
    }
    ret
}

/// The first @old_block_map.len() data blocks are carried from @old, the rest
/// @new's own. A map that doesn't fit the two - a damaged op, resumed - is an
/// error.
pub(crate) fn stripe_update_extents<'k>(trans: &BtreeTrans<'_>, old: BkeySC<'k, Stripe<Validated>>,
                                        new: BkeySC<'k, Stripe<Validated>>, old_block_map: &[u8],
                                        watermark: Watermark)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    check_block_map(old_block_map, old, new).or_else(|why| {
        fs.log().err(message!("stripe update: block map {old_block_map:?}: {why}\nold: {}\nnew: {}",
                              old.to_text(fs), new.to_text(fs)));
        fs.throw(Errcode::erasure_coding_stripe_update_err)
    })?;

    trans.write_buffer_flush_sync()?;

    // looked up as each is updated, not held in the frame across the commits
    for (j, b) in new.data_blocks().enumerate() {
        if j != 0 && j == old_block_map.len() {
            stripe_update_inject_crash(trans)?;
        }
        let from = old_block_map.get(j).and_then(|&i| old.data_block(i.into())).unwrap_or(b);
        stripe_update_bucket(trans, from, b, watermark)?;
    }
    Ok(())
}

/// Making a stripe completes space already taken and holds open buckets and
/// writes until it's done: waiting behind the journal's free space throttle
/// would deadlock a full filesystem.
pub(crate) fn create_watermark(w: Watermark) -> Watermark {
    use crate::alloc::foreground::Watermark as W;
    if w as u32 > W::copygc as u32 { w } else { W::copygc }
}

pub fn resume_logged_op(trans: &BtreeTrans<'_>, op_k: &mut BkeyI) -> Result<(), BchError> {
    let fs = trans.fs();
    let op = op_k.arm::<LoggedOpStripeUpdate>().expect("a stripe update op");
    let (old_idx, new_idx) = (op.v.old_idx.get(), op.v.new_idx.get());

    let get = |idx| trans.lockrestart_do(|t| {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::CACHED);
        let k = iter.peek_slot(t)?.expect("a slot always has a key");
        Ok(k.is::<Stripe>().then(|| BkeyBuf::from_key(k)))
    });

    let Some(new) = get(new_idx)? else {
        fs.log().err(message!("logged op stripe update: new stripe {new_idx} missing"));
        return Ok(());
    };

    let mut old_blocks_nr = usize::from(op.v.old_blocks_nr);

    // the old stripe may be the new one, or gone
    let old = match (old_idx != 0 && old_idx != new_idx).then(|| get(old_idx)).transpose()? {
        Some(Some(old)) => old,
        Some(None) => {
            // deleted once empty: the carried blocks' extents are re-keyed
            // already, so each block is updated against itself
            old_blocks_nr = 0;
            BkeyBuf::from_key(BkeySC::from(&new))
        }
        None => BkeyBuf::from_key(BkeySC::from(&new)),
    };

    fn stripe(b: &BkeyBuf) -> BkeySC<'_, Stripe<Validated>> {
        BkeySC::from(b).arm::<Stripe>().expect("a stripe, as read")
    }
    let map = &op.v.old_block_map[..old_blocks_nr.min(op.v.old_block_map.len())];
    stripe_update_extents(trans, stripe(&old), stripe(&new), map, create_watermark(Watermark::normal).into())
}

impl crate::btree::bkey::BkeyOps for LoggedOpStripeUpdate {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, LoggedOpStripeUpdate<Unvalidated>>) {
        let op = k.v();

        prt!(out, "old_idx={}", op.old_idx.get());
        prt!(out, " new_idx={}", op.new_idx.get());
        prt!(out, " old_blocks_nr={}", op.old_blocks_nr);

        let nr = usize::from(op.old_blocks_nr).min(op.old_block_map.len());
        prt!(out, " old_block_map={}", Join(",", op.old_block_map[..nr].iter()));
    }
}
