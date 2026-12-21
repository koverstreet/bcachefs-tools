// SPDX-License-Identifier: GPL-2.0

//! Each executor's io_uring: its CPU's IO queue. IO a kthread submits
//! completes in its executor's loop, the way the kernel's IO completes in
//! interrupts, so an endio runs where no spinlock is held, as it would there.
//! If the ring's completion queue is full, ring_submit() reaps completions
//! itself, as a bio can complete inside the kernel's submit_bio().
//!
//! The executor sleeps on its ring. It queues a FUTEX_WAIT on its own state
//! word (STATE_WAIT), which a wake from another thread ends, and waits for any
//! completion.
//!
//! Syscalls a kthread would block in go through the ring too: ring_poll(),
//! ring_accept(), ring_recv() and ring_send() each submit one op, whose
//! completion wakes the kthread. The syscall itself would block the executor,
//! and every kthread on it. A kthread told to stop (kthread_stop()) cancels
//! its op and waits for the cancelled completion, since the op points at its
//! stack; the op returns ECANCELED, unless it completed first.
//!
//! An entry's user_data is a RingIo, embedded in whatever the IO is for, which
//! says what its completion calls. That runs outside the ring's borrow, since
//! it may submit more. user_data 0 is an entry with no RingIo: a preflush.
//! The kernel has taken the entries by the time ring_submit() returns
//! (IORING_FEAT_SUBMIT_STABLE), so what they point to need only last until
//! then. Without that feature, or without IORING_OP_FUTEX_WAIT (Linux 6.7),
//! there are no rings, and the caller does its IO synchronously.

use super::{current, kthread_should_stop, schedule, set_current_state, set_current_state_running, Thread,
            wake_up_process, TASK_UNINTERRUPTIBLE};
use crate::time::{Coarse, Instant};
use core::cell::{Cell, RefCell};
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::AtomicU32;
use io_uring::{opcode, squeue, types, IoUring, Probe};
use rustix::event::epoll::EventFlags;
use rustix::io::Errno;
use rustix::thread::futex;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;
use std::time::Duration;

#[repr(C)]
pub struct RingIo(Option<unsafe fn(NonNull<RingIo>, i32)>);

impl RingIo {
    pub const fn new(done: unsafe fn(NonNull<RingIo>, i32)) -> Self {
        RingIo(Some(done))
    }
}

const STATE_WAIT: u64 = 1;

const FUTEX2_SIZE_U32: u32 = 0x02;
const FUTEX2_PRIVATE: u32 = 128;
const FUTEX_BITSET_MATCH_ANY: u64 = 0xffff_ffff;

struct Ring {
    uring:             IoUring,
    in_flight:         usize,
    state_wait_queued: bool,
}

thread_local! {
    static RING: RefCell<Option<Ring>> = const { RefCell::new(None) };
}

pub fn ring_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();

    *SUPPORTED.get_or_init(|| {
        let why = match IoUring::new(8) {
            Err(e) => format!("no io_uring ({e})"),
            Ok(r) if !r.params().is_feature_submit_stable() => "io_uring without IORING_FEAT_SUBMIT_STABLE".into(),
            Ok(r) => {
                let mut probe = Probe::new();
                if r.submitter().register_probe(&mut probe).is_ok() && probe.is_supported(opcode::FutexWait::CODE) {
                    return true;
                }
                "io_uring without IORING_OP_FUTEX_WAIT (Linux 6.7)".into()
            }
        };
        eprintln!("bcachefs: {why}: IO will be synchronous");
        false
    })
}

fn with_ring<T>(f: impl FnOnce(&mut Ring) -> T) -> Option<T> {
    RING.try_with(|r| r.borrow_mut().as_mut().map(f)).ok().flatten()
}

fn retryable(e: &std::io::Error) -> bool {
    [Errno::INTR, Errno::AGAIN, Errno::BUSY, Errno::TIME].iter().any(|&r| e.raw_os_error() == Some(r.raw_os_error()))
}

fn enter(r: &Ring, want: usize, timeout: Option<Duration>) {
    let ret = match timeout {
        None    => r.uring.submit_and_wait(want),
        Some(t) => r.uring.submitter().submit_with_args(want, &types::SubmitArgs::new().timespec(&t.into())),
    };
    if let Err(e) = ret && !retryable(&e) {
        panic!("io_uring_enter() error: {e}");
    }
}

pub(super) fn reap() {
    loop {
        let mut done = [(0u64, 0i32); 32];
        let mut nr = 0;
        let reaped = with_ring(|r| {
            let mut reaped = false;
            for cqe in r.uring.completion().take(done.len()) {
                reaped = true;
                match cqe.user_data() {
                    STATE_WAIT => r.state_wait_queued = false,
                    io => {
                        r.in_flight -= 1;
                        if io != 0 {
                            done[nr] = (io, cqe.result());
                            nr += 1;
                        }
                    }
                }
            }
            reaped
        }) == Some(true);
        for &(io, ret) in &done[..nr] {
            let io = unsafe { NonNull::new_unchecked(io as *mut RingIo) };
            unsafe { (io.as_ref().0.expect("a RingIo's done()"))(io, ret) };
        }
        if !reaped {
            return;
        }
    }
}

/// # Safety
/// As the entries' opcodes', and each RingIo live till its done().
pub unsafe fn ring_submit(sqes: &[squeue::Entry]) {
    loop {
        let full = RING.with_borrow_mut(|r| {
            let r = r.as_mut().expect("ring_submit() off an executor, or without io_uring");
            if r.in_flight + sqes.len() > r.uring.params().cq_entries() as usize {
                enter(r, 1, None);
                return true;
            }
            unsafe { r.uring.submission().push_multiple(sqes) }.expect("room on a ring submitted empty");
            r.in_flight += sqes.len();
            loop {
                enter(r, 0, None);
                if r.uring.submission().is_empty() {
                    return false;
                }
            }
        });
        if !full {
            return;
        }
        reap();
    }
}

#[repr(C)]
struct OpWait {
    io:   RingIo,
    task: *mut Thread,
    res:  Cell<Option<i32>>,
}

unsafe fn op_done(io: NonNull<RingIo>, res: i32) {
    let w = unsafe { io.cast::<OpWait>().as_ref() };
    w.res.set(Some(res));
    unsafe { wake_up_process(w.task) };
}

/// # Safety
/// As @op's opcode's: what it points to lives till this returns.
unsafe fn ring_op(op: squeue::Entry) -> Result<u32, Errno> {
    if !ring_supported() {
        return Err(Errno::OPNOTSUPP);
    }

    let w = OpWait { io: RingIo::new(op_done), task: current(), res: Cell::new(None) };
    let io = (&raw const w.io).addr() as u64;
    unsafe { ring_submit(&[op.user_data(io)]) };

    let mut cancelled = false;
    loop {
        set_current_state(TASK_UNINTERRUPTIBLE);
        if let Some(res) = w.res.get() {
            set_current_state_running();
            return match res {
                ..0 => Err(Errno::from_raw_os_error(-res)),
                _   => Ok(res as u32),
            };
        }
        if !cancelled && kthread_should_stop() {
            set_current_state_running();
            unsafe { ring_submit(&[opcode::AsyncCancel::new(io).build()]) };
            cancelled = true;
            continue;
        }
        schedule();
    }
}

pub fn ring_poll(fd: BorrowedFd<'_>, events: EventFlags) -> Result<EventFlags, Errno> {
    let poll = opcode::PollAdd::new(types::Fd(fd.as_raw_fd()), events.bits()).build();
    unsafe { ring_op(poll) }.map(EventFlags::from_bits_retain)
}

pub fn ring_accept(fd: BorrowedFd<'_>) -> Result<OwnedFd, Errno> {
    let accept = opcode::Accept::new(types::Fd(fd.as_raw_fd()), null_mut(), null_mut())
        .flags(libc::SOCK_CLOEXEC)
        .build();
    unsafe { ring_op(accept) }.map(|fd| unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

pub fn ring_recv(fd: BorrowedFd<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
    let recv = opcode::Recv::new(types::Fd(fd.as_raw_fd()), buf.as_mut_ptr(), buf.len().try_into().unwrap_or(u32::MAX))
        .build();
    unsafe { ring_op(recv) }.map(|n| n as usize)
}

pub fn ring_send(fd: BorrowedFd<'_>, buf: &[u8]) -> Result<usize, Errno> {
    let send = opcode::Send::new(types::Fd(fd.as_raw_fd()), buf.as_ptr(), buf.len().try_into().unwrap_or(u32::MAX))
        .flags(libc::MSG_NOSIGNAL)
        .build();
    unsafe { ring_op(send) }.map(|n| n as usize)
}

pub(super) fn ring_init() {
    if ring_supported() {
        let uring = IoUring::new(256).expect("an io_uring, which ring_supported() made one of");
        RING.set(Some(Ring { uring, in_flight: 0, state_wait_queued: false }));
    }
}

/// An executor asleep till @s isn't @v - or @wake_by: on its ring, which its
/// IO's completions end too, or on the futex with no ring.
pub(super) fn idle_sleep(s: &AtomicU32, v: u32, wake_by: Option<Instant<Coarse>>) {
    let timeout = wake_by.map(|at| Duration::from(at - Instant::now()));
    let on_ring = with_ring(|r| {
        if !r.state_wait_queued {
            let wait = opcode::FutexWait::new(s.as_ptr(), v.into(), FUTEX_BITSET_MATCH_ANY,
                                              FUTEX2_SIZE_U32 | FUTEX2_PRIVATE)
                .build()
                .user_data(STATE_WAIT);
            unsafe { r.uring.submission().push(&wait) }.expect("room on a ring submitted empty");
            r.state_wait_queued = true;
        }
        enter(r, 1, timeout);
    }).is_some();

    if !on_ring {
        let _ = futex::wait(s, futex::Flags::PRIVATE, v, timeout.and_then(|t| t.try_into().ok()).as_ref());
    }
}

