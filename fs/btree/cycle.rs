// SPDX-License-Identifier: GPL-2.0

//! Transactions in six's cycle detector, locking/cycle.rs: what a transaction's
//! waiter holds, the per-CPU graphs, and the restarts a walk ends in. See "Cycle
//! detection" in locking.rs.

use core::ffi::{c_uint, c_void};
use core::marker::PhantomData;
use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicPtr, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst}};
use crate::btree::iter::BtreeTrans;
use crate::btree::locking::{btree_node_pos, BtreeBkeyCachedCommon, BtreeNodeLockedType, NodeSixLock};
use crate::btree::node::BtreeNode;
use crate::btree::path::{level_into_bits, table_arrays, table_header, BtreePath, Levels, PathNode};
use crate::btree::trans::{foreign_bits, transaction_fn_name, TransWaiter, TransWaiterAt};
use crate::c;
use crate::data_structures::bitmap::AtomicBitmap;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{levels, Btree, Level};
use crate::fs::Fs;
use crate::locking::cycle::{Deadlock, LockGraph, Raced, SixWaiterPlace};
use crate::locking::MemallocFlags;
use crate::locking::six::{six_lock_counts, SixLockType};
use crate::os::percpu::{free_percpu, raw_smp_processor_id, CpuGuard, PerCpu, PerCpuRef};
use crate::os::sched::{set_current_wake_cpu, task_pid};
use crate::prt;
use crate::types::bits_to_longs;
use crate::util::alloc::AllocError;
use crate::util::backtrace::prt_task_backtrace;
use crate::util::place::container_of_raw;
use crate::util::rcu::{self, ReadGuard};
use crate::util::{Join, Printbuf};

/// A transaction the walk reaches, of whichever thread: it's read as C reads
/// it, never through a reference - another thread's is changing under us.
/// Its memory is RCU-freed (TransGuard's drop), and the walk is in an RCU
/// read-side section.
#[derive(Clone, Copy)]
struct Trans<'a>(*mut BtreeTrans<'a>);

impl<'a> Trans<'a> {
    /// A waiter's transaction, by its place.
    fn of(w: *const TransWaiter<'a>) -> Self {
        Trans(unsafe { container_of_raw(w.cast_mut()) })
    }

    fn locking(self) -> *mut BtreeBkeyCachedCommon {
        unsafe { (&raw const (*self.0).locking).cast::<*mut BtreeBkeyCachedCommon>().read_volatile() }
    }

    fn wait(self) -> &'a TransWaiter<'a> {
        unsafe { &(*self.0).locking_wait }
    }

    fn lock_want(self) -> SixLockType {
        self.wait().lock_want.get()
    }

    fn task(self) -> *mut c::task_struct {
        self.wait().task.load(Relaxed)
    }

    fn paths(self) -> *mut BtreePath {
        unsafe { (*(&raw const (*self.0).paths).cast::<AtomicPtr<BtreePath>>()).load(Acquire) }
    }

    fn fs(self) -> &'a Fs {
        unsafe { (*self.0).c }
    }

    fn fn_name(self) -> &'static str {
        transaction_fn_name(unsafe { (*self.0).fn_idx.get() })
    }

    /// For the waiting transaction's own thread: the one the walk starts from.
    fn own(&self) -> &BtreeTrans<'a> {
        unsafe { BtreeTrans::borrow_raw(self.0) }
    }
}

/// trans_paths_allocated() and trans_paths_nr(), of a path table another
/// thread may be using: the bitmap, then nr_paths, sit before the paths.
///
/// # Safety
/// @paths is a path table that stays live for 'a: the RCU read lock is held.
unsafe fn paths_allocated<'a>(paths: *mut BtreePath) -> (&'a AtomicBitmap, usize) {
    let nr = unsafe { (*table_header(paths)).nr_paths };
    let words = table_arrays(paths, nr).0.cast::<AtomicUsize>();
    (AtomicBitmap::from_words(unsafe { core::slice::from_raw_parts(words, bits_to_longs(nr)) }), nr)
}

/// The node locks a transaction holds, path by path and leaf up: another
/// thread's path table, read under RCU.
pub struct HeldLocks<'a> {
    paths:    *mut BtreePath,
    path_idx: usize,
    level:    Option<Level>,
    _rcu:     PhantomData<&'a ReadGuard>,
}

impl HeldLocks<'_> {
    const fn new(paths: *mut BtreePath) -> Self {
        Self { paths, path_idx: 0, level: Some(Level::LEAF), _rcu: PhantomData }
    }
}

/// A transaction's waiter: what it holds is its paths' locks, on nodes.
impl<'a> SixWaiterPlace<'a> for crate::at!(BtreeTrans<'a>.locking_wait) {
    type LockAt = crate::at!(BtreeBkeyCachedCommon.lock);
    type Held = HeldLocks<'a>;

    fn held(w: &'a TransWaiter<'a>) -> HeldLocks<'a> {
        HeldLocks::new(Trans::of(w).paths())
    }
}

impl<'a> Iterator for HeldLocks<'a> {
    type Item = Result<(&'a NodeSixLock, SixLockType), Raced>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.paths.is_null() {
            return None;
        }

        unsafe {
            let (allocated, nr_paths) = paths_allocated(self.paths);
            let mut from = self.path_idx;

            while let Some(path_idx) = allocated.next(from, nr_paths) {
                from = path_idx + 1;

                let path = self.paths.add(path_idx);
                let locked = (&raw const (*path).nodes_locked).read_volatile();
                if locked == 0 {
                    continue;
                }

                if path_idx != self.path_idx {
                    self.path_idx = path_idx;
                    self.level    = Some(Level::LEAF);
                }

                while let Some(level) = self.level {
                    self.level = level.parent();

                    let held = BtreeNodeLockedType::of(locked, level);
                    if held != BtreeNodeLockedType::BTREE_NODE_UNLOCKED {
                        let b = (&raw const (*Levels::slot(&raw const (*path).l, level)).b).read_volatile();
                        return Some(match b.get() {
                            Ok(Some(b)) => Ok((&b.as_ref().lock, held.six())),
                            _           => Err(Raced),
                        });
                    }
                }
            }
        }

        None
    }
}

fn bkey_cached_common_to_text(out: &mut Printbuf, b: &BtreeBkeyCachedCommon) {
    let c = six_lock_counts(b.lock.six());

    let pid = {
        let _rcu = rcu::read_lock();
        let owner = b.lock.six().owner.load(Relaxed);
        if owner.is_null() { 0 } else { unsafe { task_pid(owner) } }
    };

    prt!(out, "\t{:p} {} {} l={}:{}", b, if b.cached { 'c' } else { 'b' },
         Btree(b.btree_id.get().into()), b.level.get(), btree_node_pos(b));
    prt!(out, "\t locks {} held by pid {}", Join(":", c.values()), pid);
}

fn btree_lock_type_char(lock_type: i32) -> char {
    match lock_type {
        0 => 'r',
        1 => 'i',
        2 => 'w',
        _ => '?',
    }
}

/// # Safety
/// @trans is live - held by a ref on its closure, or reached under RCU - and
/// any thread's.
#[cold]
pub(crate) unsafe fn btree_trans_to_text(out: &mut Printbuf, trans: *mut BtreeTrans<'_>) {
    let trans = Trans(trans);
    let task = trans.task();

    /* before rcu_read_lock(): */
    out.make_room(4096);

    if out.nr_tabstops() == 0 {
        out.tabstop_push(16);
        out.tabstop_push(32);
    }

    prt!(out, "{} {}\n", if task.is_null() { 0 } else { unsafe { task_pid(task) } }, trans.fn_name());

    if foreign_bits(unsafe { &*trans.0 }).journal_replay_not_finished() {
        prt!(out, "has journal_keys ref\n");
    }

    /* trans->paths is rcu protected vs. freeing */
    let _rcu = rcu::read_lock();
    let _noreclaim = MemallocFlags::noreclaim();

    let paths = trans.paths();
    if paths.is_null() {
        return;
    }

    let (allocated, nr) = unsafe { paths_allocated(paths) };
    let mut idx = 1;
    while let Some(i) = allocated.next(idx, nr) {
        idx = i + 1;

        let path = unsafe { ptr::read_volatile(paths.add(i)) };
        if path.nodes_locked == 0 {
            continue;
        }

        prt!(out, "  path {} {} {} l={}:{}\n", i, if path.cached() { 'c' } else { 'b' },
             path.btree_id(), level_into_bits(path.level()), path.pos);

        for l in levels() {
            let lock_type = BtreeNodeLockedType::of(path.nodes_locked, l);

            if lock_type != BtreeNodeLockedType::BTREE_NODE_UNLOCKED {
                if let Ok(Some(b)) = path.l[l].b.get() {
                    prt!(out, "    {} l={} ", btree_lock_type_char(lock_type as i32), l);
                    bkey_cached_common_to_text(out, unsafe { b.as_ref() });
                    prt!(out, "\n");
                }
            }
        }
    }

    let b = trans.locking();
    if !b.is_null() {
        prt!(out, "  blocked on:\n");
        prt!(out, "    {}", btree_lock_type_char(trans.lock_want() as i32));
        bkey_cached_common_to_text(out, unsafe { &*b });
        prt!(out, "\n");
    }
}

/// Why a walk stopped short.
pub(crate) enum Cycle {
    /// For a check - debugfs, of a transaction that may not be waiting at
    /// all: a cycle, written out - or no memory to look.
    Found,
    /// The waiting transaction restarted: to break a cycle, or because the
    /// walk couldn't finish.
    Restart(BchError),
}

/// The graph of transactions' waiters.
type TransGraph<'a> = LockGraph<'a, TransWaiterAt<'a>>;

/// The per-CPU graphs: a PerCpu's pointer, allocated at module init.
static GRAPHS: AtomicPtr<TransGraph<'static>> = AtomicPtr::new(null_mut());

unsafe extern "C" fn graph_init(g: *mut TransGraph<'static>, _ctx: *mut c_void, _cpu: c_uint) {
    unsafe { g.write(LockGraph::new()) }
}

pub(crate) fn graphs_init() -> Result<(), AllocError> {
    let graphs = unsafe { PerCpu::alloc_init(graph_init, null_mut::<c_void>()) }?;
    GRAPHS.store(graphs.into_raw(), Release);
    Ok(())
}

/// This CPU's graph, lent to one walk for its RCU read lock: empty when lent,
/// and emptied when given back - what's kept between walks is its waitlists'
/// buffers, and nothing at 'a.
struct Lent<'a>(&'a mut TransGraph<'a>);

impl<'a> TransGraph<'a> {
    fn lend(cpu: &'a CpuGuard, _rcu: &'a ReadGuard) -> Lent<'a> {
        // a graph of any lifetime: it holds nothing at one at rest
        Lent(unsafe {
            let g = PerCpuRef::from_raw(GRAPHS.load(Acquire)).this_cpu(cpu).as_mut();
            &mut *ptr::from_mut(g).cast::<TransGraph<'a>>()
        })
    }
}

impl<'a> core::ops::Deref for Lent<'a> {
    type Target = TransGraph<'a>;

    fn deref(&self) -> &TransGraph<'a> {
        self.0
    }
}

impl<'a> core::ops::DerefMut for Lent<'a> {
    fn deref_mut(&mut self) -> &mut TransGraph<'a> {
        self.0
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

pub(crate) fn graphs_exit() {
    let graphs = GRAPHS.swap(null_mut(), Acquire);
    if graphs.is_null() {
        return;
    }

    for g in unsafe { PerCpuRef::from_raw(graphs) }.cpus() {
        unsafe { ptr::drop_in_place(g.as_ptr().cast_mut()) };
    }
    unsafe { free_percpu(graphs.cast()) };
}


impl<'a> TransGraph<'a> {
    #[cold]
    #[inline(never)]
    fn print_cycle(&self, out: &mut Printbuf) {
        write!(out, "Found lock cycle ({} entries):\n", self.waiters().count());

        for (n, w) in self.waiters().enumerate() {
            let task = w.task.load(Relaxed);
            if task.is_null() {
                continue;
            }

            unsafe { btree_trans_to_text(out, Trans::of(w).0) };
            let _ = prt_task_backtrace(out, task, if n == 0 { 5 } else { 1 });
        }
    }

    fn trace_would_deadlock(&self, trans: Trans<'a>) {
        trans.fs().event_inc_trace(events::trans_restart_would_deadlock, |out| {
            write!(out, "{}\n", trans.fn_name());
            self.print_cycle(out);
        });
    }

    #[cold]
    #[inline(never)]
    fn break_cycle_fail(&self) -> ! {
        let trans = Trans::of(self.waiters().next().expect("a cycle has frames"));
        let fs = trans.fs();
        let mut out = Printbuf::new();

        #[cfg(kernel)]
        write!(out, "bcachefs ({}): ", fs.name().to_str().unwrap_or("?"));
        write!(out, "cycle of nofail locks\n");

        for w in self.waiters() {
            unsafe { btree_trans_to_text(&mut out, Trans::of(w).0) };

            write!(out, "backtrace:\n");
            {
                let out = &mut *out.indent(2);
                let _ = prt_task_backtrace(out, w.task.load(Relaxed), 2);
            }
            out.newline();
        }

        fs.log().err(&out);
        panic!("cycle of nofail locks");
    }

    /// The walk's own transaction @own, restarted for @d - or a bug, reported.
    #[cold]
    #[inline(never)]
    fn deadlock(&self, own: Trans<'a>, d: Deadlock<'a, TransWaiterAt<'a>>) -> Cycle {
        let err = match d {
            Deadlock::WouldDeadlock => {
                self.trace_would_deadlock(own);
                Errcode::transaction_restart_would_deadlock
            }
            Deadlock::RecursionLimit(w) => {
                let trans = Trans::of(w);
                trans.fs().event_inc_trace(events::trans_restart_would_deadlock_recursion_limit, |out| {
                    write!(out, "{}", trans.fn_name());
                });
                Errcode::transaction_restart_deadlock_recursion_limit
            }
            Deadlock::WaitlistAlloc => {
                own.fs().event_inc_trace(events::trans_restart_deadlock_waitlist_alloc, |out| {
                    write!(out, "{}", own.fn_name());
                });
                Errcode::transaction_restart_deadlock_waitlist_alloc
            }
            Deadlock::NofailCycle => self.break_cycle_fail(),
        };

        Cycle::Restart(own.own().restart(err))
    }
}

/// With @cycle, a check, as debugfs's: see Cycle.
pub(crate) fn check_for_deadlock(trans: *mut BtreeTrans<'_>, cycle: Option<&mut Printbuf>)
    -> Result<(), Cycle>
{
    let trans = Trans(trans.cast());

    /* trans->paths is rcu protected vs. freeing */
    let rcu = rcu::read_lock();
    let cpu = CpuGuard::new();

    let mut g = LockGraph::lend(&cpu, &rcu);
    match cycle {
        Some(out) => match g.check(trans.wait(), &rcu, out) {
            Ok(true)  => {
                g.print_cycle(out);
                Err(Cycle::Found)
            }
            Ok(false) => Ok(()),
            Err(_)    => Err(Cycle::Found),
        },
        None      => g.walk(trans.wait(), &rcu).map_err(|d| g.deadlock(trans, d)),
    }
}

fn node_reuse_race(trans: &BtreeTrans<'_>, b: &BtreeNode) -> bool {
    let (hash_val, root_id) = (trans.locking_hash_val.get(), trans.locking_root_id.get());
    if hash_val != 0 {
        hash_val != b.hash_val()
    } else if root_id.0 != u32::MAX {
        !trans.c.btree_id_root(root_id.0).is_some_and(|root| ptr::eq(root, b))
    } else {
        false
    }
}

/// The six lock's should_sleep_fn, for btree node locks: before @trans sleeps
/// on @b's lock.
pub(crate) fn six_check_for_deadlock(trans: &BtreeTrans<'_>, b: &BtreeBkeyCachedCommon) -> Result<(), BchError> {
    /*
     * Store->load fence: orders publishing ourselves as a waiter (done by
     * six's WaitListLocked::insert() before should_sleep_fn ran) before the two
     * reads of shared state that follow. Both are the store-buffer litmus
     * test - {publish self; read shared state} racing the mirror op on
     * another CPU - and only a full barrier forbids the both-miss outcome.
     * smp_rmb() is not enough (it orders load->load, but the publish is a
     * store), and the fence cannot fold into the publish as a release: a
     * release is one-way, it orders the publish after prior writes but
     * can't fence it before these later reads. So one full barrier here,
     * serving both reads:
     *
     *  1. The walk below reads every other waiter. Two waiters closing a
     *     cycle each do {publish; look for the other}; both missing means
     *     both park with the cycle undetected - and once every participant
     *     is parked there is no next lock request, hence no next pass to
     *     catch it ("missed this pass, caught next" does not fire). The
     *     cycle must be caught on the spot.
     *
     *  2. The node-reuse check just below reads b->hash_val, pairing with
     *     the reclaim side (clear hash_val; smp_mb; six_lock_wakeup_all in
     *     bch2_btree_node_transition_state_locked). Both missing means we
     *     read a stale-valid hash_val and park on a reused node while the
     *     waker misses our just-published entry.
     *
     * Per-edge ordering - reading a waiter's held-lock state once we
     * observe its slot - is the separate smp_store_release(&.w)/
     * smp_load_acquire(&.w) pair in the wait_fifo, not this barrier.
     */
    fence(SeqCst);

    /*
     * The btree node we're about to sleep on may have been reclaimed/reused
     * since the caller picked the lock — the path's b pointer is still
     * valid memory, but the identity behind it is gone. Don't sleep on a
     * phantom; force a restart so the trans re-traverses to the real
     * current node (or learns there isn't one).
     *
     * Only btree nodes need this: interior updates take node locks
     * off-path (e.g. via btree_node_reclaim's six_trylock_intent), so the
     * cycle detector can't see the holder. Key cache entries don't have
     * that pattern — they're always held via a path the detector walks.
     *
     * Compare against the hash_val snapshotted at lock-attempt time in
     * btree_node_lock_nopath. Checking !hash_val alone is insufficient:
     * the node may already have been freed *and* re-hashed to a different
     * identity, in which case hash_val is non-zero but ≠ what we wanted.
     *
     * The store->load ordering against the reclaim side
     * (bch2_btree_node_transition_state_locked) is the smp_mb() above,
     * point 2.
     */
    if let Some(b) = BtreeNode::from_common(b) {
        if node_reuse_race(trans, b) {
            return Err(trans.fs().err(Errcode::no_btree_node_reused));
        }
    }

    /*
     * Wake-CPU hint, set at the moment of sleep: nudge the scheduler
     * toward the CPU whose L1/L2 owns this task's shard's btree-node
     * working set. Soft — sched is free to override under load; writes
     * nothing when already matched. Placed here (vs. trans_begin)
     * because select_task_rq_fair() consults wake_cpu only at wakeup,
     * so the hint has to survive from the schedule() that follows.
     */
    let shard_cpu = trans.shard_cpu.get();
    if shard_cpu >= 0 && shard_cpu as u32 != raw_smp_processor_id() {
        set_current_wake_cpu(shard_cpu.into());
    }

    check_for_deadlock(ptr::from_ref(trans).cast_mut(), None).map_err(|c| match c {
        Cycle::Restart(e) => e,
        Cycle::Found      => unreachable!("check_for_deadlock() with no printbuf breaks a cycle, never only finds one"),
    })
}
