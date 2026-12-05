// SPDX-License-Identifier: GPL-2.0

//! The write path's in place writes, over extents that allow them: nocow.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_ge, pos, spos, BkeyI, BkeySC};
use crate::btree::commit::CommitJournal;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::c;
use crate::util::errno::Errno;
use crate::data::extents_format::{BKEY_EXTENT_U64s_MAX, Extent};
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::opts::InodeOpts;
use crate::sb::members::DevWriteRefKind;
use crate::journal::flush_wait::Flush;
use crate::data_structures::{dst_room::DstRoomIn, array_vec::ArrayVec};
use crate::data::nocow_locking::{bkey_lock_cas, bkey_unlock_cas, NocowKind};
use crate::data::ptrs::{crc_is_encoded, extents_match, Ptrs, PtrsMut};
use crate::data::write::{index_update_wq, write_op_error, DevWriteRef, WriteState, WriteFor, WriteKeys, WriteArgs,
    Written, WriteFlags as w};
use crate::data::write_replicas::{InFlight, Refs, ReplicaErrs};
use crate::os::{bio::{Bio, BioHead, BioRange}, kernel::unlikely};
use crate::errcode::{Errcode, BchError};
use crate::alloc::capacity::DiskReservation;
use crate::fs::{Dev, Fs, WriteRef};
use crate::format::{Btree, DataType, BKEY_PTRS_MAX, REPLICAS_MAX};
use crate::snapshots::subvolume;
use crate::util::{rcu::read_lock, task::Resume};
use crate::{btree_trans, fs_inconsistent};
use crate::posix::inode;
use core::ops::ControlFlow;

fn extent_is_writeable(fs: &Fs, op: &WriteArgs, k: BkeySC<'_>) -> bool {
    if !k.is::<Extent>() {
        return false;
    }

    let Some(e) = k.arm::<Ptrs>() else { return false };

    if e.ptrs_decoded(fs).any(|p| crc_is_encoded(&p.p.crc) || p.p.has_ec) {
        return false;
    }

    let rcu = read_lock();
    let replicas: u32 = e.ptrs_decoded(fs)
        .filter(|p| p.ptr.cached() == 0)
        .map(|p| fs.dev_durability(p.ptr.dev().into(), &rcu))
        .sum();
    replicas >= op.opts.data_replicas.into()
}

fn nocow_write_convert_one_unwritten<'t>(t: &TransAttempt<'_, 't>, iter: &BtreeIter<'t>, op: &WriteArgs,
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
        ptrs.ptrs_mut(fs).for_each(|ptr| ptr.set_unwritten(0));
    }

    /*
     * Note that we're not calling bch2_subvol_get_snapshot() in this path -
     * that was done when we kicked off the write, and here it's important
     * that we update the extent that we wrote to - even if a snapshot has
     * since been created. The write is still outstanding, so we're ok
     * w.r.t. snapshot atomicity:
     */
    let mut opts = InodeOpts::default();

    t.extent_update_i_size_sectors(iter, (new.k().p.offset << 9).min(op.new_i_size), 0, &mut opts)?;
    new.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_foreground,
                            op.opts.change_cookie)?;
    t.update(iter, new, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE | UpdateTriggerFlags::SET_NEEDS_RECONCILE_DONE)
}

fn nocow_write_convert_unwritten(op: &WriteArgs, res: &DiskReservation<WriteRef>, keys: &WriteKeys,
                                 mut flush: Option<&mut Option<Flush<'_>>>)
    -> Result<(), BchError>
{
    let fs: &Fs = &res.c;

    let ret = {
        let trans = btree_trans!(fs);
        let nr_u64s = keys.u64s();
        let mut done_u64s = 0;

        keys.iter().try_for_each(|orig| {
            done_u64s += usize::from(orig.k().u64s);
            let is_last = done_u64s == nr_u64s;

            let mut iter = BtreeIter::new(&trans, Btree::extents, orig.k().start_pos(),
                                          BtreeIterFlags::INTENT | BtreeIterFlags::TRIM);
            iter.for_each_max(&trans, orig.k().p, |t, iter, k| {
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
            write_op_error(fs, op, None, insert.k().start_offset(), format_args!("btree update error: {e}"));
        }
    }
    ret
}

/*
 * Take an io_ref per ptr, populating @cas (parallel to @ptrs) and
 * returning the number of refs taken on success.  On partial failure,
 * the refs taken so far go with cas[] — never re-derived via
 * c->devs[idx], which dev_remove may have cleared while our io_ref
 * still pins the dev.
 */
fn bkey_get_dev_iorefs(fs: &Fs, k: BkeySC<'_, Ptrs>, cas: &mut [Option<DevWriteRef>]) -> Option<usize> {
    k.ptrs(fs).zip(cas).map(|(ptr, ca)| {
        *ca = Some(fs.dev_get_ioref::<DevWriteRefKind>(ptr.dev().into())?);
        Some(1)
    }).sum()
}

fn inode_get_i_size(t: &TransAttempt<'_, '_>, inode_pos: crate::format::Bpos) -> Result<u64, BchError> {
    let mut iter = BtreeIter::new(t, Btree::inodes, inode_pos, BtreeIterFlags::CACHED);
    let Some(k) = iter.peek_slot(t)?.expect("a slot").arm::<inode::Inodes>() else {
        return Err(t.fs().err(Errcode::ENOENT_inode));
    };

    Ok(match k.typed() {
        inode::InodesTyped::inode_v3(i) => i.v().bi_size.get(),
        _ => inode::unpack(t.fs(), k).bi_size,
    })
}

/// An extent written in place: its part of the op's data, the key it
/// overwrites, and an io ref for each of its pointers, its buckets locked.
struct NocowExtent<'a> {
    data: BioRange<'a>,
    k:    DstRoomIn<BkeyI, [u64; BKEY_EXTENT_U64s_MAX]>,
    cas:  [Option<DevWriteRef>; BKEY_PTRS_MAX as usize],
    nr:   usize,
}

type NocowExtents<'a> = ArrayVec<NocowExtent<'a>, { BKEY_PTRS_MAX as usize }>;

/// How a pass of an in-place write ended.
enum PassEnd {
    /// The write's data all taken, or the write failed
    Last,
    /// Its extents full: another pass goes on from where it stopped
    More,
    /// At what can't be written in place: the cow write path writes the rest
    Fallback,
}

/// The write's data - @data, a position in its bio, and @st, advanced past
/// what's done - written in place, as much as its extents allow, in @t: each
/// extent to write in @extents, its buckets locked. Once @st's
/// convert_unwritten is set, each extent's key also goes on @keys, to convert
/// from unwritten.
fn nocow_write_submit<'a>(t: &TransAttempt<'_, '_>, op: &WriteArgs, st: &mut WriteState, keys: &mut WriteKeys,
                          data: &mut BioRange<'a>, extents: &mut NocowExtents<'a>) -> Result<PassEnd, BchError>
{
    let fs = t.fs();

    let snapshot = subvolume::get_snapshot(t, op.subvol)?;

    let i_size = inode_get_i_size(t, spos(0, st.pos.inode, snapshot))?;

    if op.new_i_size > i_size {
        st.convert_unwritten = true;
    }

    let mut iter = BtreeIter::new(t, Btree::extents, spos(st.pos.inode, st.pos.offset, snapshot),
                                  BtreeIterFlags::SLOTS | BtreeIterFlags::TRIM);
    loop {
        let sectors = u64::from(data.len() >> 9);

        t.relock()?;

        iter.set_pos(spos(st.pos.inode, st.pos.offset, snapshot));
        let Some(k) = iter.peek_slot_max(t, pos(st.pos.inode, st.pos.offset + sectors))? else {
            return Ok(PassEnd::Fallback);
        };

        /* fall back to normal cow write path? */
        if unlikely(k.k.p.snapshot != snapshot || !extent_is_writeable(fs, op, k)) {
            return Ok(PassEnd::Fallback);
        }

        /*
         * Extent end may not be block-aligned (e.g. after
         * truncate). Can't split a nocow bio at a non-aligned
         * point — fall back to COW which allocates new blocks.
         */
        if k.k.p.offset < st.pos.offset + sectors &&
           (k.k.p.offset - st.pos.offset) & (u64::from(fs.block_sectors()) - 1) != 0 {
            return Ok(PassEnd::Fallback);
        }

        if keys.reserve(k.k.u64s.into()).is_err() {
            return Ok(PassEnd::Fallback);
        }

        /* Get iorefs before dropping btree locks: */
        let mut refs = [const { None }; BKEY_PTRS_MAX as usize];
        let Some(nr_cas) = bkey_get_dev_iorefs(fs, k.arm::<Ptrs>().expect("a writeable extent"), &mut refs) else {
            return Ok(PassEnd::Fallback);
        };
        let cas = &refs[..nr_cas];
        let devs: [Option<&Dev>; BKEY_PTRS_MAX as usize] =
            core::array::from_fn(|i| cas.get(i).and_then(Option::as_deref));
        let devs = &devs[..nr_cas];

        /* Unlock before taking nocow locks, doing IO: */
        let mut copy = DstRoomIn::<BkeyI, [u64; BKEY_EXTENT_U64s_MAX]>::default();
        if copy.reassemble(k).is_err() {
            return Ok(PassEnd::Fallback);
        }
        let k = BkeySC::from(&*copy);

        t.unlock();

        bkey_lock_cas(fs, Some(t), k, devs, NocowKind::Update);

        /*
         * This could be handled better: If we're able to trylock the
         * nocow locks with btree locks held we know dirty pointers
         * can't be stale
         */
        {
            let rcu = read_lock();
            let ptrs = k.arm::<Ptrs>().expect("a writeable extent");
            for (ptr, ca) in ptrs.ptrs(fs).zip(devs.iter().flatten()) {
                let stale = ca.ptr_stale(ptr, &rcu);
                if unlikely(stale != Some(0)) {
                    let ret = if stale.is_none() {
                        fs_inconsistent!(fs, "pointer to invalid bucket in nocow path on device {}\n  {}",
                                         ptr.dev(), k.to_text(fs));
                        fs.err(Errcode::data_write_invalid_ptr)
                    } else {
                        /* We can retry this: */
                        fs.err(Errcode::transaction_restart)
                    };

                    bkey_unlock_cas(fs, k, devs, NocowKind::Update);

                    /* Fall back to COW path: */
                    return Err(ret);
                }

                if ptr.unwritten() != 0 {
                    st.convert_unwritten = true;
                }
            }
        }

        let last = k.k.p.offset >= st.pos.offset + sectors;
        let bytes = match last {
            true  => data.len(),
            false => ((k.k.p.offset - st.pos.offset) as u32) << 9,
        };
        let range = data.take(bytes);
        data.advance(bytes);

        st.pos.offset += u64::from(bytes >> 9);

        if st.convert_unwritten {
            keys.push_key(&copy);
        }

        extents.push(NocowExtent { data: range, k: copy, cas: refs, nr: nr_cas });

        if last {
            return Ok(PassEnd::Last);
        }
        if extents.is_full() {
            return Ok(PassEnd::More);
        }
    }
}

/// A pass of the op's in-place write, as a batch is of a cow write's: its
/// extents, from @data, a position in its bio, @src its head, written - the
/// keys to convert from unwritten on @keys, its sectors and any error on @written.
/// What waiting it does is resumed @at.
#[allow(clippy::too_many_arguments)]
async fn nocow_write_pass<'a>(fs: &Fs, op: &WriteArgs, st: &mut WriteState, keys: &mut WriteKeys,
                              written: &mut Written, src: &mut BioHead, data: &mut BioRange<'a>, at: Resume<'_>)
    -> (PassEnd, ReplicaErrs)
{
    let mut extents = NocowExtents::new();
    let ret = {
        let trans = btree_trans!(fs);
        trans.lockrestart_do(|t| nocow_write_submit(t, op, st, keys, data, &mut extents))
    };
    // its transaction gone first: the error's message has one of its own
    let end = ret.unwrap_or_else(|e| {
        write_op_error(fs, op, None, st.pos.offset, format_args!("nocow_write_pass(): btree lookup error: {e}"));
        written.ret = Err(e);
        PassEnd::Last
    });
    written.sectors += extents.iter().map(|e| e.data.len() >> 9).sum::<u32>();

    /* what was taken before an error is written still: its buckets are locked */
    let mut opf = src.opf() | c::req_op_REQ_OP_WRITE;
    if op.has(w::flush) {
        opf |= c::REQ_FUA;
    }
    let mut io = InFlight::new(fs);
    for e in extents.iter_mut() {
        let refs = Refs::Nocow(&mut e.cas[..e.nr]);
        io.submit::<DevWriteRefKind>(&mut *src, e.data, opf, DataType::user, &e.k, refs, at).await;
    }
    (end, io.wait(at).await)
}

/// The op written in place, a pass at a time, with its reservation @res:
/// true - or, where it can't be, false, for the cow write path to write the
/// rest, from @st. @st's in_caller cleared once it's waited for IO.
pub(crate) async fn nocow_write(op: &WriteArgs, res: &mut DiskReservation<WriteRef>, st: &mut WriteState,
                                written: &mut Written, wbio: &mut Bio, of: WriteFor<'_>,
                                mut flush: Option<&mut Option<Flush<'_>>>) -> bool
{
    let fs: &Fs = &res.c;

    if op.has(w::update) {
        return false;
    }

    let mut io_error = false;
    loop {
        /*
         * XXX
         * needs to run out of process context because ei_quota_lock is
         * a mutex
         */
        let at = Resume::queue(index_update_wq(fs, op));
        let mut keys = WriteKeys::new();
        let (end, errs, pos) = {
            let (src, mut data) = wbio.split();
            let (end, errs) = nocow_write_pass(fs, op, st, &mut keys, written, src, &mut data, at).await;
            (end, errs, data.pos())
        };
        wbio.set_iter(pos);
        errs.mark_unflushed(of);
        io_error |= errs.failed().next().is_some();
        if written.sectors != 0 {
            st.in_caller = false;
        }

        // a replica of this pass or one before failed: the write did
        if unlikely(io_error) {
            written.ret = Err(fs.err(Errcode::data_write_io));
        } else if unlikely(st.convert_unwritten) {
            // with the write's last pass, its journal flush
            let flush = flush.as_deref_mut().filter(|_| matches!(end, PassEnd::Last));
            if let Err(e) = nocow_write_convert_unwritten(op, res, &keys, flush) {
                written.ret = Err(e);
            }
        }

        match end {
            PassEnd::Last     => return true,
            PassEnd::More     => {}
            PassEnd::Fallback => return false,
        }
    }
}
