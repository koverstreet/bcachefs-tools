// SPDX-License-Identifier: GPL-2.0

//! Kthread is a kthread Rust owns, stopped by its drop: for a long-lived
//! thread, a daemon: the reconcile thread, copygc, journal reclaim - each a
//! Daemon, which holds it from start to stop for whoever kicks it. Jobs
//! fanned out and joined are util::par's.
//!
//! The thread's closure is in an allocation the Kthread owns, freed once the
//! thread's stopped - not the thread's to free: stopped before it first ran,
//! the kernel's kthread() never calls its function. Userspace's does, so the
//! closure isn't run once the thread's been told to stop, in either build.
//!
//! A daemon is kicked when there's work for it - kick(): a count bumped, then
//! a wake. Its thread, handed its side (KthreadSelf), notes the count before a
//! pass and sleeps after it until the count's moved - or a timer, or a stop -
//! and whatever it's sleeping in, the wake has it recheck. C's daemons kept the
//! count themselves, next to an RCU pointer to the thread to wake.
//!
//! Both ports have them alike, over each one's KthreadRef: its kthread.rs
//! brings this in beside its own.

use super::{KthreadRef, KthreadTask};
use crate::util::errno::Errno;
use crate::locking::{Locked, SpinLockIrq};
use crate::util::alloc::{kbox_pin_init, AllocError, KBox};
use crate::util::rcu::{FreeAnytime, NothingToDetach};
use core::cell::UnsafeCell;
use core::fmt;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, Ordering};
use pin_init::{pin_data, pin_init, PinInit};

/// The thread's side of its Kthread, handed to its closure: the kicks it's
/// had - the count Kthread::kick() bumps - to compare against one it saw.
pub struct KthreadSelf<'a> {
    kicks: &'a AtomicU32,
}

impl KthreadSelf<'_> {
    /// The kicks so far: what a later kicked_since() compares against.
    pub fn kicks(&self) -> u32 {
        self.kicks.load(Ordering::Acquire)
    }

    /// Whether it's been kicked since it saw @seen kicks.
    pub fn kicked_since(&self, seen: u32) -> bool {
        self.kicks() != seen
    }
}

/// What the thread runs, until it takes it - an Option<F>, erased in the
/// Kthread - and its kicks, which outlive it.
struct Thread<T: ?Sized> {
    kicks: AtomicU32,
    f:     UnsafeCell<T>,
}

// SAFETY: @f is touched by the thread, once, and otherwise only by its drop,
// after the thread's stopped
unsafe impl<T: ?Sized + Send> Sync for Thread<T> {}

pub struct Kthread {
    task:   ManuallyDrop<KthreadRef>,
    /// Dropped after the stop, and never moved out of: the thread holds a
    /// reference into it. Not a Pin<KBox>: the kernel's Box coerces to the
    /// dyn, but not in a Pin - it has no PinCoerceUnsized
    thread: KBox<Thread<dyn Send + FreeAnytime + NothingToDetach>>,
}

impl Kthread {
    /// Thread @name, to run @f once woken - created stopped, as
    /// kthread_create().
    pub fn create<F: FnOnce(&KthreadSelf<'_>) + Send + FreeAnytime + NothingToDetach + 'static>(name: fmt::Arguments<'_>, f: F)
        -> Result<Self, Errno>
    {
        let thread = kbox_pin_init::<_, AllocError>(Ok(Thread {
            kicks: AtomicU32::new(0),
            f:     UnsafeCell::new(Some(f)),
        }))?;
        // SAFETY: in a KBox the Kthread never moves it out of
        let thread = unsafe { Pin::into_inner_unchecked(thread) };
        let t: &Thread<Option<F>> = &thread;
        let run = move || {
            if !Kthread::should_stop() {
                // SAFETY: the thread's, once
                let f = unsafe { (*t.f.get()).take() }.expect("a kthread's closure run twice");
                f(&KthreadSelf { kicks: &t.kicks });
            }
        };
        // SAFETY: @thread outlives it: it's dropped after the stop
        let task = unsafe { KthreadRef::create(name, run) }?;
        Ok(Kthread { task: ManuallyDrop::new(task), thread })
    }

    /// Start it, or wake it from a sleep: wake_up_process().
    pub fn wake(&self) {
        self.task.wake();
    }

    /// Kick it: its kicks bumped, then woken from whatever it's sleeping in.
    /// A sleep that's for a kick - KthreadSelf::kicked_since() in its
    /// condition - ends; any other wakes, rechecks its own, and sleeps on.
    /// The bump comes first, so a sleep checking after it sees it, and one
    /// that checked before is woken.
    pub fn kick(&self) {
        self.thread.kicks.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub fn task(&self) -> KthreadTask {
        self.task.0.clone()
    }

    /// The kicks it's had, for messages.
    pub fn kicks(&self) -> u32 {
        self.thread.kicks.load(Ordering::Relaxed)
    }
}

impl Drop for Kthread {
    fn drop(&mut self) {
        // SAFETY: taken once, here; @thread's dropped after
        unsafe { ManuallyDrop::take(&mut self.task) }.stop();
    }
}

/// A daemon's thread, from its start to its stop: kicked, woken and looked at
/// under its lock, started and stopped outside it - kthread_stop() sleeps.
#[pin_data]
pub struct Daemon {
    #[pin]
    thread: Locked<SpinLockIrq, Option<Kthread>>,
}

impl Daemon {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self { thread <- crate::new_lock!(None, "daemon thread") })
    }

    /// Started, and not yet stopped - though it may have returned.
    pub fn started(&self) -> bool {
        self.thread.lock().is_some()
    }

    /// Start it, unless it's started: Kthread::create(), then woken.
    pub fn start<F: FnOnce(&KthreadSelf<'_>) + Send + FreeAnytime + NothingToDetach + 'static>(
        &self, name: fmt::Arguments<'_>, f: F) -> Result<(), Errno>
    {
        if self.started() {
            return Ok(());
        }

        let t = Kthread::create(name, f)?;
        // another start got there first: ours is stopped outside the lock
        let lost = {
            let mut slot = self.thread.lock();
            if slot.is_some() {
                Some(t)
            } else {
                slot.insert(t).wake();
                None
            }
        };
        drop(lost);
        Ok(())
    }

    /// Stop it, and wait for it to.
    pub fn stop(&self) {
        let t = self.thread.lock().take();
        drop(t);
    }

    pub fn kick(&self) {
        if let Some(t) = &*self.thread.lock() {
            t.kick();
        }
    }

    pub fn wake(&self) {
        if let Some(t) = &*self.thread.lock() {
            t.wake();
        }
    }

    pub fn kicks(&self) -> Option<u32> {
        self.thread.lock().as_ref().map(Kthread::kicks)
    }

    /// Its task, for a backtrace: printed outside the lock, as that allocates.
    pub fn task(&self) -> Option<KthreadTask> {
        self.thread.lock().as_ref().map(Kthread::task)
    }
}
