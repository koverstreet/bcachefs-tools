// SPDX-License-Identifier: GPL-2.0

//! O_DIRECT writes: direct.c's write half. A dio write is a task, its future
//! owning a Dio - the user's pages, each bvecs' worth of them written by a
//! write op of its own - in a box from a pool of the module's: freed when its
//! task is done, after the dio's ended, when the filesystem may be gone. It
//! writes a bvecs' worth of pages at a time, in order, awaiting each write.
//! An async write's task starts inline, in its caller's context, and goes on
//! in workers, in the caller's address space: its caller goes back to
//! submitting. A sync write's runs in its caller's thread start to finish -
//! leased a CallerQueue, which the caller runs till it's done - so it never
//! switches context. Then it's ended, as a read dio is: the kiocb's
//! completion, or the caller waiting for it.

use crate::btree::{bkey::{pos, spos}, iter::{BtreeIter, BtreeIterFlags}};
use crate::btree_trans;
use crate::c;
use crate::util::errno::Errno;
use crate::alloc::{capacity::{DiskReservation, ReservationFlags}, write_point::WritePointSpecifier};
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::data::durability::BkeyVDurability;
use crate::data::write::{write, WriteData, WriteFor, WriteArgs, Written, WriteFlags as w};
use crate::errcode::{Errcode, BchError};
use crate::format::Btree;
use crate::fs::{Fs, WriteRef};
use crate::os::bio::{BioRange, BioVecs, Bvec, BvecMempool, Holds};
use crate::util::alloc::AllocError;
use crate::util::rcu_pending::RcuPool;
use crate::util::task::{requeue, CallerQueue, Exclusive, Resume, Spawn, TaskPool, TaskSlot};
use crate::os::iov_iter::{HeldIovIter, IovIter};
use crate::os::user_pages::{Callers, Pinned, UserPage};
use crate::os::kernel::{current_id, likely, outline_cold, prefetch, task_io_account_write, unlikely};
use crate::os::module::{Quiesced, ThisModule};
use crate::util::late::{Late, ModuleInit};
use crate::os::workqueue::Queue;
use crate::util::refcount::TryRefcount;
use super::direct::End;
use crate::posix::inode_info::{InodeInfoFlag, QuotaRes};
use crate::vfs::{fdm::FdmEntry, inode::DioStarted};
use crate::os::kiocb::{Kiocb, Taken};
use super::file::InodeFile;
use core::ops::ControlFlow;
use core::pin::Pin;
use cstruct_macros::{args_stored_once, in_place};
use pin_init::{pin_data, pin_init, stack_pin_init};

/// P is what its bvecs have of the user's pages: Pinned, a user-backed iter's,
/// or the caller's. Its task's box's home: made in the box, then its task
/// started on it, which pins its first write's pages in its caller's context.
#[pin_data]
struct Dio<P: UserPage> {
    /* where its next write's written: the kiocb's, moved on as it's done */
    pos:       u64,
    /* its mapping, its page faults disabled on it while it pins the user's
     * pages */
    fdm:       FdmEntry,
    extending: bool,
    sync:      bool,
    flush:     bool,
    quota_res: QuotaRes,
    written:   u64,
    error:     Option<BchError>,

    iter:      HeldIovIter,

    /* the dio count and the page cache blocked: till it's done */
    started:   Option<DioStarted>,

    /* its next write's pages, and the whole blocks of them it writes */
    pages:     BioVecs<Holds<P>>,
    len:       u32,
}

type Pool<P> = TaskPool<Dio<P>, DioWriteFut<'static, P>>;
type Slot<P> = TaskSlot<'static, Dio<P>, DioWriteFut<'static, P>, &'static Pool<P>, Exclusive>;

static DIO_WRITES_PINNED: Late<Pool<Pinned>, ModuleInit> = ::pin_init::zeroed();
static DIO_WRITES_CALLERS: Late<Pool<Callers>, ModuleInit> = ::pin_init::zeroed();
static DIO_WRITE_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

/// The pool a dio write's box comes from, by its pages.
trait DioPool: UserPage {
    fn pool() -> &'static Pool<Self>;
}

impl DioPool for Pinned {
    fn pool() -> &'static Pool<Self> {
        &DIO_WRITES_PINNED
    }
}

impl DioPool for Callers {
    fn pool() -> &'static Pool<Self> {
        &DIO_WRITES_CALLERS
    }
}

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    DIO_WRITES_PINNED.init(m, || RcuPool::rcu(4))?;
    DIO_WRITES_CALLERS.init(m, || RcuPool::rcu(4))?;
    Ok(DIO_WRITE_BVECS.init(m, || BvecMempool::new(4))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    DIO_WRITE_BVECS.exit(q);
    DIO_WRITES_CALLERS.exit(q);
    DIO_WRITES_PINNED.exit(q);
}

fn check_range_allocated(fs: &Fs, inum: SubvolInum, mut offset: u64, size: u64,
                         nr_replicas: u32, compressed: bool) -> bool {
    let trans = btree_trans!(fs);
    let end = offset + size;
    let mut allocated = true;

    let ret = trans.lockrestart_do(|t| {
        let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();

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
    fn sectors(&self) -> u64 {
        u64::from(self.len >> 9)
    }

    fn range(&self) -> BioRange<'_> {
        BioRange::all(&self.pages).take(self.len).erase()
    }

    fn release_pages(&mut self) {
        self.pages.clear();
        self.len = 0;
    }
}

#[inline(never)]
fn dio_write_check_allocated<P: UserPage>(fs: &Fs, dio: &Dio<P>, op: &WriteArgs) -> bool {
    check_range_allocated(fs, dio.fdm.mapping().inode().inum(), op.pos.offset, dio.sectors(),
                          op.opts.data_replicas.into(), op.opts.compression.compresses())
}

/*
 * We're going to return -EIOCBQUEUED, but we haven't finished consuming the
 * iov_iter yet, so we need to stash a copy of the iovec: it might be on the
 * caller's stack, we're not guaranteed that it will live for the duration of
 * the IO:
 */
#[inline(never)]
fn dio_write_copy_iov<P: UserPage>(dio: &mut Dio<P>) -> Result<(), AllocError> {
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

    dio.iter.keep_iovecs()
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

    dio.release_pages();

    if let Err(e) = written.ret {
        inode.ei_flags.set(InodeInfoFlag::EI_INODE_ERROR, true);
        dio.error = Some(e);
    }
}

/// The dio's next write's pages, whole blocks of them: in its caller's
/// context - or a worker, for @end, in its submitter's address space.
async fn dio_write_pin<P: UserPage>(d: &mut Dio<P>, end: Option<&mut End>) -> Result<(), BchError> {
    let mapping = d.fdm.mapping();
    let fs = mapping.inode().fs();

    loop {
        let iter_count = d.iter.get().count();

        let (mut ret, dropped_locks) = {
            let _mm = end.as_deref().and_then(End::use_mm);

            let fdm = fs.fdm_table.set(&d.fdm);

            let ret = P::extract_pages(&mut d.pages, &mut d.iter.get());
            (ret, fdm.dropped_locks())
        };
        d.len = d.pages.iter().map(Bvec::len).sum();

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
            // in a worker, where the last write finished: the shootdown waits
            // on writeback, whose index updates may be behind us there
            if end.is_some() {
                requeue(Resume::queue(Queue::system_dfl())).await;
            }
            d.fdm.mapping().write_invalidate_range(d.pos, d.pos + iter_count as u64 - 1)?;

            if d.len == 0 {
                continue;
            }
        }

        let unaligned = d.len & (fs.block_bytes() as u32 - 1);
        d.len -= unaligned;
        d.iter.get().revert(unaligned as usize);

        if d.len == 0 {
            /*
             * bio_iov_iter_get_pages was only able to get <
             * blocksize worth of pages:
             */
            return Err(Errcode::EFAULT_dio_write_pin_short.into());
        }
        return Ok(());
    }
}

/// The dio's writes, a bvecs' worth of its pages at a time, the first's
/// pinned in its caller's context.
#[args_stored_once]
async fn dio_write_loop<P: UserPage>(d: &mut Dio<P>, write_ref: &WriteRef, end: &mut End) -> Result<(), BchError> {
    let mapping = d.fdm.mapping();
    let inode = mapping.inode();
    let opts = inode.io_opts();
    let op = &mut WriteArgs {
        subvol:      inode.inum().subvol,
        target:      opts.foreground_target,
        // its caller's, not a worker's: every write of the dio to the same one
        write_point: WritePointSpecifier::hashed(current_id()),
        flags:       w::check_enospc,
        req_flags:   c::REQ_SYNC | c::REQ_IDLE,
        ..WriteArgs::new(write_ref, opts)
    };
    if d.flush {
        op.set(w::flush);
    }
    op.bits.set_inode_update(d.extending);

    // if there's more than the first write's pages, an async kiocb's iovec -
    // which may be on its caller's stack - is copied
    dio_write_pin(d, None).await?;
    if unlikely(d.iter.get().count() != 0) && !d.sync {
        dio_write_copy_iov(d)?;
    }

    loop {
        op.pos = pos(inode.inum().inum, d.pos >> 9);
        op.bits.set_nr_replicas(op.opts.data_replicas);

        let sectors = d.sectors();
        inode.quota_reservation_add(&mut d.quota_res, sectors, true)?;

        let mut res = DiskReservation::new(write_ref.clone());
        match res.add(sectors, op.opts.data_replicas.into(), ReservationFlags::empty()) {
            Ok(()) => {
                let nr_replicas = res.nr_replicas.get();
                op.bits.set_nr_replicas(nr_replicas as u8);
            }
            Err(e) => {
                if !dio_write_check_allocated(write_ref, d, op) {
                    return Err(e);
                }
            }
        }

        task_io_account_write(d.len as usize);

        let written = write(op, &mut res, WriteData::Vecs(d.range()), WriteFor::Inode(&inode.ei_devs_need_flush),
                            Resume::queue(Queue::system_dfl()))
            .await;

        dio_write_end(d, &written);

        if likely(d.iter.get().count() == 0) || written.ret.is_err() {
            return Ok(());
        }

        op.req_flags = match d.sync {
            true  => c::REQ_SYNC | c::REQ_IDLE,
            false => 0,
        };
        dio_write_pin(d, Some(&mut *end)).await?;
    }
}

#[in_place(DioWriteFut, Start)]
async fn dio_write_task<'h, P: UserPage>(d: &'h mut Dio<P>, write_ref: WriteRef, mut end: End) {
    if let Err(e) = dio_write_loop(d, &write_ref, &mut end).await {
        d.error = Some(e);
        d.release_pages();
        d.fdm.mapping().inode().quota_reservation_put(&mut d.quota_res);
    }

    end.advance(d.written << 9);
    end.complete(dio_write_done(d));
}

pub fn direct_write<'k>(k: &'k mut Kiocb<'_, InodeFile>, it: &mut IovIter<'_>) -> Result<Taken<'k, usize>, BchError> {
    match it.user_backed() {
        true  => direct_write_of::<Pinned>(k, it),
        false => direct_write_of::<Callers>(k, it),
    }
}

fn direct_write_of<'k, P: DioPool>(k: &'k mut Kiocb<'_, InodeFile>, it: &mut IovIter<'_>)
    -> Result<Taken<'k, usize>, BchError>
{
    let mapping = k.file().mapping();
    let inode = k.inode();
    let fs = inode.fs();

    prefetch(&fs.opts);
    prefetch((&raw const fs.opts).cast::<u8>().wrapping_add(64));
    prefetch(&inode.ei_inode);
    prefetch((&raw const inode.ei_inode).cast::<u8>().wrapping_add(64));

    let Some(write_ref) = fs.writes.tryget() else {
        return Err(Errno::EROFS.into());
    };

    let mut locked = Some(inode.v.lock());

    let ret = 'out: {
        match k.write_checks(it) {
            Ok(0) => break 'out Ok(Taken::Done(0)),
            Err(e) => {
                outline_cold();
                break 'out Err(e.into());
            }
            Ok(_) => {}
        }

        if let Err(e) = k.file().remove_privs().and_then(|()| k.file().update_time()) {
            outline_cold();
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
                outline_cold();
                break 'out Err(e);
            }
        }

        let flush = k.is_dsync() && !fs.opts().journal_flush_disabled.get();
        let nr_vecs = it.bio_pages();

        let mut task = Slot::<P>::exclusive_in::<_, BchError>(P::pool(), pin_init!(Dio::<P> {
            pos:       ki_pos,
            fdm:       FdmEntry::new(mapping),
            extending,
            sync:      false,
            flush,
            quota_res: QuotaRes { sectors: 0 },
            written:   0,
            iter:      unsafe { HeldIovIter::new(it) },
            started:   Some(started),
            error:     None,
            pages:     BioVecs::<Holds<P>>::new_in(DIO_WRITE_BVECS.alloc()),
            len:       0,
        })).expect("a dio write's box: its pool waits for an element");
        let d = Pin::into_inner(task.home());
        d.pages.reserve(nr_vecs.into()).expect("a dio write's bvecs: their pool waits for an element");

        /*
         * We don't currently handle non-iovec iov_iters here - we'll fall
         * back to doing the IO synchronously:
         */
        let sync = k.is_sync() || extending || !(d.iter.is_ubuf() || d.iter.is_iovec() || d.iter.is_bvec());
        d.sync = sync;

        // c->writes, held by the task's future till it's done
        k.take_on(sync, |end| if sync {
            stack_pin_init!(let runq = CallerQueue::init());
            task.start(Spawn::Leased(runq.lend()), fs.tasks(), Start(write_ref, end));
        } else {
            task.start(Spawn::Inline, fs.tasks(), Start(write_ref, end));
        }).transpose()
    };

    drop(locked);
    ret
}
