// SPDX-License-Identifier: GPL-2.0

//! os::workqueue's Queue::flush(), as the kernel's and userspace's give it -
//! built only with CONFIG_BCACHEFS_TESTS, run by perf_test, and by cargo test
//! with BCACHEFS_CONFIG=CONFIG_BCACHEFS_TESTS.
//!
//! test_workqueue_flush: a flush waits for the work queued before it, and not
//! for work queued after - blocked, that would hold a drain off forever.

#[cfg(not(kernel))]
use bcachefs_shim as kernel;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};
use crate::debug::tests::TestRet;
use crate::errcode::{BchError, Errcode};
use crate::fs::Fs;
use crate::os::time::{Duration, Instant, Local, Slack};
use crate::os::workqueue::{CancelledWork, Workqueue, WqFlags};
use crate::util::alloc::kbox_pin_init;
use crate::util::futex::EventCount;
use crate::util::{par::{self, Backend}, sleep::{sleep, Sleep}, task::TASKS};
use cstruct_macros::Init;
use pin_init::pin_data;

fn failed(what: core::fmt::Arguments<'_>) -> TestRet {
    kernel::pr_err!("test_workqueue_flush: {what}\n");
    Err(BchError::from(Errcode::EINVAL_test_workqueue_failed))
}

/// Waits up to @secs for @cond: whether it came.
fn wait_for(secs: u64, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::<Local>::now() + Duration::from_secs(secs);
    while !cond() {
        if Instant::now() > end {
            return false;
        }
        sleep(Duration::from_millis(1), Slack::Quarter);
    }
    true
}

#[pin_data]
#[derive(Init)]
struct Blocker {
    #[pin]
    work:     CancelledWork<blocker_run>,
    #[init(AtomicBool::new(false))]
    released: AtomicBool,
    #[init(AtomicBool::new(false))]
    ran:      AtomicBool,
    events:   EventCount,
}

fn blocker_run(b: &Blocker) {
    let Ok(()) = b.events.wait_until(Sleep::UNINTERRUPTIBLE, || b.released.load(Acquire).then_some(()));
    b.ran.store(true, Release);
}

impl Blocker {
    fn release(&self) {
        self.released.store(true, Release);
        self.events.wake();
    }
}

fn flush() -> TestRet {
    let wq = Workqueue::new(c"bcachefs_test_flush", WqFlags::UNBOUND, 4)?;
    let before = kbox_pin_init(Blocker::init())?;
    let after = kbox_pin_init(Blocker::init())?;
    let flushed = AtomicBool::new(false);
    let ran_before_flushed = AtomicBool::new(false);

    before.work.queue(&wq);

    par::scope(Backend::Kthreads, &TASKS, |s| {
        s.spawn(format_args!("test_workqueue_flush"), || {
            wq.flush();
            ran_before_flushed.store(before.ran.load(Acquire), Release);
            flushed.store(true, Release);
            Ok(())
        })?;
        s.spawn(format_args!("test_workqueue_queue"), || queue_after(&wq, &before, &after, &flushed,
                                                                     &ran_before_flushed))
    })?;

    wq.flush();
    if !after.ran.load(Acquire) {
        return failed(format_args!("a second flush returned before the work queued before it ran"));
    }
    Ok(())
}

/// Beside a flush of @wq that @before is holding up: @after queued, then
/// @before let go - the flush returns, @after still blocked.
fn queue_after(wq: &Workqueue, before: &Blocker, after: &Blocker, flushed: &AtomicBool,
               ran_before_flushed: &AtomicBool) -> TestRet {
    let ret = if wait_for(1, || flushed.load(Acquire)) {
        failed(format_args!("flush returned with work queued before it still blocked"))
    } else {
        after.work.queue(wq);
        before.release();

        if !wait_for(10, || flushed.load(Acquire)) {
            failed(format_args!("flush waited for work queued after it"))
        } else if !ran_before_flushed.load(Acquire) {
            failed(format_args!("flush returned before the work queued before it ran"))
        } else {
            Ok(())
        }
    };

    before.release();
    after.release();
    ret
}

pub(super) fn test_workqueue_flush(_fs: &Fs, _nr: u64) -> TestRet {
    flush()
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_workqueue_flush() {
        crate::os::sched::run_in_kthread(c"test", super::flush)
            .unwrap_or_else(|e| panic!("workqueue flush: {e:?}"));
    }
}
