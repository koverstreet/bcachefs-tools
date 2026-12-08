// SPDX-License-Identifier: GPL-2.0

//! A Budget: bytes in use against a limit, each Charge a ref of its size.
//!
//! As a refcount's, a Charge has no lifetime: a Budget is only ever made
//! pinned, and its drop waits for every Charge to be given back. A Charge's
//! wake is under the lock, so its unlock is the last it touches of the Budget:
//! the drop, seeing nothing charged under the lock, can't race one.

use core::pin::Pin;
use crate::locking::{Locked, SpinLockIrq};
use crate::new_lock;
use crate::util::futex::EventCount;
use crate::util::sleep::Sleep;
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

#[pin_data(PinnedDrop)]
pub struct Budget {
    #[pin]
    used:  Locked<SpinLockIrq, usize>,
    /// Woken as a Charge is given back
    freed: EventCount,
}

/// @bytes of a Budget, given back as it's dropped.
#[must_use = "a charge is given back as soon as it's dropped"]
pub struct Charge {
    budget: &'static Budget,
    bytes:  usize,
}

impl Budget {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self { used <- new_lock!(0), freed: EventCount::new() })
    }

    pub fn used(&self) -> usize {
        *self.used.lock()
    }

    pub fn freed(&self) -> &EventCount {
        &self.freed
    }

    /// @bytes, whatever's charged already.
    pub fn charge(&self, bytes: usize) -> Charge {
        *self.used.lock() += bytes;
        self.charged(bytes)
    }

    /// @bytes, if they fit under @limit - or nothing else is charged, so
    /// what's bigger than the limit still goes, alone.
    pub fn try_charge(&self, bytes: usize, limit: usize) -> Option<Charge> {
        let mut used = self.used.lock();
        if *used != 0 && *used + bytes > limit {
            return None;
        }
        *used += bytes;
        Some(self.charged(bytes))
    }

    /// Until try_charge() of @bytes under @limit would succeed.
    pub fn wait_room(&self, bytes: usize, limit: usize, how: Sleep) {
        let Ok(()) = self.freed.wait_until(how, || {
            let used = self.used();
            (used == 0 || used + bytes <= limit).then_some(())
        });
    }

    fn charged(&self, bytes: usize) -> Charge {
        // only ever pinned, and its drop waits for every charge
        let budget = unsafe { &*core::ptr::from_ref(self) };
        Charge { budget, bytes }
    }
}

#[pinned_drop]
impl PinnedDrop for Budget {
    fn drop(self: Pin<&mut Self>) {
        let Ok(()) = self.freed.wait_until(Sleep::UNINTERRUPTIBLE, || (self.used() == 0).then_some(()));
    }
}

impl Charge {
    /// @bytes of it, as a charge of their own.
    pub fn split_off(&mut self, bytes: usize) -> Charge {
        assert!(bytes <= self.bytes, "splitting {bytes} bytes off a charge of {}", self.bytes);
        self.bytes -= bytes;
        Charge { budget: self.budget, bytes }
    }

    /// Given back, and charged to @to instead, whatever's charged there.
    pub fn move_to(&mut self, to: &Budget) {
        drop(core::mem::replace(self, to.charge(self.bytes)));
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.bytes != 0 {
            let mut used = self.budget.used.lock();
            *used -= self.bytes;
            self.budget.freed.wake();
        }
    }
}
