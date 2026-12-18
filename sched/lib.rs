// SPDX-License-Identifier: GPL-2.0

//! A futex: sleep until a word changes from a value seen, woken by the
//! word's address - and Sleep, how a thread sleeps. Userspace's is the futex
//! syscall. The kernel's futexes are for userspace addresses, so the
//! kernel's is wait_var_event()'s: its hashed waitqueues, keyed by address.
//!
//! A waiter reads the word, checks its condition, and only if it's going to
//! sleep calls futex_wait() with the value it read - which compares it again
//! once the waiter's queued, so a change in between, and the wake that came
//! with it, isn't lost: it returns at once. A waker writes the word, then
//! wakes.
//!
//! And in userspace, the scheduler, in user: each thread's task_struct,
//! schedule() and wake_up_process(). The kernel's are the kernel's.

// no_std comes from the kernel builds' command lines, as fs/mod.rs says.
// The kernel build's cfgs are its .config's, which this crate doesn't declare,
// as fs/mod.rs says.
#![cfg_attr(kernel, allow(unexpected_cfgs))]

use core::convert::Infallible;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

#[cfg(kernel)]
#[path = "kernel.rs"]
mod port;
#[cfg(not(kernel))]
#[path = "user/mod.rs"]
pub mod user;
#[cfg(not(kernel))]
use user as port;

pub use port::{jiffies, HZ, TASK_FREEZABLE, TASK_IDLE, TASK_INTERRUPTIBLE, TASK_KILLABLE, TASK_NOLOAD,
               TASK_RUNNING, TASK_UNINTERRUPTIBLE, TASK_WAKEKILL};

/// A word futex_wait() can wait on.
pub trait FutexWord: Sync {
    type Val: Copy + Eq;

    fn load(&self, order: Ordering) -> Self::Val;

    /// futex_wait(), for at most @timeout jiffies: false if that ran out.
    #[cfg(not(kernel))]
    #[doc(hidden)]
    fn wait(&self, expected: Self::Val, timeout: Option<usize>) -> bool;

    /// futex_wake().
    #[cfg(not(kernel))]
    #[doc(hidden)]
    fn wake(w: *const Self, n: usize);
}

impl FutexWord for AtomicU32 {
    type Val = u32;

    fn load(&self, order: Ordering) -> u32 {
        AtomicU32::load(self, order)
    }

    #[cfg(not(kernel))]
    fn wait(&self, expected: u32, timeout: Option<usize>) -> bool {
        port::wait(self, expected, timeout)
    }

    #[cfg(not(kernel))]
    fn wake(w: *const Self, n: usize) {
        port::wake(w, n)
    }
}

impl FutexWord for AtomicU8 {
    type Val = u8;

    fn load(&self, order: Ordering) -> u8 {
        AtomicU8::load(self, order)
    }

    #[cfg(not(kernel))]
    fn wait(&self, expected: u8, timeout: Option<usize>) -> bool {
        port::wait_byte(self, expected, timeout)
    }

    #[cfg(not(kernel))]
    fn wake(w: *const Self, _n: usize) {
        port::wake_byte(w)
    }
}

/// Sleep, as @how says, while *@w == @expected, until a futex_wake() on @w.
/// Returns at once if it isn't equal; may return spuriously - the caller
/// checks its condition again either way.
pub fn futex_wait<W: FutexWord, E: SleepEnd>(w: &W, expected: W::Val, how: Sleep<E>) -> Result<(), E> {
    #[cfg(kernel)]
    return port::wait(w, expected, how);

    #[cfg(not(kernel))]
    match w.wait(expected, (how.timeout != FOREVER).then_some(how.timeout as usize)) {
        true  => Ok(()),
        false => Err(E::early(SleepError::Timeout)),
    }
}

/// Wake up to @n waiters on @w - usize::MAX, all - which may be gone: it's
/// only an address, looked up. From any context, an endio's included.
pub fn futex_wake<W: FutexWord>(w: *const W, n: usize) {
    #[cfg(kernel)]
    port::wake(w.cast(), n);

    #[cfg(not(kernel))]
    W::wake(w, n);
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
/// A timeout is in jiffies, for the whole sleep, not each pass: what
/// schedule_timeout() returns, the time left, is the next pass's.
#[derive(Clone, Copy)]
pub struct Sleep<E = Infallible> {
    state:   u32,
    io:      bool,
    timeout: isize,
    _e:      PhantomData<E>,
}

/// MAX_SCHEDULE_TIMEOUT: no timeout
const FOREVER: isize = isize::MAX;

impl<E> Sleep<E> {
    const fn state(state: u32) -> Self {
        Sleep { state, io: false, timeout: FOREVER, _e: PhantomData }
    }

    pub const fn freezable(self) -> Self {
        Sleep { state: self.state | TASK_FREEZABLE, ..self }
    }

    /// io_schedule(): counted as iowait, as wait_on_bit_io() is.
    pub const fn io(self) -> Self {
        Sleep { io: true, ..self }
    }

    pub const fn timeout(self, jiffies: usize) -> Sleep<SleepError> {
        let timeout = if jiffies >= FOREVER as usize { FOREVER - 1 } else { jiffies as isize };
        Sleep { state: self.state, io: self.io, timeout, _e: PhantomData }
    }

    /// What's left of this sleep's timeout, started at @start: for a wait
    /// that sleeps more than once.
    pub fn since(self, start: usize) -> Self {
        if self.timeout == FOREVER {
            return self;
        }
        let left = self.timeout - jiffies().wrapping_sub(start) as isize;
        Sleep { timeout: left.max(0), ..self }
    }

    /// The task state it sleeps in.
    pub fn task_state(&self) -> u32 {
        self.state
    }

    pub fn is_io(&self) -> bool {
        self.io
    }

    /// What schedule_timeout() is given: MAX_SCHEDULE_TIMEOUT for none.
    pub fn jiffies_left(&self) -> isize {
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
