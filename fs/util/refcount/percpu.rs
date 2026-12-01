// SPDX-License-Identifier: GPL-2.0

//! PercpuRef: a percpu_ref, as a WaitableRef - stop() kills it, wait()
//! returns once its release has run.
//!
//! The release sets released and wakes it as a futex: that store is the last
//! it makes of the PercpuRef, and the wake only hashes the address - so
//! wait() returning, and the owner freeing it, can't race a release still
//! touching it. The count reaching zero comes before the release, in the
//! percpu_ref's own data: waiting on that would race it.

use core::cell::UnsafeCell;
use core::marker::{PhantomData, PhantomPinned};
use core::sync::atomic::{AtomicU32, Ordering::{Acquire, Relaxed, Release}};
use crate::c;
use crate::errcode::BchError;
use crate::util::errno::ret_to_result_void;
use crate::util::alloc::current_gfp;
use crate::util::futex::{futex_wait, futex_wake};
use crate::util::refcount::{Refcount, TryRefcount, WaitableRef};
use crate::util::sleep::Sleep;
use pin_init::{pin_init_from_closure, PinInit, Zeroable};

#[repr(C)]
pub struct PercpuRef {
    r:        UnsafeCell<c::percpu_ref>,
    released: AtomicU32,
    // pinned - a percpu_ref's data points back to it - in a PhantomData: a
    // bare PhantomPinned isn't FFI-safe in a repr(C) struct
    _pin:     PhantomData<PhantomPinned>,
}

// SAFETY: a percpu_ref is got and put from any thread
unsafe impl Send for PercpuRef {}
unsafe impl Sync for PercpuRef {}

/// What a PercpuRef's release does once it's released - is_released(), and
/// wait() returning: its owner woken, if it waits on more than the ref. The
/// ref may be gone by then, freed by its owner: so it isn't handed it.
pub trait OnRelease {
    fn released();
}

impl OnRelease for () {
    fn released() {}
}

unsafe extern "C" fn release<F: OnRelease>(r: *mut c::percpu_ref) {
    // r is a PercpuRef's, at its start
    let r = r.cast::<PercpuRef>();
    let released = unsafe { &raw const (*r).released };
    unsafe { (*released).store(1, Release) };
    futex_wake(released.cast(), usize::MAX);
    F::released();
}

impl PercpuRef {
    /// percpu_ref_init(): one ref, the owner's, which stop() puts.
    pub fn new() -> impl PinInit<Self, BchError> {
        Self::init::<()>(0)
    }

    /// As one stop()ped and waited for, until start(): F's released() runs
    /// each time it's stopped and the last ref is put.
    pub fn new_dead<F: OnRelease>() -> impl PinInit<Self, BchError> {
        Self::init::<F>(c::PERCPU_REF_INIT_DEAD as u32)
    }

    fn init<F: OnRelease>(flags: u32) -> impl PinInit<Self, BchError> {
        let dead = flags & c::PERCPU_REF_INIT_DEAD as u32 != 0;
        unsafe {
            pin_init_from_closure(move |slot: *mut Self| {
                (&raw mut (*slot).released).write(AtomicU32::new(dead as u32));
                (&raw mut (*slot)._pin).write(PhantomData);
                Ok(ret_to_result_void(c::percpu_ref_init(UnsafeCell::raw_get(&raw const (*slot).r),
                                                         Some(release::<F>), flags,
                                                         current_gfp()))?)
            })
        }
    }

    /// Live again, after stop() and wait(): percpu_ref_reinit().
    pub fn start(&self) {
        self.released.store(0, Relaxed);
        unsafe { c::percpu_ref_reinit(self.r.get()) }
    }

    /// Whether it's released: stopped, the last ref put, and its release run -
    /// wait() won't wait.
    pub fn is_released(&self) -> bool {
        self.released.load(Acquire) != 0
    }

    /// Whether no ref is held: stopped, and the last one put.
    pub fn is_zero(&self) -> bool {
        unsafe { c::percpu_ref_is_zero(self.r.get()) }
    }
}

// Zeroed, it was never initialized: percpu_ref_exit() of one frees nothing.
unsafe impl Zeroable for PercpuRef {}

impl Drop for PercpuRef {
    fn drop(&mut self) {
        unsafe { c::percpu_ref_exit(self.r.get()) }
    }
}

unsafe impl Refcount for PercpuRef {
    type Target = Self;

    fn target(&self) -> &Self {
        self
    }

    unsafe fn inc(&self) {
        unsafe { c::percpu_ref_get(self.r.get()) }
    }

    unsafe fn dec(&self) {
        unsafe { c::percpu_ref_put(self.r.get()) }
    }
}

unsafe impl TryRefcount for PercpuRef {
    // the kernel's names are the other way round
    fn try_inc(&self) -> bool {
        unsafe { c::percpu_ref_tryget_live(self.r.get()) }
    }

    fn try_inc_live(&self) -> bool {
        unsafe { c::percpu_ref_tryget(self.r.get()) }
    }
}

impl WaitableRef for PercpuRef {
    fn stop(&self) {
        unsafe { c::percpu_ref_kill(self.r.get()) }
    }

    fn wait(&self) {
        while self.released.load(Acquire) == 0 {
            let Ok(()) = futex_wait(&self.released, 0, Sleep::UNINTERRUPTIBLE);
        }
    }
}
