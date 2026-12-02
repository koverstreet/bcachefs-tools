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
//! A daemon is kicked when there's work for it - kick(): an EventCount's
//! wake. Its thread notes the count before a pass and sleeps after it until
//! the count's moved - or a timer, or a stop: a Select of each. The stop's an
//! Attachable, completed before the kthread_stop() that waits for the thread,
//! which its sleeps attach to - the thread's, and those of the threads it
//! fans its work out to, reconcile's phys threads. Both are the Daemon's,
//! not the thread's: the thread, and what it calls into, find them by the
//! filesystem. C's daemons kept the count themselves, next to an RCU pointer
//! to the thread to wake.
//!
//! Both ports have them alike, over each one's KthreadRef: its kthread.rs
//! brings this in beside its own.

use super::{KthreadRef, KthreadTask};
use crate::util::errno::Errno;
use crate::locking::{Locked, Mutex, SpinLockIrq};
use crate::util::alloc::{kbox_pin_init, AllocError, KBox};
use crate::util::rcu::{FreeAnytime, NothingToDetach};
use crate::util::futex::EventCount;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Attachable, DynComplete, DynDone, Select, WaitLlistCompletion, WaitSync};
use core::cell::UnsafeCell;
use core::fmt;
use core::mem::ManuallyDrop;
use core::pin::{pin, Pin};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

/// What the thread runs, until it takes it - an Option<F>, erased in the
/// Kthread.
struct Thread<T: ?Sized> {
    f: UnsafeCell<T>,
}

// SAFETY: @f is touched by the thread, once, and otherwise only by its drop,
// after the thread's stopped
unsafe impl<T: ?Sized + Send> Sync for Thread<T> {}

pub struct Kthread {
    task:    ManuallyDrop<KthreadRef>,
    /// Dropped after the stop, and never moved out of: the thread holds a
    /// reference into it. Not a Pin<KBox>: the kernel's Box coerces to the
    /// dyn, but not in a Pin - it has no PinCoerceUnsized
    _thread: KBox<Thread<dyn Send + FreeAnytime + NothingToDetach>>,
}

impl Kthread {
    /// Thread @name, to run @f once woken - created stopped, as
    /// kthread_create().
    pub fn create<F: FnOnce() + Send + FreeAnytime + NothingToDetach + 'static>(name: fmt::Arguments<'_>, f: F)
        -> Result<Self, Errno>
    {
        let thread = kbox_pin_init::<_, AllocError>(Ok(Thread { f: UnsafeCell::new(Some(f)) }))?;
        // SAFETY: in a KBox the Kthread never moves it out of
        let thread = unsafe { Pin::into_inner_unchecked(thread) };
        let t: &Thread<Option<F>> = &thread;
        let run = move || {
            if !Kthread::should_stop() {
                // SAFETY: the thread's, once
                let f = unsafe { (*t.f.get()).take() }.expect("a kthread's closure run twice");
                f();
            }
        };
        // SAFETY: @thread outlives it: it's dropped after the stop
        let task = unsafe { KthreadRef::create(name, run) }?;
        Ok(Kthread { task: ManuallyDrop::new(task), _thread: thread })
    }

    /// Start it, or wake it from a sleep: wake_up_process().
    pub fn wake(&self) {
        self.task.wake();
    }

    pub fn task(&self) -> KthreadTask {
        self.task.0.clone()
    }
}

impl Drop for Kthread {
    fn drop(&mut self) {
        // SAFETY: taken once, here; @_thread's dropped after
        unsafe { ManuallyDrop::take(&mut self.task) }.stop();
    }
}

/// A daemon's thread, from its start to its stop, and what its sleeps wait
/// on: its kicks, and its stop - the thread's, and what it calls into, which
/// find the Daemon by the filesystem. Started and stopped under @lifecycle,
/// which a stop holds till the thread's gone: so the stop a start rearms has
/// nothing attached. @thread's for looking at it, which a thread being
/// stopped may itself do - a backtrace in a message.
#[pin_data(PinnedDrop)]
pub struct Daemon {
    #[pin]
    lifecycle: Locked<Mutex, ()>,
    #[pin]
    thread:    Locked<SpinLockIrq, Option<Kthread>>,
    kicks:     EventCount,
    stop:      Attachable,
}

impl Daemon {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self {
            lifecycle <- crate::new_lock!((), "daemon lifecycle"),
            thread    <- crate::new_lock!(None, "daemon thread"),
            kicks:    EventCount::new(),
            stop:     Attachable::new(),
        })
    }

    /// Started, and not yet stopped - though it may have returned.
    pub fn started(&self) -> bool {
        self.thread.lock().is_some()
    }

    /// Start it, unless it's started: Kthread::create(), then woken.
    pub fn start<F: FnOnce() + Send + FreeAnytime + NothingToDetach + 'static>(
        &self, name: fmt::Arguments<'_>, f: F) -> Result<(), Errno>
    {
        let _l = self.lifecycle.lock();
        if self.started() {
            return Ok(());
        }

        self.stop.rearm();
        let t = Kthread::create(name, f)?;
        self.thread.lock().insert(t).wake();
        Ok(())
    }

    /// Stop it, and wait for it to: its sleeps end, and kthread_stop() waits.
    pub fn stop(&self) {
        let _l = self.lifecycle.lock();
        let t = self.thread.lock().take();
        if let Some(t) = t {
            self.stop.complete();
            drop(t);
        }
    }

    pub fn kick(&self) {
        self.kicks.wake();
    }

    /// The kicks it's had, for messages.
    pub fn kicks(&self) -> u32 {
        self.kicks.wakes()
    }

    /// Where its kicks are: what a later kicked_since() compares against.
    pub fn kick_snapshot(&self) -> u32 {
        self.kicks.snapshot()
    }

    /// Whether it's been kicked since @seen.
    pub fn kicked_since(&self, seen: u32) -> bool {
        self.kick_snapshot() != seen
    }

    /// Whether its thread's been told to stop. Set before kthread_stop(), and
    /// so before Kthread::should_stop(), which is kthread_stop()'s flag.
    pub fn should_stop(&self) -> bool {
        self.stop.done()
    }

    /// A Select's input, @done, completed by a kick since @seen: held in
    /// @slot till it drops.
    pub fn on_kick<'s>(&'s self, slot: Pin<&mut Option<WaitLlistCompletion<'s, DynComplete<'s>>>>, seen: u32,
                       done: DynDone<'s>)
    {
        self.kicks.input(slot, seen, done);
    }

    /// A Select's input, @done, completed by its thread's stop: held in @slot
    /// till it drops.
    pub fn on_stop<'s>(&'s self, slot: Pin<&mut Option<WaitLlistCompletion<'s, DynComplete<'s>>>>,
                       done: DynDone<'s>)
    {
        self.stop.attach(slot, done);
    }

    /// Sleep till @cond, checked after every kick - or till its thread's told
    /// to stop.
    pub fn sleep_until(&self, cond: impl FnMut() -> bool) {
        self.sleep_until_on(&self.kicks, cond);
    }

    /// sleep_until(), on another's EventCount: @cond checked after every wake
    /// of @ev.
    pub fn sleep_until_on(&self, ev: &EventCount, mut cond: impl FnMut() -> bool) {
        loop {
            let seen = ev.snapshot();
            if cond() || self.should_stop() {
                return;
            }

            let mut select = pin!(None);
            let (mut wait, [woken, stopped]) = Select::new(select.as_mut(), waiter::Sync::current());
            let (mut wake, mut stop) = (pin!(None), pin!(None));
            ev.input(wake.as_mut(), seen, woken);
            self.on_stop(stop.as_mut(), stopped);
            (&mut wait).wait_sync(Sleep::IDLE.freezable());
        }
    }

    /// Its task, for a backtrace: printed outside the lock, as that allocates.
    pub fn task(&self) -> Option<KthreadTask> {
        self.thread.lock().as_ref().map(Kthread::task)
    }
}

#[pinned_drop]
impl PinnedDrop for Daemon {
    fn drop(self: Pin<&mut Self>) {
        self.stop();
    }
}
