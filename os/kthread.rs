// SPDX-License-Identifier: GPL-2.0

//! A Daemon is a long-lived thread, from its start to its stop: the
//! reconcile thread, copygc, journal reclaim, a ThreadWithFile's job. Jobs
//! fanned out and joined are util::par's.
//!
//! Its thread is a Kthread: a thread, as std's - spawn()ed running, join()ed
//! - over the port's KthreadRef. The thread's closure is in an allocation the
//! Kthread owns, freed once the thread's joined - not the thread's to free:
//! joined before it first ran, the kernel's kthread() never calls its
//! function.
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

use super::KthreadRef;
use crate::os::sched::ThreadRef;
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

/// A thread, as std's: spawn()ed running, then join()ed - or joined as it
/// drops, not detached, as it owns what the thread runs.
pub struct Kthread {
    task:    ManuallyDrop<KthreadRef>,
    /// Dropped after the join, and never moved out of: the thread holds a
    /// reference into it. Not a Pin<KBox>: the kernel's Box coerces to the
    /// dyn, but not in a Pin - it has no PinCoerceUnsized
    _thread: KBox<Thread<dyn Send + FreeAnytime + NothingToDetach>>,
}

impl Kthread {
    /// Thread @name, running @f: thread::Builder::new().name().spawn().
    pub fn spawn<F: FnOnce() + Send + FreeAnytime + NothingToDetach + 'static>(name: fmt::Arguments<'_>, f: F)
        -> Result<Self, Errno>
    {
        let thread = kbox_pin_init::<_, AllocError>(Ok(Thread { f: UnsafeCell::new(Some(f)) }))?;
        // SAFETY: in a KBox the Kthread never moves it out of
        let thread = unsafe { Pin::into_inner_unchecked(thread) };
        let t: &Thread<Option<F>> = &thread;
        let run = move || {
            // SAFETY: the thread's, once
            let f = unsafe { (*t.f.get()).take() }.expect("a kthread's closure run twice");
            f();
        };
        // SAFETY: @thread outlives it: it's dropped after the join
        let task = unsafe { KthreadRef::create(name, run) }?;
        task.wake();
        Ok(Kthread { task: ManuallyDrop::new(task), _thread: thread })
    }

    /// Wait for it to return: kthread_stop(), which in the kernel also sets
    /// its flag, which nothing reads.
    pub fn join(self) {}

    /// Its thread, for a backtrace: JoinHandle::thread().
    pub fn thread(&self) -> ThreadRef {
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

    /// Start it, unless it's started: Kthread::spawn().
    pub fn start<F: FnOnce() + Send + FreeAnytime + NothingToDetach + 'static>(
        &self, name: fmt::Arguments<'_>, f: F) -> Result<(), Errno>
    {
        let _l = self.lifecycle.lock();
        if self.started() {
            return Ok(());
        }

        self.stop.rearm();
        let t = Kthread::spawn(name, f)?;
        *self.thread.lock() = Some(t);
        Ok(())
    }

    /// Stop it, and wait for it to: its sleeps end, and kthread_stop() waits.
    pub fn stop(&self) {
        let _l = self.lifecycle.lock();
        let t = self.thread.lock().take();
        if let Some(t) = t {
            self.stop.complete();
            t.join();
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

    /// Whether its thread's been told to stop: before kthread_stop() waits
    /// for it.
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

    /// sleep_until_on(), on either of two EventCounts: @cond checked after
    /// every wake of @a or @b.
    pub fn sleep_until_on_either(&self, a: &EventCount, b: &EventCount, mut cond: impl FnMut() -> bool) {
        loop {
            let (seen_a, seen_b) = (a.snapshot(), b.snapshot());
            if cond() || self.should_stop() {
                return;
            }

            let mut select = pin!(None);
            let (mut wait, [woken_a, woken_b, stopped]) = Select::new(select.as_mut(), waiter::Sync::current());
            let (mut wake_a, mut wake_b, mut stop) = (pin!(None), pin!(None), pin!(None));
            a.input(wake_a.as_mut(), seen_a, woken_a);
            b.input(wake_b.as_mut(), seen_b, woken_b);
            self.on_stop(stop.as_mut(), stopped);
            (&mut wait).wait_sync(Sleep::IDLE.freezable());
        }
    }

    /// Its thread, for a backtrace: printed outside the lock, as that allocates.
    pub fn thread(&self) -> Option<ThreadRef> {
        self.thread.lock().as_ref().map(Kthread::thread)
    }
}

#[pinned_drop]
impl PinnedDrop for Daemon {
    fn drop(self: Pin<&mut Self>) {
        self.stop();
    }
}
