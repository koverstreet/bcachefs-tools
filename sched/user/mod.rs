// SPDX-License-Identifier: GPL-2.0

//! The userspace scheduler. A task is a kthread: a coroutine running on an
//! executor (executor.rs). When it sleeps, it suspends back to its executor.
//! There are no other tasks. An OS thread isn't a task and runs no fs code:
//! executors run kthreads, and any other thread hands its work to one with
//! run_in_kthread(), and waits for it on the futex syscall. A kthread is
//! created stopped - the first wake starts it - and exits when its function
//! returns. Its pid, used in messages, is above PID_MAX_LIMIT, so it's no real
//! thread's. The futex is in waitqueue.rs, and each executor's io_uring in
//! ring.rs.
//!
//! A suspended kthread's backtrace is walked from the frame pointer schedule()
//! saves as it suspends; the build forces frame pointers for this. The walk
//! reads only inside the kthread's stack, which lives as long as its Thread.
//! It can race the kthread waking and read a stale frame record, but never
//! unmapped memory.
//!
//! Nothing preempts a kthread. But if one sleeps where it mustn't - holding a
//! spinlock, in an RCU read section, or with a CPU pinned - the executor's next
//! coroutine runs inside that section. So a debug build counts those sections,
//! as preempt_count, and might_sleep() and schedule() check that it's zero.

mod executor;
mod waitqueue;
mod ring;
mod rcu;
mod timer;

pub(crate) use waitqueue::{wait, wake};
pub use executor::{nr_cpus, possible_cpus, smp_processor_id};
pub use rcu::{call_rcu, get_state_synchronize_rcu, poll_state_synchronize_rcu, rcu_barrier, rcu_head,
              rcu_read_lock, rcu_read_unlock, start_poll_synchronize_rcu, synchronize_rcu};
pub use ring::{ring_accept, ring_poll, ring_recv, ring_send, ring_submit, ring_supported, RingIo};
pub use timer::{Timer, TimerFn};
use executor::{Coro, Executor, STACK_SIZE};

use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::{offset_of, size_of};
use core::ops::Range;
use core::ptr::{self, null_mut, NonNull};
use core::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicUsize,
                        Ordering::{Acquire, Relaxed, Release, SeqCst}};
use corosensei::stack::{DefaultStack, Stack};
use corosensei::{Coroutine, Yielder};
use rustix::thread::futex;
use rustix::time::{clock_gettime, ClockId};
use crate::time::{Clock, Coarse, Deadline, Duration, Instant, Slack};

pub const TASK_RUNNING:         u32 = 0;
pub const TASK_INTERRUPTIBLE:   u32 = 1;
pub const TASK_UNINTERRUPTIBLE: u32 = 2;
pub const TASK_WAKEKILL:        u32 = 128;
pub const TASK_NOLOAD:          u32 = 1024;
pub const TASK_FREEZABLE:       u32 = 1 << 14;
pub const TASK_KILLABLE:        u32 = TASK_WAKEKILL | TASK_UNINTERRUPTIBLE;
pub const TASK_IDLE:            u32 = TASK_UNINTERRUPTIBLE | TASK_NOLOAD;

pub const TASK_COMM_LEN:        usize = 16;

/// The coarse monotonic clock, in ticks of a millisecond.
impl Clock for Coarse {
    const TICKS_PER_SEC: u64 = 1000;

    fn read() -> u64 {
        const NSEC_PER_SEC: u64 = 1_000_000_000;

        let t = clock_gettime(ClockId::MonotonicCoarse);
        (t.tv_sec as u64 * NSEC_PER_SEC + t.tv_nsec as u64) / (NSEC_PER_SEC / Self::TICKS_PER_SEC)
    }
}

pub struct Thread {
    usage:             AtomicU32,
    state:             AtomicU32,

    executor:          &'static Executor,
    on_rq:             AtomicBool,
    rq_next:           AtomicPtr<Thread>,
    coro:              UnsafeCell<Option<Coro>>,
    yielder:           Cell<*const Yielder<(), ()>>,
    exited:            Exited,
    should_stop:       AtomicBool,
    stack:             Range<usize>,
    suspended_fp:      AtomicUsize,

    pub comm:          [c_char; TASK_COMM_LEN],
    pid:               i32,

    rcu:               rcu_head,
}

thread_local! {
    static CURRENT: Cell<*mut Thread> = const { Cell::new(null_mut()) };
}

fn state<'a>(p: *mut Thread) -> &'a AtomicU32 {
    unsafe { &(*p).state }
}

fn task_alloc(t: Thread) -> Option<NonNull<Thread>> {
    let p = NonNull::new(unsafe { std::alloc::alloc(Layout::new::<Thread>()) })?.cast::<Thread>();
    unsafe { p.write(t) };
    Some(p)
}

static COROUTINE_PIDS: AtomicI32 = AtomicI32::new(1 << 22);

pub fn kthread_create(name: &CStr, thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int, data: *mut c_void)
    -> Option<NonNull<Thread>>
{
    kthread_create_on(executor::pick(), name, thread_fn, data, STACK_SIZE)
}

pub(super) fn kthread_create_on(executor: &'static Executor, name: &CStr,
                                thread_fn: unsafe extern "C" fn(*mut c_void) -> c_int, data: *mut c_void,
                                stack_size: usize) -> Option<NonNull<Thread>> {
    let stack = DefaultStack::new(stack_size).ok()?;

    let mut t = Thread {
        usage:        AtomicU32::new(1),
        state:        AtomicU32::new(TASK_UNINTERRUPTIBLE),
        executor,
        on_rq:        AtomicBool::new(false),
        rq_next:      AtomicPtr::new(null_mut()),
        coro:         UnsafeCell::new(None),
        yielder:      Cell::new(ptr::null()),
        exited:       Exited::new(),
        should_stop:  AtomicBool::new(false),
        stack:        stack.limit().get()..stack.base().get(),
        suspended_fp: AtomicUsize::new(0),
        comm:         [0; TASK_COMM_LEN],
        pid:          COROUTINE_PIDS.fetch_add(1, Relaxed),
        rcu:          Default::default(),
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
/// waits for it, on the futex syscall: an OS thread is no Thread.
pub fn run_in_kthread<F: FnOnce() -> R + Send, R: Send>(name: &CStr, f: F) -> R {
    assert!(executor::this().is_none(), "run_in_kthread() on an executor would block it");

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
pub unsafe fn kthread_stop(p: *mut Thread) {
    unsafe {
        get_task_struct(p);
        (*p).should_stop.store(true, SeqCst);
        wake_up_process(p);
        (*p).exited.wait();
        put_task_struct(p);
    }
}

/// The kthread running: null on an OS thread - an executor's own included.
#[inline(always)]
pub fn current() -> *mut Thread {
    CURRENT.get()
}

fn current_kthread() -> &'static Thread {
    unsafe { current().as_ref() }.expect("a task's sleep or wake off a kthread")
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
    current_kthread().state.store(state, Relaxed);
    fence(SeqCst);
}

/// This task running again: __set_current_state(TASK_RUNNING).
pub fn set_current_state_running() {
    current_kthread().state.store(TASK_RUNNING, Relaxed);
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

#[inline(always)]
fn frame_pointer() -> usize {
    let fp: usize;
    #[cfg(target_arch = "x86_64")]
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) fp, options(nomem, nostack, preserves_flags)) };
    #[cfg(target_arch = "aarch64")]
    unsafe { core::arch::asm!("mov {}, x29", out(reg) fp, options(nomem, nostack, preserves_flags)) };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    { fp = 0; }
    fp
}

/// The return addresses on @task's stack, while it's suspended in
/// schedule(): its frame records, from schedule()'s caller's.
///
/// # Safety
/// @task is a task, live while they're read.
pub unsafe fn suspended_frames(task: *mut Thread) -> impl Iterator<Item = usize> {
    const WORD: usize = size_of::<usize>();
    let t = unsafe { &*task };
    let stack = t.stack.clone();
    let mut fp = t.suspended_fp.load(Acquire);

    core::iter::from_fn(move || {
        if fp % WORD != 0 || fp < stack.start || fp + 2 * WORD > stack.end {
            return None;
        }
        let word = |a: usize| unsafe { AtomicUsize::from_ptr(a as *mut usize) }.load(Relaxed);
        let (next, ret) = (word(fp), word(fp + WORD));
        fp = if next > fp { next } else { 0 };
        (ret != 0).then_some(ret)
    })
}

/// # Safety
/// @task is a task, live.
pub unsafe fn task_pid(task: *mut Thread) -> i32 {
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

fn set_current(p: *mut Thread) {
    CURRENT.with(|cur| cur.set(p));
}

/// # Safety
/// @task is a task, live.
pub unsafe fn get_task_struct(task: *mut Thread) -> *mut Thread {
    unsafe { (*task).usage.fetch_add(1, Relaxed) };
    task
}

/// # Safety
/// @t is a task, and the caller's ref on it is put: nothing of the caller's
/// uses it after.
pub unsafe fn put_task_struct(t: *mut Thread) {
    if unsafe { (*t).usage.fetch_sub(1, Release) } == 1 {
        fence(Acquire);
        unsafe { __put_task_struct(t) }
    }
}

unsafe extern "C" fn task_free_rcu(head: *mut rcu_head) {
    let t = unsafe { head.byte_sub(offset_of!(Thread, rcu)) }.cast::<Thread>();
    unsafe {
        t.drop_in_place();
        std::alloc::dealloc(t.cast(), Layout::new::<Thread>());
    }
}

/*
 * RCU-freed, as the kernel's delayed_put_task_struct(): a waker may hold a
 * Thread with no ref under rcu_read_lock() - a Done's completer does.
 */
unsafe fn __put_task_struct(t: *mut Thread) {
    unsafe { call_rcu(&raw mut (*t).rcu, task_free_rcu) };
}

/// 1 if it was woken, 0 if it was running already.
///
/// # Safety
/// @p is a task, live - or RCU-freed, and the caller in a read section.
pub unsafe fn wake_up_process(p: *mut Thread) -> i32 {
    /*
     * A full barrier before the task state, as try_to_wake_up(): else on
     * arm64 the waker's condition store can land after TASK_RUNNING, and
     * the task overwrites that with its sleep state and reads the
     * condition stale - a lost wakeup (six's lock handoff hung on it).
     */
    fence(SeqCst);

    if state(p).swap(TASK_RUNNING, SeqCst) == TASK_RUNNING {
        return 0;
    }
    if unsafe { !(*p).on_rq.swap(true, SeqCst) } {
        unsafe { (*p).executor.enqueue(p) };
    }
    1
}

pub fn schedule() {
    might_sleep();

    let t = current_kthread();
    t.suspended_fp.store(frame_pointer(), Release);
    unsafe { (*t.yielder.get()).suspend(()) };
    t.suspended_fp.store(0, Relaxed);
}

struct Sleeper {
    timer: Timer,
    task:  *mut Thread,
}

unsafe fn wake_sleeper(timer: *mut Timer) {
    unsafe { wake_up_process((*timer.byte_sub(offset_of!(Sleeper, timer)).cast::<Sleeper>()).task) };
}

/// Asleep till woken, or @timeout - None, never - runs out: what's left of it.
/// A timer on the stack wakes it, as the kernel's.
pub fn schedule_timeout(timeout: Option<Duration<Coarse>>) -> Option<Duration<Coarse>> {
    let Some(t) = timeout else {
        schedule();
        return None;
    };
    let d = Deadline::after(t, Slack::Exact);
    let s = Sleeper { timer: Timer::new(wake_sleeper), task: current() };
    s.timer.modify(d);
    schedule();
    drop(s);
    Some(d.until - Instant::now())
}

pub fn io_schedule_timeout(timeout: Option<Duration<Coarse>>) -> Option<Duration<Coarse>> {
    schedule_timeout(timeout)
}

