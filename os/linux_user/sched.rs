// SPDX-License-Identifier: GPL-2.0

//! The scheduler is bcachefs-sched's, RCU with it; here is what of it is the
//! os's: a thread's bring-up - its task, and its percpu slot - which a thread
//! entering fs code asks for first, however often, and which run_in_kthread()
//! gives the executors; and ThreadRef, and PreemptOff.

use core::marker::PhantomData;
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

pub fn linux_thread_init() {
    get_current();
    super::percpu::thread_init();
}

pub fn run_in_kthread<R: Send>(name: &core::ffi::CStr, f: impl FnOnce() -> R + Send) -> R {
    set_cpu_online(linux_thread_init);
    bcachefs_sched::user::run_in_kthread(name, f)
}

pub fn linux_thread_exit() {
    ring_drain();
}
