// SPDX-License-Identifier: GPL-2.0

//! Userspace's: the futex syscall, whose words are 32 bits. A byte's waiters
//! wait on its bucket's count of wakes instead, which a wake of any byte
//! hashed there bumps.

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use rustix::thread::futex;
use rustix::time::{clock_gettime, ClockId};

pub const TASK_RUNNING:         u32 = 0;
pub const TASK_INTERRUPTIBLE:   u32 = 1;
pub const TASK_UNINTERRUPTIBLE: u32 = 2;
pub const TASK_WAKEKILL:        u32 = 128;
pub const TASK_NOLOAD:          u32 = 1024;
pub const TASK_FREEZABLE:       u32 = 1 << 14;

/* Convenience macros for the sake of set_task_state */
pub const TASK_KILLABLE:        u32 = TASK_WAKEKILL | TASK_UNINTERRUPTIBLE;

pub const TASK_IDLE:            u32 = TASK_UNINTERRUPTIBLE | TASK_NOLOAD;

/// Jiffies a second.
pub const HZ: usize = 1000;

const NSEC_PER_SEC: u64 = 1_000_000_000;
const NSEC_PER_JIFFY: u64 = NSEC_PER_SEC / HZ as u64;

/// The jiffies count: the kernel's computed from sched_clock(), the coarse
/// monotonic clock here.
pub fn jiffies() -> usize {
    let t = clock_gettime(ClockId::MonotonicCoarse);
    ((t.tv_sec as u64 * NSEC_PER_SEC + t.tv_nsec as u64) / NSEC_PER_JIFFY) as usize
}

pub(crate) fn wait(w: &AtomicU32, expected: u32, timeout: Option<usize>) -> bool {
    let ns = timeout.map(|t| (t as u64).saturating_mul(NSEC_PER_JIFFY));
    let to = ns.map(|ns| futex::Timespec { tv_sec: (ns / NSEC_PER_SEC) as _, tv_nsec: (ns % NSEC_PER_SEC) as _ });
    futex::wait(w, futex::Flags::PRIVATE, expected, to.as_ref()) != Err(rustix::io::Errno::TIMEDOUT)
}

/// By @w's address alone: it may be gone, which the syscall only looks up -
/// failing, or waking whatever waits there now.
pub(crate) fn wake(w: *const AtomicU32, n: usize) {
    let n = i32::try_from(n).unwrap_or(i32::MAX);
    let _ = unsafe { libc::syscall(libc::SYS_futex, w, libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, n) };
}

const BYTE_BUCKET_BITS: u32 = 6;

#[repr(align(64))]
struct ByteBucket(AtomicU32);

static BYTE_BUCKETS: [ByteBucket; 1 << BYTE_BUCKET_BITS] =
    [const { ByteBucket(AtomicU32::new(0)) }; 1 << BYTE_BUCKET_BITS];

fn byte_bucket(w: *const AtomicU8) -> &'static AtomicU32 {
    // hash_ptr(): times the golden ratio, the top bits
    let h = (w.addr() as u64).wrapping_mul(0x61c8864680b583eb) >> (64 - BYTE_BUCKET_BITS);
    &BYTE_BUCKETS[h as usize].0
}

pub(crate) fn wait_byte(w: &AtomicU8, expected: u8, timeout: Option<usize>) -> bool {
    let wakes = byte_bucket(w);
    // the count, then the byte: wake_byte() writes the byte, then bumps it
    let seen = wakes.load(Ordering::SeqCst);
    if w.load(Ordering::SeqCst) != expected {
        return true;
    }
    wait(wakes, seen, timeout)
}

/// Every waiter on the bucket: the syscall can't tell whose byte it was.
pub(crate) fn wake_byte(w: *const AtomicU8) {
    let wakes = byte_bucket(w);
    wakes.fetch_add(1, Ordering::SeqCst);
    wake(wakes, usize::MAX);
}
