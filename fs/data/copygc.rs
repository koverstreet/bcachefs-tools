// SPDX-License-Identifier: GPL-2.0
// Copyright 2012 Google, Inc.

/* DOC(copygc)
 *
 * As a copy-on-write filesystem, bcachefs never overwrites data in place.
 * Random overwrites leave buckets partially empty — the old data is obsolete
 * but still occupies disk space until the bucket is reclaimed. The copying
 * garbage collector (copygc) handles this: it finds the most fragmented
 * buckets, relocates their remaining live data, and frees the buckets for
 * reuse. This is automatic and continuous.
 *
 * Performance near full: copygc needs free space to relocate data into, so a
 * portion of free space is reserved exclusively for it (`copygc_reserve`, 8%
 * by default, configurable 5-20%). Normal writes cannot dip into this reserve.
 * As the filesystem fills beyond the reserve threshold, write latency
 * increases because new writes must wait for copygc to free space first. This
 * is the primary reason to avoid running a bcachefs filesystem above ~90%
 * capacity under write-heavy workloads.
 *
 * A fragmentation LRU btree tracks bucket fill levels so copygc can
 * efficiently find the worst buckets without scanning the entire allocation
 * state. Copygc reads live data from selected buckets (located via
 * backpointers), writes it to new buckets, and updates extent pointers
 * atomically.
 */

//! The copying garbage collector's thread, and what the allocator asks of it.
//!
//! A pass: the devices over their fragmentation allowance (dev_list(),
//! neediest first); a batch of buckets off their fragmentation lrus, one per
//! device round robin (get_buckets()) - or off the stripe lru, when a stripe
//! with a block on one of those devices is emptier than any bucket we'd take
//! (stripe_cleanup()): a stripe elsewhere frees none of their space; each bucket
//! evacuated, its live data moved off through its backpointers by move.c.
//! Then a sleep on the write io clock, until the nearest device will need us,
//! or a kick: the allocator's, when it's blocked on space we can free.
//!
//! Buckets in flight. An evacuation returns once its reads are issued; each
//! move holds a ref on its InFlight's moves, a Gather, until its update is
//! done. Until then the bucket isn't picked again, and
//! counts in its device's copygc_in_flight, which the allocator reads
//! (can_make_progress()). An InFlight holds its place in the in-flight set - a
//! cuckoo Registration - and its device's count: dropping it ends both, so a
//! batch cut short, the oldest done and the thread exiting are drops. The
//! batch, then the FIFO, own them - the FIFO in the order evacuated, dropping
//! them from its front as they finish; all three are the thread's, so the
//! set's read by nothing else, and an InFlight's freed without a grace
//! period.
//!
//! A run ends with running cleared, run_count bumped and run_done woken - an
//! EventCount, where C had a waitqueue: what waits for a run is in Rust, its
//! condition with it, and C calls in. The wake's release orders the fields
//! for a waiter, whose snapshot acquires.

use crate::fs::{Dev, FsFlag, Fs, StateLock};
use crate::alloc::accounting;
use crate::alloc::accounting_mem::MarkHeld;
use crate::alloc::background::alloc_to_v4;
use crate::alloc::buckets::u64_to_bucket;
use crate::alloc::lru::{LruId, LruPos};
use crate::btree::bkey::{pos, BkeyV, BposFields};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, LoopFlow, TransAttempt};
use crate::btree::trans::TransGuard;
use crate::util::errno::Errno;
use crate::data::ec::format::Stripe;
use crate::alloc::foreground::Watermark;
use crate::alloc::write_point::{WritePoint, WritePointSpecifier};
use crate::btree::iter::CommitOpts;
use crate::data::update::{DataUpdateOpts, DataUpdateType};
use crate::init::dev::DevsMask;
use crate::journal::journal::JournalFlag;
use crate::errcode::{Errcode, BchError};
use crate::data::ec::stripe::{StripeK, STRIPE_LRU_POS_EMPTY};
use crate::data::moving::{BucketMoves, MoveStats, MovingCtxt, MoveBucketKey};
use crate::util::gather::Gather;
use crate::util::task::Spawn;
use crate::debug::trace::events;
use crate::data_structures::fifo::{Fifo, FifoRead};
use crate::{prt, message, fs_fatal_error};
use crate::util::alloc::{kbox_pin_init, KBox, Vec};
use crate::util::backref::BackRef;
use crate::util::backtrace::prt_thread_backtrace;
use crate::data_structures::cuckoo::{Cuckoo, Entry, Private, RegisterError, Registration};
use crate::util::siphash::SipHash13Key;
use crate::os::kernel::{cond_resched, WRITE};
use crate::os::kthread::{self, Daemon};
use crate::util::late::Late;
use crate::util::rcu::{read_lock, Detach};
use crate::util::sleep::Sleep;
use crate::data_structures::sort::heapsort_by;
use crate::os::workqueue::{Workqueue, WqFlags};
use crate::util::{HumanReadable, Printbuf};
use core::pin::Pin;
use core::sync::atomic::Ordering::Relaxed;
use cstruct_macros::{MaybeZeroable, Init, Late, TypeInfo};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};
use crate::util::futex::EventCount;
use crate::util::projections::Volatile;
use crate::format::{Bpos, Btree, DataType};

#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init, Late)]
pub struct FsCopygc {
    /* The thread, from start to stop: data/copygc.rs */
    #[pin]
    #[init(Daemon::new())]
    pub(crate) thread: Daemon,
    #[pin]
    #[init(WritePoint::init(DataType::user))]
    pub write_point: WritePoint,
    /* The thread's, read unlocked - foreground.c's to_text, move.c: */
    pub wait_at: Volatile<i64>,
    pub wait: Volatile<i64>,
    pub running: Volatile<bool>,
    /// trigger_copygc's: the next pass takes every device, needing it or not
    pub forced: Volatile<bool>,
    pub run_count: Volatile<u32>,
    /// Woken as a run ends: data/copygc.rs
    pub run_done: EventCount,

    /*
     * Devices over their fragmentation allowance, i.e. that copygc is trying
     * to free space on. Set by copygc_dev_list() each pass, read unlocked by
     * allocators that only need it to be roughly right.
     *
     * Not cleared when copygc is disabled: the devices are still full.
     */
    pub wants_space: Volatile<DevsMask>,

    /*
     * Devices getting full, on a looser threshold than wants_space above -
     * a superset of it, same lifetime and locking. Read by EC stripe reuse;
     * see EC_REUSE_FREE_THRESHOLD_PCT.
     */
    pub low_on_space: Volatile<DevsMask>,

    /* Dedicated workqueue for btree updates: */
    #[late(Workqueue::new(c"bcachefs_copygc",
                          WqFlags::HIGHPRI | WqFlags::FREEZABLE | WqFlags::MEM_RECLAIM | WqFlags::UNBOUND, 1),
           ENOMEM_fs_other_alloc)]
    pub wq: Late<Workqueue, StateLock>,
}

// ── Buckets in flight ────────────────────────────────────────────────────

/// A bucket's count in its device's copygc_in_flight, while it's in flight:
/// copygc_in_flight_add(). A device gone meanwhile isn't counted.
struct DevInFlight<'f> {
    fs:  &'f Fs,
    dev: u32,
}

impl<'f> DevInFlight<'f> {
    fn add(&self, d: i32) {
        let rcu = read_lock();
        if let Some(ca) = self.fs.dev_rcu(self.dev, &rcu) {
            ca.copygc_in_flight.fetch_add(d, Relaxed);
        }
    }

    fn new(fs: &'f Fs, dev: u32) -> Self {
        let d = DevInFlight { fs, dev };
        d.add(1);
        d
    }
}

impl Drop for DevInFlight<'_> {
    fn drop(&mut self) {
        self.add(-1);
    }
}

#[pin_data(PinnedDrop)]
#[derive(Detach)]
struct InFlight<'f> {
    #[pin]
    reg:  Registration<MoveBucketKey, InFlight<'f>, SipHash13Key, 2, Private>,
    _dev: DevInFlight<'f>,
    /// The moves off it, each with a ref
    #[pin]
    moves: BucketMoves,
}

/// Out of the set before the rest goes
#[pinned_drop]
impl PinnedDrop for InFlight<'_> {
    fn drop(self: Pin<&mut Self>) {
        <Self as Detach>::detach(&self)
    }
}

/// The thread's alone: its InFlights go at once
type InFlightSet<'f> = Cuckoo<Entry<InFlight<'f>>, SipHash13Key, 2, Private>;

impl<'f> InFlight<'f> {
    fn new<'w>(fs: &'f Fs, set: &'w InFlightSet<'f>, key: MoveBucketKey)
        -> impl PinInit<Self, RegisterError> + use<'f, 'w>
    {
        pin_init!(&this in InFlight::<'f> {
            _dev: DevInFlight::new(fs, key.bucket.inode as u32),
            moves <- Gather::new(),
            // SAFETY: the set's the thread's: only it reads the set, so
            // Entry::new()'s grace period is none, and it drops every
            // InFlight before the set goes. Initialized last, so the rest's
            // there when it's hashed.
            reg <- unsafe { Registration::new(set, key, this) },
        }? RegisterError)
    }

    fn key(&self) -> &MoveBucketKey {
        self.reg.key()
    }

    fn done(&self) -> bool {
        self.moves.drained()
    }
}

crate::keyed_by!(InFlight<'_>, |f| f.key() => MoveBucketKey);

type Batch<'f> = Vec<Pin<KBox<InFlight<'f>>>>;

// ── Device wait amounts ──────────────────────────────────────────────────

/*
 * Free space thresholds, as a percentage of capacity. The wait below is
 * free * 5 - capacity at COPYGC_FREE_THRESHOLD_PCT: that scale is also the io
 * clock sleep amount, so it stays as written, and the replay threshold is
 * scaled to it.
 *
 * During journal replay copygc starts only at the lower threshold: journal
 * reclaim can't write back the nodes its moves dirty until replay is done.
 */
const COPYGC_FREE_THRESHOLD_PCT: i64 = 20;
const COPYGC_REPLAY_FREE_THRESHOLD_PCT: i64 = 10;
const EC_REUSE_FREE_THRESHOLD_PCT: i64 = COPYGC_FREE_THRESHOLD_PCT * 2;

const _: () = assert!(COPYGC_FREE_THRESHOLD_PCT * 5 == 100);

/// How much io (in sectors, by the write io clock) until @ca will need
/// copygc: <= 0 means it needs it now, and the magnitude is how far past its
/// fragmented-space allowance it is - the sort key for picking which device
/// needs copygc the most. And whether free space is under the looser stripe
/// reuse threshold - reported from here because a positive wait could be
/// either of the two paths below, and doesn't say which.
///
/// With @mark held, for the dev_leaving accounting read - taken outside any
/// rcu read section, as mark_lock can block.
///
/// The allowance at the limit - when the device is full - is the space we
/// reserved in recalc_capacity(); we can't have more than that amount of
/// disk space stranded due to fragmentation and store everything we have
/// promised to store. But we don't want to be running copygc unnecessarily
/// when the device still has plenty of free space - rather, we want copygc to
/// smoothly run every so often and continually reduce the amount of
/// fragmented space as the device fills up - so we increase the allowance by
/// half the current free space.
///
/// In C's arithmetic: sector counts are u64s, made s64s where C's are, and
/// wrapping - a kernel build panics on overflow, and accounting gone wrong
/// mustn't take the kernel with it.
pub(crate) fn dev_wait_amount(ca: &Dev, mark: &impl MarkHeld) -> (i64, bool) {
    let fs = ca.fs();
    let usage = ca.usage_read_fast();

    /*
     * Sectors that reconcile is scheduled to move off this device count as
     * free-to-be: a full device whose data is mostly leaving doesn't need
     * copygc, it needs reconcile to run.
     */
    let leaving = accounting::read_locked(fs, mark, accounting::DevLeaving { dev: ca.dev_idx.into() }).sectors.0.max(0);

    let bucket_size = u64::from(ca.mi.bucket_size());
    let free = usage.buckets[DataType::free]
        .wrapping_mul(bucket_size).wrapping_add(leaving as u64) as i64;
    let capacity = ca.mi.nbuckets().wrapping_mul(bucket_size) as i64;

    let low_on_space = free.wrapping_mul(100) <= capacity.wrapping_mul(EC_REUSE_FREE_THRESHOLD_PCT);

    let threshold_pct = if fs.journal.flags.get(JournalFlag::replay_done) {
        COPYGC_FREE_THRESHOLD_PCT
    } else {
        COPYGC_REPLAY_FREE_THRESHOLD_PCT
    };

    /* Don't start until less than threshold_pct is free: */
    let wait = free.wrapping_mul(5).wrapping_sub(capacity.wrapping_mul(threshold_pct) / COPYGC_FREE_THRESHOLD_PCT);
    if wait > 0 {
        return (wait, low_on_space);
    }

    let watermark = Watermark::stripe;
    let fragmented_allowed = (ca.free_buckets_at(&usage, watermark).wrapping_add(ca.buckets_reserved(watermark))
        .wrapping_mul(bucket_size).wrapping_add(leaving as u64) >> 1) as i64;
    let fragmented = ca.fragmented_read_fast().iter().enumerate()
        .filter(|&(i, _)| DataType(i as u32).is_movable())
        .fold(0u64, |f, (_, &s)| f.wrapping_add(s)) as i64;

    (fragmented_allowed.wrapping_sub(fragmented), low_on_space)
}

/// Will copygc run on @ca? The allocator uses this on the blocked path to
/// decide whether to kick copygc and wait for it, or bail: it must be the
/// same criterion copygc uses to build its device list, so the allocator
/// never waits on a copygc run that isn't coming - and never bails when one
/// is.
///
/// Plus buckets copygc already has queued here: the wait amount is a
/// threshold copygc drives to zero, so on a device it is actively working the
/// comparison flips constantly and says nothing about whether space is
/// coming.
pub(crate) fn can_make_progress(ca: &Dev, mark: &impl MarkHeld) -> bool {
    ca.copygc_in_flight.load(Relaxed) != 0 || dev_wait_amount(ca, mark).0 <= 0
}

// ── Picking buckets ──────────────────────────────────────────────────────

struct CopygcDev {
    dev:  u32,
    wait: i64,
    pos:  Bpos,
    /// Its lru exhausted, or it no longer needs copygc
    done: bool,
}

fn fragmentation_lru(dev: u32) -> core::ops::RangeInclusive<LruPos> {
    LruPos::range(LruId::Fragmentation { dev })
}

/// The stripe lru past its empty stripes, which are the delete worker's.
fn stripe_lru() -> core::ops::RangeInclusive<LruPos> {
    let lru = LruPos::range(LruId::StripeFragmentation);
    LruPos::new(LruId::StripeFragmentation.id(), STRIPE_LRU_POS_EMPTY + 1, 0)..=*lru.end()
}

/// The pass's batch is full: 16 buckets, or a quarter of those in flight.
fn batch_full(batch: &Batch<'_>, in_flight: usize) -> bool {
    batch.len() >= 16usize.max(in_flight / 4)
}

struct Copygc<'f, 'w> {
    fs:        &'f Fs,
    me:        &'w Daemon,
    // dropped before in_flight: its drop waits out every move, which an
    // InFlight's moves, dropped, assert are done
    ctxt:      MovingCtxt<'w>,
    set:       &'w InFlightSet<'f>,
    in_flight: Fifo<Pin<KBox<InFlight<'f>>>>,
    /// This pass was triggered: every device is in it, and stays in it
    forced:    bool,
}

impl<'f, 'w> Copygc<'f, 'w> {
    fn trans(&self) -> &TransGuard<'w> {
        self.ctxt.trans()
    }

    /// The devices that need copygc now - fragmented space over their
    /// allowance, i.e. wait amount exhausted - into @devs, neediest first.
    /// When there are none, the amount of io (in sectors, by the write io
    /// clock) until the closest device will need it; else 0. Not inlined:
    /// its device iterator and masks aren't needed in the frame the
    /// evacuations run under.
    #[inline(never)]
    fn dev_list(&self, devs: &mut Vec<CopygcDev>) -> Result<u64, BchError> {
        let fs = self.fs;
        let mut wants_space = DevsMask::default();
        let mut low_on_space = DevsMask::default();
        let mut wait = u64::MAX;

        devs.clear();
        devs.reserve(fs.nr_devices() as usize)?;

        {
            let mark = fs.mark_lock().read();
            let rcu = read_lock();
            for ca in fs.rw_devs_rcu(&rcu) {
                let (v, dev_low_on_space) = dev_wait_amount(ca, &mark);
                let dev = usize::from(ca.dev_idx);

                /* Over allowance, whether or not we have room to queue it: */
                if v <= 0 {
                    wants_space.set(dev, true);
                }
                if dev_low_on_space {
                    low_on_space.set(dev, true);
                }

                /* No allocating under rcu - skip if a device raced in: */
                if (v <= 0 || self.forced) && devs.len() < devs.capacity() {
                    let d = CopygcDev { dev: ca.dev_idx.into(), wait: v, pos: Bpos::default(), done: false };
                    devs.push(d).expect("within capacity");
                } else if v > 0 {
                    wait = wait.min(v as u64);
                }
            }
        }

        fs.copygc.wants_space.set(wants_space);
        fs.copygc.low_on_space.set(low_on_space);

        heapsort_by(&mut devs[..], |l, r| l.wait.cmp(&r.wait));

        Ok(if devs.is_empty() { wait } else { 0 })
    }

    /// In-flight evacuations completing and reconcile moving data off can
    /// bring a device back under its allowance mid batch - pop it off the
    /// list when it no longer needs copygc.
    fn dev_still_needed(&self, dev: u32) -> bool {
        if self.forced {
            return true;
        }
        let mark = self.fs.mark_lock().read();
        let rcu = read_lock();
        self.fs.dev_rcu(dev, &rcu).is_some_and(|ca| can_make_progress(ca, &mark))
    }

    /// The bucket's generation, if it can be evacuated: on a device we can
    /// write, not being written, its backpointers checked, and still as
    /// fragmented as its lru entry at @time says - U64_MAX, a stripe's
    /// block, any with movable data in it. Why not is counted, each reason an
    /// error thrown.
    ///
    /// XXX: we should kill the LRU entry here if the bucket's not valid.
    fn bucket_is_movable(t: &TransAttempt<'_>, bucket: Bpos, time: u64)
        -> Result<Option<u32>, BchError>
    {
        let fs = t.fs();
        let Ok(ca) = fs.dev_bucket_tryget(bucket) else { return Ok(None) };

        if !ca.is_rw() || !ca.is_online() {
            let _ = fs.err(Errcode::bucket_not_moveable_dev_not_rw);
            return Ok(None);
        }

        /* Bucket still being written? */
        if fs.bucket_is_open(bucket.inode as u32, bucket.offset) {
            let _ = fs.err(Errcode::bucket_not_moveable_bucket_open);
            return Ok(None);
        }

        /* We won't be able to evacuate it if there's missing backpointers */
        if ca.bucket_backpointer_mismatch.test(bucket.offset) {
            let _ = fs.err(Errcode::bucket_not_moveable_bp_mismatch);
            return Ok(None);
        }

        let mut iter = BtreeIter::new(t, Btree::alloc, bucket, BtreeIterFlags::CACHED);
        let k = iter.peek_slot(t)?.expect("a slot always has a key");
        let a = alloc_to_v4(k);

        // A stripe's block is moved to empty the stripe, however full it is:
        // a full bucket has no fragmentation lru position (0), and the blocks
        // a sparse stripe has left are typically full buckets
        let movable = if time == u64::MAX {
            a.data_type().known().is_some() && a.data_type().is_movable() && a.sectors_dirty() != 0
        } else {
            let lru_idx = a.lru_idx_fragmentation(&ca);
            lru_idx != 0 && lru_idx <= time
        };

        if !movable {
            let _ = fs.err(Errcode::bucket_not_moveable_lru_race);
            return Ok(None);
        }
        Ok(Some(a.generation.into()))
    }

    /// Add @bucket to @batch, if it's movable and not in flight already:
    /// whether it was. Its side effects - the InFlight, registered and
    /// counted - come after its last btree access, so a restart retrying
    /// the key it was for repeats none of them; and one that retries a
    /// stripe's key finds its earlier blocks in flight.
    fn try_add(&self, t: &TransAttempt<'_>, batch: &mut Batch<'f>, bucket: Bpos, time: u64)
        -> Result<bool, BchError>
    {
        let Some(generation) = Self::bucket_is_movable(t, bucket, time)? else { return Ok(false) };
        let key = MoveBucketKey { bucket, generation };

        batch.reserve(1)?;
        let b = match kbox_pin_init(InFlight::new(self.fs, self.set, key)) {
            Ok(b) => b,
            // in flight already
            Err(RegisterError::Exists) => return Ok(false),
            Err(RegisterError::Alloc)  => return self.fs.throw(Errcode::ENOMEM_copygc_in_flight),
        };
        batch.push(b).expect("reserved");
        Ok(true)
    }

    /// One bucket off @d's fragmentation lru, resuming from where we left
    /// off: d.done if the lru's exhausted.
    fn dev_get_bucket(&self, batch: &mut Batch<'f>, d: &mut CopygcDev) -> Result<(), BchError> {
        let trans = self.trans();
        let end = fragmentation_lru(d.dev).end().to_bpos();
        let mut iter = BtreeIter::new(trans, Btree::lru, d.pos, BtreeIterFlags::empty());

        let added = iter.for_each_max(trans, end, |t, _, k| {
            let lru = LruPos::from_bpos(k.k.p);
            let added = self.try_add(t, batch, u64_to_bucket(lru.target), lru.time)?;
            d.pos = Bpos::from(k.k.p).successor();
            Ok(if added { LoopFlow::Break(true) } else { LoopFlow::Continue })
        })?;

        if !added {
            d.done = true;
        }
        Ok(())
    }

    fn get_buckets(&self, batch: &mut Batch<'f>, devs: &mut Vec<CopygcDev>) -> Result<(), BchError> {
        for d in devs.iter_mut() {
            d.pos  = fragmentation_lru(d.dev).start().to_bpos();
            d.done = false;
        }

        /*
         * Round robin among the devices that need evacuating, one bucket per
         * device per pass, so that no single device monopolizes the batch and
         * every pressured device makes progress:
         */
        loop {
            let mut done = 0;

            for d in devs.iter_mut() {
                if !d.done && !self.dev_still_needed(d.dev) {
                    d.done = true;
                }
                if d.done {
                    done += 1;
                    continue;
                }

                self.dev_get_bucket(batch, d)?;

                if batch_full(batch, self.in_flight.len()) {
                    return Ok(());
                }
            }

            if done >= devs.len() {
                return Ok(());
            }
        }
    }

    /// The stripe at @lru_k's lru entry, if it's still there and its entry's
    /// current - the lru is updated through the write buffer - and it has a
    /// block, data or parity, on a device of @on: evacuating it frees them all.
    fn lru_stripe<'k, 't>(t: &'k TransAttempt<'t>, iter: &'k mut BtreeIter<'t>, lru_k: impl BposFields, on: &DevsMask)
        -> Result<Option<StripeK<'k>>, BchError>
    {
        let lru = LruPos::from_bpos(lru_k);
        iter.set_pos(pos(0, lru.target));
        let s_k = iter.peek_slot(t)?.expect("a slot always has a key");
        let Some(s) = s_k.arm::<Stripe>() else { return Ok(None) };

        /* write buffer race? */
        Ok((s.v().fragmentation_lru_pos() == lru.time &&
            s.v().block_ptrs().iter().any(|p| on[usize::from(p.dev())])).then_some(s))
    }

    fn get_stripe_buckets(&self, batch: &mut Batch<'f>, on: &DevsMask) -> Result<(), BchError> {
        let trans = self.trans();
        let lru = stripe_lru();
        let mut iter = BtreeIter::new(trans, Btree::lru, lru.start().to_bpos(), BtreeIterFlags::empty());

        iter.for_each_max(trans, lru.end().to_bpos(), |t, _, lru_k| {
            let mut s_iter = BtreeIter::new(t, Btree::stripes, Bpos::default(), BtreeIterFlags::empty());
            let Some(s) = Self::lru_stripe(t, &mut s_iter, lru_k.k.p, on)? else { return Ok(LoopFlow::Continue) };

            for b in s.data_blocks().filter(|b| b.sectors() != 0) {
                let ptr = b.ptr();
                let Ok(Some(ca)) = t.fs().dev_bkey_tryget(s.into(), ptr.dev().into()) else { continue };

                self.try_add(t, batch, ca.ptr_bucket_pos(&ptr), u64::MAX)?;

                if batch_full(batch, self.in_flight.len()) {
                    return Ok(LoopFlow::Break(()));
                }
            }
            Ok(LoopFlow::Continue)
        })
    }

    /// Whether this pass should take the stripe lru's buckets - whether the
    /// most fragmented stripe on @devs is under half as full as the best
    /// bucket we'd take otherwise - and if so, those of @devs with stripe
    /// buckets.
    ///
    /// Errors from either walk are dropped, and the answer's no: a btree
    /// error here is the filesystem going read-only, which the pass will
    /// find - or a repair underway in the background, which a later pass
    /// sees past. Neither is a reason to stop copygc, and taking ordinary
    /// buckets is always right.
    fn stripe_cleanup(&self, devs: &Vec<CopygcDev>) -> Option<DevsMask> {
        let mut on = DevsMask::default();
        {
            let rcu = read_lock();
            for d in devs {
                if let Some(ca) = self.fs.dev_rcu(d.dev, &rcu) {
                    let u = ca.usage_read_fast();
                    on.set(d.dev as usize, u.buckets[DataType::stripe] + u.buckets[DataType::parity] != 0);
                }
            }
        }
        if on.not_any() {
            return None;
        }

        let trans = self.trans();
        let lru = stripe_lru();
        let mut iter = BtreeIter::new(trans, Btree::lru, lru.start().to_bpos(), BtreeIterFlags::empty());

        // a stripe's time is how full it is, on the bucket fragmentation
        // lrus' scale: Stripe::fragmentation_lru_pos()
        let stripe_frag_ratio = iter.for_each_max(trans, lru.end().to_bpos(), |t, _, lru_k| {
            let mut s_iter = BtreeIter::new(t, Btree::stripes, Bpos::default(), BtreeIterFlags::empty());
            Ok(match Self::lru_stripe(t, &mut s_iter, lru_k.k.p, &on)? {
                Some(_) => LoopFlow::Break(LruPos::from_bpos(lru_k.k.p).time),
                None    => LoopFlow::Continue,
            })
        }).unwrap_or(0);

        /*
         * Compare against the best bucket candidate this round can actually
         * evacuate - the emptiest lru head across the devices that need
         * copygc:
         */
        let bucket_frag_ratio = devs.iter().filter_map(|d| {
            let lru = fragmentation_lru(d.dev);
            let end = lru.end().to_bpos();
            let mut iter = BtreeIter::new(trans, Btree::lru, lru.start().to_bpos(), BtreeIterFlags::empty());

            trans.lockrestart_do(|t| Ok(iter.peek_max(t, end)?.map(|k| Bpos::from(k.k.p)))).ok().flatten()
                .map(|p| LruPos::from_bpos(p).time)
        }).min().unwrap_or(0);

        /* Prefer normal bucket copygc */
        (stripe_frag_ratio != 0 && stripe_frag_ratio * 2 < bucket_frag_ratio).then_some(on)
    }

    // ── A pass ───────────────────────────────────────────────────────────

    /// Drop what's in flight from the oldest, up to the first still moving;
    /// with @flush, wait for each.
    fn wait_done(&mut self, flush: bool) {
        while let Some(b) = self.in_flight.peek_front() {
            if flush {
                self.ctxt.wait_until(|| b.done().then_some(()));
            }
            if !b.done() {
                break;
            }
            drop(self.in_flight.pop_front());
        }
        self.trans().unlock_long();
    }

    /// This pass's buckets, into @batch. Not inlined: its iterators aren't
    /// needed in the frame the evacuations run under.
    #[inline(never)]
    fn pick(&self, batch: &mut Batch<'f>, devs: &mut Vec<CopygcDev>) -> Result<(), BchError> {
        let fs = self.fs;

        match self.trans().write_buffer_tryflush() {
            Err(e) if e.matches(Errno::EROFS) => return Err(e),
            Err(e) => {
                fs_fatal_error!(fs, "{}: from write_buffer_tryflush()", e);
                return Err(e);
            }
            Ok(()) => {}
        }

        match self.stripe_cleanup(devs) {
            Some(on) => self.get_stripe_buckets(batch, &on),
            None     => self.get_buckets(batch, devs),
        }
    }

    fn pick_and_evacuate(&mut self, batch: &mut Batch<'f>, picked: &mut usize, devs: &mut Vec<CopygcDev>)
        -> Result<(), BchError>
    {
        let data_opts = DataUpdateOpts {
            type_:        DataUpdateType::copygc,
            commit_opts:  CommitOpts::new().watermark(Watermark::copygc),
            ..::pin_init::zeroed()
        };

        self.pick(batch, devs)?;

        *picked = batch.len();
        self.in_flight.reserve(batch.len())?;
        // popped from the end: in the order picked
        batch.reverse();
        while !batch.is_empty() {
            if self.me.should_stop() || kthread::freezing() {
                break;
            }

            // in flight before its moves are issued: an error partway leaves
            // it there, till they're done
            if self.in_flight.push_back(batch.pop().expect("not empty")).is_err() {
                unreachable!("reserved");
            }
            let b = self.in_flight.peek_back().expect("just pushed");
            self.ctxt.evacuate_bucket(&b.moves, *b.key(), data_opts)?;
        }
        Ok(())
    }

    fn copygc_pass(&mut self, devs: &mut Vec<CopygcDev>) -> (Result<(), BchError>, bool) {
        let fs = self.fs;
        let sectors = |cg: &Self| (cg.ctxt.stats().sectors_seen(), cg.ctxt.stats().sectors_moved());
        let (seen, moved) = sectors(self);

        self.wait_done(false);

        let mut batch = Vec::new();
        let mut picked = 0;
        let ret = self.pick_and_evacuate(&mut batch, &mut picked, devs);

        let ret = match ret {
            /* no entries in LRU btree found, or got to end: */
            Err(e) if e.matches(Errno::ENOENT) => Ok(()),
            /* we're being stopped - normal, not something to report: */
            Err(e) if e.matches(Errcode::kthread_cancelled) => Ok(()),
            r => r,
        };
        let ret = match ret {
            Err(e) if !e.matches(Errno::EROFS) => fs.log().err_msg(Err(e), message!(
                "from pick_and_evacuate()")),
            r => r,
        };

        let (seen, moved) = { let (s, m) = sectors(self); (s.wrapping_sub(seen), m.wrapping_sub(moved)) };

        /*
         * An evacuation that processed no extents is not work: a bucket whose
         * backpointers all fail or skip resolution (e.g. transient
         * backpointers to overwritten btree nodes under heavy interior-update
         * churn) evacuates as an instant no-op while is_movable keeps
         * approving it. Counting that as did_work skips the io-clock backoff
         * and copygc respins on the same buckets - observed in the field at
         * ~230k no-op evacuations/sec. sectors_seen counts extents the
         * evacuations actually processed (synchronously, unlike sectors_moved
         * which completes async), so it distinguishes real work from no-op
         * spins:
         */
        let did_work = seen != 0;
        fs.event_inc_trace(events::copygc, |out| {
            write!(out, "buckets {picked} sectors seen {seen} moved {moved}");
        });

        (ret, did_work)
    }

    fn sleep(&mut self, until: u64, kick: u32) {
        self.wait_done(true);
        self.fs.io_clock[WRITE].wait_until(until, self.me, kick);
    }
}

// ── The thread ───────────────────────────────────────────────────────────

fn thread(fs: &Fs, me: &Daemon) -> Result<(), BchError> {
    // Before what holds an InFlight: it outlives every one registered in it
    let set = InFlightSet::default();
    let set = &set;
    let mut devs = Vec::new();
    let mut kick = me.kick_snapshot();

    kthread::set_freezable();

    /*
     * We're started before recovery, so that mount can't fail later on
     * kthread_create(); we run from when the filesystem goes rw, through
     * journal replay: replay can need buckets that only we can free. Moves
     * don't need check_snapshots (bch2_snapshot_is_ancestor() walks parent
     * pointers until it's run), and recovery won't resume stripe updates we
     * start (logged_ops::note_unfinished()).
     */
    me.sleep_until(|| fs.flags.get(FsFlag::rw));
    if me.should_stop() {
        return Ok(());
    }

    let stats = MoveStats::default();
    stats.reset();
    let ctxt = fs.log().err_msg(MovingCtxt::new(fs, &stats, WritePointSpecifier::COPYGC, false, Some(me)),
                                message!("allocating copygc's moving context"))?;
    let mut cg = Copygc { fs, me, ctxt, set, in_flight: Fifo::new(), forced: false };
    let clock = &fs.io_clock[WRITE];
    let mut ret = Ok(());

    while ret.is_ok() && !me.should_stop() {
        cg.trans().unlock_long();
        cond_resched();

        if !fs.opts().copygc_enabled.get() {
            cg.wait_done(true);
            me.sleep_until(|| fs.opts().copygc_enabled.get());
        }

        /* Moves in flight stay tracked in @cg across the freeze */
        if kthread::freezing() {
            kthread::try_to_freeze();
            continue;
        }

        let last = clock.now.load(Relaxed) as u64;
        cg.forced = fs.copygc.forced.replace(false);
        let wait = match cg.dev_list(&mut devs) {
            Ok(wait) => wait,
            Err(e) => { ret = Err(e); break; }
        };

        if devs.is_empty() && !me.kicked_since(kick) {
            fs.copygc.wait_at.set(last as i64);
            fs.copygc.wait.set(last.wrapping_add(wait) as i64);
            /*
             * The kick's checked as the sleep goes on the kicks: the
             * allocator's kick is either seen there or wakes the sleep - no
             * lost wakeups (the io clock only advances with write throughput,
             * which may be stalled on the kicker).
             */
            cg.sleep(last.wrapping_add(wait), kick);
            continue;
        }

        kick = me.kick_snapshot();
        fs.copygc.wait.set(0);

        fs.copygc.running.set(true);
        let (r, did_work) = cg.copygc_pass(&mut devs);
        fs.copygc.running.set(false);
        fs.copygc.run_count.set(fs.copygc.run_count.get().wrapping_add(1));
        fs.copygc.run_done.wake();
        ret = r;

        if wait == 0 && !did_work {
            let capacity = match fs.min_rw_member_capacity() {
                u64::MAX => 128 * 2048,
                c => c,
            };
            cg.sleep(last + (capacity >> 6), kick);
        }
    }

    cg.wait_done(true);
    ret
}

impl Fs {
    pub fn copygc_wakeup(&self) {
        self.copygc.thread.kick();
    }

    /// A copygc pass now, over every device, whether or not any needs it:
    /// trigger_copygc, for tests that need copygc to have run.
    pub fn copygc_trigger(&self) {
        self.copygc.forced.set(true);
        self.copygc_wakeup();
    }

    /// And its workqueue, for the btree updates of its moves.
    pub fn copygc_start(&self) -> Result<(), BchError> {
        if self.opts().nochanges.get() {
            return Ok(());
        }

        // the thread's stopped before the filesystem goes - copygc_stop(), on
        // the way to read-only
        let fs = unsafe { BackRef::new(self) };
        let name = format_args!("bch-copygc/{}", self.name().to_str().unwrap_or("?"));
        let ret = self.copygc.thread.start(Spawn::Thread(name), self.tasks(), async move |_| {
            let _ = thread(&fs, &fs.copygc.thread);
        });
        Ok(self.log().err_msg(ret, message!("creating copygc thread"))?)
    }

    pub fn copygc_stop(&self) {
        self.copygc.thread.stop();
    }

    /// Until copygc isn't running, or @daemon - what the waiting moving
    /// context runs out of - is told to stop: Moving::ratelimit()'s.
    pub fn copygc_wait_not_running(&self, daemon: Option<&Daemon>) {
        let cg = &self.copygc;
        let not_running = || !cg.running.get();
        match daemon {
            Some(d) => d.sleep_until_on(&cg.run_done, not_running),
            None    => {
                let Ok(()) = cg.run_done.wait_until(Sleep::IDLE.freezable(), || not_running().then_some(()));
            }
        }
    }

    #[cold]
    pub fn copygc_wait_to_text(&self, out: &mut Printbuf) {
        let cg = &self.copygc;
        let now = self.io_clock[WRITE].now.load(Relaxed);

        out.tabstop_push(32);
        write!(out, "running:\t{}\n", u32::from(cg.running.get()));
        write!(out, "run count:\t{}\n", cg.run_count.get());
        write!(out, "copygc_wait:\t{}\n", cg.wait.get() as u64);
        write!(out, "copygc_wait_at:\t{}\n", cg.wait_at.get() as u64);

        prt!(out, "Currently waiting for:\t{}\n",
             HumanReadable((cg.wait.get().wrapping_sub(now).max(0) as u64) << 9));
        prt!(out, "Currently waiting since:\t{}\n",
             HumanReadable((now.wrapping_sub(cg.wait_at.get()).max(0) as u64) << 9));

        out.make_room(4096);

        {
            let mark = self.mark_lock().read();
            let rcu = read_lock();
            write!(out, "Currently calculated wait:\n");
            for ca in self.rw_devs_rcu(&rcu) {
                prt!(out, "  {}:\t{}\n", ca, HumanReadable(dev_wait_amount(ca, &mark).0));
            }
        }

        if let Some(thread) = cg.thread.thread() {
            let _ = prt_thread_backtrace(out, &thread);
        }
    }
}
