// SPDX-License-Identifier: GPL-2.0

//! Timers: a function that an executor's loop runs once the timer's Deadline
//! is reached (its until has passed). It runs with no current task, as the
//! kernel's timer softirq runs timers, so it mustn't sleep.
//!
//! A base's pending timers are a min-heap by latest, as hrtimers are ordered
//! by hard expiry. The loop sleeps until the root's latest, then fires from
//! the root while its until has passed: one wakeup for every window open by
//! then.
//!
//! A timer is owned - Send, not Sync - and stays on the base of the executor
//! it was first armed on. Its owner may act on it from another CPU while that
//! executor fires it, so every operation takes the base's lock, and arming it
//! kicks the executor. delete_sync() waits out a run in progress, on @ran,
//! from a kthread.

use super::executor::{self, Executor};
use bcachefs_data_structures::heap;
use crate::time::{Coarse, Deadline, Instant};
use crate::{futex_wait, futex_wake, Sleep};
use core::cell::{Cell, UnsafeCell};
use core::marker::PhantomPinned;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU32, Ordering::{Acquire, Release}};
use std::sync::{Mutex, MutexGuard};

pub type TimerFn = unsafe fn(*mut Timer);

/// Deleted as it drops, a run under way waited out: its base has it by
/// address only while it's pending.
pub struct Timer {
    func: TimerFn,
    on:   Cell<Option<&'static Executor>>,
    idx:  UnsafeCell<usize>,
    _pin: PhantomPinned,
}

// its owner's, wherever it runs; the base reads func, and keeps idx
unsafe impl Send for Timer {}

const NOT_PENDING: usize = usize::MAX;

type Entry = (Deadline<Coarse>, NonNull<Timer>);

struct Heap(Vec<Entry>);

fn before(a: &Entry, b: &Entry) -> bool {
    a.0.latest() < b.0.latest()
}

fn place(&(_, t): &Entry, i: usize) {
    unsafe { *t.as_ref().idx.get() = i };
}

impl Heap {
    fn push(&mut self, d: Deadline<Coarse>, t: &Timer) {
        let i = self.0.len();
        self.0.push((d, NonNull::from(t)));
        place(&self.0[i], i);
        heap::sift_up(&mut self.0, i, &mut before, &mut place);
    }

    fn remove(&mut self, t: &Timer) -> bool {
        let i = unsafe { core::mem::replace(&mut *t.idx.get(), NOT_PENDING) };
        if i == NOT_PENDING {
            return false;
        }
        let last = self.0.pop().expect("a pending timer, in the heap");
        if i < self.0.len() {
            self.0[i] = last;
            place(&self.0[i], i);
            heap::sift_down(&mut self.0, i, &mut before, &mut place);
            heap::sift_up(&mut self.0, i, &mut before, &mut place);
        }
        true
    }
}

struct State {
    pending: Heap,
    running: *const Timer,
}

unsafe impl Send for State {}

pub(super) struct TimerBase {
    state: Mutex<State>,
    ran:   AtomicU32,
}

impl TimerBase {
    pub(super) const fn new() -> Self {
        TimerBase {
            state: Mutex::new(State { pending: Heap(Vec::new()), running: ptr::null() }),
            ran:   AtomicU32::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("a timer base's lock, poisoned by a panic while held")
    }

    /// The timers due, run, one at a time: by this base's executor's loop.
    pub(super) fn fire(&self) {
        loop {
            let now = Instant::now();
            let t = {
                let mut s = self.lock();
                let Some(&(_, t)) = s.pending.0.first().filter(|(d, _)| d.until <= now) else { return };
                s.pending.remove(unsafe { t.as_ref() });
                s.running = t.as_ptr();
                t
            };

            unsafe { (t.as_ref().func)(t.as_ptr()) };

            self.lock().running = ptr::null();
            self.ran.fetch_add(1, Release);
            futex_wake(&raw const self.ran, usize::MAX);
        }
    }

    /// When the loop has to wake: the end of the tightest window.
    pub(super) fn wake_by(&self) -> Option<Instant<Coarse>> {
        self.lock().pending.0.first().map(|(d, _)| d.latest())
    }
}

impl Timer {
    pub const fn new(func: TimerFn) -> Self {
        Timer { func, on: Cell::new(None), idx: UnsafeCell::new(NOT_PENDING), _pin: PhantomPinned }
    }

    /// Run at @deadline - moved there if it was pending: mod_timer(). Whether
    /// it was.
    pub fn modify(&self, deadline: Deadline<Coarse>) -> bool {
        let e = self.on.get().unwrap_or_else(|| {
            executor::this().expect("a timer armed off an executor: an OS thread runs no fs code")
        });
        self.on.set(Some(e));
        let was = {
            let mut s = e.timers.lock();
            let was = s.pending.remove(self);
            s.pending.push(deadline, self);
            was
        };
        e.kick();
        was
    }

    /// Not pending any more, and not running - waiting out a run that is:
    /// timer_delete_sync(). Whether it was pending.
    pub fn delete_sync(&self) -> bool {
        let Some(e) = self.on.get() else { return false };
        let b = &e.timers;
        loop {
            let seen = b.ran.load(Acquire);
            let done = {
                let mut s = b.lock();
                (!ptr::eq(s.running, self)).then(|| s.pending.remove(self))
            };
            if let Some(was) = done {
                return was;
            }
            let Ok(()) = futex_wait(&b.ran, seen, Sleep::UNINTERRUPTIBLE);
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.delete_sync();
    }
}

#[cfg(test)]
mod test {
    use super::{Heap, Timer, NOT_PENDING};
    use crate::time::{Deadline, Duration, Instant};

    unsafe fn nothing(_: *mut Timer) {}

    fn check(h: &Heap) {
        for (i, (d, t)) in h.0.iter().enumerate() {
            assert_eq!(unsafe { *t.as_ref().idx.get() }, i, "a timer's index, not where it is");
            if i > 0 {
                assert!(h.0[(i - 1) / 2].0.latest() <= d.latest(), "a heap out of order at {i}");
            }
        }
    }

    #[test]
    fn heap() {
        let timers: Vec<Timer> = (0..64).map(|_| Timer::new(nothing)).collect();
        let now = Instant::now();
        let mut h = Heap(Vec::new());

        for (i, t) in timers.iter().enumerate() {
            let at = now.saturating_add(Duration::from_ticks((i as u64 * 37) % 64));
            h.push(Deadline::at(at, Duration::from_ticks(i as u64 % 5)), t);
            check(&h);
        }
        for t in timers.iter().step_by(3) {
            assert!(h.remove(t));
            assert!(!h.remove(t), "a timer removed twice");
            check(&h);
        }

        let mut last = now;
        while let Some(&(d, t)) = h.0.first() {
            assert!(d.latest() >= last, "popped out of order");
            last = d.latest();
            assert!(h.remove(unsafe { t.as_ref() }));
            check(&h);
        }
        for t in &timers {
            assert_eq!(unsafe { *t.idx.get() }, NOT_PENDING);
        }
    }
}
