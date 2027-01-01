// SPDX-License-Identifier: GPL-2.0

//! Transactions in six's cycle detector, locking/cycle.rs: what a transaction's
//! waiter holds, the per-CPU graphs, and the restarts a walk ends in. See "Cycle
//! detection" in locking.rs.
//!
//! A walk that hits the depth limit can't say whether there's a cycle, and
//! restarting at once is what keeps a deep convoy from ever getting anywhere:
//! everyone restarts when it would block. So a transaction restarted at the
//! limit backs off - its next begin puts it on the progress list of the
//! transaction waiting on it, drops its locks, and sleeps till that one begins
//! after a commit, unlocks, or is put.
//!
//! It's on the list before it unlocks, so the wake can't be missed: the one it
//! waits for is blocked on its lock, and gets past it by taking it from us -
//! and then sees us on its list - or by restarting, whose clearing of its
//! waiter's lock six fences. Waiting on anything but a btree lock is safe too:
//! a transaction unlocks before it waits on anything else, and an unlock wakes
//! its list.

use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicPtr, Ordering::{Acquire, Release, SeqCst}};
use crate::btree::iter::BtreeTrans;
use crate::btree::locking::{btree_node_pos, BtreeBkeyCachedCommon, BtreeNodeLockedType, NodeLockAt, NodeSixLock};
use crate::btree::node::BtreeNode;
use crate::btree::path::{level_into_bits, BtreePath, PathNode, PeekPaths};
use crate::btree::trans::{foreign_bits, transaction_fn_name, Backoff, ListedTrans, TransWaiter, TransWaiterAt};
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{levels, Level};
use crate::fs::Fs;
use crate::locking::cycle::{Deadlock, LockGraph, Raced, SixWaiterPlace};
use crate::locking::MemallocFlags;
use crate::locking::six::{six_lock_counts, SixLockType};
use crate::os::percpu::{raw_smp_processor_id, CpuGuard, PerCpu, PerCpuRef};
use crate::os::sched::set_current_wake_cpu;
use crate::prt;
use crate::util::alloc::AllocError;
use crate::util::backtrace::prt_task_backtrace;
use crate::util::place::Contained;
use crate::util::rcu::{self, ReadGuard};
use crate::util::{Join, Printbuf};

/// A transaction the walk reaches, of whichever thread: it's read as C reads
/// it, never through a reference - another thread's is changing under us.
/// Its memory is RCU-freed (TransGuard's drop), and the walk is in an RCU
/// read-side section.
#[derive(Clone, Copy)]
struct Trans<'a>(*mut BtreeTrans<'a>);

impl<'a> Trans<'a> {
    fn of(w: &'a TransWaiter<'a>) -> Self {
        Trans(w.container_ptr().cast_mut())
    }

    fn wait(self) -> &'a TransWaiter<'a> {
        unsafe { &(*self.0).locking_wait }
    }

    fn peek_paths(self, rcu: &ReadGuard) -> Option<PeekPaths<'_>> {
        let paths = unsafe { (*(&raw const (*self.0).paths).cast::<AtomicPtr<BtreePath>>()).load(Acquire) };
        (!paths.is_null()).then(|| unsafe { PeekPaths::of(paths, rcu) })
    }

    fn fn_name(self) -> &'static str {
        transaction_fn_name(unsafe { (*self.0).fn_idx.get() })
    }
}

/// The node locks a transaction holds, path by path and leaf up: another
/// thread's path table, read under RCU.
pub struct HeldLocks<'a> {
    paths:    Option<PeekPaths<'a>>,
    path_idx: usize,
    level:    Option<Level>,
}

impl<'a> Iterator for HeldLocks<'a> {
    type Item = Result<(&'a NodeSixLock, SixLockType), Raced>;

    fn next(&mut self) -> Option<Self::Item> {
        let paths = self.paths?;
        let mut from = self.path_idx;

        while let Some((path_idx, path)) = paths.next(from) {
            from = path_idx + 1;

            let locked = path.nodes_locked.get();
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
                    return Some(match paths.node(&path.l[level]) {
                        Ok(Some(b)) => Ok((&b.lock, held.six())),
                        _           => Err(Raced),
                    });
                }
            }
        }

        None
    }
}

fn bkey_cached_common_to_text(out: &mut Printbuf, b: &BtreeBkeyCachedCommon) {
    let c = six_lock_counts(b.lock.six());

    let pid = {
        let rcu = rcu::read_lock();
        b.lock.six().owner.get_rcu(&rcu).map_or(0, |t| t.pid())
    };

    prt!(out, "\t{:p} {} {} l={}:{}", b, if b.cached { 'c' } else { 'b' },
         b.btree(), b.level.get(), btree_node_pos(b));
    prt!(out, "\t locks {} held by pid {}", Join(":", c.values()), pid);
}

fn lock_type_char(ty: SixLockType) -> char {
    match ty {
        SixLockType::SIX_LOCK_read   => 'r',
        SixLockType::SIX_LOCK_intent => 'i',
        SixLockType::SIX_LOCK_write  => 'w',
    }
}

/// # Safety
/// @trans is live - held by a ref on its closure, or reached under RCU - and
/// any thread's.
pub(crate) unsafe fn btree_trans_to_text(out: &mut Printbuf, trans: *mut BtreeTrans<'_>) {
    Trans(trans).to_text(out)
}

impl Trans<'_> {
    #[cold]
    fn to_text(self, out: &mut Printbuf) {
        /* before rcu_read_lock(): */
        out.make_room(4096);

        if out.nr_tabstops() == 0 {
            out.tabstop_push(16);
            out.tabstop_push(32);
        }

        /* trans->paths is rcu protected vs. freeing, as its thread is */
        let rcu = rcu::read_lock();
        let _noreclaim = MemallocFlags::noreclaim();

        let pid = self.wait().thread.get_rcu(&rcu).map_or(0, |t| t.pid());
        prt!(out, "{} {}\n", pid, self.fn_name());

        if foreign_bits(unsafe { &*self.0 }).journal_replay_not_finished() {
            prt!(out, "has journal_keys ref\n");
        }

        let Some(paths) = self.peek_paths(&rcu) else {
            return;
        };

        let mut idx = 1;
        while let Some((i, path)) = paths.next(idx) {
            idx = i + 1;

            let locked = path.nodes_locked.get();
            if locked == 0 {
                continue;
            }

            let bits = path.bits.get();
            prt!(out, "  path {} {} {} l={}:{}\n", i, if bits.cached() { 'c' } else { 'b' },
                 bits.btree_id(), level_into_bits(bits.level()), path.pos.get());

            for l in levels() {
                let lock_type = BtreeNodeLockedType::of(locked, l);

                if lock_type != BtreeNodeLockedType::BTREE_NODE_UNLOCKED {
                    if let Ok(Some(b)) = paths.node(&path.l[l]) {
                        prt!(out, "    {} l={} ", lock_type_char(lock_type.six()), l);
                        bkey_cached_common_to_text(out, b);
                        prt!(out, "\n");
                    }
                }
            }
        }

        if let Some((lock, want)) = self.wait().waiting_on() {
            prt!(out, "  blocked on:\n");
            prt!(out, "    {}", lock_type_char(want));
            bkey_cached_common_to_text(out, lock.container());
            prt!(out, "\n");
        }
    }
}

/// A transaction's waiter: what it holds is its paths' locks, on nodes.
impl<'a> SixWaiterPlace<'a> for TransWaiterAt<'a> {
    type LockAt = NodeLockAt;
    type Held = HeldLocks<'a>;

    fn held(w: &'a TransWaiter<'a>, rcu: &'a ReadGuard) -> HeldLocks<'a> {
        HeldLocks { paths: Trans::of(w).peek_paths(rcu), path_idx: 0, level: Some(Level::LEAF) }
    }
}

type TransGraph<'a> = LockGraph<'a, TransWaiterAt<'a>>;

/// The per-CPU graphs: a PerCpu's pointer, allocated at module init.
static GRAPHS: AtomicPtr<TransGraph<'static>> = AtomicPtr::new(null_mut());

pub(crate) fn graphs_init() -> Result<(), AllocError> {
    let graphs = unsafe { PerCpu::alloc_with(|_| LockGraph::new()) }?;
    GRAPHS.store(graphs.into_raw(), Release);
    Ok(())
}

pub(crate) fn graphs_exit() {
    let graphs = GRAPHS.swap(null_mut(), Acquire);
    if graphs.is_null() {
        return;
    }

    drop(unsafe { PerCpu::from_raw(graphs) });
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

    #[cold]
    #[inline(never)]
    fn print_cycle(&self, out: &mut Printbuf, rcu: &ReadGuard) {
        write!(out, "Found lock cycle ({} entries):\n", self.waiters().count());

        for (n, w) in self.waiters().enumerate() {
            let Some(thread) = w.thread.get_rcu(rcu) else { continue };

            Trans::of(w).to_text(out);
            let _ = prt_task_backtrace(out, thread, if n == 0 { 5 } else { 1 });
        }
    }

    #[cold]
    #[inline(never)]
    fn break_cycle_fail(&self, fs: &Fs, rcu: &ReadGuard) -> ! {
        let mut out = Printbuf::new();

        #[cfg(kernel)]
        write!(out, "bcachefs ({}): ", fs.name().to_str().unwrap_or("?"));
        write!(out, "cycle of nofail locks\n");

        for w in self.waiters() {
            Trans::of(w).to_text(&mut out);

            write!(out, "backtrace:\n");
            if let Some(thread) = w.thread.get_rcu(rcu) {
                let out = &mut *out.indent(2);
                let _ = prt_task_backtrace(out, thread, 2);
            }
            out.newline();
        }

        fs.log().err(&out);
        panic!("cycle of nofail locks");
    }

    fn backoff(&self, own: &BtreeTrans<'_>, w: &'a TransWaiter<'a>) {
        let target = self.waiters().nth(1).unwrap_or(w);
        let lock = target.waiting_on().map_or(0, |(l, _)| ptr::from_ref(l).addr());

        if let Some(target) = unsafe { ListedTrans::tryget(Trans::of(target).0) } {
            own.backoff.set(Some(Backoff { target, lock }));
            own.set_backoff_pending(true);
        }
    }

    /// The walk's own transaction @own, restarted for @d - or a bug, reported.
    /// Every transaction it reached waits on a lock of @own's filesystem.
    #[cold]
    #[inline(never)]
    fn deadlock(&self, own: &BtreeTrans<'_>, d: Deadlock<'a, TransWaiterAt<'a>>, rcu: &ReadGuard) -> BchError {
        let fs = own.fs();
        let err = match d {
            Deadlock::WouldDeadlock => {
                fs.event_inc_trace(events::trans_restart_would_deadlock, |out| {
                    write!(out, "{}\n", own.fn_name());
                    self.print_cycle(out, rcu);
                });
                Errcode::transaction_restart_would_deadlock
            }
            Deadlock::RecursionLimit(w) => {
                fs.event_inc_trace(events::trans_restart_would_deadlock_recursion_limit, |out| {
                    write!(out, "{}", Trans::of(w).fn_name());
                });
                self.backoff(own, w);
                Errcode::transaction_restart_deadlock_recursion_limit
            }
            Deadlock::WaitlistAlloc => {
                fs.event_inc_trace(events::trans_restart_deadlock_waitlist_alloc, |out| {
                    write!(out, "{}", own.fn_name());
                });
                Errcode::transaction_restart_deadlock_waitlist_alloc
            }
            Deadlock::NofailCycle => self.break_cycle_fail(fs, rcu),
        };

        own.restart(err)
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

/// Before @trans sleeps on a lock: a cycle it's in broken - another
/// transaction in it told to abort, or @trans restarted.
fn check_for_deadlock(trans: &BtreeTrans<'_>) -> Result<(), BchError> {
    /* trans->paths is rcu protected vs. freeing */
    let rcu = rcu::read_lock();
    let cpu = CpuGuard::new();

    let mut g = LockGraph::lend(&cpu, &rcu);
    g.walk(&trans.locking_wait, &rcu).map_err(|d| g.deadlock(trans, d, &rcu))
}

/// The cycle @trans is in, if it's in one, written to @out: for debugfs.
///
/// # Safety
/// As btree_trans_to_text()'s.
pub(crate) unsafe fn cycle_to_text(out: &mut Printbuf, trans: *mut BtreeTrans<'_>) -> bool {
    let trans = Trans(trans.cast());

    /* trans->paths is rcu protected vs. freeing */
    let rcu = rcu::read_lock();
    let cpu = CpuGuard::new();

    let mut g = LockGraph::lend(&cpu, &rcu);
    match g.check(trans.wait(), &rcu, out) {
        Ok(true)  => {
            g.print_cycle(out, &rcu);
            true
        }
        Ok(false) => false,
        Err(_)    => true,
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
     *     btree_node_transition_state()). Both missing means we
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
     * (btree_node_transition_state()) is the smp_mb() above,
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

    check_for_deadlock(trans)
}
