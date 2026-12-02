// SPDX-License-Identifier: GPL-2.0

//! The shim's scheduler: each thread's task_struct, current, and sleeping
//! and waking on its state - a futex word.

use crate::c;
use crate::os::kernel::{jiffies, HZ, NSEC_PER_SEC};
use core::cell::Cell;
use core::ffi::{c_char, c_int, c_void};
use crate::util::ffi::{c_long, c_ulong};
use core::ptr::null_mut;
use core::sync::atomic::{fence, AtomicU32, AtomicUsize, Ordering::{Acquire, Relaxed, Release, SeqCst}};
use rustix::thread::futex;
use std::time::{Duration, Instant};

pub const TASK_RUNNING:         u32 = 0;
pub const TASK_INTERRUPTIBLE:   u32 = 1;
pub const TASK_UNINTERRUPTIBLE: u32 = 2;
pub const TASK_WAKEKILL:        u32 = 128;
pub const TASK_NOLOAD:          u32 = 1024;
pub const TASK_FREEZABLE:       u32 = 1 << 14;

/* Convenience macros for the sake of set_task_state */
pub const TASK_KILLABLE:        u32 = TASK_WAKEKILL | TASK_UNINTERRUPTIBLE;

pub const TASK_IDLE:            u32 = TASK_UNINTERRUPTIBLE | TASK_NOLOAD;

pub const TASK_COMM_LEN:        usize = 16;

pub const PF_MEMALLOC_NOIO:      u32 = 0x00080000;	/* Allocating memory without IO involved */
pub const PF_KTHREAD:            u32 = 0x00200000;	/* I am a kernel thread */
pub const PF_MEMALLOC_NORECLAIM: u32 = 0x00800000;	/* All allocation requests will clear __GFP_DIRECT_RECLAIM */
pub const PF_MEMALLOC_NOWARN:    u32 = 0x01000000;	/* All allocation requests will inherit __GFP_NOWARN */

/// Zeroed, it's a task, not yet a thread's.
#[allow(non_camel_case_types)]
pub struct task_struct {
    pub(super) thread_fn:     Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    pub(super) thread_data:   *mut c_void,

    pub(super) usage:         AtomicU32,
    /// The futex word a sleep waits on
    pub(super) state:         AtomicU32,

    /* kthread: */
    pub(super) kthread_flags: AtomicUsize,

    pub(crate) flags:         u32,

    pub comm:                 [c_char; TASK_COMM_LEN],
    pub(super) pid:           i32,
}

thread_local! {
    static CURRENT: Cell<*mut task_struct> = const { Cell::new(null_mut()) };
}

fn state<'a>(p: *mut task_struct) -> &'a AtomicU32 {
    unsafe { &(*p).state }
}

/// A task for the thread that calls this - not one of kthread_create()'s,
/// which makes its own: the main thread's, a test harness's, fuse's workers.
fn task_new() -> *mut task_struct {
    let p = unsafe { std::alloc::alloc_zeroed(std::alloc::Layout::new::<task_struct>()) }.cast::<task_struct>();
    assert!(!p.is_null(), "error allocating a task_struct");

    unsafe {
        (*p).state = AtomicU32::new(TASK_RUNNING);
        (*p).pid = rustix::thread::gettid().as_raw_nonzero().get();
        (*p).usage = AtomicU32::new(1);
    }
    p
}

/// This thread's task_struct, made the first time it's asked for, if
/// kthread_create() didn't make it.
pub fn get_current() -> *mut task_struct {
    CURRENT.with(|cur| {
        if cur.get().is_null() {
            cur.set(task_new());
        }
        cur.get()
    })
}

/// This thread's task: current.
#[inline(always)]
pub fn current() -> *mut task_struct {
    get_current()
}

/// Nothing preempts us here.
#[inline(always)]
pub fn need_resched() -> bool {
    false
}


/// This task's state, @state, ordered before what it then checks: as
/// set_current_state()'s smp_store_mb().
pub fn set_current_state(state: u32) {
    self::state(current()).store(state, Relaxed);
    fence(SeqCst);
}

/// This task running again: __set_current_state(TASK_RUNNING).
pub fn set_current_state_running() {
    self::state(current()).store(TASK_RUNNING, Relaxed);
}

/// Nothing here can't sleep.
#[inline(always)]
pub fn might_sleep() {}

/// # Safety
/// @task is a task, live.
pub unsafe fn task_pid(task: *mut task_struct) -> i32 {
    unsafe { (*task).pid }
}

pub fn current_pid() -> i32 {
    unsafe { task_pid(current()) }
}

/// Nothing to tell a scheduler here.
pub fn set_current_wake_cpu(_cpu: i32) {}

/// Nothing signals a thread here.
pub fn signal_pending_state(_state: u32) -> bool {
    false
}

/// A kthread's: its own task_struct, before anything asks for one.
pub(crate) fn set_current(p: *mut task_struct) {
    CURRENT.with(|cur| cur.set(p));
}

/// # Safety
/// @task is a task, live.
pub unsafe fn get_task_struct(task: *mut task_struct) -> *mut task_struct {
    unsafe { (*task).usage.fetch_add(1, Relaxed) };
    task
}

/// # Safety
/// @t is a task, and the caller's ref on it is put: nothing of the caller's
/// uses it after.
pub unsafe fn put_task_struct(t: *mut task_struct) {
    if unsafe { (*t).usage.fetch_sub(1, Release) } == 1 {
        fence(Acquire);
        unsafe { __put_task_struct(t) }
    }
}

/*
 * RCU-freed, as the kernel's delayed_put_task_struct(): a waker may hold a
 * task_struct with no ref under rcu_read_lock() - rcuwait does.
 */
unsafe fn __put_task_struct(t: *mut task_struct) {
    unsafe {
        let layout = super::kthread::task_free(t);
        super::alloc::rcu_free_ptr(t.cast(), layout);
    }
}

/* returns true if process was woken up, false if it was already running */
/// # Safety
/// @p is a task, live - or RCU-freed, and the caller in a read section.
pub unsafe fn wake_up_process(p: *mut task_struct) -> i32 {
    /*
     * A full barrier before the task state, as try_to_wake_up(): else on
     * arm64 the waker's condition store can land after TASK_RUNNING, and
     * the task overwrites that with its sleep state and reads the
     * condition stale - a lost wakeup (six's lock handoff hung on it).
     */
    fence(SeqCst);

    let s = state(p);
    let ret = s.swap(TASK_RUNNING, Relaxed) != TASK_RUNNING;
    let _ = futex::wake(s, futex::Flags::PRIVATE, i32::MAX as u32);
    ret as i32
}

/// Sleep while @w is @val, till a futex_wake() on it, or for at most
/// @timeout jiffies: false if that ran out. May return spuriously.
pub fn futex_wait(w: &AtomicU32, val: u32, timeout: Option<usize>) -> bool {
    let ns = timeout.map(|t| (t as u64).saturating_mul(NSEC_PER_SEC / HZ as u64));
    let to = ns.map(|ns| futex::Timespec { tv_sec: (ns / NSEC_PER_SEC) as _, tv_nsec: (ns % NSEC_PER_SEC) as _ });
    futex::wait(w, futex::Flags::PRIVATE, val, to.as_ref()) != Err(rustix::io::Errno::TIMEDOUT)
}

/// Wake a futex_wait() on @w, by its address alone: it may be gone, which the
/// syscall only looks up - failing, or waking whatever waits there now.
pub fn futex_wake(w: *const AtomicU32) {
    let _ = unsafe { libc::syscall(libc::SYS_futex, w, libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, 1) };
}

pub fn schedule() {
    let s = state(get_current());

    unsafe { c::rcu_quiescent_state() };

    loop {
        let v = s.load(Acquire);
        if v == TASK_RUNNING {
            break;
        }
        let _ = futex::wait(s, futex::Flags::PRIVATE, v, None);
    }
}

pub fn schedule_timeout(timeout: c_long) -> c_long {
    /*
     * These two special cases are useful to be comfortable in the caller.
     * Nothing more. We could take MAX_SCHEDULE_TIMEOUT from one of the
     * negative value but I' d like to return a valid offset (>=0) to allow
     * the caller to do everything it want with the retval.
     */
    if timeout == c_long::MAX {
        schedule();
        return timeout;
    }

    /*
     * Another bit of PARANOID. Note that the retval will be 0 since no
     * piece of kernel is supposed to do a check for a negative retval of
     * schedule_timeout() (since it should never happens anyway). You just
     * have the printk() that will tell you if something is gone wrong and
     * where.
     */
    if timeout < 0 {
        eprintln!("schedule_timeout: wrong timeout value {timeout:x}");
        state(get_current()).store(TASK_RUNNING, Relaxed);
        return 0;
    }

    let expire = jiffies().wrapping_add(timeout as c_ulong);
    let ns = (timeout as u64).saturating_mul(NSEC_PER_SEC / HZ as u64);
    let Some(deadline) = Instant::now().checked_add(Duration::from_nanos(ns)) else {
        schedule();
        return timeout;
    };

    let s = state(get_current());

    unsafe { c::rcu_quiescent_state() };

    /* schedule(), till @deadline: run out, it's woken as the kernel's timer would wake it */
    loop {
        let v = s.load(Acquire);
        if v == TASK_RUNNING {
            break;
        }

        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            s.store(TASK_RUNNING, Relaxed);
            break;
        }

        let to = futex::Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
        let _ = futex::wait(s, futex::Flags::PRIVATE, v, Some(&to));
    }

    (expire.wrapping_sub(jiffies()) as c_long).max(0)
}

pub fn io_schedule_timeout(timeout: c_long) -> c_long {
    schedule_timeout(timeout)
}

/*
 * A thread - a kthread, fuser's workers, a test harness's - registers with
 * RCU and percpu here.
 */
pub fn linux_thread_init() {
    let p = get_current();

    unsafe {
        /* only knowable from in here */
        (*p).pid = rustix::thread::gettid().as_raw_nonzero().get();
        c::rcu_register_thread();
        super::percpu::thread_init();
    }
}

pub fn linux_thread_exit() {
    unsafe { c::rcu_unregister_thread() };
}
