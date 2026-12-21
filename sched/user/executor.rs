// SPDX-License-Identifier: GPL-2.0

//! Executors: one OS thread per CPU, pinned to it, running kthreads as
//! coroutines. Like the kernel's CPUs, an executor runs them one at a time,
//! each until it sleeps, or until its slice is up and it calls cond_resched().
//! Nothing preempts a coroutine.
//!
//! An executor's thread first runs set_cpu_online()'s function - the
//! kernel's CPU bring-up: what the os keeps per CPU, its percpu memory -
//! before any coroutine; and, as at boot, the CPUs come up one at a time,
//! before there's any kthread: nothing it takes is contended, and it sleeps
//! on nothing. Then it runs nothing of its own, and it's no task: it runs the
//! next coroutine queued, or reaps its CPU's IO and fires its timers - its
//! interrupts, with no current - or sleeps on its ring till there's one to
//! run: on @state, IDLE, which a wake from another thread swaps back and
//! futex-wakes. A wake queues a coroutine - on @incoming from another thread,
//! on the run queue from its own CPU - then wakes the executor.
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

static EXECUTORS: OnceLock<&'static [Executor]> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);
static CPU_ONLINE: OnceLock<fn()> = OnceLock::new();

pub fn set_cpu_online(f: fn()) {
    let _ = CPU_ONLINE.set(f);
}

fn online_cpus() -> Vec<usize> {
    const STAT: &str = "/proc/stat";

    let stat = std::fs::read_to_string(STAT).unwrap_or_else(|e| panic!("reading {STAT}: {e}"));
    let cpus: Vec<usize> = stat.lines()
        .filter_map(|l| l.strip_prefix("cpu")?.split_once(' ')?.0.parse().ok())
        .collect();
    assert!(!cpus.is_empty(), "no cpuN lines in {STAT}");
    cpus
}

fn executors() -> &'static [Executor] {
    EXECUTORS.get_or_init(|| {
        let cpus = online_cpus();

        let all: &'static [Executor] = Box::leak(cpus.iter().map(|_| Executor {
            state:    AtomicU32::new(RUNNING),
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

pub fn nr_cpus() -> u32 {
    executors().len() as u32
}

pub(super) fn on_executor() -> bool {
    !THIS.get().is_null()
}

pub(super) fn rcu_cpus() -> impl Iterator<Item = &'static RcuCpu> {
    EXECUTORS.get().into_iter().flat_map(|all| all.iter()).map(|e| &e.rcu)
}

pub(super) fn pick() -> &'static Executor {
    if let Some(this) = unsafe { THIS.get().as_ref() } {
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
    let Some(e) = (unsafe { THIS.get().as_ref() }) else { return false };
    e.queued() && SWITCHED_IN.get().is_some_and(|t| t.elapsed() >= SLICE)
}

fn executor_main(e: &'static Executor, cpu: usize, online: std::sync::mpsc::Sender<()>) {
    let mut set = CpuSet::new();
    set.set(cpu);
    let _ = sched_setaffinity(None, &set);

    THIS.set(e);
    CPU_ONLINE.get().expect("an executor started before set_cpu_online()")();
    let _ = online.send(());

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
