// SPDX-License-Identifier: GPL-2.0

//! A deadline's completion: its input - a DynDone, a Select's - completed
//! once the deadline's passed, by a timer; or as the Armed drops, if that's
//! first, the timer deleted. Either way exactly once, and before the drop
//! returns.
//!
//! A Timer is room for one, armed by a borrow: its TimerList is made in place
//! by arm() and dropped with the Armed, so it never moves while it's set up -
//! the kernel's timer_list is tracked by its address.

use core::cell::UnsafeCell;
use core::mem::{offset_of, MaybeUninit};
use crate::new_timer;
use crate::os::time::{Coarse, Deadline};
use crate::os::timer::TimerList;
use crate::util::alloc::init_at;
use crate::util::task::DynDone;

pub struct Timer<'a> {
    timer: UnsafeCell<MaybeUninit<TimerList>>,
    done:  UnsafeCell<Option<DynDone<'a>>>,
}

// shared by its Armed and its run: the Done is taken by the run, or after
// delete_sync() has stopped it
unsafe impl Sync for Timer<'_> {}

#[must_use = "a timer is deleted as its Armed drops"]
pub struct Armed<'t, 'a>(&'t Timer<'a>);

impl<'a> Timer<'a> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Timer { timer: UnsafeCell::new(MaybeUninit::uninit()), done: UnsafeCell::new(None) }
    }

    /// @done completed at @deadline, or as the Armed drops.
    pub fn arm<'t>(&'t mut self, done: DynDone<'a>, deadline: Deadline<Coarse>) -> Armed<'t, 'a> {
        *self.done.get_mut() = Some(done);
        let Ok(()) = unsafe { init_at(new_timer!(Self::run, "bcachefs timer"), self.timer.get_mut().as_mut_ptr()) };
        let armed = Armed(self);
        armed.timer().modify(deadline);
        armed
    }

    unsafe fn run(timer: *mut TimerList) {
        let t = unsafe { &*timer.byte_sub(offset_of!(Self, timer)).cast::<Self>() };
        unsafe { (*t.done.get()).take() }.expect("a timer run twice").complete();
    }
}

impl Armed<'_, '_> {
    fn timer(&self) -> &TimerList {
        unsafe { (*self.0.timer.get()).assume_init_ref() }
    }
}

impl Drop for Armed<'_, '_> {
    fn drop(&mut self) {
        // still pending, it never ran: its completion is ours
        if self.timer().delete_sync() {
            unsafe { (*self.0.done.get()).take() }.expect("a deleted timer, completed").complete();
        }
        unsafe { (*self.0.timer.get()).assume_init_drop() };
    }
}
