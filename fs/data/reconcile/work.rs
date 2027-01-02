// SPDX-License-Identifier: GPL-2.0

//! The reconcile thread: what keeps the filesystem's data in line with its
//! options. A key out of line - its replicas, checksum, compression, target
//! or erasure coding not what its options say - has a reconcile entry (see
//! format.rs) and a KEY_TYPE_set in a work btree; the thread walks the work
//! btrees, and for each key does what plan.rs says.
//!
//! # A pass
//!
//! A pass is PHASES in order, each walking a work btree from where it left
//! off:
//!
//! - Scan: requested scans, the cookies in reconcile_scan (scan.rs), which
//!   find work the work btrees don't have yet.
//! - Btree: btree nodes, by their backpointers in reconcile_scan at
//!   pos(work id, n) - btree nodes have no keys of their own to set bits for.
//! - Phys: work on rotational devices, from the phys work btrees - indexed by
//!   backpointer, so by position on disk - one thread per device: spinning
//!   rust wants device LBA order. The same work is in the logical btrees,
//!   where it's found done.
//! - Normal: the logical work btrees, by data position: data on SSDs.
//!
//! hipri work first - evacuations, rereplication - then normal, then
//! pending: work parked until the configuration changes, walked only after
//! a pending scan, which a device change requests. A pass that does nothing
//! - no work seen, no scan done - waits: on the write io clock, a fraction
//! of the smallest device's capacity written, or a kick.
//!
//! A kick (Daemon::kick()) is for new work: whoever makes it - a scan
//! requested, a device or option change - kicks the thread, and a pass that
//! sees one starts over from the first phase.
//!
//! reconcile_hold_work, for tests: scans still find work, but none is done
//! until it's cleared. Clearing it doesn't wake reconcile;
//! trigger_reconcile_wakeup does.
//!
//! # Work entries
//!
//! The buffered phases - phys, normal - read their entries ahead, a batch of
//! positions at a time (WorkBuf), keeping the walk out of the write buffer
//! flush's way. The scan btree's are read a key at a time: what's done to
//! each changes the next.
//!
//! # Stripes
//!
//! A stripe needing repair - a block on a device that's going, or lost its
//! durability - is a work entry too. Its repair is a task on the walk's
//! moving context's run queue, holding the stripe open, so the other walks
//! that reach it - through each of its devices' phys work - leave it alone.
//! Repair can need blocks evacuated first: the task issues the moves, waits
//! them out and repairs it again, until it's done or the moves moved nothing.
//!
//! A stripe that can't be repaired until something changes is parked: kept
//! in stripes_pending and skipped, so reconcile goes idle instead of retrying
//! it back to back, until data moves, copygc frees space, or devices change.

use crate::init::passes::RecoveryPass;
use crate::alloc::accounting::ReconcileType;
use crate::alloc::accounting;
use crate::alloc::capacity::DiskReservation;
use crate::alloc::backpointers::backpointer_get_key;
use crate::btree::bkey::{pos, BkeyI, BkeySC, BkeyV, BposFields, POS_MIN};
use sum_refinements::Form;
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags,
                         CommitFlags, TransAttempt};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::WbMaybeFlush;
use crate::util::errno::Errno;
use crate::data::ec::format::Stripe;
use crate::alloc::write_point::WritePointSpecifier;
use crate::btree::bbpos::Bbpos;
use crate::data::extents::ReadFlags;
use crate::data::reconcile::FsReconcile;
use crate::data::reconcile::format::{ReconcileWorkId, ReconcileWorkId as w};
use crate::data::update::{DataUpdateOpts, DataUpdateType};
use crate::opts::IoOpts;
use crate::data::ec::repair::{stripe_open, stripe_repair, RepairRound, StripeRepair};
use crate::data::moving::{key_sectors, BucketMoves, Moving, MovingCtxt, MovingRef, MovingShared};
use crate::data::ptrs::{BkeyVPtrs, Ptrs, PtrsMut};
use crate::data::reconcile::needs_reconcile::update_reconcile_opts;
use crate::data::reconcile::plan::{move_err_parks, park, pending_mod, plan, ParkReason, Plan};
use crate::data::reconcile::scan::ScanCookie;
use crate::data::reconcile::trigger::{rb_work_to_data_pos, reconcile_bp_get_key,
    SetNeedsReconcileCtx};
use crate::errcode::{BchError, Errcode, Errcode as err};
use crate::fs::{Fs, FsFlag, WriteRef};
use crate::data::reconcile::trigger::PerSnapshotIoOpts;
use crate::posix::inode_opts::get_io_opts;
use crate::debug::trace::events;
use crate::{prt, message, ratelimit, warn_once, SPOS_MAX};
use crate::util::alloc::{kbox_new, KBox, Vec};
use crate::util::rcu::read_lock;
use crate::util::backtrace::prt_thread_backtrace;
use crate::data_structures::cuckoo::Cuckoo;
use crate::os::kernel::{cond_resched, WRITE};
use crate::os::time::{Instant, Monotonic};
use crate::os::kthread::{self, Daemon};
use crate::os::power_supply::{self, PowerNotifier};
use crate::util::backref::BackRef;
use crate::util::par::{self, Backend};
use crate::util::place::{Contained, PlacedDrop};
use crate::util::{HumanReadable, ToText, Printbuf};
use crate::util::task::{requeue, MakeTask, Resume, Spawn, UninitSlot};
use crate::os::workqueue::Queue;
use crate::util::alloc::Global;
use crate::util::refcount::TryRefcount;
use crate::util::turns::Turn;
use core::pin::Pin;
use cstruct_macros::in_place;
use pin_init::{pin_data, pin_init};
use core::cell::Cell;
use core::ops::ControlFlow;
use core::sync::atomic::Ordering::Relaxed;
use crate::format::{Bpos, Btree, MetadataVersion, Backpointer, Set};

/// A scan reconcile's asked for - of what, and for a device's or an
/// inode's, which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileScan {
    Fs,
    Metadata,
    Pending,
    Stripes,
    Device(u32),
    Inum(u64),
}

impl Fs {
    /// Whether reconcile may run: not read-only, enabled, and if it's only to
    /// run on AC, not on battery.
    pub fn reconcile_enabled(&self) -> bool {
        let o = self.opts();
        !o.read_only.get() && o.reconcile_enabled.get() &&
            !(o.reconcile_on_ac_only.get() && self.reconcile.on_battery.load(Relaxed))
    }
}

// ── Phases ───────────────────────────────────────────────────────────────

crate::module_param! {
    pub(crate) static reconcile_hold_work: bool = false;
    perm = 0o644, desc = "Reconcile scans, but does no work until released and kicked";
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PhaseKind {
    Scan,
    Btree,
    Phys,
    Normal,
}

impl PhaseKind {
    fn name(self) -> &'static str {
        match self {
            PhaseKind::Scan   => "scan",
            PhaseKind::Btree  => "btree",
            PhaseKind::Phys   => "phys",
            PhaseKind::Normal => "normal",
        }
    }
}

/// A walk of @btree from @start to @end, for work of @priority.
pub struct Phase {
    kind:     PhaseKind,
    priority: ReconcileWorkId,
    btree:    Btree,
    start:    Bpos,
    end:      Bpos,
}

impl Phase {
    /// Work waiting on a configuration change: walked only after a pending scan.
    fn is_pending(&self) -> bool {
        self.priority == w::pending
    }

    fn held(&self) -> bool {
        self.kind != PhaseKind::Scan && reconcile_hold_work.get()
    }
}

/// Work id @priority's btree node backpointers, in reconcile_scan.
const fn btree_phase(priority: ReconcileWorkId) -> Phase {
    Phase { kind: PhaseKind::Btree, priority, btree: Btree::reconcile_scan,
            start: pos(priority.0 as u64, 0), end: pos(priority.0 as u64, u64::MAX) }
}

const fn walk_phase(kind: PhaseKind, priority: ReconcileWorkId, btree: Btree) -> Phase {
    Phase { kind, priority, btree, start: POS_MIN, end: SPOS_MAX }
}

static PHASES: [Phase; 9] = [
    // scan cookies, at inode 0
    Phase { kind: PhaseKind::Scan, priority: w::hipri, btree: Btree::reconcile_scan,
            start: POS_MIN, end: pos(0, u64::MAX) },

    btree_phase(w::hipri),
    // work in the phys btrees is in the logical ones too: phys first, then
    // what's left, data on SSDs
    walk_phase(PhaseKind::Phys,   w::hipri,  Btree::reconcile_hipri_phys),
    walk_phase(PhaseKind::Normal, w::hipri,  Btree::reconcile_hipri),

    btree_phase(w::normal),
    walk_phase(PhaseKind::Phys,   w::normal, Btree::reconcile_work_phys),
    walk_phase(PhaseKind::Normal, w::normal, Btree::reconcile_work),

    btree_phase(w::pending),
    walk_phase(PhaseKind::Normal, w::pending, Btree::reconcile_pending),
];

// ── Status ───────────────────────────────────────────────────────────────

/// What the thread is doing, as sysfs shows it.
#[derive(Clone, Copy)]
pub enum Status {
    /// In a pass: in @phase - None between phases - at @pos.
    Running { phase: Option<&'static Phase>, pos: Bpos },
    /// Waiting for the write io clock to reach @iotime_end, from
    /// @iotime_start - since @since - or a kick.
    Waiting { iotime_start: u64, iotime_end: u64, since: Instant<Monotonic> },
}

impl Status {
    pub const fn new() -> Self {
        Status::Waiting { iotime_start: 0, iotime_end: 0, since: pin_init::zeroed() }
    }
}

fn set_status(fs: &Fs, s: Status) {
    fs.reconcile.status.write(|st| *st = s);
}

// ── Work entries ─────────────────────────────────────────────────────────

/// How many entries a buffered phase reads ahead.
const WORK_BUF_NR: usize = 1024;

/// The entries a buffered phase has read ahead and not yet done: positions in
/// its work btree, in order.
struct WorkBuf {
    pos:  Vec<Bpos>,
    next: usize,
}

impl WorkBuf {
    fn new() -> Result<Self, BchError> {
        Ok(WorkBuf { pos: Vec::with_capacity(WORK_BUF_NR)?, next: 0 })
    }

    fn clear(&mut self) {
        self.pos.clear();
        self.next = 0;
    }

    /// The next entry, from @work_pos up to @end: a batch read once the last's
    /// done, and @work_pos moved past it - next_reconcile_entry().
    fn next(&mut self, trans: &TransGuard<'_>, work_pos: &mut Bbpos, end: Bpos)
        -> Result<Option<Bpos>, BchError>
    {
        if self.next == self.pos.len() {
            self.clear();

            let fs = trans.fs();
            let flags = if work_pos.btree.has_snapshots() { BtreeIterFlags::ALL_SNAPSHOTS } else { BtreeIterFlags::empty() };
            let mut iter = BtreeIter::new(trans, work_pos.btree, work_pos.pos, BtreeIterFlags::PREFETCH | flags);

            iter.for_each_max(trans, end, |t, iter, k| {
                fs.reconcile.progress.update(t, iter)?;

                // leftover scan cookies from rebalance, from before the
                // reconcile upgrade
                if !k.is::<Set>() {
                    return Ok(ControlFlow::Continue(()));
                }

                self.pos.push(k.k.p.into()).expect("room: WORK_BUF_NR reserved");
                work_pos.pos = iter.pos().successor();
                Ok(if self.pos.len() == WORK_BUF_NR { ControlFlow::Break(()) } else { ControlFlow::Continue(()) })
            })?;
        }

        let p = self.pos.get(self.next).copied();
        self.next += usize::from(p.is_some());
        Ok(p)
    }
}

/// The first key in @btree from @start to @end that @decode takes - a key at
/// a time, as what's done to one changes the next - and its position.
fn next_key<T>(trans: &TransGuard<'_>, btree: Btree, start: Bpos, end: Bpos,
               mut decode: impl FnMut(BkeySC<'_>) -> Option<T>) -> Result<Option<(Bpos, T)>, BchError>
{
    let mut iter = BtreeIter::new(trans, btree, start, BtreeIterFlags::PREFETCH);
    iter.for_each_max(trans, end, |_, _, k| Ok(match decode(k) {
        Some(v) => ControlFlow::Break(Some((k.k.p.into(), v))),
        None    => ControlFlow::Continue(()),
    }))
}

/// next_key(), in the caller's attempt @t: its keys skipped in that attempt,
/// and the one found still locked in it.
fn next_key_in<T>(t: &TransAttempt<'_>, btree: Btree, start: Bpos, end: Bpos,
                  mut decode: impl FnMut(BkeySC<'_>) -> Option<T>) -> Result<Option<(Bpos, T)>, BchError>
{
    let mut iter = BtreeIter::new(t, btree, start, BtreeIterFlags::PREFETCH);
    let mut found = None;
    iter.find_max_norestart(t, end, |_, k| {
        found = decode(k).map(|v| (k.k.p.into(), v));
        Ok(found.is_some())
    })?;
    Ok(found)
}

// ── Stripes ──────────────────────────────────────────────────────────────

/// The parked stripes, by index: FsReconcile.stripes_pending.
pub type StripesPending = Cuckoo;

impl Fs {
    fn stripe_parked(&self, idx: u64) -> bool {
        self.reconcile.stripes_pending.contains(&idx)
    }

    /// Something changed that might let a parked stripe's repair succeed:
    /// data moved, copygc freed buckets, or the devices or options changed.
    /// The set is small, and a stripe that still can't be repaired parks
    /// again: retry them all.
    fn stripes_unpark(&self) {
        self.reconcile.stripes_pending.clear();
    }
}

/// Repair stripe @k, at @t: a task on @ctxt's run queue, unless it's parked or
/// being repaired already - or the filesystem's going read-only.
fn reconcile_stripe(ctxt: &Moving<'_>, t: &TransAttempt<'_>, k: BkeySC<'_>) -> Result<(), BchError> {
    let fs = t.fs();
    // a write buffer race
    let Some(s) = k.arm::<Stripe>().filter(|s| s.v().needs_reconcile()) else { return Ok(()) };
    let idx = s.k.p.offset;
    if fs.stripe_parked(idx) || fs.stripe_is_open(idx) {
        return Ok(());
    }
    let Some(write) = fs.writes.tryget() else { return Ok(()) };

    let sectors = u64::from(s.v().sectors.get()) * u64::from(s.v().nr_blocks);
    fs.event_add_trace(events::reconcile_stripe, sectors, |out| write!(out, "{}", s.to_text(fs)));

    let moving = ctxt.shared();
    let slot = t.allocate_dropping_locks(|| {
        moving.updates_reserve()?;
        Ok(UninitSlot::new(Global)?)
    }).map_err(|e| if e.matches(Errno::ENOMEM) { fs.err(Errcode::ENOMEM_stripe_repair_task) } else { e })?;

    let Ok(slot) = slot.init(pin_init!(StripeRepairTask { fs: write, idx, moves <- BucketMoves::new() }));
    slot.start_held(moving.get(), |m| Spawn::SingleThreadQueue(m.runq()), fs.tasks(), MakeStripeRepair);
    Ok(())
}

/// A stripe repair's task's home: the write ref its moves and rebuild need,
/// and the moves it's issued, each holding a ref till its update's done.
#[pin_data]
struct StripeRepairTask {
    fs:    WriteRef,
    idx:   u64,
    #[pin]
    moves: BucketMoves,
}

struct MakeStripeRepair;

impl MakeTask<StripeRepairTask, MovingRef> for MakeStripeRepair {
    type Fut<'h> = StripeRepairFut<'h>;

    fn make<'h>(self, m: &'h MovingRef, r: Pin<&'h mut StripeRepairTask>) -> StripeRepairFut<'h>
        where StripeRepairTask: 'h, MovingRef: 'h, Self: 'h
    {
        stripe_repair_task(m, r.into_ref().get_ref(), m.task_issue())
    }
}

/// Stripe @r.idx repaired - held open throughout, round after round, each
/// waiting out its moves - until it's done, or a round's moves moved nothing.
/// Then if one failed for want of space or devices, or it's a lower waiting on
/// its misfits, it's parked; if not it's left for a later pass. Passing @_done lets a flush of the context go on.
#[in_place(StripeRepairFut)]
async fn stripe_repair_task<'h>(m: &'h MovingRef, r: &'h StripeRepairTask, _done: Turn<'h>) {
    let (fs, idx): (&Fs, u64) = (&r.fs, r.idx);

    let Ok(Some(mut h)) = stripe_open(&crate::btree_trans!(fs), idx) else { return };
    let (mut last_live, mut last_parks) = (None, None);

    loop {
        // a transaction held across the wait would make the task's future !Send
        let ret = {
            let trans = crate::btree_trans!(fs);
            stripe_repair(&RepairRound { trans: &trans, moving: m, moves: &r.moves }, h, last_live)
        };
        // whatever came of the round, the moves it issued: the home's drop
        // asserts none are out
        moves_done(m, &r.moves).await;

        match ret {
            Ok(StripeRepair::Narrowing { h: held, live, parks }) => {
                (h, last_live, last_parks) = (held, Some(live), parks);
            }
            Ok(StripeRepair::Done) => return,
            Ok(StripeRepair::Waiting) => {
                let _ = fs.reconcile.stripes_pending.insert(idx);
                return;
            }
            Ok(StripeRepair::NoProgress) => {
                if let Some(e) = last_parks {
                    stripe_park(fs, idx, e);
                }
                return;
            }
            Err(e) if e.matches(Errno::EROFS) => return,
            Err(e) => return stripe_park(fs, idx, e),
        }
    }
}

/// Until every move issued into @moves is done: polled on the run queue's
/// events, which each completion wakes - resumed off the run queue, as being
/// dispatched there wakes them too: this wait, and every other task's, the
/// wake nested in the one that dispatched it. Back on the run queue once
/// they're done.
async fn moves_done(m: &MovingShared, moves: &BucketMoves) {
    let runq = m.runq();
    let events = runq.events();
    loop {
        let seen = events.snapshot();
        if moves.drained() {
            break;
        }
        events.wait_async(seen, Resume::queue(Queue::system_dfl())).await;
    }
    requeue(Resume::single_thread_queue(runq)).await;
}

/// Park stripe @idx, for @e: see the top of the file. If it can't be - no
/// memory - it's tried again next pass, as it would have been. Not inlined:
/// the repair task's rare path.
#[cold]
#[inline(never)]
fn stripe_park(fs: &Fs, idx: u64, e: BchError) {
    let mut msg = ratelimit!(fs.log()).msg();
    write!(msg, "error repairing stripe {idx}, leaving it till something changes: {e}");
    let _ = fs.reconcile.stripes_pending.insert(idx);
}

// ── Walking work entries ─────────────────────────────────────────────────

/// What a walk of work entries carries from step to step - the reconcile
/// thread's, for a pass, and each phys thread's: its moving context, and the
/// state its steps share.
struct Walker<'a, 'f> {
    ctxt:         &'a MovingCtxt<'f>,
    work:         WorkBuf,
    s:            PerSnapshotIoOpts,
    last_flushed: WbMaybeFlush,
}

/// What do_reconcile() traces for a key: the move it started, if it did.
type Moved = Option<(IoOpts, DataUpdateOpts)>;

/// The iterator flags for reconciling a key in @btree: getting a stripe's
/// handle needs it intent locked, so the stripe trigger can't delete the
/// stripe meanwhile.
fn stripe_intent(btree: Btree) -> BtreeIterFlags {
    if btree == Btree::stripes { BtreeIterFlags::INTENT } else { BtreeIterFlags::empty() }
}

/// The trace a key's done with, @what for the event's message.
fn trace_moved(out: &mut Printbuf, fs: &Fs, what: impl FnOnce(&mut Printbuf), moved: &Moved) {
    write!(out, "\n");
    what(out);
    if let Some((opts, d)) = moved {
        write!(out, "\n");
        fs.data_update_opts_to_text(out, opts, d);
    }
}

impl<'a, 'f> Walker<'a, 'f> {
    fn new(ctxt: &'a MovingCtxt<'f>) -> Result<Self, BchError> {
        Ok(Walker {
            ctxt,
            work:         WorkBuf::new()?,
            s:            PerSnapshotIoOpts::new(ctxt.trans().fs()),
            last_flushed: WbMaybeFlush::deferring(),
        })
    }

    /// Reconcile @k, a copy of the key at @iter, @level - from work entry
    /// @work, read from @read_dev if it's a phys phase's: its reconcile
    /// options brought up to date and committed, then its plan carried out.
    /// __do_reconcile_extent().
    fn key(&mut self, t: &TransAttempt<'f>, work: Bbpos, iter: &mut BtreeIter<'_>, level: u32,
           k: BkeySC<'_>, read_dev: Option<u32>) -> Result<Moved, BchError>
    {
        let ctxt = self.ctxt;
        // a scan may have left it counting into scan_stats
        ctxt.set_stats(&ctxt.trans().fs().reconcile.work_stats);

        if k.is::<Stripe>() {
            return reconcile_stripe(ctxt, t, k).map(|()| None);
        }
        if !k.is::<PtrsMut>() {
            return Ok(None);
        }

        let fs = t.fs();

        let opts = get_io_opts(t, Some(&mut self.s), k)?;
        update_reconcile_opts(t, Some(&mut self.s), &opts, iter, level, k,
                              SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other)?;

        // The reconcile opts are committed here, not carried into the data
        // update: move_extent() unlocks to start the IO, and past that the
        // attempt has no commit left to make.
        //
        // Not commit_lazy(), which signals success as
        // transaction_restart_commit: the phys phase walks the backpointers
        // btree, and a write buffer btree walk can't see the keys its own
        // commit just buffered - so the restart would find the same work at
        // the same position, forever.
        //
        // A commit invalidates keys peek() handed out, but @k is a copy.
        t.commit(Some(&DiskReservation::new(fs)), CommitFlags::NO_ENOSPC)?;

        let mut d = match plan(t, k, &opts)? {
            Plan::Nothing   => return Ok(None),
            Plan::Park(why) => return park(t, iter, level, k, why).map(|()| None),
            Plan::Move(d)   => d,
        };
        if let Some(dev) = read_dev {
            d.read_dev = dev;
            d.read_flags = ReadFlags::soft_require_read_device;
        }

        if work.btree == Btree::reconcile_pending {
            match t.can_do_data_update(&opts, &d, k, None) {
                Ok(()) => {}
                // still can't: it stays parked
                Err(e) if move_err_parks(e) => {
                    let why = ParkReason::MoveFailed { err: e, opts: &opts, data_opts: &d };
                    return park(t, iter, level, k, why).map(|()| None);
                }
                Err(e) if e.is_restart() || e.matches(err::data_update_fail_space_coming) => return Err(e),
                // not now, but not the configuration: nothing else walks the
                // pending list, so the normal phases retry it
                Err(_) => return pending_mod(t, iter, level, k, false).map(|()| None),
            }

            // The pending list is in logical inode:offset order, but data on
            // spinning rust wants device LBA order: off the pending list, for
            // the phys phase to find
            if k.arm::<Ptrs>().is_some_and(|kp| kp.ptrs(fs).any(|p| fs.dev_rotational(p.dev().into()))) {
                return pending_mod(t, iter, level, k, false).map(|()| None);
            }
        }

        let sectors = key_sectors(fs, k);
        let ret = ctxt.move_extent(t, None, &opts, &d, iter, level, k, None);
        if !matches!(&ret, Err(e) if e.is_restart()) {
            ctxt.stats().walked(iter, sectors);
        }
        match ret {
            Ok(()) => {}
            Err(e) if e.is_restart() || e.matches(err::data_update_fail_space_coming) => return Err(e),
            Err(e) if move_err_parks(e) => {
                park(t, iter, level, k, ParkReason::MoveFailed { err: e, opts: &opts, data_opts: &d })?;
            }
            Err(e) => {
                warn_once!(!(e.matches(Errno::EROFS) ||
                             e.matches(Errno::ENOMEM) ||
                             e.matches(err::snapshot) ||
                             e.matches(err::data_update_fail_no_snapshot) ||
                             e.matches(err::data_update_fail_in_flight) ||
                             e.matches(err::freelist_empty) ||
                             e.matches(err::open_buckets_empty)),
                           fs, "unhandled error from move_extent: {e}");
                // skip it, and go on - off the pending list, as above
                if work.btree == Btree::reconcile_pending && !e.matches(Errno::EROFS) {
                    pending_mod(t, iter, level, k, false)?;
                }
            }
        }
        Ok(Some((opts, d)))
    }

    /// Work entry @work in a logical work btree: do_reconcile_extent().
    fn extent(&mut self, t: &TransAttempt<'f>, work: Bbpos) -> Result<(), BchError> {
        let fs = t.fs();
        let data_pos = rb_work_to_data_pos(work.pos);

        let mut iter = BtreeIter::new(t, data_pos.btree, data_pos.pos,
                                      BtreeIterFlags::ALL_SNAPSHOTS | stripe_intent(data_pos.btree));
        let Some(k) = iter.peek_slot(t)? else { return Ok(()) };
        let copy = BkeyBuf::from_key(k);
        let k = BkeySC::from(&copy);

        // as_ref(): ? would copy the result's payload into a second stack slot
        let moved = self.key(t, work, &mut iter, 0, k, None);
        let moved = moved.as_ref()?;

        fs.event_add_trace(events::reconcile_data, k.k.size.into(), |out| {
            trace_moved(out, fs, |out| write!(out, "{}", k.to_text(fs)), moved);
        });
        Ok(())
    }

    /// Work entry @work in a phys work btree - a backpointer, on device
    /// work.pos.inode: do_reconcile_extent_phys().
    fn extent_phys(&mut self, t: &TransAttempt<'f>, work: Bbpos) -> Result<(), BchError> {
        let fs = t.fs();
        let mut bp_iter = BtreeIter::new(t, Btree::backpointers, work.pos, BtreeIterFlags::empty());
        // none: a write buffer race
        let Some(bp) = bp_iter.peek_slot(t)?.and_then(BkeyI::<Backpointer>::from_key) else { return Ok(()) };

        if fs.dev_rcu(work.pos.inode as u32, &read_lock())
            .is_some_and(|ca| fs.data_update_in_flight(ca, work.pos, DataUpdateType::reconcile)) {
            return Ok(());
        }

        let mut iter = BtreeIter::uninit(t.trans());
        let Some((_, k)) = backpointer_get_key(t, BkeySC::from(&bp), &mut iter, stripe_intent(bp.v.target().btree),
                                               self.last_flushed.borrow())? else { return Ok(()) };
        let copy = BkeyBuf::from_key(k);
        let k = BkeySC::from(&copy);

        // as_ref(), as in extent()
        let moved = self.key(t, work, &mut iter, bp.v.level.into(), k, Some(work.pos.inode as u32));
        let moved = moved.as_ref()?;

        fs.event_add_trace(events::reconcile_phys, k.k.size.into(), |out| {
            trace_moved(out, fs, |out| write!(out, "{}\n{}", BkeySC::<Backpointer>::from(&bp).to_text(fs),
                                              k.to_text(fs)), moved);
        });
        Ok(())
    }

    /// Btree node backpointer @bp, at work entry @work: do_reconcile_btree().
    fn btree(&mut self, t: &TransAttempt<'f>, work: Bbpos, bp: &BkeyI<Backpointer>)
        -> Result<(), BchError>
    {
        let fs = t.fs();
        let mut iter = BtreeIter::uninit(t.trans());
        // as_ref(), as in extent()
        let copy = reconcile_bp_get_key(t, &mut iter, BkeySC::from(bp));
        let Some(copy) = copy.as_ref()? else { return Ok(()) };
        let k = BkeySC::from(copy);

        let moved = self.key(t, work, &mut iter, bp.v.level.into(), k, None);
        let moved = moved.as_ref()?;

        fs.event_add_trace(events::reconcile_btree, fs.btree_sectors().into(), |out| {
            trace_moved(out, fs, |out| write!(out, "{}", k.to_text(fs)), moved);
        });
        Ok(())
    }
}

// ── Phys: a thread per rotational device ─────────────────────────────────

/// Phase @phase's work on device @dev, in its own moving context, until it's
/// done - or anything fails: the next pass tries again. reconcile_phys_dev().
fn phys_dev(fs: &Fs, phase: &Phase, dev: u32) -> Result<(), BchError> {
    let ctxt = MovingCtxt::new(fs, &fs.reconcile.work_stats, WritePointSpecifier::RECONCILE, true,
                               Some(&fs.reconcile.thread))?;
    let mut walker = Walker::new(&ctxt)?;
    let mut work_pos = Bbpos { btree: phase.btree, pos: pos(dev.into(), 0) };
    let running = || ctxt.ratelimit().is_ok() && fs.reconcile_enabled() && !fs.flags.get(FsFlag::going_ro) &&
        !phase.held();

    while running() {
        let trans = ctxt.trans();

        let Ok(Some(p)) = walker.work.next(trans, &mut work_pos, pos(dev.into(), u64::MAX)) else { break };
        if p.inode != u64::from(dev) {
            break;
        }

        let work = Bbpos { btree: work_pos.btree, pos: p };
        if trans.lockrestart_do(|t| walker.extent_phys(t, work)).is_err() {
            break;
        }
    }
    Ok(())
}

/// Phase @phase, a phys phase: a freezable kthread per rotational device -
/// not a work item: the freezer can only stop a work item between items,
/// and this runs for a whole pass, waiting on moves the freezer has already
/// stopped. A kthread is frozen in place in its move waits, like the other
/// movers. A device's that can't start is reported, and the rest go on:
/// do_reconcile_phys().
fn reconcile_phys(fs: &Fs, phase: &'static Phase) -> Result<(), BchError> {
    let devs: Vec<u32> = Vec::try_from_iter(fs.members()
        .filter(|ca| ca.mi.rotational() && ca.is_online())
        .map(|ca| u32::from(ca.dev_idx)))?;
    let name = fs.name().to_str().unwrap_or("?");

    par::scope_freezable(Backend::Kthreads, fs.tasks(), |sc| {
        for &dev in devs.iter() {
            sc.spawn(format_args!("bch-reconcile/{name}:{dev}"), move || {
                if let Err(e) = phys_dev(fs, phase, dev) {
                    fs.log().err(message!("reconcile phys thread for device {dev}: {e}"));
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}

// ── A pass ───────────────────────────────────────────────────────────────

/// The thread's, across passes.
struct Reconciler<'f, 'm> {
    fs:   &'f Fs,
    me:   &'m Daemon,
    ctxt: MovingCtxt<'f>,
    /// copygc's run count when parked stripes were last let go, for freed space
    copygc_runs_unparked: Cell<u32>,
}

/// A pass's own: do_reconcile()'s reconcile_pass.
struct Pass<'a, 'f> {
    w:               Walker<'a, 'f>,
    /// The kicks seen when the phases last started: a kick since starts
    /// them over
    kick:            u32,
    /// A pending scan's, found in the scan phase: the pending phases run
    /// only with one, and complete it after
    pending:         Option<ScanCookie>,
    sectors_scanned: u64,
    copygc_runs:     u32,
}

/// Why the phases stopped short, most final first.
#[derive(Clone, Copy)]
enum Interrupt {
    /// Ratelimited - which a stop is too - going read-only, or work held:
    /// the pass ends.
    Stopped,
    /// Reconcile disabled, or on battery: the phases wait until it isn't.
    Disabled,
    /// Kicked, for new work: the phases start over.
    Kicked,
}

impl<'f> Reconciler<'f, '_> {
    /// What stops a phase, if anything, given the kicks seen when the phases
    /// started.
    fn interrupted(&self, kick: u32) -> Option<Interrupt> {
        if self.ctxt.ratelimit().is_err() || self.fs.flags.get(FsFlag::going_ro) {
            Some(Interrupt::Stopped)
        } else if !self.fs.reconcile_enabled() {
            Some(Interrupt::Disabled)
        } else if self.me.kicked_since(kick) {
            Some(Interrupt::Kicked)
        } else {
            None
        }
    }

    /// The scan phase's entry: a requested scan, done.
    fn scan_step(&self, p: &mut Pass<'_, 'f>, cookie: ScanCookie) -> Result<(), BchError> {
        if cookie.scan == ReconcileScan::Pending {
            p.pending = Some(cookie);
        }
        // what retries pending work - a device added, resized, its state or
        // label changed - and an option change may change a parked lower's
        self.fs.stripes_unpark();

        /*
         * A scan is for options that changed: what was cached before it - a
         * scan of the same cookie before a kick restarted the phases, say -
         * is no good to it, nor to the work after it
         */
        p.w.s = PerSnapshotIoOpts::new(self.fs);

        match cookie.run(&self.ctxt, &mut p.w.s, &mut p.w.last_flushed) {
            Err(e) if e.is_restart() => panic!("transaction restart out of a reconcile scan: {e}"),
            ret => p.sectors_scanned += ret?,
        }
        Ok(())
    }

    /// Walk keyed phase @phase until it's done or interrupted:
    /// do_reconcile_phase_iter(). A step that restarts, or waits for copygc,
    /// reads its entry again - but a buffered phase's, which it's taken.
    fn phase_walk(&self, p: &mut Pass<'_, 'f>, phase: &'static Phase) -> Result<(), BchError> {
        let fs = self.fs;
        let mut work_pos = Bbpos { btree: phase.btree, pos: phase.start };
        let (freelist, copygc) = (&fs.allocator.freelist_events, &fs.copygc);

        while self.interrupted(p.kick).is_none() && !phase.held() {
            let trans = self.ctxt.trans();
            let freed = freelist.snapshot();

            let ret = match phase.kind {
                PhaseKind::Scan => {
                    let next = next_key(trans, phase.btree, work_pos.pos, phase.end, |k| ScanCookie::from_key(fs, k))?;
                    let Some((at, cookie)) = next else { return Ok(()) };
                    work_pos.pos = at;
                    set_status(fs, Status::Running { phase: Some(phase), pos: at });
                    self.scan_step(p, cookie)
                }
                // The backpointer is checked against its node's pointer in the
                // attempt that read it, its reconcile_scan leaf still locked: a
                // node rewrite deletes it there, and can't land in between
                PhaseKind::Btree => match trans.lockrestart_do(|t| {
                    let next = next_key_in(t, phase.btree, work_pos.pos, phase.end, BkeyI::<Backpointer>::from_key)?;
                    let Some((at, bp)) = next else { return Ok(None) };
                    work_pos.pos = at;
                    set_status(fs, Status::Running { phase: Some(phase), pos: at });
                    p.w.btree(t, work_pos, &bp).map(Some)
                }) {
                    Ok(None) => return Ok(()),
                    r => r.map(|_| ()),
                },
                PhaseKind::Normal => {
                    let Some(at) = p.w.work.next(trans, &mut work_pos, phase.end)? else { return Ok(()) };
                    work_pos.pos = at;
                    set_status(fs, Status::Running { phase: Some(phase), pos: at });
                    trans.lockrestart_do(|t| p.w.extent(t, work_pos))
                }
                PhaseKind::Phys => unreachable!("a phys phase is walked by its threads"),
            };

            match ret {
                // until a bucket's freed since the step looked, or a copygc
                // run ends - which may have changed whether space is coming
                Err(e) if e.matches(err::data_update_fail_space_coming) => {
                    trans.unlock_long();
                    if e.matches(err::data_update_fail_space_coming_discard) {
                        fs.discards_await();
                    }
                    self.me.sleep_until_on_either(freelist, &copygc.run_done, || {
                        freelist.snapshot() != freed || copygc.run_count.get() != p.copygc_runs
                    });
                    p.copygc_runs = copygc.run_count.get();
                    continue;
                }
                Err(e) if e.is_restart() => continue,
                // the pass looks again, and waits
                Err(e) if e.matches(err::reconcile_scan_stop) => return Ok(()),
                Err(e) => return Err(e),
                Ok(()) => {}
            }

            work_pos.pos = if work_pos.btree.has_snapshot_field() {
                work_pos.pos.successor()
            } else {
                work_pos.pos.nosnap_successor()
            };
        }
        Ok(())
    }

    /// Run phase @phase, from its start.
    fn phase(&self, p: &mut Pass<'_, 'f>, phase: &'static Phase) -> Result<(), BchError> {
        let fs = self.fs;
        set_status(fs, Status::Running { phase: Some(phase), pos: phase.start });

        if matches!(phase.kind, PhaseKind::Normal | PhaseKind::Phys) {
            fs.reconcile.progress.init_masks(fs, None, phase.btree.into(), crate::Btrees::empty());
        }

        let _ = self.ctxt.trans().write_buffer_flush_sync();

        if phase.kind == PhaseKind::Phys {
            self.ctxt.trans().unlock_long();
            return reconcile_phys(fs, phase);
        }
        self.phase_walk(p, phase)
    }

    /// One pass through the phases - started over if it's kicked meanwhile -
    /// then a wait, if it found nothing to do: do_reconcile().
    /// Out of line, and boxed: the walker's buffers are in no frame the
    /// pass's moves run under.
    #[inline(never)]
    fn new_pass(&self) -> Result<KBox<Pass<'_, 'f>>, BchError> {
        Ok(kbox_new(Pass {
            w:               Walker::new(&self.ctxt)?,
            kick:            self.me.kick_snapshot(),
            pending:         None,
            sectors_scanned: 0,
            copygc_runs:     self.fs.copygc.run_count.get(),
        })?)
    }

    fn pass(&self) -> Result<(), BchError> {
        let fs = self.fs;
        let mut p = self.new_pass()?;

        let work_stats = &fs.reconcile.work_stats;
        work_stats.reset();
        self.ctxt.flush_all();
        set_status(fs, Status::Running { phase: None, pos: POS_MIN });

        let ret = self.phases(&mut p);

        // Data that moved this pass - converted to EC, say - may have freed
        // the space a parked stripe needs. Parked stripes were skipped, so
        // this is never their own retries feeding each other
        if work_stats.sectors_moved() != 0 {
            fs.stripes_unpark();
        }

        if ret.is_ok() && !self.me.should_stop() && work_stats.sectors_seen() == 0 &&
            p.sectors_scanned == 0 && !self.me.kicked_since(p.kick)
        {
            self.ctxt.flush_all();
            self.ctxt.trans().unlock_long();
            wait(fs, self.me, p.kick);
        }

        if let Err(e) = &ret {
            if !e.matches(Errno::EROFS) {
                fs.log().err(message!("do_reconcile(): error {e}"));
            }
        }
        ret
    }

    /// The phases, until they're got through: completing the pending scan, if
    /// they ran its phases.
    fn phases(&self, p: &mut Pass<'_, 'f>) -> Result<(), BchError> {
        let fs = self.fs;

        loop {
            // a kick during the last try starts us over here, and what we
            // compare against after
            p.kick = self.me.kick_snapshot();

            let why = match self.interrupted(p.kick) {
                None => self.run_phases(p)?,
                why  => why,
            };

            match why {
                None => {
                    if let Some(cookie) = p.pending.take() {
                        cookie.complete(self.ctxt.trans())?;
                    }
                    set_status(fs, Status::Running { phase: None, pos: POS_MIN });
                    return Ok(());
                }
                Some(Interrupt::Stopped) => return Ok(()),
                Some(Interrupt::Disabled) => {
                    self.ctxt.flush_all();
                    self.me.sleep_until(|| fs.reconcile_enabled());
                    if self.me.should_stop() {
                        return Ok(());
                    }
                }
                Some(Interrupt::Kicked) => {}
            }
        }
    }

    /// The phases, once through: what interrupted them, if anything did.
    fn run_phases(&self, p: &mut Pass<'_, 'f>) -> Result<Option<Interrupt>, BchError> {
        // copygc may have freed the buckets a parked stripe needed
        let runs = self.fs.copygc.run_count.get();
        if self.copygc_runs_unparked.replace(runs) != runs {
            self.fs.stripes_unpark();
        }

        for phase in &PHASES {
            if phase.held() {
                return Ok(Some(Interrupt::Stopped));
            }

            // The pending phases run only when something requested a pending
            // scan - they're last, so that's the phases through
            if phase.is_pending() && p.pending.is_none() {
                return Ok(None);
            }

            self.phase(p, phase)?;
            p.w.work.clear();

            if let Some(why) = self.interrupted(p.kick) {
                return Ok(Some(why));
            }
            // what this phase started, done before the next
            self.ctxt.flush_all();
        }
        Ok(None)
    }
}

/// Whether there's high priority work - evacuating, rereplicating - which
/// doesn't wait.
fn hipri_work_pending(fs: &Fs) -> bool {
    accounting::read(fs, accounting::ReconcileWork {
        type_: ReconcileType::high_priority.into(),
    }) != Default::default()
}

/// Wait, after a pass with nothing to do: for the write io clock to reach a
/// sixty-fourth of the smallest RW device's capacity - 64MiB of writes, with
/// none - or a kick. reconcile_wait().
fn wait(fs: &Fs, me: &Daemon, kick: u32) {
    if hipri_work_pending(fs) && !reconcile_hold_work.get() {
        cond_resched();
        return;
    }

    let clock = &fs.io_clock[WRITE];
    let now = clock.now.load(Relaxed) as u64;
    let capacity = match fs.min_rw_member_capacity() {
        u64::MAX => 128 * 2048,
        c => c,
    };
    let iotime_end = now + (capacity >> 6);

    let status = match fs.reconcile.status.read() {
        Status::Waiting { iotime_start, since, .. } => Status::Waiting { iotime_start, iotime_end, since },
        Status::Running { .. } => Status::Waiting { iotime_start: now, iotime_end, since: Instant::now() },
    };
    set_status(fs, status);

    clock.wait_until(iotime_end, me, kick);
}

// ── The thread ───────────────────────────────────────────────────────────

/// The reconcile thread: passes until it's stopped, or one fails.
fn thread(fs: &Fs, me: &Daemon) -> Result<(), BchError> {
    kthread::set_freezable();

    // Data moves can't run until check_snapshots has completed, and
    // snapshot_is_ancestor() is available - and until the logged ops we could
    // start ourselves (stripe creation) have been resumed, or recovery would
    // resume ours while we're running them.
    let ready = || fs.recovery.runner.pass_done.get() > RecoveryPass::resume_logged_ops_early;
    me.sleep_until(ready);
    if me.should_stop() {
        return Ok(());
    }

    // work parked till a device was back, and it is: mounted with it
    if fs.unpark_marked() {
        fs.request_scan(ReconcileScan::Pending, true)?;
        fs.unpark_marks_clear();
    }

    let ctxt = MovingCtxt::new(fs, &fs.reconcile.work_stats, WritePointSpecifier::RECONCILE,
                               true, Some(me))?;
    let r = Reconciler { fs, me, ctxt, copygc_runs_unparked: Cell::new(0) };

    while !me.should_stop() {
        r.pass()?;
    }
    Ok(())
}

impl Fs {
    /// Kick the reconcile thread: there's work.
    pub fn reconcile_wakeup(&self) {
        self.reconcile.thread.kick();
    }

    /// Have reconcile scan for pending work, and kick it.
    pub fn reconcile_pending_wakeup(&self) -> Result<(), BchError> {
        self.request_scan(ReconcileScan::Pending, true)
    }

    /// Start the thread, unless it's running.
    pub fn reconcile_start(&self) -> Result<(), BchError> {
        let r = &self.reconcile;

        // a thread that exited on its own is still ours to reap
        if r.thread_exit_ret.load().is_some() {
            self.reconcile_stop();
        }
        if r.thread.started() || self.opts().nochanges.get() {
            return Ok(());
        }

        r.thread_exit_ret.store(None);

        // the thread's stopped before the filesystem goes - reconcile_stop(),
        // on the way to read-only
        let fs = unsafe { BackRef::new(self) };
        let name = self.name().to_str().unwrap_or("?");
        r.thread.start(Spawn::Thread(format_args!("bch-reconcile/{name}")), self.tasks(), async move |_| {
            if let Err(e) = thread(&fs, &fs.reconcile.thread) {
                // going read-only isn't an error, as do_reconcile() has it
                if !e.matches(Errno::EROFS) {
                    fs.event_inc_trace(events::reconcile_error, |out| write!(out, "{e}"));
                }
                fs.reconcile.thread_exit_ret.store(Some(e));
            }
        }).inspect_err(|e| self.log().err(message!("error creating reconcile thread: {e}")))?;
        Ok(())
    }

    /// Stop the thread, and wait for it to.
    pub fn reconcile_stop(&self) {
        self.reconcile.thread.stop();
    }
}

// ── Status ───────────────────────────────────────────────────────────────

impl Fs {
    /// What reconcile is doing - and why it can't, without incompatible
    /// features.
    #[cold]
    pub fn reconcile_status_to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(24);
        out.tabstop_push(12);
        out.tabstop_push(12);

        // Marking work needs incompatible features: without them every scan
        // completes, finds nothing to do, and the only other sign is a notice
        // once per boot (#1052, #946)
        let data_ok = self.incompat_feature_allowed(MetadataVersion::sb_field_extent_type_u64s);
        let meta_ok = self.incompat_feature_allowed(MetadataVersion::reconcile);
        if !data_ok || !meta_ok {
            let need = if data_ok { MetadataVersion::reconcile }
                       else { MetadataVersion::sb_field_extent_type_u64s };
            write!(out, "Reconcile disabled{}: needs incompatible feature ", if data_ok { " for metadata" } else { "" });
            need.to_text(out);
            write!(out, ", allowed up to ");
            self.sb.version_incompat_allowed.get().to_text(out);
            write!(out, "\n  set version_upgrade=incompatible to enable\n\n");
        }

        match self.reconcile.status.read() {
            Status::Waiting { iotime_start, iotime_end, since } => {
                let now = self.io_clock[WRITE].now.load(Relaxed) as u64;
                prt!(out, "waiting for writes: the last pass found nothing it could do\n");
                prt!(out, "writes to wait for:\t{}\n", HumanReadable((iotime_end.wrapping_sub(iotime_start) << 9) as i64));
                prt!(out, "writes remaining:\t{}\n", HumanReadable((iotime_end.wrapping_sub(now) << 9) as i64));
                prt!(out, "waited:\t{}\n", since.elapsed());
                prt!(out, "to run it now:\tbcachefs reconcile wakeup\n");
            }
            Status::Running { phase: None, .. } => write!(out, "between phases\n"),
            Status::Running { phase: Some(phase), pos } if phase.kind == PhaseKind::Scan => {
                write!(out, "scanning: ");
                let scan = ReconcileScan::from_cookie(pos.offset).unwrap_or(ReconcileScan::Fs);
                scan.to_text(out, self);
                if matches!(scan, ReconcileScan::Fs | ReconcileScan::Metadata) {
                    write!(out, " ");
                    self.reconcile.progress.to_text(out);
                }
                write!(out, "\n");
            }
            Status::Running { phase: Some(phase), pos } => {
                write!(out, "processing {} {}: ", phase.priority, phase.kind.name());
                if phase.kind == PhaseKind::Normal {
                    self.reconcile.progress.to_text(out);
                } else {
                    write!(out, "{pos}");
                }
                write!(out, "\n");
            }
        }

        write!(out, "\n");
        let thread = self.reconcile.thread.thread();

        if let Some(e) = self.reconcile.thread_exit_ret.load() {
            write!(out, "Reconcile thread exited: {e}\n");
        } else if let Some(thread) = thread {
            write!(out, "Reconcile thread backtrace:\n");
            out.indent_add(2);
            let _ = prt_thread_backtrace(out, &thread);
            out.indent_sub(2);
        } else {
            write!(out, "Reconcile thread not running\n");
        }
    }

    /// Whether a scan is requested.
    #[cold]
    pub fn reconcile_scan_pending_to_text(&self, out: &mut Printbuf) {
        // No multithreaded btree access until BCH_FS_may_go_rw, and we're no
        // longer modifying the journal keys gap buffer
        if !self.flags.get(FsFlag::may_go_rw) {
            return;
        }

        let trans = crate::btree_trans!(self);
        let mut iter = BtreeIter::new(&trans, Btree::reconcile_scan, POS_MIN, BtreeIterFlags::empty());
        let _ = trans.lockrestart_do(|t| iter.peek(t).map(|_| ()));
        write!(out, "{}\n", u32::from(iter.pos().inode == 0));
    }
}

// ── Power ────────────────────────────────────────────────────────────────
//
// on_battery, for reconcile_on_ac_only: set as the filesystem starts, and
// by the power supply notifier on every change, which kicks reconcile.

impl power_supply::Watch for FsReconcile {
    fn power_notifier(&self) -> &PowerNotifier<Self> {
        &self.power_notifier
    }

    fn power_changed(&self) {
        self.on_battery.store(power_supply::on_battery(), Relaxed);
        self.container().reconcile_wakeup();
    }
}

impl PlacedDrop for FsReconcile {
    unsafe fn placed_drop(&self) {
        unsafe { self.power_notifier.unregister() }
    }
}

pub fn reconcile_exit(fs: &Fs) {
    unsafe { fs.reconcile.placed_drop() }
}

// ── C's ──────────────────────────────────────────────────────────────────

pub fn reconcile_init(fs: &Fs) -> Result<(), BchError> {
    PowerNotifier::register(&fs.reconcile)?;
    fs.reconcile.on_battery.store(power_supply::on_battery(), Relaxed);
    Ok(())
}
