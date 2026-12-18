// SPDX-License-Identifier: GPL-2.0

//! Userspace's: the futex syscall, whose words are 32 bits. A byte's waiters
//! wait on its bucket's count of wakes instead, which a wake of any byte
//! hashed there bumps.
//!
//! And the scheduler: each thread's task_struct, current, and sleeping and
//! waking on its state - a futex word.

use bcachefs_shim::c;
use bcachefs_shim::ffi::{c_long, c_ulong};
use core::alloc::Layout;
use core::cell::Cell;
use core::ffi::{c_char, CStr};
use core::mem::offset_of;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{fence, AtomicU32, AtomicU8, AtomicUsize, Ordering::{self, Acquire, Relaxed, Release, SeqCst}};
use rustix::thread::futex;
use rustix::time::{clock_gettime, ClockId};
use std::thread::JoinHandle;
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

/// Jiffies a second.
pub const HZ: usize = 1000;

const NSEC_PER_SEC: u64 = 1_000_000_000;
const NSEC_PER_JIFFY: u64 = NSEC_PER_SEC / HZ as u64;

/// The jiffies count: the kernel's computed from sched_clock(), the coarse
/// monotonic clock here.
pub fn jiffies() -> usize {
    let t = clock_gettime(ClockId::MonotonicCoarse);
    ((t.tv_sec as u64 * NSEC_PER_SEC + t.tv_nsec as u64) / NSEC_PER_JIFFY) as usize
}

pub(crate) fn wait(w: &AtomicU32, expected: u32, timeout: Option<usize>) -> bool {
    let ns = timeout.map(|t| (t as u64).saturating_mul(NSEC_PER_JIFFY));
    let to = ns.map(|ns| futex::Timespec { tv_sec: (ns / NSEC_PER_SEC) as _, tv_nsec: (ns % NSEC_PER_SEC) as _ });
    futex::wait(w, futex::Flags::PRIVATE, expected, to.as_ref()) != Err(rustix::io::Errno::TIMEDOUT)
}

/// By @w's address alone: it may be gone, which the syscall only looks up -
/// failing, or waking whatever waits there now.
pub(crate) fn wake(w: *const AtomicU32, n: usize) {
    let n = i32::try_from(n).unwrap_or(i32::MAX);
    let _ = unsafe { libc::syscall(libc::SYS_futex, w, libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, n) };
}

const BYTE_BUCKET_BITS: u32 = 6;

#[repr(align(64))]
struct ByteBucket(AtomicU32);

static BYTE_BUCKETS: [ByteBucket; 1 << BYTE_BUCKET_BITS] =
    [const { ByteBucket(AtomicU32::new(0)) }; 1 << BYTE_BUCKET_BITS];

fn byte_bucket(w: *const AtomicU8) -> &'static AtomicU32 {
    // hash_ptr(): times the golden ratio, the top bits
    let h = (w.addr() as u64).wrapping_mul(0x61c8864680b583eb) >> (64 - BYTE_BUCKET_BITS);
    &BYTE_BUCKETS[h as usize].0
}

pub(crate) fn wait_byte(w: &AtomicU8, expected: u8, timeout: Option<usize>) -> bool {
    let wakes = byte_bucket(w);
    // the count, then the byte: wake_byte() writes the byte, then bumps it
    let seen = wakes.load(Ordering::SeqCst);
    if w.load(Ordering::SeqCst) != expected {
        return true;
    }
    wait(wakes, seen, timeout)
}

/// Every waiter on the bucket: the syscall can't tell whose byte it was.
pub(crate) fn wake_byte(w: *const AtomicU8) {
    let wakes = byte_bucket(w);
    wakes.fetch_add(1, Ordering::SeqCst);
    wake(wakes, usize::MAX);
}

#[allow(non_camel_case_types)]
pub struct task_struct {
    usage:             AtomicU32,
    /// The futex word a sleep waits on
    state:             AtomicU32,

    /* kthread: */
    pub kthread_flags: AtomicUsize,
    /// Joined by kthread_stop(), or detached when the task's freed
    pub thread:        Option<JoinHandle<()>>,

    pub comm:          [c_char; TASK_COMM_LEN],
    pid:               i32,

    rcu:               c::rcu_head,
}

impl task_struct {
    fn new(state: u32) -> Self {
        task_struct {
            usage:         AtomicU32::new(1),
            state:         AtomicU32::new(state),
            kthread_flags: AtomicUsize::new(0),
            thread:        None,
            comm:          [0; TASK_COMM_LEN],
            pid:           0,
            rcu:           Default::default(),
        }
    }
}

thread_local! {
    static CURRENT: Cell<*mut task_struct> = const { Cell::new(null_mut()) };
}

fn state<'a>(p: *mut task_struct) -> &'a AtomicU32 {
    unsafe { &(*p).state }
}

fn gettid() -> i32 {
    rustix::thread::gettid().as_raw_nonzero().get()
}

fn task_alloc(t: task_struct) -> Option<NonNull<task_struct>> {
    let p = NonNull::new(unsafe { std::alloc::alloc(Layout::new::<task_struct>()) })?.cast::<task_struct>();
    unsafe { p.write(t) };
    Some(p)
}

/// A task for the thread that calls this - not one of kthread_create()'s,
/// which makes its own: the main thread's, a test harness's, fuse's workers.
fn task_new() -> *mut task_struct {
    let t = task_struct { pid: gettid(), ..task_struct::new(TASK_RUNNING) };
    task_alloc(t).expect("error allocating a task_struct").as_ptr()
}

/// A kthread's task, stopped, for its thread to take with set_current().
pub fn kthread_task_new(name: &CStr) -> Option<NonNull<task_struct>> {
    let mut t = task_struct::new(TASK_UNINTERRUPTIBLE);
    for (d, &s) in t.comm[..TASK_COMM_LEN - 1].iter_mut().zip(name.to_bytes()) {
        *d = s as c_char;
    }
    task_alloc(t)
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
///
/// # Safety
/// @p is kthread_task_new()'s, and this its thread.
pub unsafe fn set_current(p: *mut task_struct) {
    unsafe { (*p).pid = gettid() };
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

unsafe extern "C" fn task_free_rcu(head: *mut c::rcu_head) {
    let t = unsafe { head.byte_sub(offset_of!(task_struct, rcu)) }.cast::<task_struct>();
    unsafe {
        t.drop_in_place();
        std::alloc::dealloc(t.cast(), Layout::new::<task_struct>());
    }
}

/*
 * RCU-freed, as the kernel's delayed_put_task_struct(): a waker may hold a
 * task_struct with no ref under rcu_read_lock() - a Done's completer does.
 */
unsafe fn __put_task_struct(t: *mut task_struct) {
    unsafe { c::call_rcu(&raw mut (*t).rcu, Some(task_free_rcu)) };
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

pub fn schedule() {
    let s = state(get_current());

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
    let ns = (timeout as u64).saturating_mul(NSEC_PER_JIFFY);
    let Some(deadline) = Instant::now().checked_add(Duration::from_nanos(ns)) else {
        schedule();
        return timeout;
    };

    let s = state(get_current());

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
