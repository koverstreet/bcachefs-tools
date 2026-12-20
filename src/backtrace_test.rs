//! The userspace backtrace's capture and symbols (os/linux_user/stacktrace.rs):
//! a kthread's stack names the function it was taken in - its own, unwound,
//! and another's, suspended, by its frame records. A symbolizer that breaks
//! prints addresses, or the wrong names, and nothing else notices.

use std::sync::Mutex;

use bcachefs_kernel::os::kernel::LiveThread;
use bcachefs_kernel::os::kthread::KthreadRef;
use bcachefs_kernel::os::sched::{kthread_should_stop, run_in_kthread, schedule, set_current_state,
                                 set_current_state_running, ThreadRef, TASK_INTERRUPTIBLE};
use bcachefs_kernel::os::time::{Duration, Slack};
use bcachefs_kernel::util::sleep::sleep;
use bcachefs_kernel::util::backtrace::{prt_current_backtrace, prt_task_backtrace};
use bcachefs_kernel::util::Printbuf;

#[inline(never)]
fn backtrace_here() -> String {
    let mut out = Printbuf::new();
    prt_current_backtrace(&mut out, 0).expect("a backtrace");
    out.as_str().to_owned()
}

#[test]
fn backtrace_current() {
    let out = run_in_kthread(c"test", backtrace_here);
    assert!(out.contains("backtrace_test::backtrace_here"), "no backtrace_test::backtrace_here in:\n{out}");
}

static PARKED: Mutex<Option<ThreadRef>> = Mutex::new(None);

#[inline(never)]
fn parked() {
    *PARKED.lock().unwrap() = Some(LiveThread::current().get_ref());
    loop {
        set_current_state(TASK_INTERRUPTIBLE);
        if kthread_should_stop() {
            break;
        }
        schedule();
    }
    set_current_state_running();
}

#[test]
fn backtrace_suspended() {
    let out = run_in_kthread(c"test", || {
        let t = unsafe { KthreadRef::create(format_args!("parked"), parked) }.expect("a kthread");
        t.wake();
        let thread = loop {
            if let Some(thread) = PARKED.lock().unwrap().take() {
                break thread;
            }
            sleep(Duration::from_millis(1), Slack::Quarter);
        };
        sleep(Duration::from_millis(10), Slack::Quarter);

        let mut out = Printbuf::new();
        prt_task_backtrace(&mut out, thread.live(), 0).expect("a backtrace");
        t.stop();
        out.as_str().to_owned()
    });
    assert!(out.contains("backtrace_test::parked"), "no backtrace_test::parked in:\n{out}");
}
