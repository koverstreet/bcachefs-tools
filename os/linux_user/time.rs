// SPDX-License-Identifier: GPL-2.0

#[path = "../time.rs"]
mod common;
pub use common::*;

use rustix::time::{clock_gettime, ClockId};
use super::kernel::NSEC_PER_SEC;

fn monotonic_ns() -> u64 {
    let ts = clock_gettime(ClockId::Monotonic);
    ts.tv_sec as u64 * NSEC_PER_SEC + ts.tv_nsec as u64
}

impl Clock for Local {
    const TICKS_PER_SEC: u64 = NSEC_PER_SEC;

    fn read() -> u64 {
        monotonic_ns()
    }
}

impl Clock for Monotonic {
    const TICKS_PER_SEC: u64 = NSEC_PER_SEC;

    fn read() -> u64 {
        monotonic_ns()
    }
}
