// SPDX-License-Identifier: GPL-2.0

//! The cycle detector, and the graph of waiting transactions it walks: see
//! "Cycle detection" in locking.rs.

use core::ffi::{c_uint, c_void};
use core::marker::PhantomData;
use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicPtr, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst}};
use crate::btree::iter::BtreeTrans;
use crate::btree::locking::{btree_node_pos, BtreeBkeyCachedCommon, BtreeNodeLockedType, NodeSixLock};
use crate::btree::node::BtreeNode;
use crate::btree::path::{level_into_bits, table_arrays, table_header, BtreePath, Levels, PathNode};
use crate::btree::trans::{foreign_bits, transaction_fn_name, TransWaiter};
use crate::c;
use crate::data_structures::{array_vec::ArrayVec, bitmap::AtomicBitmap, inline_vec::InlineVec};
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{levels, Btree, Level};
use crate::fs::Fs;
use crate::locking::{six::{six_lock_counts, Raced, SixLock, SixLockType, SixWaiterPlace}, MemallocFlags};
use crate::os::kernel::time_after64;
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

/// What stopped a walk, for check_for_deadlock() to act on, the frames it
/// stopped with still the graph's.
enum Deadlock<'a> {
    /// The walk's own transaction is to restart, to break the cycle in the
    /// frames.
    WouldDeadlock,
    /// The graph's depth limit, descending into this transaction.
    RecursionLimit(&'a TransWaiter<'a>),
    /// No memory for a waitlist's snapshot.
    WaitlistAlloc,
    /// The cycle in the frames is of transactions none of which may fail.
    NofailCycle,
}

/* State used for the cycle detector */
/*
 * @trans wants to lock @b with type @type
 */
struct TransWaitingForLock<'a> {
    w:            &'a TransWaiter<'a>,
    node_want:    *const SixLock,
    held:         HeldLocks<'a>,
    waitlist_idx: usize,
    node_have:    *const SixLock,
}

const LOCK_GRAPH_DEPTH: usize = 8;

struct LockGraph<'a> {
    frames:        ArrayVec<TransWaitingForLock<'a>, LOCK_GRAPH_DEPTH>,
    /*
     * Each frame's conflicting waiters we found on its @node_have, cached at
     * snapshot time so iteration is stable against concurrent wakeup
     * activity; @waitlist_idx is the next entry to descend into. By depth,
     * not in the frames: kept across walks, so a grown heap buffer is reused.
     */
    waitlists:     [InlineVec<&'a TransWaiter<'a>, 16>; LOCK_GRAPH_DEPTH],
    printed_chain: bool,
}

/// Where the walk goes from a frame whose held locks it's scanned: into the
/// waiters it found, or back up.
enum Step {
    Next,
    Up,
}

/// Where a walk stopped, short of its end.
enum Stop<'a> {
    /// At a cycle: the frames from this one on.
    Cycle(usize),
    /// At the depth limit, descending into this transaction.
    Limit(&'a TransWaiter<'a>),
}

impl<'a> LockGraph<'a> {
    const fn new() -> Self {
        Self { frames: ArrayVec::new(), waitlists: [const { InlineVec::new() }; LOCK_GRAPH_DEPTH], printed_chain: false }
    }

    #[cold]
    #[inline(never)]
    fn print_cycle(&self, out: &mut Printbuf) {
        write!(out, "Found lock cycle ({} entries):\n", self.frames.len());

        for (n, i) in self.frames.iter().enumerate() {
            let task = i.w.task.load(Relaxed);
            if task.is_null() {
                continue;
            }

            unsafe { btree_trans_to_text(out, Trans::of(i.w).0) };
            let _ = prt_task_backtrace(out, task, if n == 0 { 5 } else { 1 });
        }
    }

    #[cold]
    #[inline(never)]
    fn print_chain(&mut self, out: &mut Printbuf) {
        if self.printed_chain || self.frames.len() <= 1 {
            return;
        }
        self.printed_chain = true;

        out.join("<- ", self.frames.iter(), |out, i| {
            let task = i.w.task.load(Relaxed);
            write!(out, "{} ", if task.is_null() { 0 } else { unsafe { task_pid(task) } });
        });
        out.newline();
    }

    fn down(&mut self, w: &'a TransWaiter<'a>) {
        let depth = self.frames.len();
        self.frames.push(TransWaitingForLock {
            w,
            node_want:    w.lock.load(Relaxed),
            held:         SixWaiterPlace::held(w),
            waitlist_idx: 0,
            node_have:    ptr::null(),
        });
        self.waitlists[depth].clear();

        self.printed_chain = false;

        if depth > 0 && self.frames[depth].node_want != self.frames[depth - 1].node_have {
            self.frames.pop();
        }
    }

    /*
     * Revalidate the "who is blocked on whom" chain we've built up in @frames before
     * acting on a suspected cycle.
     *
     * Between the time we descended into frame @i and now, @i's trans could have
     * acquired its lock and moved on (possibly blocked waiting on something else
     * entirely). Two staleness checks, per frame:
     *
     *   - @from->trans's waiter's lock != @from->node_want
     *     @from's trans is no longer waiting for the node we recorded at descent.
     *
     *   - i[0].node_have != i[1].node_want
     *     The parent frame is no longer looking at the node the child frame was
     *     blocked on - the edge we built between them is stale.
     *
     * Either makes the cycle hypothesis invalid; pop from the stale frame down
     * and let the caller retry.
     */
    fn remove_non_waiters(&mut self, from: usize) -> bool {
        if self.frames[from].w.lock.load(Relaxed).cast_const() != self.frames[from].node_want {
            self.frames.truncate(from);
            return true;
        }

        for i in from + 1..self.frames.len() {
            if self.frames[i - 1].node_have != self.frames[i].node_want {
                self.frames.truncate(i);
                return true;
            }
        }

        false
    }

    fn trace_would_deadlock(&self, trans: Trans<'a>) {
        trans.fs().event_inc_trace(events::trans_restart_would_deadlock, |out| {
            write!(out, "{}\n", trans.fn_name());
            self.print_cycle(out);
        });
    }

    /// @w's task, woken to check again for a cycle.
    fn wake(w: &'a TransWaiter<'a>) {
        /*
         * No ref on the task: @w was on a wait list in the walk's RCU read
         * lock, its task in six_lock(), and a task stored since stored itself
         * - each running inside the read section, and a task is freed a grace
         * period after it's reaped.
         */
        let task = w.task.load(Relaxed);
        if !task.is_null() {
            unsafe { c::wake_up_process(task) };
        }
    }

    fn abort_preference(&self, l: usize, r: usize) -> usize {
        let (lt, rt) = (self.frames[l].w, self.frames[r].w);

        if lt.may_not_fail.get() != rt.may_not_fail.get() {
            return if lt.may_not_fail.get() { r } else { l };
        }

        if time_after64(lt.trans_start_time.get(), rt.trans_start_time.get()) { l } else { r }
    }

    #[cold]
    #[inline(never)]
    fn break_cycle_fail(&self) -> ! {
        let trans = Trans::of(self.frames[0].w);
        let fs = trans.fs();
        let mut out = Printbuf::new();

        #[cfg(kernel)]
        write!(out, "bcachefs ({}): ", fs.name().to_str().unwrap_or("?"));
        write!(out, "cycle of nofail locks\n");

        for i in self.frames.iter() {
            unsafe { btree_trans_to_text(&mut out, Trans::of(i.w).0) };

            write!(out, "backtrace:\n");
            {
                let out = &mut *out.indent(2);
                let _ = prt_task_backtrace(out, i.w.task.load(Relaxed), 2);
            }
            out.newline();
        }

        fs.log().err(&out);
        panic!("cycle of nofail locks");
    }

    #[inline(never)]
    fn break_cycle(&mut self, from: usize) -> Result<(), Deadlock<'a>> {
        let abort = (from..self.frames.len()).reduce(|a, i| self.abort_preference(a, i)).expect("a cycle has frames");
        let w = self.frames[abort].w;

        if w.may_not_fail.get() {
            return Err(Deadlock::NofailCycle);
        }
        if abort == 0 {
            return Err(Deadlock::WouldDeadlock);
        }

        w.must_abort.store(true, Relaxed);
        Self::wake(w);
        self.frames.truncate(abort);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn recursion_limit(&mut self, w: &'a TransWaiter<'a>) -> Result<(), Deadlock<'a>> {
        let own = self.frames[0].w;

        if own.may_not_fail.get() {
            /* Other threads will have to rerun the cycle detector: */
            for i in &self.frames[1..] {
                Self::wake(i.w);
            }
            return Ok(());
        }

        self.frames.clear();
        Err(Deadlock::RecursionLimit(w))
    }

    fn descend(&mut self, w: &'a TransWaiter<'a>) -> Option<Stop<'a>> {
        if let Some(i) = self.frames.iter().position(|f| ptr::eq(f.w, w)) {
            return (!self.remove_non_waiters(i)).then_some(Stop::Cycle(i));
        }

        if self.frames.len() == LOCK_GRAPH_DEPTH {
            return Some(Stop::Limit(w));
        }

        self.down(w);
        None
    }

    fn scan_held_locks(&mut self, rcu: &'a ReadGuard) -> Result<Step, Deadlock<'a>> {
        let top = self.frames.len() - 1;

        while let Some(held) = self.frames[top].held.next() {
            let Ok((lock, lock_held)) = held else {
                /*
                 * If we get here, it means we raced with the
                 * other thread updating its btree_path
                 * structures - which means it can't be blocked
                 * waiting on a lock:
                 */
                if !self.remove_non_waiters(0) {
                    /*
                     * If lock_graph_remove_non_waiters()
                     * didn't do anything, it must be
                     * because we're being called by debugfs
                     * checking for lock cycles, which
                     * invokes us on btree_transactions that
                     * aren't actually waiting on anything.
                     * Just bail out:
                     */
                    self.frames.clear();
                }

                return Ok(Step::Next);
            };
            self.frames[top].node_have = lock.six();

            /*
             * Lockless walk of wait_fifo: we're under guard(rcu).
             * The fifo is rcu_dereference'd and, on realloc, the old
             * buffer is freed via kfree_rcu_mightsleep; trans memory
             * is RCU-deferred in bch2_trans_put; and slots only
             * transition between NULL and a valid pointer (never torn -
             * insert publishes .w via smp_store_release). Per-CPU cache
             * reuse inside a grace period can aim us at a reused trans —
             * benign, cycles missed this pass are caught next.
             *
             * Snapshot the conflicting trans pointers into a per-frame
             * darray so iteration is stable across concurrent wakeups.
             * Heap allocation is GFP_NOWAIT|__GFP_NOWARN (can't sleep
             * under rcu+preempt). If growth past the inline buffer
             * fails, silently truncating would risk missing a cycle;
             * bail out with a dedicated restart type + counter so we
             * can tell if this ever actually fires in the wild.
             */
            let _nowarn = MemallocFlags::nowarn();
            for w in lock.conflicting_waiters(lock_held, rcu) {
                if !ptr::eq(w, self.frames[top].w) &&
                   self.waitlists[top].push(w).is_err() {
                    return Err(Deadlock::WaitlistAlloc);
                }
            }

            if self.frames[top].waitlist_idx < self.waitlists[top].len() {
                return Ok(Step::Next);
            }
        }

        Ok(Step::Up)
    }
}

/// The per-CPU graphs: a PerCpu's pointer, allocated at module init.
static GRAPHS: AtomicPtr<LockGraph<'static>> = AtomicPtr::new(null_mut());

unsafe extern "C" fn graph_init(g: *mut LockGraph<'static>, _ctx: *mut c_void, _cpu: c_uint) {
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
struct Lent<'a>(&'a mut LockGraph<'a>);

impl<'a> LockGraph<'a> {
    fn lend(cpu: &'a CpuGuard, _rcu: &'a ReadGuard) -> Lent<'a> {
        // a graph of any lifetime: it holds nothing at one at rest
        Lent(unsafe {
            let g = PerCpuRef::from_raw(GRAPHS.load(Acquire)).this_cpu(cpu).as_mut();
            &mut *ptr::from_mut(g).cast::<LockGraph<'a>>()
        })
    }
}

impl<'a> core::ops::Deref for Lent<'a> {
    type Target = LockGraph<'a>;

    fn deref(&self) -> &LockGraph<'a> {
        self.0
    }
}

impl<'a> core::ops::DerefMut for Lent<'a> {
    fn deref_mut(&mut self) -> &mut LockGraph<'a> {
        self.0
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.0.frames.clear();
        for w in &mut self.0.waitlists {
            w.clear();
        }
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

impl<'a> LockGraph<'a> {
    fn start(&mut self, own: &'a TransWaiter<'a>) -> Result<(), Deadlock<'a>> {
        if own.must_abort.load(Relaxed) && !own.may_not_fail.get() {
            return Err(Deadlock::WouldDeadlock);
        }

        self.down(own);
        Ok(())
    }

    /// On from where the walk is to where it stops short: a cycle - its
    /// waiters still blocked as they were when it went through them - or the
    /// depth limit; None at its end. The chains it goes up from are written to
    /// @chain.
    fn next_stop(&mut self, rcu: &'a ReadGuard, mut chain: Option<&mut Printbuf>)
        -> Result<Option<Stop<'a>>, Deadlock<'a>>
    {
        while !self.frames.is_empty() {
            let top = self.frames.len() - 1;

            if self.frames[top].waitlist_idx < self.waitlists[top].len() {
                let next = self.waitlists[top][self.frames[top].waitlist_idx];
                self.frames[top].waitlist_idx += 1;

                if let Some(stop) = self.descend(next) {
                    return Ok(Some(stop));
                }
                continue;
            }

            self.frames[top].waitlist_idx = 0;
            self.waitlists[top].clear();

            if let Step::Up = self.scan_held_locks(rcu)? {
                if let Some(out) = chain.as_deref_mut() {
                    self.print_chain(out);
                }
                self.frames.pop();
            }
        }

        Ok(None)
    }

    /// From @own, about to sleep on a lock: Ok - a cycle broken by aborting
    /// another waiter in it is Ok too - or what stopped the walk.
    fn walk(&mut self, own: &'a TransWaiter<'a>, rcu: &'a ReadGuard) -> Result<(), Deadlock<'a>> {
        self.start(own)?;

        while let Some(stop) = self.next_stop(rcu, None)? {
            match stop {
                Stop::Cycle(from) => self.break_cycle(from)?,
                Stop::Limit(w)    => self.recursion_limit(w)?,
            }
        }
        Ok(())
    }

    /// A check, as debugfs's, of a waiter maybe not waiting at all: whether
    /// it's in a cycle, left in the frames, not broken. The chains it goes
    /// through are written to @out.
    fn check(&mut self, own: &'a TransWaiter<'a>, rcu: &'a ReadGuard, out: &mut Printbuf)
        -> Result<bool, Deadlock<'a>>
    {
        self.start(own)?;
        Ok(matches!(self.next_stop(rcu, Some(out))?, Some(Stop::Cycle(_))))
    }

    /// The walk's own transaction @own, restarted for @d - or a bug, reported.
    #[cold]
    #[inline(never)]
    fn deadlock(&self, own: Trans<'a>, d: Deadlock<'a>) -> Cycle {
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
