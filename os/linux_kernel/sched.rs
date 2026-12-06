// SPDX-License-Identifier: GPL-2.0

//! The scheduler's, as Rust calls it: current, schedule(), and for spinning,
//! the clock, need_resched() and whether a task is on a CPU.

use crate::c;
#[cfg(CONFIG_SMP)]
use crate::util::rcu;
use core::ptr::NonNull;

/// A ref on a thread's task_struct: to look at it - its backtrace - from
/// another thread, after it's exited too.
pub struct ThreadRef(pub(super) NonNull<c::task_struct>);

unsafe impl Send for ThreadRef {}
unsafe impl Sync for ThreadRef {}

impl ThreadRef {
    pub fn as_ptr(&self) -> *mut c::task_struct {
        self.0.as_ptr()
    }
}

impl Clone for ThreadRef {
    fn clone(&self) -> Self {
        unsafe { c::get_task_struct(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for ThreadRef {
    fn drop(&mut self) {
        unsafe { c::put_task_struct(self.0.as_ptr()) };
    }
}

/// This thread's task: current.
#[inline(always)]
pub fn current() -> *mut c::task_struct {
    crate::os::percpu::current_task()
}

#[inline(always)]
pub fn schedule() {
    unsafe { c::schedule() }
}

pub fn schedule_timeout(timeout: crate::util::ffi::c_long) -> crate::util::ffi::c_long {
    unsafe { c::schedule_timeout(timeout as _) as _ }
}

pub fn io_schedule_timeout(timeout: crate::util::ffi::c_long) -> crate::util::ffi::c_long {
    unsafe { c::io_schedule_timeout(timeout as _) as _ }
}

/// sched_clock(), in nanoseconds.
#[cfg(CONFIG_SMP)]
#[inline(always)]
pub fn sched_clock() -> u64 {
    unsafe { c::sched_clock() }
}

/* TIF_NEED_RESCHED in current's thread_info, the head of its task_struct */
#[inline(always)]
pub fn need_resched() -> bool {
    let flags = unsafe { core::ptr::read_volatile(&raw const (*current()).thread_info.flags) };
    flags & (1 << c::TIF_NEED_RESCHED) != 0
}

pub const PF_MEMALLOC_NOIO:      u32 = c::PF_MEMALLOC_NOIO;
pub const PF_MEMALLOC_NORECLAIM: u32 = c::PF_MEMALLOC_NORECLAIM;
pub const PF_MEMALLOC_NOWARN:    u32 = c::PF_MEMALLOC_NOWARN;

/// current->flags: the memalloc scopes the task is in.
pub fn memalloc_flags() -> u32 {
    unsafe { (*current()).flags }
}

/// current->flags, which only current writes.
fn current_flags() -> &'static mut u32 {
    unsafe { &mut (*current()).flags }
}

/// Set @flags in current->flags: those of them that were, for
/// memalloc_flags_restore().
pub fn memalloc_flags_save(flags: u32) -> u32 {
    let f = current_flags();
    let was = *f & flags;
    *f |= flags;
    was
}

/// @flags back as memalloc_flags_save() found them: @was set, the rest not.
pub fn memalloc_flags_restore(flags: u32, was: u32) {
    let f = current_flags();
    *f = *f & !flags | was;
}

/// Not in an interrupt - where current is whoever was interrupted - nor a
/// NORECLAIM scope, which every context of ours that can't sleep holds.
pub fn may_sleep() -> bool {
    !unsafe { c::rust_in_interrupt() } && memalloc_flags() & PF_MEMALLOC_NORECLAIM == 0
}

/// This task's state, @state, ordered before what it then checks:
/// set_current_state().
pub fn set_current_state(state: u32) {
    unsafe { c::bch2_set_current_state(state) }
}

/// This task running again: __set_current_state(TASK_RUNNING).
pub fn set_current_state_running() {
    unsafe { c::bch2_set_current_state_running() }
}

/// Caught taken where it can't sleep, as C's might_sleep(): at the caller.
#[track_caller]
#[inline]
pub fn might_sleep() {
    ::kernel::task::might_sleep()
}

/// # Safety
/// @task is a task, live.
pub unsafe fn task_pid(task: *mut c::task_struct) -> i32 {
    unsafe { c::bch2_task_pid(task) }
}

pub fn current_pid() -> i32 {
    unsafe { task_pid(current()) }
}

/// The CPU this task's to be woken on next, for the scheduler.
pub fn set_current_wake_cpu(cpu: i32) {
    unsafe { c::bch2_set_current_wake_cpu(cpu) }
}

/// Whether a signal @state's sleep wakes for is pending: as
/// signal_pending_state(state, current).
pub fn signal_pending_state(state: u32) -> bool {
    unsafe { c::bch2_signal_pending_state(state) }
}

/// Whether @task is running on a CPU: @task is any task's, read under RCU,
/// which a task's freeing waits for.
#[cfg(CONFIG_SMP)]
#[inline(always)]
pub fn owner_on_cpu(task: NonNull<c::task_struct>, _rcu: &rcu::ReadGuard) -> bool {
    unsafe { c::bch2_owner_on_cpu(task.as_ptr()) }
}

/// Whether this thread is a realtime or deadline task: rt_or_dl_task(current).
#[cfg(CONFIG_SMP)]
#[inline(always)]
pub fn rt_or_dl_task_current() -> bool {
    unsafe { c::bch2_rt_or_dl_task_current() }
}
