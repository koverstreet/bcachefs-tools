// SPDX-License-Identifier: GPL-2.0

use core::cell::UnsafeCell;
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, AtomicU32, Ordering::{Acquire, Relaxed, Release}};
use crate::util::alloc::init_at;
use crate::util::atomic::try_update;
use crate::util::futex::{futex_wait, futex_wake};
use crate::util::place::Placed;
use crate::util::refcount::{RefGuard, Refcount, TryRefcount, WaitableRef};
use crate::util::sleep::Sleep;
use pin_init::{pin_init_from_closure, PinInit};

/// A count and its value, as an Arc's, but not owning its memory: it starts
/// at one, the owner's ref. The value is had only through a ref, and the put
/// that leaves none, once it's stopped, drops it; the owner frees the memory
/// after wait(). For slow paths: PercpuRef is percpu.
///
/// wait() sleeps on the count itself: the store of RELEASED, after the value's
/// dropped, is the last write a put makes, and the wake after it only hashes
/// the address - so wait() returning, and the owner freeing it, can't race a
/// put still touching it.
#[repr(C)]
#[derive(cstruct_macros::Fields)]
pub struct AtomicRef<T> {
    count: AtomicU32,
    value: UnsafeCell<ManuallyDrop<T>>,
}

const STOPPED: u32 = 1 << 31;
const RELEASED: u32 = 1 << 30;

unsafe impl<T: Send + Sync> Send for AtomicRef<T> {}
unsafe impl<T: Send + Sync> Sync for AtomicRef<T> {}

impl<T> AtomicRef<T> {
    pub const fn new(value: T) -> Self {
        AtomicRef { count: AtomicU32::new(1), value: UnsafeCell::new(ManuallyDrop::new(value)) }
    }

    /// new(), for a value that's pinned.
    pub fn pin_init<E>(value: impl PinInit<T, E>) -> impl PinInit<Self, E> {
        unsafe {
            pin_init_from_closure(move |slot: *mut Self| {
                (&raw mut (*slot).count).write(AtomicU32::new(1));
                init_at(value, (&raw mut (*slot).value).cast::<T>())
            })
        }
    }

    /// # Safety
    /// A ref is held for as long as the reference lives.
    pub unsafe fn value_held(&self) -> &T {
        unsafe { &*self.value.get() }
    }

    /// By the put that left no refs, once stopped.
    #[cold]
    #[inline(never)]
    fn release(&self) {
        self.drop_value();
        futex_wake(core::ptr::from_ref(&self.count), usize::MAX);
    }

    /// By the last ref: RELEASED is its last write.
    fn drop_value(&self) {
        fence(Acquire);
        unsafe { ManuallyDrop::drop(&mut *self.value.get()) };
        self.count.store(STOPPED | RELEASED, Release);
    }
}

impl AtomicRef<()> {
    pub fn stopped(&self) -> bool {
        self.count.load(Relaxed) & STOPPED != 0
    }

    /// Its owner's ref again, on one stopped and waited out: memory that's
    /// reused, a BtreeTrans's. Until then, tryget() fails, as it does once
    /// it's stopped.
    pub fn restart(&self) {
        ebug_assert!(self.count.load(Relaxed) == STOPPED | RELEASED,
                     "AtomicRef restarted while live: count {:#x}", self.count.load(Relaxed));
        self.count.store(1, Release);
    }
}

impl<T> Drop for AtomicRef<T> {
    fn drop(&mut self) {
        let r = *self.count.get_mut();
        if r & RELEASED == 0 {
            assert!(r == 1, "AtomicRef dropped with refs held: count {r:#x}");
            unsafe { ManuallyDrop::drop(self.value.get_mut()) }
        }
    }
}

impl<T> RefGuard<AtomicRef<T>> {
    pub fn value(&self) -> &T {
        unsafe { self.counted().value_held() }
    }
}

impl<T, A> RefGuard<Placed<AtomicRef<T>, A>>
where
    Placed<AtomicRef<T>, A>: Refcount,
{
    pub fn value(&self) -> &T {
        unsafe { self.counted().value_held() }
    }
}

unsafe impl<T> Refcount for AtomicRef<T> {
    type Target = Self;

    fn target(&self) -> &Self {
        self
    }

    unsafe fn inc(&self) {
        self.count.fetch_add(1, Relaxed);
    }

    unsafe fn dec(&self) {
        if self.count.fetch_sub(1, Release) == STOPPED | 1 {
            self.release();
        }
    }
}

unsafe impl<T> TryRefcount for AtomicRef<T> {
    fn try_inc(&self) -> bool {
        try_update(&self.count, Relaxed, Relaxed, |r| (r & STOPPED == 0).then_some(r + 1)).is_ok()
    }
}

impl<T> WaitableRef for AtomicRef<T> {
    /// With no refs but the owner's, released here, unwoken: the one waiter is
    /// the owner, which waits on the thread that stopped it. So a teardown
    /// with nothing outstanding - a BtreeTrans's, every exit - is a cmpxchg
    /// and a store.
    fn stop(&self) {
        if try_update(&self.count, Release, Relaxed, |r| (r & STOPPED == 0).then_some((r - 1) | STOPPED))
               == Ok(1) {
            self.drop_value();
        }
    }

    fn wait(&self) {
        loop {
            let r = self.count.load(Acquire);
            if r == STOPPED | RELEASED {
                return;
            }
            let Ok(()) = futex_wait(&self.count, r, Sleep::UNINTERRUPTIBLE);
        }
    }
}
