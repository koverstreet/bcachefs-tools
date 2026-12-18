// SPDX-License-Identifier: GPL-2.0

//! RwSem, for userspace: the kernel's shape - a lock word, the readers holding
//! it or WRITER, and a list of waiters, each in its waiter's memory, keyed by
//! what it wants. Writers come first: no reader takes it while a writer waits,
//! and an unlock wakes one writer if there's one waiting, else every reader.
//! A woken waiter tries again, and goes back on if someone took it first.

use crate::locking::{RawLock, RawLockBase, RawReadLock, RawRwLock, RawTryReadLock};
use crate::os::lockdep::LockClass;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, WaitList, WaitSync, WaitlistCompletion};
use core::convert::Infallible;
use core::ffi::CStr;
use core::pin::pin;
use core::sync::atomic::{AtomicU32, Ordering::{Acquire, Relaxed, Release}};

const WRITER: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    Read,
    Write,
}

pub struct RwSem {
    state:           AtomicU32,
    writers_waiting: AtomicU32,
    waiters:         WaitList<Want>,
}

impl RwSem {
    fn read_lockable(&self, state: u32) -> bool {
        state < WRITER - 1 && self.writers_waiting.load(Relaxed) == 0
    }

    fn wait(&self, want: Want, ready: impl FnOnce() -> bool) {
        let mut slot = pin!(None);
        let w = WaitlistCompletion::waiter(slot.as_mut(), &self.waiters, want, waiter::Sync::current(), ready);
        w.completion().wait_sync(Sleep::UNINTERRUPTIBLE);
    }

    fn wake_waiters(&self) {
        if self.waiters.wake(1, |w| *w == Want::Write) == 0 {
            self.waiters.wake(usize::MAX, |w| *w == Want::Read);
        }
    }
}

impl RawLockBase for RwSem {
    type GuardState = ();
    type InitError = Infallible;

    unsafe fn init(l: *mut Self, name: &'static CStr, key: LockClass) -> Result<(), Infallible> {
        unsafe {
            l.write_bytes(0, 1);
            (*l).waiters.init_zeroed(name, key);
        }
        Ok(())
    }
}

impl RawLock for RwSem {
    fn lock(&self) {
        if self.state.compare_exchange(0, WRITER, Acquire, Relaxed).is_ok() {
            return;
        }

        self.writers_waiting.fetch_add(1, Relaxed);
        while self.state.compare_exchange(0, WRITER, Acquire, Relaxed).is_err() {
            self.wait(Want::Write, || self.state.load(Relaxed) == 0);
        }
        self.writers_waiting.fetch_sub(1, Relaxed);
    }

    unsafe fn unlock(&self, _: ()) {
        self.state.store(0, Release);
        self.wake_waiters();
    }

    fn assert_held(&self) {}
}

impl RawReadLock for RwSem {
    fn lock_read(&self) {
        while self.try_lock_read().is_none() {
            self.wait(Want::Read, || self.read_lockable(self.state.load(Relaxed)));
        }
    }

    unsafe fn unlock_read(&self, _: ()) {
        if self.state.fetch_sub(1, Release) == 1 {
            self.wake_waiters();
        }
    }
}

impl RawTryReadLock for RwSem {
    fn try_lock_read(&self) -> Option<()> {
        let mut state = self.state.load(Relaxed);
        while self.read_lockable(state) {
            match self.state.compare_exchange_weak(state, state + 1, Acquire, Relaxed) {
                Ok(_) => return Some(()),
                Err(s) => state = s,
            }
        }
        None
    }
}

impl RawRwLock for RwSem {
    fn assert_held_any(&self) {}
}
