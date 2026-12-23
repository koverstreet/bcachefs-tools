// SPDX-License-Identifier: GPL-2.0

//! Times, typed by the clock they're read from. An Instant<C> is a reading of
//! clock C, and a Duration<C> is a span of C's ticks. Instants and durations
//! of different clocks can't be compared, subtracted or added. Converting a
//! span to core's Duration, or to units, is explicit.
//!
//! A clock counts u64 ticks, TICKS_PER_SEC per second, from a start of its
//! own, and never wraps. An EpochClock starts at the Unix epoch,
//! Instant::UNIX_EPOCH; the kernel's Coarse is jiffies_64. A span made from
//! units rounds up to whole ticks, so a timeout is never short; read out in
//! units, it rounds down. An instant minus a later one is zero, as in std.
//!
//! Both are Plain, a u64 of ticks, so a lock can publish one and a Volatile
//! can hold one, like any word. AtomicInstant is for several writers. It's an
//! Option<Instant> with None ("never") stored as 0, so an instant at tick 0
//! is stored as tick 1.
//!
//! Coarse is the tick clock, the scheduler's, used for timeouts and timers.
//! Each port reads it: in the kernel it's the timer interrupt's count, and in
//! userspace the coarse monotonic clock in milliseconds. The nanosecond clocks
//! are the filesystem's, in os/time.rs.
//!
//! A Deadline is when a wait ends: any time from until to until + slack. The
//! slack, how late it may fire, is what lets wakeups coalesce, and every
//! deadline states one. A deadline is made once, from the whole delay, when
//! the wait starts. A wait that sleeps more than once sleeps on the same
//! window each time; a fresh window from the time left would tighten with
//! every pass.

use core::fmt::Debug;
use core::hash::Hash;
use core::marker::PhantomData;
use core::ops::{Add, Mul, Sub};
use core::sync::atomic::{AtomicU64, Ordering};
use bcachefs_vstructs::Plain;
use pin_init::Zeroable;

pub trait Clock: Copy + Ord + Hash + Debug + 'static {
    const TICKS_PER_SEC: u64;

    fn read() -> u64;
}

pub trait EpochClock: Clock {}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Zeroable)]
pub struct Coarse;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Zeroable)]
pub struct Instant<C: Clock> {
    ticks: u64,
    _c:    PhantomData<C>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Zeroable)]
pub struct Duration<C: Clock> {
    ticks: u64,
    _c:    PhantomData<C>,
}

unsafe impl<C: Clock> Plain for Instant<C> {}
unsafe impl<C: Clock> Plain for Duration<C> {}

const NANOS:  u64 = 1_000_000_000;
const MICROS: u64 = 1_000_000;
const MILLIS: u64 = 1_000;

const fn rescale(v: u64, from: u64, to: u64, round_up: bool) -> u64 {
    if from == to {
        v
    } else if from % to == 0 {
        let n = from / to;
        if round_up { v.div_ceil(n) } else { v / n }
    } else if to % from == 0 {
        v.saturating_mul(to / from)
    } else {
        let r = v % from * to;
        let r = if round_up { r.div_ceil(from) } else { r / from };
        (v / from).saturating_mul(to).saturating_add(r)
    }
}

impl<C: Clock> Instant<C> {
    pub const MIN: Self = Instant { ticks: 0, _c: PhantomData };

    pub fn now() -> Self {
        Instant { ticks: C::read(), _c: PhantomData }
    }

    pub const fn ticks(self) -> u64 {
        self.ticks
    }

    pub fn elapsed(self) -> Duration<C> {
        Self::now() - self
    }

    pub const fn checked_add(self, d: Duration<C>) -> Option<Self> {
        match self.ticks.checked_add(d.ticks) {
            Some(ticks) => Some(Instant { ticks, _c: PhantomData }),
            None        => None,
        }
    }

    pub const fn saturating_add(self, d: Duration<C>) -> Self {
        Instant { ticks: self.ticks.saturating_add(d.ticks), _c: PhantomData }
    }
}

impl<C: EpochClock> Instant<C> {
    pub const UNIX_EPOCH: Self = Instant { ticks: 0, _c: PhantomData };
}

impl<C: Clock> Sub for Instant<C> {
    type Output = Duration<C>;

    fn sub(self, earlier: Self) -> Duration<C> {
        Duration::from_ticks(self.ticks.saturating_sub(earlier.ticks))
    }
}

impl<C: Clock> Add<Duration<C>> for Instant<C> {
    type Output = Self;

    fn add(self, d: Duration<C>) -> Self {
        Instant { ticks: self.ticks + d.ticks, _c: PhantomData }
    }
}

impl<C: Clock> Sub<Duration<C>> for Instant<C> {
    type Output = Self;

    fn sub(self, d: Duration<C>) -> Self {
        Instant { ticks: self.ticks - d.ticks, _c: PhantomData }
    }
}

impl<C: Clock> Duration<C> {
    pub const ZERO: Self = Self::from_ticks(0);
    pub const MAX:  Self = Self::from_ticks(u64::MAX);

    pub const fn from_ticks(ticks: u64) -> Self {
        Duration { ticks, _c: PhantomData }
    }

    pub const fn ticks(self) -> u64 {
        self.ticks
    }

    pub const fn from_secs(secs: u64) -> Self {
        Self::from_ticks(rescale(secs, 1, C::TICKS_PER_SEC, true))
    }

    pub const fn from_millis(ms: u64) -> Self {
        Self::from_ticks(rescale(ms, MILLIS, C::TICKS_PER_SEC, true))
    }

    pub const fn from_micros(us: u64) -> Self {
        Self::from_ticks(rescale(us, MICROS, C::TICKS_PER_SEC, true))
    }

    pub const fn from_nanos(ns: u64) -> Self {
        Self::from_ticks(rescale(ns, NANOS, C::TICKS_PER_SEC, true))
    }

    pub const fn as_secs(self) -> u64 {
        rescale(self.ticks, C::TICKS_PER_SEC, 1, false)
    }

    pub const fn as_millis(self) -> u64 {
        rescale(self.ticks, C::TICKS_PER_SEC, MILLIS, false)
    }

    pub const fn as_nanos(self) -> u64 {
        rescale(self.ticks, C::TICKS_PER_SEC, NANOS, false)
    }

    pub const fn subsec_nanos(self) -> u32 {
        (self.as_nanos() % NANOS) as u32
    }

    pub const fn is_zero(self) -> bool {
        self.ticks == 0
    }

    pub const fn saturating_add(self, d: Self) -> Self {
        Self::from_ticks(self.ticks.saturating_add(d.ticks))
    }

    pub const fn saturating_sub(self, d: Self) -> Self {
        Self::from_ticks(self.ticks.saturating_sub(d.ticks))
    }
}

impl<C: Clock> Default for Duration<C> {
    fn default() -> Self {
        Self::ZERO
    }
}

impl<C: Clock> Add for Duration<C> {
    type Output = Self;

    fn add(self, d: Self) -> Self {
        Self::from_ticks(self.ticks + d.ticks)
    }
}

impl<C: Clock> Sub for Duration<C> {
    type Output = Self;

    fn sub(self, d: Self) -> Self {
        Self::from_ticks(self.ticks - d.ticks)
    }
}

impl<C: Clock> Mul<u32> for Duration<C> {
    type Output = Self;

    fn mul(self, n: u32) -> Self {
        Self::from_ticks(self.ticks * n as u64)
    }
}

impl<C: Clock> From<Duration<C>> for core::time::Duration {
    fn from(d: Duration<C>) -> Self {
        core::time::Duration::from_nanos(d.as_nanos())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Deadline<C: Clock> {
    pub until: Instant<C>,
    pub slack: Duration<C>,
}

#[derive(Clone, Copy, Debug)]
pub enum Slack<C: Clock> {
    Quarter,
    Within(Duration<C>),
    Exact,
}

impl<C: Clock> Deadline<C> {
    pub fn after(delay: Duration<C>, slack: Slack<C>) -> Self {
        let slack = match slack {
            Slack::Quarter   => Duration::from_ticks(delay.ticks / 4),
            Slack::Within(d) => d,
            Slack::Exact     => Duration::ZERO,
        };
        Self::at(Instant::now().saturating_add(delay), slack)
    }

    pub const fn at(until: Instant<C>, slack: Duration<C>) -> Self {
        Deadline { until, slack }
    }

    pub fn passed(&self) -> bool {
        Instant::now() >= self.until
    }

    pub fn latest(&self) -> Instant<C> {
        self.until.saturating_add(self.slack)
    }

    /// The window both allow: from the earlier until to the earlier latest.
    pub fn min(self, other: Self) -> Self {
        let until = self.until.min(other.until);
        Deadline { until, slack: self.latest().min(other.latest()) - until }
    }
}

pub struct AtomicInstant<C: Clock> {
    ticks: AtomicU64,
    _c:    PhantomData<C>,
}

impl<C: Clock> AtomicInstant<C> {
    const fn encode(v: Option<Instant<C>>) -> u64 {
        match v {
            None    => 0,
            Some(i) => if i.ticks == 0 { 1 } else { i.ticks },
        }
    }

    const fn decode(ticks: u64) -> Option<Instant<C>> {
        if ticks == 0 { None } else { Some(Instant { ticks, _c: PhantomData }) }
    }

    pub const fn new(v: Option<Instant<C>>) -> Self {
        AtomicInstant { ticks: AtomicU64::new(Self::encode(v)), _c: PhantomData }
    }

    pub fn load(&self, order: Ordering) -> Option<Instant<C>> {
        Self::decode(self.ticks.load(order))
    }

    pub fn store(&self, v: Option<Instant<C>>, order: Ordering) {
        self.ticks.store(Self::encode(v), order)
    }

    pub fn compare_exchange(&self, current: Option<Instant<C>>, new: Option<Instant<C>>,
                            success: Ordering, failure: Ordering)
        -> Result<Option<Instant<C>>, Option<Instant<C>>>
    {
        self.ticks.compare_exchange(Self::encode(current), Self::encode(new), success, failure)
            .map(Self::decode)
            .map_err(Self::decode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
    struct Hz300;

    impl Clock for Hz300 {
        const TICKS_PER_SEC: u64 = 300;

        fn read() -> u64 {
            0
        }
    }

    #[test]
    fn rounding() {
        assert_eq!(Duration::<Hz300>::from_millis(10).ticks(), 3);
        assert_eq!(Duration::<Hz300>::from_millis(1).ticks(), 1);
        assert_eq!(Duration::<Hz300>::from_ticks(3).as_millis(), 10);
        assert_eq!(Duration::<Hz300>::from_ticks(1).as_nanos(), 3333333);
        assert_eq!(Duration::<Hz300>::from_nanos(u64::MAX).as_secs(), u64::MAX / NANOS);
        assert_eq!(Duration::<Coarse>::from_secs(u64::MAX), Duration::MAX);
    }
}
