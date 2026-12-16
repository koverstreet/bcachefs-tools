// SPDX-License-Identifier: GPL-2.0

//! IO in flight - sectors and ios - and the limits issuers wait to be under
//! before issuing more: the mover's, a context's reads and writes apart, and
//! writeback's, a filesystem's.
//!
//! Check, then go: issuers racing each other may each overshoot by an io.

use core::sync::atomic::{AtomicI32, Ordering::Relaxed};

use crate::fs::Fs;
use cstruct_macros::{MaybeZeroable, TypeInfo};

#[derive(Default, MaybeZeroable, TypeInfo)]
pub struct InFlight {
    sectors: AtomicI32,
    ios:     AtomicI32,
}

#[derive(Clone, Copy)]
pub struct Limit {
    sectors: u32,
    ios:     u32,
}

// XXX: these limits really ought to be per device, SSDs and hard drives will
// want different limits
impl Limit {
    pub fn moves(fs: &Fs) -> Self {
        let opts = fs.opts();
        Limit { sectors: opts.move_bytes_in_flight.get() >> 9, ios: opts.move_ios_in_flight.get() }
    }

    pub fn writeback(fs: &Fs) -> Self {
        let opts = fs.opts();
        Limit { sectors: opts.writeback_bytes_in_flight.get() >> 9, ios: opts.writeback_ios_in_flight.get() }
    }

    /// Whether @ios, counted elsewhere, are under its ios.
    pub fn ios_under(&self, ios: u32) -> bool {
        ios < self.ios
    }
}

impl InFlight {
    /// An io of @sectors issued
    pub fn start(&self, sectors: u32) {
        self.sectors.fetch_add(sectors as i32, Relaxed);
        self.ios.fetch_add(1, Relaxed);
    }

    /// An io of @sectors, start()ed, done
    pub fn done(&self, sectors: u32) {
        self.sectors.fetch_sub(sectors as i32, Relaxed);
        self.ios.fetch_sub(1, Relaxed);
    }

    pub fn sectors(&self) -> i32 {
        self.sectors.load(Relaxed)
    }

    pub fn ios(&self) -> i32 {
        self.ios.load(Relaxed)
    }

    /// Compared unsigned, so a count gone negative is over the limit
    pub fn under(&self, limit: Limit) -> bool {
        (self.sectors() as u32) < limit.sectors && (self.ios() as u32) < limit.ios
    }
}
