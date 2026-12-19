// SPDX-License-Identifier: GPL-2.0

//! RCU, for userspace: the non-preemptible kernel's, as the executors make
//! the process one. A coroutine runs till it sleeps or yields, and can't do
//! either inside a read section - a debug build's preempt_count says so - so
//! a switch between coroutines is a quiescent state, and a read section on an
//! executor costs nothing: the executor reports, at the top of its loop, that
//! it's passed one, while a grace period waits on it, once a grace period.
//! An executor asleep, idle, is in an extended quiescent state, as an idle
//! CPU is: eqs, even then, odd while it runs - around the sleep itself, not
//! the endios it reaps after, which may read. A grace period is over for an
//! executor that reported since it began, or was idle when it began, or has
//! been since.
//!
//! A thread that isn't an executor's - main, a test's, the timer thread -
//! counts its sections: its outermost stores the gp_seq it began at in a
//! Reader of its own, with a full fence, and zero as it ends. A grace period
//! waits on each Reader that's in a section that began before it did. A
//! thread takes a Reader the first time it reads, and gives it up as it
//! exits; Readers are never freed, so a grace period walks them unlocked.
//!
//! gp_seq is two a grace period, odd while one runs, as the kernel's rcu_seq;
//! a cookie is the gp_seq a grace period that starts after it's taken ends at.
//! One kthread runs them, while anything wants one: a waiter, a poll, or a
//! callback. call_rcu() pushes a callback on a list, lock-free - from any
//! context - and a grace period takes the list as it starts, and runs it as
//! it ends.

use super::executor::{self, Executor, STACK_SIZE};
use super::task_struct;
use crate::{futex_wait, futex_wake, Sleep};
use core::cell::Cell;
use core::ffi::{c_int, c_void};
use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release, SeqCst}};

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
    qs:  AtomicU64,
    eqs: AtomicU64,
}

impl RcuCpu {
    pub(super) const fn new() -> Self {
        RcuCpu { qs: AtomicU64::new(0), eqs: AtomicU64::new(1) }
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
        if GP_SEQ.load(Relaxed) & 1 != 0 {
            kick();
        }
        let ret = f();
        self.eqs.fetch_add(1, SeqCst);
        fence(SeqCst);
        ret
    }

    fn passed(&self, s: u64, eqs_at_start: u64) -> bool {
        eqs_at_start & 1 == 0 || self.eqs.load(SeqCst) != eqs_at_start || self.qs.load(Acquire) == s
    }
}

static GP_SEQ:  AtomicU64 = AtomicU64::new(0);
static NEEDED:  AtomicU64 = AtomicU64::new(0);
static GP_DONE: AtomicU32 = AtomicU32::new(0);

static PENDING: AtomicPtr<rcu_head> = AtomicPtr::new(null_mut());
static QUEUED:  AtomicU64 = AtomicU64::new(0);
static RAN:     AtomicU64 = AtomicU64::new(0);
static CBS_RAN: AtomicU32 = AtomicU32::new(0);

static KICKS:   AtomicU32 = AtomicU32::new(0);
static DRIVER_TASK: AtomicPtr<task_struct> = AtomicPtr::new(null_mut());

fn seq_done(s: u64, target: u64) -> bool {
    s.wrapping_sub(target) as i64 >= 0
}

fn in_driver() -> bool {
    ptr::eq(super::current(), DRIVER_TASK.load(Relaxed))
}

pub(super) fn start_driver(e: &'static Executor) {
    let t = super::kthread_create_on(e, c"rcu_gp", driver, null_mut(), STACK_SIZE)
        .expect("creating the RCU grace period kthread")
        .as_ptr();
    DRIVER_TASK.store(t, Relaxed);
    unsafe { super::wake_up_process(t) };
}

fn kick() {
    KICKS.fetch_add(1, Release);
    futex_wake(&raw const KICKS, 1);
}

struct Reader {
    ctr:   AtomicU64,
    taken: AtomicBool,
    next:  *const Reader,
}

static READERS: AtomicPtr<Reader> = AtomicPtr::new(null_mut());

struct ReaderRelease;

impl Drop for ReaderRelease {
    fn drop(&mut self) {
        let r = READER.replace(ptr::null());
        if !r.is_null() {
            unsafe { (*r).taken.store(false, Release) };
        }
    }
}

thread_local! {
    static READER:    Cell<*const Reader> = const { Cell::new(ptr::null()) };
    static NESTING:   Cell<u32> = const { Cell::new(0) };
    static RELEASE:   ReaderRelease = const { ReaderRelease };
}

fn readers() -> impl Iterator<Item = &'static Reader> {
    let mut r = READERS.load(Acquire).cast_const();
    core::iter::from_fn(move || {
        let this = unsafe { r.as_ref() }?;
        r = this.next;
        Some(this)
    })
}

fn reader() -> &'static Reader {
    let mut r = READER.get();
    if r.is_null() {
        r = readers().find(|r| r.taken.compare_exchange(false, true, Acquire, Relaxed).is_ok())
            .map_or_else(|| {
                let new = Box::leak(Box::new(Reader { ctr: AtomicU64::new(0), taken: AtomicBool::new(true),
                                                      next: ptr::null() }));
                let mut head = READERS.load(Relaxed);
                loop {
                    new.next = head;
                    match READERS.compare_exchange_weak(head, new, Release, Relaxed) {
                        Ok(_)  => break,
                        Err(h) => head = h,
                    }
                }
                ptr::from_ref(new)
            }, ptr::from_ref);
        READER.set(r);
        let _ = RELEASE.try_with(|_| ());
    }
    unsafe { &*r }
}

pub fn rcu_read_lock() {
    if executor::on_executor() {
        return;
    }
    let n = NESTING.get();
    NESTING.set(n + 1);
    if n == 0 {
        reader().ctr.store(GP_SEQ.load(Relaxed) << 1 | 1, Relaxed);
        fence(SeqCst);
    }
}

pub fn rcu_read_unlock() {
    if executor::on_executor() {
        return;
    }
    let n = NESTING.get() - 1;
    NESTING.set(n);
    if n == 0 {
        unsafe { (*READER.get()).ctr.store(0, Release) };
    }
}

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

    let cpus: Vec<_> = executor::rcu_cpus().map(|c| (c, c.eqs.load(SeqCst))).collect();
    loop {
        let seen = KICKS.load(Acquire);
        if cpus.iter().all(|&(c, eqs)| c.passed(s, eqs)) {
            break;
        }
        let _ = futex_wait(&KICKS, seen, Sleep::IDLE.timeout(1));
    }

    for r in readers() {
        loop {
            let ctr = r.ctr.load(Acquire);
            if ctr == 0 || seq_done(ctr >> 1, s) {
                break;
            }
            let seen = KICKS.load(Acquire);
            let _ = futex_wait(&KICKS, seen, Sleep::IDLE.timeout(1));
        }
    }

    fence(SeqCst);
    GP_SEQ.store(s.wrapping_add(1), Release);
    GP_DONE.fetch_add(1, Release);
    futex_wake(&raw const GP_DONE, usize::MAX);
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
