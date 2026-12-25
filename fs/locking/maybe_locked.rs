// SPDX-License-Identifier: GPL-2.0

//! A lock its owner takes only once others may: until the owner's
//! set_locked(), what it protects is the owner's alone, reached without the
//! lock; from then on, the owner's and everyone else's, by lock(). The flag
//! only goes from unlocked to locked. lock() before it's set would race the
//! owner, and panics.
//!
//! The owner is whoever has the Owner, one at a time: owner()'s caller keeps
//! that, as nothing checks it.

use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use pin_init::{pin_data, pin_init, PinInit};
use crate::locking::{ExclusiveGuard, Locked, RawLock};

#[pin_data]
pub struct MaybeLocked<L: RawLock, G> {
    #[pin]
    lock:   Locked<L, G>,
    locked: AtomicBool,
}

impl<L: RawLock, G> MaybeLocked<L, G> {
    pub fn new<E>(lock: impl PinInit<Locked<L, G>, E>) -> impl PinInit<Self, E> {
        pin_init!(Self { lock <- lock, locked: AtomicBool::new(false) }? E)
    }

    /// # Safety
    /// No other Owner of it is out.
    pub unsafe fn owner(&self) -> Owner<'_, L, G> {
        Owner(self)
    }

    pub fn get_mut(self: Pin<&mut Self>) -> &mut G {
        unsafe { self.get_unchecked_mut() }.lock.get_mut()
    }

    pub fn lock(&self) -> ExclusiveGuard<'_, L, G> {
        assert!(self.locked.load(Ordering::Acquire), "MaybeLocked::lock() before its owner set_locked()");
        self.lock.lock()
    }
}

pub struct Owner<'a, L: RawLock, G>(&'a MaybeLocked<L, G>);

impl<L: RawLock, G> Owner<'_, L, G> {
    pub fn is_locked(&self) -> bool {
        self.0.locked.load(Ordering::Relaxed)
    }

    pub fn set_locked(&mut self) {
        self.0.locked.store(true, Ordering::Release)
    }

    pub fn get(&mut self) -> OwnerGuard<'_, L, G> {
        match self.is_locked() {
            true  => OwnerGuard::Locked(self.0.lock.lock()),
            false => OwnerGuard::Unlocked(unsafe { &mut *self.0.lock.data_ptr().cast_mut() }),
        }
    }
}

pub enum OwnerGuard<'a, L: RawLock, G> {
    Unlocked(&'a mut G),
    Locked(ExclusiveGuard<'a, L, G>),
}

impl<L: RawLock, G> Deref for OwnerGuard<'_, L, G> {
    type Target = G;

    fn deref(&self) -> &G {
        match self {
            Self::Unlocked(g) => g,
            Self::Locked(g)   => g,
        }
    }
}

impl<L: RawLock, G> DerefMut for OwnerGuard<'_, L, G> {
    fn deref_mut(&mut self) -> &mut G {
        match self {
            Self::Unlocked(g) => g,
            Self::Locked(g)   => g,
        }
    }
}
