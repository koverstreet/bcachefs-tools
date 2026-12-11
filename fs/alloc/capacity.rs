// SPDX-License-Identifier: GPL-2.0

//! A filesystem's capacity, which devices the allocator writes to, and the
//! free space reservations are made against.
//!
//! Capacity is what the rw devices with durability hold, less what's
//! reserved: each device's reserved_sectors, which the allocator won't hand
//! out, so reservations and free space run out together - their sum is
//! c->capacity.reserved. recalc_capacity() recomputes it all, under
//! state_lock, whenever the devices change.
//!
//! A device the allocator writes to is in c->allocator.rw_devs[] for each
//! data type it takes. Going read-only, it leaves them, its open buckets are
//! stopped, and the writes still in flight to it are waited out.
//!
//! Free space is counted by the replica count it's placeable at: n copies
//! go to n devices, so lopsided devices place less than they hold
//! (DevFreeDist). Reservations are made in a slot per count, against the
//! global caches in sectors_available and, in front of them, each CPU's -
//! the fastpath, a cmpxchg on this CPU's. When a cache runs short, it
//! refills from the global ones; when they do, a recompute, under
//! sectors_available_lock, zeroes every CPU's cache, recomputes free space,
//! and recomputes the placement: the devices a write at n replicas has to
//! use when free space is lopsided enough that where copies go decides how
//! much fits. What the caches hand out is capped by how far allocation can
//! go before that could change. A commit charges what it adds to usage to
//! its reservation (account_disk_usage_change()); the write puts
//! the rest.
//!
//! FsCapacity is made by its Init and freed by its drop: its locks, and
//! the per-cpu counters, whose online reservations must all be put by then.

use core::cell::Cell;
use core::ops::Deref;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::alloc::buckets::FsUsageBase;
use crate::alloc::dev_select::{Placement, PlacementMut, RequiredDevs};
use crate::alloc::foreground::{OpenBucketFlag, Watermark};
use crate::alloc::accounting;
use crate::btree::iter::TransAttempt;
use crate::opts::IoOpts;
use crate::posix::dirent_format::DIRENT_NAME_MAX;
use crate::util::errno::Errno;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{DataType, WriteDegradedAction};
use crate::fs::{Dev, Fs, FsFlag, StateLockWrite};
use crate::init::error::trans_inconsistent;
use crate::locking::{Locked, PercpuRwsemNoio, SpinLockIrq};
use crate::os::{kernel::unlikely, percpu::{Counters, CpuGuard, PerCpu, PerCpuRef}};
use crate::util::atomic::try_update;
use crate::util::log::Log;
use crate::util::place::Placed;
use crate::util::projections::Volatile;
use crate::util::rcu::{read_lock, ReadGuard};
use crate::util::sleep::Sleep;
use crate::util::{HumanReadable, Printbuf};
use crate::{new_lock, percpu_field};
use cstruct_macros::{stable_enum, Init, MaybeZeroable, TypeInfo};
use pin_init::{pin_data, pinned_drop};

/* capacity.pcpu's counters: each CPU's a delta, summed over them */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo, Counters)]
pub struct FsCapacityCounters {
    pub usage: FsUsageBase,
    /* Indexed by disk_res_slot(); physical sectors, not data size */
    pub online_reserved: [u64; REPLICAS_MAX],
}

#[derive(MaybeZeroable, TypeInfo)]
pub struct FsCapacityPcpu {
    pub counters: FsCapacityCounters,
    /*
     * The reservation caches, by disk_res_slot(): slots, each changed by
     * its own CPU and reset by a recompute's
     */
    pub sectors_available: [Volatile<u64>; REPLICAS_MAX],
}

/// See alloc/capacity.rs.
#[pin_data(PinnedDrop)]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsCapacity {
    /* sectors: recalc_capacity()'s, under state_lock, read without it */
    pub capacity: Volatile<u64>,
    pub reserved: Volatile<u64>,

    /*
     * When capacity _decreases_ (due to a disk being removed), we
     * increment capacity_gen - this invalidates outstanding reservations
     * and forces them to be revalidated
     */
    pub capacity_gen: u32,
    pub bucket_size_max: Volatile<u32>,

    pub sectors_available: [AtomicU64; REPLICAS_MAX],

    /* the reservation caches' recompute, and the placement it decides */
    #[pin]
    #[init(new_lock!((), ::pin_init::zeroed(), "FsCapacity::sectors_available_lock"))]
    pub sectors_available_lock: Locked<SpinLockIrq, (), Placement>,

    #[init(PerCpu::init())]
    pub pcpu: PerCpu<FsCapacityPcpu>,

    #[pin]
    #[init(new_lock!((), "FsCapacity::mark_lock"))]
    pub mark_lock: Placed<PercpuRwsemNoio, MarkLockAt>,
}

/// mark_lock's place, for what it covers to name.
pub type MarkLockAt = crate::at!(FsCapacity.mark_lock);

/// @ca's reserve, of @capacity: enough to refill every reserve from scratch,
/// twice over - copygc spends its whole reserve in one go, then runs again
/// against what that freed - or its share of the copygc reserve, by
/// capacity, not bucket count, as bucket sizes can differ; whichever is
/// more, and never more than the device.
fn dev_reserved_sectors(ca: &Dev, gc_reserve: u64, capacity: u64) -> u64 {
    let dev_sectors = ca.capacity_sectors();

    let alloc_reserve = (ca.buckets_reserved(Watermark::normal) +
                         3)                         // btree, copygc, rebalance write points
        * u64::from(ca.mi.get().bucket_size) * 2;

    let gc_share = match capacity {
        0 => 0,
        _ => (u128::from(gc_reserve) * u128::from(dev_sectors) / u128::from(capacity)) as u64,
    };

    alloc_reserve.max(gc_share).min(dev_sectors)
}

pub(crate) fn recalc_capacity(fs: &Fs) {
    fs.state_lock.assert_held_any();

    let rcu = read_lock();

    // the total first: the copygc reserve is shared out against it
    let capacity: u64 = fs.devs_rcu(&rcu).filter(|ca| ca.has_capacity()).map(|ca| ca.capacity_sectors()).sum();

    let gc_reserve = match fs.opts.gc_reserve_bytes.get() {
        0 => capacity * u64::from(fs.opts.gc_reserve_percent.get()) / 100,
        b => b >> 9,
    }.min(capacity);

    let (mut reserved, mut bucket_size_max, mut all_devs_rw) = (0, 0, true);
    for ca in fs.devs_rcu(&rcu) {
        all_devs_rw &= ca.is_rw();

        let r = ca.has_capacity().then(|| dev_reserved_sectors(ca, gc_reserve, capacity));
        ca.reserved_sectors.set(r.unwrap_or(0));
        if let Some(r) = r {
            reserved += r;
            bucket_size_max = bucket_size_max.max(u32::from(ca.mi.get().bucket_size));
        }
    }
    drop(rcu);

    // Cached: every reservation that comes up short asks, and only this
    // changes it
    fs.flags.set(FsFlag::all_devs_rw, all_devs_rw);

    #[cfg(kernel)]
    if let Some(sb) = fs.vfs_super() {
        sb.set_ra_pages(fs_ra_pages(fs) as _);
    }

    fs.capacity.reserved.set(reserved);
    fs.capacity.capacity.set(capacity - reserved);
    fs.capacity.bucket_size_max.set(bucket_size_max);

    fs.disk_reservation_caches_invalidate();

    // anyone waiting for buckets
    fs.alloc_wake_all();
}

/// Pages to read ahead: each device's dev_readahead, or the VM's default.
#[cfg(kernel)]
pub(crate) fn fs_ra_pages(fs: &Fs) -> usize {
    let per_dev = (fs.opts.dev_readahead.get() >> kernel::page::PAGE_SHIFT) as usize;
    let rcu = read_lock();
    let online = |ca: &Dev| !ca.disk_sb.bdev.get().is_null();
    match fs.devs_rcu(&rcu).filter(|ca| online(ca)).count() * per_dev {
        // VM_READAHEAD_PAGES
        0 => (128 << 10) >> kernel::page::PAGE_SHIFT,
        n => n,
    }
}

impl Fs {
    /// Whether data on @dev is on space capacity counts (recalc_capacity()):
    /// a device that has_capacity() - not one that's gone, whose data needs
    /// new space.
    pub fn dev_in_capacity(&self, dev: u32, rcu: &ReadGuard) -> bool {
        self.dev_rcu(dev, rcu).is_some_and(Dev::has_capacity)
    }

    /// The smallest rw device's capacity, in sectors - U64_MAX with none.
    pub fn min_rw_member_capacity(&self) -> u64 {
        let rcu = read_lock();
        self.rw_devs_rcu(&rcu).map(|ca| ca.mi.get().nbuckets * u64::from(ca.mi.get().bucket_size)).min().unwrap_or(u64::MAX)
    }
}

/// @ca in or out of rw_devs[]: every rw device takes free; cached, the
/// user data of a device of durability 0; the rest, what it allows, with
/// durability.
fn dev_allocator_set_rw(fs: &Fs, ca: &Dev, rw: bool) {
    let allowed = |t: DataType| ca.mi.get().data_allowed.contains(t.into());

    for (t, devs) in fs.allocator.rw_devs.iter() {
        let data_type_rw = rw && match t {
            DataType::free   => true,
            DataType::cached => allowed(DataType::user) && ca.mi.get().durability == 0,
            _                                 => allowed(t) && ca.mi.get().durability != 0,
        };
        devs.set_aliased(ca.dev_idx.into(), data_type_rw);
    }

    let n = fs.allocator.rw_devs_change_count.get();
    fs.allocator.rw_devs_change_count.set(n.wrapping_add(1));
}

impl Fs {
    /// Device @dev, if there is one, in or out of rw_devs[].
    pub fn dev_allocator_set_rw(&self, dev: u32, rw: bool) {
        if let Some(ca) = self.dev_rcu(dev, &read_lock()) {
            dev_allocator_set_rw(self, ca, rw);
        }
    }
}

/// Whether an open bucket on @ca is a write point's - not on the partial
/// list, which doesn't keep writes in flight.
fn dev_has_open_write_point(fs: &Fs, ca: &Dev) -> bool {
    fs.allocator.open_buckets.iter().any(|ob| {
        let id = ob.id();
        id.valid() && id.dev() == ca.dev_idx && !ob.flags.get(OpenBucketFlag::ON_PARTIAL_LIST)
    })
}

impl Fs {
    /// @ca going read-only: out of rw_devs[], capacity recomputed without it, its
    /// open buckets stopped, and the writes still in flight to it waited for.
    pub fn dev_allocator_remove(&self, ca: &Dev) {
        self.state_lock.assert_held_any();

        dev_allocator_set_rw(self, ca, false);
        recalc_capacity(self);

        self.open_buckets_stop(Some(ca), false);

        // allocations blocked: the device can no longer be allocated from, and
        // capacity has changed
        self.alloc_wake_all();
        // a journal reservation waiting on space: there may be no devices left
        // to allocate from
        self.journal.wake_async_wait();

        let Ok(()) = self.allocator.open_buckets_events.wait_until(Sleep::UNINTERRUPTIBLE,
            || (!dev_has_open_write_point(self, ca)).then_some(()));
    }
}

impl StateLockWrite<'_> {
    pub fn dev_allocator_add(&self, ca: &Dev) {
        dev_allocator_set_rw(self.fs(), ca, true);
    }
}

const RESERVE_FACTOR: u32 = 6;

#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
pub struct FsUsageShort {
    pub capacity: u64,
    pub used: u64,
    pub free: u64,
}

/// @r, and the margin charged on top of a reservation.
fn reserve_factor(r: u64) -> u64 {
    r + (r.next_multiple_of(1 << RESERVE_FACTOR) >> RESERVE_FACTOR)
}

/// reserve_factor()'s inverse: what's free, less the margin.
fn avail_factor(r: u64) -> u64 {
    (r << RESERVE_FACTOR) / ((1 << RESERVE_FACTOR) + 1)
}

impl Fs {
    /// Sectors in use by kind, every CPU's count summed.
    pub fn usage_base(&self) -> FsUsageBase {
        percpu_field!(self.capacity.pcpu.get(), counters.usage).sum_nonnegative()
    }

    /// Sectors reserved for writes in flight, every CPU's count summed.
    pub fn online_reserved(&self) -> u64 {
        percpu_field!(self.capacity.pcpu.get(), counters.online_reserved).sum_nonnegative().iter().sum()
    }

    /// Capacity, and how much of it is used and free, in sectors.
    pub fn usage_read_short(&self) -> FsUsageShort {
        let _mark = self.mark_lock().read();
        // one sweep over the CPUs, for both
        let b = percpu_field!(self.capacity.pcpu.get(), counters).sum_nonnegative();

        // wrapping: nothing keeps hidden below capacity
        let capacity = self.capacity.capacity.get().wrapping_sub(b.usage.hidden);
        let data     = b.usage.data + b.usage.btree;
        // outstanding reservations are counted by replicas; all of them
        let reserved = b.usage.reserved + b.online_reserved.iter().sum::<u64>();
        let used     = capacity.min(data + reserve_factor(reserved));

        FsUsageShort { capacity, used, free: capacity - used }
    }

    pub fn statfs(&self, opts: &IoOpts) -> Statfs {
        let usage = self.usage_read_short();
        let block_bytes = self.block_bytes();
        let shift = block_bytes.ilog2() - 9;

        // Inodes as 256 bytes each - 144 to 160 is typical, since bi_dir and
        // bi_dir_offset, which shouldn't have been varints
        let avail_inodes = (usage.capacity - usage.used) << 1;

        // A reservation at the inode's replica count, from placeable space -
        // whole free buckets - which applications size fallocate() from; and
        // never more than capacity less used
        let nr_replicas = (opts.data_replicas as usize).clamp(1, REPLICAS_MAX);
        let placeable = self.sectors_placeable().eventual[nr_replicas - 1];
        let avail = avail_factor(usage.free).min(placeable) / nr_replicas as u64;

        Statfs {
            bsize:   block_bytes,
            blocks:  usage.capacity >> shift,
            bfree:   usage.free >> shift,
            bavail:  avail >> shift,
            files:   accounting::nr_inodes(self) + avail_inodes,
            ffree:   avail_inodes,
            namelen: DIRENT_NAME_MAX,
        }
    }
}

pub struct Statfs {
    pub bsize:   u64,
    pub blocks:  u64,
    pub bfree:   u64,
    pub bavail:  u64,
    pub files:   u64,
    pub ffree:   u64,
    pub namelen: u32,
}

/// The usage a committing transaction changes, under mark_lock: added to this
/// CPU's, and an increase charged to its disk reservation, @res - any it
/// doesn't cover taken off the reservation caches, and warned of once.
pub(crate) fn account_disk_usage_change(t: &TransAttempt<'_, '_>, res: Option<&DiskReserved>) {
    static WARNED: AtomicBool = AtomicBool::new(false);

    let fs = t.fs();
    fs.mark_lock_assert_held();

    let delta = t.fs_usage_delta();
    let res_sectors = res.map_or(0, |r| r.sectors.get());

    let mut added = delta.btree.wrapping_add(delta.data).wrapping_add(delta.reserved) as i64;

    // Not allowed to reduce sectors_available except by getting a reservation
    let should_not_have_added = added - res_sectors as i64;
    if unlikely(should_not_have_added > 0) {
        // We can't tell which slot these came out of, so take them off all
        // of them: too much self-heals at the next recalc, too little would
        // overcommit
        for a in &fs.capacity.sectors_available {
            let _ = try_update(a, Ordering::Relaxed, Ordering::Relaxed,
                               |old| Some(old.saturating_sub(should_not_have_added as u64)));
        }
        added -= should_not_have_added;
    }

    // what was added never exceeds what the reservation holds: there is one
    if let Some(res) = res.filter(|_| added > 0) {
        // a lost count clamps to slot 0: these were charged elsewhere
        crate::warn_on!(res.nr_replicas.get() == 0);

        res.sectors.set(res.sectors.get() - added as u64);
        fs.online_reserved_at(res.nr_replicas.get()).add((added as u64).wrapping_neg());
    }

    {
        let cpu = CpuGuard::new();
        percpu_field!(fs.capacity.pcpu.this_cpu(&cpu), counters.usage).add(delta);
    }

    if unlikely(should_not_have_added > 0) && !WARNED.swap(true, Ordering::Relaxed) {
        trans_inconsistent(t, &crate::message!(
            "disk usage increased {should_not_have_added} more than {res_sectors} sectors reserved"));
    }
}

const REPLICAS_MAX: usize = crate::format::REPLICAS_MAX as usize;

/// A device's free space, in sectors, net of its reserved_sectors - space the
/// allocator will refuse isn't ours to promise.
///
/// @eventual includes the slack in partially used buckets of movable types:
/// reserving against it is what makes a reservation mean the write won't run
/// out of space (POSIX, for fallocate), at the price of maybe waiting on
/// copygc. @now is free buckets only - nothing reserves against it, it says
/// whether writes are about to stall.
#[derive(Clone, Copy, Default)]
struct DevPlaceable {
    now:      u64,
    eventual: u64,
}

impl DevPlaceable {
    fn new(ca: &Dev) -> Self {
        if !ca.has_capacity() {
            return Self::default();
        }

        let usage = ca.usage.get();
        let buckets = |t: DataType| percpu_field!(usage, d[t.0 as usize].buckets).sum_nonnegative();
        let bucket_size = u64::from(ca.mi.get().bucket_size);

        // Not the allocator's free or available buckets: those take out open
        // buckets. An open bucket's space is already counted - as free if
        // nothing's been written to it, as fragmented if something has - so
        // taking it out again undercounts, until unmount gives it back.
        // reserved_sectors is our reserve.
        let now = buckets(DataType::free) * bucket_size;
        let reclaimable = buckets(DataType::free) + buckets(DataType::cached) +
            buckets(DataType::need_gc_gens) + buckets(DataType::need_discard);
        let fragmented: u64 = (0..DataType::NR).map(DataType)
            .filter(|t| t.is_movable())
            .map(|t| percpu_field!(usage, d[t.0 as usize].fragmented).sum_nonnegative())
            .sum();

        let reserved = ca.reserved_sectors.get();
        Self {
            now:      now.saturating_sub(reserved),
            eventual: (reclaimable * bucket_size + fragmented).saturating_sub(reserved),
        }
    }
}

/// A device's free space, by what a copy on it counts for.
#[derive(Clone, Copy, Default)]
struct DevFree {
    free: u64,
    dur:  u32,
    dev:  u32,
}

impl DevFree {
    fn new(ca: &Dev, free: u64) -> Self {
        DevFree { free, dur: ca.rw_durability(), dev: ca.dev_idx.into() }
    }
}

/// The free space distribution, as much as placeable() needs: the total and
/// the REPLICAS_MAX - 1 largest devices.
///
/// A copy on a device of durability d is min(d, n) of n replicas, so the
/// total is kept at each n, counting each device's free space that many
/// times. A device that can't hold a replica - durability 0, or not rw -
/// isn't in it.
#[derive(Default)]
struct DevFreeDist {
    total:   [u64; REPLICAS_MAX],
    largest: [DevFree; REPLICAS_MAX - 1],
}

impl Extend<DevFree> for DevFreeDist {
    fn extend<I: IntoIterator<Item = DevFree>>(&mut self, devs: I) {
        devs.into_iter().for_each(|d| self.add(d));
    }
}

/// required()'s hysteresis: restricting starts a margin before we're in
/// trouble, so every device can be filled, and stops a wider one after.
const PLACEMENT_ENGAGE_SHIFT: u32 = 3;     // start 1/8th early
const PLACEMENT_RELEASE_SHIFT: u32 = 2;    // stop 1/4th late

impl DevFreeDist {
    fn add(&mut self, mut d: DevFree) {
        if d.dur == 0 {
            return;
        }

        for (n, total) in (1..).zip(&mut self.total) {
            *total += d.free * u64::from(d.dur.min(n));
        }

        for l in &mut self.largest {
            if d.free > l.free {
                core::mem::swap(&mut d, l);
            }
        }
    }

    /// Physical sectors placeable at @n replicas. A device holds at most one
    /// copy - min(durability, n) of the n - so of P sectors at n replicas the
    /// k largest devices, holding h replicas between them, hold at most hP/n,
    /// and the rest have to hold what's left:
    ///
    /// ```text
    /// P(n - h)/n <= what the rest hold        for h < n
    /// ```
    ///
    /// [2T, 400G, 200G, 200G] at n=3: k=1 leaves 800G for two thirds, k=2
    /// leaves 400G for one third, so 1200G.
    ///
    /// Reservations are n sectors per sector of data whatever the copies land
    /// on - a durability > 1 device doesn't stretch them - so nothing is
    /// placeable at n that isn't at fewer: that's what keeps partition()
    /// exclusive.
    fn placeable(&self, n: usize) -> u64 {
        let mut sum = self.total[n - 1];
        let mut ret = sum.min(if n > 1 { self.placeable(n - 1) } else { u64::MAX });
        let mut held = 0;

        for l in &self.largest {
            let dur = l.dur.min(n as u32) as usize;

            held += dur;
            if held >= n {
                break;
            }

            sum -= sum.min(l.free * dur as u64);
            ret = ret.min((u128::from(sum) * n as u128 / (n - held) as u128) as u64);
        }
        ret
    }

    /// At @n replicas, the devices every write has to put a copy on, and how
    /// far allocation can go before that could change, in physical sectors.
    /// @was is what they were: empty if we weren't restricting.
    ///
    /// A device with more free space than the devices smaller than it have
    /// between them, over the n - 1 other copies of each write, only fills if
    /// every write puts a copy on it: a write that skips it spends the
    /// others' space on data it had room for. (For 2x: more free space than
    /// all the other devices combined.) The next largest likewise against the
    /// smaller ones over n - 2, and so on; it's always a prefix of the n - 1
    /// largest.
    ///
    /// A sector allocated on a smaller device closes the gap by at most one,
    /// so allocating less than the gap can't start a restriction. Frees
    /// aren't covered - freeing space on the device itself also closes it -
    /// but the margin is there for drift.
    fn required(&self, n: usize, was: &RequiredDevs) -> (RequiredDevs, u64) {
        let mut required = RequiredDevs::default();
        let mut allowance = u64::MAX;
        let mut held = 0;

        for (i, l) in self.largest.iter().enumerate() {
            let dur = l.dur.min(n as u32) as usize;

            // replicas each write still needs from smaller devices
            if held + dur >= n {
                break;
            }
            let need = n - held - dur;

            let mut smaller = self.total[need - 1];
            for j in &self.largest[..=i] {
                smaller -= smaller.min(j.free * u64::from(j.dur.min(need as u32)));
            }

            let have    = l.free * need as u64;
            let engage  = smaller - (smaller >> PLACEMENT_ENGAGE_SHIFT);
            let release = smaller - (smaller >> PLACEMENT_RELEASE_SHIFT);

            if have > if was.contains(&l.dev) { release } else { engage } {
                required.push(l.dev);
                held += dur;
                continue;
            }

            // nothing smaller to spend: allocation can't close the gap
            if smaller != 0 {
                allowance = (engage - have).max(smaller >> (PLACEMENT_ENGAGE_SHIFT + 1));
            }
            break;
        }

        (required, allowance)
    }

    /// Free space partitioned by the highest replica count it supports:
    /// [n - 1] is placeable at n and not n + 1, so no two slots describe the
    /// same sectors. Outstanding reservations - @b's, not yet written, so not
    /// in the bucket counts - come off the way the slowpath drew them, from
    /// their slot upwards; usage.reserved has no count, so it comes off the
    /// top.
    fn partition(&self, b: &FsCapacityCounters) -> [u64; REPLICAS_MAX] {
        self.partition_stages(b)[2]
    }

    /// partition(), stage by stage: placeable, less what's reserved, less the
    /// reserve factor's margin - for the ENOSPC trace to show where it went.
    fn partition_stages(&self, b: &FsCapacityCounters) -> [[u64; REPLICAS_MAX]; 3] {
        let mut out = [0; REPLICAS_MAX];
        let mut above = 0;

        for n in (1..=REPLICAS_MAX).rev() {
            let placeable = self.placeable(n);

            // non-increasing in n, or this underflows
            debug_assert!(placeable >= above);

            out[n - 1] = placeable - above;
            above      = placeable;
        }
        let placeable = out;

        // Most constrained first: the top slot's reservations can only have
        // come from the top slot. What doesn't fit was overcommitted, and is
        // dropped.
        for k in (0..REPLICAS_MAX).rev() {
            take_from(&mut out[k..], reserve_factor(b.online_reserved[k]));
        }
        take_from(out.iter_mut().rev(), reserve_factor(b.usage.reserved));

        [placeable, out, out.map(avail_factor)]
    }
}

/// What a recompute computed each slot's free space from: kept, for an ENOSPC
/// to be explained from what decided it.
#[derive(Default)]
struct FreeSpace {
    dist:     DevFreeDist,
    counters: FsCapacityCounters,
}

impl FreeSpace {
    fn avail(&self) -> [u64; REPLICAS_MAX] {
        self.dist.partition(&self.counters)
    }
}

/// @todo taken from @slots, in order, as far as they go: what's left.
fn take_from<'a>(slots: impl IntoIterator<Item = &'a mut u64>, mut todo: u64) -> u64 {
    for s in slots {
        if todo == 0 {
            break;
        }
        let take = (*s).min(todo);
        *s   -= take;
        todo -= take;
    }
    todo
}

/* Free space by the replica count it's placeable at: [n - 1] at n or more */
#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
pub struct FsPlaceable {
    /* waiting on copygc, if need be */
    pub eventual: [u64; REPLICAS_MAX],
    /* free buckets only */
    pub now: [u64; REPLICAS_MAX],
}

impl Fs {
    /// Free space by the replica count it's placeable at, eventually and now,
    /// less what's reserved.
    pub fn sectors_placeable(&self) -> FsPlaceable {
        let _mark = self.mark_lock().read();
        let (eventual, now): (DevFreeDist, DevFreeDist) = self.devs_rcu(&read_lock())
            .map(|ca| {
                let f = DevPlaceable::new(ca);
                (DevFree::new(ca, f.eventual), DevFree::new(ca, f.now))
            })
            .unzip();

        let b = percpu_field!(self.capacity.pcpu.get(), counters).sum_nonnegative();

        let at_or_above = |d: &DevFreeDist| {
            let mut out = d.partition(&b);
            for i in (0..REPLICAS_MAX - 1).rev() {
                out[i] += out[i + 1];
            }
            out
        };
        FsPlaceable { eventual: at_or_above(&eventual), now: at_or_above(&now) }
    }
}

#[stable_enum(closed)]
#[mask(ReservationFlags: u32)]
#[repr(u32)]
pub enum ReservationFlag {
    nofail = 0,
    partial = 1,
}

/*
 * A reservation for space on disk. @sectors is physical - total disk space, not
 * the size of the data - and is charged to the online_reserved[] slot named by
 * @nr_replicas: charged sectors always have one, and changing it means moving
 * them, with move_slot().
 *
 * Lent to a commit, which changes it through the transaction's pointer while
 * its holder has it shared - so its fields are Cells.
 *
 * It has no filesystem of its own, so what embeds one needn't point back at
 * one: its holder puts it back with the filesystem, and dropped still holding
 * any, it warns - they're leaked.
 */
#[derive(Default, MaybeZeroable)]
pub struct DiskReserved {
    pub sectors: Cell<u64>,
    pub nr_replicas: Cell<u32>,
}

/// DiskReserved, and the filesystem it's on, put when it's dropped: @C, a
/// borrow of it, for one a scope holds - or a WriteRef, for one embedded in
/// what's written with it.
#[derive(MaybeZeroable)]
pub struct DiskReservation<C: Deref<Target = Fs>> {
    pub c: C,
    pub r: DiskReserved,
}

/// What a CPU's cache refills to, past what it's asked for.
const SECTORS_CACHE: u64 = 1024;

/// The slot a reservation at @nr_replicas lives in. Counts above
/// REPLICAS_MAX are real - durability is per device - and share the last
/// slot, which is the conservative direction. 0 is a bug; the clamp only keeps
/// it in bounds.
fn disk_res_slot(nr_replicas: u32) -> usize {
    debug_assert!(nr_replicas != 0);
    nr_replicas.clamp(1, crate::format::REPLICAS_MAX) as usize - 1
}

impl Fs {
    /// The count of sectors reserved at @nr_replicas - this CPU's of it, to
    /// add to.
    fn online_reserved_at(&self, nr_replicas: u32) -> PerCpuRef<'_, u64> {
        percpu_field!(self.capacity.pcpu.get(), counters.online_reserved).at(disk_res_slot(nr_replicas))
    }

    /// @sectors reserved at @from replicas, counted at @to now: the sub and
    /// the add with preemption off between them.
    pub(crate) fn reserved_move_slot(&self, sectors: u64, from: u32, to: u32) {
        if sectors != 0 && disk_res_slot(from) != disk_res_slot(to) {
            let _cpu = CpuGuard::new();
            self.online_reserved_at(from).add(sectors.wrapping_neg());
            self.online_reserved_at(to).add(sectors);
        }
    }

    /// May we write fewer copies than were asked for, rather than returning
    /// ENOSPC? See enum WriteDegradedAction for why the default is
    /// what it is.
    fn write_degraded_ok(&self) -> bool {
        match self.opts.write_degraded() {
            WriteDegradedAction::yes => true,
            WriteDegradedAction::no  => false,
            _ => !self.flags.get(FsFlag::all_devs_rw),
        }
    }

    /// A reservation that got @got replicas of the @wanted it asked for:
    /// counted and traced, with @from - where it was asked.
    fn disk_reservation_degraded(&self, wanted: u32, got: u32, sectors: u64, from: impl FnOnce(&mut Printbuf)) {
        self.event_add_trace(events::disk_reservation_degraded, sectors, |out| {
            crate::prt!(out, "wanted {wanted} replicas, got {got}: {sectors} sectors from ");
            from(out);
        });
    }

    /// Why @sectors at @nr_replicas didn't fit, from @free, the recompute that
    /// decided it: at each count of replicas or more, the free space, what
    /// placement allows of it, what outstanding reservations leave, and what
    /// the reserve factor leaves of that - the last, at @nr_replicas, is what
    /// it had to fit in. Then what's reserved, and the devices as they are.
    fn disk_reservation_enospc_to_text(&self, out: &mut Printbuf, free: &FreeSpace, sectors: u64,
                                       nr_replicas: u32, flags: ReservationFlags) {
        let slot = disk_res_slot(nr_replicas);
        let [placeable, unreserved, avail] = free.dist.partition_stages(&free.counters);
        let at_or_above = |s: &[u64; REPLICAS_MAX], n: usize| -> u64 { s[n..].iter().sum() };
        let sz = |sectors: u64| HumanReadable(sectors << 9);

        write!(out, "{} at {nr_replicas} replicas: {} available at {nr_replicas} or more",
               sz(sectors), sz(at_or_above(&avail, slot)));
        if flags.contains(ReservationFlags::partial) {
            write!(out, ", partial");
        }
        write!(out, "\n");

        out.tabstops_reset();
        for spaces in [10, 12, 12, 12, 12] {
            out.tabstop_push(spaces);
        }
        write!(out, "replicas\tfree\rplaceable\runreserved\ravailable\r\n");
        for n in 0..REPLICAS_MAX {
            write!(out, "{}{}\t{}\r{}\r{}\r{}\r\n", n + 1, if n == slot { "*" } else { "" },
                   sz(free.dist.total[n]), sz(at_or_above(&placeable, n)),
                   sz(at_or_above(&unreserved, n)), sz(at_or_above(&avail, n)));
        }

        write!(out, "reserved by writes in flight:");
        for (n, &r) in (1..).zip(&free.counters.online_reserved) {
            write!(out, " {n}x {}", sz(r));
        }
        write!(out, "\npersistent reservations: {}\n", sz(free.counters.usage.reserved));

        write!(out, "devices:\n");
        let rcu = read_lock();
        for ca in self.devs_rcu(&rcu) {
            write!(out, "  {ca}: {} free, durability {}{}\n", sz(DevPlaceable::new(ca).eventual),
                   ca.mi.get().durability, if ca.is_rw() { "" } else { ", not rw" });
        }
    }

    /// Every CPU's cache zeroed, and free space and the placement recomputed,
    /// under sectors_available_lock - @placement is its guard's. Every slot,
    /// not just the one that ran short: consuming at one count shrinks the
    /// others, and not linearly, so they only stay honest recomputed
    /// together. The free space into @free, and how much the caches may hand
    /// out before the placement could change.
    fn reservation_recompute(&self, placement: &PlacementMut, free: &mut FreeSpace) -> u64 {
        // A zero racing a CPU's take from its own cache can be lost: what
        // that cache held is handed out twice
        for caches in percpu_field!(self.capacity.pcpu.get(), sectors_available).each_cpu() {
            caches.iter().for_each(|c| c.set(0));
        }

        free.dist = DevFreeDist::default();
        free.dist.extend(self.devs_rcu(&read_lock())
            .map(|ca| DevFree::new(ca, DevPlaceable::new(ca).eventual)));

        let mut allowance = u64::MAX;
        for n in 2..=REPLICAS_MAX {
            let cur = &placement.placement_required[n - 1];
            let (required, a) = free.dist.required(n, &cur.get());

            cur.set(required);
            allowance = allowance.min(a);
        }

        percpu_field!(self.capacity.pcpu.get(), counters).sum_nonnegative_into(&mut free.counters);
        allowance
    }

    /// The global caches set to @avail, and what the fastpath may hand out
    /// before the next recompute: never more than @budget, so the placement
    /// restriction is re-evaluated before allocation could have changed it.
    /// Capped here and not in the recompute's decision - running out forces a
    /// recompute, never an ENOSPC. Most capable slot first: a reservation at
    /// any count can draw from above its own.
    fn reservation_caches_store(&self, avail: &[u64; REPLICAS_MAX], mut budget: u64) {
        for (cache, &a) in self.capacity.sectors_available.iter().zip(avail).rev() {
            let v = a.min(budget);
            budget -= v;
            cache.store(v, Ordering::Relaxed);
        }
    }

    /// The reservation caches recomputed, after the devices change: they were
    /// computed against the old ones.
    pub fn disk_reservation_caches_invalidate(&self) {
        let mut g = self.capacity.sectors_available_lock.lock();
        let mut free = FreeSpace::default();
        let allowance = self.reservation_recompute(g.published(), &mut free);
        self.reservation_caches_store(&free.avail(), allowance);
    }

    /// @sectors for @res, when this CPU's cache for its slot is short: the
    /// cache refilled from the global caches - its slot's upwards, least
    /// capable first, leaving scarce high-replica space to writes with no
    /// alternative - and if that's not enough, a recompute. It all lands in
    /// @res's slot's cache: a per-pool cache would never hit for 1x writes,
    /// since slot 1 is empty wherever every device can hold a copy.
    #[cold]
    #[inline(never)]
    fn disk_reservation_add_slowpath(&self, res: &DiskReserved, sectors: u64,
                                     flags: ReservationFlags) -> Result<(), BchError> {
        let slot = disk_res_slot(res.nr_replicas.get());
        let want = sectors + SECTORS_CACHE;

        let cpu = CpuGuard::new();
        let pcpu = self.capacity.pcpu.this_cpu(&cpu);
        let cache = percpu_field!(pcpu, sectors_available).at(slot);

        for global in &self.capacity.sectors_available[slot..] {
            let have = cache.get();
            if have >= want {
                break;
            }

            let need = want - have;
            let got = try_update(global, Ordering::Relaxed, Ordering::Relaxed, |old| {
                let get = need.min(old);
                (get != 0).then(|| old - get)
            }).map_or(0, |old| need.min(old));

            cache.set(cache.get() + got);
        }

        // A recompute on another CPU may zero our cache: read it once, so the
        // subtract is from what we checked
        let avail = cache.get();

        // the recompute zeroes the caches, so what we drew above isn't lost
        if avail < sectors {
            return self.disk_reservation_add_recompute(res, sectors, flags);
        }

        cache.set(avail - sectors);
        percpu_field!(pcpu, counters.online_reserved).at(slot).add(sectors);
        res.sectors.set(res.sectors.get() + sectors);
        Ok(())
    }

    /// The caches recomputed, and @sectors for @res from what's free at its
    /// count of replicas or more - with PARTIAL, as much as there is; with
    /// NOFAIL, whether there is or not.
    #[cold]
    fn disk_reservation_add_recompute(&self, res: &DiskReserved, mut sectors: u64,
                                      flags: ReservationFlags) -> Result<(), BchError> {
        use ReservationFlags as F;

        let nr_replicas = res.nr_replicas.get();
        let slot = disk_res_slot(nr_replicas);

        let mut g = self.capacity.sectors_available_lock.lock();
        let mut free = FreeSpace::default();
        let allowance = self.reservation_recompute(g.published(), &mut free);
        let mut avail = free.avail();

        // anything placeable at more replicas than we need will do
        let have: u64 = avail[slot..].iter().sum();
        if have != 0 && flags.contains(F::partial) {
            sectors = sectors.min(have);
        }

        let ok = sectors <= have || flags.contains(F::nofail);
        if ok {
            // least capable space first - see DevFreeDist::partition()
            take_from(&mut avail[slot..], sectors);
        }

        self.reservation_caches_store(&avail, allowance);

        if !ok {
            drop(g);

            // after a shutdown nothing is writable: that's not out of space
            if self.flags.get(FsFlag::emergency_ro) {
                return Err(self.err(Errcode::emergency_ro));
            }

            self.event_inc_trace(events::disk_reservation_enospc, |out| {
                self.disk_reservation_enospc_to_text(out, &free, sectors, nr_replicas, flags)
            });
            return Err(self.err(Errcode::ENOSPC_disk_reservation));
        }

        self.online_reserved_at(nr_replicas).add(sectors);
        res.sectors.set(res.sectors.get() + sectors);
        Ok(())
    }
}

impl DiskReserved {
    /// To count @nr_replicas: what it holds moves slot with it.
    pub(crate) fn move_slot(&self, fs: &Fs, nr_replicas: u32) {
        fs.reserved_move_slot(self.sectors.get(), self.nr_replicas.get(), nr_replicas);
        self.nr_replicas.set(nr_replicas);
    }

    /// Charging only ever raises the count: erring high reserves more than we
    /// need, erring low reserves space we can't place. Only write_degraded
    /// lowers it.
    pub(crate) fn set_nr_replicas(&self, fs: &Fs, nr_replicas: u32) {
        if nr_replicas > self.nr_replicas.get() {
            self.move_slot(fs, nr_replicas);
        }
    }

    /// @other's sectors, ours now. A reservation lives in one slot: whichever
    /// count is lower is raised first.
    #[cfg(kernel)]
    pub(crate) fn merge<C: Deref<Target = Fs>>(&self, fs: &Fs, other: DiskReservation<C>) {
        other.r.set_nr_replicas(fs, self.nr_replicas.get());
        self.set_nr_replicas(fs, other.nr_replicas.get());
        self.sectors.set(self.sectors.get() + other.sectors.replace(0));
    }

    /// Reserve @sectors of data at @nr_replicas copies, on top of what it
    /// already holds. On ENOSPC, at fewer copies if write_degraded allows it:
    /// its nr_replicas is then the count to write at.
    #[track_caller]
    pub fn add(&self, fs: &Fs, sectors: u64, mut nr_replicas: u32, flags: ReservationFlags)
        -> Result<(), BchError>
    {
        let wanted = nr_replicas;
        loop {
            let ret = self.add_physical(fs, sectors * u64::from(nr_replicas), nr_replicas, flags);
            if ret.is_ok() && nr_replicas < wanted {
                let from = core::panic::Location::caller();
                fs.disk_reservation_degraded(wanted, nr_replicas, sectors, |out| crate::prt!(out, "{from}"));
            }

            match ret {
                Err(e) if e.matches(Errno::ENOSPC) && nr_replicas > 1 && fs.write_degraded_ok() => {
                    // the failed attempt set the count; retry one lower
                    nr_replicas -= 1;
                    self.move_slot(fs, nr_replicas);
                }
                r => return r,
            }
        }
    }

    /// Reserve @sectors physical - already weighted by replicas, not data
    /// sectors to multiply - charged at @nr_replicas: for a delta crediting
    /// back overwritten keys at their own counts, sum_sector_overwrites()'s.
    ///
    /// XXX: a smell - that arithmetic probably belongs elsewhere, and when it
    /// goes, so does this.
    pub fn add_physical(&self, fs: &Fs, sectors: u64, nr_replicas: u32, flags: ReservationFlags)
        -> Result<(), BchError>
    {
        self.set_nr_replicas(fs, nr_replicas);

        // Not a hard assert: bi_data_replicas isn't validated, so a damaged
        // inode can reach here with a zero count
        debug_assert!(sectors == 0 || self.nr_replicas.get() != 0);

        // nothing to reserve: e.g. fallocate over a range that has enough copies
        if sectors == 0 {
            return Ok(());
        }

        if self.add_cached(fs, sectors) {
            return Ok(());
        }
        fs.disk_reservation_add_slowpath(self, sectors, flags)
    }

    /// @sectors from this CPU's cache for its slot, if it has that many.
    fn add_cached(&self, fs: &Fs, sectors: u64) -> bool {
        let nr_replicas = self.nr_replicas.get();
        let cache = percpu_field!(fs.capacity.pcpu.get(), sectors_available).at(disk_res_slot(nr_replicas)).word();

        let mut old = cache.read();
        loop {
            if sectors > old {
                return false;
            }
            match cache.cmpxchg(old, old - sectors) {
                Ok(_)  => break,
                Err(v) => old = v,
            }
        }

        fs.online_reserved_at(nr_replicas).add(sectors);
        self.sectors.set(self.sectors.get() + sectors);
        true
    }

    /// Release what it holds, keeping it usable - for a loop reserving per
    /// iteration.
    pub fn put(&self, fs: &Fs) {
        let sectors = self.sectors.replace(0);
        if sectors != 0 {
            // a lost count clamps to slot 0: these were charged elsewhere
            crate::warn_on!(self.nr_replicas.get() == 0);
            fs.online_reserved_at(self.nr_replicas.get()).add(sectors.wrapping_neg());
        }
    }

    pub fn sectors(&self) -> u64 {
        self.sectors.get()
    }
}

impl Drop for DiskReserved {
    fn drop(&mut self) {
        // its holder's to put: what it still holds is leaked
        crate::warn_on!(self.sectors.get() != 0);
    }
}

impl<C: Deref<Target = Fs>> DiskReservation<C> {
    pub fn new(c: C) -> Self {
        DiskReservation { c, r: DiskReserved::default() }
    }

    #[track_caller]
    pub fn add(&self, sectors: u64, nr_replicas: u32, flags: ReservationFlags) -> Result<(), BchError> {
        self.r.add(&self.c, sectors, nr_replicas, flags)
    }

    pub fn put(&self) {
        self.r.put(&self.c)
    }
}

impl<C: Deref<Target = Fs>> Deref for DiskReservation<C> {
    type Target = DiskReserved;

    fn deref(&self) -> &DiskReserved {
        &self.r
    }
}

impl<C: Deref<Target = Fs>> Drop for DiskReservation<C> {
    fn drop(&mut self) {
        self.put();
    }
}

#[pinned_drop]
impl PinnedDrop for FsCapacity {
    fn drop(self: Pin<&mut Self>) {
        if self.pcpu.allocated() {
            let online_reserved = crate::percpu_field!(self.pcpu.get(), counters.online_reserved).sum();
            for (i, &v) in online_reserved.iter().enumerate() {
                if v != 0 {
                    Log::NO_FS.err(&crate::message!("online_reserved not 0 at shutdown: {v} at {} replicas", i + 1));
                    crate::warn_on!(true);
                }
            }
        }
    }
}
