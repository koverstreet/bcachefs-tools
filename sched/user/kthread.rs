// SPDX-License-Identifier: GPL-2.0

//! A kthread's lifecycle. kthread_create() makes one stopped, on an executor;
//! the first wake starts it, and it exits when its function returns. Its pid,
//! used in messages, is above PID_MAX_LIMIT, so it's no real thread's. An OS
//! thread that isn't an executor runs fs code with run_in_kthread(), and waits
//! for it on the futex syscall.
//!
//! A Thread is refcounted. It's freed an RCU grace period after its last put,
//! like the kernel's delayed_put_task_struct(), because a waker may hold a
//! Thread with no ref under rcu_read_lock() - a Done's completer does.

use super::executor::{self, Executor, STACK_SIZE};
use super::{call_rcu, current, rcu_head, wake_up_process, Thread, TASK_COMM_LEN, TASK_UNINTERRUPTIBLE};
use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::offset_of;
use core::ptr::{self, null_mut, NonNull};
use core::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicUsize,
                        Ordering::{Acquire, Relaxed, Release, SeqCst}};
use corosensei::stack::{DefaultStack, Stack};
use corosensei::{Coroutine, Yielder};
use rustix::thread::futex;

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

pub(super) struct Exited(AtomicU32);

const EXITED: u32 = 1;
const THREAD_WAITING: u32 = 2;

impl Exited {
    const fn new() -> Self {
        Exited(AtomicU32::new(0))
    }

    pub(super) fn set(&self) {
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
        unsafe { call_rcu(&raw mut (*t).rcu, task_free_rcu) };
    }
}

unsafe extern "C" fn task_free_rcu(head: *mut rcu_head) {
    let t = unsafe { head.byte_sub(offset_of!(Thread, rcu)) }.cast::<Thread>();
    unsafe {
        t.drop_in_place();
        std::alloc::dealloc(t.cast(), Layout::new::<Thread>());
    }
}

/// # Safety
/// @task is a task, live.
pub unsafe fn task_pid(task: *mut Thread) -> i32 {
    unsafe { (*task).pid }
}

pub fn current_pid() -> i32 {
    unsafe { task_pid(current()) }
}
