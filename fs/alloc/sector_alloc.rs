// SPDX-License-Identifier: GPL-2.0

//! The sector allocator - alloc_sectors_req(): space for a write, its
//! copies' open buckets in its write point.
//!
//! A write's buckets come from bucket_set.rs's write_point_buckets(), and
//! when they don't make up its copies, it retries wider before it gives up:
//! without erasure coding, then on any device if its target isn't required,
//! then once more where it last tried, where an allocation may now block. An
//! allocation that finds fewer devices than copies, or space copygc hasn't
//! freed yet, writes what it got - degraded, which is counted in the
//! superblock unless the write asked for best effort.
//!
//! Then the write point gets the buckets, aligned to the block size: the
//! space a write can take from it is what's free in all of them. One left
//! with none, alignment having taken what there was, goes back for a fresh
//! allocation. A failure gives the write point its buckets back - the ones
//! it had and the ones just got - and with too many write points in use,
//! frees one up and tries again.
//!
//! The write point's lock is held for the write: a LockedWritePoint, whose
//! append_ptrs() gives the write its pointers - or unwritten_extent(), for
//! fallocate and data updates, an extent of space not written yet - and
//! whose drop - as alloc_sectors_done() - keeps what's left of the buckets
//! for the next write.

use core::sync::atomic::Ordering::Relaxed;
use crate::alloc::disk_groups_format::TargetEncoded;
use crate::alloc::foreground::{AllocRequest, OpenBucketFlag, OpenBuckets};
use crate::alloc::zones::AppendLimit;
use crate::alloc::write_point::{WritePoint, WritePointGuard, WritePointLocked, WritePointSpec,
    WritePointSpecifier};
use crate::btree::{bkey::{prelude::*, BkeyI, BkeyS}, iter::TransAttempt};
use crate::data::{extents::bkey_append_ptr, ptrs::PtrsMut, write::WriteFlags, write_replicas::{Dest, Replica}};
use crate::data_structures::dst_room::DstRoomIn;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{Bkey, BkeyType, Bpos, DataType};
use crate::fs::Fs;
use crate::init::dev::DevsMask;
use crate::locking::MemallocFlags;
use crate::opts::data_type_str;
use crate::os::kernel::unlikely;
use crate::sb::errors::SbErrorId;
use crate::util::rcu::read_lock;
use crate::{message, ratelimit};

impl AllocRequest<'_, '_> {
    /// The devices it has copies on: its caller's, and the buckets it's got.
    fn devs_used(&self, fs: &Fs) -> DevsMask {
        let mut used = DevsMask::default();
        for &dev in self.devs_have.into_iter().flatten() {
            used.set(dev.into(), true);
        }
        for ob in self.ptrs.iter().map(|i| i.get(fs)) {
            used.set(ob.id().dev().into(), true);
        }
        used
    }

    /// Whether, with no target, it could go anywhere: unless it's to stay on
    /// its target's devices.
    fn may_widen(&self) -> bool {
        self.target != TargetEncoded::NONE && !self.flags.contains(WriteFlags::only_specified_devs)
    }

    #[inline(never)]
    fn drop_zoned_devs(&mut self, fs: &Fs) {
        fs.rw_devs_rcu(&read_lock()).filter(|ca| ca.is_zoned())
            .for_each(|ca| self.devs_may_alloc.set(ca.dev_idx.into(), false));
    }

    /// Erasure coding off, and the retries spent re-armed.
    fn retry_without_ec(&mut self) {
        self.bits.set_ec(false);
        self.bits.set_will_retry_target_devices(true);
        self.bits.set_will_retry_all_devices(self.may_widen());
    }
}

impl Fs {
    /// Buckets @req got beyond its copies, back to its write point, while
    /// the copies it keeps still make up its durability.
    fn deallocate_extra_replicas(&self, req: &mut AllocRequest<'_, '_>, wp: &mut WritePointLocked) {
        let mut extra = req.nr_effective - u32::from(req.nr_replicas);

        wp.ptrs.extend(req.ptrs.extract_if(.., |i| {
            let d = u32::from(i.get(self).ca().mi.durability());
            let take = d != 0 && d <= extra;
            if take {
                extra -= d;
            }
            take
        }));
    }

    /// A write done with @wp, @g its lock: its buckets with less than a
    /// block left put - after the unlock - the rest kept for the next write,
    /// and the sectors the write took counted.
    pub(crate) fn alloc_sectors_done(&self, wp: &WritePoint, mut g: WritePointGuard<'_>) {
        let block_sectors = (self.block_bytes() >> 9) as u32;
        let spent: OpenBuckets = g.ptrs.extract_if(.., |i| i.get(self).sectors_free.get() < block_sectors).collect();

        self.event_add_trace(events::sectors_alloc, g.prev_sectors_free.wrapping_sub(g.sectors_free).into(),
                             |out| write!(out, "{}", data_type_str(wp.alloc.data_type)));
        drop(g);
        spent.into_iter().for_each(|i| i.put(self));
    }
}

impl<'f> TransAttempt<'f> {
    /// Whether @req, its buckets failed with @e, goes again on more devices.
    #[cold]
    #[inline(never)]
    fn retry_wider(&self, req: &mut AllocRequest<'_, 'f>, e: BchError) -> Result<bool, BchError> {
        // before the retries below - and the first drops the target: a
        // targeted write would spill outside it instead of replicating within
        // it
        if e.matches(Errcode::ec_alloc_failed) {
            if req.flags.contains(WriteFlags::must_ec) {
                return Err(e);
            }
            req.retry_without_ec();
            return Ok(true);
        }

        if !e.matches(Errcode::freelist_empty) && !e.matches(Errcode::insufficient_devices) {
            return Err(e);
        }

        if req.bits.will_retry_all_devices() {
            // stripes only on the target asked for
            req.bits.set_ec(false);
            req.target = TargetEncoded::NONE;
            req.bits.set_will_retry_all_devices(false);
            return Ok(true);
        }

        if req.bits.will_retry_target_devices() {
            // across a target's devices, an allocation doesn't block till
            // each has been tried once
            req.bits.set_will_retry_target_devices(false);
            return Ok(true);
        }
        Ok(false)
    }

    /// @req's buckets failed with @e, and it has no retries left: Ok(false) if
    /// it goes ahead with the copies it has, Ok(true) to go again and wait.
    #[cold]
    #[inline(never)]
    fn settle_failure(&self, req: &mut AllocRequest<'_, 'f>, e: BchError) -> Result<bool, BchError> {
        if (e.matches(Errcode::insufficient_devices) ||
            e.matches(Errcode::bucket_alloc_no_progress)) && req.nr_effective != 0 {
            // fewer copies than asked for, succeeding: counted, as nothing
            // else counts it. insufficient_devices is what a reservation
            // should have refused; no_progress is space copygc hasn't
            // compacted yet
            if req.nr_effective < u32::from(req.nr_replicas) &&
               !req.flags.contains(WriteFlags::replicas_best_effort) {
                self.fs().sb_error_count(match e.matches(Errcode::insufficient_devices) {
                    true  => SbErrorId::write_degraded_insufficient_devices,
                    false => SbErrorId::write_degraded_no_progress,
                });
            }
            return Ok(false);
        }

        // an allocation blocks only with no retry left: one that didn't - its
        // last try succeeding - and is short of copies goes again, to wait
        if e.matches(Errcode::freelist_empty) && !e.matches(Errcode::bucket_alloc_no_progress) &&
           req.may_wait() && !req.flags.contains(WriteFlags::alloc_nowait) {
            return Ok(true);
        }
        Err(e)
    }

    /// @req's buckets, its write point @wp locked: Ok(false) if alignment
    /// left it no space, and it's to be retried. @orig_target is the target
    /// its caller asked for, which a widened attempt clears from @req.
    fn alloc_sectors_wp(&self, req: &mut AllocRequest<'_, 'f>, wp: &mut WritePointGuard<'_>, orig_target: TargetEncoded)
        -> Result<bool, BchError>
    {
        let fs = self.fs();

        self.relock()?;

        loop {
            req.devs_may_alloc = fs.target_rw_devs(req.data_type, req.target.into());
            // writes of cached data put their one copy on cache devices and
            // durable ones alike
            if req.flags.contains(WriteFlags::cached) {
                let cached = fs.target_rw_devs(DataType::cached, req.target.into());
                req.devs_may_alloc |= cached;
            }
            if req.flags.contains(WriteFlags::no_zoned_devs) {
                req.drop_zoned_devs(fs);
            }

            // not the devices it has copies on, and away from their failure
            // domains
            let used = req.devs_used(fs);
            req.devs_may_alloc &= !used;
            req.devs_chosen = used;
            req.devs_required = fs.dev_alloc_required(req);

            let err = self.write_point_buckets(req, wp).err();

            if let Some(e) = err && self.retry_wider(req, e)? {
                continue;
            }

            if req.nr_effective < u32::from(req.nr_replicas) && req.bits.ec() {
                if req.flags.contains(WriteFlags::must_ec) {
                    return fs.throw(Errcode::ec_alloc_failed_no_usable_block);
                }
                req.retry_without_ec();
                continue;
            }

            if let Some(e) = err && self.settle_failure(req, e)? {
                continue;
            }
            assert!(req.nr_effective != 0 || req.flags.contains(WriteFlags::cached),
                    "a write allocated nothing");
            break;
        }

        if req.bits.ec() && req.flags.contains(WriteFlags::must_ec) &&
           !req.ptrs.iter().map(|i| i.get(fs)).any(|ob| !ob.ec.load(Relaxed).is_null()) {
            return fs.throw(Errcode::ec_alloc_failed_no_ec_bucket);
        }

        // a target with durability 0 devices: a cached copy on one too - not
        // for moves, which move only the data there is, nor for writes of
        // cached data, which are on the cache devices already
        if !req.flags.intersects(WriteFlags::update | WriteFlags::cached) &&
           req.data_type == DataType::user {
            // from the target asked for: devs_may_alloc's been narrowed by
            // each copy, and may have been widened
            req.devs_may_alloc = fs.target_rw_devs(DataType::cached, orig_target.into());
            let used = req.devs_used(fs);
            req.devs_may_alloc &= !used;

            if req.devs_may_alloc.count_ones() != 0 {
                self.bucket_alloc_cached(req, wp)?;
            }
        }

        if req.nr_effective > u32::from(req.nr_replicas) {
            fs.deallocate_extra_replicas(req, wp);
        }

        // the buckets it had, not used
        wp.ptrs.drain(..).for_each(|i| fs.open_bucket_free_unused(i.into_ob(fs)));
        wp.ptrs = req.ptrs.take();

        for ob in wp.ptrs.iter().map(|i| i.get(fs)) {
            let (ca, b) = (ob.ca(), ob.id().bucket());
            if ob.flags.get(OpenBucketFlag::SEQ) && !ob.flags.get(OpenBucketFlag::ZONE_READY) && !ob.flags.get(OpenBucketFlag::FAILED) {
                self.unlock();
                let _noio = MemallocFlags::noio();
                match ca.zone_make_empty(b) {
                    Ok(()) => ob.flags.set(OpenBucketFlag::ZONE_READY, true),
                    Err(e) => {
                        ratelimit!(ca.log()).err(message!("emptying the zone of bucket {b} on {ca} for a write: {e}"));
                        ob.flags.set(OpenBucketFlag::FAILED, true);
                    }
                }
            }
        }

        // aligned to the block size - misaligned bucket sizes, from old
        // tools, or writes mixing logical and physical alignment
        let block_sectors = (fs.block_bytes() >> 9) as u32;
        wp.sectors_free = wp.ptrs.iter().map(|i| i.get(fs)).map(|ob| {
            let ca = ob.ca();
            let free = if ob.flags.get(OpenBucketFlag::FAILED) { 0 } else { ob.sectors_free.get() };
            let offset = ca.bucket_to_sector(ob.id().bucket()) + u64::from(ca.mi.bucket_size()) - u64::from(free);
            let align = (offset.next_multiple_of(block_sectors.into()) - offset) as u32;

            let free = free.saturating_sub(align);
            ob.sectors_free.set(free);
            free
        }).min().unwrap_or(u32::MAX);
        wp.prev_sectors_free = wp.sectors_free;
        wp.sectors_free -= wp.sectors_free % block_sectors;

        if unlikely(wp.sectors_free == 0) {
            return Ok(false);
        }
        assert!(wp.sectors_free != u32::MAX, "a write point with no buckets");
        Ok(true)
    }

    /// Space for a write of @req's, from the write point @spec names: that,
    /// locked, its buckets @req's copies, as much as all of them have free
    /// in its sectors_free.
    pub(crate) fn alloc_sectors_req(&self, req: &mut AllocRequest<'_, 'f>, spec: WritePointSpec<'f>)
        -> Result<(&'f WritePoint, WritePointGuard<'f>), BchError>
    {
        let fs = self.fs();
        let a = &fs.allocator;
        let orig_target = req.target;
        assert!(req.nr_replicas != 0, "allocating for no copies");

        loop {
            req.wake_all_counter_snapshot = a.wake_all_counter.load(Relaxed) as u32;
            req.bits.set_will_retry_all_devices(req.may_widen());
            req.bits.set_will_retry_target_devices(!req.flags.contains(WriteFlags::alloc_nowait));
            req.bits.set_space_coming(false);
            req.bits.set_trace_alloc_failed(false);
            req.nr_effective = 0;
            req.trace_reset();
            let write_points_nr = a.write_points_hash_lock.write_points_nr.get();

            let (wp, mut g) = fs.writepoint_find(self, spec);
            req.wp = Some(wp);
            req.data_type = wp.alloc.data_type;

            match self.alloc_sectors_wp(req, &mut g, orig_target) {
                Ok(true) => return Ok((wp, g)),
                Ok(false) => fs.alloc_sectors_done(wp, g),
                Err(e) => {
                    // the write point keeps them all: its own, and those just got
                    for i in g.ptrs.drain(..) {
                        if let Err(e) = req.ptrs.try_push(i) {
                            fs.open_bucket_free_unused(e.element().into_ob(fs));
                        }
                    }
                    g.ptrs = req.ptrs.take();
                    drop(g);

                    let blocked = e.matches(Errcode::bucket_alloc_blocked);
                    if !(blocked || e.matches(Errcode::freelist_empty)) ||
                       !fs.try_decrease_writepoints(self, write_points_nr) {
                        return Err(e);
                    }
                    if blocked {
                        fs.alloc_waiters_unpark();
                    }
                }
            }
        }
    }

    /// @write_point, locked, with buckets allocated for @req.
    pub fn alloc_sectors(&self, req: &mut AllocRequest<'_, 'f>, write_point: WritePointSpecifier)
        -> Result<LockedWritePoint<'f>, BchError>
    {
        let (wp, g) = self.alloc_sectors_req(req, write_point.spec(self.fs()))?;
        Ok(LockedWritePoint { fs: self.fs(), wp, g: Some(g), extent: 0 })
    }
}

/// A write point with room for a write, locked until it's dropped: the
/// write's pointers appended to its key from it, and dropped,
/// alloc_sectors_done().
pub struct LockedWritePoint<'f> {
    fs:     &'f Fs,
    wp:     &'f WritePoint,
    /* taken by the drop */
    g:      Option<WritePointGuard<'f>>,
    extent: u16,
}

impl<'f> LockedWritePoint<'f> {
    fn guard(&self) -> &WritePointGuard<'_> {
        self.g.as_ref().expect("locked till it's dropped")
    }

    pub fn set_extent(&mut self, extent: u16) {
        self.extent = extent;
    }

    /// What its buckets have room for, for this write.
    pub fn sectors_free(&self) -> u32 {
        self.guard().sectors_free
    }

    /// Takes a pin on each of its buckets, into @ptrs, for the data's writer
    /// to hold until it's indexed.
    pub fn open_buckets_get(&self, ptrs: &mut OpenBuckets) {
        for ob in self.guard().ptrs.iter().map(|i| i.get(self.fs)) {
            ob.data_type.set(self.wp.alloc.data_type.0 as u8);
            ptrs.push(ob.get().into_idx());
        }
    }

    /// Appends to @k a pointer to the next @sectors of each of its buckets -
    /// cached if @cached, or on a device of durability 0 for user data - and
    /// takes them from what's free. @k is a key with pointers - btree_ptr,
    /// btree_ptr_v2, extent - on none of their devices, with room for one per
    /// bucket.
    pub fn append_ptrs(&mut self, k: &mut DstRoomIn<BkeyI, &mut [u64]>, sectors: u32, cached: bool) {
        let (fs, user) = (self.fs, self.wp.alloc.data_type == DataType::user);
        let g = self.g.as_mut().expect("locked till it's dropped");
        assert!(sectors <= g.sectors_free, "{sectors} sectors from a write point with {} free", g.sectors_free);
        g.sectors_free -= sectors;
        g.sectors_allocated = g.sectors_allocated.wrapping_add(u64::from(sectors));

        for ob in g.ptrs.iter().map(|i| i.get(fs)) {
            let ca = ob.ca();
            let mut ptr = ob.ptr_on(ca).with_cached(cached || (user && ca.mi.durability() == 0));
            if ob.flags.get(OpenBucketFlag::SEQ) {
                assert!(self.extent != 0 && u64::from(self.extent) < ca.bucket_to_sector(1),
                        "an append's pointer with no extent number, or one that could be an offset");
                ptr = ptr.with_offset(self.extent.into());
            }
            bkey_append_ptr(k, ptr).unwrap_or_else(|e| panic!("a write point's pointers past their key's room: {e}"));

            let free = ob.sectors_free.get();
            assert!(sectors <= free, "{sectors} sectors from open bucket {} with {free} free", ob.idx().get());
            ob.sectors_free.set(free - sectors);
        }
    }

    /// Builds in @k an unwritten extent from @pos: up to @sectors, as many as
    /// are free, its buckets pinned in @ptrs for the index update. Returns
    /// its size.
    pub fn unwritten_extent(mut self, k: &mut DstRoomIn<BkeyI, &mut [u64]>, pos: Bpos, sectors: u32,
                            ptrs: &mut OpenBuckets) -> u32 {
        assert!(self.append_limit().is_none(), "an unwritten extent allocated without no_zoned_devs");

        let sectors = sectors.min(self.sectors_free());
        k.k = Bkey { type_: BkeyType::extent.0 as u8, p: pos.into(), ..Bkey::new() };
        k.k.resize(sectors);

        self.open_buckets_get(ptrs);
        self.append_ptrs(k, sectors, false);

        if let Some(mut e) = BkeyS::from(&mut **k).arm::<PtrsMut>() {
            e.ptrs_mut(self.fs).for_each(|p| p.set_unwritten(true));
        }
        sectors
    }

    pub fn append_limit(&self) -> Option<AppendLimit> {
        self.guard().ptrs.iter().map(|i| i.get(self.fs)).filter(|ob| ob.flags.get(OpenBucketFlag::SEQ))
            .map(|ob| ob.ca().zone_append()).reduce(AppendLimit::min)
    }

    pub fn dests(&self) -> impl Iterator<Item = Replica> + '_ {
        self.guard().ptrs.iter().map(|i| i.get(self.fs)).map(|ob| Replica {
            dev:  ob.id().dev(),
            dest: match ob.flags.get(OpenBucketFlag::SEQ) {
                true  => Dest::Append { zone: ob.ca().bucket_to_sector(ob.id().bucket()), extent: self.extent },
                false => Dest::At(ob.ptr().offset()),
            },
        })
    }

    /// Where its writes go in its stripe's buffer, if one of its buckets is a
    /// block of a stripe being made.
    pub fn ec_buf(&self) -> Option<core::ptr::NonNull<[u8]>> {
        crate::data::ec::stripe_new::writepoint_ec_buf(self.fs, self.guard())
    }

    /// Done with, unlocked: the write point, for queueing the write's index
    /// update on.
    pub fn done(self) -> &'f WritePoint {
        self.wp
    }

    /// Its buckets with less than @sectors free given up, and done with: the
    /// next allocation gets fresh ones instead of handing the same too-small
    /// write point straight back. Only ask for something a fresh bucket can
    /// hold, or the caller loops.
    pub fn retire_short(self, sectors: u32) {
        for ob in self.guard().ptrs.iter().map(|i| i.get(self.fs)) {
            if ob.sectors_free.get() < sectors {
                ob.sectors_free.set(0);
            }
        }
    }
}

impl Drop for LockedWritePoint<'_> {
    fn drop(&mut self) {
        let g = self.g.take().expect("locked till it's dropped");
        self.fs.alloc_sectors_done(self.wp, g);
    }
}
