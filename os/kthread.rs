// SPDX-License-Identifier: GPL-2.0

//! A Daemon is a long-lived task, from its start to its stop, run where its
//! Spawn says: on a kthread of its own - the reconcile thread, copygc,
//! journal reclaim, a ThreadWithFile's job - which may block, and sleeps with
//! sleep_until(); or on a workqueue, awaiting sleep_until_async(). Jobs
//! fanned out and joined are util::par's.
//!
//! The task's in a box the Daemon keeps till it's stopped. Its done - on its
//! kthread, which then exits - completes @exited, which stop() waits for
//! before it drops the box. So the box is 'static, and its home's BackRef to
//! @exited sound: the Daemon's owner stops it before the queue and task list
//! it runs on go, and the Daemon stops it as it drops.
//!
//! A daemon is kicked when there's work for it - kick(): an EventCount's
//! wake. Its task notes the count before a pass and sleeps after it until
//! the count's moved - or a timer, or a stop: a Select of each. The stop's an
//! Attachable, completed before stop() waits for the task, which its sleeps
//! attach to - the task's, and those of the threads it fans its work out to,
//! reconcile's phys threads. Both are the Daemon's, not the task's: the task,
//! and what it calls into, find them by the filesystem. C's daemons kept the
//! count themselves, next to an RCU pointer to the thread to wake.
//!
//! Both ports have them alike, over each one's KthreadRef: its kthread.rs
//! brings this in beside its own.

use super::KthreadRef;
use crate::os::sched::ThreadRef;
use crate::util::backref::BackRef;
use crate::util::errno::Errno;
use crate::locking::{Locked, Mutex, SpinLockIrq};
use crate::util::futex::EventCount;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Attachable, DynComplete, DynDone, OwnerDone, Resumable, Resume, Select, Spawn, TaskBox,
    TaskList, TaskSlot, WaitLlistCompletion, WaitSync};
use core::pin::{pin, Pin};
use core::ptr::NonNull;
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

impl KthreadRef {
    pub fn thread(&self) -> ThreadRef {
        self.0.clone()
    }
}

/// A daemon's task's home: the Daemon's @exited, which its done completes.
pub struct Home(BackRef<Attachable>);

struct Exited;

impl OwnerDone<Home> for Exited {
    unsafe fn done(home: NonNull<Home>) {
        unsafe { home.as_ref() }.0.complete();
    }
}

/// Started and stopped under @lifecycle, which a stop holds till the task's
/// gone: so the stop and exit a start rearms have nothing attached. @task's
/// for looking at it, which a task being stopped may itself do - a backtrace
/// in a message.
#[pin_data(PinnedDrop)]
pub struct Daemon {
    #[pin]
    lifecycle: Locked<Mutex, ()>,
    #[pin]
    task:      Locked<SpinLockIrq, Option<TaskBox<'static, Home>>>,
    kicks:     EventCount,
    stop:      Attachable,
    exited:    Attachable,
}

impl Daemon {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self {
            lifecycle <- crate::new_lock!((), "daemon lifecycle"),
            task      <- crate::new_lock!(None, "daemon task"),
            kicks:    EventCount::new(),
            stop:     Attachable::new(),
            exited:   Attachable::new(),
        })
    }

    /// Started, and not yet stopped - though it may have returned.
    pub fn started(&self) -> bool {
        self.task.lock().is_some()
    }

    /// Start it, unless it's started.
    pub fn start<M>(&self, at: Spawn<'_, '_>, list: &TaskList, make: M) -> Result<(), Errno>
    where
        M: for<'h> AsyncFnOnce<(&'h Home,), Output = ()> + 'static,
        for<'h> <M as AsyncFnOnce<(&'h Home,)>>::CallOnceFuture: Send,
    {
        let _l = self.lifecycle.lock();
        if self.started() {
            return Ok(());
        }

        self.stop.rearm();
        self.exited.rearm();
        let home = Home(unsafe { BackRef::new(&self.exited) });
        let task = TaskSlot::alloc::<_, Errno>(home)?.init::<Exited>(at, list, make)?;
        let task = unsafe { core::mem::transmute::<TaskBox<'_, Home>, TaskBox<'static, Home>>(task) };
        unsafe { task.task().start() };
        *self.task.lock() = Some(task);
        Ok(())
    }

    /// Stop it, and wait for it to: its sleeps end, and its done runs.
    pub fn stop(&self) {
        let _l = self.lifecycle.lock();
        let task = self.task.lock().take();
        if let Some(task) = task {
            self.stop.complete();

            let mut select = pin!(None);
            let (mut wait, [exited]) = Select::new(select.as_mut(), waiter::Sync::current());
            let mut slot = pin!(None);
            self.exited.attach(slot.as_mut(), exited);
            (&mut wait).wait_sync(Sleep::UNINTERRUPTIBLE);
            drop(task);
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

    /// Whether its task's been told to stop: before stop() waits for it.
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

    /// A Select's input, @done, completed by its task's stop: held in @slot
    /// till it drops.
    pub fn on_stop<'s>(&'s self, slot: Pin<&mut Option<WaitLlistCompletion<'s, DynComplete<'s>>>>,
                       done: DynDone<'s>)
    {
        self.stop.attach(slot, done);
    }

    /// Sleep till @cond, checked after every kick - or till its task's told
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

    /// sleep_until(), for a task on a workqueue: resumed @at.
    pub async fn sleep_until_async(&self, mut cond: impl FnMut() -> bool, at: Resume<'_>) {
        loop {
            let seen = self.kicks.snapshot();
            if cond() || self.should_stop() {
                return;
            }

            let mut select = pin!(None);
            let (mut first, [woken, stopped]) = Select::new(select.as_mut(), waiter::Async::current().await);
            let (mut wake, mut stop) = (pin!(None), pin!(None));
            self.kicks.input(wake.as_mut(), seen, woken);
            self.on_stop(stop.as_mut(), stopped);
            first.next().resume_on(at).await;
        }
    }

    /// Its thread, if it's on a kthread of its own, for a backtrace: printed
    /// outside the lock, as that allocates.
    pub fn thread(&self) -> Option<ThreadRef> {
        self.task.lock().as_ref().and_then(|t| t.task().thread())
    }
}

#[pinned_drop]
impl PinnedDrop for Daemon {
    fn drop(self: Pin<&mut Self>) {
        self.stop();
    }
}
