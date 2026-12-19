// SPDX-License-Identifier: GPL-2.0

//! The nanosecond clocks, as bcachefs_sched::time's Clocks; each port reads
//! them. Local is the cheapest precise clock, per CPU - it may drift
//! between CPUs - for timing what runs here: the kernel's local_clock().
//! Monotonic is one clock for the machine: ktime_get_ns(). Userspace reads
//! both from CLOCK_MONOTONIC.

pub use bcachefs_sched::time::{AtomicInstant, Clock, Coarse, Duration, Instant};

crate::volatile_word!(impl<C: Clock> Instant<C>);
crate::volatile_word!(impl<C: Clock> Duration<C>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, pin_init::Zeroable)]
pub struct Local;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, pin_init::Zeroable)]
pub struct Monotonic;
