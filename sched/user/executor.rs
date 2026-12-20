// SPDX-License-Identifier: GPL-2.0

//! Executors: one OS thread per CPU, pinned to it, running kthreads as
//! coroutines. Like the kernel's CPUs, an executor runs them one at a time,
//! each until it sleeps, or until its slice is up and it calls cond_resched().
//! Nothing preempts a coroutine.
//!
//! The CPUs are the ones online at startup, by their numbers: possible_cpus(),
//! smp_processor_id(). All the executors start together, the first time one
//! is needed.
//!
//! An executor has no current task of its own. Its loop runs the next queued
//! coroutine, reaps its CPU's completed IO and fires its due timers - its
//! interrupts - and when there's nothing to run, sleeps on its ring. It sleeps
//! with @state IDLE; a wake from another thread swaps @state back and
//! futex-wakes it. A wake queues the coroutine - on @incoming from another
//! thread, on the run queue from the executor's own - then kicks the executor.
//!
//! kthread_create() builds a coroutine unstarted, so nothing is on its stack
//! yet and it can be made on any thread. It goes on the creating thread's
//! executor, or round robin from a thread that isn't one, and only that
//! executor ever resumes it: coroutines never migrate. schedule() suspends it
//! back to the executor, and wake_up_process() queues it again.
//!
//! on_rq is the kernel's on_rq and on_cpu in one. The wake that queues a
//! coroutine sets it, and the executor clears it once the coroutine has
//! suspended. The waker swaps the state, then on_rq; the executor stores
//! on_rq, then reads the state. So a wake that came while the coroutine was
//! still running is seen by one of them, and it's queued exactly once.
//!
//! A coroutine's schedule_timeout() is its executor's timer, fired by the
//! loop, which sleeps no later than the next one's due. need_resched() is a
//! slice of 4ms run, by the vDSO's coarse clock, with something else queued.
//!
//! Stacks are 32K, or 256K in a debug build: debug frames are several times
//! larger, and an interior update's commit, split and allocation overflowed
//! 32K in one.

use super::rcu::RcuCpu;
use super::ring::{reap, ring_sleep};
use super::{put_task_struct, schedule, set_current, Thread, wake_up_process, TASK_RUNNING};
use crate::time::{Coarse, Duration, Instant};
use core::cell::{Cell, RefCell};
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering::{Acquire, Relaxed, SeqCst}};
use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult};
use rustix::thread::{futex, sched_setaffinity, CpuSet};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

pub(super) type Coro = Coroutine<(), (), (), DefaultStack>;

pub(super) const STACK_SIZE: usize = if cfg!(debug_assertions) { 256 << 10 } else { 32 << 10 };

const SLICE: Duration<Coarse> = Duration::from_millis(4);

const RUNNING: u32 = 0;
const IDLE: u32 = 1;

pub struct Executor {
    cpu:      u32,
    state:    AtomicU32,
    incoming: AtomicPtr<Thread>,
    rcu:      RcuCpu,
}

struct Local {
    runq:   VecDeque<*mut Thread>,
    timers: Vec<(Instant<Coarse>, *mut Thread)>,
}

thread_local! {
    static THIS:        Cell<*const Executor> = const { Cell::new(ptr::null()) };
    static SWITCHED_IN: Cell<Option<Instant<Coarse>>> = const { Cell::new(None) };
    static LOCAL:       RefCell<Local> = const { RefCell::new(Local { runq: VecDeque::new(), timers: Vec::new() }) };
}

static CPUS: OnceLock<Box<[u32]>> = OnceLock::new();
static EXECUTORS: OnceLock<&'static [Executor]> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);

pub fn possible_cpus() -> &'static [u32] {
    CPUS.get_or_init(|| {
        const STAT: &str = "/proc/stat";

        let stat = std::fs::read_to_string(STAT).unwrap_or_else(|e| panic!("reading {STAT}: {e}"));
        let cpus: Box<[u32]> = stat.lines()
            .filter_map(|l| l.strip_prefix("cpu")?.split_once(' ')?.0.parse().ok())
            .collect();
        assert!(!cpus.is_empty(), "no cpuN lines in {STAT}");
        cpus
    })
}

pub fn nr_cpus() -> u32 {
    possible_cpus().len() as u32
}

pub fn smp_processor_id() -> u32 {
    this().expect("smp_processor_id() off an executor: an OS thread runs no fs code").cpu
}

fn executors() -> &'static [Executor] {
    EXECUTORS.get_or_init(|| {
        let all: &'static [Executor] = Box::leak(possible_cpus().iter().map(|&cpu| Executor {
            cpu,
            state:    AtomicU32::new(RUNNING),
            incoming: AtomicPtr::new(null_mut()),
            rcu:      RcuCpu::new(),
        }).collect());

        for e in all {
            std::thread::Builder::new()
                .name(format!("executor/{}", e.cpu))
                .spawn(move || executor_main(e))
                .expect("spawning an executor thread");
        }
        super::rcu::start_driver(&all[0]);
        all
    })
}

pub(super) fn this() -> Option<&'static Executor> {
    unsafe { THIS.get().as_ref() }
}

pub(super) fn rcu_cpus() -> impl Iterator<Item = &'static RcuCpu> {
    EXECUTORS.get().into_iter().flat_map(|all| all.iter()).map(|e| &e.rcu)
}

pub(super) fn pick() -> &'static Executor {
    if let Some(this) = this() {
        return this;
    }
    let all = executors();
    &all[NEXT.fetch_add(1, Relaxed) % all.len()]
}

impl Executor {
    /// # Safety
    /// @p is a live coroutine of this executor's, its on_rq just set.
    pub(super) unsafe fn enqueue(&self, p: *mut Thread) {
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

        if self.state.swap(RUNNING, SeqCst) == IDLE && !ptr::eq(THIS.get(), self) {
            let _ = futex::wake(&self.state, futex::Flags::PRIVATE, 1);
        }
    }

    fn queued(&self) -> bool {
        LOCAL.with_borrow(|l| !l.runq.is_empty()) || !self.incoming.load(SeqCst).is_null()
    }

    fn pop(&self) -> Option<*mut Thread> {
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

    pub(super) fn sleep_until(&self, t: *mut Thread, expire: Instant<Coarse>) {
        LOCAL.with_borrow_mut(|l| l.timers.push((expire, t)));
        schedule();
        LOCAL.with_borrow_mut(|l| l.timers.retain(|&(_, p)| p != t));
    }

    /// # Safety
    /// @t is a live coroutine of this executor's, popped off its run queue.
    unsafe fn run(&self, t: *mut Thread) {
        set_current(t);
        SWITCHED_IN.set(Some(Instant::now()));

        let coro = unsafe { (*(*t).coro.get()).as_mut() }.expect("a queued kthread's coroutine");
        let ret = catch_unwind(AssertUnwindSafe(|| coro.resume(())));

        #[cfg(debug_assertions)]
        if super::preempt_count() != 0 {
            let comm = unsafe { core::ffi::CStr::from_ptr((*t).comm.as_ptr()) };
            panic!("kthread {comm:?} left its CPU with preemption off: {}", super::preempt_count());
        }

        set_current(null_mut());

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
                (*t).exited.set();
                put_task_struct(t);
            },
        }
    }

    fn fire_timers(&self) {
        let now = Instant::now();
        let due: Vec<_> = LOCAL.with_borrow_mut(|l| {
            let mut due = Vec::new();
            l.timers.retain(|&(at, t)| at > now || { due.push(t); false });
            due
        });
        for t in due {
            unsafe { wake_up_process(t) };
        }
    }

    fn next_timer(&self) -> Option<Instant<Coarse>> {
        LOCAL.with_borrow(|l| l.timers.iter().map(|&(at, _)| at).min())
    }
}

pub(super) fn need_resched() -> bool {
    let Some(e) = this() else { return false };
    e.queued() && SWITCHED_IN.get().is_some_and(|t| t.elapsed() >= SLICE)
}

fn executor_main(e: &'static Executor) {
    let mut set = CpuSet::new();
    set.set(e.cpu as usize);
    let _ = sched_setaffinity(None, &set);

    THIS.set(e);

    loop {
        e.rcu.quiescent();
        reap();
        e.fire_timers();

        if let Some(t) = e.pop() {
            unsafe { e.run(t) };
            continue;
        }

        e.state.store(IDLE, SeqCst);
        if e.queued() {
            e.state.store(RUNNING, Relaxed);
            continue;
        }
        let timeout = e.next_timer().map(|at| core::time::Duration::from(at - Instant::now()));
        e.rcu.idle(|| {
            if !ring_sleep(&e.state, IDLE, timeout) {
                let to = timeout.map(|t| futex::Timespec { tv_sec: t.as_secs() as _, tv_nsec: t.subsec_nanos() as _ });
                let _ = futex::wait(&e.state, futex::Flags::PRIVATE, IDLE, to.as_ref());
            }
        });
        e.state.store(RUNNING, Relaxed);
    }
}
