// SPDX-License-Identifier: GPL-2.0

//! The scheduler is bcachefs-sched's, RCU with it; here are ThreadRef and
//! PreemptOff.

use core::marker::PhantomData;
use core::ptr::NonNull;
use crate::os::time::{Duration, Local};

pub use bcachefs_sched::user::*;

pub const PF_MEMALLOC_NOIO:      u32 = 0x00080000;	/* Allocating memory without IO involved */
pub const PF_MEMALLOC_NORECLAIM: u32 = 0x00800000;	/* All allocation requests will clear __GFP_DIRECT_RECLAIM */
pub const PF_MEMALLOC_NOWARN:    u32 = 0x01000000;	/* All allocation requests will inherit __GFP_NOWARN */

/// No memalloc scope: std's allocator takes none.
pub fn memalloc_flags_save(_flags: u32) -> u32 {
    0
}

pub fn memalloc_flags_restore(_flags: u32, _was: u32) {}

/// Not kept: an executor's OS thread runs every kthread on it.
pub fn current_cputime() -> Option<Duration<Local>> {
    None
}

pub struct PreemptOff(PhantomData<*const ()>);

impl PreemptOff {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        preempt_disable();
        PreemptOff(PhantomData)
    }
}

impl Drop for PreemptOff {
    fn drop(&mut self) {
        preempt_enable();
    }
}

/// A ref on a Thread: to look at it - its backtrace - from
/// another thread, after it's exited too.
pub struct ThreadRef(pub(super) NonNull<Thread>);

unsafe impl Send for ThreadRef {}
unsafe impl Sync for ThreadRef {}

impl ThreadRef {
    pub fn as_ptr(&self) -> *mut Thread {
        self.0.as_ptr()
    }
}

impl Clone for ThreadRef {
    fn clone(&self) -> Self {
        unsafe { get_task_struct(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for ThreadRef {
    fn drop(&mut self) {
        unsafe { put_task_struct(self.0.as_ptr()) };
    }
}
