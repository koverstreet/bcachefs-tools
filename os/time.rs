// SPDX-License-Identifier: GPL-2.0

//! The filesystem's clocks, as bcachefs_sched::time's Clocks; each port reads
//! them. Local is the cheapest precise clock, per CPU - it may drift between
//! CPUs - for timing what runs here: the kernel's local_clock(). Monotonic is
//! one clock for the machine: ktime_get_ns(). Userspace reads both from
//! CLOCK_MONOTONIC. CoarseRealtime is the wall clock, from the Unix epoch, at
//! the tick's granularity - what's stamped on disk and in inodes; a timespec64
//! is a VFS time of it.

use crate::c;

pub use bcachefs_sched::time::{AtomicInstant, Clock, Coarse, Deadline, Duration, EpochClock, Instant, Slack};

crate::volatile_word!(impl<C: Clock> Instant<C>);
crate::volatile_word!(impl<C: Clock> Duration<C>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, pin_init::Zeroable)]
pub struct Local;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, pin_init::Zeroable)]
pub struct Monotonic;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, pin_init::Zeroable)]
pub struct CoarseRealtime;

impl EpochClock for CoarseRealtime {}

pub const UNIX_EPOCH: Instant<CoarseRealtime> = Instant::UNIX_EPOCH;

pub fn timespec(t: Instant<CoarseRealtime>) -> c::timespec64 {
    let d = t - UNIX_EPOCH;
    c::timespec64 { tv_sec: d.as_secs() as _, tv_nsec: d.subsec_nanos() as _ }
}
