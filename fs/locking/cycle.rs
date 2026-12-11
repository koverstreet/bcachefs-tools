// SPDX-License-Identifier: GPL-2.0

//! Six locks' cycle detector: a walk of the graph of waiters, from one about
//! to sleep - through the locks each holds, to the waiters on them - for one
//! it's already been through. What a waiter holds is its place's to say:
//! SixWaiterPlace.

use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering::Relaxed;
use crate::data_structures::{array_vec::ArrayVec, inline_vec::InlineVec};
use crate::locking::six::{SixLock, SixLockType, SixLockWaiter, SixPlace};
use crate::locking::{Locked, MemallocFlags};
use crate::os::kernel::time_after64;
use crate::util::place::{self, Placed};
use crate::util::rcu::ReadGuard;
use crate::util::Printbuf;

/// A waiter's held locks, read as it changed them: it isn't blocked.
pub struct Raced;

/// A place six lock waiters live at - a SixPlace's WaiterAt: what a waiter
/// there holds, for the cycle detector to follow, at the lifetime 'a of the
/// RCU read lock it's read under.
pub trait SixWaiterPlace<'a>: Sized {
    /// Where the locks its waiters hold live.
    type LockAt: SixPlace + 'a;
    type Held: Iterator<Item = Result<(&'a Placed<Locked<SixLock>, Self::LockAt>, SixLockType), Raced>>;

    fn held(w: &'a Placed<SixLockWaiter, Self>, rcu: &'a ReadGuard) -> Self::Held;
}

pub(crate) type Waiter<W> = Placed<SixLockWaiter, W>;

impl<'a, W: SixWaiterPlace<'a>> Waiter<W> {
    /// The lock it's waiting on, while it is - at W::LockAt, as SixPlace says -
    /// and as what.
    pub(crate) fn waiting_on(&'a self) -> Option<(&'a Placed<Locked<SixLock>, W::LockAt>, SixLockType)> {
        let lock = NonNull::new(self.lock.load(Relaxed))?;
        Some((unsafe { place::up::<_, crate::field!(value.raw)>(lock.as_ref()) }, self.lock_want.get()))
    }
}

/// What stopped a walk, for its caller to act on, the frames it stopped with
/// still the graph's.
pub(crate) enum Deadlock<'a, W> {
    /// The walk's own waiter is to give up its wait, to break the cycle in the
    /// frames.
    WouldDeadlock,
    /// The graph's depth limit, descending into this waiter.
    RecursionLimit(&'a Waiter<W>),
    /// No memory for a waitlist's snapshot.
    WaitlistAlloc,
    /// The cycle in the frames is of waiters none of which may fail.
    NofailCycle,
}

/// A waiter the walk is at: the lock it's blocked on, and how far the walk has
/// got through what it holds.
struct Frame<'a, W: SixWaiterPlace<'a>> {
    w:            &'a Waiter<W>,
    node_want:    *const SixLock,
    held:         W::Held,
    waitlist_idx: usize,
    node_have:    *const SixLock,
}

const LOCK_GRAPH_DEPTH: usize = 8;

pub(crate) struct LockGraph<'a, W: SixWaiterPlace<'a>> {
    frames:        ArrayVec<Frame<'a, W>, LOCK_GRAPH_DEPTH>,
    /*
     * Each frame's conflicting waiters we found on its @node_have, cached at
     * snapshot time so iteration is stable against concurrent wakeup
     * activity; @waitlist_idx is the next entry to descend into. By depth,
     * not in the frames: kept across walks, so a grown heap buffer is reused.
     */
    waitlists:     [InlineVec<&'a Waiter<W>, 16>; LOCK_GRAPH_DEPTH],
    printed_chain: bool,
}

/// Where the walk goes from a frame whose held locks it's scanned: into the
/// waiters it found, or back up.
enum Step {
    Next,
    Up,
}

/// Where a walk stopped, short of its end.
enum Stop<'a, W> {
    /// At a cycle: the frames from this one on.
    Cycle(usize),
    Limit(&'a Waiter<W>),
}

impl<'a, W: SixWaiterPlace<'a>> LockGraph<'a, W>
where
    W::LockAt: SixPlace<WaiterAt<'a> = W>,
{
    pub(crate) const fn new() -> Self {
        Self { frames: ArrayVec::new(), waitlists: [const { InlineVec::new() }; LOCK_GRAPH_DEPTH], printed_chain: false }
    }

    /// Empty, keeping its waitlists' buffers: as it's kept between walks.
    pub(crate) fn clear(&mut self) {
        self.frames.clear();
        for w in &mut self.waitlists {
            w.clear();
        }
    }

    /// The waiters in its frames, from the walk's own.
    pub(crate) fn waiters(&self) -> impl Iterator<Item = &'a Waiter<W>> + '_ {
        self.frames.iter().map(|f| f.w)
    }

    #[cold]
    #[inline(never)]
    fn print_chain(&mut self, out: &mut Printbuf, rcu: &ReadGuard) {
        if self.printed_chain || self.frames.len() <= 1 {
            return;
        }
        self.printed_chain = true;

        out.join("<- ", self.frames.iter(), |out, i| {
            write!(out, "{} ", i.w.thread.get_rcu(rcu).map_or(0, |t| t.pid()));
        });
        out.newline();
    }

    fn down(&mut self, w: &'a Waiter<W>, rcu: &'a ReadGuard) {
        let depth = self.frames.len();
        self.frames.push(Frame {
            w,
            node_want:    w.lock.load(Relaxed),
            held:         SixWaiterPlace::held(w, rcu),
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

    fn wake(w: &'a Waiter<W>, rcu: &ReadGuard) {
        if let Some(t) = w.thread.get_rcu(rcu) {
            t.wake_up();
        }
    }

    fn abort_preference(&self, l: usize, r: usize) -> usize {
        let (lt, rt) = (self.frames[l].w, self.frames[r].w);

        if lt.may_not_fail.get() != rt.may_not_fail.get() {
            return if lt.may_not_fail.get() { r } else { l };
        }

        if time_after64(lt.start_time.get(), rt.start_time.get()) { l } else { r }
    }

    #[inline(never)]
    fn break_cycle(&mut self, from: usize, rcu: &ReadGuard) -> Result<(), Deadlock<'a, W>> {
        let abort = (from..self.frames.len()).reduce(|a, i| self.abort_preference(a, i)).expect("a cycle has frames");
        let w = self.frames[abort].w;

        if w.may_not_fail.get() {
            return Err(Deadlock::NofailCycle);
        }
        if abort == 0 {
            return Err(Deadlock::WouldDeadlock);
        }

        w.must_abort.store(true, Relaxed);
        Self::wake(w, rcu);
        self.frames.truncate(abort);
        Ok(())
    }

    /// The depth limit: the branch isn't followed, and a cycle past it can't
    /// be ruled out. The walk's own waiter gives up its wait once the walk's
    /// done, unless it may not fail: then the waiters on the way here are
    /// woken, to run the detector again.
    #[cold]
    #[inline(never)]
    fn recursion_limit(&self, rcu: &ReadGuard) {
        if self.frames[0].w.may_not_fail.get() {
            /* Other threads will have to rerun the cycle detector: */
            for i in &self.frames[1..] {
                Self::wake(i.w, rcu);
            }
        }
    }

    fn descend(&mut self, w: &'a Waiter<W>, rcu: &'a ReadGuard) -> Option<Stop<'a, W>> {
        if let Some(i) = self.frames.iter().position(|f| ptr::eq(f.w, w)) {
            return (!self.remove_non_waiters(i)).then_some(Stop::Cycle(i));
        }

        if self.frames.len() == LOCK_GRAPH_DEPTH {
            return Some(Stop::Limit(w));
        }

        self.down(w, rcu);
        None
    }

    fn scan_held_locks(&mut self, rcu: &'a ReadGuard) -> Result<Step, Deadlock<'a, W>> {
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
                     * Nothing stale found: debugfs checking a transaction
                     * that isn't waiting on anything, at frame 0 - bail
                     * out. Deeper, it's this frame's thread we raced with:
                     * only it goes. Clearing the rest would drop the branch
                     * that closes a cycle, and every waiter in it would sleep
                     * on with no walk left to run.
                     */
                    if top == 0 {
                        self.frames.clear();
                    } else {
                        self.frames.truncate(top);
                    }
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

    fn start(&mut self, own: &'a Waiter<W>, rcu: &'a ReadGuard) -> Result<(), Deadlock<'a, W>> {
        if own.must_abort.load(Relaxed) && !own.may_not_fail.get() {
            return Err(Deadlock::WouldDeadlock);
        }

        self.down(own, rcu);
        Ok(())
    }

    /// On from where the walk is to where it stops short: a cycle - its
    /// waiters still blocked as they were when it went through them - or the
    /// depth limit; None at its end. The chains it goes up from are written to
    /// @chain.
    fn next_stop(&mut self, rcu: &'a ReadGuard, mut chain: Option<&mut Printbuf>)
        -> Result<Option<Stop<'a, W>>, Deadlock<'a, W>>
    {
        while !self.frames.is_empty() {
            let top = self.frames.len() - 1;

            if self.frames[top].waitlist_idx < self.waitlists[top].len() {
                let next = self.waitlists[top][self.frames[top].waitlist_idx];
                self.frames[top].waitlist_idx += 1;

                if let Some(stop) = self.descend(next, rcu) {
                    return Ok(Some(stop));
                }
                continue;
            }

            self.frames[top].waitlist_idx = 0;
            self.waitlists[top].clear();

            if let Step::Up = self.scan_held_locks(rcu)? {
                if let Some(out) = chain.as_deref_mut() {
                    self.print_chain(out, rcu);
                }
                self.frames.pop();
            }
        }

        Ok(None)
    }

    /// From @own, about to sleep on a lock: Ok - a cycle broken by aborting
    /// another waiter in it is Ok too - or what stopped the walk.
    pub(crate) fn walk(&mut self, own: &'a Waiter<W>, rcu: &'a ReadGuard) -> Result<(), Deadlock<'a, W>> {
        self.start(own, rcu)?;

        /*
         * On past the depth limit, not ended there: ended, a cycle the walk
         * would have reached by another branch went unbroken - with many
         * waiters on the same locks every walk reached the limit first, and
         * its restart only rotated which waiter closed the cycle again.
         */
        let mut limit = None;
        while let Some(stop) = self.next_stop(rcu, None)? {
            match stop {
                Stop::Cycle(from) => self.break_cycle(from, rcu)?,
                Stop::Limit(w) if limit.is_none() => {
                    self.recursion_limit(rcu);
                    limit = Some(w);
                }
                Stop::Limit(_) => {}
            }
        }

        match limit {
            Some(w) if !own.may_not_fail.get() => Err(Deadlock::RecursionLimit(w)),
            _ => Ok(()),
        }
    }

    /// A check, as debugfs's, of a waiter maybe not waiting at all: whether
    /// it's in a cycle, left in the frames, not broken. The chains it goes
    /// through are written to @out.
    pub(crate) fn check(&mut self, own: &'a Waiter<W>, rcu: &'a ReadGuard, out: &mut Printbuf)
        -> Result<bool, Deadlock<'a, W>>
    {
        self.start(own, rcu)?;
        Ok(matches!(self.next_stop(rcu, Some(out))?, Some(Stop::Cycle(_))))
    }
}
