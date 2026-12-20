// SPDX-License-Identifier: GPL-2.0

//! How a thread sleeps and is woken, in both builds:
//!
//! - futex_wait() and futex_wake(): sleep until a word changes, woken by the
//!   word's address. This is the kernel's wait_var_event(), waitqueues hashed
//!   by address: the kernel's own in the module (kernel.rs), and
//!   user/waitqueue.rs in userspace.
//! - Sleep: how to sleep - the task state, whether it counts as IO wait, and
//!   an optional timeout.
//! - time: clocks, instants, durations, and Deadline.
//! - heap: heap order on a slice.
//! - user: the userspace scheduler - executors, kthreads, timers, RCU and
//!   io_uring. The module uses the kernel's.
//!
//! The futex protocol: a waiter reads the word and checks its condition. Only
//! if it's going to sleep does it call futex_wait(), with the value it read.
//! futex_wait() compares the word again once the waiter is queued, and returns
//! at once if it changed, so a change in between, and the wake that came with
//! it, isn't lost. A waker writes the word, then wakes.

// The kernel build passes no_std, and its .config's cfgs, on the command line,
// as fs/mod.rs says: this crate declares neither.
#![cfg_attr(kernel, allow(unexpected_cfgs))]

use core::convert::Infallible;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use time::{Coarse, Duration, Instant};

#[cfg(kernel)]
#[path = "kernel.rs"]
mod port;
#[cfg(not(kernel))]
#[path = "user/mod.rs"]
pub mod user;
#[cfg(not(kernel))]
use user as port;

pub mod heap;
pub mod time;

pub use port::{io_schedule_timeout, schedule_timeout};
pub use port::{TASK_FREEZABLE, TASK_IDLE, TASK_INTERRUPTIBLE, TASK_KILLABLE, TASK_NOLOAD,
               TASK_RUNNING, TASK_UNINTERRUPTIBLE, TASK_WAKEKILL};

/// A word futex_wait() can wait on.
pub trait FutexWord: Sync {
    type Val: Copy + Eq;

    fn load(&self, order: Ordering) -> Self::Val;
}

impl FutexWord for AtomicU32 {
    type Val = u32;

    fn load(&self, order: Ordering) -> u32 {
        AtomicU32::load(self, order)
    }
}

impl FutexWord for AtomicU8 {
    type Val = u8;

    fn load(&self, order: Ordering) -> u8 {
        AtomicU8::load(self, order)
    }
}

/// Sleep, as @how says, while *@w == @expected, until a futex_wake() on @w.
/// Returns at once if it isn't equal; may return spuriously - the caller
/// checks its condition again either way.
pub fn futex_wait<W: FutexWord, E: SleepEnd>(w: &W, expected: W::Val, how: Sleep<E>) -> Result<(), E> {
    port::wait(w, expected, how)
}

/// Wake up to @n waiters on @w - usize::MAX, all - which may be gone: it's
/// only an address, looked up. From any context, an endio's included.
pub fn futex_wake<W: FutexWord>(w: *const W, n: usize) {
    port::wake(w.cast(), n);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepError {
    /// A signal, for an interruptible sleep - a fatal one, for a killable
    Signal,
    Timeout,
}

/// How to sleep: the task state, and whether it's counted as waiting on IO.
/// E is what ending without the condition true is: Infallible when it can't.
///
/// A timeout is for the whole sleep, not each pass: what schedule_timeout()
/// returns, the time left, is the next pass's.
#[derive(Clone, Copy)]
pub struct Sleep<E = Infallible> {
    state:   u32,
    io:      bool,
    timeout: Option<Duration<Coarse>>,
    _e:      PhantomData<E>,
}

impl<E> Sleep<E> {
    const fn state(state: u32) -> Self {
        Sleep { state, io: false, timeout: None, _e: PhantomData }
    }

    pub const fn freezable(self) -> Self {
        Sleep { state: self.state | TASK_FREEZABLE, ..self }
    }

    /// io_schedule(): counted as iowait, as wait_on_bit_io() is.
    pub const fn io(self) -> Self {
        Sleep { io: true, ..self }
    }

    pub const fn timeout(self, timeout: Duration<Coarse>) -> Sleep<SleepError> {
        Sleep { state: self.state, io: self.io, timeout: Some(timeout), _e: PhantomData }
    }

    /// What's left of this sleep's timeout, started at @start: for a wait
    /// that sleeps more than once.
    pub fn since(self, start: Instant<Coarse>) -> Self {
        Sleep { timeout: self.timeout.map(|t| t.saturating_sub(start.elapsed())), ..self }
    }

    /// The task state it sleeps in.
    pub fn task_state(&self) -> u32 {
        self.state
    }

    pub fn is_io(&self) -> bool {
        self.io
    }

    /// What schedule_timeout() is given.
    pub fn time_left(&self) -> Option<Duration<Coarse>> {
        self.timeout
    }
}

impl Sleep<Infallible> {
    pub const UNINTERRUPTIBLE: Self = Self::state(TASK_UNINTERRUPTIBLE);
    /// Uninterruptible, without counting toward the load average or hung
    /// task warnings: a wait that may be long and is expected to be.
    pub const IDLE: Self = Self::state(TASK_IDLE);
}

impl Sleep<SleepError> {
    pub const INTERRUPTIBLE: Self = Self::state(TASK_INTERRUPTIBLE);
    pub const KILLABLE: Self = Self::state(TASK_KILLABLE);
}

/// SleepError, or Infallible: a sleep that can't end early never makes one.
/// Copy, so a Sleep is.
pub trait SleepEnd: sealed::Sealed + Copy {
    fn early(e: SleepError) -> Self;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::SleepError {}
    impl Sealed for super::Infallible {}
}

impl SleepEnd for SleepError {
    fn early(e: SleepError) -> Self {
        e
    }
}

impl SleepEnd for Infallible {
    fn early(e: SleepError) -> Self {
        unreachable!("an uninterruptible sleep with no timeout ended early: {e:?}")
    }
}
