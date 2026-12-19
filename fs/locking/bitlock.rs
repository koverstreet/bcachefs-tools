// SPDX-License-Identifier: GPL-2.0

//! Waiting on bits of a word: C's wait_on_bit() and wake_up_bit(), on
//! util/futex.rs, as ByteLock is - the same in both builds, where C's are the
//! kernel's bit waitqueues and the shim's.
//!
//! A waiter sleeps on the word's address, so every bit of a word shares one
//! wait: a wake wakes them all, and each rechecks its condition - of the whole
//! word, so a waiter can wait on several bits at once. The waker changes the
//! word first, then wakes; futex_wake() fences between the two, as a
//! waiter's futex_wait() does between its queueing and its read.

use core::sync::atomic::Ordering;
use crate::os::time::Instant;
use crate::util::futex::{futex_wait, futex_wake, FutexWord};
use crate::util::sleep::{Sleep, SleepEnd};

/// Sleep, as @how says, until @cond of @word holds - read with acquire, as
/// test_bit_acquire() is. @how's timeout is for the whole wait.
pub fn wait_until<W: FutexWord, E: SleepEnd>(word: &W, how: Sleep<E>, mut cond: impl FnMut(W::Val) -> bool)
    -> Result<(), E>
{
    let start = Instant::now();
    loop {
        let v = word.load(Ordering::Acquire);
        if cond(v) {
            return Ok(());
        }
        futex_wait(word, v, how.since(start))?;
    }
}

/// Wake everyone waiting on @word - after changing what they wait for. From
/// any context, an endio's included.
pub fn wake<W: FutexWord>(word: &W) {
    futex_wake(core::ptr::from_ref(word), usize::MAX);
}
