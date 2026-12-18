// SPDX-License-Identifier: GPL-2.0

//! KthreadRef is a kthread by a ref on its task_struct: made stopped, woken,
//! stopped - kthread_create(), wake_up_process(), kthread_stop() - to run a
//! closure. The closure is the thread's data pointer, by value: no bigger
//! than one, and nothing to drop - what it uses, its creator keeps for it.
//! So its trampoline, run_raw::<F>(), is one function, the closure inlined
//! into it. Its drop only puts the ref, as a thread that exits by itself - a
//! task's, util::task - may be the one dropping it.
//!
//! The kthreads themselves are below: a std thread with the shim's
//! task_struct, created stopped - in schedule() till woken - to run its
//! function, then exit, which kthread_stop() joins.

use super::sched::{get_current, get_task_struct, kthread_task_new, linux_thread_exit, linux_thread_init,
                   put_task_struct, schedule, set_current, task_struct, wake_up_process, ThreadRef};
use crate::util::alloc::AllocError;
use crate::util::errno::Errno;
use crate::util::Printbuf;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::fmt;
use core::mem::{align_of, needs_drop, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[path = "../kthread.rs"]
mod common;
pub use common::*;

unsafe extern "C" fn run_raw<F: FnOnce()>(data: *mut c_void) -> c_int {
    // SAFETY: create() wrote an F here
    let f = unsafe { (&raw const data).cast::<F>().read() };
    f();
    0
}

/// A kthread, by a ref on its task_struct.
pub struct KthreadRef(ThreadRef);

impl KthreadRef {
    /// Created stopped, to run @f once it's woken - or once it's stopped, if
    /// it's stopped first: @f checks it was started.
    ///
    /// # Safety
    /// What @f uses lives until it returns, or the thread's stopped.
    pub unsafe fn create<F: FnOnce() + Send>(name: fmt::Arguments<'_>, f: F) -> Result<Self, Errno> {
        // the data pointer, as the kernel port's: there, a thread stopped
        // before it ran never calls @f, so it mustn't need dropping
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
            kthread_create_name(run_raw::<F>, data, name_buf.as_c_str().as_ptr().cast())
        }?;
        // so it can be stopped after it's exited
        unsafe { get_task_struct(task.as_ptr()) };
        Ok(Self(ThreadRef(task)))
    }

    /// Start it, or wake it from a sleep: wake_up_process().
    pub fn wake(&self) {
        unsafe { wake_up_process(self.0.as_ptr()) };
    }

    /// Tell it to stop, and wait for it to: never from the thread itself. It
    /// may have returned already, or never have run.
    pub fn stop(self) {
        unsafe { kthread_stop(self.0.as_ptr()) };
    }
}

/// The kernel port's: there's no freezer here.
pub fn set_freezable() {}

pub fn freezing() -> bool {
    false
}

pub fn try_to_freeze() -> bool {
    false
}

// ── The kthreads: a std thread and the shim's task_struct ──────────────────

const KTHREAD_SHOULD_STOP: u32 = 1;

fn kthread_flags<'a>(p: *mut task_struct) -> &'a AtomicUsize {
    unsafe { &(*p).kthread_flags }
}

struct Start {
    task:      *mut task_struct,
    thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int,
    data:      *mut c_void,
}

unsafe impl Send for Start {}

fn kthread_start_fn(s: Start) {
    unsafe {
        set_current(s.task);
        linux_thread_init();
        schedule();
        (s.thread_fn)(s.data);

        put_task_struct(s.task);
        linux_thread_exit();
    }
}

/// kthread_create(), the name formatted: created stopped - wake_up_process()
/// starts it.
pub(crate) unsafe fn kthread_create_name(thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int,
                                         thread_data: *mut c_void,
                                         name: *const c_char) -> Result<NonNull<task_struct>, Errno> {
    let name = unsafe { CStr::from_ptr(name) };
    let task = kthread_task_new(name).ok_or(AllocError)?;
    let p = task.as_ptr();

    let start = Start { task: p, thread_fn, data: thread_data };
    match std::thread::Builder::new()
        .name(name.to_string_lossy().into_owned())
        .stack_size(256 << 10)
        .spawn(move || kthread_start_fn(start))
    {
        Ok(handle) => {
            unsafe { (*p).thread = Some(handle) };
            Ok(task)
        }
        Err(e) => {
            unsafe { put_task_struct(p) };
            Err(e.into())
        }
    }
}

/// Whether this kthread should return now: someone's called kthread_stop()
/// on it, which waits for it to.
pub(crate) fn kthread_should_stop() -> bool {
    let p = get_current();
    kthread_flags(p).load(SeqCst) & (1 << KTHREAD_SHOULD_STOP) != 0
}

/// Set kthread_should_stop() for @p, wake it, and wait for it to exit. It
/// may never have been woken: it runs its function, then exits.
pub(crate) unsafe fn kthread_stop(p: *mut task_struct) -> i32 {
    unsafe {
        get_task_struct(p);

        kthread_flags(p).fetch_or(1 << KTHREAD_SHOULD_STOP, SeqCst);
        wake_up_process(p);
        if let Some(thread) = (*p).thread.take() {
            let _ = thread.join();
        }

        put_task_struct(p);
    }
    0
}
