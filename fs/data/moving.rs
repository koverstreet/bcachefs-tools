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
//! An update takes two turns as it's issued (util/turns.rs): its write's,
//! which starts its write in the order the reads were issued, and its done
//! turn, passed as it completes, which flush_all() waits for.
//!
//! The context is pinned - its IO holds refs on it - and owns its
//! transaction, trans(), which ratelimit(), flush_all() and move_extent()
//! unlock: keys borrowed from it are stale after, as after any unlock.
//! MovingCtxt owns one; moving through it is Moving's, a borrow of one. IO
//! that outlives the borrow, counted in the context, is a MovingIo.

use crate::btree::bkey::BkeySC;
use sum_refinements::Form;
use crate::btree::iter::{BtreeIter, BtreeTrans};
use crate::btree::trans::TransGuard;
use crate::alloc::write_point::WritePointSpecifier;
use crate::bcachefs_ioctl::{IoctlDataEventRet, ScrubCounter};
use crate::data_structures::enum_array::EnumArray;
use crate::btree::bbpos::Bbpos;
use crate::data::in_flight::{InFlight, Limit};
use crate::data::ptrs::BtreePtrs;
use crate::errcode::{Errcode, BchError};
use crate::format::{Bpos, DataType};
use crate::fs::{Fs, FsFlag};
use crate::util::projections::Volatile;
use crate::util::alloc::AllocError;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::os::kernel::WRITE;
use crate::os::kthread::{self, Daemon};
use crate::util::task::{waiter, SingleThreadQueue};
use crate::util::sleep::Sleep;
use crate::util::gather::{Gather, GatherRef};
use crate::util::place::Placed;
use crate::util::refcount::{AtomicRef, RefGuard, TryRefcount, WaitableRef};
use crate::util::turns::{Turn, Turns};
use core::cell::Cell;
use core::sync::atomic::AtomicI64;
use core::sync::atomic::Ordering::Relaxed;
use cstruct_macros::{Init, MaybeZeroable, TypeInfo};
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
        pub scrub: EnumArray<ScrubCounter, AtomicI64>,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, MaybeZeroable)]
pub struct MoveBucketKey {
    pub bucket: Bpos,
    pub generation: u32,
}

/// Scrub outcomes that end in an error: the error, and what it counts as
const SCRUB_ERRCODES: [(Errcode, ScrubCounter); 6] = [
    (Errcode::no_device_to_read_from,          ScrubCounter::extent_needs_offline_dev),
    (Errcode::data_read_io_err,                ScrubCounter::extent_read_errors),
    (Errcode::stripe_repair_block_offline,     ScrubCounter::stripe_block_needs_offline_dev),
    (Errcode::stripe_repair_block_read_err,    ScrubCounter::stripe_block_needs_unreadable_block),
    (Errcode::stripe_repair_too_few_devs,      ScrubCounter::stripe_block_too_few_devs),
    (Errcode::stripe_repair_unreconstructable, ScrubCounter::stripe_block_unreconstructable),
];

impl ScrubCounter {
    pub fn of_err(e: BchError) -> Option<Self> {
        SCRUB_ERRCODES.iter().find(|&&(code, _)| e.matches(code)).map(|&(_, c)| c)
    }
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

        for n in self.counts() {
            n.store(0, Relaxed);
        }
    }

    fn counts(&self) -> impl Iterator<Item = &AtomicI64> {
        [&self.keys_moved, &self.keys_raced, &self.sectors_seen, &self.sectors_moved, &self.sectors_raced]
            .into_iter()
            .chain(self.scrub.values())
    }

    /// @s's counts added in, and zeroed in @s.
    pub fn take_from(&self, s: &MoveStats) {
        for (n, v) in self.counts().zip(s.counts()) {
            n.fetch_add(v.swap(0, Relaxed), Relaxed);
        }
    }

    pub fn scrub_found(&self, c: ScrubCounter, sectors: u64) {
        self.scrub[c].fetch_add(sectors as i64, Relaxed);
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

/*
 * Tracks in-flight data movement IO for ratelimiting.
 *
 * Two InFlights track sectors and IOs in flight:
 *  - READ: extent read submit -> its task taking the completed read
 *  - WRITE: then -> write completion
 *
 * Moving::ratelimit() blocks the caller until both are under
 * c->opts.move_bytes_in_flight / move_ios_in_flight.
 *
 * Moves (Moving::move_extent()) and stripe repairs (ec/repair.rs)
 * both account through these counters.
 *
 * Lifetime: every in-flight IO, and every update's task, holds a ref on
 * in_flight. Moving::flush_all() waits for the counters to drain, and
 * MovingCtxt's drop asserts they have, then waits in_flight's refs out.
 */
#[pin_data]
pub struct Moving<'a> {
    trans:          TransGuard<'a>,
    wait_on_copygc: bool,
    /* What it runs out of, whose stop its ratelimit() sees */
    daemon:         Option<&'a Daemon>,
    stats:          Cell<&'a MoveStats>,

    #[pin]
    shared:         MovingShared,
}

#[pin_data]
#[derive(Init)]
#[init_args(runq: MaybeRcuAlloc<SingleThreadQueue>, wp: WritePointSpecifier)]
pub(crate) struct MovingShared {
    #[init(wp)]
    wp:             WritePointSpecifier,

    /* A MovingRef each for what's in flight, which drop waits out */
    #[pin]
    #[init(AtomicRef::new(()))]
    in_flight:      Placed<AtomicRef<()>, crate::at!(MovingShared.in_flight)>,

    /* In flight, READ and WRITE: what ratelimit() throttles on, and flush_all() waits out */
    #[init(<[InFlight; 2]>::default())]
    io:             [InFlight; 2],

    /*
     * Its tasks - updates' (data/moving_update.rs), stripe repairs' - run in
     * its waits, whose EventCount every completion wakes: a MovingIo's end()
     * and drop
     */
    #[init(runq)]
    runq:           MaybeRcuAlloc<SingleThreadQueue>,
    /* What its tasks count, taken into its stats in its waits */
    #[init(MoveStats::default())]
    stats:          MoveStats,
    /* Its updates' turns to write: in the order their reads were issued */
    #[pin]
    #[init(Turns::new())]
    turns:          Turns,
    /* Its updates and other tasks in flight, passed as each completes */
    #[pin]
    #[init(Turns::new())]
    done:           Turns,
}

/// Freed - once what's in flight is done - when it's dropped.
pub struct MovingCtxt<'a>(MaybeRcuAlloc<Moving<'a>>);

/// IO in flight in a context, with a ref on its in_flight, which its teardown
/// waits for: a read or a write at a time, counted in the context's read or
/// write counts, which ratelimit() throttles on and flush_all() waits out.
/// Dropping it gives the counts back, wakes the context's waiters, and puts
/// the ref.
#[must_use = "the IO is done as soon as it's dropped"]
pub struct MovingIo {
    /// Put after its Drop: once it's put, the context may be gone
    ctxt:    MovingRef,
    counted: Option<IoCount>,
}

#[derive(Clone, Copy)]
struct IoCount {
    rw:      usize,
    sectors: u32,
}

/// A bucket's moves, as copygc evacuates it: each holds a ref till its update's
/// done, and copygc doesn't pick the bucket again till they're all put.
pub(crate) type BucketMoves = Gather<(), waiter::Sync>;

/// A move's ref on its bucket's BucketMoves.
pub(crate) type BucketMove = GatherRef<'static, (), waiter::Sync>;

impl MovingIo {
    /// Its read or write done, still in flight in the context.
    pub fn end(&mut self) {
        if let Some(c) = self.counted.take() {
            self.ctxt.io[c.rw].done(c.sectors);
            self.ctxt.wake();
        }
    }

    /// A READ or WRITE, @rw, of @sectors, ending the one it was.
    pub fn start(&mut self, rw: usize, sectors: u32) {
        self.end();
        let c = IoCount { rw, sectors };
        self.ctxt.io[c.rw].start(c.sectors);
        self.counted = Some(c);
    }
}

impl MovingIo {
    /// What the context it's in flight in counts into.
    pub fn stats(&self) -> &MoveStats {
        &self.ctxt.stats
    }
}

impl Drop for MovingIo {
    fn drop(&mut self) {
        if let Some(c) = self.counted {
            self.ctxt.io[c.rw].done(c.sectors);
        }
        self.ctxt.wake();
    }
}

/// A ref on a moving context: what's in flight in it holds one - its IO, its
/// updates' tasks - and its drop waits them out.
pub(crate) type MovingRef = RefGuard<Placed<AtomicRef<()>, crate::at!(MovingShared.in_flight)>>;

impl MovingShared {
    /// An update issued: its turn to write, and its turn to pass when it's done.
    pub(crate) fn update_issue(&self) -> (Turn<'_>, Turn<'_>) {
        (self.turns.take(), self.done.take())
    }

    /// Another task on its run queue - a stripe repair: its turn to pass when
    /// it's done, which flush_all() waits for, as for an update's. In room
    /// updates_reserve() made.
    pub(crate) fn task_issue(&self) -> Turn<'_> {
        self.done.take()
    }

    pub(crate) fn runq(&self) -> core::pin::Pin<&SingleThreadQueue> {
        self.runq.as_pin()
    }

    pub(crate) fn write_point(&self) -> WritePointSpecifier {
        self.wp
    }

    /// A ref on it, for what's in flight in it.
    pub(crate) fn get(&self) -> MovingRef {
        self.in_flight.tryget().expect("a moving context's in_flight, stopped only by its drop")
    }

    /// A READ or WRITE, @rw, of @sectors, in flight in this context until the
    /// MovingIo's dropped.
    pub(crate) fn io_start(&self, rw: usize, sectors: u32) -> MovingIo {
        let mut io = MovingIo { ctxt: self.get(), counted: None };
        io.start(rw, sectors);
        io
    }

    /// Room for one more update, for update_issue().
    pub(crate) fn updates_reserve(&self) -> Result<(), AllocError> {
        self.turns.reserve()?;
        self.done.reserve()
    }

    /// No update in flight.
    pub(crate) fn updates_idle(&self) -> bool {
        self.done.idle()
    }

    /// What its tasks count into, which its mover reaps.
    pub(crate) fn stats(&self) -> &MoveStats {
        &self.stats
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
        let runq = MaybeRcuAlloc::new(SingleThreadQueue::init())?;
        let init = pin_init!(Moving {
            trans:          crate::btree_trans!(fs),
            wait_on_copygc,
            daemon,
            stats:          Cell::new(stats),
            shared <- MovingShared::init(runq, wp),
        }? BchError);
        Ok(MovingCtxt(MaybeRcuAlloc::new(init)?))
    }
}

impl<'a> core::ops::Deref for MovingCtxt<'a> {
    type Target = Moving<'a>;

    fn deref(&self) -> &Moving<'a> {
        &self.0
    }
}

impl<'a> Moving<'a> {
    pub fn io_start(&self, rw: usize, sectors: u32) -> MovingIo {
        self.shared.io_start(rw, sectors)
    }

    pub(crate) fn shared(&self) -> &MovingShared {
        &self.shared
    }

    pub fn trans(&self) -> &TransGuard<'a> {
        &self.trans
    }

    /// Count moves from here on into @stats.
    pub fn set_stats(&self, stats: &'a MoveStats) {
        self.reap();
        self.stats.set(stats)
    }

    pub fn stats(&self) -> &MoveStats {
        self.stats.get()
    }

    /// What its tasks have counted, taken into its stats.
    fn reap(&self) {
        self.stats().take_from(&self.shared.stats)
    }

    /// The daemon it runs out of, if it does.
    pub fn daemon(&self) -> Option<&'a Daemon> {
        self.daemon
    }

    fn io(&self) -> &[InFlight; 2] {
        &self.shared.io
    }

    /// Wait until fewer than the filesystem's limits are in flight - and, if
    /// it waits on copygc, until copygc isn't running: errors if the
    /// filesystem's going read-only, or its daemon's stopping.
    pub fn ratelimit(&self) -> Result<(), BchError> {
        let fs = self.trans().fs();
        if self.wait_on_copygc && fs.copygc.running.get() {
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

        let limit = Limit::moves(fs);
        let io = self.io();
        self.wait_until(|| io.iter().all(|n| n.under(limit)).then_some(()));
        Ok(())
    }

    pub fn wait_for_io(&self) {
        let w = &self.io()[WRITE];
        let pending = w.sectors();
        self.wait_until(|| {
            let now = w.sectors();
            (now == 0 || now != pending).then_some(())
        })
    }

    /// Waits for everything in flight in the context, including reads waiting
    /// their turn to write.
    pub fn flush_all(&self) {
        let io = self.io();
        self.wait_until(|| {
            (io.iter().all(|n| n.ios() == 0) && self.shared.updates_idle()).then_some(())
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
            self.reap();
            if let Some(v) = cond() {
                return v;
            }
            self.trans().unlock_long();

            if !runq.has_ready() {
                let Ok(()) = events.wait(seen, Sleep::UNINTERRUPTIBLE.freezable());
            }
        }
    }

    pub(crate) fn runq(&self) -> core::pin::Pin<&SingleThreadQueue> {
        self.shared.runq()
    }
}

impl Drop for MovingCtxt<'_> {
    fn drop(&mut self) {
        self.flush_all();

        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            let io = self.io();
            for n in io {
                assert!(n.sectors() == 0 && n.ios() == 0, "a moving context's IO still counted at exit");
            }
        }
        // an IO's counts are given back, and its waiters woken, before its ref
        self.0.shared.in_flight.stop();
        self.0.shared.in_flight.wait();
        self.reap();

        // Putting a transaction mid-restart is an unhandled restart, but a mover
        // can be told to exit before it's retried
        BtreeTrans::abandon_restart(&self.trans);
    }
}
