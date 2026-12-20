// SPDX-License-Identifier: GPL-2.0

//! Timers are bcachefs-sched's, run by an executor's loop as the kernel's run
//! from its timer softirq; new_timer!() is the kernel port's, its name for
//! the lockdep class there.

pub use bcachefs_sched::user::{Timer as TimerList, TimerFn};

#[macro_export]
macro_rules! new_timer {
    ($func:expr, $name:literal $(,)?) => {
        $crate::os::timer::TimerList::new($func)
    };
}
