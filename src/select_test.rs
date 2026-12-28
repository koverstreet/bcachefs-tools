//! A timed async wait - a Select of a futex wake and a Timer - exercised end
//! to end, on the userspace workqueue shim. Nothing in normal operation runs
//! its timeout side: the allocator's stuck report is the one user, and
//! nothing wedges the allocator in a test. So both outcomes, and the race
//! between them, are here: a Select or Timer that broke would otherwise stay
//! silent until a stuck allocator didn't report.
//!
//! What each catches:
//! - `a_wait_with_no_wake_times_out`: the Timer never firing, or a timeout
//!   reported as a wake - it hangs, or returns Ok
//! - `a_wake_ends_the_wait_before_its_timeout`: the wake not completing the
//!   Select, or the Timer not deleted as it drops - the wait then sits out
//!   the whole timeout
//! - `a_wake_racing_the_timer`, run with --ignored - whether the race happens
//!   is the scheduler's: both inputs completing the Select - a second
//!   completion that isn't a no-op asserts, one that's lost hangs

use bcachefs_kernel::os::sched::run_in_kthread;
use bcachefs_kernel::os::time::{self, Coarse};
use bcachefs_kernel::os::workqueue::Queue;
use bcachefs_kernel::util::futex::EventCount;
use bcachefs_kernel::util::sleep::SleepError;
use bcachefs_kernel::util::task::{self, Resume, TASKS};

use std::future::Future;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// @f as a task on the system queue, nothing joining it.
fn spawn<F: Future<Output = ()> + Send + 'static>(f: F) {
    run_in_kthread(c"test", || {
        task::spawn((), |_| (task::Spawn::Queue(Queue::system_dfl()), &TASKS), async move |_: &()| f.await).unwrap()
    });
}

/// @ev waited on for @timeout by a task: what it returned, and how long the
/// task took, from the wait to its end - the Timer's drop included.
fn timed_wait(ev: &'static EventCount, timeout: time::Duration<Coarse>)
    -> mpsc::Receiver<(Result<(), SleepError>, Duration)>
{
    let (tx, rx) = mpsc::channel();
    let seen = ev.snapshot();
    spawn(async move {
        let start = Instant::now();
        let deadline = time::Deadline::after(timeout, time::Slack::Exact);
        let ret = ev.wait_async_until(seen, Some(deadline), Resume::queue(Queue::system_dfl())).await;
        tx.send((ret, start.elapsed())).unwrap();
    });
    rx
}

#[test]
fn a_wait_with_no_wake_times_out() {
    static EV: EventCount = EventCount::new();

    let timeout = time::Duration::from_millis(100);
    let (ret, took) = timed_wait(&EV, timeout).recv_timeout(Duration::from_secs(10))
        .expect("a timed wait with no wake never ended: the timer didn't fire");

    assert_eq!(ret, Err(SleepError::Timeout), "a wait no one woke returned as woken");
    assert!(took >= Duration::from(timeout).saturating_sub(Duration::from_millis(5)),
            "a timed wait ended before its timeout: {took:?}");
}

#[test]
fn a_wake_ends_the_wait_before_its_timeout() {
    static EV: EventCount = EventCount::new();

    let rx = timed_wait(&EV, time::Duration::from_secs(30));
    // queued, most likely; if not, it counts against the snapshot taken before
    std::thread::sleep(Duration::from_millis(50));
    run_in_kthread(c"test", || EV.wake());

    let (ret, took) = rx.recv_timeout(Duration::from_secs(10))
        .expect("a woken timed wait didn't end: it sat out its Timer");
    assert_eq!(ret, Ok(()), "a woken wait returned as timed out");
    assert!(took < Duration::from_secs(5), "a woken wait took {took:?}: its Timer wasn't cancelled");
}

#[test]
#[ignore = "a race the scheduler has to make: run with --ignored"]
fn a_wake_racing_the_timer() {
    static EV: EventCount = EventCount::new();

    // a wake about every jiffy: as often as the timer fires, so each wins
    // some, and some land together
    let jiffy = time::Duration::<Coarse>::from_ticks(1);
    let (tx, rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        while let Err(mpsc::TryRecvError::Empty) = rx.try_recv() {
            run_in_kthread(c"test", || EV.wake());
            std::thread::sleep(Duration::from(jiffy).max(Duration::from_millis(1)));
        }
    });

    let (mut woken, mut timed_out) = (0, 0);
    for i in 0..300 {
        let (ret, _) = timed_wait(&EV, jiffy).recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("timed wait {i}, its wake racing its timer, never ended"));
        match ret {
            Ok(())                    => woken += 1,
            Err(SleepError::Timeout) => timed_out += 1,
            Err(e)                    => panic!("timed wait {i}: {e:?}"),
        }
    }
    let _ = tx.send(());

    // not the property under test, but without both the race wasn't run
    assert!(woken != 0 && timed_out != 0, "no race: {woken} woken, {timed_out} timed out");
}
