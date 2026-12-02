// SPDX-License-Identifier: GPL-2.0

//! An eventcount: a counter every wake bumps, for a wait on a condition over
//! state that isn't a futex word - on the futex crate's futex, bcachefs-futex,
//! which this module re-exports.

use core::pin::pin;
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, Ordering};
use crate::os::kernel::jiffies;
use crate::util::sleep::{Sleep, SleepEnd, SleepError};
use crate::util::task::{waiter, Resumable, Resume, WaitLlist, WaitLlistCompletion};
use crate::util::timer::with_timeout;
use pin_init::Zeroable;

pub use bcachefs_futex::{futex_wait, futex_wake, FutexWord};

/// wait_event(), on a futex: for a condition over state that isn't a futex
/// word. Every change to the state is followed by a wake(), which bumps the
/// count; a waiter reads the count before checking its condition, so a
/// change after the check leaves the count moved and the wait returns. A
/// task's wait is on a list of its own: a task can't sleep on a futex.
pub struct EventCount {
    count:   AtomicU32,
    waiters: WaitLlist,
}

// SAFETY: zeroed, it's new()'s
unsafe impl Zeroable for EventCount {}

impl EventCount {
    pub const fn new() -> Self {
        EventCount { count: AtomicU32::new(0), waiters: WaitLlist::new() }
    }

    /// Read before checking the condition, for wait().
    pub fn snapshot(&self) -> u32 {
        self.count.load(Ordering::Acquire)
    }

    /// Sleep until a wake() after @seen - or at once, if there's been one.
    pub fn wait<E: SleepEnd>(&self, seen: u32, how: Sleep<E>) -> Result<(), E> {
        futex_wait(&self.count, seen, how)
    }

    /// Sleep until @cond, checked after every wake(): whatever it's over, a
    /// change to it must wake() this. @how's timeout is for the whole wait.
    pub fn wait_until<T, E: SleepEnd + Copy>(&self, how: Sleep<E>,
                                             mut cond: impl FnMut() -> Option<T>)
        -> Result<T, E>
    {
        let start = jiffies();
        loop {
            let seen = self.snapshot();
            if let Some(v) = cond() {
                return Ok(v);
            }
            self.wait(seen, how.since(start))?;
        }
    }

    /// wait(), for a task: parked until a wake() after @seen, resumed @at.
    pub async fn wait_async(&self, seen: u32, at: Resume<'_>) {
        let mut slot = pin!(None);
        let wait = WaitLlistCompletion::waiter(slot.as_mut(), &self.waiters, waiter::Async::current().await,
                                               || self.count.load(Ordering::Relaxed) != seen);
        wait.completion().resume_on(at).await;
    }

    /// wait_async(), for at most @timeout jiffies: Err(Timeout) if it ran out.
    pub async fn wait_async_timeout(&self, seen: u32, timeout: usize, at: Resume<'_>)
        -> Result<(), SleepError>
    {
        with_timeout(timeout, at, &self.waiters, || self.count.load(Ordering::Relaxed) != seen).await
    }

    pub fn wake(&self) {
        self.count.fetch_add(1, Ordering::Release);
        futex_wake(ptr::from_ref(&self.count), usize::MAX);
        self.waiters.wake();
    }
}

/// An EventCount for a wait that's rare: its wake() with no one waiting is
/// a fence and a load, and writes nothing. An EventCount's wake() bumps the
/// count every time, as a waiter between its snapshot and its sleep isn't
/// on the waitlist yet; here a waiter is counted before it snapshots, so a
/// wake that sees none can skip the bump - the waiter pays, not the waker.
pub struct RareWaitEventCount {
    count:   AtomicU32,
    waiters: AtomicU32,
}

impl RareWaitEventCount {
    pub const fn new() -> Self {
        Self { count: AtomicU32::new(0), waiters: AtomicU32::new(0) }
    }

    /// Sleep until @cond, checked after every wake(): whatever it's over, a
    /// change to it must wake() this. @how's timeout is for the whole wait.
    pub fn wait_until<T, E: SleepEnd + Copy>(&self, how: Sleep<E>,
                                             mut cond: impl FnMut() -> Option<T>)
        -> Result<T, E>
    {
        if let Some(v) = cond() {
            return Ok(v);
        }

        self.waiters.fetch_add(1, Ordering::Relaxed);
        // counted before the condition's read again: pairs with wake()'s
        fence(Ordering::SeqCst);

        let start = jiffies();
        let ret = loop {
            let seen = self.count.load(Ordering::Acquire);
            if let Some(v) = cond() {
                break Ok(v);
            }
            if let Err(e) = futex_wait(&self.count, seen, how.since(start)) {
                break Err(e);
            }
        };
        self.waiters.fetch_sub(1, Ordering::Relaxed);
        ret
    }

    pub fn wake(&self) {
        // the condition's change before the waiters' read: pairs with
        // wait_until()'s
        fence(Ordering::SeqCst);
        if self.waiters.load(Ordering::Relaxed) != 0 {
            self.count.fetch_add(1, Ordering::Release);
            futex_wake(ptr::from_ref(&self.count), usize::MAX);
        }
    }
}
