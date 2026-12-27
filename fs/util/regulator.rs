// SPDX-License-Identifier: GPL-2.0

//! A regulator: an output - how hard to work at bringing a level down -
//! found over time, as the level moves in its band.
//!
//! The band is from a soft threshold, below which nothing need be done, to a
//! hard one, past which something worse happens - writers throttled, say.
//! pressure() is where the level is in it, 0 to 1. A regulator integrates
//! pressure less one half: the output climbs while the level's in the band's
//! upper half and falls while it's in the lower, at a rate in proportion, so
//! it settles at what holds the level in the middle - whatever that takes,
//! which the regulator needn't know. A burst moves the output only as fast as
//! its rates let it, and the output's clamped, so a long stretch at either end
//! doesn't wind it up.
//!
//! Its rates are times to cross the whole range at full pressure, or none:
//! rise_time and fall_time. Climbing fast and falling slowly errs towards
//! working too hard, rather than hitting the hard threshold. Time is
//! measured, not counted in calls, so how often it's updated doesn't change
//! how it responds: what an update's too short to move the output by is
//! carried to the next, as long as it's moving the same way.
//!
//! Fixed point, as the kernel has no floats: pressure, and the output inside,
//! are 16.16.

use crate::os::time::{Clock, Duration, Instant};

const ONE: u64 = 1 << 16;

/// Where @level is between @soft and @hard: 0 at or under @soft, ONE at or
/// over @hard.
pub fn pressure(level: usize, soft: usize, hard: usize) -> u32 {
    if level <= soft || hard <= soft {
        return if level > soft { ONE as u32 } else { 0 };
    }
    ((level - soft) as u64 * ONE / (hard - soft) as u64).min(ONE) as u32
}

pub struct Regulator<C: Clock> {
    max:       u32,
    rise_time: Duration<C>,
    fall_time: Duration<C>,
    out:       u64,
    last:      Option<Instant<C>>,
    rem:       u64,
    rising:    bool,
}

impl<C: Clock> Regulator<C> {
    pub const fn new(max: u32, rise_time: Duration<C>, fall_time: Duration<C>) -> Self {
        Self { max, rise_time, fall_time, out: 0, last: None, rem: 0, rising: false }
    }

    pub fn output(&self) -> u32 {
        ((self.out + ONE / 2) >> 16) as u32
    }

    /// The output, moved for @pressure since the last update - by at most a
    /// second's worth, after a gap.
    pub fn update(&mut self, pressure: u32, now: Instant<C>) -> u32 {
        let dt = self.last.map_or(Duration::from_nanos(0), |last| now - last)
            .min(Duration::from_secs(1)).as_nanos();
        self.last = Some(now);

        let p = u64::from(pressure).min(ONE);
        let full = u64::from(self.max) * ONE;
        let rising = p >= ONE / 2;
        let (q, time) = if rising {
            (p * 2 - ONE, self.rise_time)
        } else {
            (ONE - p * 2, self.fall_time)
        };
        let time = time.as_nanos().max(1);

        if rising != self.rising {
            self.rising = rising;
            self.rem = 0;
        }
        let n = q * dt + self.rem;
        self.rem = n % time;
        let step = u64::from(self.max) * (n / time).min(ONE);

        self.out = if rising {
            self.out.saturating_add(step).min(full)
        } else {
            self.out.saturating_sub(step)
        };
        self.output()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::time::Local;

    fn regulator() -> (Regulator<Local>, Instant<Local>) {
        (Regulator::new(64, Duration::from_millis(1000), Duration::from_millis(4000)), Instant::now())
    }

    fn run(r: &mut Regulator<Local>, t: &mut Instant<Local>, pressure: u32, ms: u64) -> u32 {
        for _ in 0..ms / 10 {
            *t = *t + Duration::from_millis(10);
            r.update(pressure, *t);
        }
        r.output()
    }

    #[test]
    fn pressure_in_its_band() {
        assert_eq!(pressure(10, 50, 75), 0);
        assert_eq!(pressure(50, 50, 75), 0);
        assert_eq!(pressure(75, 50, 75), ONE as u32);
        assert_eq!(pressure(99, 50, 75), ONE as u32);
        assert_eq!(pressure(60, 50, 75), (ONE * 10 / 25) as u32);
    }

    #[test]
    fn rises_and_falls_at_its_rates() {
        let (mut r, mut t) = regulator();
        r.update(ONE as u32, t);

        assert_eq!(run(&mut r, &mut t, ONE as u32, 500), 32);
        assert_eq!(run(&mut r, &mut t, ONE as u32, 2000), 64);

        assert_eq!(run(&mut r, &mut t, 0, 2000), 32);
        assert_eq!(run(&mut r, &mut t, 0, 4000), 0);
    }

    #[test]
    fn holds_at_half_pressure() {
        let (mut r, mut t) = regulator();
        r.update(ONE as u32, t);
        let held = run(&mut r, &mut t, ONE as u32, 250);

        assert_eq!(run(&mut r, &mut t, ONE as u32 / 2, 5000), held);
    }

    #[test]
    fn short_updates_add_up() {
        let (mut r, mut t) = regulator();
        r.update(ONE as u32, t);

        for _ in 0..10_000 {
            t = t + Duration::from_micros(100);
            r.update(ONE as u32, t);
        }
        assert_eq!(r.output(), 64);

        for _ in 0..20_000 {
            t = t + Duration::from_micros(100);
            r.update(0, t);
        }
        assert_eq!(r.output(), 32);
    }

    #[test]
    fn a_gap_counts_a_second() {
        let (mut r, mut t) = regulator();
        r.update(ONE as u32, t);
        t = t + Duration::from_secs(60);

        assert_eq!(r.update(ONE as u32, t), 64);
    }
}
