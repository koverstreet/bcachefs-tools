// SPDX-License-Identifier: GPL-2.0

//! Executors: a thread per CPU, pinned to it, running coroutines - kthreads -
//! as the kernel's CPUs run tasks: one at a time, each till it sleeps, or its
//! slice is up and it calls cond_resched(). Nothing preempts a coroutine.
//!
//! An executor's thread first runs set_cpu_online()'s function - the
//! kernel's CPU bring-up: what the os keeps per CPU, its percpu memory -
//! before any coroutine; and, as at boot, the CPUs come up one at a time,
//! before there's any kthread: nothing it takes is contended. It's a thread
//! task, its idle task: with no coroutine to run it sleeps in schedule(), on
//! its ring - reaping its CPU's IO - till a wake_up_process() of it. A wake
//! queues a coroutine - on @incoming from another thread, on the run queue
//! from its own CPU - then wakes the idle task: an endio reaped in the idle
//! sleep is a wake from its own CPU.
//!
//! A coroutine is built by kthread_create(), on whatever thread, unstarted -
//! nothing on its stack yet, so nothing that couldn't be sent - on the
//! executor of the coroutine creating it, else the next, round robin; and
//! resumed only by that executor: it never migrates. Its schedule() suspends
//! it back to the executor, and wake_up_process() queues it again. on_rq is
//! the kernel's on_rq and on_cpu in one, set by the wake that queues it and
//! cleared by the executor once it's suspended: the waker swaps the state,
//! then on_rq; the executor stores on_rq, then reads the state - so a wake
//! that came while it was still running is seen by one of them, and queues it
//! once.
//!
//! A coroutine's schedule_timeout() is its executor's timer, fired by the
//! loop, which sleeps no later than the next one's due. need_resched() is a
//! slice of 4ms run, by the vDSO's coarse clock, with something else queued.
//!
//! Stacks are 32K, 256K in a debug build: its frames are several times a
//! release build's, and an interior update's commit, split and allocation
//! overflowed 32K in one.

use super::rcu::RcuCpu;
use super::ring::reap;
use super::{c_long, get_current, jiffies, put_task_struct, schedule, schedule_timeout, set_current, set_current_state,
            set_current_state_running, task_struct, wake_up_process, HZ, TASK_IDLE, TASK_RUNNING};
use core::cell::{Cell, RefCell};
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::{Acquire, Relaxed, SeqCst}};
use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult};
use rustix::thread::{sched_getaffinity, sched_setaffinity, CpuSet};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

pub(super) type Coro = Coroutine<(), (), (), DefaultStack>;

pub(super) const STACK_SIZE: usize = if cfg!(debug_assertions) { 256 << 10 } else { 32 << 10 };

const SLICE: usize = HZ / 250;

pub struct Executor {
    idle:     AtomicPtr<task_struct>,
    incoming: AtomicPtr<task_struct>,
    rcu:      RcuCpu,
}

struct Local {
    runq:   VecDeque<*mut task_struct>,
    timers: Vec<(usize, *mut task_struct)>,
}

thread_local! {
    static THIS:        Cell<*const Executor> = const { Cell::new(ptr::null()) };
    static SWITCHED_IN: Cell<usize> = const { Cell::new(0) };
    static LOCAL:       RefCell<Local> = const { RefCell::new(Local { runq: VecDeque::new(), timers: Vec::new() }) };
}

static EXECUTORS: OnceLock<&'static [Executor]> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);
static CPU_ONLINE: OnceLock<fn()> = OnceLock::new();

pub fn set_cpu_online(f: fn()) {
    let _ = CPU_ONLINE.set(f);
}

fn executors() -> &'static [Executor] {
    EXECUTORS.get_or_init(|| {
        let set = sched_getaffinity(None).expect("sched_getaffinity() of this process");
        let cpus: Vec<usize> = (0..CpuSet::MAX_CPU).filter(|&cpu| set.is_set(cpu)).collect();

        let all: &'static [Executor] = Box::leak(cpus.iter().map(|_| Executor {
            idle:     AtomicPtr::new(null_mut()),
            incoming: AtomicPtr::new(null_mut()),
            rcu:      RcuCpu::new(),
        }).collect());

        for (e, &cpu) in all.iter().zip(&cpus) {
            let (online, is_online) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name(format!("executor/{cpu}"))
                .spawn(move || executor_main(e, cpu, online))
                .expect("spawning an executor thread");
            is_online.recv().expect("an executor coming online");
        }
        super::rcu::start_driver(&all[0]);
        all
    })
}

pub(super) fn on_executor() -> bool {
    !THIS.get().is_null()
}

pub(super) fn rcu_cpus() -> impl Iterator<Item = &'static RcuCpu> {
    EXECUTORS.get().into_iter().flat_map(|all| all.iter()).map(|e| &e.rcu)
}

/// @f, a sleep of this thread's: if it's an executor's, its idle task's, an
/// extended quiescent state.
pub(super) fn sleep<R>(f: impl FnOnce() -> R) -> R {
    match unsafe { THIS.get().as_ref() } {
        Some(e) => e.rcu.idle(f),
        None    => f(),
    }
}

pub(super) fn pick() -> *const Executor {
    let this = THIS.get();
    if !this.is_null() {
        return this;
    }
    let all = executors();
    &all[NEXT.fetch_add(1, Relaxed) % all.len()]
}

fn time_after_eq(a: usize, b: usize) -> bool {
    a.wrapping_sub(b) as isize >= 0
}

impl Executor {
    /// # Safety
    /// @p is a live coroutine of this executor's, its on_rq just set.
    pub(super) unsafe fn enqueue(&self, p: *mut task_struct) {
        if ptr::eq(THIS.get(), self) {
            LOCAL.with_borrow_mut(|l| l.runq.push_back(p));
        } else {
            let mut head = self.incoming.load(Relaxed);
            loop {
                unsafe { (*p).rq_next.store(head, Relaxed) };
                match self.incoming.compare_exchange_weak(head, p, SeqCst, Relaxed) {
                    Ok(_)  => break,
                    Err(h) => head = h,
                }
            }
        }

        let idle = self.idle.load(SeqCst);
        if !idle.is_null() {
            unsafe { wake_up_process(idle) };
        }
    }

    fn queued(&self) -> bool {
        LOCAL.with_borrow(|l| !l.runq.is_empty()) || !self.incoming.load(SeqCst).is_null()
    }

    fn pop(&self) -> Option<*mut task_struct> {
        LOCAL.with_borrow_mut(|l| {
            if l.runq.is_empty() {
                let mut p = self.incoming.swap(null_mut(), Acquire);
                while !p.is_null() {
                    l.runq.push_front(p);
                    p = unsafe { (*p).rq_next.load(Relaxed) };
                }
            }
            l.runq.pop_front()
        })
    }

    pub(super) fn sleep_until(&self, t: *mut task_struct, expire: usize) {
        LOCAL.with_borrow_mut(|l| l.timers.push((expire, t)));
        schedule();
        LOCAL.with_borrow_mut(|l| l.timers.retain(|&(_, p)| p != t));
    }

    /// # Safety
    /// @t is a live coroutine of this executor's, popped off its run queue.
    unsafe fn run(&self, t: *mut task_struct) {
        set_current(t);
        SWITCHED_IN.set(jiffies());

        let coro = unsafe { (*(*t).coro.get()).as_mut() }.expect("a queued kthread's coroutine");
        let ret = catch_unwind(AssertUnwindSafe(|| coro.resume(())));

        #[cfg(debug_assertions)]
        if super::preempt_count() != 0 {
            let comm = unsafe { core::ffi::CStr::from_ptr((*t).comm.as_ptr()) };
            panic!("kthread {comm:?} left its CPU with preemption off: {}", super::preempt_count());
        }

        set_current(self.idle.load(Relaxed));

        match ret {
            Err(_) => {
                let comm = unsafe { core::ffi::CStr::from_ptr((*t).comm.as_ptr()) };
                eprintln!("bcachefs: kthread {comm:?} panicked");
                std::process::abort();
            }
            Ok(CoroutineResult::Yield(())) => unsafe {
                (*t).on_rq.store(false, SeqCst);
                if super::state(t).load(SeqCst) == TASK_RUNNING && !(*t).on_rq.swap(true, SeqCst) {
                    LOCAL.with_borrow_mut(|l| l.runq.push_back(t));
                }
            },
            Ok(CoroutineResult::Return(())) => unsafe {
                *(*t).coro.get() = None;
                (*t).exited.set();
                put_task_struct(t);
            },
        }
    }

    fn fire_timers(&self) {
        let now = jiffies();
        let due: Vec<_> = LOCAL.with_borrow_mut(|l| {
            let mut due = Vec::new();
            l.timers.retain(|&(at, t)| !time_after_eq(now, at) || { due.push(t); false });
            due
        });
        for t in due {
            unsafe { wake_up_process(t) };
        }
    }

    fn next_timer(&self) -> Option<usize> {
        let now = jiffies();
        LOCAL.with_borrow(|l| l.timers.iter().map(|&(at, _)| at).min_by_key(|at| at.wrapping_sub(now) as isize))
    }
}

pub(super) fn need_resched() -> bool {
    let Some(e) = (unsafe { THIS.get().as_ref() }) else { return false };
    e.queued() && jiffies().wrapping_sub(SWITCHED_IN.get()) >= SLICE
}

fn executor_main(e: &'static Executor, cpu: usize, online: std::sync::mpsc::Sender<()>) {
    let mut set = CpuSet::new();
    set.set(cpu);
    let _ = sched_setaffinity(None, &set);

    CPU_ONLINE.get().expect("an executor started before set_cpu_online()")();
    THIS.set(e);
    e.idle.store(get_current(), SeqCst);
    let _ = online.send(());

    loop {
        e.rcu.quiescent();
        reap();
        e.fire_timers();

        if let Some(t) = e.pop() {
            unsafe { e.run(t) };
            continue;
        }

        set_current_state(TASK_IDLE);
        if e.queued() {
            set_current_state_running();
            continue;
        }
        match e.next_timer() {
            None     => schedule(),
            Some(at) => { schedule_timeout((at.wrapping_sub(jiffies()) as c_long).max(0)); }
        }
    }
}
