// SPDX-License-Identifier: GPL-2.0

//! The futex, shaped like the kernel's: a table of waitqueues hashed by
//! address, each a list of waiting tasks, with a Waiter on each task's stack.
//! Unlike the futex syscall, whose waiters are threads, a waiter here is a
//! task asleep in schedule().
//!
//! A waker touches its bucket and the waiters there, never the word, which
//! may be freed the moment it's written. A waiter is unlinked, and its task
//! nulled, under the bucket's lock - by the wake that takes it, or by itself
//! before it returns. So by the time a waiter is gone, no wake is still using
//! it or its task. The lock is a mutex on the futex syscall. It's held
//! only to link and unlink, never across a sleep, so a thread waits on it,
//! not a task.

use super::{current, schedule_timeout, set_current_state, set_current_state_running, Thread, wake_up_process};
use crate::{FutexWord, Sleep, SleepEnd, SleepError};
use crate::time::Duration;
use core::ptr::{self, null_mut};
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, Ordering::{Acquire, Relaxed, Release, SeqCst}};
use rustix::thread::futex;

const WAIT_TABLE_BITS: u32 = 8;
const GOLDEN_RATIO_64: u64 = 0x61c8864680b583eb;

struct Waiter {
    addr: *const (),
    task: *mut Thread,
    prev: *mut Waiter,
    next: *mut Waiter,
}

struct BucketLock(AtomicU32);

impl BucketLock {
    fn lock(&self) {
        if self.0.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
            while self.0.swap(2, Acquire) != 0 {
                let _ = futex::wait(&self.0, futex::Flags::PRIVATE, 2, None);
            }
        }
    }

    fn unlock(&self) {
        if self.0.swap(0, Release) == 2 {
            let _ = futex::wake(&self.0, futex::Flags::PRIVATE, 1);
        }
    }
}

#[repr(align(64))]
struct Bucket {
    lock: BucketLock,
    head: AtomicPtr<Waiter>,
    tail: AtomicPtr<Waiter>,
}

static WAIT_TABLE: [Bucket; 1 << WAIT_TABLE_BITS] = [const {
    Bucket { lock: BucketLock(AtomicU32::new(0)), head: AtomicPtr::new(null_mut()), tail: AtomicPtr::new(null_mut()) }
}; 1 << WAIT_TABLE_BITS];

fn hash_ptr(addr: *const (), bits: u32) -> usize {
    ((addr.addr() as u64).wrapping_mul(GOLDEN_RATIO_64) >> (64 - bits)) as usize
}

fn bucket(addr: *const ()) -> &'static Bucket {
    &WAIT_TABLE[hash_ptr(addr, WAIT_TABLE_BITS)]
}

impl Bucket {
    /// # Safety
    /// Locked, and @w in no list.
    unsafe fn link_tail(&self, w: *mut Waiter) {
        let tail = self.tail.load(Relaxed);
        unsafe {
            (*w).prev = tail;
            (*w).next = null_mut();
            if tail.is_null() {
                self.head.store(w, Relaxed);
            } else {
                (*tail).next = w;
            }
        }
        self.tail.store(w, Relaxed);
    }

    /// # Safety
    /// Locked, and @w in this list.
    unsafe fn unlink(&self, w: *mut Waiter) {
        unsafe {
            let (prev, next) = ((*w).prev, (*w).next);
            if next.is_null() {
                self.tail.store(prev, Relaxed);
            } else {
                (*next).prev = prev;
            }
            if prev.is_null() {
                self.head.store(next, Relaxed);
            } else {
                (*prev).next = next;
            }
            (*w).task = null_mut();
        }
    }
}

pub(crate) fn wait<W: FutexWord, E: SleepEnd>(w: &W, expected: W::Val, how: Sleep<E>) -> Result<(), E> {
    let addr = ptr::from_ref(w).cast::<()>();
    let b = bucket(addr);
    let mut waiter = Waiter { addr, task: current(), prev: null_mut(), next: null_mut() };
    let me = &raw mut waiter;

    b.lock.lock();
    unsafe { b.link_tail(me) };
    set_current_state(how.task_state());
    b.lock.unlock();

    let ret = if w.load(Relaxed) != expected {
        Ok(())
    } else if how.time_left().is_some_and(Duration::is_zero) {
        Err(E::early(SleepError::Timeout))
    } else {
        let left = schedule_timeout(how.time_left());
        // run out, but the word's moved: a wake taken for one is a wake
        // reported, or a wake of one would be lost
        if left.is_some_and(Duration::is_zero) && w.load(Relaxed) == expected {
            Err(E::early(SleepError::Timeout))
        } else {
            Ok(())
        }
    };

    b.lock.lock();
    if unsafe { !(*me).task.is_null() } {
        unsafe { b.unlink(me) };
    }
    b.lock.unlock();
    set_current_state_running();
    ret
}

pub(crate) fn wake(addr: *const (), mut n: usize) {
    let b = bucket(addr);

    // waitqueue_active(): the word's write before it, as a waiter's queueing
    // is before its read of the word
    fence(SeqCst);
    if b.head.load(Relaxed).is_null() {
        return;
    }

    b.lock.lock();
    let mut p = b.head.load(Relaxed);
    while !p.is_null() && n > 0 {
        let next = unsafe { (*p).next };
        if unsafe { (*p).addr } == addr {
            unsafe {
                wake_up_process((*p).task);
                b.unlink(p);
            }
            n -= 1;
        }
        p = next;
    }
    b.lock.unlock();
}

#[cfg(test)]
mod test {
    use crate::{futex_wait, futex_wake, Sleep, SleepError};
    use crate::time::Duration;
    use crate::user::{run_in_kthread, set_cpu_online};
    use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering::{Acquire, Relaxed, Release}};

    fn in_kthread<R: Send>(f: impl FnOnce() -> R + Send) -> R {
        set_cpu_online(|| {});
        run_in_kthread(c"test", f)
    }

    /// Drepper's mutex, on a byte: a lost wake hangs it, a lost exclusion
    /// loses a count.
    #[test]
    fn byte_mutex() {
        const THREADS: u64 = 8;
        const ITERS: u64 = 20_000;
        static LOCK: AtomicU8 = AtomicU8::new(0);
        static COUNT: AtomicU64 = AtomicU64::new(0);

        let threads: Vec<_> = (0..THREADS).map(|_| std::thread::spawn(|| in_kthread(|| {
            for _ in 0..ITERS {
                if LOCK.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
                    while LOCK.swap(2, Acquire) != 0 {
                        let _ = futex_wait(&LOCK, 2, Sleep::UNINTERRUPTIBLE);
                    }
                }
                COUNT.store(COUNT.load(Relaxed) + 1, Relaxed);
                if LOCK.swap(0, Release) == 2 {
                    futex_wake(&LOCK, 1);
                }
            }
        }))).collect();
        threads.into_iter().for_each(|t| t.join().unwrap());

        assert_eq!(COUNT.load(Relaxed), THREADS * ITERS);
    }

    #[test]
    fn timeout() {
        in_kthread(|| {
            let w = AtomicU32::new(0);
            let ten = Duration::from_millis(10);
            assert_eq!(futex_wait(&w, 0, Sleep::UNINTERRUPTIBLE.timeout(ten)), Err(SleepError::Timeout));
            assert_eq!(futex_wait(&w, 1, Sleep::UNINTERRUPTIBLE.timeout(ten)), Ok(()));
        });
    }
}
