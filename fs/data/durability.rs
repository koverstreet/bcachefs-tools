// SPDX-License-Identifier: GPL-2.0

//! A key's durability - how many device failures its data survives, plus one
//! - and how much of that is online: extents.c's.
//!
//! A pointer's durability is its device's - nothing for one that's gone or
//! being evacuated - but an erasure coded pointer's is its stripe's: the
//! stripe read from the stripes btree, so BkeyDurability() takes a
//! transaction, and hands its restarts back up, to the caller's loop.
//!
//! A device fails once however many of the key's pointers, or of its stripes'
//! blocks, it backs, so it counts once: the total and the online sums are
//! deduplicated across the key, separately - they pick different devices.
//!
//! The counts are BkeyDurability's u8s, summed as C's are: wrapping.

use crate::btree::bkey::{pos, AnyKeySC, BkeySC, BkeyV, BkeyVal, KeyCursor};
use sum_refinements::Form;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, TransBkey};
use crate::data::ec::format::{Stripe, StripeRedundancy};
use crate::data_structures::sort::insertion_sort_by_key;
use crate::data::extents::{BkeyDurability, ExtentPtrDecoded};
use crate::data::extents_format::{ExtentPtr, ExtentStripePtr, Reservation};
use crate::init::dev::DevsMask;
use crate::opts::IoOpts;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::ec::stripe::ptr_matches_stripe;
use crate::data::ptrs::{BkeyVPtrs, Branded, BtreePtrs, PtrMask, Ptrs, PtrsMut};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::data_structures::{inline_vec::InlineVec, array_vec::ArrayVec};
use crate::util::{rcu::{read_lock, ReadGuard}, vstructs::{Unvalidated, Validated}};
use crate::format::{Btree, MemberState, BKEY_PTRS_MAX};

impl Fs {
    /// What a copy already on @dev is worth: nothing if the device is gone or
    /// being evacuated.
    pub fn dev_durability(&self, dev: u32, rcu: &ReadGuard) -> u32 {
        self.dev_rcu(dev, rcu)
            .filter(|ca| ca.mi.state() != MemberState::evacuating)
            .map_or(0, |ca| ca.mi.durability().into())
    }

    /// What a copy on @dev will be worth once it's back: its durability,
    /// evacuating or not.
    pub fn dev_durability_desired(&self, dev: u32, rcu: &ReadGuard) -> u32 {
        self.dev_rcu(dev, rcu).map_or(0, |ca| ca.mi.durability().into())
    }

    fn dev_online(&self, dev: u32) -> bool {
        self.devs_online.test(dev as usize)
    }
}

/// Devices already counted toward a key's durability, for the total and the
/// online sums.
#[derive(Default)]
struct Seen {
    total:  DevsMask,
    online: DevsMask,
}

/// A stripe block's device, as stripe_durability() sorts them.
#[derive(Clone, Copy)]
struct StripeDev {
    dev:                u8,
    durability:         u8,
    durability_desired: u8,
    online:             bool,
}

/// What erasure coded pointer @p's stripe adds to @ret, @seen the devices
/// already counted, and to @desired_total.
///
/// The data survives losing nr_redundant of the stripe's nr_blocks devices,
/// so its total durability is the sum of the nr_redundant + 1 least durable
/// devices'. It's readable now with nr_data of them online, so its online
/// durability is the sum of the (online - nr_data + 1) least durable online
/// devices' - none with fewer than nr_data online. A device @seen has counted
/// fills its place, and isn't summed again. The desired sum is deduplicated
/// within the stripe, not by @seen: it's per pointer, for accounting.
///
fn stripe_durability(t: &TransAttempt<'_>, ec: ExtentStripePtr, ptr: &ExtentPtr, ret: &mut BkeyDurability,
                     seen: &mut Seen, desired_total: Option<&mut u32>) -> Result<StripeRedundancy, BchError> {
    let fs = t.fs();
    let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, ec.idx()), BtreeIterFlags::CACHED);
    let Some(k) = iter.peek_slot(t)? else { return Ok(StripeRedundancy::none) };
    let Some(s) = k.arm::<Stripe>() else { return Ok(StripeRedundancy::none) };

    // A stale stripe pointer gets nothing, as the stripe_ptr trigger doesn't
    // account it: else we'd report redundancy the data doesn't have
    if !ptr_matches_stripe(s, ec, ptr) {
        return Ok(StripeRedundancy::none);
    }

    stripe_key_durability(fs, s, ret, seen, desired_total)?;
    Ok(s.v().redundancy())
}

/// stripe_durability() of the stripe @s, looked up.
// not inlined: its devices and mask would be in the frame the lookup runs under
#[inline(never)]
fn stripe_key_durability(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, ret: &mut BkeyDurability, seen: &mut Seen,
                         desired_total: Option<&mut u32>) -> Result<(), BchError> {
    let v = s.v();

    // nothing allocates in the read-side section
    let mut devs = InlineVec::<StripeDev, { BKEY_PTRS_MAX as usize }>::new();
    devs.reserve(v.nr_blocks.into())?;
    {
        let rcu = read_lock();
        for sp in s.v().block_ptrs() {
            let dev = u32::from(sp.dev());
            devs.push(StripeDev {
                dev:                sp.dev(),
                durability:         fs.dev_durability(dev, &rcu) as u8,
                durability_desired: fs.dev_durability_desired(dev, &rcu) as u8,
                online:             fs.dev_online(dev),
            }).expect("pushing within reserved room doesn't allocate");
        }
    }

    stripe_devs_durability(&mut devs, v.nr_blocks, v.nr_redundant, ret, seen, desired_total);
    Ok(())
}

/// stripe_durability()'s sums, over @devs, its blocks' devices in block order
/// - left sorted.
///
/// Of devices of equal durability, the first in block order are taken first:
/// that decides which @seen counts, so it's C's order exactly.
fn stripe_devs_durability(devs: &mut [StripeDev], nr_blocks: u8, nr_redundant: u8,
                          ret: &mut BkeyDurability, seen: &mut Seen, desired_total: Option<&mut u32>) {
    // unsigned, as C's: nr_redundant past nr_blocks is damage
    let nr_data = u32::from(nr_blocks).wrapping_sub(nr_redundant.into());
    let online_count = devs.iter().filter(|d| d.online).count() as u32;

    let total_keep = u32::from(nr_redundant) + 1;
    let online_keep = online_count as i32 - nr_data as i32 + 1;
    let mut online_taken = 0u32;

    insertion_sort_by_key(devs, |d| d.durability);
    for (i, d) in devs.iter().enumerate() {
        if (i as u32) < total_keep && !seen.total.replace(d.dev.into(), true) {
            ret.total = ret.total.wrapping_add(d.durability);
        }

        if online_keep > 0 && d.online && online_taken < online_keep as u32 {
            online_taken += 1;
            if !seen.online.replace(d.dev.into(), true) {
                ret.online = ret.online.wrapping_add(d.durability);
            }
        }
    }

    if let Some(desired_total) = desired_total {
        insertion_sort_by_key(devs, |d| d.durability_desired);

        let mut desired_seen = DevsMask::default();
        for d in devs.iter().take(total_keep as usize) {
            if !desired_seen.replace(d.dev.into(), true) {
                *desired_total += u32::from(d.durability_desired);
            }
        }
    }
}

/// A pointer's durability: none for a cached one, its stripe's for an
/// erasure coded one.
pub fn extent_ptr_durability(t: &TransAttempt<'_>, p: &ExtentPtrDecoded) -> Result<u32, BchError> {
    if p.ptr.cached() {
        return Ok(0);
    }

    let fs = t.fs();
    let Some(ec) = p.ec else {
        return Ok(fs.dev_durability(p.ptr.dev().into(), &read_lock()));
    };

    let mut d = BkeyDurability::default();
    stripe_durability(t, ec, &p.ptr, &mut d, &mut Seen::default(), None)?;
    Ok(d.total.into())
}

/// A reservation's: no pointers, but a replica count - all of it online, a
/// claim on free space.
fn reservation_durability(k: AnyKeySC<'_, Unvalidated>) -> Option<BkeyDurability> {
    let nr = k.arm::<Reservation>()?.v().nr_replicas;
    Some(BkeyDurability {
        online:          nr,
        total:           nr,
        nr_overwritable: nr,
        nr_replicas:     nr,
        replicas:        nr,
        min_durability:  u8::MAX,
        ..Default::default()
    })
}

/// The counts of @p's that need no device: its pointer, replicas, and how
/// much is compressed.
fn count_ptr(ret: &mut BkeyDurability, p: &ExtentPtrDecoded) {
    let real = u8::from(u32::from(p.ptr.dev()) != MEMBER_INVALID);
    let compressed = p.crc.is_compressed();

    ret.nr_ptrs = ret.nr_ptrs.wrapping_add(real);
    ret.nr_replicas = ret.nr_replicas.wrapping_add(real);
    ret.replicas = ret.replicas.wrapping_add(1).wrapping_add(p.ec.map_or(0, |ec| ec.redundancy()));
    ret.nr_overwritable = ret.nr_overwritable.wrapping_add(u8::from(!compressed));
    if compressed {
        ret.sectors_compressed = ret.sectors_compressed.wrapping_add(p.crc.compressed_size);
    }
}

/// A key's durability and whether it can be read, in whichever form it's
/// held, of any type - and for durability_safe(), in any state.
pub trait BkeyVDurability: BkeyV {
    /// Its durability, total and online - each device counted once - with its
    /// replica and pointer counts, the per-pointer sum of desired durability
    /// (acct) and the least of it (min_durability, an evacuating device's
    /// none). Its stripes are looked up in @t.
    fn durability(&self, t: &TransAttempt<'_>) -> Result<BkeyDurability, BchError>
    where Self::Holds: BkeyVal<State = Validated>
    {
        let key = self.as_sc();
        if let Some(r) = reservation_durability(key.untyped().into()) {
            return Ok(r);
        }

        let mut ret = BkeyDurability { min_durability: u8::MAX, ..Default::default() };
        let Some(k) = key.arm::<Ptrs>() else { return Ok(ret) };
        let fs = t.fs();
        let mut seen = Seen::default();

        // not a for: into_iter() would move the iterator, 160 bytes, to a
        // second slot of the frame its stripes are looked up under
        let mut iter = k.ptrs_decoded(fs);
        while let Some(d) = iter.next() {
            let p = &d.p;
            if p.ptr.cached() {
                continue;
            }
            count_ptr(&mut ret, p);

            let dev = u32::from(p.ptr.dev());
            let mut desired = 0;

            if let Some(ec) = p.ec {
                // its stripe's, even as a MEMBER_INVALID placeholder
                let r = stripe_durability(t, ec, &p.ptr, &mut ret, &mut seen, Some(&mut desired))?;
                ret.stripes_deciding  |= r == StripeRedundancy::decide;
                ret.stripes_lowering |= r == StripeRedundancy::lower;
            } else if dev != MEMBER_INVALID {
                let rcu = read_lock();
                let cur = fs.dev_durability(dev, &rcu) as u8;
                desired = fs.dev_durability_desired(dev, &rcu);

                if !seen.total.replace(dev as usize, true) {
                    ret.total = ret.total.wrapping_add(cur);
                }
                if fs.dev_online(dev) && !seen.online.replace(dev as usize, true) {
                    ret.online = ret.online.wrapping_add(cur);
                }
            }

            ret.acct = ret.acct.wrapping_add(desired as u8);
            let d_min = if p.ec.is_none() && fs.dev_bad_or_evacuating(dev, &read_lock()) { 0 } else { desired };
            ret.min_durability = u32::from(ret.min_durability).min(d_min) as u8;
        }
        Ok(ret)
    }

    /// durability() without the stripe lookups, so without a transaction: an
    /// erasure coded pointer counts as its redundancy plus one, and online
    /// isn't counted. For reserving space to rewrite a key: tolerates
    /// bad pointers.
    fn durability_safe(&self, fs: &Fs) -> BkeyDurability
        where for<'b> BkeySC<'b, Self::Holds>: Into<AnyKeySC<'b, Unvalidated>>
    {
        let key: AnyKeySC<'_, Unvalidated> = self.as_sc().into();
        if let Some(r) = reservation_durability(key) {
            return r;
        }

        let mut ret = BkeyDurability { min_durability: u8::MAX, ..Default::default() };
        let Some(k) = key.arm::<Ptrs>() else { return ret };
        let rcu = read_lock();

        for d in k.ptrs_decoded(fs) {
            let p = &d.p;
            if p.ptr.cached() {
                continue;
            }
            count_ptr(&mut ret, p);

            let dev = u32::from(p.ptr.dev());
            if let Some(ec) = p.ec {
                ret.total = ret.total.wrapping_add(ec.redundancy()).wrapping_add(1);
            } else if dev != MEMBER_INVALID {
                let d = fs.dev_rcu(dev, &rcu).map_or(1, |ca| ca.mi.durability());
                ret.total = ret.total.wrapping_add(d);
            }
        }
        ret
    }

    /// A btree node pointer's durability, total and online - each pointer's
    /// device counted, unlike a data key's, as often as it's pointed to:
    fn btree_ptr_durability(&self, fs: &Fs) -> BkeyDurability
    where Self: BkeyV<Holds = BtreePtrs>
    {
        let mut ret = BkeyDurability::default();
        let rcu = read_lock();

        for ptr in self.ptrs(fs) {
            let dev = u32::from(ptr.dev());
            if !ptr.cached() && dev != MEMBER_INVALID {
                let d = fs.dev_durability(dev, &rcu) as u8;
                if fs.dev_online(dev) {
                    ret.online = ret.online.wrapping_add(d);
                }
                ret.total = ret.total.wrapping_add(d);
            }
        }
        ret
    }

    /// Whether any of it can be read: a pointer not cached, to a device or
    /// with a stripe.
    fn can_read(&self, fs: &Fs) -> bool
    where Self::Holds: BkeyVal<State = Validated>
    {
        self.as_sc().arm::<Ptrs>().is_some_and(|k| {
            k.ptrs_decoded(fs).any(|d| {
                !d.p.ptr.cached() &&
                    (u32::from(d.p.ptr.dev()) != MEMBER_INVALID || d.p.ec.is_some())
            })
        })
    }
}

impl<K: BkeyV> BkeyVDurability for K {}

// ── dropping what isn't needed ───────────────────────────────────────────

/// Of @k's pointers in @mask, by index, the ones it can do without, dropped
/// (@kill) or made cached. Each is tried
/// on a copy, the whole key's online durability recomputed - a per-pointer
/// delta can't count devices pointers share. Either renumbers the pointers,
/// so @k comes back unbranded.
pub fn drop_extra_durability<'id, 'a, 't, C: KeyCursor>(t: &TransAttempt<'_>, opts: &IoOpts,
                                                        k: Branded<'id, TransBkey<'a, 't, PtrsMut, C>>,
                                                        mask: PtrMask<'id>, kill: bool)
    -> Result<TransBkey<'a, 't, PtrsMut, C>, BchError>
{
    if mask.is_empty() {
        return Ok(k.into_inner());
    }
    let fs = t.fs();
    let mut n = k.adopt(fs, t.bkey_make_mut_noupdate(k.key())?);
    let mut ptrs_kill = k.none();

    for (i, bit) in mask.iter() {
        let ptr = n.ptrs_mut(fs).nth(i).expect("a mask's pointer, within its key's");
        if ptr.cached() {
            continue;
        }
        ptr.set_cached(true);

        if n.key().durability(t)?.online >= opts.data_replicas {
            ptrs_kill |= bit;
        } else {
            n.ptrs_mut(fs).nth(i).expect("a mask's pointer, within its key's").set_cached(false);
        }
    }

    Ok(if kill {
        k.drop_ptrs_mask(fs, ptrs_kill)
    } else {
        k.set_ptrs_cached_mask(fs, opts, ptrs_kill)
    })
}

/// Of @k's pointers in @mask, the stripe_ptrs it can do without, dropped -
/// tried on a copy, as drop_extra_durability().
/// The devices are gathered first: dropping a stripe_ptr moves the entries.
pub fn drop_extra_ec_durability<'id>(t: &TransAttempt<'_>, opts: &IoOpts,
                                     k: &mut Branded<'id, TransBkey<'_, '_, PtrsMut, impl KeyCursor>>,
                                     mask: PtrMask<'id>)
    -> Result<(), BchError>
{
    if mask.is_empty() {
        return Ok(());
    }
    let fs = t.fs();
    let devs: ArrayVec<u32, { BKEY_PTRS_MAX as usize }> =
        k.ptrs_in(fs, mask).map(|p| u32::from(p.dev())).collect();

    for dev in devs {
        let mut n = t.bkey_make_mut_noupdate(k.key())?;
        n.drop_ec(fs, dev);

        if n.as_sc().durability(t)?.online >= opts.data_replicas {
            k.drop_ec(fs, dev);
        }
    }
    Ok(())
}

// ── C's ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A block on @dev, of @durability - @desired once it's back - online or
    /// not.
    fn dev(dev: u8, durability: u8, desired: u8, online: bool) -> StripeDev {
        StripeDev { dev, durability, durability_desired: desired, online }
    }

    /// stripe_devs_durability() of @devs, a fresh key's first stripe: its
    /// total, online and desired durability.
    fn sums(mut devs: std::vec::Vec<StripeDev>, nr_redundant: u8, seen: &mut Seen) -> (u8, u8, u32) {
        let mut ret = BkeyDurability::default();
        let mut desired = 0;
        let nr_blocks = devs.len() as u8;
        stripe_devs_durability(&mut devs, nr_blocks, nr_redundant, &mut ret, seen, Some(&mut desired));
        (ret.total, ret.online, desired)
    }

    #[test]
    fn redundancy_plus_one() {
        // 4+2, every device durability 1 and online: survives two failures
        let devs = (0..6).map(|i| dev(i, 1, 1, true)).collect();
        assert_eq!(sums(devs, 2, &mut Seen::default()), (3, 3, 3));
    }

    #[test]
    fn online_counts_what_can_be_read_now() {
        // one of six offline: one failure from unreadable now, two in all
        let devs = (0..6).map(|i| dev(i, 1, 1, i != 3)).collect();
        assert_eq!(sums(devs, 2, &mut Seen::default()), (3, 2, 3));

        // fewer than nr_data online: none of it readable now
        let devs = (0..6).map(|i| dev(i, 1, 1, i < 3)).collect();
        assert_eq!(sums(devs, 2, &mut Seen::default()).1, 0);
    }

    #[test]
    fn least_durable_devices_sum() {
        // the three least durable of 2,1,2,1,1,2
        let devs = [2, 1, 2, 1, 1, 2].iter().enumerate()
            .map(|(i, &d)| dev(i as u8, d, d, true)).collect();
        assert_eq!(sums(devs, 2, &mut Seen::default()).0, 3);
    }

    #[test]
    fn a_device_counts_once() {
        // two blocks on dev 0, among the three least durable: it fails once
        let devs = vec![dev(0, 1, 1, true), dev(0, 1, 1, true), dev(1, 1, 1, true), dev(2, 1, 1, true)];
        assert_eq!(sums(devs, 2, &mut Seen::default()), (2, 2, 2));
    }

    #[test]
    fn devices_another_stripe_counted_fill_their_place() {
        // dev 1 counted already, by another of the key's pointers: it still
        // takes its place among the least durable, and isn't summed again
        let mut seen = Seen::default();
        seen.total.set(1, true);
        seen.online.set(1, true);
        let devs = (0..4).map(|i| dev(i, 1, 1, true)).collect();
        let (total, online, desired) = sums(devs, 1, &mut seen);
        assert_eq!((total, online), (1, 1));
        assert_eq!(desired, 2, "desired is per pointer - not deduplicated by @seen");
    }

    #[test]
    fn equal_durability_in_block_order() {
        // A and C online, B not; nr_data 2, so one online place: A's, the
        // first in block order - and with A counted already, none summed
        let mut seen = Seen::default();
        seen.online.set(0, true);
        let devs = vec![dev(0, 1, 1, true), dev(1, 1, 1, false), dev(2, 1, 1, true)];
        let (total, online, _) = sums(devs, 1, &mut seen);
        assert_eq!(online, 0, "the online place is A's, not C's");
        assert_eq!(total, 2, "A and B, the first two");
    }

    #[test]
    fn desired_by_desired_durability() {
        // an evacuating device: worth nothing now, its durability once back
        let devs = vec![dev(0, 0, 2, true), dev(1, 1, 1, true), dev(2, 1, 1, true)];
        let (total, _, desired) = sums(devs, 1, &mut Seen::default());
        assert_eq!(total, 1, "now: the evacuating device's 0, and a 1");
        assert_eq!(desired, 2, "back: the two 1s, the least desired");
    }
}
