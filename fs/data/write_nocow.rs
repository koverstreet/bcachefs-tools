// SPDX-License-Identifier: GPL-2.0

//! The write path's in place writes, over extents that allow them: nocow.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_ge, pos, spos, BkeyI, BkeySC};
use crate::btree::commit::CommitJournal;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::c;
use crate::util::errno::Errno;
use crate::data::extents_format::Extent;
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::opts::IoOpts;
use crate::sb::members::DevWriteRefKind;
use crate::journal::flush_wait::Flush;
use crate::data::nocow_locking::{bkey_lock_cas, bkey_trylock_cas, bkey_unlock_cas, NocowKind};
use crate::data::ptrs::{extents_match, Ptrs, PtrsMut};
use crate::data::write::{index_update_wq, write_op_error, WriteState, WriteFor, WriteKeys, WriteArgs,
    Written, WriteFlags as w};
use crate::data::write_replicas::{InFlight, IoRefs, Refs};
use crate::os::{bio::BioRange, kernel::unlikely};
use crate::errcode::{Errcode, BchError};
use crate::alloc::capacity::DiskReservation;
use crate::fs::{Fs, WriteRef};
use crate::init::dev::AtomicDevsMask;
use crate::format::{Btree, DataType, REPLICAS_MAX};
use crate::snapshots::subvolume;
use crate::util::{gather::Gather, rcu::read_lock, task::Resume};
use crate::{btree_trans, fs_inconsistent};
use pin_init::stack_pin_init;
use cstruct_macros::args_stored_once;
use crate::posix::inode;
use core::ops::ControlFlow;

fn extent_is_writeable(fs: &Fs, op: &WriteArgs, k: BkeySC<'_>) -> bool {
    if !k.is::<Extent>() {
        return false;
    }

    let Some(e) = k.arm::<Ptrs>() else { return false };

    if e.ptrs_decoded(fs).any(|p| p.p.crc.is_encoded() || p.p.ec.is_some()) {
        return false;
    }

    let rcu = read_lock();
    if e.ptrs_decoded(fs).any(|p| {
        fs.dev_rcu(p.ptr.dev().into(), &rcu).is_some_and(|ca| ca.zone_is_seq(ca.ptr_bucket(&p.ptr)))
    }) {
        return false;
    }

    let replicas: u32 = e.ptrs_decoded(fs)
        .filter(|p| !p.ptr.cached())
        .map(|p| fs.dev_durability(p.ptr.dev().into(), &rcu))
        .sum();
    replicas >= op.opts.data_replicas.into()
}

fn nocow_write_convert_one_unwritten<'t>(t: &TransAttempt<'t>, iter: &BtreeIter<'t>, op: &WriteArgs,
                                         orig: &BkeyI, k: BkeySC<'_>)
    -> Result<(), BchError>
{
    let fs = t.fs();

    if !extents_match(fs, BkeySC::from(orig), k) {
        /* trace this */
        return Ok(());
    }

    /*
     * If we did a degraded write, bch2_bkey_set_needs_reconcile() will add
     * pointers to MEMBER_INVALID so the extent is accounted as
     * degraded
     */
    let new_buf_u64s = usize::from(k.k.u64s) + 1 + REPLICAS_MAX as usize;
    let mut new = t.bkey_reassemble_room(k, new_buf_u64s * size_of::<u64>())?;

    if let Some(mut ptrs) = new.reborrow().arm::<PtrsMut>() {
        ptrs.ptrs_mut(fs).for_each(|ptr| ptr.set_unwritten(false));
    }

    /*
     * Note that we're not calling bch2_subvol_get_snapshot() in this path -
     * that was done when we kicked off the write, and here it's important
     * that we update the extent that we wrote to - even if a snapshot has
     * since been created. The write is still outstanding, so we're ok
     * w.r.t. snapshot atomicity:
     */
    let mut opts = IoOpts::default();

    t.extent_update_i_size_sectors(iter, (new.k().p.offset << 9).min(op.new_i_size), 0, &mut opts)?;
    new.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_foreground,
                            op.opts.change_cookie)?;
    t.update(iter, new, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE | UpdateTriggerFlags::SET_NEEDS_RECONCILE_DONE)
}

fn nocow_write_convert_unwritten(st: &WriteState<'_>, res: &DiskReservation<WriteRef>, keys: &WriteKeys,
                                 mut flush: Option<&mut Option<Flush<'_>>>)
    -> Result<(), BchError>
{
    let WriteState { fs, op, .. } = *st;

    let ret = {
        let trans = btree_trans!(fs);
        let nr_u64s = keys.u64s();
        let mut done_u64s = 0;

        keys.iter().try_for_each(|orig| {
            done_u64s += usize::from(orig.k().u64s);
            let is_last = done_u64s == nr_u64s;

            let mut iter = BtreeIter::new(&trans, Btree::extents, orig.k().start_pos(),
                                          BtreeIterFlags::INTENT | BtreeIterFlags::TRIM);
            iter.for_each_max(&trans, orig.k().p.into(), |t, iter, k| {
                let flush = flush.as_deref_mut().filter(|_| is_last && bkey_ge(k.k.p, orig.k().p));

                nocow_write_convert_one_unwritten(t, iter, op, orig, k)?;
                t.commit_journal(Some(res), CommitJournal { flush, pin: None }, CommitFlags::NO_ENOSPC)?;
                Ok(ControlFlow::<()>::Continue(()))
            }).map(|_| ())
        })
    };

    if let Err(e) = &ret {
        if !e.matches(Errno::EROFS) {
            let insert = keys.front().expect("keys left by an index update's error");
            write_op_error(st, insert.k().start_offset(), format_args!("btree update error: {e}"));
        }
    }
    ret
}

/*
 * An io_ref per ptr, in order - or None, those taken dropped, if one can't be
 * had. They're carried to the write, never re-derived via c->devs[idx], which
 * dev_remove may have cleared while our io_ref still pins the dev.
 */
fn bkey_get_dev_iorefs(fs: &Fs, k: BkeySC<'_, Ptrs>) -> Option<IoRefs<DevWriteRefKind>> {
    k.ptrs(fs).map(|ptr| fs.dev_get_ioref::<DevWriteRefKind>(ptr.dev().into())).collect()
}

fn inode_get_i_size(t: &TransAttempt<'_>, inode_pos: crate::format::Bpos) -> Result<u64, BchError> {
    let mut iter = BtreeIter::new(t, Btree::inodes, inode_pos, BtreeIterFlags::CACHED);
    let Some(k) = iter.peek_slot(t)?.expect("a slot").arm::<inode::Inodes>() else {
        return Err(t.fs().err(Errcode::ENOENT_inode));
    };

    Ok(match k.typed() {
        inode::InodesTyped::inode_v3(i) => i.v().bi_size.get(),
        _ => inode::unpack(t.fs(), k).bi_size,
    })
}

/// How an in-place write ended.
enum NocowEnd {
    /// The write's data all written, or the write failed
    Last,
    /// At what can't be written in place: the cow write path writes the rest
    Fallback,
}

/// The write's data - @data, and @st, advanced past what's done - written in
/// place, as far as it can be, in @t: each extent submitted to @io, its
/// buckets locked till its end. Once the write needs its extents converted
/// from unwritten, each extent's key also goes on @keys.
fn nocow_write_submit<'s, 'a: 's>(t: &TransAttempt<'_>, st: &mut WriteState<'_>, keys: &mut WriteKeys,
                                  io: &InFlight<'s>, data: &mut BioRange<'a>) -> Result<NocowEnd, BchError>
{
    let WriteState { fs, op, .. } = *st;

    let snapshot = subvolume::lookup_live(t, op.subvol)?.snapshot();

    let mut convert_unwritten = !keys.is_empty() ||
        op.new_i_size > inode_get_i_size(t, spos(0, st.pos.inode, snapshot))?;

    let mut iter = BtreeIter::new(t, Btree::extents, spos(st.pos.inode, st.pos.offset, snapshot),
                                  BtreeIterFlags::SLOTS | BtreeIterFlags::TRIM);
    loop {
        let sectors = u64::from(data.len() >> 9);

        t.relock()?;

        iter.set_pos(spos(st.pos.inode, st.pos.offset, snapshot));
        let Some(k) = iter.peek_slot_max(t, pos(st.pos.inode, st.pos.offset + sectors))? else {
            return Ok(NocowEnd::Fallback);
        };

        /* fall back to normal cow write path? */
        if unlikely(k.k.p.snapshot != snapshot || !extent_is_writeable(fs, op, k)) {
            return Ok(NocowEnd::Fallback);
        }

        /*
         * Extent end may not be block-aligned (e.g. after
         * truncate). Can't split a nocow bio at a non-aligned
         * point — fall back to COW which allocates new blocks.
         */
        if k.k.p.offset < st.pos.offset + sectors &&
           (k.k.p.offset - st.pos.offset) % fs.block_align() != 0 {
            return Ok(NocowEnd::Fallback);
        }

        if keys.reserve(k.k.u64s.into()).is_err() {
            return Ok(NocowEnd::Fallback);
        }

        /* Get iorefs before dropping btree locks: */
        let Some(refs) = bkey_get_dev_iorefs(fs, k.arm::<Ptrs>().expect("a writeable extent")) else {
            return Ok(NocowEnd::Fallback);
        };

        keys.push(k);
        let key = keys.last().expect("the key just pushed");
        let k = BkeySC::from(key);

        // a data update finishing while we wait moves the extent and leaves
        // the old bucket's gen, which ptr_stale() can't see: relock to check
        if !bkey_trylock_cas(fs, k, &refs, NocowKind::Update) {
            t.unlock();
            bkey_lock_cas(fs, Some(t), k, &refs, NocowKind::Update);

            if let Err(e) = t.relock() {
                bkey_unlock_cas(fs, k, &refs, NocowKind::Update);
                keys.pop_back();
                return Err(e);
            }
        }
        t.unlock();

        let mut stale_err = None;
        {
            let rcu = read_lock();
            let ptrs = k.arm::<Ptrs>().expect("a writeable extent");
            for (ptr, ca) in ptrs.ptrs(fs).zip(&refs) {
                let stale = ca.ptr_stale(ptr, &rcu);
                if unlikely(stale != Some(0)) {
                    stale_err = Some(if stale.is_none() {
                        fs_inconsistent!(fs, "pointer to invalid bucket in nocow path on device {}\n  {}",
                                         ptr.dev(), k.to_text(fs));
                        fs.err(Errcode::data_write_invalid_ptr)
                    } else {
                        /* We can retry this: */
                        fs.err(Errcode::transaction_restart)
                    });
                    break;
                }

                if ptr.unwritten() {
                    convert_unwritten = true;
                }
            }
        }
        if let Some(ret) = stale_err {
            bkey_unlock_cas(fs, k, &refs, NocowKind::Update);
            keys.pop_back();

            /* Fall back to COW path: */
            return Err(ret);
        }

        let last = k.k.p.offset >= st.pos.offset + sectors;
        let bytes = match last {
            true  => data.len(),
            false => ((k.k.p.offset - st.pos.offset) as u32) << 9,
        };
        let range = data.take(bytes);
        data.advance(bytes);

        st.pos.offset += u64::from(bytes >> 9);

        io.submit::<DevWriteRefKind, _>(range, key, Refs::Nocow(refs));
        if !convert_unwritten {
            keys.pop_back();
        }

        if last {
            return Ok(NocowEnd::Last);
        }
    }
}

/// The op written in place, with its reservation @res: true - or, where it
/// can't all be, false, for the cow write path to write the rest, from @st.
/// @st's in_caller cleared once it's waited for IO.
#[args_stored_once]
pub(crate) async fn nocow_write(st: &mut WriteState<'_>, res: &mut DiskReservation<WriteRef>, written: &mut Written,
                                data: &mut BioRange<'_>, of: WriteFor<'_>, flush: Option<&mut Option<Flush<'_>>>)
                                -> bool
{
    let WriteState { fs, op, .. } = *st;

    if op.has(w::update) {
        return false;
    }

    /*
     * XXX
     * needs to run out of process context because ei_quota_lock is
     * a mutex
     */
    let at = Resume::queue(index_update_wq(fs, op));
    let mut keys = WriteKeys::new();
    let opf = c::req_op_REQ_OP_WRITE | op.req_flags | if op.has(w::flush) { c::REQ_FUA } else { 0 };
    let unflushed = AtomicDevsMask::ZERO;
    stack_pin_init!(let done = Gather::new());
    let io = InFlight::new(fs, &done, DataType::user, opf, op.ioprio).noting_unflushed(&unflushed);
    let start = st.pos.offset;

    let ret = {
        let trans = btree_trans!(fs);
        trans.lockrestart_do(|t| nocow_write_submit(t, st, &mut keys, &io, data))
    };
    // its transaction gone first: the error's message has one of its own
    let end = ret.unwrap_or_else(|e| {
        if !subvolume::revoked_io(fs, subvolume::SubvolInum { subvol: op.subvol, inum: op.pos.inode }, &e) {
            write_op_error(st, st.pos.offset, format_args!("nocow_write(): btree lookup error: {e}"));
        }
        written.ret = Err(e);
        NocowEnd::Last
    });
    written.sectors += (st.pos.offset - start) as u32;
    let errs = io.wait(at).await;
    if let WriteFor::Inode(devs_need_flush) = of {
        for dev in unflushed.load_values().iter_ones() {
            devs_need_flush.set_aliased(dev, true);
        }
    }
    if written.sectors != 0 {
        st.in_caller = false;
    }

    if unlikely(!errs.is_empty()) {
        written.ret = Err(errs.request_err().unwrap_or_else(|| fs.err(Errcode::data_write_io)));
    } else if unlikely(!keys.is_empty()) {
        // with the write's end, its journal flush
        let flush = flush.filter(|_| matches!(end, NocowEnd::Last));
        if let Err(e) = nocow_write_convert_unwritten(st, res, &keys, flush) {
            written.ret = Err(e);
        }
    }

    matches!(end, NocowEnd::Last)
}
