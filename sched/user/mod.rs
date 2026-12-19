// SPDX-License-Identifier: GPL-2.0

//! Userspace's: the scheduler. A task is a thread's - the main thread's,
//! fuse's workers', an executor's own - sleeping on its state, a futex word;
//! or a kthread's, a coroutine on an executor, executor.rs, whose sleep
//! suspends it there. A kthread is created stopped - the first wake starts
//! it - and exits when its function returns; its pid, for messages, is above
//! PID_MAX_LIMIT, no thread's. With the futex, waitqueue.rs, and each
//! thread's io_uring, ring.rs.
//!
//! A thread's wake is a futex wake of its state - except from the thread
//! itself, an endio reaped in its own sleep: it isn't asleep, and its sleep
//! reads the state again before it sleeps.
//!
//! Nothing preempts here, but a sleep inside what may not sleep - a spinlock
//! held, an RCU read section, a CPU pinned - lets another task on the CPU
//! into it: an executor's next coroutine. So a debug build counts those, as
//! preempt_count, and might_sleep() and schedule() check it's zero.

mod executor;
mod waitqueue;
mod ring;
mod rcu;

pub(crate) use waitqueue::{wait, wake};
pub use executor::set_cpu_online;
pub use rcu::{call_rcu, get_state_synchronize_rcu, poll_state_synchronize_rcu, rcu_barrier, rcu_head,
              rcu_read_lock, rcu_read_unlock, start_poll_synchronize_rcu, synchronize_rcu};
pub use ring::{ring_accept, ring_drain, ring_poll, ring_recv, ring_send, ring_submit, ring_supported, RingIo};
use executor::{Coro, Executor, STACK_SIZE};
use ring::ring_sleep;

use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::offset_of;
use core::ptr::{self, null_mut, NonNull};
use core::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering::{Acquire, Relaxed, Release, SeqCst}};
use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, Yielder};
use rustix::thread::futex;
use rustix::time::{clock_gettime, ClockId};
use std::time::Duration;

/// The kernel's: a word.
#[allow(non_camel_case_types)]
pub type c_long = isize;
#[allow(non_camel_case_types)]
pub type c_ulong = usize;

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

#[allow(non_camel_case_types)]
pub struct task_struct {
    usage:             AtomicU32,
    /// The futex word a thread's sleep waits on
    state:             AtomicU32,

    executor:          *const Executor,
    on_rq:             AtomicBool,
    rq_next:           AtomicPtr<task_struct>,
    coro:              UnsafeCell<Option<Coro>>,
    yielder:           Cell<*const Yielder<(), ()>>,
    exited:            Exited,
    should_stop:       AtomicBool,

    pub comm:          [c_char; TASK_COMM_LEN],
    pid:               i32,

    rcu:               rcu_head,
}

impl task_struct {
    fn new(state: u32) -> Self {
        task_struct {
            usage:         AtomicU32::new(1),
            state:         AtomicU32::new(state),
            executor:      ptr::null(),
            on_rq:         AtomicBool::new(false),
            rq_next:       AtomicPtr::new(null_mut()),
            coro:          UnsafeCell::new(None),
            yielder:       Cell::new(ptr::null()),
            exited:        Exited::new(),
            should_stop:   AtomicBool::new(false),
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

static COROUTINE_PIDS: AtomicI32 = AtomicI32::new(1 << 22);

pub fn kthread_create(name: &CStr, thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int, data: *mut c_void)
    -> Option<NonNull<task_struct>>
{
    kthread_create_on(executor::pick(), name, thread_fn, data, STACK_SIZE)
}

pub(super) fn kthread_create_on(executor: *const Executor, name: &CStr,
                                thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int, data: *mut c_void,
                                stack_size: usize) -> Option<NonNull<task_struct>> {
    let stack = DefaultStack::new(stack_size).ok()?;

    let mut t = task_struct {
        executor,
        pid:      COROUTINE_PIDS.fetch_add(1, Relaxed),
        ..task_struct::new(TASK_UNINTERRUPTIBLE)
    };
    for (d, &s) in t.comm[..TASK_COMM_LEN - 1].iter_mut().zip(name.to_bytes()) {
        *d = s as c_char;
    }
    let p = task_alloc(t)?.as_ptr();

    let coro = Coroutine::with_stack(stack, move |y: &Yielder<(), ()>, ()| unsafe {
        (*p).yielder.set(y);
        thread_fn(data);
    });
    unsafe { *(*p).coro.get() = Some(coro) };
    NonNull::new(p)
}

struct Exited(AtomicU32);

const EXITED: u32 = 1;
const THREAD_WAITING: u32 = 2;

impl Exited {
    const fn new() -> Self {
        Exited(AtomicU32::new(0))
    }

    fn set(&self) {
        if self.0.swap(EXITED, Release) & THREAD_WAITING != 0 {
            let _ = futex::wake(&self.0, futex::Flags::PRIVATE, i32::MAX as u32);
        }
        crate::futex_wake(&raw const self.0, usize::MAX);
    }

    fn wait(&self) {
        loop {
            let v = self.0.load(Acquire);
            if v & EXITED != 0 {
                return;
            }
            let Ok(()) = crate::futex_wait(&self.0, v, crate::Sleep::UNINTERRUPTIBLE);
        }
    }

    fn thread_wait(&self) {
        let mut v = self.0.fetch_or(THREAD_WAITING, Acquire) | THREAD_WAITING;
        while v & EXITED == 0 {
            let _ = futex::wait(&self.0, futex::Flags::PRIVATE, v, None);
            v = self.0.load(Acquire);
        }
    }
}

const THREAD_STACK_SIZE: usize = 8 << 20;

/// @f, on a kthread of its own, from an OS thread that isn't an executor:
/// waits for it, on the futex syscall - with no task_struct of its own.
pub fn run_in_kthread<F: FnOnce() -> R + Send, R: Send>(name: &CStr, f: F) -> R {
    assert!(!executor::on_executor(), "run_in_kthread() on an executor would block it");

    struct Run<F, R> {
        f:   Option<F>,
        ret: Option<R>,
    }

    unsafe extern "C" fn run<F: FnOnce() -> R, R>(data: *mut c_void) -> c_int {
        let r = unsafe { &mut *data.cast::<Run<F, R>>() };
        r.ret = Some(r.f.take().expect("run_in_kthread()'s closure, run once")());
        0
    }

    let mut r = Run { f: Some(f), ret: None };
    let t = kthread_create_on(executor::pick(), name, run::<F, R>, (&raw mut r).cast(), THREAD_STACK_SIZE)
        .expect("error creating a kthread")
        .as_ptr();
    unsafe {
        get_task_struct(t);
        wake_up_process(t);
        (*t).exited.thread_wait();
        put_task_struct(t);
    }
    r.ret.expect("run_in_kthread()'s closure, returned")
}

pub fn kthread_should_stop() -> bool {
    unsafe { (*current()).should_stop.load(SeqCst) }
}

/// # Safety
/// @p is kthread_create()'s, live, and not the caller.
pub unsafe fn kthread_stop(p: *mut task_struct) {
    unsafe {
        get_task_struct(p);
        (*p).should_stop.store(true, SeqCst);
        wake_up_process(p);
        (*p).exited.wait();
        put_task_struct(p);
    }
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

pub fn need_resched() -> bool {
    executor::need_resched()
}

pub fn cond_resched() {
    if need_resched() {
        schedule();
    }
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

#[cfg(debug_assertions)]
thread_local! {
    static PREEMPT_COUNT: Cell<u32> = const { Cell::new(0) };
}

#[inline(always)]
pub fn preempt_disable() {
    #[cfg(debug_assertions)]
    PREEMPT_COUNT.set(PREEMPT_COUNT.get() + 1);
}

#[inline(always)]
pub fn preempt_enable() {
    #[cfg(debug_assertions)]
    PREEMPT_COUNT.set(PREEMPT_COUNT.get().checked_sub(1).expect("preempt_enable() unbalanced"));
}

#[cfg(debug_assertions)]
fn preempt_count() -> u32 {
    PREEMPT_COUNT.get()
}

#[inline(always)]
pub fn might_sleep() {
    #[cfg(debug_assertions)]
    assert_eq!(PREEMPT_COUNT.get(), 0, "sleeping in atomic context: a spinlock held, in an RCU read section, or a CPU pinned");
}

/// # Safety
/// @task is a task, live.
pub unsafe fn task_is_coroutine(task: *mut task_struct) -> bool {
    unsafe { !(*task).executor.is_null() }
}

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

fn set_current(p: *mut task_struct) {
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

unsafe extern "C" fn task_free_rcu(head: *mut rcu_head) {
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
    unsafe { call_rcu(&raw mut (*t).rcu, task_free_rcu) };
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
    if s.swap(TASK_RUNNING, SeqCst) == TASK_RUNNING {
        return 0;
    }
    match unsafe { (*p).executor.as_ref() } {
        Some(e) => if unsafe { !(*p).on_rq.swap(true, SeqCst) } {
            unsafe { e.enqueue(p) };
        },
        None if ptr::eq(p, CURRENT.get()) => {}
        None => { let _ = futex::wake(s, futex::Flags::PRIVATE, i32::MAX as u32); }
    }
    1
}

pub fn schedule() {
    might_sleep();

    let t = get_current();
    if let Some(y) = unsafe { (*t).yielder.get().as_ref() } {
        y.suspend(());
        return;
    }

    let s = state(t);
    loop {
        let v = s.load(Acquire);
        if v == TASK_RUNNING {
            break;
        }
        if !ring_sleep(s, v, None) {
            let _ = executor::sleep(|| futex::wait(s, futex::Flags::PRIVATE, v, None));
        }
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

    let t = get_current();
    if let Some(e) = unsafe { (*t).executor.as_ref() } {
        e.sleep_until(t, expire);
        return (expire.wrapping_sub(jiffies()) as c_long).max(0);
    }

    let s = state(t);

    /* schedule(), till @expire: run out, it's woken as the kernel's timer would wake it */
    loop {
        let v = s.load(Acquire);
        if v == TASK_RUNNING {
            break;
        }

        let left = expire.wrapping_sub(jiffies()) as isize;
        if left <= 0 {
            s.store(TASK_RUNNING, Relaxed);
            break;
        }

        let left = Duration::from_nanos((left as u64).saturating_mul(NSEC_PER_JIFFY));
        if !ring_sleep(s, v, Some(left)) {
            let to = futex::Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
            let _ = executor::sleep(|| futex::wait(s, futex::Flags::PRIVATE, v, Some(&to)));
        }
    }

    (expire.wrapping_sub(jiffies()) as c_long).max(0)
}

pub fn io_schedule_timeout(timeout: c_long) -> c_long {
    schedule_timeout(timeout)
}

