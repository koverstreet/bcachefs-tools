// SPDX-License-Identifier: GPL-2.0

//! Device selection for allocation - foreground.c's: which devices a write's
//! copies go to, in what order.
//!
//! A DevStripeState is a round robin over the devices - a write point's,
//! the journal's, a stripe head's: a clock hand per device, the smallest
//! allocated from, each allocation adding the inverse of the device's free
//! space, so the round robin favours free space. Hands are rescaled before
//! they can overflow; a device joining the set starts at the least hand of
//! the rest, not at 0, where it would win every comparison till it caught up.
//!
//! The candidates' order puts failure domains first - devices whose domain
//! holds the fewest copies already chosen, so copies spread across domains;
//! for erasure coding, a device sharing a chosen block's domain is excluded -
//! then the devices placement requires (capacity.rs's Placement: free space
//! lopsided enough that a device only fills if every write puts a copy on
//! it), then the clock hands.

use crate::data_structures::sort::insertion_sort_by_key;
use crate::alloc::{buckets::DevUsage, disk_groups::ChosenDomains, foreground::{AllocRequest, DevAllocList, Watermark}};
use crate::debug::trace::events;
use crate::format::REPLICAS_MAX;
use crate::fs::{Dev, Fs};
use crate::init::dev::DevsMask;
use crate::os::kernel::likely;
use crate::sb::members_format::MEMBERS_MAX;
use crate::util::{projections::VolatilePeek, rcu::{read_lock, ReadGuard}};
use core::ops::Deref;
use cstruct_macros::{MaybeZeroable, Publish, VolatileValue};

/*
 * Per-(write_point, target) WFQ state: next_alloc[i] is the virtual time at
 * which device i should next be served. The smallest hand wins; the per-pick
 * increment is 1/free_space[i], so devs with more free space win more often -
 * the proportional bias is in the increment size.
 *
 * cached_devs records which dev mask the next_alloc values are valid for.
 * On mask change (target switch, rw_devs change, write_point recycled to a
 * different stream) we bump newly-included devs to min(next_alloc[i] of devs
 * that were already in scope), so they join at "current virtual time" rather
 * than at 0 - which would otherwise win every comparison until catching up
 * to the rest of the hands, starving the other devs in the meantime.
 */
#[derive(Clone, Copy, MaybeZeroable)]
pub struct DevStripeState {
    pub next_alloc: [u64; MEMBERS_MAX as usize],
    pub cached_devs: DevsMask,
}

/// Where copies have to go, when free space is lopsided enough that it
/// decides how much fits: recomputed with the reservation caches - from
/// what it was, for hysteresis - and read without the lock by the
/// allocator, as a placement preference - see dev_alloc_required().
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct Placement {
    /* at n replicas, the devices every such allocation has to use: none
     * unless placement decides how much fits */
    pub placement_required: [RequiredDevs; REPLICAS_MAX as usize],
}

/// The devices placement requires at some count of replicas: some of the
/// REPLICAS_MAX - 1 with the most free space - see DevFreeDist::required().
#[derive(Clone, Copy, Default, MaybeZeroable, VolatileValue)]
pub struct RequiredDevs {
    nr:   u32,
    devs: [u32; REPLICAS_MAX as usize - 1],
}

impl RequiredDevs {
    pub fn push(&mut self, dev: u32) {
        self.devs[self.nr as usize] = dev;
        self.nr += 1;
    }
}

impl Deref for RequiredDevs {
    type Target = [u32];

    fn deref(&self) -> &[u32] {
        &self.devs[..self.nr as usize]
    }
}

const HAND_RESCALE: u64 = 1 << 62;    /* rescale past this */
const HAND_MAX: u64     = 1 << 56;    /* the most, after a rescale */
const HAND_INV: u64     = 1 << 52;    /* the most an allocation adds: no free space */

impl DevStripeState {
    /// @devs the devices it's choosing between: those new to it join at the
    /// least hand of the rest - raised to it, never lowered, so one rejoining
    /// keeps its history, and doesn't win every tie while its siblings starve.
    fn sync(&mut self, devs: &DevsMask) {
        if likely(self.cached_devs == *devs) {
            return;
        }

        let mut added = *devs;
        added &= !self.cached_devs;
        if let Some(min) = devs.iter_ones().filter(|&i| !added[i]).map(|i| self.next_alloc[i]).min() {
            for i in added.iter_ones() {
                self.next_alloc[i] = self.next_alloc[i].max(min);
            }
        }
        self.cached_devs = *devs;
    }

    /// The hands brought down before they overflow: by as much as takes the
    /// lowest nonzero to 0, or as takes the highest to HAND_MAX, whichever's
    /// more. Hands of devices rarely tried - a target's fallback - can be far
    /// apart, and one at 0 has lost its history.
    #[cold]
    fn rescale(&mut self) {
        let scale_max = self.next_alloc.iter().copied().filter(|&v| v != 0).min().unwrap_or(u64::MAX);
        let scale_min = self.next_alloc.iter().map(|&v| v.saturating_sub(HAND_MAX)).max().unwrap_or(0);
        let scale = scale_min.max(scale_max);

        for v in &mut self.next_alloc {
            *v = v.saturating_sub(scale);
        }
    }

    /// An allocation from @ca, its usage @usage: its hand advanced by the
    /// inverse of its free space.
    pub fn increment(&mut self, ca: &Dev, usage: &DevUsage) {
        let free = ca.free_buckets_at(usage, Watermark::normal);
        let v = &mut self.next_alloc[usize::from(ca.dev_idx)];

        *v = v.saturating_add(if free != 0 { HAND_INV / free } else { HAND_INV });
        if *v > HAND_RESCALE {
            self.rescale();
        }
    }

    /// @devs into @ret, ordered for allocation: by @domain_key, then those
    /// @required, then the hands - ties as they came, by device index.
    fn alloc_list(&mut self, devs: &DevsMask, domain_key: impl Fn(usize) -> u64,
                  required: Option<&RequiredDevs>, ret: &mut DevAllocList) {
        self.sync(devs);

        ret.clear();
        ret.extend(devs.iter_ones().map(|i| i as u8));
        insertion_sort_by_key(ret, |&d| {
            let not_required = required.is_some_and(|r| !r.contains(&u32::from(d)));
            let d = usize::from(d);
            (domain_key(d), not_required, self.next_alloc[d], d)
        });
    }
}

impl AllocRequest<'_, '_> {
    /// The devices placement requires of it - dev_alloc_required()'s - read
    /// now: None if none are.
    pub fn devs_required(&self) -> Option<RequiredDevs> {
        self.devs_required.map(VolatilePeek::get)
    }

    /// Whether taking a partial bucket on @dev leaves the copies still to
    /// place enough for the devices placement requires: the order is enough
    /// for fresh buckets, but partial ones are first come first served.
    pub(crate) fn required_leaves_room(&self, dev: u32) -> bool {
        let Some(required) = self.devs_required() else { return true };
        if required.contains(&dev) {
            return true;
        }
        let nr_required = required.iter().filter(|&&i| self.devs_may_alloc[i as usize]).count() as u32;
        u32::from(self.nr_replicas).wrapping_sub(self.nr_effective) > nr_required
    }
}

impl Fs {
    /// For erasure coding, failure domains are a hard requirement: the devices
    /// @req may allocate from that share one with a chosen block, excluded -
    /// as each block's chosen, which changes what the next must avoid. The
    /// failure domains chosen, returned.
    pub(crate) fn domain_exclude(&self, req: &mut AllocRequest, rcu: &ReadGuard) -> ChosenDomains {
        let chosen = ChosenDomains::new(self, &req.devs_chosen, rcu);
        if req.bits.failure_domains_required() {
            let may = req.devs_may_alloc;
            for i in may.iter_ones().filter(|&i| chosen.key(self, i, rcu) != 0) {
                req.devs_may_alloc.set(i, false);
            }
        }
        chosen
    }

    /// @req's devs_sorted: its devs_may_alloc, in the order to allocate from
    /// them, @stripe's hands breaking ties.
    pub fn dev_alloc_list(&self, stripe: &mut DevStripeState, req: &mut AllocRequest) {
        let rcu = read_lock();
        let chosen = self.domain_exclude(req, &rcu);
        let required = req.devs_required();
        stripe.alloc_list(&req.devs_may_alloc, |d| chosen.key(self, d, &rcu), required.as_ref(),
                          &mut req.devs_sorted);
    }

    /// The devices a replicated write of @req's has to put a copy on: when
    /// free space is lopsided enough at its count of copies that a device
    /// only fills if every write puts one on it - see DevFreeDist::required()
    /// - striping sometimes skipping it spends space reservations promised,
    /// and the last of it gets written degraded. Only when that can change a
    /// decision: @req may use one of them, and has more devices to choose
    /// from than copies left to place. Not for erasure coding, whose
    /// nr_replicas is a block count.
    pub(crate) fn dev_alloc_required(&self, req: &AllocRequest) -> Option<&VolatilePeek<RequiredDevs>> {
        let n = u32::from(req.nr_replicas);

        if req.bits.ec() || !(2..=REPLICAS_MAX).contains(&n) {
            return None;
        }

        let required = &self.capacity.sectors_available_lock.placement_required[n as usize - 1];
        let may = &req.devs_may_alloc;
        (required.get().iter().any(|&d| may[d as usize]) &&
         may.count_ones() as u32 > n.wrapping_sub(req.nr_effective)).then_some(required)
    }

    /// An allocation of @req's made on @dev while placement was restricted,
    /// @have its copies before it: counted, and traced - which builds its
    /// message in a printbuf, so not under a spinlock.
    pub(crate) fn placement_restricted_count(&self, req: &AllocRequest, dev: u32, have: u32) {
        let Some(required) = req.devs_required() else { return };

        self.event_inc_trace(events::bucket_alloc_placement_restricted, |out| {
            write!(out, "{} replicas, have {have}, allocated on dev {dev} ({}), required:", req.nr_replicas,
                   if required.contains(&dev) { "required" } else { "not required" });

            let rcu = read_lock();
            for &i in required.iter() {
                match self.dev_rcu(i, &rcu) {
                    Some(ca) => write!(out, " {i} ({})", ca.name()),
                    None     => write!(out, " {i} ((missing))"),
                };
            }
        });
    }

    /// The journal's: @devs ordered for allocation, spread by @chosen.
    pub(crate) fn dev_alloc_list_devs(&self, stripe: &mut DevStripeState, devs: &DevsMask,
                                      chosen: &ChosenDomains, ret: &mut DevAllocList) {
        let rcu = read_lock();
        stripe.alloc_list(devs, |d| chosen.key(self, d, &rcu), None, ret);
    }
}
