// SPDX-License-Identifier: GPL-2.0

//! The scheduler is bcachefs-sched's; here is what of it is the shim's: a
//! thread's registration with RCU and percpu, and ThreadRef.

use crate::c;
use core::ptr::NonNull;

pub use bcachefs_sched::user::*;

pub const PF_MEMALLOC_NOIO:      u32 = 0x00080000;	/* Allocating memory without IO involved */
pub const PF_MEMALLOC_NORECLAIM: u32 = 0x00800000;	/* All allocation requests will clear __GFP_DIRECT_RECLAIM */
pub const PF_MEMALLOC_NOWARN:    u32 = 0x01000000;	/* All allocation requests will inherit __GFP_NOWARN */

/// No memalloc scope: std's allocator takes none.
pub fn memalloc_flags_save(_flags: u32) -> u32 {
    0
}

pub fn memalloc_flags_restore(_flags: u32, _was: u32) {}

/// A ref on a thread's task_struct: to look at it - its backtrace - from
/// another thread, after it's exited too.
pub struct ThreadRef(pub(super) NonNull<task_struct>);

unsafe impl Send for ThreadRef {}
unsafe impl Sync for ThreadRef {}

impl ThreadRef {
    pub fn as_ptr(&self) -> *mut task_struct {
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

/*
 * A thread - a kthread, fuser's workers, a test harness's - registers with
 * RCU and percpu here.
 */
pub fn linux_thread_init() {
    get_current();

    unsafe {
        c::rcu_register_thread();
        super::percpu::thread_init();
    }
}

pub fn linux_thread_exit() {
    ring_drain();
    unsafe { c::rcu_unregister_thread() };
}
