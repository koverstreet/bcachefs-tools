// SPDX-License-Identifier: GPL-2.0

//! A moving context: what a mover's moves are issued and counted in - the
//! walks that issue them are move_data.rs. A move is asynchronous: move_extent()
//! returns once the read is issued, and the rest runs in the update's task
//! (moving_update.rs) on the context's run queue. The run queue runs only in
//! the context's waits, so all of a mover's updates run on its own thread,
//! between its own steps. The waits sleep on the run queue's EventCount,
//! woken by a task becoming ready and by every completion counted in the
//! context.
//!
//! The context's updates are a fifo, in the order they were issued: an
//! update's seq is its index there. It's what orders their writes - each
//! starts once every update issued before it has started its - and what
//! IoMark is: an update's seq, done once everything issued before it is. The
//! mover's thread's alone, issuing and finishing, so not locked.
//!
//! The context is pinned - its IO holds refs on it - and owns its
//! transaction, trans(), which ratelimit(), flush_all() and move_extent()
//! unlock: keys borrowed from it are stale after, as after any unlock.
//! MovingCtxt owns one; moving through it is Moving's, a borrow of one. IO
//! that outlives the borrow, counted in the context, is a MovingIo.

#![allow(non_camel_case_types)]

use crate::btree::bkey::BkeySC;
use sum_refinements::Form;
use crate::btree::iter::{BtreeIter, BtreeTrans};
use crate::btree::trans::{__bch2_trans_get, TransGuard};
use crate::alloc::write_point::WritePointSpecifier;
use crate::bcachefs_ioctl::IoctlDataEventRet;
use crate::btree::bbpos::Bbpos;
use crate::data::{ptrs::BtreePtrs, update::DataUpdateIndex};
use crate::errcode::{Errcode, BchError};
use crate::format::{Bpos, DataType};
use crate::fs::{Fs, FsFlag};
use crate::util::projections::Volatile;
use crate::util::alloc::AllocError;
use crate::util::backref::BackRef;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::os::kthread::{self, Daemon};
use crate::util::task::{waiter, RunQueue, WaitSync};
use crate::util::sleep::Sleep;
use crate::data_structures::fifo::FifoRead;
use crate::types::Fifo;
use crate::util::gather::{Gather, GatherRef};
use core::cell::{Cell, RefCell, RefMut};
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicI32, AtomicI64, AtomicPtr};
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use cstruct_macros::{MaybeZeroable, TypeInfo};
use nestify::nest;
use pin_init::{pin_data, pin_init};

nest! {
    /// What moves count into - whoever issues them, and their completions,
    /// on any thread - and what a data job's progress reads as it goes.
    /// Shared throughout, so every field is a Volatile, written one writer at
    /// a time, or an atomic, by many.
    #[derive(Default, MaybeZeroable, TypeInfo)]*
    #[repr(C)]*
    pub struct MoveStats {
        pub ret: Volatile<IoctlDataEventRet>,

        /* Where the walk is: data_type and pos, or for phys, dev and offset */
        pub at: pub struct MoveStatsAt {
            pub data_type: Volatile<DataType>,
            pub pos: Volatile<Bbpos>,
            pub dev: Volatile<u32>,
            pub offset: Volatile<u64>,
        },

        pub keys_moved: AtomicI64,
        pub keys_raced: AtomicI64,
        pub sectors_seen: AtomicI64,
        pub sectors_moved: AtomicI64,
        pub sectors_raced: AtomicI64,
        pub sectors_error_corrected: AtomicI64,
        pub sectors_error_uncorrected: AtomicI64,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, MaybeZeroable)]
pub struct MoveBucketKey {
    pub bucket: Bpos,
    pub generation: u32,
}

impl MoveStats {
    /// Zeroed - field by field, as a data job's progress may be read
    /// meanwhile.
    pub fn reset(&self) {
        self.ret.set(IoctlDataEventRet(0));
        self.at.data_type.set(DataType::user);
        self.at.pos.set(Bbpos::default());
        self.at.dev.set(0);
        self.at.offset.set(0);

        for n in [&self.keys_moved, &self.keys_raced, &self.sectors_seen, &self.sectors_moved,
                  &self.sectors_raced, &self.sectors_error_corrected, &self.sectors_error_uncorrected] {
            n.store(0, Relaxed);
        }
    }

    /// @s's counts added in: a task's, as it's done.
    pub fn add(&self, s: &MoveStats) {
        for (n, v) in [(&self.keys_moved, &s.keys_moved), (&self.keys_raced, &s.keys_raced),
                       (&self.sectors_seen, &s.sectors_seen), (&self.sectors_moved, &s.sectors_moved),
                       (&self.sectors_raced, &s.sectors_raced),
                       (&self.sectors_error_corrected, &s.sectors_error_corrected),
                       (&self.sectors_error_uncorrected, &s.sectors_error_uncorrected)] {
            n.fetch_add(v.load(Relaxed), Relaxed);
        }
    }

    pub fn sectors_seen(&self) -> u64 {
        self.sectors_seen.load(Relaxed) as u64
    }

    pub fn add_sectors_seen(&self, sectors: u64) {
        self.sectors_seen.fetch_add(sectors as i64, Relaxed);
    }

    pub fn sectors_moved(&self) -> u64 {
        self.sectors_moved.load(Relaxed) as u64
    }

    /// Where whoever's moving through it is, for a data job's progress.
    pub fn set_pos(&self, pos: Bbpos) {
        self.at.pos.set(pos);
    }

    /// A walk's progress: at @iter's key, @sectors more seen.
    pub fn walked(&self, iter: &BtreeIter<'_>, sectors: u64) {
        self.set_pos(Bbpos { btree: iter.btree(), pos: iter.pos() });
        self.add_sectors_seen(sectors);
    }
}

/// @k's sectors, for a walk's progress: an extent's size, a btree node
/// pointer's node's.
pub fn key_sectors(fs: &Fs, k: BkeySC<'_>) -> u64 {
    if k.is::<BtreePtrs>() { fs.btree_sectors().into() } else { k.k.size.into() }
}

/// A point in a context's IO: io_done() says whether everything issued
/// before it has completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoMark(u64);

/// A data update in flight in its context, in the context's updates fifo.
#[derive(Default)]
pub struct InFlightUpdate {
    /// What holds its turn to write, till every update issued before it has
    /// started its write
    turn:    Option<GatherRef<'static, (), waiter::Async>>,
    started: bool,
    done:    bool,
}

/*
 * Tracks in-flight data movement IO for ratelimiting.
 *
 * Four atomic counters track sectors and IOs in flight:
 *  - read_sectors/read_ios: extent read submit -> its task taking the
 *    completed read
 *  - write_sectors/write_ios: then -> write completion
 *
 * Moving::ratelimit() blocks the caller until all counters are below
 * c->opts.move_bytes_in_flight / move_ios_in_flight.
 *
 * Moves (Moving::move_extent()) and stripe repairs (ec/repair.rs)
 * both account through these counters.
 *
 * Lifetime: every in-flight IO holds a ref on in_flight.
 * Moving::flush_all() waits for the counters to drain, and MovingCtxt's
 * drop asserts they have, then waits in_flight's refs out.
 */
#[pin_data]
pub struct MovingContext {
    trans:          TransGuard<'static>,
    wp:             WritePointSpecifier,
    wait_on_copygc: bool,
    /* What it runs out of, whose stop its ratelimit() sees: a &'a Daemon */
    daemon:         Option<NonNull<Daemon>>,

    #[pin]
    shared:         MovingShared,
    /*
     * Its data updates in flight, in the order they were issued, by seq - an
     * update's index in it - and the first whose write hasn't started. The
     * mover's thread's alone.
     */
    updates:        RefCell<Fifo<InFlightUpdate, u64>>,
    write_next:     Cell<u64>,
}

#[pin_data]
struct MovingShared {
    /* A ref each for what's in flight - MovingIo's - which drop waits out */
    #[pin]
    in_flight:      Gather<(), waiter::Sync>,

    io:             IoCounts,

    /*
     * Its updates' tasks, run in its waits - data/moving_update.rs - whose
     * EventCount every completion wakes: Moving::wake()
     */
    runq:           MaybeRcuAlloc<RunQueue>,
    stats:          AtomicPtr<MoveStats>,
}

/* In flight: what ratelimit() throttles on, and flush_all() waits out */
#[derive(Default)]
pub struct IoCounts {
    pub read_sectors:  AtomicI32,
    pub write_sectors: AtomicI32,
    pub read_ios:      AtomicI32,
    pub write_ios:     AtomicI32,
}

/// Freed - once what's in flight is done - when it's dropped.
pub struct MovingCtxt<'a> {
    ctxt: MaybeRcuAlloc<MovingContext>,
    life: PhantomData<(&'a Fs, &'a MoveStats, &'a Daemon)>,
}

#[repr(transparent)]
pub struct Moving<'a>(MovingContext, PhantomData<(&'a Fs, &'a MoveStats, &'a Daemon)>);

/// A read or a write in flight: counted in the context's read or write
/// counts, which ratelimit() throttles on and flush_all() waits out, with a
/// ref on the context's in_flight, which its teardown waits for. Dropping it
/// ends the IO: it gives the counts back, wakes the context's waiters, and
/// puts the ref.
#[must_use = "the IO is done as soon as it's dropped"]
pub struct MovingIo {
    ctxt:    BackRef<MovingShared>,
    write:   bool,
    sectors: u32,
    /// Dropped last: once it's put, the context may be gone
    _ref:    GatherRef<'static, (), waiter::Sync>,
}

/// A bucket's moves, as copygc evacuates it: each holds a ref till its update's
/// done, and copygc doesn't pick the bucket again till they're all put.
pub(crate) type BucketMoves = Gather<(), waiter::Sync>;

/// A move's ref on its bucket's BucketMoves.
pub(crate) type BucketMove = GatherRef<'static, (), waiter::Sync>;

fn io_counts(io: &IoCounts, write: bool) -> (&AtomicI32, &AtomicI32) {
    if write { (&io.write_sectors, &io.write_ios) } else { (&io.read_sectors, &io.read_ios) }
}

impl MovingIo {
    /// What the context it's in flight in counts into.
    pub fn stats(&self) -> &MoveStats {
        self.ctxt.stats()
    }
}

impl Drop for MovingIo {
    fn drop(&mut self) {
        let (sectors, ios) = io_counts(&self.ctxt.io, self.write);
        sectors.fetch_sub(self.sectors as i32, Relaxed);
        ios.fetch_sub(1, Relaxed);
        self.ctxt.wake();
    }
}

impl MovingShared {
    fn stats(&self) -> &MoveStats {
        unsafe { &*self.stats.load(Acquire) }
    }

    fn wake(&self) {
        self.runq.as_pin().events().wake()
    }
}

impl<'a> MovingCtxt<'a> {
    /// Moves counted into @stats, written to @wp, run out of @daemon - its
    /// stop stops them; with @wait_on_copygc, ratelimit() waits while copygc
    /// runs.
    pub fn new(fs: &'a Fs, stats: &'a MoveStats, wp: WritePointSpecifier, wait_on_copygc: bool,
               daemon: Option<&'a Daemon>)
        -> Result<MovingCtxt<'a>, BchError>
    {
        let runq = MaybeRcuAlloc::new(RunQueue::init())?;
        let init = pin_init!(MovingContext {
            trans:          unsafe { TransGuard::from_raw(__bch2_trans_get(fs, crate::trans_fn_idx!())) },
            wp,
            wait_on_copygc,
            daemon:         daemon.map(NonNull::from),
            shared <- pin_init!(MovingShared {
                in_flight <- Gather::new(),
                io:         Default::default(),
                runq,
                stats:      AtomicPtr::new(core::ptr::from_ref(stats).cast_mut()),
            }),
            updates:        RefCell::new(Fifo::new()),
            write_next:     Cell::new(0),
        }? BchError);
        Ok(MovingCtxt { ctxt: MaybeRcuAlloc::new(init)?, life: PhantomData })
    }
}

impl<'a> core::ops::Deref for MovingCtxt<'a> {
    type Target = Moving<'a>;

    fn deref(&self) -> &Moving<'a> {
        // SAFETY: ours, live and pinned until we're dropped
        unsafe { &*core::ptr::from_ref::<MovingContext>(&self.ctxt).cast() }
    }
}

impl<'a> Moving<'a> {
    /// Moving through @ctxt, for as long as it's borrowed: its filesystem
    /// and stats outlive it.
    pub(crate) fn of(ctxt: &'a MovingContext) -> &'a Self {
        // repr(transparent) over it
        unsafe { &*core::ptr::from_ref(ctxt).cast() }
    }

    /// For a data update's BackRef to the context it's in flight in.
    pub(crate) fn context(&self) -> &MovingContext {
        &self.0
    }

    /// A read or write of @sectors, in flight in this context until the
    /// MovingIo's dropped.
    pub fn io_start(&self, write: bool, sectors: u32) -> MovingIo {
        let (s, ios) = io_counts(self.io(), write);
        s.fetch_add(sectors as i32, Relaxed);
        ios.fetch_add(1, Relaxed);
        let shared = &self.0.shared;
        // its ref keeps the context
        MovingIo { ctxt: unsafe { BackRef::new(shared) }, write, sectors, _ref: shared.in_flight.get_pinned() }
    }

    pub fn trans(&self) -> &TransGuard<'a> {
        &self.0.trans
    }

    /// Count moves from here on into @stats.
    pub fn set_stats(&self, stats: &'a MoveStats) {
        self.0.shared.stats.store(core::ptr::from_ref(stats).cast_mut(), Release)
    }

    pub fn stats(&self) -> &MoveStats {
        self.0.shared.stats()
    }

    /// The daemon it runs out of, if it does.
    pub fn daemon(&self) -> Option<&'a Daemon> {
        // SAFETY: from a &'a Daemon
        self.0.daemon.map(|d| unsafe { d.as_ref() })
    }

    pub(crate) fn io(&self) -> &IoCounts {
        &self.0.shared.io
    }

    pub(crate) fn write_point(&self) -> WritePointSpecifier {
        self.0.wp
    }

    fn updates(&self) -> RefMut<'_, Fifo<InFlightUpdate, u64>> {
        self.0.updates.borrow_mut()
    }

    /// Room for one more update, for update_issue().
    pub(crate) fn updates_reserve(&self) -> Result<(), AllocError> {
        self.updates().reserve(1)
    }

    /// An update issued: its seq. @turn holds its turn to write till every
    /// update issued before it has started its write.
    pub(crate) fn update_issue(&self, turn: GatherRef<'static, (), waiter::Async>) -> u64 {
        let w = self.0.write_next.get();
        let mut f = self.updates();
        let seq = f.back_idx();
        let turn = if seq == w {
            turn.put(());
            None
        } else {
            Some(turn)
        };
        if f.push_back(InFlightUpdate { turn, ..Default::default() }).is_err() {
            unreachable!("an update issued without updates_reserve()");
        }
        seq
    }

    /// Update @seq's write starting - or, at exit, never to: the next update's
    /// turn, if every update before it has started.
    pub(crate) fn update_write_start(&self, seq: u64) {
        let mut w = self.0.write_next.get();
        let mut f = self.updates();
        f.get_mut(seq).expect("an update not in flight").started = true;
        while f.get(w).is_some_and(|u| u.started) {
            w += 1;
        }
        if let Some(turn) = f.get_mut(w).and_then(|u| u.turn.take()) {
            turn.put(());
        }
        self.0.write_next.set(w);
    }

    /// Update @seq done: off the fifo, once everything issued before it is.
    pub(crate) fn update_done(&self, seq: u64) {
        self.update_write_start(seq);
        let mut f = self.updates();
        f.get_mut(seq).expect("an update not in flight").done = true;
        while f.peek_front().is_some_and(|u| u.done) {
            f.pop_front();
        }
    }

    /// No update in flight.
    pub(crate) fn updates_idle(&self) -> bool {
        self.updates().is_empty()
    }

    pub(crate) fn wake(&self) {
        self.0.shared.wake()
    }

    /// Wait until fewer than the filesystem's limits are in flight - and, if
    /// it waits on copygc, until copygc isn't running: errors if the
    /// filesystem's going read-only, or its daemon's stopping.
    pub fn ratelimit(&self) -> Result<(), BchError> {
        let fs = self.trans().fs();
        if self.0.wait_on_copygc && fs.copygc.running.get() {
            self.flush_all();
            fs.copygc_wait_not_running(self.daemon());
        }

        if self.daemon().is_some_and(Daemon::should_stop) {
            return fs.throw(Errcode::kthread_cancelled);
        }
        if fs.flags.get(FsFlag::going_ro) {
            return fs.throw(Errcode::erofs_no_writes_moving_ratelimit);
        }
        if kthread::freezing() {
            self.trans().unlock_long();
            kthread::try_to_freeze();
        }

        // XXX: these limits really ought to be per device, SSDs and hard
        // drives will want different limits
        let opts = fs.opts();
        let (sectors, ios) = (opts.move_bytes_in_flight.get() >> 9, opts.move_ios_in_flight.get());
        // compared unsigned, so a count gone negative is over the limit
        let under = |n: &core::sync::atomic::AtomicI32, max: u32| (n.load(Relaxed) as u32) < max;
        let io = self.io();
        self.wait_until(|| {
            (under(&io.write_sectors, sectors) && under(&io.read_sectors, sectors) &&
             under(&io.write_ios, ios) && under(&io.read_ios, ios)).then_some(())
        });
        Ok(())
    }

    pub fn wait_for_io(&self) {
        let w = &self.io().write_sectors;
        let pending = w.load(Relaxed);
        self.wait_until(|| {
            let now = w.load(Relaxed);
            (now == 0 || now != pending).then_some(())
        })
    }

    /// Waits for everything in flight in the context, including reads waiting
    /// their turn to write.
    pub fn flush_all(&self) {
        let io = self.io();
        self.wait_until(|| {
            (io.read_ios.load(Relaxed) == 0 && io.write_ios.load(Relaxed) == 0 &&
             self.updates_idle()).then_some(())
        });
        self.trans().unlock_long();
    }

    /// Waits until @cond, running the context's tasks as they become ready and
    /// sleeping with the transaction unlocked. @cond is called once per wake,
    /// so it may be a trylock.
    pub fn wait_until<T>(&self, mut cond: impl FnMut() -> Option<T>) -> T {
        let runq = self.runq();
        let events = runq.events();
        loop {
            // A task may run a transaction of its own - an EC allocation
            // failure parks its extent - which mustn't wait on ours
            if runq.has_ready() {
                self.trans().unlock_long();
                runq.run();
            }
            // before @cond, so a wake after it isn't missed
            let seen = events.snapshot();
            if let Some(v) = cond() {
                return v;
            }
            self.trans().unlock_long();

            if !runq.has_ready() {
                let Ok(()) = events.wait(seen, Sleep::UNINTERRUPTIBLE.freezable());
            }
        }
    }

    pub(crate) fn runq(&self) -> core::pin::Pin<&RunQueue> {
        self.0.shared.runq.as_pin()
    }

    pub fn io_mark(&self) -> IoMark {
        IoMark(self.updates().back_idx())
    }

    /// Whether everything issued before @mark has completed.
    pub fn io_done(&self, mark: IoMark) -> bool {
        self.updates().front_idx() >= mark.0
    }
}

impl DataUpdateIndex {
    /// The moving context the update is in flight in, if it's a mover's.
    pub(crate) fn moving(&self) -> Option<&Moving<'_>> {
        self.ctxt.as_deref().map(Moving::of)
    }
}

impl Drop for MovingCtxt<'_> {
    fn drop(&mut self) {
        self.flush_all();

        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            let io = self.io();
            for n in [&io.read_sectors, &io.write_sectors, &io.read_ios, &io.write_ios] {
                assert!(n.load(Relaxed) == 0, "a moving context's IO still counted at exit");
            }
        }
        // an IO's counts are given back, and its waiters woken, before its ref
        self.0.shared.in_flight.wait_sync(Sleep::IDLE);

        // Putting a transaction mid-restart is an unhandled restart, but a mover
        // can be told to exit before it's retried
        BtreeTrans::abandon_restart(&self.ctxt.trans);
    }
}
