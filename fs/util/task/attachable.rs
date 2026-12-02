// SPDX-License-Identifier: GPL-2.0

//! A completion made before anything waits for it, which waits attach to and
//! detach from: a thread's stop, waited for by its sleeps - and by the sleeps
//! of the threads it fans its work out to, at once. Its one completer
//! completes it once, and whatever's attached then with it; attached after,
//! a wait is completed at once - till it's rearmed, for the next thread.
//!
//! A flag over a WaitLlist: a wait goes on the list, then checks the flag;
//! complete() sets the flag, then wakes the list. A wait detached takes the
//! list's other waits with it, completed: their sleeps end early, and check
//! again.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::util::task::{DynComplete, DynDone, WaitLlist, WaitLlistCompletion};

pub struct Attachable {
    done:    AtomicBool,
    waiters: WaitLlist,
}

impl Attachable {
    pub const fn new() -> Self {
        Attachable { done: AtomicBool::new(false), waiters: WaitLlist::new() }
    }

    pub fn done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Completed, once - and what's attached with it.
    pub fn complete(&self) {
        let was = self.done.swap(true, Ordering::AcqRel);
        assert!(!was, "an Attachable completed twice");
        self.waiters.wake();
    }

    /// Not done again, to be completed again: with nothing attached - a
    /// Daemon's stop, rearmed as it starts a thread, the last one gone.
    pub fn rearm(&self) {
        self.done.store(false, Ordering::Relaxed);
    }

    /// @done - a Select's input - completed when this is, or at once if it
    /// has been: on the list in @slot, till it drops.
    pub fn attach<'a>(&'a self, slot: Pin<&mut Option<WaitLlistCompletion<'a, DynComplete<'a>>>>,
                      done: DynDone<'a>)
    {
        WaitLlistCompletion::new(slot, &self.waiters, DynComplete::new(done), || self.done());
    }
}
