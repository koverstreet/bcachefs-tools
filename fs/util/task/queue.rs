// SPDX-License-Identifier: GPL-2.0

//! A TaskQueue is somewhere a task is dispatched to run. A SingleThreadQueue
//! is a single threaded workqueue, without cancellation, whose thread already
//! exists: what's dispatched on it runs only in its owner's run() - a mover's
//! updates, run between its own steps instead of competing with it. A
//! dispatch pushes the task on its Llist - from any context, an endio's - and
//! wakes the queue's EventCount; run() runs them oldest first, in the order
//! the tasks were woken, till the list stays empty. A task runs there only
//! for the awaits that resume it there - Resume::single_thread_queue() - and
//! moves on as its next await says.
//!
//! Its owner is a thread, waiting on the EventCount - or its own work item, a
//! worker of its own while it has tasks and nothing when it's idle: a write
//! point's index updates. Only a dispatch that finds the queue idle - nothing
//! on it, no run kicked or under way - queues the work, which run()s it, on its
//! queue: always the same one, as a work item is non-reentrant only on one.
//! Every other dispatch is the push: what a run under way takes, or the run
//! already queued will.

use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicBool, Ordering::{Relaxed, SeqCst}};
use crate::data_structures::llist::{Llist, LlistOwned};
use crate::llist;
use crate::os::kernel::SetOnce;
use crate::os::workqueue::{CancelledWork, Queue};
use crate::util::errno::Errno;
use crate::util::futex::EventCount;
use crate::util::rcu;
use crate::util::task::{Header, TaskRef};
use cstruct_macros::Init;
use pin_init::{pin_data, pinned_drop};

/// Somewhere a task is dispatched to run, by whatever drains it.
pub trait TaskQueue {
    /// # Safety
    /// @h is a live task's, its caller's to hand over, and handed over here.
    unsafe fn dispatch(&self, h: NonNull<Header>);
}

/// Pinned: its tasks hold its address. Its owner joins them all before it's
/// gone.
#[pin_data(PinnedDrop)]
#[derive(Init)]
#[init(error = Errno)]
pub struct SingleThreadQueue {
    /// A worked one's, never queued for a thread's
    #[pin]
    work:    CancelledWork<single_thread_queue_work>,
    #[init(Llist::new())]
    ready:   llist!(Dispatched, runq_next),
    /// A run is kicked or under way: a dispatch onto it is the push alone
    #[init(AtomicBool::new(false))]
    running: AtomicBool,
    events:  EventCount,
    /// A worked one's: where its work is queued, from set_queue()
    #[init(SetOnce::new())]
    queue:   SetOnce<&'static Queue>,
    /// A dispatch is an RCU reader of it after its task's pushed, when the
    /// task may run, finish and free its owner: so it's an allocation of its
    /// own, a MaybeRcuAlloc, dropped a grace period on - its work cancelled
    /// once no dispatch can queue it - and its owner's drop stays its own.
    #[init(rcu::RcuDropWorkMember::default())]
    _rcu:    rcu::RcuDropWorkMember,
}

/// A task dispatched on a SingleThreadQueue, till it's run there.
pub struct Dispatched(TaskRef);

// a dispatch's task is its queue's alone
unsafe impl LlistOwned for Dispatched {
    type Target = Header;

    fn into_raw(self) -> NonNull<Header> {
        self.0.0
    }

    unsafe fn from_raw(p: NonNull<Header>) -> Self {
        Dispatched(TaskRef(p))
    }
}

fn single_thread_queue_work(q: &SingleThreadQueue) {
    q.run()
}

impl SingleThreadQueue {
    /// Run by a work item of its own from here on, queued on @q - before
    /// anything's dispatched on it.
    ///
    /// # Safety
    /// @q outlives every dispatch onto it.
    pub unsafe fn set_queue(&self, q: &Queue) {
        let q: &'static Queue = unsafe { &*core::ptr::from_ref(q) };
        assert!(self.queue.populate(q), "a SingleThreadQueue's queue set twice");
    }

    /// Woken by every dispatch, and whatever else the owner wakes it with.
    pub fn events(&self) -> &EventCount {
        &self.events
    }

    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    /// Only one thread may run it. It runs what's dispatched meanwhile too,
    /// till the list stays empty.
    pub fn run(&self) {
        loop {
            while self.has_ready() {
                // oldest first, in the order they were woken
                for Dispatched(t) in self.ready.take() {
                    unsafe { t.run(t.0.as_ref().target.get()) };
                }
            }
            self.running.store(false, Relaxed);
            // cleared, then the list read - paired with dispatch()'s fence:
            // a dispatch that saw @running set, and so didn't kick, is seen
            // here, or the next dispatch sees it clear and kicks
            fence(SeqCst);
            if !self.has_ready() || self.running.swap(true, Relaxed) {
                break;
            }
        }
    }
}

impl TaskQueue for SingleThreadQueue {
    unsafe fn dispatch(&self, h: NonNull<Header>) {
        // the task, once pushed, may run, finish and free us: _rcu's
        let _rcu = rcu::read_lock();
        let was_empty = self.ready.push(Dispatched(TaskRef(h)));
        self.events.wake();
        if was_empty {
            // pushed, then @running read - paired with run()'s fence
            fence(SeqCst);
            if !self.running.swap(true, Relaxed) {
                if let Some(&q) = self.queue.as_ref() {
                    self.work.queue(q);
                }
            }
        }
    }
}

#[pinned_drop]
impl PinnedDrop for SingleThreadQueue {
    fn drop(self: Pin<&mut Self>) {
        assert!(!self.has_ready(), "SingleThreadQueue dropped with tasks dispatched to it");
    }
}
