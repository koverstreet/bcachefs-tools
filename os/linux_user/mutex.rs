// SPDX-License-Identifier: GPL-2.0

//! Mutex, for userspace: the kernel's shape - a lock word, and a list of
//! waiters, each in its waiter's memory, the oldest woken by the unlock. A
//! woken waiter tries again, and goes back on if someone took it first.

use crate::locking::{NoInit, RawLock, RawLockBase, RawNestedLock, RawTryLock};
use crate::os::lockdep::LockClass;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, WaitList, WaitSync, WaitlistCompletion};
use core::convert::Infallible;
use core::ffi::CStr;
use core::pin::pin;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release}};

pub struct Mutex {
    locked:  AtomicBool,
    waiters: WaitList<()>,
}

impl RawLockBase for Mutex {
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

/* Zeroed, its WaitList's spinlock is unlocked and its list empty */
unsafe impl NoInit for Mutex {}

impl RawLock for Mutex {
    fn lock(&self) {
        while self.try_lock().is_none() {
            let mut slot = pin!(None);
            let w = WaitlistCompletion::waiter(slot.as_mut(), &self.waiters, (), waiter::Sync::current(),
                                               || !self.locked.load(Relaxed));
            w.completion().wait_sync(Sleep::UNINTERRUPTIBLE);
        }
    }

    unsafe fn unlock(&self, _: ()) {
        self.locked.store(false, Release);
        self.waiters.wake(1, |_| true);
    }

    fn assert_held(&self) {}
}

impl RawTryLock for Mutex {
    fn try_lock(&self) -> Option<()> {
        self.locked.compare_exchange(false, true, Acquire, Relaxed).is_ok().then_some(())
    }
}

impl RawNestedLock for Mutex {
    fn lock_nested(&self, _subclass: u32) {
        self.lock()
    }
}
