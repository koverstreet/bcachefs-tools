// SPDX-License-Identifier: GPL-2.0

use crate::c;

#[path = "../time.rs"]
mod common;
pub use common::*;

use super::kernel::NSEC_PER_SEC;

impl Clock for Local {
    const TICKS_PER_SEC: u64 = NSEC_PER_SEC;

    fn read() -> u64 {
        unsafe { c::local_clock() }
    }
}

impl Clock for Monotonic {
    const TICKS_PER_SEC: u64 = NSEC_PER_SEC;

    fn read() -> u64 {
        unsafe { c::ktime_get_ns() }
    }
}

impl Clock for CoarseRealtime {
    const TICKS_PER_SEC: u64 = NSEC_PER_SEC;

    fn read() -> u64 {
        let mut ts: c::timespec64 = pin_init::Zeroable::zeroed();
        unsafe { c::ktime_get_coarse_real_ts64(&mut ts) };
        ts.tv_sec as u64 * NSEC_PER_SEC + ts.tv_nsec as u64
    }
}
