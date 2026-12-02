// SPDX-License-Identifier: GPL-2.0

//! KthreadRef is a kthread by a ref on its task_struct: made stopped, woken,
//! stopped - kthread_create(), wake_up_process(), kthread_stop() - to run a
//! closure. The closure is the thread's data pointer, by value: no bigger
//! than one, and nothing to drop - what it uses, its creator keeps for it.
//! So its trampoline, run_raw::<F>(), is one function, the closure inlined
//! into it. Its drop only puts the ref, as a thread that exits by itself - a
//! task's, util::task - may be the one dropping it.
//!
//! Over the kernel's API, through shim.c's wrappers of its macros.

use crate::c;
use crate::util::errno::{errptr_to_result, Errno};
use crate::util::Printbuf;
use core::ffi::{c_int, c_void};
use core::fmt;
use core::mem::{align_of, needs_drop, size_of};
use core::ptr::NonNull;

#[path = "../kthread.rs"]
mod common;
pub use common::*;

unsafe extern "C" fn run_raw<F: FnOnce()>(data: *mut c_void) -> c_int {
    // SAFETY: create() wrote an F here
    let f = unsafe { (&raw const data).cast::<F>().read() };
    f();
    0
}

/// A ref on a kthread's task_struct: to look at it - its backtrace - from
/// another thread, after it's exited too.
pub struct KthreadTask(NonNull<c::task_struct>);

unsafe impl Send for KthreadTask {}
unsafe impl Sync for KthreadTask {}

impl KthreadTask {
    pub fn as_ptr(&self) -> *mut c::task_struct {
        self.0.as_ptr()
    }
}

impl Clone for KthreadTask {
    fn clone(&self) -> Self {
        unsafe { c::get_task_struct(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for KthreadTask {
    fn drop(&mut self) {
        unsafe { c::put_task_struct(self.0.as_ptr()) };
    }
}

/// A kthread, by a ref on its task_struct.
pub struct KthreadRef(KthreadTask);

impl KthreadRef {
    /// Created stopped, to run @f once it's woken - or, in userspace, once
    /// it's stopped, if it's stopped first: @f checks Kthread::should_stop().
    ///
    /// # Safety
    /// What @f uses lives until it returns, or the thread's stopped.
    pub unsafe fn create<F: FnOnce() + Send>(name: fmt::Arguments<'_>, f: F) -> Result<Self, Errno> {
        // the data pointer: in-kernel, a thread stopped before it ran never
        // calls @f, so it mustn't need dropping
        const {
            assert!(size_of::<F>() <= size_of::<*mut c_void>()
                    && align_of::<F>() <= align_of::<*mut c_void>()
                    && !needs_drop::<F>())
        };
        let mut data = core::ptr::null_mut::<c_void>();
        // SAFETY: it fits
        unsafe { (&raw mut data).cast::<F>().write(f) };

        let mut name_buf = Printbuf::new();
        write!(name_buf, "{name}");

        let task = unsafe {
            c::bch2_kthread_create(Some(run_raw::<F>), data, name_buf.as_c_str().as_ptr().cast())
        };
        let task = errptr_to_result(NonNull::new(task).expect("kthread_create() gives a task or an error"))?;
        // so it can be stopped after it's exited
        unsafe { c::get_task_struct(task.as_ptr()) };
        Ok(Self(KthreadTask(task)))
    }

    /// Start it, or wake it from a sleep: wake_up_process().
    pub fn wake(&self) {
        unsafe { c::wake_up_process(self.0.as_ptr()) };
    }

    /// Tell it to stop, and wait for it to: never from the thread itself. It
    /// may have returned already, or never have run.
    pub fn stop(self) {
        unsafe { c::kthread_stop(self.0.as_ptr()) };
    }
}

impl Kthread {
    /// Whether the current thread is a kthread told to stop:
    /// kthread_should_stop() - false on a thread that isn't one.
    pub fn should_stop() -> bool {
        // SAFETY: plain; it checks PF_KTHREAD first
        unsafe { c::bch2_kthread_should_stop() }
    }

    /// Make the current kthread one the freezer stops, as set_freezable():
    /// it's frozen in place in a freezable sleep (Sleep::freezable()), so
    /// every long sleep it does must be one, or it holds up suspend.
    pub fn set_freezable() {
        // SAFETY: of the current task
        let _ = unsafe { c::set_freezable() };
    }

    /// Whether the freezer wants the current thread: freezing(current). A
    /// freezable kthread that can go a long while without a freezable sleep
    /// - copygc, when there's always more to move - checks between pieces of
    /// work, and stops to try_to_freeze().
    pub fn freezing() -> bool {
        // SAFETY: of the current task
        unsafe { c::freezing(crate::os::sched::current()) }
    }

    /// Freeze here, if the freezer wants us, until thawed: try_to_freeze().
    /// Whether it froze. With no locks held - they'd stay held till the thaw.
    pub fn try_to_freeze() -> bool {
        // SAFETY: of the current task
        unsafe { c::try_to_freeze() }
    }
}
