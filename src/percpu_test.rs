//! The userspace percpu (os/linux_user/percpu.rs): a CPU is an executor, and
//! a counter its kthreads all add to sums exactly, every CPU's copy counted -
//! a CPU that came up without its chunk, or two sharing one, loses adds.

use std::thread;

use bcachefs_kernel::os::percpu::PerCpu;
use bcachefs_kernel::os::sched::run_in_kthread;

const KTHREADS: usize = 64;
const ADDS:     usize = 10000;

struct Counter(PerCpu<u64>);

// Made, shared and summed on kthreads, as a struct's percpu counter is
unsafe impl Send for Counter {}
unsafe impl Sync for Counter {}

#[test]
fn percpu_sum() {
    let ctr = run_in_kthread(c"test", || Counter(PerCpu::alloc().expect("alloc_percpu")));

    thread::scope(|s| {
        for _ in 0..KTHREADS {
            s.spawn(|| run_in_kthread(c"test", || {
                for _ in 0..ADDS {
                    ctr.0.get().add(1);
                }
            }));
        }
    });

    let sum = run_in_kthread(c"test", || ctr.0.sum());
    assert_eq!(sum, (KTHREADS * ADDS) as u64);
    run_in_kthread(c"test", || drop(ctr));
}
