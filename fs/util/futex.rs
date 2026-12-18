// SPDX-License-Identifier: GPL-2.0

//! An eventcount: a counter every wake bumps, for a wait on a condition over
//! state that isn't a futex word - on the futex crate's futex, bcachefs-futex,
//! which this module re-exports.

use core::pin::{pin, Pin};
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, Ordering};
use crate::os::kernel::jiffies;
use crate::util::sleep::{Sleep, SleepEnd, SleepError};
use crate::util::task::{waiter, DynComplete, DynDone, Resumable, Resume, Select, WaitLlist, WaitLlistCompletion};
use crate::util::timer::Timer;
use cstruct_macros::args_stored_once;
use pin_init::{stack_pin_init, Zeroable};

pub use bcachefs_futex::{futex_wait, futex_wake, FutexWord};

/// wait_event(), on a futex: for a condition over state that isn't a futex
/// word. Every change to the state is followed by a wake(), which bumps the
/// count; a waiter reads the count before checking its condition, so a
/// change after the check leaves the count moved and the wait returns. A
/// task's wait is on a list of its own: a task can't sleep on a futex.
///
/// The count's low bit is that someone's waiting, on the futex or the list:
/// set by a waiter that's seen no wake since its snapshot, and cleared by
/// the wake() that wakes them. A wake() with no one waiting is the count's
/// bump alone - no futex's wake to look up, and no list to look at.
pub struct EventCount {
    count:   AtomicU32,
    waiters: WaitLlist,
}

const WAITING: u32 = 1 << 0;
const WAKE: u32    = 1 << 1;

// SAFETY: zeroed, it's new()'s
unsafe impl Zeroable for EventCount {}

impl Default for EventCount {
    fn default() -> Self {
        Self::new()
    }
}

impl EventCount {
    pub const fn new() -> Self {
        EventCount { count: AtomicU32::new(0), waiters: WaitLlist::new() }
    }

    /// Read before checking the condition, for wait().
    pub fn snapshot(&self) -> u32 {
        self.count.load(Ordering::Acquire) & !WAITING
    }

    /// Whether there's been no wake() since @seen - noted, if there hasn't,
    /// for the next wake() to wake: only then, so a waiter that finds the
    /// count moved leaves no bit for a wake() to clear.
    fn waiting(&self, seen: u32) -> bool {
        match self.count.compare_exchange(seen, seen | WAITING, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_)  => true,
            Err(v) => v == seen | WAITING,
        }
    }

    /// Sleep until a wake() after @seen - or at once, if there's been one.
    pub fn wait<E: SleepEnd>(&self, seen: u32, how: Sleep<E>) -> Result<(), E> {
        let start = jiffies();
        while self.waiting(seen) {
            futex_wait(&self.count, seen | WAITING, how.since(start))?;
        }
        Ok(())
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
    #[args_stored_once]
    pub async fn wait_async(&self, seen: u32, at: Resume<'_>) {
        let mut slot = pin!(None);
        let wait = WaitLlistCompletion::waiter(slot.as_mut(), &self.waiters, waiter::Async::current().await,
                                               || !self.waiting(seen));
        wait.completion().resume_on(at).await;
    }

    /// wait_async(), for at most @timeout jiffies: Err(Timeout) if it ran out.
    /// A Select of the wait's input and a Timer: a wake that took the wait
    /// before its cancel is waited for, to the Select's bit for it - the
    /// wake's last touch of the wait.
    #[args_stored_once]
    pub async fn wait_async_timeout(&self, seen: u32, timeout: usize, at: Resume<'_>)
        -> Result<(), SleepError>
    {
        const WOKEN: u32 = 1 << 0;

        let mut select = pin!(None);
        let (mut first, [woken, timed_out]) = Select::new(select.as_mut(), waiter::Async::current().await);
        let mut slot = pin!(None);
        let wait = self.input(slot.as_mut(), seen, woken);

        let mut ended = {
            stack_pin_init!(let _timer = Timer::new(timed_out, timeout));
            first.next().resume_on(at).await
        };
        let woken = ended & WOKEN != 0 || !wait.cancel();
        while ended & WOKEN == 0 {
            ended |= first.next().resume_on(at).await;
        }
        if woken { Ok(()) } else { Err(SleepError::Timeout) }
    }

    /// A Select's input, @done, completed by a wake() after @seen - at once,
    /// if there's been one: on the list in @slot, till it drops.
    pub fn input<'a, 's>(&'a self, slot: Pin<&'s mut Option<WaitLlistCompletion<'a, DynComplete<'a>>>>, seen: u32,
                         done: DynDone<'a>) -> &'s WaitLlistCompletion<'a, DynComplete<'a>>
    {
        WaitLlistCompletion::new(slot, &self.waiters, DynComplete::new(done), || !self.waiting(seen))
    }

    /// The wakes so far, for messages.
    pub fn wakes(&self) -> u32 {
        self.count.load(Ordering::Relaxed) / WAKE
    }

    pub fn wake(&self) {
        // a task's on the list before it's waiting: what the bump reads of
        // that, the list's wake() acquires, by its fence
        if self.count.fetch_add(WAKE, Ordering::Release) & WAITING != 0 {
            self.count.fetch_and(!WAITING, Ordering::Relaxed);
            futex_wake(ptr::from_ref(&self.count), usize::MAX);
            self.waiters.wake();
        }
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
