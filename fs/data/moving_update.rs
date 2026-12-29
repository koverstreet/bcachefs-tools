// SPDX-License-Identifier: GPL-2.0

//! A mover's data update: a data update's task (update_task.rs), resumed on
//! the moving context's run queue. The run queue runs only in the mover's
//! waits, so an update's steps run on the mover's thread between its own: a
//! mover can't issue faster than it completes, and its work stays out of
//! everyone else's way. Its write is allocated there too, blocking the mover
//! when the allocator is - backpressure; its write's completion, the IO and
//! the index update, runs where every write's does, as the write point's
//! buckets are put there - and so does the rest of it, once it's written.
//!
//! Writes start in the order the reads were issued: a mover walks keys in
//! order, and data written in order is laid out together: an update's Turn,
//! taken as it's issued, passed once its write has started.
//!
//! An update's IO is in flight in the context from its issue till it's done:
//! counted as a read till its task sees the read done, and as a write once its
//! write starts; in between, its done turn is what flush_all() waits on.

use crate::btree::{bkey::{BkeySC, BkeyV}, iter::{BtreeIter, TransAttempt}};
use crate::util::errno::Errno;
use crate::opts::IoOpts;
use crate::os::kernel::{READ, WRITE};
use crate::bcachefs_ioctl::ScrubCounter;
use crate::errcode::{Errcode, BchError};
use crate::data::moving::{BucketMove, BucketMoves, Moving, MovingIo, MovingRef, MovingShared};
use crate::data::ptrs::{BkeyVPtrs, Ptrs};
use crate::data::scrub_journal::BadRef;
use crate::data::update::{read_err_benign, DataUpdate, DataUpdateOpts,
    DataUpdateType};
use crate::data::update_task::{self, Body, UpdateBody};
use crate::util::task::{requeue, Resume};
use crate::util::turns::Turn;
use crate::data::read::{read_update, Rbio, ReadDone};
use crate::os::bio::Cloned;
use pin_init::stack_try_pin_init;
use core::sync::atomic::Ordering::Relaxed;
use cstruct_macros::in_place;

/// What a read's errors count as. To a scrub, a poisoned extent is lost even if
/// it reads back clean: moving it gives the bad data a new checksum. A failed
/// read's error is the worst it found - an offline device, then a bad checksum,
/// then an IO error - and one that ran out of replicas to bad checksums poisons
/// the extent.
fn read_errors(u: &DataUpdate, read: &ReadDone, saw_error: bool) -> Option<ScrubCounter> {
    use ScrubCounter as C;
    let fs = u.fs();
    let scrub = u.index.opts.type_ == DataUpdateType::scrub;

    match read.ret {
        // nothing was read, and nothing was lost
        Err(e) if read_err_benign(e) => None,
        _ if scrub && BkeySC::from(u.index.k.as_ref()).arm::<Ptrs>().is_some_and(|k| k.poisoned(fs)) =>
            Some(C::extent_previously_lost),
        _ if scrub && read.poisoned.is_some() => Some(C::extent_lost),
        Ok(()) => saw_error.then_some(C::extent_repaired),
        Err(e) => Some(C::of_err(e).unwrap_or(C::extent_lost)),
    }
}

/// The body: reads, counted in the context in @io, its IO there till it's
/// done; then waits for @turn, then writes - nothing, if the read failed -
/// and passes @done. @bucket is the update's ref on the moves off the bucket
/// it's moving data off, until it's done. A journal scrub's update puts what
/// it finds bad to @found. @runq is the context's run queue.
#[in_place(MoveFut)]
async fn run<'h>(mut u: Body<'h>, mut io: MovingIo, turn: Turn<'h>, done: Turn<'h>, bucket: Option<BucketMove>,
                 found: Option<BadRef>, runq: Resume<'h>) {
    let (read, saw_error) = {
        let d = &*u;
        stack_try_pin_init!(let rbio: Rbio<Cloned<'_>> = d.read_rbio());
        match rbio {
            Ok(rbio) => {
                let read = read_update(d.fs(), rbio.erased(), d.index.k.as_ref(), d.index.btree_id,
                                       d.index.opts.read_flags, d.index.opts.read_dev, runq).await;
                (read, rbio.saw_error.load(Relaxed))
            }
            Err(e) => (ReadDone::unretried(Err(e), None), false),
        }
    };
    io.end();
    u.read_done.store(true, Relaxed);

    let turn = turn.wait(runq).await;
    // the write's started on the mover's thread: there, if the turn was ours
    // already and the wait didn't move us - a read's retry ends where it ran
    requeue(runq).await;

    let size = u.index.k.as_ref().k().size;
    let errs = read_errors(&u, &read, saw_error);
    io.start(WRITE, size);
    drop(turn);
    // A device the extent's on is offline: reconcile retrying the move can't
    // read it till that device is back, so it's parked till then. Not an IO
    // error, which a retry may get past, and whose device needn't change.
    let unreadable = u.index.opts.type_ == DataUpdateType::reconcile &&
        read.ret.is_err_and(|e| e.matches(Errcode::no_device_to_read_from));
    let ret = u.write(read, found.as_ref(), runq).await;
    if let Some(c) = errs {
        let write_failed = c == ScrubCounter::extent_repaired && ret.is_err();
        u.index.stats.scrub_found(if write_failed { ScrubCounter::extent_repair_write_failed } else { c }, size.into());
    }
    io.stats().take_from(&u.index.stats);
    io.end();

    if unreadable {
        crate::data::update_index::no_device_to_read_from(&u);
    }

    // EC allocation failed: the write never happened, but the extent still
    // needs erasure coding, so mark it pending for reconcile to retry. Not for
    // the transient failures: nothing retries the pending list on its own, so
    // parking work a retry would have done abandons it
    let ret = match ret {
        Err(e) if e.matches(Errcode::ec_alloc_failed) && !e.matches(Errcode::ec_alloc_failed_transient) =>
            Err(crate::data::update_index::ec_alloc_failed(&u, e)),
        Err(e) if !unreadable => {
            crate::data::update_index::update_failed_unpark(&u);
            Err(e)
        }
        ret => ret,
    };
    // done once exit() has its nocow locks gone, as what waits for those waits
    // for the context's updates to be done
    u.exit(ret);
    drop(done);
    // before the IO's drop wakes the context's waits, which poll the moves
    drop(bucket);
    drop(io);
}

/// A move's update's body, but for what it borrows from its moving context:
/// its turns, issued as it starts, and its run queue.
struct Move {
    io:     MovingIo,
    bucket: Option<BucketMove>,
    found:  Option<BadRef>,
}

impl UpdateBody<MovingRef> for Move {
    type Fut<'h> = MoveFut<'h>;

    // Inlined, so the future - 16K - is made in its box: called, it's made on
    // move_extent()'s stack and copied, and that frame alone is past 16K
    #[inline(always)]
    fn make<'h>(self, m: &'h MovingRef, u: Body<'h>, (): ()) -> MoveFut<'h> {
        let (turn, done) = m.update_issue();
        run(u, self.io, turn, done, self.bucket, self.found, Resume::single_thread_queue(m.runq()))
    }
}

/// Starts moving extent @k, in @moving: its task, which issues the read - or
/// nothing, if there's nothing to read. @mover, if it's issued from the
/// context's own thread, which can wait on what's in flight; a task on its run
/// queue can't.
#[allow(clippy::too_many_arguments)]
pub(crate) fn move_extent(moving: &MovingShared, mover: Option<&Moving<'_>>, t: &TransAttempt<'_>,
                          bucket: Option<&BucketMoves>, iter: &BtreeIter<'_>, k: BkeySC<'_>,
                          io_opts: &IoOpts, data_opts: &DataUpdateOpts, found: Option<BadRef>)
    -> Result<(), BchError>
{
    let btree = iter.btree();

    t.allocate_dropping_locks(|| moving.updates_reserve().map_err(|_| t.fs().err(Errcode::ENOMEM_move_updates_reserve)))
        .map_err(|e| if e.matches(Errno::ENOMEM) { t.fs().err(Errcode::ENOMEM_move_extent) } else { e })?;

    let task = update_task::spawn(t, moving, data_opts.type_, Errcode::ENOMEM_move_extent)?;
    // On error init() has cleaned up, and the task is dropped unstarted
    let u = match task.init(t, Some(iter), mover, moving.write_point(), io_opts, *data_opts, btree, k) {
        Ok(u) => u,
        Err(e) if e.matches(Errcode::data_update_done) => return Ok(()),
        Err(e) => return Err(e),
    };
    let size = BkeySC::from(u.index.k.as_ref()).k.size;
    let io = moving.io_start(READ, size);
    let bucket = bucket.map(BucketMoves::get_pinned);

    u.start(t.fs().tasks(), Move { io, bucket, found });

    moving.stats().keys_moved.fetch_add(1, Relaxed);
    moving.stats().sectors_moved.fetch_add(size.into(), Relaxed);
    Ok(())
}
