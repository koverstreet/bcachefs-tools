// SPDX-License-Identifier: GPL-2.0

//! The kernel's futex: wait_var_event() and wake_up_var(), built from their
//! parts. Every waiter is exclusive, so a wake of n wakes n of a word's
//! waiters, as a futex's does. The originals don't do that: wake_up_var()
//! wakes one exclusive waiter, and wait_var_event()'s waiters aren't
//! exclusive.

use core::ffi::{c_int, c_void};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{fence, Ordering};
use bcachefs_errno::Errno;
use kernel::bindings as c;
use kernel::ffi::c_long;
use kernel::task::MAX_SCHEDULE_TIMEOUT;
use crate::{FutexWord, Sleep, SleepEnd, SleepError};
use crate::time::{Clock, Coarse, Deadline, Instant};

pub use kernel::bindings::{TASK_FREEZABLE, TASK_IDLE, TASK_INTERRUPTIBLE, TASK_KILLABLE, TASK_NOLOAD,
                           TASK_RUNNING, TASK_UNINTERRUPTIBLE, TASK_WAKEKILL};

/// jiffies_64: a variable the timer interrupt writes, read as READ_ONCE()
/// would, or by get_jiffies_64() where a u64 isn't read in one load.
impl Clock for Coarse {
    const TICKS_PER_SEC: u64 = c::HZ as u64;

    #[cfg(CONFIG_64BIT)]
    fn read() -> u64 {
        unsafe { ptr::read_volatile(&raw const c::jiffies_64) }
    }

    #[cfg(not(CONFIG_64BIT))]
    fn read() -> u64 {
        unsafe { c::get_jiffies_64() }
    }
}

/// Asleep till woken, or @deadline - None, never - passes: an hrtimer over
/// its window, absolute, as the window is the same every pass.
pub(crate) fn schedule_deadline(deadline: Option<Deadline<Coarse>>) {
    let Some(d) = deadline else {
        unsafe { c::schedule() };
        return;
    };
    let left = d.until - Instant::now();
    let mut expires = unsafe { c::ktime_get() }.saturating_add(left.as_nanos().min(i64::MAX as u64) as i64);
    unsafe { c::schedule_hrtimeout_range(&mut expires, d.slack.as_nanos(), c::hrtimer_mode_HRTIMER_MODE_ABS) };
}

/// schedule_deadline(), counted as iowait: io_schedule_timeout(), as the iowait
/// accounting around an hrtimer sleep isn't exported. Its slack is the timer
/// wheel's, up to an eighth of the delay.
pub(crate) fn io_schedule_deadline(deadline: Option<Deadline<Coarse>>) {
    let left = deadline.map_or(MAX_SCHEDULE_TIMEOUT, |d| {
        (d.until - Instant::now()).ticks().min(MAX_SCHEDULE_TIMEOUT as u64 - 1) as c_long
    });
    unsafe { c::io_schedule_timeout(left) };
}

/// A sleep that ended early, as its syscall returns it: a signal's is
/// ERESTARTSYS, restarted if the handler allows.
impl From<SleepError> for Errno {
    fn from(e: SleepError) -> Errno {
        match e {
            SleepError::Signal  => Errno::new(c::ERESTARTSYS as i32).unwrap(),
            SleepError::Timeout => Errno::ETIMEDOUT,
        }
    }
}

pub(crate) fn wait<W: FutexWord, E: SleepEnd>(w: &W, expected: W::Val, how: Sleep<E>) -> Result<(), E> {
    let var = ptr::from_ref(w).cast_mut().cast::<c_void>();
    let wq = unsafe { c::__var_waitqueue(var) };
    let mut entry = MaybeUninit::<c::wait_bit_queue_entry>::uninit();
    unsafe { c::init_wait_var_entry(entry.as_mut_ptr(), var, c::WQ_FLAG_EXCLUSIVE as c_int) };
    let we = unsafe { &raw mut (*entry.as_mut_ptr()).wq_entry };

    let signal = unsafe { c::prepare_to_wait_event(wq, we, how.task_state() as c_int) } != 0;
    let ret = if w.load(Ordering::Relaxed) != expected {
        Ok(())
    } else if signal {
        Err(E::early(SleepError::Signal))
    } else if how.timed_out() {
        Err(E::early(SleepError::Timeout))
    } else {
        how.schedule();
        // run out, but the word's moved: a wake taken for one is a wake
        // reported, or a wake of one would be lost
        if how.timed_out() && w.load(Ordering::Relaxed) == expected {
            Err(E::early(SleepError::Timeout))
        } else {
            Ok(())
        }
    };
    unsafe { c::finish_wait(wq, we) };
    ret
}

pub(crate) fn wake(addr: *const (), n: usize) {
    let var = addr.cast_mut().cast::<c_void>();
    let wq = unsafe { c::__var_waitqueue(var) };

    // waitqueue_active(): the word's write before it, as a waiter's queueing
    // is before its read of the word
    fence(Ordering::SeqCst);
    if unsafe { ptr::read_volatile(&raw const (*wq).head.next) == &raw mut (*wq).head } {
        return;
    }

    let mut key = c::wait_bit_key { flags: var.cast(), bit_nr: -1, timeout: 0 };
    // __wake_up()'s 0 is all
    let nr = c_int::try_from(n).unwrap_or(0);
    unsafe { c::__wake_up(wq, c::TASK_NORMAL, nr, (&raw mut key).cast()) };
}
