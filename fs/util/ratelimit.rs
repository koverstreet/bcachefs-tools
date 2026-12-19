// SPDX-License-Identifier: GPL-2.0

//! Rate limiting: not more than BURST events in every interval - lib/ratelimit.c's
//! ___ratelimit(), at its defaults, the only ones bcachefs uses - but backing
//! off: while events keep being suppressed, each interval is twice the last,
//! up to INTERVAL_MAX, so a flood that doesn't stop doesn't fill the log at a
//! steady BURST per INTERVAL. One quiet interval and it's INTERVAL again.

use core::sync::atomic::{AtomicBool, AtomicI32, Ordering::{Acquire, Relaxed, Release}};
use crate::message;
use crate::os::time::{AtomicInstant, Coarse, Duration, Instant};
use crate::util::log::Log;
use crate::util::projections::Volatile;

const INTERVAL: Duration<Coarse> = Duration::from_secs(5);
const INTERVAL_MAX: Duration<Coarse> = Duration::from_secs(5 * 60);
const BURST: i32 = 10;

pub struct Ratelimit {
    /// Only ever tried: what finds it held goes by @n_left alone.
    lock:     AtomicBool,
    /// Under @lock: None till the first event
    begin:    AtomicInstant<Coarse>,
    interval: Volatile<Duration<Coarse>>,
    n_left:   AtomicI32,
    missed:   AtomicI32,
}

impl Default for Ratelimit {
    fn default() -> Self {
        Self::new()
    }
}

impl Ratelimit {
    pub const fn new() -> Self {
        Ratelimit {
            lock:     AtomicBool::new(false),
            begin:    AtomicInstant::new(None),
            interval: Volatile::new(INTERVAL),
            n_left:   AtomicI32::new(0),
            missed:   AtomicI32::new(0),
        }
    }

    fn trylock(&self) -> bool {
        self.lock.compare_exchange(false, true, Acquire, Relaxed).is_ok()
    }

    fn unlock(&self) {
        self.lock.store(false, Release)
    }

    fn take_left(&self) -> bool {
        self.n_left.load(Relaxed) > 0 && self.n_left.fetch_sub(1, Relaxed) > 0
    }

    /// Whether an event from @func may go ahead. The first to after events
    /// were suppressed logs how many.
    pub fn allow(&self, func: &dyn core::fmt::Display) -> bool {
        let ret = 'nolock: {
            /*
             * If we contend on this state's lock then just check if
             * the current burst is used or not. It might cause
             * false positive when we are past the interval and
             * the current lock owner is just about to reset it.
             */
            if !self.trylock() {
                break 'nolock self.begin.load(Relaxed).is_some() && self.take_left();
            }

            let now = Instant::now();
            let begin = match self.begin.load(Relaxed) {
                Some(begin) => begin,
                None => {
                    self.n_left.store(BURST, Relaxed);
                    self.begin.store(Some(now), Relaxed);
                    now
                }
            };
            let interval = self.interval.get();
            if now > begin + interval {
                /*
                 * Reset rs_n_left ASAP to reduce false positives
                 * in parallel calls, see above.
                 */
                self.n_left.store(BURST, Relaxed);
                self.begin.store(Some(now), Relaxed);

                let m = self.missed.swap(0, Relaxed);
                // still flooding: events suppressed, and this one within an
                // interval of the last's end
                let flooding = m != 0 && now <= begin + interval * 2;
                let next = if flooding { (interval * 2).min(INTERVAL_MAX) } else { INTERVAL };
                self.interval.set(next);

                if m != 0 {
                    Log::NO_FS.warn(message!("{func}: {m} callbacks suppressed"));
                }
            }

            /* Note that the burst might be taken by a parallel call. */
            let ret = self.take_left();
            self.unlock();
            ret
        };

        if !ret {
            self.missed.fetch_add(1, Relaxed);
        }
        ret
    }

    /// Started over, as if nothing had been ratelimited.
    pub fn reset(&self) {
        while !self.trylock() {
            core::hint::spin_loop();
        }
        self.begin.store(None, Relaxed);
        self.interval.set(INTERVAL);
        self.n_left.store(0, Relaxed);
        self.missed.store(0, Relaxed);
        self.unlock();
    }
}
