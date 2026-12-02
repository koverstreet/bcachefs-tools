// SPDX-License-Identifier: GPL-2.0

//! sleep_until(): the loop every wait is - set the task state, check the
//! condition, schedule() - with the condition a closure, and no wait queue.
//! Whatever makes the condition true wakes the thread itself.
//!
//! The state is set before the check, so a wake landing between the check
//! and schedule() makes schedule() return at once: no wakeup is lost. The
//! condition runs in that state, not TASK_RUNNING, so it mustn't sleep.
//!
//! How a sleep may end is in its type: Sleep<Infallible> - uninterruptible,
//! no timeout - only ends with the condition true, and sleep_until() says so,
//! as Result<T, Infallible>: `let Ok(v) = sleep_until(..)`. Interruptible,
//! killable and timed sleeps are Sleep<SleepError>.

use crate::os::sched;

pub use bcachefs_futex::{Sleep, SleepEnd, SleepError};

/// Sleep, as @how says, until @cond returns Some - which it may at once.
pub fn sleep_until<T, E: SleepEnd>(how: Sleep<E>, mut cond: impl FnMut() -> Option<T>) -> Result<T, E> {
    sched::might_sleep();

    let mut left = how.jiffies_left();
    let ret = loop {
        // SAFETY: our own state; set before the check
        sched::set_current_state(how.task_state());
        if let Some(v) = cond() {
            break Ok(v);
        }
        if left == 0 {
            break Err(E::early(SleepError::Timeout));
        }
        if sched::signal_pending_state(how.task_state()) {
            break Err(E::early(SleepError::Signal));
        }
        left = if how.is_io() {
            sched::io_schedule_timeout(left)
        } else {
            sched::schedule_timeout(left)
        };
    };
    sched::set_current_state_running();
    ret
}
