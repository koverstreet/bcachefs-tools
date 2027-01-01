// SPDX-License-Identifier: GPL-2.0

//! Buckets: a device's space in bucket-size units, and the references keys
//! hold on them.
//!
//! A pointer names its bucket's generation: 8 bits, bumped when the bucket
//! is invalidated, compared wrapping (gen_cmp()). A pointer whose bucket has
//! moved on is stale - normal for a cached pointer, corruption for a dirty
//! one. The extent trigger counts each pointer's sectors in its bucket's
//! alloc key - stripe, dirty or cached - checking the pointer against the
//! bucket's gen and data type as it does (bucket_ref_update()). One that
//! doesn't fit is check_allocations' to repair: inserting it is an
//! inconsistency, overwriting it isn't, so deletion always works - nor is
//! inserting part of a key that was already there (INSERT_NOFAIL), so a split
//! always works.
//!
//! Triggers run transactionally, into the alloc btree and accounting, or
//! under gc, into gc's copy of every bucket. Each (snapshot, btree)'s keys
//! are counted for snapshot deletion, which checks a node is empty before
//! splicing it out: extents and reservations count their own, with their
//! sectors; every other type through trigger_snapshot_nr_keys(), but
//! whiteouts, which iteration - and so snapshot deletion - skips.
//!
//! Superblock and journal buckets are marked by setting their alloc keys,
//! so marking again is a no-op; gc's copy is added to, once.
//!
//! A device's bucket gens, in memory, are atomics under RCU: the allocator
//! and the read path check pointers against them without a lock.

use core::convert::Infallible;
use core::pin::Pin;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use crate::alloc::accounting::{self, mod_dev_cached_sectors};
use crate::alloc::background::BUCKET_GC_GEN_MAX;
use crate::alloc::backpointers::{bucket_backpointer_mod, extent_ptr_to_bp};
use crate::alloc::format::AllocV4;
use crate::alloc::replicas::{bkey_to_replicas, replicas_acct};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeySC};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitOpts, TransAttempt, UpdateTriggerFlags,
    Watermark};
use crate::btree::trans::TransGuard;
use crate::btree::trigger::TriggerOp;
use crate::data::ec::format::Stripe;
use crate::data::ec::stripe::{ptr_matches_stripe, ptr_matches_stripe_m};
use crate::data::extents::ExtentPtrDecoded;
use crate::data::extents_format::{Extent, ExtentPtr, ExtentStripePtr, Reservation};
use crate::data::ptrs::{BkeyVPtrs, BtreePtrs, DecodedPtr, PtrBits, Ptrs};
use crate::data::reconcile::needs_reconcile::extent_trigger_set_needs_reconcile;
use crate::data::reconcile::trigger::trigger_extent_reconcile;
use crate::data_structures::array_vec::ArrayVec;
use bitvec::slice::BitSlice;
use crate::errcode::{BchError, Errcode};
use crate::format::{BKEY_PTRS_MAX, BkeyType, Bpos, Btree, CompressionType, DataType,
    Sb, SbCompat, SbCompats};
use crate::fs::{Dev, Fs, StateLockWrite};
use crate::init::error::{count_fsck_err, fs_inconsistent, id};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::locking::{ByteLock, Guard as _, Locked, Mutex};
use crate::opts::data_type_str;
use crate::os::{kernel::{outline_cold, unlikely}, percpu::{Counters, PerCpu}};
use crate::sb::{errors::SbErrorId, members_format::MEMBER_INVALID};
use crate::types::bits_to_longs;
use crate::util::{alloc::AllocError, rcu::{read_lock, RcuArray, ReadGuard}, Printbuf, ToText};
use crate::{btree_trans, fsck_err_on, message, percpu_field, prt, ratelimit};
use cstruct_macros::{bitfield, BitfieldMembers, Init, MaybeZeroable, Plain, Publish, TypeInfo};
use nestify::nest;
use pin_init::pin_data;

/// A BucketBitmap's bits: read without its lock, while setting, growing
/// and freeing are serialized by it - so they're atomic words under RCU.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct BucketBitmapBits {
    pub buckets: RcuArray<AtomicUsize>,
    /// Bits set
    pub nr:      u64,
}

/// One bit per bucket of a device, allocated when the first is set. The lock
/// serializes setting, growing and freeing; reading (test(), bits(), nr())
/// is lock-free, by RCU.
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct BucketBitmap {
    #[pin]
    #[init(crate::new_lock!((), ::pin_init::zeroed(), "BucketBitmap::bits"))]
    pub bits: Locked<Mutex, (), BucketBitmapBits>,
}

impl BucketBitmap {
    pub fn nr(&self) -> u64 {
        self.bits.nr.get()
    }

    /// Empty if it isn't allocated.
    pub fn bits<'a>(&'a self, rcu: &'a ReadGuard) -> &'a BitSlice<AtomicUsize> {
        BitSlice::from_slice(self.bits.buckets.read(rcu))
    }

    pub fn test(&self, b: u64) -> bool {
        self.bits.buckets.with(|w| BitSlice::<AtomicUsize>::from_slice(w).test(b as usize))
    }

    /// Bit @b set to @v, allocating the bitmap if @v and it isn't: whether it was.
    pub fn put(&self, ca: &Dev, b: u64, v: bool) -> Result<bool, AllocError> {
        let mut l = self.bits.lock();
        let w = l.published();

        if w.buckets.with(|words| words.is_empty()) {
            if !v {
                return Ok(false);
            }
            w.buckets.rebuild(bits_to_longs(ca.mi.nbuckets() as usize), |_| ())?;
        }

        let was = w.buckets.with(|words| BitSlice::<AtomicUsize>::from_slice(words)
                                            .replace_aliased(b as usize, v, Ordering::SeqCst));
        match (was, v) {
            (false, true) => *w.nr.place() += 1,
            (true, false) => *w.nr.place() -= 1,
            _             => {}
        }
        Ok(was)
    }

    /// Allocated, with no bit set, if it isn't.
    pub fn alloc(&self, nbuckets: u64) -> Result<(), AllocError> {
        let mut l = self.bits.lock();
        let w = l.published();

        match w.buckets.with(|words| words.is_empty()) {
            true  => w.buckets.rebuild(bits_to_longs(nbuckets as usize), |_| ()),
            false => Ok(()),
        }
    }

    /// Only if it's allocated: a copy, the old words freed after a grace period.
    pub fn resize(&self, _ca: &Dev, nbuckets: u64) -> Result<(), AllocError> {
        let mut l = self.bits.lock();
        let w = l.published();

        if w.buckets.with(|old| old.is_empty()) {
            return Ok(());
        }

        w.buckets.rebuild(bits_to_longs(nbuckets as usize), |new| {
            w.buckets.with(|old| {
                for (n, o) in new.iter_mut().zip(old) {
                    *n.get_mut() = o.load(Ordering::Relaxed);
                }
            })
        })
    }

    /// The words are freed after a grace period.
    pub fn free(&self) {
        let mut l = self.bits.lock();
        let w = l.published();

        w.buckets.clear();
        w.nr.set(0);
    }
}

const DEV_POS_FRAC_BITS: u32 = 32;

/// A bucket's gc state, in memory: fsck has one for every bucket on every
/// device, so it's 16 bytes, the lock one of them.
#[repr(C, align(4))]
#[derive(MaybeZeroable)]
pub struct Bucket {
    pub lock: Locked<ByteLock, BucketData>,
}
crate::genradix_entry!(Bucket);

nest! {
    /// What a bucket's lock protects. Packed, so it starts right after the
    /// lock byte; laid out so the u32s are aligned all the same.
    #[repr(C, packed)]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers)]
    pub struct BucketData {
        #[members]
        #>[bitfield(u8)]
        pub bits: pub struct BucketBits {
            gen_valid: bool,
            #[bits(7)] data_type: DataType,
        },
        pub generation: u8,
        pub __pad: u8,
        pub dirty_sectors: u32,
        pub cached_sectors: u32,
        pub stripe_sectors: u32,
    }
}

#[derive(MaybeZeroable)]
pub struct BucketGensHead {
    pub first_bucket: u16,
    pub nbuckets_minus_first: usize,
}

pub type BucketGensArray = RcuArray<AtomicU8, BucketGensHead>;

/* Only info on bucket countns: */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, Counters)]
pub struct DevUsage {
    pub buckets: [u64; DataType::NR as usize],
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, Counters)]
pub struct DevUsageType {
    pub buckets: u64,
    pub sectors: u64, /* _compressed_ sectors: */
    /*
     * XXX
     * Why do we have this? Isn't it just buckets * bucket_size -
     * sectors?
     */
    pub fragmented: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, Counters)]
pub struct DevUsageFull {
    pub d: [DevUsageType; DataType::NR as usize],
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, Counters)]
pub struct FsUsageBase {
    pub hidden: u64,
    pub btree: u64,
    pub data: u64,
    pub cached: u64,
    pub reserved: u64,
}

impl FsUsageBase {
    pub fn add_data_type(&mut self, data_type: DataType, sectors: u64) {
        let to = match data_type {
            DataType::btree => &mut self.btree,
            DataType::user | DataType::parity => &mut self.data,
            DataType::cached => &mut self.cached,
            _ => return,
        };
        *to = to.wrapping_add(sectors);
    }
}

impl Dev {
    pub fn sector_to_bucket(&self, s: u64) -> u64 {
        s / u64::from(self.mi.bucket_size())
    }

    pub fn bucket_to_sector(&self, b: u64) -> u64 {
        b * u64::from(self.mi.bucket_size())
    }

    /// Whether it counts toward c->capacity: rw, with durability. Whatever
    /// divides capacity up per device must agree on which do.
    pub fn has_capacity(&self) -> bool {
        self.rw_durability() != 0
    }

    /// Its buckets, in sectors - past first_bucket.
    pub fn capacity_sectors(&self) -> u64 {
        self.bucket_to_sector(self.mi.nbuckets() - u64::from(self.mi.first_bucket()))
    }

    /// Whether the allocator mustn't use bucket @b - migrate marks the space
    /// it can't.
    pub fn bucket_nouse(&self, b: u64) -> bool {
        self.buckets_nouse.test(b)
    }

    /// Whether bucket @b holds a superblock - bucket 0 does, from sector 0 to
    /// the first - or journal. From sb_layout, as the allocator can't take
    /// sb_lock.
    pub fn is_superblock_bucket(&self, b: u64) -> bool {
        let l = self.sb_layout.get();
        let sb_sectors = 1u64 << l.sb_max_size_bits;
        let (start, end) = (self.bucket_to_sector(b), self.bucket_to_sector(b + 1));

        b == 0 ||
            l.sb_offset.iter().take(usize::from(l.nr_superblocks))
                .any(|o| o.get() < end && start < o.get() + sb_sectors) ||
            self.with_journal_ring(|r| r.owns(b))
    }

    pub fn sector_to_bucket_and_offset(&self, s: u64) -> (u64, u32) {
        self.mi.get().sector_to_bucket_and_offset(s)
    }

    pub fn bucket_bytes(&self) -> u64 {
        self.bucket_to_sector(1) << 9
    }

    pub fn ptr_bucket(&self, ptr: &ExtentPtr) -> u64 {
        self.sector_to_bucket(ptr.offset())
    }

    pub fn ptr_bucket_pos(&self, ptr: &ExtentPtr) -> Bpos {
        pos(ptr.dev().into(), self.ptr_bucket(ptr))
    }

    /// Sector @offset as a fraction of the device - 32.32 fixed point - for
    /// comparing and averaging positions on devices of different sizes, where
    /// the same fraction is about the same zone of rotational media.
    pub fn offset_to_frac(&self, offset: u64) -> u64 {
        let size = u128::from(self.bucket_to_sector(self.mi.nbuckets()));
        ((u128::from(offset) << DEV_POS_FRAC_BITS) / size) as u64
    }

    pub fn frac_to_offset(&self, frac: u64) -> u64 {
        let size = u128::from(self.bucket_to_sector(self.mi.nbuckets()));
        ((u128::from(frac) * size) >> DEV_POS_FRAC_BITS) as u64
    }

    pub fn gc_bucket(&self, b: u64) -> Option<&Bucket> {
        self.bucket_valid(b).then(|| self.buckets_gc.get(b as usize)).flatten()
    }
}

/// The fields a gc bucket shares with its alloc key.
impl BucketData {
    /// Into @a, the rest of @a as it was.
    pub fn to_alloc(self, a: &mut AllocV4) {
        a.generation     = self.generation;
        a.data_type.set(self.data_type());
        a.stripe_sectors = self.stripe_sectors;
        a.dirty_sectors  = self.dirty_sectors;
        a.cached_sectors = self.cached_sectors;
    }

    /// As an alloc key, the rest zeroed.
    pub fn alloc(self) -> AllocV4 {
        let mut a = AllocV4::default();
        self.to_alloc(&mut a);
        a
    }

    pub fn set_alloc(&mut self, a: &AllocV4) {
        self.generation     = a.generation;
        self.set_data_type(a.data_type());
        self.stripe_sectors = a.stripe_sectors;
        self.dirty_sectors  = a.dirty_sectors;
        self.cached_sectors = a.cached_sectors;
    }
}

#[derive(Clone, Copy)]
pub enum SectorCount {
    Stripe,
    Dirty,
    Cached,
}

impl SectorCount {
    fn of(self, a: &mut AllocV4) -> &mut u32 {
        match self {
            SectorCount::Stripe => &mut a.stripe_sectors,
            SectorCount::Dirty  => &mut a.dirty_sectors,
            SectorCount::Cached => &mut a.cached_sectors,
        }
    }
}

impl TransAttempt<'_> {
    /// Gc bucket @g's state, as an alloc key, edited by @f under its lock -
    /// left as it was if @f fails - and device @ca's counters moved from the
    /// old to the new after: a trigger's gc side, on a bucket.
    #[inline(never)]
    pub fn gc_bucket_mod(&self, ca: &Dev, g: &Bucket, flags: UpdateTriggerFlags,
                         f: impl FnOnce(&mut AllocV4) -> Result<(), BchError>) -> Result<(), BchError> {
        let (old, new) = {
            let mut b = g.lock.lock();
            let old = b.alloc();
            let mut new = old;
            f(&mut new)?;
            b.set_alloc(&new);
            (old, new)
        };
        self.alloc_key_to_dev_counters(ca, &old, &new, flags)
    }

    /// Add @sectors - negative for a pointer going away - to @count of @a,
    /// the alloc key of the bucket @ptr points into. A stale cached pointer
    /// is cached_ptr_stale; a data type mismatch let through leaves the
    /// bucket `multiple`.
    #[allow(clippy::too_many_arguments)]
    pub fn bucket_ref_update(&self, ca: &Dev, k: BkeySC<'_>, ptr: &ExtentPtr, ptr_data_type: DataType, sectors: i64,
                             a: &mut AllocV4, count: SectorCount, flags: UpdateTriggerFlags) -> Result<(), BchError> {
        assert!(sectors != 0);

        // a negative @sectors past the count wraps, past U32_MAX
        let new = u64::from(*count.of(a)).wrapping_add(sectors as u64);
        if a.generation != ptr.generation() ||
           a.data_type().mismatches(ptr_data_type) ||
           new > u64::from(u32::MAX) {
            return self.bucket_ref_update_slowpath(ca, k, ptr, ptr_data_type, sectors, a, count, flags);
        }

        *count.of(a) = new as u32;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn bucket_ref_update_slowpath(&self, ca: &Dev, k: BkeySC<'_>, ptr: &ExtentPtr, ptr_data_type: DataType,
                                  sectors: i64, a: &mut AllocV4, count: SectorCount, flags: UpdateTriggerFlags)
        -> Result<(), BchError>
    {
        let fs = self.fs();
        let (dev, b, ptr_gen, b_gen) = (ptr.dev(), ca.ptr_bucket(ptr), ptr.generation(), a.generation);
        let fatal = sectors > 0 && !flags.contains(UpdateTriggerFlags::INSERT_NOFAIL);
        // the bucket's type, or the pointer's if it hasn't one
        let type_str = |t: DataType| data_type_str(if t != DataType::free { t } else { ptr_data_type });

        if gen_after(ptr_gen, b_gen) > 0 {
            return self.bucket_ref_update_err(k, fatal, id::ptr_gen_newer_than_bucket_gen, message!(
                "bucket {dev}:{b} gen {b_gen} data type {}: ptr gen {ptr_gen} newer than bucket gen",
                type_str(a.data_type())));
        }

        if i32::from(gen_cmp(b_gen, ptr_gen)) > BUCKET_GC_GEN_MAX as i32 {
            return self.bucket_ref_update_err(k, fatal, id::ptr_too_stale, message!(
                "bucket {dev}:{b} gen {b_gen} data type {}: ptr gen {ptr_gen} too stale",
                type_str(a.data_type())));
        }

        if b_gen != ptr_gen && ptr.cached() {
            if fsck_err_on!(self, fs.compat(SbCompat::no_stale_ptrs),
                            stale_ptr_with_no_stale_ptrs_feature,
                            "stale cached ptr, but have no_stale_ptrs feature\n{}", k.to_text(fs))? {
                let mut sb = fs.sb_lock();
                sb.sb_mut().compat -= SbCompats::no_stale_ptrs;
                fs.write_super(&mut sb);
            }
            return Err(Errcode::cached_ptr_stale.into());
        }

        if b_gen != ptr_gen {
            let mem_gen = ca.bucket_gen(b, &read_lock()).map_or(u32::MAX, u32::from);
            return self.bucket_ref_update_err(k, fatal, id::stale_dirty_ptr, message!(
                "bucket {dev}:{b} gen {b_gen} (mem gen {mem_gen}) data type {}: stale dirty ptr (gen {ptr_gen})",
                type_str(a.data_type())));
        }

        if a.data_type().mismatches(ptr_data_type) {
            self.bucket_ref_update_err(k, false, id::ptr_bucket_data_type_mismatch, message!(
                "bucket {dev}:{b} gen {b_gen} different types of data in same bucket: {}, {}",
                data_type_str(a.data_type()), data_type_str(ptr_data_type)))?;
            a.data_type.set(DataType::multiple);
        }

        let cur = *count.of(a);
        let new = u64::from(cur).wrapping_add(sectors as u64);
        if new > u64::from(u32::MAX) {
            return self.bucket_ref_update_err(k, fatal, id::bucket_sector_count_overflow, message!(
                "bucket {dev}:{b} gen {b_gen} data type {} sector count overflow: {cur} + {sectors} > U32_MAX",
                type_str(a.data_type())));
        }

        *count.of(a) = new as u32;
        Ok(())
    }

    /// @msg, counted as fsck error @err, and check_allocations scheduled to
    /// fix it; @fatal, an inconsistency too.
    fn bucket_ref_update_err(&self, k: BkeySC<'_>, fatal: bool, err: SbErrorId, msg: &dyn ToText)
        -> Result<(), BchError>
    {
        let fs = self.fs();
        let mut buf = fs.log().msg();

        msg.to_text(&mut buf);
        prt!(&mut buf, "\nwhile marking {}\n", k.to_text(fs));

        let print = count_fsck_err(fs, err, &mut buf);
        let ret = passes::run_explicit(fs, &mut buf, RecoveryPass::check_allocations,
                                       RunRecoveryPassFlags::empty());

        let ret = if fatal {
            self.updates_to_text(&mut buf);
            fs.inconsistent_error(&mut buf);
            // a recovery in progress can have it go back a pass instead
            ret.and_then(|()| fs.throw(Errcode::bucket_ref_update))
        } else {
            Ok(())
        };

        buf.set_suppressed(!(print || fatal));
        ret
    }
}

/// A pointer's sectors added to its bucket's alloc key @a - the stripe, dirty
/// or cached count, as the pointer is - and on insert, the bucket's data type
/// set from it.
#[allow(clippy::too_many_arguments)]
fn mark_pointer(t: &TransAttempt<'_>, ca: &Dev, k: BkeySC<'_>, p: &ExtentPtrDecoded, ptr_data_type: DataType,
                sectors: i64, a: &mut AllocV4, flags: UpdateTriggerFlags) -> Result<(), BchError> {
    let count = if p.ec.is_some()       { SectorCount::Stripe }
                else if !p.ptr.cached() { SectorCount::Dirty }
                else                    { SectorCount::Cached };
    t.bucket_ref_update(ca, k, &p.ptr, ptr_data_type, sectors, a, count, flags)?;

    if sectors > 0 {
        a.set_data_type(ptr_data_type);
    }
    Ok(())
}

/// A pointer to a device the filesystem doesn't have: reported, ratelimited,
/// and check_allocations scheduled - an error only if scheduling it is.
#[cold]
fn trigger_pointer_dev_missing(fs: &Fs, k: BkeySC<'_>, dev: u32, insert: bool) -> Result<(), BchError> {
    // thrown to be counted and traced; what's returned is the message's
    if insert {
        let _ = fs.err(Errcode::trigger_pointer);
    }

    let mut msg = ratelimit!(fs.log()).msg();
    prt!(&mut msg, "Error while {} key:\n", if insert { "inserting" } else { "deleting" });
    fs.dev_missing_bkey_msg(k, dev, &mut msg)
}

/// The pointers @old and @new both have, at the same index, in extents of the
/// same size: each one's bucket counts the same for both. Not cached ones,
/// which may be stale: only their alloc keys say.
#[inline(never)]
fn ptrs_in_both(fs: &Fs, old: BkeySC<'_, Ptrs>, new: BkeySC<'_, Ptrs>) -> PtrBits {
    let mut both = PtrBits::ZERO;
    if old.k.size == new.k.size {
        for (i, (a, b)) in (0..both.len()).zip(old.ptrs_decoded(fs).zip(new.ptrs_decoded(fs))) {
            both.set(i, !a.p.ptr.cached() && (a.p.ptr, a.p.crc, a.p.ec) == (b.p.ptr, b.p.crc, b.p.ec));
        }
    }
    both
}

/// A pointer's bucket - its sectors and its backpointer - in the alloc key,
/// and in gc's copy with gc. Returns the pointer's sectors on disk, negative
/// going out.
fn trigger_pointer(t: &TransAttempt<'_>, btree: Btree, level: u32, k: BkeySC<'_>, in_both: bool,
                   d: &DecodedPtr<'_>, flags: UpdateTriggerFlags) -> Result<i64, BchError> {
    let fs = t.fs();
    let p = &d.p;
    let insert = !flags.contains(UpdateTriggerFlags::OVERWRITE);

    let mut bp = extent_ptr_to_bp(fs, btree, level, k, d);
    let bp_data_type = bp.v.data_type.get();
    let sectors = if insert { i64::from(bp.v.bucket_len) } else { -i64::from(bp.v.bucket_len) };

    let dev = u32::from(p.ptr.dev());
    if unlikely(dev == MEMBER_INVALID) {
        outline_cold();
        if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) && p.ec.is_some() {
            if !insert {
                bp.k.set_key_type(BkeyType::deleted);
                bp.k.set_val_bytes(0);
            }
            t.update_buffered(Btree::stripe_backpointers, &bp)?;
        }
        return Ok(sectors);
    }

    let Some(ca) = fs.dev_get(dev) else {
        outline_cold();
        trigger_pointer_dev_missing(fs, k, dev, insert)?;
        return Ok(sectors);
    };

    let bucket = ca.ptr_bucket_pos(&p.ptr);
    if !ca.bucket_valid(bucket.offset) {
        outline_cold();
        if insert {
            ca.bucket_missing(bucket.offset);
            if !flags.contains(UpdateTriggerFlags::INSERT_NOFAIL) {
                return fs.throw(Errcode::trigger_pointer);
            }
        }
        return Ok(sectors);
    }

    if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        // in both keys, the alloc key would end up as it is: not worth a btree
        // node read to find that out
        if !in_both {
            t.start_alloc_update(bucket, UpdateTriggerFlags::empty(),
                                 |a| mark_pointer(t, &ca, k, p, bp_data_type, sectors, a.v_mut(), flags))?;
        }
        bucket_backpointer_mod(t, k, &mut bp, insert)?;
    }

    if unlikely(flags.contains(UpdateTriggerFlags::GC)) {
        outline_cold();
        let g = ca.gc_bucket(bucket.offset).expect("gc has every valid bucket's");
        t.gc_bucket_mod(&ca, g, flags, |a| mark_pointer(t, &ca, k, p, bp_data_type, sectors, a, flags))?;
    }

    Ok(sectors)
}

/// An extent's erasure coded pointer, to a stripe it isn't part of - gone, or
/// with block pointers that don't match: logged, counted as an fsck error to
/// fix, and check_allocations scheduled to recount the stripe's blocks. Its
/// block isn't counted, rather than going emergency read-only.
#[cold]
fn mark_stripe_ptr_no_match(t: &TransAttempt<'_>, k: BkeySC<'_>, idx: u64) -> Result<(), BchError> {
    let fs = t.fs();
    let mut msg = ratelimit!(fs.log()).msg();

    prt!(&mut msg, "extent doesn't match stripe {idx}, not updating stripe block accounting\n  while marking {}\n",
         k.to_text(fs));
    count_fsck_err(fs, id::stripe_update_stale_stripe_ptr, &mut msg);
    let _ = passes::run_explicit(fs, &mut msg, RecoveryPass::check_allocations,
                                 RunRecoveryPassFlags::empty());
    Ok(())
}

/// An erasure coded pointer's sectors, in its block of the stripe - the key
/// in the stripes btree, and gc's copy with gc - and in the stripe's replicas
/// accounting.
#[inline(never)]
fn trigger_stripe_ptr(t: &TransAttempt<'_>, k: BkeySC<'_>, ec: ExtentStripePtr, ptr: &ExtentPtr,
                      data_type: DataType, sectors: i64, flags: UpdateTriggerFlags)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let (idx, block) = (ec.idx(), ec.block());

    if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx),
                                      BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
        // gone, or not this extent's: either way, not part of the stripe
        let Some(s) = iter.peek_slot(t)?
            .and_then(|s| s.arm::<Stripe>())
            .filter(|s| ptr_matches_stripe(*s, ec, ptr)) else {
            return mark_stripe_ptr_no_match(t, k, idx);
        };
        let mut s = t.bkey_make_mut_noupdate(s)?;

        s.v().csum_type_check(fs)?;
        let n = &mut s.v_mut().blockcounts_mut().expect("a checksum type this version knows")[usize::from(block)];
        n.set((i64::from(n.get()) + sectors) as u16);

        let acct = bkey_to_replicas(fs, s.as_sc().into()).accounting_pos(data_type);
        t.update(&iter, s, UpdateTriggerFlags::empty())?;
        return accounting::add_at(t, &acct, &[sectors], false);
    }

    if flags.contains(UpdateTriggerFlags::GC) {
        let Ok(m) = fs.ec.gc_stripe_alloc(idx) else {
            fs.log().err(message!("error allocating memory for gc_stripes, idx {idx}"));
            return fs.throw(Errcode::ENOMEM_mark_stripe_ptr);
        };

        let acct = {
            let mut m = m.lock.lock();
            if !m.alive() || !ptr_matches_stripe_m(&m, ec, ptr) {
                drop(m);
                return mark_stripe_ptr_no_match(t, k, idx);
            }

            let b = &mut m.block_sectors[usize::from(block)];
            *b = (i64::from(*b) + sectors) as u16;

            m.r.accounting_pos(data_type)
        };
        accounting::add_at(t, &acct, &[sectors], true)?;
    }

    Ok(())
}

/// One key's part of the extent trigger, going in or out by @flags: each
/// pointer's bucket and stripe, then the key's accounting - replicas,
/// compression, its snapshot's, and its btree's or inode's.
fn trigger_extent_key(t: &TransAttempt<'_>, btree: Btree, level: u32, k: BkeySC<'_, Ptrs>,
                      in_both: PtrBits, flags: UpdateTriggerFlags) -> Result<(), BchError> {
    let fs = t.fs();
    let gc = flags.contains(UpdateTriggerFlags::GC);
    let insert = !flags.contains(UpdateTriggerFlags::OVERWRITE);
    let nr: i64 = if insert { 1 } else { -1 };
    let data_type = if k.is::<BtreePtrs>() { DataType::btree } else { DataType::user };

    let mut replicas_sectors = 0i64;
    let mut devs = ArrayVec::<u8, { BKEY_PTRS_MAX as usize }>::new();
    let mut nr_required = 1;

    // for each run of pointers of one compression type
    let compression_add = |type_: CompressionType, mut v: accounting::CompressionCounters<i64>| {
        if !insert {
            v = v.map(i64::wrapping_neg);
        }
        accounting::add(t, accounting::Compression { type_: type_.into() }, v, gc)
    };
    let one_extent = accounting::CompressionCounters { nr_extents: 1, ..Default::default() };
    let mut compression_type = CompressionType::none;
    let mut compression = one_extent;

    let mut in_both = in_both.into_iter();
    for d in k.ptrs_decoded(fs) {
        let p = &d.p;
        let disk_sectors = match trigger_pointer(t, btree, level, k.into(), in_both.next().unwrap_or(false), &d, flags) {
            Ok(s) => s,
            // only a cached pointer is ever stale: it isn't counted
            Err(e) if e.matches(Errcode::cached_ptr_stale) => continue,
            Err(e) => return Err(e),
        };

        if p.ptr.cached() {
            mod_dev_cached_sectors(t, p.ptr.dev().into(), disk_sectors, gc)?;
        } else if let Some(ec) = p.ec {
            trigger_stripe_ptr(t, k.into(), ec, &p.ptr, data_type, disk_sectors, flags)?;
            // with an erasure coded pointer, its other dirty pointers aren't
            // needed to mount
            nr_required = 0;
        } else {
            replicas_sectors += disk_sectors;
            devs.insert(devs.partition_point(|&d| d < p.ptr.dev()), p.ptr.dev());
        }

        if compression_type != CompressionType::none && p.crc.compression_type != compression_type {
            compression_add(compression_type, compression)?;
            compression = one_extent;
        }
        compression_type = p.crc.compression_type.get();
        if compression_type != CompressionType::none {
            compression.uncompressed += i64::from(p.crc.uncompressed_size);
            compression.compressed += i64::from(p.crc.compressed_size);
        }
    }

    if !devs.is_empty() {
        accounting::add_at(t, &replicas_acct(data_type, nr_required, &devs), &[replicas_sectors], gc)?;
    }

    // an extent counts its own key here, not by trigger_snapshot_nr_keys(),
    // as part of the sectors it adds anyway
    if level == 0 && k.k.p.snapshot != 0 {
        accounting::add(t, accounting::Snapshot { id: k.k.p.snapshot, btree }, accounting::SnapshotCounters {
            keys: nr, key_bytes: nr * k.k.bytes() as i64, sectors: replicas_sectors,
        }, gc)?;
    }

    if compression_type != CompressionType::none {
        compression_add(compression_type, compression)?;
    }

    if level != 0 {
        accounting::add(t, accounting::Btree { id: btree }, accounting::BtreeCounters {
            sectors: replicas_sectors, nodes: nr, interior: if level > 1 { nr } else { 0 },
        }, gc)
    } else {
        accounting::add(t, accounting::Inum { inum: k.k.p.inode }, accounting::InumCounters {
            nr_extents: nr, sectors: nr * i64::from(k.k.size), disk_sectors: replicas_sectors,
        }, gc)
    }
}

/// The trigger of every key type with pointers: each key's pointers and
/// accounting - the old one's out, the new one's in - if its pointers
/// changed, and reconcile's part.
pub(crate) fn trigger_extent(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    {
        let (old, new) = (op.old.arm::<Ptrs>(), op.new.as_sc().arm::<Ptrs>());
        let old_entries = old.as_ref().map_or(&[][..], |k| k.entry_bytes());
        let new_entries = new.as_ref().map_or(&[][..], |k| k.entry_bytes());
        if old_entries == new_entries {
            return Ok(());
        }
    }

    if !op.flags.intersects(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::GC) {
        return Ok(());
    }

    if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::INSERT) &&
       !op.flags.contains(UpdateTriggerFlags::SET_NEEDS_RECONCILE_DONE) &&
       op.level == 0 && !op.new.k().key_type().is_deleted() {
        extent_trigger_set_needs_reconcile(t, op)?;
    }

    // either deleted, or of this trigger's type
    let (old, new) = (op.old.arm::<Ptrs>(), BkeySC::from(&op.new).arm::<Ptrs>());
    let in_both = old.zip(new).map_or(PtrBits::ZERO, |(old, new)| ptrs_in_both(t.fs(), old, new));
    if let Some(k) = old {
        trigger_extent_key(t, op.btree, op.level, k, in_both, op.flags - UpdateTriggerFlags::INSERT)?;
    }
    if let Some(k) = new {
        trigger_extent_key(t, op.btree, op.level, k, in_both, op.flags - UpdateTriggerFlags::OVERWRITE)?;
    }

    trigger_extent_reconcile(t, op)
}

/// A reservation's sectors, by replica count - and in a snapshot, its key,
/// and the sectors it reserves at all its replicas: reservations carry no
/// pointers, so the snapshot's sectors, summed from extents' pointers, never
/// had them.
pub(crate) fn trigger_reservation(t: &TransAttempt<'_>, op: &TriggerOp<'_, '_>) -> Result<(), BchError> {
    if !op.flags.intersects(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::GC) {
        return Ok(());
    }
    let gc = op.flags.contains(UpdateTriggerFlags::GC);

    op.run_overwrite_then_insert(|k, flags| {
        let nr_replicas = k.arm::<Reservation>().expect("a reservation").v().nr_replicas;
        let nr: i64 = if flags.contains(UpdateTriggerFlags::OVERWRITE) { -1 } else { 1 };
        let sectors = nr * i64::from(k.k.size);

        accounting::add(t, accounting::PersistentReserved { nr_replicas },
                        accounting::PersistentReservedCounters { sectors }, gc)?;

        if op.level == 0 && k.k.p.snapshot != 0 {
            accounting::add(t, accounting::Snapshot { id: k.k.p.snapshot, btree: op.btree }, accounting::SnapshotCounters {
                keys: nr, key_bytes: nr * k.k.bytes() as i64, sectors: sectors * i64::from(nr_replicas),
            }, gc)?;
        }
        Ok(())
    })
}

fn snapshot_key_counted(k: BkeySC<'_>) -> bool {
    k.k.p.snapshot != 0 &&
        !k.k.key_type().is_extent_whiteout() &&
        !k.is::<Extent>() &&
        !k.is::<Reservation>()
}

/// The delta from @op's old key to its new - the transactional dispatch
/// passes a deleted key for the side not running, the gc and mem dispatch
/// both real keys at once. Not in the atomic phase, which only applies deltas
/// already staged.
pub(crate) fn trigger_snapshot_nr_keys(t: &TransAttempt<'_>, op: &TriggerOp<'_, '_>) -> Result<(), BchError> {
    if op.level != 0 || op.flags.contains(UpdateTriggerFlags::ATOMIC) {
        return Ok(());
    }

    let counted = |k: BkeySC<'_>| snapshot_key_counted(k).then(|| k.k.bytes() as i64);
    let (new, old) = (counted(op.new.as_sc()), counted(op.old));

    let nr    = i64::from(new.is_some()) - i64::from(old.is_some());
    let bytes = new.unwrap_or(0) - old.unwrap_or(0);
    if nr == 0 && bytes == 0 {
        return Ok(());
    }

    accounting::add(t, accounting::Snapshot { id: op.new.k().p.snapshot, btree: op.btree },
                    accounting::SnapshotCounters { keys: nr, key_bytes: bytes, sectors: 0 },
                    op.flags.contains(UpdateTriggerFlags::GC))
}

fn trans_mark_metadata_bucket_key(t: &TransAttempt<'_>, ca: &Dev, b: u64,
                                  data_type: DataType, sectors: u32) -> Result<(), BchError> {
    let fs = t.fs();
    let mut iter = BtreeIter::new(t, Btree::alloc, pos(ca.dev_idx.into(), b),
                                  BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
    let k = iter.peek_slot(t)?.expect("peek_slot() has a key at every position");
    let mut a = t.alloc_to_v4_mut(k)?;

    let cur = a.v().data_type();
    if cur != DataType::free && data_type != DataType::free && cur != data_type {
        let mut msg = fs.log().msg();
        prt!(&mut msg, "bucket {}:{b} gen {} different types of data in same bucket: {}, {}\nwhile marking {}\n",
             ca.dev_idx, a.v().generation, data_type_str(cur),
             data_type_str(data_type), data_type_str(data_type));
        count_fsck_err(fs, id::bucket_metadata_type_mismatch, &mut msg);
        passes::run_explicit(fs, &mut msg, RecoveryPass::check_allocations,
                             RunRecoveryPassFlags::empty())?;
        return fs.throw(Errcode::metadata_bucket_inconsistency);
    }

    if cur != data_type || a.v().dirty_sectors != sectors {
        a.v_mut().data_type.set(data_type);
        a.v_mut().dirty_sectors = sectors;
        t.update(&iter, a, UpdateTriggerFlags::empty())?;
    }
    Ok(())
}

fn mark_metadata_bucket_gc(t: &TransAttempt<'_>, ca: &Dev, b: u64, data_type: DataType,
                           sectors: u32, flags: UpdateTriggerFlags) -> Result<(), BchError> {
    let fs = t.fs();
    let Some(g) = ca.gc_bucket(b) else {
        fs_inconsistent(fs, message!("reference to invalid bucket on device {} when marking metadata type {}",
                                     ca.dev_idx, data_type_str(data_type)));
        return fs.throw(Errcode::metadata_bucket_inconsistency);
    };

    t.gc_bucket_mod(ca, g, flags, |a| {
        let cur = a.data_type();
        if cur != DataType::free && cur != data_type {
            fs_inconsistent(fs, message!("different types of data in same bucket: {}, {}",
                                         data_type_str(cur), data_type_str(data_type)));
            return fs.throw(Errcode::metadata_bucket_inconsistency);
        }
        if u64::from(a.dirty_sectors) + u64::from(sectors) > u64::from(ca.mi.bucket_size()) {
            fs_inconsistent(fs, message!(
                "bucket {}:{b} gen {} data type {} sector count overflow: {} + {sectors} > bucket size",
                ca.dev_idx, a.generation, data_type_str(if cur != DataType::free { cur } else { data_type }),
                a.dirty_sectors));
            return fs.throw(Errcode::metadata_bucket_inconsistency);
        }

        a.data_type.set(data_type);
        a.dirty_sectors += sectors;
        Ok(())
    })
}

/// @data_type free unmarks it.
pub fn trans_mark_metadata_bucket(trans: &TransGuard<'_>, ca: &Dev, b: u64, data_type: DataType,
                                  sectors: u32, flags: UpdateTriggerFlags) -> Result<(), BchError> {
    assert!(matches!(data_type, DataType::free | DataType::sb | DataType::journal),
            "marking {} as metadata", data_type_str(data_type));

    // a backup superblock can be past the end of the usable space
    if b >= ca.mi.nbuckets() {
        return Ok(());
    }

    if flags.contains(UpdateTriggerFlags::GC) {
        trans.lockrestart_do(|t| mark_metadata_bucket_gc(t, ca, b, data_type, sectors, flags))
    } else if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        trans.commit_do(None, CommitOpts::new().watermark(Watermark::btree),
                        |t| trans_mark_metadata_bucket_key(t, ca, b, data_type, sectors))
    } else {
        panic!("marking metadata, neither gc nor transactional");
    }
}

/// Into @bucket, a bucket and its sectors so far, marked when @range moves
/// past it.
fn trans_mark_metadata_sectors(trans: &TransGuard<'_>, ca: &Dev, range: core::ops::Range<u64>,
                               data_type: DataType, bucket: &mut (u64, u32),
                               flags: UpdateTriggerFlags) -> Result<(), BchError> {
    let mut start = range.start;
    loop {
        let b = ca.sector_to_bucket(start);
        let sectors = (ca.bucket_to_sector(b + 1).min(range.end) - start) as u32;

        if b != bucket.0 && bucket.1 != 0 {
            trans_mark_metadata_bucket(trans, ca, bucket.0, data_type, bucket.1, flags)?;
            bucket.1 = 0;
        }

        bucket.0  = b;
        bucket.1 += sectors;
        start    += u64::from(sectors);
        if start >= range.end {
            return Ok(());
        }
    }
}

fn trans_mark_dev_sb_in(trans: &TransGuard<'_>, ca: &Dev, flags: UpdateTriggerFlags)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    let layout = {
        let sb = fs.sb_lock();
        fs.dev_sb(&sb, ca).expect("marking a device with no superblock").sb().layout
    };
    let sb_sectors = 1u64 << layout.sb_max_size_bits;
    let sb_sector = u64::from(Sb::SECTOR);
    let mut bucket = (0, 0);

    for offset in layout.sb_offset[..usize::from(layout.nr_superblocks)].iter().map(|o| o.get()) {
        if offset == sb_sector {
            trans_mark_metadata_sectors(trans, ca, 0..sb_sector, DataType::sb, &mut bucket, flags)?;
        }
        trans_mark_metadata_sectors(trans, ca, offset..offset + sb_sectors, DataType::sb, &mut bucket, flags)?;
    }
    if bucket.1 != 0 {
        trans_mark_metadata_bucket(trans, ca, bucket.0, DataType::sb, bucket.1, flags)?;
    }

    /* each under the journal lock: marking sleeps */
    let owned = |i| ca.with_journal_ring(|r| r.buckets().get(i).map(|&b| r.owns(b).then_some(b)));
    for b in (0..).map_while(owned).flatten() {
        trans_mark_metadata_bucket(trans, ca, b, DataType::journal, ca.mi.bucket_size().into(), flags)?;
    }
    Ok(())
}

impl Fs {
    pub fn trans_mark_dev_sb(&self, ca: &Dev, flags: UpdateTriggerFlags) -> Result<(), BchError> {
        let trans = btree_trans!(self);
        self.log().err_fn(trans_mark_dev_sb_in(&trans, ca, flags))
    }

    pub fn trans_mark_dev_sbs(&self, flags: UpdateTriggerFlags) -> Result<(), BchError> {
        for ca in self.online_members() {
            // marked again, even if it was: harmless if not needed, and a
            // superblock or journal bucket allocated twice would be painful
            self.dev_add_initialize(&ca)?;
            self.trans_mark_dev_sb(&ca, flags)?;
        }
        Ok(())
    }

    pub fn buckets_nouse_alloc(&self) -> Result<(), BchError> {
        for ca in self.members() {
            assert!(ca.buckets_nouse.bits(&read_lock()).is_empty(), "buckets_nouse allocated twice");
            ca.buckets_nouse.alloc(ca.mi.nbuckets())
                .or_else(|_| self.throw(Errcode::ENOMEM_buckets_nouse))?;
        }
        Ok(())
    }

}

crate::recovery_pass!(trans_mark_dev_sbs => |fs: &Fs| fs.trans_mark_dev_sbs(UpdateTriggerFlags::TRANSACTIONAL));

impl Dev {
    /// Its buckets' generations at @nbuckets - as many of the old copied as
    /// both have - and its bucket bitmaps with them; nothing changed on
    /// failure.
    pub fn buckets_resize(&self, state: &StateLockWrite<'_>, nbuckets: u64) -> Result<(), BchError> {
        let fs = self.fs();
        let gens = state.writer_of(&self.bucket_gens);
        if gens.read_head(&read_lock()).is_some() && !self.buckets_nouse.bits(&read_lock()).is_empty() {
            return fs.throw(Errcode::no_resize_with_buckets_nouse);
        }

        let head = BucketGensHead {
            first_bucket:         self.mi.first_bucket(),
            nbuckets_minus_first: (nbuckets - u64::from(self.mi.first_bucket())) as usize,
        };
        gens.rebuild_head(nbuckets as usize, head, |old, gens| {
            for (new, old) in gens.iter_mut().zip(old.map_or(&[][..], |(_, old)| old)) {
                *new.get_mut() = old.load(Ordering::Relaxed);
            }
            self.bucket_backpointer_mismatch.resize(self, nbuckets).or_else(|_| self.fs().throw(Errcode::ENOMEM_backpointer_mismatches_bitmap))?;
            self.bucket_backpointer_empty.resize(self, nbuckets).or_else(|_| self.fs().throw(Errcode::ENOMEM_backpointer_mismatches_bitmap))
        }).or_else(|_| fs.throw(Errcode::ENOMEM_bucket_gens))?
    }

    pub fn buckets_alloc(self: Pin<&mut Self>) -> Result<(), BchError> {
        let this = self.project();
        match PerCpu::alloc() {
            Ok(u)  => *this.usage = u,
            Err(_) => return this.fs.throw(Errcode::ENOMEM_usage_init),
        }
        // a new device: no old gens to keep, no backpointer bitmaps to resize
        let mi = this.mi.get();
        let head = BucketGensHead {
            first_bucket:         mi.first_bucket,
            nbuckets_minus_first: (mi.nbuckets - u64::from(mi.first_bucket)) as usize,
        };
        let gens = this.bucket_gens.published_writer_mut();
        debug_assert!(gens.read_head(&read_lock()).is_none(), "bucket gens allocated twice");
        if gens.rebuild_head(mi.nbuckets as usize, head, |_, _| Ok::<(), Infallible>(())).is_err() {
            return this.fs.throw(Errcode::ENOMEM_bucket_gens);
        }
        Ok(())
    }

    /// Its buckets by data type, every CPU's count summed - not under any
    /// lock, so only near enough.
    pub fn usage_read_fast(&self) -> DevUsage {
        let mut u = DevUsage::default();
        self.usage_read_fast_into(&mut u);
        u
    }

    /// The allocator's: only the bucket counts, a third of each CPU's usage,
    /// in one sweep - into @u, neither returned nor inlined, as either way
    /// it's made in the allocator's frame and copied.
    #[inline(never)]
    pub fn usage_read_fast_into(&self, u: &mut DevUsage) {
        *u = DevUsage::default();
        for cpu in self.usage.get().cpus() {
            for (i, b) in u.buckets.iter_mut().enumerate() {
                *b = b.wrapping_add(percpu_field!(cpu, d[i].buckets).get());
            }
        }
        u.clamp_nonnegative();
    }

    /// Copygc's: another third of each CPU's usage.
    pub fn fragmented_read_fast(&self) -> [u64; DataType::NR as usize] {
        let mut f = [0u64; DataType::NR as usize];
        for cpu in self.usage.get().cpus() {
            for (i, s) in f.iter_mut().enumerate() {
                *s = s.wrapping_add(percpu_field!(cpu, d[i].fragmented).get());
            }
        }
        f.clamp_nonnegative();
        f
    }

    pub fn usage_full_read_fast_into(&self, u: &mut DevUsageFull) {
        self.usage.sum_nonnegative_into(u)
    }

    pub fn usage_to_text(&self, out: &mut Printbuf, usage: &DevUsageFull) {
        if out.nr_tabstops() < 5 {
            out.tabstops_reset();
            for spaces in [12, 16, 16, 16, 16] {
                out.tabstop_push(spaces);
            }
        }

        write!(out, "\tbuckets\rsectors\rfragmented\r\n");
        for (i, u) in usage.d.iter().enumerate() {
            DataType(u32::from(i as u8)).to_text(out);
            write!(out, "\t{}\r{}\r{}\r\n", u.buckets, u.sectors, u.fragmented);
        }
        write!(out, "capacity\t{}\r\n", self.mi.nbuckets());
    }

    /// None if @b isn't one of the device's.
    pub fn bucket_gen_ref<'a>(&'a self, b: u64, rcu: &'a ReadGuard) -> Option<&'a AtomicU8> {
        let (h, gens) = self.bucket_gens.read_head(rcu)?;
        (b.wrapping_sub(h.first_bucket.into()) < h.nbuckets_minus_first as u64)
            .then(|| gens.get(b as usize))
            .flatten()
    }

    pub fn bucket_gen(&self, b: u64, rcu: &ReadGuard) -> Option<u8> {
        self.bucket_gen_ref(b, rcu).map(|g| g.load(Ordering::Relaxed))
    }

    /// How many generations @ptr's bucket has moved on from it - None for a
    /// bucket the device doesn't have.
    pub fn ptr_stale(&self, ptr: &ExtentPtr, rcu: &ReadGuard) -> Option<u8> {
        Some(gen_after(self.bucket_gen(self.ptr_bucket(ptr), rcu)?, ptr.generation()))
    }

    /// Whether @ptr's bucket has moved on from it, or isn't the device's.
    pub fn dev_ptr_stale(&self, ptr: &ExtentPtr, rcu: &ReadGuard) -> bool {
        self.ptr_stale(ptr, rcu) != Some(0)
    }
}

/// The bucket @v encodes - device in the top 16 bits, bucket in the low 48 -
/// as the lru btree's targets and need_discard's positions do.
pub fn u64_to_bucket(v: u64) -> Bpos {
    pos(v >> 48, v & ((1 << 48) - 1))
}

pub fn bucket_to_u64(bucket: impl BposFields) -> u64 {
    bucket.inode() << 48 | (bucket.offset() & ((1 << 48) - 1))
}

/// How far generation @a is past @b - negative if it's before.
pub fn gen_cmp(a: u8, b: u8) -> i8 {
    a.wrapping_sub(b) as i8
}

/// 0 if @a isn't past @b.
pub fn gen_after(a: u8, b: u8) -> u8 {
    gen_cmp(a, b).max(0) as u8
}
