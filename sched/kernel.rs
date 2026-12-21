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
use crate::{FutexWord, Sleep, SleepEnd, SleepError};
use crate::time::{Clock, Coarse, Duration};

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

/// None, no timeout, is MAX_SCHEDULE_TIMEOUT; a span is short of it.
fn jiffies_arg(timeout: Option<Duration<Coarse>>) -> isize {
    timeout.map_or(isize::MAX, |t| t.ticks().min(isize::MAX as u64 - 1) as isize)
}

/// Asleep till woken, or @timeout - None, never - runs out: what's left of it.
pub fn schedule_timeout(timeout: Option<Duration<Coarse>>) -> Option<Duration<Coarse>> {
    let left = unsafe { c::schedule_timeout(jiffies_arg(timeout)) };
    timeout.map(|_| Duration::from_ticks(left as u64))
}

/// schedule_timeout(), counted as iowait.
pub fn io_schedule_timeout(timeout: Option<Duration<Coarse>>) -> Option<Duration<Coarse>> {
    let left = unsafe { c::io_schedule_timeout(jiffies_arg(timeout)) };
    timeout.map(|_| Duration::from_ticks(left as u64))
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
    } else if how.time_left().is_some_and(Duration::is_zero) {
        Err(E::early(SleepError::Timeout))
    } else {
        let left = if how.is_io() {
            io_schedule_timeout(how.time_left())
        } else {
            schedule_timeout(how.time_left())
        };
        // run out, but the word's moved: a wake taken for one is a wake
        // reported, or a wake of one would be lost
        if left.is_some_and(Duration::is_zero) && w.load(Ordering::Relaxed) == expected {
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
