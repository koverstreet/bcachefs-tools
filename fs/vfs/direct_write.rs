// SPDX-License-Identifier: GPL-2.0

//! O_DIRECT writes: direct.c's write half. A dio write is a task, its home a
//! Dio - the user's pages, each bio of them written by a write op of its
//! own - in one allocation with the task and the bvecs, from a pool of the
//! module's: freed when its task is done, after the dio's ended, when the
//! filesystem may be gone. It writes
//! a bio's worth of pages at a time, in order, awaiting each write: the
//! first in its caller's context, started inline, the rest in a worker, in
//! the caller's address space. Then it's ended, as a read dio is: the
//! kiocb's completion, or the caller waiting for it.

use crate::btree::{bkey::{pos, spos}, iter::{BtreeIter, BtreeIterFlags}};
use crate::btree_trans;
use crate::c;
use crate::alloc::{buckets::ReservationFlags, write_point::WritePointSpecifier};
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::data::durability::BkeyVDurability;
use crate::data::write::{write, WriteBio, WriteFor, WriteOp, Written, WriteFlags as w};
use crate::errcode::{Errcode, BchError};
use crate::format::Btree;
use crate::fs::{Fs, WriteRef};
use crate::posix::inode_opts;
use crate::os::bio::{Bio, BvecMempool, Holds};
use crate::util::mempool::Mempool;
use crate::util::sleep::Sleep;
use crate::util::task::{exclusive_size, DoneWith, MakeTask, Resume, Spawn, TaskSlot, WaitSync};
use crate::os::iov_iter::{HeldIovIter, IovIter};
use crate::os::user_pages::{Callers, Pinned, UserPage};
use crate::os::kernel::{current_id, likely, task_io_account_write, unlikely, Mm};
use crate::os::module::{Quiesced, ThisModule};
use crate::util::late::{Late, ModuleInit};
use crate::os::workqueue::Queue;
use crate::util::refcount::TryRefcount;
use super::direct::{sync_end, End};
use crate::vfs::{fdm::FdmEntry, inode::{DioStarted, InodeInfoFlag, QuotaRes}};
use crate::os::kiocb::Kiocb;
use super::file::InodeFile;
use core::ops::ControlFlow;
use core::pin::Pin;
use core::task::Poll;
use cstruct_macros::in_place;
use pin_init::{pin_data, pin_init};

/// P is what its bio has of the user's pages: Pinned, a user-backed iter's,
/// or the caller's.
#[pin_data]
struct Dio<P: UserPage> {
    /* where its next bio's written: the kiocb's, moved on as it's done */
    pos:       u64,
    /* its mapping, its page faults disabled on it while it pins the user's
     * pages */
    fdm:       FdmEntry,
    mm:        Option<Mm>,
    extending: bool,
    sync:      bool,
    flush:     bool,
    quota_res: QuotaRes,
    written:   u64,
    error:     Option<BchError>,

    iter:      HeldIovIter,

    /* the dio count and the page cache blocked: till it's done */
    started:   Option<DioStarted>,

    #[pin]
    wbio:      Bio<Holds<P>>,
}
crate::has_bio!(Dio<P>, wbio, owns Holds<P> where P: UserPage);

type Pool = &'static Mempool<DioWriteFut<'static, Pinned>>;

static DIO_WRITES: Late<Mempool<DioWriteFut<'static, Pinned>>, ModuleInit> = ::pin_init::zeroed();
static DIO_WRITE_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    let size = exclusive_size::<Dio<Pinned>, DioWriteFut<'static, Pinned>, Pool>()
        .max(exclusive_size::<Dio<Callers>, DioWriteFut<'static, Callers>, Pool>());
    DIO_WRITES.init(m, || Mempool::with_size(4, size))?;
    Ok(DIO_WRITE_BVECS.init(m, || BvecMempool::new(4))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    DIO_WRITE_BVECS.exit(q);
    DIO_WRITES.exit(q);
}

fn check_range_allocated(fs: &Fs, inum: SubvolInum, mut offset: u64, size: u64,
                         nr_replicas: u32, compressed: bool) -> bool {
    let trans = btree_trans!(fs);
    let end = offset + size;
    let mut allocated = true;

    let ret = trans.lockrestart_do(|t| {
        let snapshot = subvolume::get_snapshot(t, inum.subvol as u32)?;

        let mut iter = BtreeIter::new(t, Btree::extents, spos(inum.inum, offset, snapshot),
                                      BtreeIterFlags::SLOTS | BtreeIterFlags::TRIM);
        iter.for_each_max_norestart(t, pos(inum.inum, end), |iter, k| {
            offset = iter.pos().offset;

            let d = k.durability_safe(fs);
            if k.k.p.snapshot != snapshot ||
               nr_replicas > u32::from(d.total) ||
               (!compressed && d.sectors_compressed != 0) {
                allocated = false;
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        })
    });

    ret.is_ok() && allocated
}

impl<P: UserPage> Dio<P> {
    fn bio_sectors(&self) -> u64 {
        u64::from(self.wbio.range().len() >> 9)
    }
}

#[inline(never)]
fn dio_write_check_allocated<P: UserPage>(dio: &Dio<P>, op: &WriteOp) -> bool {
    check_range_allocated(op.fs(), dio.fdm.mapping().inode().inum(), op.pos.offset, dio.bio_sectors(),
                          op.opts.data_replicas.into(), op.opts.compression != 0)
}

/*
 * We're going to return -EIOCBQUEUED, but we haven't finished consuming the
 * iov_iter yet, so we need to stash a copy of the iovec: it might be on the
 * caller's stack, we're not guaranteed that it will live for the duration of
 * the IO:
 */
#[inline(never)]
fn dio_write_copy_iov<P: UserPage>(dio: &mut Dio<P>) -> Result<(), ()> {
    /*
     * iov_iter has a single embedded iovec - nothing to do:
     */
    if dio.iter.is_ubuf() {
        return Ok(());
    }

    // a bvec iter's array is its caller's till the dio's done, as C's bio over
    // it was
    if dio.iter.is_bvec() {
        return Ok(());
    }

    /*
     * We don't currently handle non-iovec iov_iters here - return an error,
     * and we'll fall back to doing the IO synchronously:
     */
    if !dio.iter.is_iovec() {
        return Err(());
    }

    dio.iter.keep_iovecs().map_err(|_| ())
}

/// What the dio wrote, or its error, what it held given back.
fn dio_write_done<P: UserPage>(d: &mut Dio<P>) -> Result<usize, BchError> {
    let ret = d.error.map_or(Ok((d.written << 9) as usize), Err);

    /* inode->i_dio_count is our ref on inode and thus bch_fs */
    drop(d.started.take());
    ret
}

#[inline(always)]
fn dio_write_end<P: UserPage>(dio: &mut Dio<P>, written: &Written) {
    let mapping = dio.fdm.mapping();
    let inode = mapping.inode();

    dio.pos += u64::from(written.sectors) << 9;
    dio.written += u64::from(written.sectors);

    if dio.extending {
        inode.v.size_extend(dio.pos);
    }

    if written.i_sectors_delta != 0 || dio.quota_res.sectors != 0 {
        inode.i_sectors_acct_put(&mut dio.quota_res, written.i_sectors_delta);
    }

    dio.wbio.release();

    if let Err(e) = written.ret {
        inode.ei_flags.set(InodeInfoFlag::EI_INODE_ERROR, true);
        dio.error = Some(e);
    }
}

/// The dio's next bio's worth of pages, whole blocks of them: in its caller's
/// context - or, @in_caller false, a worker, in its caller's address space.
fn dio_write_pin<P: UserPage>(d: &mut Dio<P>, in_caller: bool) -> Result<(), BchError> {
    let mapping = d.fdm.mapping();
    let fs = mapping.inode().fs();

    loop {
        let iter_count = d.iter.get().count();

        let (mut ret, dropped_locks) = {
            let _mm = (!in_caller).then_some(d.mm).flatten().map(|mm| unsafe { mm.use_in_kthread() });

            let fdm = fs.fdm_table.set(&d.fdm);

            let ret = P::extract_pages(&mut d.wbio, &mut d.iter.get());
            (ret, fdm.dropped_locks())
        };

        /*
         * If the fault handler returned an error but also signalled
         * that it dropped & retook ei_pagecache_lock, we just need to
         * re-shoot down the page cache and retry:
         */
        if dropped_locks && ret.is_err() {
            ret = Ok(());
        }
        ret?;

        if unlikely(dropped_locks) {
            d.fdm.mapping().write_invalidate_range(d.pos, d.pos + iter_count as u64 - 1)?;

            if d.wbio.range().is_empty() {
                continue;
            }
        }

        let len = d.wbio.range().len();
        let unaligned = len & (fs.block_bytes() as u32 - 1);
        d.wbio.shrink(len - unaligned);
        d.iter.get().revert(unaligned as usize);

        if d.wbio.range().is_empty() {
            /*
             * bio_iov_iter_get_pages was only able to get <
             * blocksize worth of pages:
             */
            return Err(Errcode::EFAULT_dio_write_pin_short.into());
        }
        return Ok(());
    }
}

/// The dio's writes, a bio's worth of its pages at a time, the first's
/// pinned by its caller.
async fn dio_write_loop<P: UserPage>(d: &mut Dio<P>, write_ref: &WriteRef) -> Result<(), BchError> {
    let mapping = d.fdm.mapping();
    let inode = mapping.inode();
    let fs = inode.fs();
    let opts = inode_opts::get_inode(fs, &inode.inode());
    // its caller's, not a worker's: every bio of the dio to the same one
    let write_point = WritePointSpecifier::hashed(current_id());

    loop {
        let op = &mut WriteOp::new(write_ref.clone(), opts);
        op.target      = op.opts.foreground_target;
        op.write_point = write_point;
        op.bits.set_nr_replicas(op.opts.data_replicas);
        op.subvol      = inode.inum().subvol as u32;
        op.pos         = pos(inode.inum().inum, d.pos >> 9);

        if d.flush {
            op.set(w::flush);
        }
        op.set(w::check_enospc);

        let sectors = d.bio_sectors();
        inode.quota_reservation_add(&mut d.quota_res, sectors, true)?;

        match op.res.add(sectors, op.opts.data_replicas.into(), ReservationFlags::empty()) {
            Ok(()) => {
                let nr_replicas = op.res.nr_replicas.get();
                op.bits.set_nr_replicas(nr_replicas as u8);
            }
            Err(e) => {
                if !dio_write_check_allocated(d, op) {
                    return Err(e);
                }
            }
        }

        task_io_account_write(d.wbio.range().len() as usize);

        let written = write(op, WriteBio::Bio(&mut d.wbio), WriteFor::Inode(&inode.ei_devs_need_flush),
                            Resume::queue(Queue::system_dfl()))
            .await;

        dio_write_end(d, &written);

        if likely(d.iter.get().count() == 0) || written.ret.is_err() {
            return Ok(());
        }

        let opf = match d.sync {
            true  => c::req_op_REQ_OP_WRITE | c::REQ_SYNC | c::REQ_IDLE,
            false => c::req_op_REQ_OP_WRITE,
        };
        d.wbio.clear(opf);
        dio_write_pin(d, false)?;
    }
}

struct DioWrite(End);

impl<P: UserPage> MakeTask<Dio<P>, WriteRef> for DioWrite {
    type Fut<'h> = DioWriteFut<'h, P>;

    fn make<'h>(self, write_ref: &'h WriteRef, dio: Pin<&'h mut Dio<P>>) -> DioWriteFut<'h, P> where Self: 'h {
        dio_write_task(dio, write_ref, self.0)
    }
}

#[in_place(DioWriteFut)]
async fn dio_write_task<'h, P: UserPage>(dio: Pin<&'h mut Dio<P>>, write_ref: &'h WriteRef, mut end: End) {
    let d = dio.get_mut();

    if let Err(e) = dio_write_loop(d, write_ref).await {
        d.error = Some(e);
        d.wbio.release();
        d.fdm.mapping().inode().quota_reservation_put(&mut d.quota_res);
    }

    end.advance(d.written << 9);
    end.complete(dio_write_done(d));
}

pub fn direct_write(k: &mut Kiocb<'_, InodeFile>, it: &mut IovIter<'_>) -> Result<Poll<usize>, BchError> {
    match it.user_backed() {
        true  => direct_write_of::<Pinned>(k, it),
        false => direct_write_of::<Callers>(k, it),
    }
}

fn direct_write_of<P: UserPage>(k: &mut Kiocb<'_, InodeFile>, it: &mut IovIter<'_>)
    -> Result<Poll<usize>, BchError>
{
    let mapping = k.file().mapping();
    let inode = k.inode();
    let fs = inode.fs();

    let Some(write_ref) = fs.writes.tryget() else {
        return Err(c::EROFS.into());
    };

    let mut locked = Some(inode.v.lock());

    let ret = 'out: {
        match k.write_checks(it) {
            Ok(0) => break 'out Ok(Poll::Ready(0)),
            Err(e) => break 'out Err(e.into()),
            Ok(_) => {}
        }

        if let Err(e) = k.file().remove_privs().and_then(|()| k.file().update_time()) {
            break 'out Err(e.into());
        }

        let (ki_pos, count) = (k.pos(), it.count() as u64);
        if unlikely((ki_pos | count) & (fs.block_bytes() - 1) != 0) {
            break 'out Err(fs.err(Errcode::EINVAL_unaligned_io));
        }

        let started = inode.dio_start();

        let extending = ki_pos + count > inode.v.size();
        if !extending {
            locked = None;
        }

        if unlikely(!mapping.is_empty()) {
            if let Err(e) = mapping.write_invalidate_range(ki_pos, ki_pos + count - 1) {
                break 'out Err(e);
            }
        }

        let mut sync = k.is_sync() || extending;
        let flush = k.is_dsync() && fs.opts().journal_flush_disabled.get() == 0;
        let opts = inode_opts::get_inode(fs, &inode.inode());
        let nr_vecs = it.bio_pages();

        let mut dio = match TaskSlot::exclusive_bio_in(&*DIO_WRITES, &DIO_WRITE_BVECS, nr_vecs,
                                                       c::req_op_REQ_OP_WRITE | c::REQ_SYNC | c::REQ_IDLE, |b| {
            pin_init!(Dio::<P> {
                pos:       ki_pos,
                fdm:       FdmEntry::new(mapping),
                mm:        Mm::current(),
                extending,
                sync:      false,
                flush,
                quota_res: QuotaRes { sectors: 0 },
                written:   0,
                iter:      unsafe { HeldIovIter::new(it) },
                started:   Some(started),
                error:     None,
                wbio       <- b.init::<BchError, _>(),
            }? BchError)
        }) {
            Ok(dio) => dio,
            Err(e) => break 'out Err(e),
        };

        // the first bio's pages got here, in the caller: if there's more,
        // an async kiocb's iovec - which may be on its caller's stack - is
        // copied, or the dio is waited for here
        let d = dio.home().get_mut();
        if let Err(e) = dio_write_pin(d, true) {
            d.wbio.release();
            break 'out Err(e);
        }
        if unlikely(d.iter.get().count() != 0) && !sync && dio_write_copy_iov(d).is_err() {
            sync = true;
        }
        d.sync = sync;

        let mut slot = DoneWith::new();
        let (caller, wait) = sync_end(sync, &mut slot);
        let end = unsafe { k.owed(caller) };

        // c->writes, held by the task's box till it's done
        dio.start_held(write_ref, |_| Spawn::Inline, fs.tasks(), DioWrite(end));

        let Some(wait) = wait else {
            break 'out Ok(Poll::Pending);
        };
        let ret = wait.wait_sync(Sleep::UNINTERRUPTIBLE).expect("a dio write's task, ended with what it wrote");
        if let Ok(written) = ret {
            k.advance(written as u64);
        }
        ret.map(Poll::Ready)
    };

    drop(locked);
    ret
}
