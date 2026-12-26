// SPDX-License-Identifier: GPL-2.0

//! RCU for userspace: the non-preemptible kernel's kind, since the executors
//! make the process non-preemptible. A reader is a kthread, or an executor's
//! loop reaping endios; an OS thread runs no fs code. A kthread runs until it
//! sleeps or yields, and can't do either inside a read section (a debug
//! build's preempt_count checks), so a read section costs nothing.
//!
//! An executor at the top of its loop has passed a quiescent state. It reports
//! it there, once per grace period, while a grace period is waiting on it. An
//! executor asleep is in an extended quiescent state, as an idle CPU is: its
//! eqs count is even while it sleeps and odd while it runs. The count covers
//! only the sleep itself, not the endios it reaps afterwards, which may read.
//! A grace period is over for an executor that has reported since it began,
//! or was idle when it began, or has been idle since. The grace period sleeps
//! until every executor is done, woken by their reports. It warns every 21s it
//! waits, naming the executors it's waiting on - unless one is executor 0,
//! where it runs.
//!
//! gp_seq advances by two per grace period and is odd while one runs, as the
//! kernel's rcu_seq does. A cookie is the gp_seq at which a grace period
//! starting after the cookie was taken will end. One kthread runs grace
//! periods while anything wants one: a waiter, a poll, or a callback.
//! call_rcu() pushes a callback on a list, lock-free, from any context; a
//! grace period takes the list as it starts and runs it when it ends.

use super::executor::{self, Executor, STACK_SIZE};
use super::Thread;
use crate::time::{Coarse, Deadline, Duration, Instant, Slack};
use crate::{futex_wait, futex_wake, Sleep, SleepError};
use core::ffi::{c_int, c_void};
use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release, SeqCst}};

#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Debug)]
pub struct rcu_head {
    pub next: *mut rcu_head,
    pub func: Option<unsafe extern "C" fn(*mut rcu_head)>,
}

impl Default for rcu_head {
    fn default() -> Self {
        rcu_head { next: null_mut(), func: None }
    }
}

pub(super) struct RcuCpu {
    qs:           AtomicU64,
    /// The grace period that began with it running: still waiting on it
    /// while @qs is behind
    wanted:       AtomicU64,
    eqs:          AtomicU64,
    eqs_at_start: AtomicU64,
}

impl RcuCpu {
    pub(super) const fn new() -> Self {
        RcuCpu { qs: AtomicU64::new(0), wanted: AtomicU64::new(0), eqs: AtomicU64::new(1),
                 eqs_at_start: AtomicU64::new(0) }
    }

    /// Whether a grace period waits on it: its own words only, for
    /// cond_resched() to check before reporting.
    pub(super) fn wanted(&self) -> bool {
        self.wanted.load(Relaxed) != self.qs.load(Relaxed)
    }

    pub(super) fn quiescent(&self) {
        let s = GP_SEQ.load(Relaxed);
        if s & 1 != 0 && self.qs.load(Relaxed) != s {
            fence(SeqCst);
            self.qs.store(s, Release);
            kick();
        }
    }

    pub(super) fn idle<R>(&self, f: impl FnOnce() -> R) -> R {
        self.eqs.fetch_add(1, SeqCst);
        let s = GP_SEQ.load(Relaxed);
        if s & 1 != 0 && self.qs.load(Relaxed) != s {
            kick();
        }
        let ret = f();
        self.eqs.fetch_add(1, SeqCst);
        fence(SeqCst);
        ret
    }

    fn passed(&self, s: u64) -> bool {
        let at_start = self.eqs_at_start.load(Relaxed);
        at_start & 1 == 0 || self.eqs.load(SeqCst) != at_start || self.qs.load(Acquire) == s
    }
}

static GP_SEQ:  AtomicU64 = AtomicU64::new(0);
static NEEDED:  AtomicU64 = AtomicU64::new(0);
static GP_DONE: AtomicU32 = AtomicU32::new(0);

static PENDING: AtomicPtr<rcu_head> = AtomicPtr::new(null_mut());
static QUEUED:  AtomicU64 = AtomicU64::new(0);
static RAN:     AtomicU64 = AtomicU64::new(0);
static CBS_RAN: AtomicU32 = AtomicU32::new(0);

const STALL_WARN: Duration<Coarse> = Duration::from_secs(21);

static KICKS:   AtomicU32 = AtomicU32::new(0);
static DRIVER:  AtomicPtr<Thread> = AtomicPtr::new(null_mut());

fn seq_done(s: u64, target: u64) -> bool {
    s.wrapping_sub(target) as i64 >= 0
}

fn in_driver() -> bool {
    ptr::eq(super::current(), DRIVER.load(Relaxed))
}

pub(super) fn start_driver(e: &'static Executor) {
    let t = super::kthread_create_on(e, c"rcu_gp", driver, null_mut(), STACK_SIZE)
        .expect("creating the RCU grace period kthread")
        .as_ptr();
    DRIVER.store(t, Relaxed);
    unsafe { super::wake_up_process(t) };
}

fn kick() {
    KICKS.fetch_add(1, Release);
    futex_wake(&raw const KICKS, 1);
}

pub fn rcu_read_lock() {
    debug_assert!(executor::this().is_some(), "rcu_read_lock() off an executor: an OS thread runs no fs code");
}

pub fn rcu_read_unlock() {}

pub fn get_state_synchronize_rcu() -> u64 {
    fence(SeqCst);
    GP_SEQ.load(Acquire).wrapping_add(3) & !1
}

pub fn start_poll_synchronize_rcu() -> u64 {
    let c = get_state_synchronize_rcu();
    NEEDED.fetch_max(c, Release);
    kick();
    c
}

pub fn poll_state_synchronize_rcu(c: u64) -> bool {
    seq_done(GP_SEQ.load(Acquire), c)
}

pub fn synchronize_rcu() {
    assert!(!in_driver(), "synchronize_rcu() from an RCU callback: it would wait on itself");
    let c = start_poll_synchronize_rcu();
    loop {
        let seen = GP_DONE.load(Acquire);
        if poll_state_synchronize_rcu(c) {
            return;
        }
        let Ok(()) = futex_wait(&GP_DONE, seen, Sleep::UNINTERRUPTIBLE);
    }
}

/// # Safety
/// @head isn't queued already, and lives until @func runs.
pub unsafe fn call_rcu(head: *mut rcu_head, func: unsafe extern "C" fn(*mut rcu_head)) {
    unsafe { (*head).func = Some(func) };
    let mut old = PENDING.load(Relaxed);
    loop {
        unsafe { (*head).next = old };
        match PENDING.compare_exchange_weak(old, head, Release, Relaxed) {
            Ok(_)  => break,
            Err(o) => old = o,
        }
    }
    QUEUED.fetch_add(1, Release);
    kick();
}

pub fn rcu_barrier() {
    assert!(!in_driver(), "rcu_barrier() from an RCU callback: it would wait on itself");
    let queued = QUEUED.load(Acquire);
    loop {
        let seen = CBS_RAN.load(Acquire);
        if RAN.load(Acquire) >= queued {
            return;
        }
        kick();
        let Ok(()) = futex_wait(&CBS_RAN, seen, Sleep::UNINTERRUPTIBLE);
    }
}

fn grace_period() {
    let s = GP_SEQ.fetch_add(1, SeqCst).wrapping_add(1);
    fence(SeqCst);

    for (_, c) in executor::rcu_cpus() {
        let eqs = c.eqs.load(SeqCst);
        c.eqs_at_start.store(eqs, Relaxed);
        if eqs & 1 != 0 {
            c.wanted.store(s, Relaxed);
        }
    }
    let start = Instant::<Coarse>::now();
    let mut warn_at = Deadline::after(STALL_WARN, Slack::Quarter);
    loop {
        let seen = KICKS.load(Acquire);
        if executor::rcu_cpus().all(|(_, c)| c.passed(s)) {
            break;
        }
        if let Err(SleepError::Timeout) = futex_wait(&KICKS, seen, Sleep::IDLE.until(warn_at)) {
            warn_stalled(s, start);
            warn_at = Deadline::after(STALL_WARN, Slack::Quarter);
        }
    }

    fence(SeqCst);
    GP_SEQ.store(s.wrapping_add(1), Release);
    GP_DONE.fetch_add(1, Release);
    futex_wake(&raw const GP_DONE, usize::MAX);
}

#[cold]
fn warn_stalled(s: u64, start: Instant<Coarse>) {
    let stalled: Vec<String> = executor::rcu_cpus()
        .filter(|(_, c)| !c.passed(s))
        .map(|(cpu, _)| format!("executor/{cpu}"))
        .collect();
    eprintln!("bcachefs: RCU grace period {s} stalled for {}s, waiting on {}: a kthread there hasn't slept since the \
               grace period started, or has blocked its executor's OS thread",
              start.elapsed().as_secs(), stalled.join(" "));
}

fn run(mut head: *mut rcu_head) {
    let mut fifo = null_mut::<rcu_head>();
    while !head.is_null() {
        let next = unsafe { (*head).next };
        unsafe { (*head).next = fifo };
        fifo = head;
        head = next;
    }

    let mut n = 0;
    while !fifo.is_null() {
        let next = unsafe { (*fifo).next };
        unsafe { ((*fifo).func.expect("a queued rcu_head's callback"))(fifo) };
        fifo = next;
        n += 1;
    }
    if n != 0 {
        RAN.fetch_add(n, Release);
        CBS_RAN.fetch_add(1, Release);
        futex_wake(&raw const CBS_RAN, usize::MAX);
    }
}

unsafe extern "C" fn driver(_: *mut c_void) -> c_int {
    loop {
        let seen = KICKS.load(Acquire);
        let cbs = PENDING.swap(null_mut(), Acquire);
        let needed = !seq_done(GP_SEQ.load(Relaxed), NEEDED.load(Acquire));
        if cbs.is_null() && !needed {
            let Ok(()) = futex_wait(&KICKS, seen, Sleep::IDLE);
            continue;
        }
        grace_period();
        run(cbs);
    }
}
