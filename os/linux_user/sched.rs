// SPDX-License-Identifier: GPL-2.0

//! The scheduler is bcachefs-sched's; here is what of it is the shim's: a
//! thread's registration with RCU and percpu, once however often it's asked -
//! a thread entering fs code asks first, and run_in_kthread() gives the
//! executors - and ThreadRef, and PreemptOff. A thread that registered with
//! RCU is unregistered when it exits, if it didn't say so first: a thread
//! gone from liburcu's registry with its reader still in it is what the next
//! grace period reads.

use crate::c;
use core::cell::RefCell;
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

struct Up;

impl Drop for Up {
    fn drop(&mut self) {
        unsafe { c::rcu_unregister_thread() };
    }
}

thread_local! {
    static UP: RefCell<Option<Up>> = const { RefCell::new(None) };
}

pub fn linux_thread_init() {
    // from another thread-local's drop, at exit, UP may be gone: so is the
    // thread, near enough, and its registration with it
    let _ = UP.try_with(|up| {
        let mut up = up.borrow_mut();
        if up.is_none() {
            get_current();
            unsafe {
                c::rcu_register_thread();
                super::percpu::thread_init();
            }
            *up = Some(Up);
        }
    });
}

pub fn run_in_kthread<R: Send>(name: &core::ffi::CStr, f: impl FnOnce() -> R + Send) -> R {
    set_cpu_online(linux_thread_init);
    bcachefs_sched::user::run_in_kthread(name, f)
}

pub fn linux_thread_exit() {
    ring_drain();
    // from another thread-local's drop, UP may be gone already
    let _ = UP.try_with(|up| up.borrow_mut().take());
}
