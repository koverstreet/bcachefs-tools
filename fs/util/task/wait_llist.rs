// SPDX-License-Identifier: GPL-2.0

//! A waitlist that's one word: an Llist of each waiter's completion, in the
//! waiter's own memory, as a WaitList's are - but singly linked, so nothing
//! comes off it alone. A wake takes every waiter, and so does a waiter going
//! without one, waking the rest with it: for a wait for any change - an
//! EventCount's - whose waiters check their condition again either way.
//!
//! A waiter goes on the list, then checks its condition; a waker changes it,
//! then wakes - a full fence in each, as a WaitList's. A waiter whose entry a
//! wake took waits for that wake's completion of it, the wake's last touch
//! of its memory - spinning, so what takes entries completes them with
//! interrupts off, as a lock's holder would.

use core::marker::PhantomPinned;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{fence, Ordering};
use crate::data_structures::llist::{Llist, LlistNode, LlistOwned};
use crate::llist;
use crate::os::percpu::IrqGuard;
use crate::util::sleep::{Sleep, SleepEnd};
use crate::util::task::{waiter, Complete, Completion, Done, Waiter};

/* What the list sees of a WaitLlistCompletion, whatever its completion */
#[repr(C)]
#[derive(cstruct_macros::Fields)]
struct Waiting {
    node:     LlistNode,
    complete: unsafe fn(NonNull<Waiting>),
}

/// A waiter's entry, while it's on the list: the list's, and completed as
/// it's taken off and dropped.
struct OnList(NonNull<Waiting>);

// completed from any context: what it completes is Complete, which is Sync
unsafe impl Send for OnList {}

// pushed by WaitLlistCompletion::new() alone, whose waiter waits for its
// completion - this one's drop - before its memory goes
unsafe impl LlistOwned for OnList {
    type Target = Waiting;

    fn into_raw(self) -> NonNull<Waiting> {
        ManuallyDrop::new(self).0
    }

    unsafe fn from_raw(p: NonNull<Waiting>) -> Self {
        OnList(p)
    }
}

impl Drop for OnList {
    fn drop(&mut self) {
        unsafe { (self.0.as_ref().complete)(self.0) }
    }
}

pub struct WaitLlist(llist!(OnList, node));

impl WaitLlist {
    pub const fn new() -> Self {
        WaitLlist(Llist::new())
    }

    /// Racy, and unfenced: for a waker whose order against its waiters comes
    /// from elsewhere, wake() out of line if it's true.
    #[inline]
    pub fn has_waiters(&self) -> bool {
        !self.0.is_empty()
    }

    /// Every waiter on it completed: for a change made before, that they
    /// check after they're on.
    pub fn wake(&self) {
        fence(Ordering::SeqCst);
        if !self.0.is_empty() {
            let _irq = IrqGuard::new();
            drop(self.0.take());
        }
    }
}

/// A wait on a WaitLlist: its entry, and its completion, @T - completed by a
/// wake, or by a waiter's going without one. In its waiter's memory, pinned,
/// it's waited on to its end before it goes.
#[repr(C)]
pub struct WaitLlistCompletion<'a, T: Complete> {
    w:    Waiting,
    list: &'a WaitLlist,
    done: T,
    _pin: PhantomPinned,
}

impl<'a, T: Complete> WaitLlistCompletion<'a, T> {
    /// @done, on @list, in @slot - then @ready() checked: true, what it waits
    /// for may have come before it was on, and it's cancelled.
    pub fn new<'s>(mut slot: Pin<&'s mut Option<Self>>, list: &'a WaitLlist, done: T,
                   ready: impl FnOnce() -> bool) -> &'s Self
    {
        unsafe fn complete<T: Complete>(w: NonNull<Waiting>) {
            unsafe { (*w.cast::<WaitLlistCompletion<'_, T>>().as_ptr()).done.complete() }
        }

        slot.set(Some(WaitLlistCompletion {
            w: Waiting { node: LlistNode::new(), complete: complete::<T> },
            list,
            done,
            _pin: PhantomPinned,
        }));
        let wait = slot.into_ref().get_ref().as_ref().expect("just set");

        list.0.push(OnList(NonNull::from(&wait.w)));
        fence(Ordering::SeqCst);
        if ready() {
            wait.cancel();
        }
        wait
    }

    /// Completed, if it isn't: with every waiter on its list, as it can't
    /// come off alone - whether it was still on. If a wake had taken it, that
    /// wake completes it, and it's then waited on.
    pub fn cancel(&self) -> bool {
        if self.done.done() {
            return false;
        }
        let me = NonNull::from(&self.w);
        let _irq = IrqGuard::new();
        self.list.0.take().any(|w| w.0 == me)
    }
}

impl<'a, W: Waiter> WaitLlistCompletion<'a, Done<W>> {
    /// new(), completing a Done born with @waiter.
    pub fn waiter<'s>(slot: Pin<&'s mut Option<Self>>, list: &'a WaitLlist, waiter: W,
                      ready: impl FnOnce() -> bool) -> &'s Self
    {
        Self::new(slot, list, Done::new(waiter), ready)
    }

    pub fn completion(&self) -> Completion<'_, W> {
        Completion::owed(&self.done)
    }
}

impl<'a> WaitLlistCompletion<'a, Done<waiter::Sync>> {
    /// Slept on, as @how says, till it's completed: ended early, it's still
    /// on, and its drop cancels it.
    pub fn sleep_until_done<E: SleepEnd>(&self, how: Sleep<E>) -> Result<(), E> {
        self.done.sleep_until_done(how)
    }
}

impl<T: Complete> Drop for WaitLlistCompletion<'_, T> {
    fn drop(&mut self) {
        self.cancel();
        // a wake that took it is completing it
        while !self.done.done() {
            core::hint::spin_loop();
        }
    }
}
