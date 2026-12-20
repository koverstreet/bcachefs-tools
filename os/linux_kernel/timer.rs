// SPDX-License-Identifier: GPL-2.0

//! Timers: struct timer_list, in a struct Rust defines, run from the timer
//! softirq - as an endio is, so it doesn't sleep. C runs run(), which runs
//! its TimerFn, as userspace's timers run theirs; made with new_timer!(),
//! with a lockdep class per call site: timer_setup().

use crate::c;
use core::cell::UnsafeCell;
use core::ffi::CStr;
use super::time::{Coarse, Deadline};
use core::marker::PhantomPinned;
use core::pin::Pin;
use kernel::sync::LockClassKey;

/// Deleted as it drops, a run under way waited out: C has it by address only
/// while it's pending.
#[repr(C)]
pub struct TimerList {
    timer: UnsafeCell<c::timer_list>,
    func:  TimerFn,
    _pin:  PhantomPinned,
}

// its owner's, wherever it runs; C's timer code synchronizes with its run
unsafe impl Send for TimerList {}

pub type TimerFn = unsafe fn(*mut TimerList);

unsafe extern "C" fn run(timer: *mut c::timer_list) {
    let t = timer.cast::<TimerList>();
    unsafe { ((*t).func)(t) }
}

impl TimerList {
    #[doc(hidden)]
    pub fn new(func: TimerFn, name: &'static CStr, key: Pin<&'static LockClassKey>)
            -> impl ::pin_init::PinInit<Self> {
        unsafe {
            ::pin_init::pin_init_from_closure(move |slot: *mut Self| {
                c::timer_init_key(slot.cast(), Some(run), 0, name.as_ptr().cast(), key.as_ptr());
                (&raw mut (*slot).func).write(func);
                Ok(())
            })
        }
    }

    /// Run at @deadline - moved there if it was pending: mod_timer(). Whether
    /// it was. Its expires is jiffies, the low word of jiffies_64; its slack
    /// the timer wheel's, up to an eighth of the delay.
    pub fn modify(&self, deadline: Deadline<Coarse>) -> bool {
        unsafe { c::mod_timer(self.timer.get(), deadline.until.ticks() as usize) != 0 }
    }

    /// Not pending any more, and not running - waiting out a run that is:
    /// timer_delete_sync(). Whether it was pending.
    pub fn delete_sync(&self) -> bool {
        unsafe { c::timer_delete_sync(self.timer.get()) != 0 }
    }
}

impl Drop for TimerList {
    fn drop(&mut self) {
        self.delete_sync();
    }
}

/// A TimerList's initializer, running C's @func, its lockdep class the call
/// site's, named @name: timer_setup().
#[macro_export]
macro_rules! new_timer {
    ($func:expr, $name:literal $(,)?) => {
        $crate::os::timer::TimerList::new(
            $func,
            const { $crate::util::ffi::c_str(::core::concat!($name, "\0")) },
            ::kernel::static_lock_class!())
    };
}
