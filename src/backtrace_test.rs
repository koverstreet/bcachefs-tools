//! The userspace backtrace's capture and symbols (os/linux_user/stacktrace.rs):
//! a kthread's own stack names the function it was taken in. A symbolizer
//! that breaks prints addresses, or the wrong names, and nothing else notices.

use bcachefs_kernel::os::sched::run_in_kthread;
use bcachefs_kernel::util::backtrace::prt_current_backtrace;
use bcachefs_kernel::util::Printbuf;

#[test]
#[inline(never)]
fn backtrace_current() {
    let out = run_in_kthread(c"test", || {
        let mut out = Printbuf::new();
        prt_current_backtrace(&mut out, 0).expect("a backtrace");
        out.as_str().to_owned()
    });
    assert!(out.contains("backtrace_current"), "no backtrace_current in:\n{out}");
}
