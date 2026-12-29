// SPDX-License-Identifier: GPL-2.0

//! A stripe being made's buckets, and its slot.
//!
//! Its blocks are buckets the allocator opens for it, parity first, then
//! data, one at a time, each as near as it can be to the centroid - where the
//! stripe's other blocks are on average, as fractions of their devices - so a
//! stripe's blocks sit at the same place on each device. Distinct failure
//! domains are a hard requirement. With too few devices to fill it, a stripe
//! may shrink to the blocks it got.

use crate::btree::bkey::{bkey_gt, pos};
use crate::data_structures::dst_room::DstInit;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, LoopFlow, TransAttempt};
use crate::util::errno::Errno;
use crate::data::ec::format::Stripe;
use crate::alloc::capacity::ReservationFlags;
use crate::alloc::dev_select::DevStripeState;
use crate::alloc::foreground::{AllocRequest, OpenBuckets, Watermark};
use crate::data::ec::head::{DevStripes, EcDevStripeState};
use crate::data::extents_format::ExtentPtr;
use crate::data::write::WriteFlags;
use crate::init::dev::{DevsList, DevsMask};
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::ec::open::OpenStripe;
use crate::data::ec::stripe::{StripeBlockMask, StripeKey};
use crate::data::ec::stripe_new::{BlockDevsMut, Internal, InternalGuard, Slot, StripeBlock};
use crate::data::ec::stripe_new_reuse::{should_reuse_stripe, try_stripe_reuse};
use crate::data::ec::trigger::ec_stripe_mem_alloc;
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::types::Align8U64;
use crate::util::{rcu::read_lock, vstructs::Validated};
use core::sync::atomic::Ordering;
use crate::format::{Btree, DataType, BKEY_PTRS_MAX, BKEY_VAL_U64s_MAX, CsumType};

/// 0 for none.
fn blocks_centroid(fs: &Fs, v: &Stripe<Validated>, blocks: &[Slot]) -> u64 {
    let rcu = read_lock();
    let (sum, nr) = blocks.iter().enumerate()
        .filter(|(i, b)| *i < usize::from(v.nr_blocks) && b.gotten())
        .map(|(i, _)| v.block_ptrs()[i])
        .filter(|p| u32::from(p.dev()) != MEMBER_INVALID)
        .filter_map(|p| fs.dev_rcu(p.dev().into(), &rcu).map(|ca| ca.offset_to_frac(p.offset())))
        .fold((0u64, 0u64), |(sum, nr), f| (sum.wrapping_add(f), nr + 1));
    if nr != 0 { sum / nr } else { 0 }
}

/// One at a time: the centroid moves as they're placed.
#[allow(clippy::too_many_arguments)]
fn alloc_blocks(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>, stripe: &mut DevStripeState,
                v: &mut Stripe<Validated>, blocks: &mut [Slot], block_devs: &BlockDevsMut,
                data_type: DataType, slots: core::ops::Range<usize>, have: &mut usize)
    -> Result<(), BchError>
{
    let fs = t.fs();
    while *have < slots.len() {
        req.nr_replicas = (*have + 1) as u8;
        req.nr_effective = *have as u32;
        req.data_type = data_type;
        req.target_frac = blocks_centroid(fs, v, blocks);

        let ret = t.bucket_alloc_set(req, stripe);
        for ob in req.ptrs.drain(..).map(|i| i.into_ob(fs)) {
            let j = slots.clone().find(|&j| !blocks[j].gotten()).expect("a block left to fill");
            req.devs_may_alloc.set(ob.id().dev().into(), false);
            v.block_ptrs_mut()[j] = ob.ptr();
            block_devs.add(ob.id().dev().into());
            blocks[j].fill(StripeBlock::Pinned(ob));
            *have += 1;
        }
        ret?;
    }
    Ok(())
}

fn alloc_buckets(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>, stripes: &mut DevStripes,
                 s: &mut InternalGuard<'_>) -> Result<(), BchError> {
    let fs = t.fs();
    let (s, block_devs) = s.parts();
    let v = s.new_stripe.stripe_mut();
    let (nr_blocks, nr_parity) = (usize::from(v.nr_blocks), usize::from(v.nr_redundant));
    let nr_data = v.nr_data() as usize;

    req.bits.set_new_stripe_alloc(true);
    req.bits.set_failure_domains_required(true);
    // rebuilt: a request can come twice - a full stripe, then reuse - and the
    // first's released buckets would exclude their domains
    req.devs_chosen = DevsMask::default();
    // as the sector allocator, which we bypass, would
    req.devs_may_alloc &= fs.allocator.rw_devs[DataType::user].as_bitslice();

    let (mut have_data, mut have_parity) = (0, 0);
    for i in (0..nr_blocks).filter(|&i| s.blocks[i].gotten()) {
        let dev = v.block_ptrs()[i].dev();
        // a block on a removed device isn't repaired here: that needs its
        // extents updated
        if u32::from(dev) != MEMBER_INVALID {
            req.devs_may_alloc.set(dev.into(), false);
            req.devs_chosen.set(dev.into(), true);
        }
        if i < nr_data { have_data += 1 } else { have_parity += 1 }
    }
    assert!(have_data <= nr_data && have_parity <= nr_parity,
            "new stripe with {have_data}/{nr_data} data blocks and {have_parity}/{nr_parity} parity");

    let blocks = &mut s.blocks;
    alloc_blocks(t, req, &mut stripes.parity_stripe, v, blocks, block_devs, DataType::parity,
                 nr_data..nr_blocks, &mut have_parity)?;
    alloc_blocks(t, req, &mut stripes.block_stripe, v, blocks, block_devs, DataType::user,
                 0..nr_data, &mut have_data)
}

/// With every block allocated, a new block far from the others' centroid - by
/// their mean absolute deviation - is tried again, nearer, and kept if that
/// halves its distance. Blocks @had (a reused stripe's) are anchors; claimed
/// ones can't move. Best effort: a failed allocation keeps the original.
/// Not inlined: new_stripe_alloc_buckets()'s frame is under every bucket
/// allocation.
#[inline(never)]
fn reallocate_outliers(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>, s: &mut InternalGuard<'_>,
                       had: &StripeBlockMask) -> Result<(), BchError> {
    const MAX: usize = BKEY_PTRS_MAX as usize;
    let fs = t.fs();
    let (s, block_devs) = s.parts();

    // as device fractions: devices' sizes may differ. Kept as u32s - a
    // pointer's is below one - as the array is in the frame the allocations
    // run under
    let narrow = |f: u64| u32::try_from(f).expect("a pointer on its device, its fraction of it below one");
    let mut frac = [None::<u32>; MAX];
    {
        let v = s.new_stripe.stripe().v();
        let rcu = read_lock();
        for i in (0..MAX).filter(|&i| s.blocks[i].gotten()) {
            let Some(p) = v.block_ptrs().get(i) else { continue };
            if u32::from(p.dev()) != MEMBER_INVALID {
                frac[i] = fs.dev_rcu(p.dev().into(), &rcu).map(|ca| narrow(ca.offset_to_frac(p.offset())));
            }
        }
    }
    let nr = frac.iter().flatten().count() as u64;
    if nr < 3 {
        return Ok(());
    }
    let mut sum = frac.iter().flatten().fold(0u64, |sum, &f| sum.wrapping_add(f.into()));

    let flags = req.flags;
    req.flags |= WriteFlags::alloc_nowait;
    let mut ret = Ok(());

    for i in 0..MAX {
        let Some(fi) = frac[i].map(u64::from) else { continue };
        if had[i] || s.blocks[i].allocated() {
            continue;
        }

        // the others': an outlier would inflate a deviation of all of them
        // enough to mask itself
        let centroid = sum.wrapping_sub(fi) / (nr - 1);
        let mad = frac.iter().enumerate()
            .filter_map(|(j, f)| f.filter(|_| j != i))
            .fold(0u64, |mad, f| mad.wrapping_add(u64::from(f).abs_diff(centroid))) / (nr - 1);
        let dist = fi.abs_diff(centroid);
        if dist <= mad.wrapping_mul(2) {
            continue;
        }

        let dev = s.new_stripe.stripe().v().block_ptrs()[i].dev();
        let Some(ca) = fs.dev_get(dev.into()) else { continue };
        // nothing nearer, within a bucket
        if dist <= ca.offset_to_frac(ca.mi.bucket_size().into()) {
            continue;
        }

        req.target_frac = centroid;
        let ob = match t.bucket_alloc(req, &ca) {
            Ok(ob) => ob,
            Err(e) if e.is_restart() => {
                ret = Err(e);
                break;
            }
            Err(_) => continue,
        };
        let new_ptr = ob.ptr();
        let new_frac = ca.offset_to_frac(new_ptr.offset());

        // nothing's written to a new block yet
        if new_frac.abs_diff(centroid) < dist / 2 {
            block_devs.add(ob.id().dev().into());
            let old = core::mem::replace(&mut s.blocks[i], Slot::Bucket(StripeBlock::Pinned(ob)));
            assert!(matches!(old, Slot::Bucket(_)), "reallocating a stripe block that isn't a new bucket");
            sum = sum.wrapping_add(new_frac).wrapping_sub(fi);
            frac[i] = Some(narrow(new_frac));
            s.new_stripe.stripe_mut().block_ptrs_mut()[i] = new_ptr;
        }
    }

    req.flags = flags;
    req.target_frac = 0;
    ret
}

/// Copygc is asking, or no space is coming on the devices that failed - those
/// in @req's trace, whose wait alloc_wait_advanced() wakes.
fn will_not_allocate(fs: &Fs, req: &AllocRequest<'_, '_>) -> bool {
    if req.watermark == Watermark::copygc {
        return true;
    }
    let mark = fs.mark_lock().read();
    let rcu = read_lock();
    let coming = req.trace_failed()
        .filter_map(|(dev, _)| fs.dev_rcu(dev.into(), &rcu))
        .any(|ca| ca.space_coming(&ca.usage_read_fast(), &mark));
    !coming
}

/// Only data blocks are dropped - the parity's all there, see the caller -
/// and the parity moved down after the data blocks it got. Past its new
/// pointers the key is zero: checksums are written at creation.
fn shrink_to_gotten(s: &mut Internal, nr_blocks: usize, nr_parity: usize) {
    let old_nr_data = nr_blocks - nr_parity;
    assert!(s.blocks[old_nr_data..nr_blocks].iter().all(Slot::gotten), "shrinking a new stripe short of parity");
    let new_nr_data = s.blocks[..old_nr_data].iter().filter(|b| b.gotten()).count();
    let new_nr_blocks = new_nr_data + nr_parity;

    // the data blocks it got are a prefix: the old stripe's, then new ones,
    // allocated lowest first
    assert!(s.blocks[new_nr_data..old_nr_data].iter().all(|b| matches!(b, Slot::Empty)),
            "shrinking a new stripe to {new_nr_data} data blocks, with a block past them");

    for k in 0..nr_parity {
        s.blocks[new_nr_data + k] = core::mem::take(&mut s.blocks[old_nr_data + k]);
    }
    assert!(s.blocks[new_nr_blocks..].iter().all(|b| matches!(b, Slot::Empty)),
            "shrinking a new stripe to {new_nr_blocks} blocks, with a block past them");

    let v = s.new_stripe.stripe_mut();
    v.block_ptrs_mut().copy_within(old_nr_data..nr_blocks, new_nr_data);
    v.block_ptrs_mut()[new_nr_blocks..].fill(ExtentPtr::from_bits(Align8U64(0)));
    v.nr_blocks = new_nr_blocks as u8;

    let mut devs = DevsList::default();
    for (b, p) in s.blocks.iter().zip(v.block_ptrs()) {
        let ob_dev = b.bucket().map(|b| u32::from(b.id().dev()));
        assert!(ob_dev.is_none_or(|d| d == u32::from(p.dev())), "a shrunk stripe's block not on its bucket's device");
        assert!(!devs.contains(&p.dev()), "a shrunk stripe with two blocks on device {}", p.dev());
        devs.push(p.dev());
    }
}

/// With @may_shrink, if the devices it needs are full and no space is coming,
/// a stripe that got enough shrinks to what it got - else
/// stripe_insufficient_devices, and the write falls back to replication.
/// The request's left as it was.
pub(crate) fn new_stripe_alloc_buckets(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>,
                                       dev_stripe: &EcDevStripeState, s: &mut InternalGuard<'_>,
                                       may_shrink: bool)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let gotten = |s: &Internal, n: usize| s.blocks[..n].iter().filter(|b| b.gotten()).count();
    let (nr_blocks, nr_parity) = {
        let v = s.new_stripe.stripe().v();
        (usize::from(v.nr_blocks), usize::from(v.nr_redundant))
    };
    if gotten(s, nr_blocks) == nr_blocks {
        return Ok(());
    }

    let had = s.gotten();
    let mut shrunk = false;
    let mut saved = t.alloc(::pin_init::init_zeroed::<ReqSaved>())?;
    saved.save(req);

    req.devs_may_alloc = s.devs;
    if req.watermark == Watermark::copygc {
        req.flags |= WriteFlags::alloc_nowait;
    }

    let mut ret = dev_stripe.lock.lock_trans(t).and_then(|mut g| alloc_buckets(t, req, &mut g, s));

    // as C's: the errors themselves, not their classes
    let blocked = BchError::from(Errcode::bucket_alloc_blocked);
    let full = ret.err()
        .filter(|&e| may_shrink && (e == blocked || e == BchError::from(Errcode::freelist_empty)))
        .filter(|_| will_not_allocate(fs, req));
    if let Some(err) = full {
        let moving = s.blocks.iter().filter(|b| b.moving()).count();
        // The new buckets: all the parity - it's allocated first, so a stripe
        // short of it has none for its data blocks; every moving block's -
        // data blocks fill lowest first, the old stripe's first; and a data
        // block at least, unless one's being moved - and two for a new stripe,
        // or replication does better
        let need = moving + nr_parity + usize::from(moving == 0) + usize::from(s.old_block_map().is_empty());

        if s.blocks.iter().filter_map(Slot::bucket).count() >= need {
            shrink_to_gotten(s, nr_blocks, nr_parity);
            ret = Ok(());
            shrunk = true;
        } else {
            if err == blocked {
                fs.alloc_waiters_unpark();
            }
            ret = fs.throw(Errcode::stripe_insufficient_devices);
        }
    }

    // not after shrinking, which moved blocks under @had
    if ret.is_ok() && !shrunk && gotten(s, nr_blocks) == nr_blocks {
        ret = reallocate_outliers(t, req, s, &had);
    }

    saved.restore(req);
    req.target_frac = 0;
    ret
}

/// In the transaction's memory, not the stack: the mask is a bit per member,
/// at the bottom of a write path.
#[derive(::pin_init::Zeroable)]
struct ReqSaved {
    flags:          WriteFlags,
    data_type:      DataType,
    ptrs:           OpenBuckets,
    nr_replicas:    u8,
    nr_effective:   u32,
    devs_may_alloc: DevsMask,
    new_stripe_alloc:         bool,
    failure_domains_required: bool,
}

impl ReqSaved {
    fn save(&mut self, req: &mut AllocRequest<'_, '_>) {
        self.flags          = req.flags;
        self.data_type      = req.data_type;
        self.ptrs           = req.ptrs.take();
        self.nr_replicas    = req.nr_replicas;
        self.nr_effective   = req.nr_effective;
        self.devs_may_alloc = req.devs_may_alloc;
        self.new_stripe_alloc         = req.bits.new_stripe_alloc();
        self.failure_domains_required = req.bits.failure_domains_required();
    }

    fn restore(&mut self, req: &mut AllocRequest<'_, '_>) {
        req.flags          = self.flags;
        req.data_type      = self.data_type;
        req.ptrs           = self.ptrs.take();
        req.nr_replicas    = self.nr_replicas;
        req.nr_effective   = self.nr_effective;
        req.devs_may_alloc = self.devs_may_alloc;
        req.bits.set_new_stripe_alloc(self.new_stripe_alloc);
        req.bits.set_failure_domains_required(self.failure_domains_required);
    }
}

/// can_widen is set now, or a new stripe isn't one widening finds until a
/// stripes scan or fsck visits it. Checksums are per encoded_extent_max, or
/// coarser if that's too many for a key.
pub(crate) fn new_stripe_key(fs: &Fs, key: &mut StripeKey, algorithm: u8, nr_data: u8, nr_parity: u8, sectors: u16,
                             disk_label: u8) {
    let mut v = Stripe::default();
    v.sectors = sectors.into();
    v.bits.set_algorithm(algorithm);
    v.nr_blocks = nr_data + nr_parity;
    v.nr_redundant = nr_parity;
    v.csum_granularity_bits = (fs.opts().encoded_extent_max.get() >> 9).ilog2() as u8;
    v.csum_type.set(CsumType::crc32c);
    v.disk_label = disk_label;
    let can_widen = v.want_can_widen(fs.ec_rw_member_devs_nr(disk_label, sectors),
                                     fs.opts().ec_max_data_blocks.get().into());
    v.bits.set_can_widen(can_widen);

    coarsen_checksums_to_fit(&mut v);
    key.init(&v);
}

fn coarsen_checksums_to_fit(v: &mut Stripe) {
    while DstInit::size(&Stripe::new(v)) > BKEY_VAL_U64s_MAX * size_of::<u64>() {
        assert!(1u32 << v.csum_granularity_bits < u32::from(v.sectors.get()) && v.csum_granularity_bits != u8::MAX,
                "a new stripe of {} sectors too big for a key, at checksum granularity {}",
                v.sectors.get(), v.csum_granularity_bits);
        v.csum_granularity_bits += 1;
    }
}

/// The first free slot from the hint, wrapping once.
///
/// XXX: we're going to need a bitrange btree of free stripes
pub(crate) fn stripe_idx_alloc(t: &TransAttempt<'_>, s: &mut Internal) -> Result<(), BchError> {
    let fs = t.fs();
    let min_pos = pos(0, 1);
    let mut start = min_pos.max(pos(0, fs.ec.stripe_hint.load(Ordering::Relaxed)));

    /* OpenStripe::tryget()'s insert, under the walk's locks, can't grow the table: */
    t.allocate_dropping_locks(|| {
        fs.ec.stripes_open.make_room().map_err(|_| BchError::from(Errcode::ENOMEM_stripe_open))
    })?;

    let mut iter = BtreeIter::new(t, Btree::stripes, start, BtreeIterFlags::SLOTS | BtreeIterFlags::INTENT);
    iter.for_each_norestart(t, |iter, k| {
        fs.ec.stripe_hint.store(iter.pos().offset, Ordering::Relaxed);

        if bkey_gt(k.k.p, pos(0, u32::MAX.into())) {
            if start == min_pos {
                return fs.throw(Errcode::ENOSPC_stripe_create);
            }
            start = min_pos;
            return Ok(LoopFlow::ContinueFrom(min_pos));
        }

        if k.k.key_type().is_deleted() {
            if let Some(h) = OpenStripe::tryget(fs, k.k.p.offset)? {
                ec_stripe_mem_alloc(t, iter)?;
                assert!(s.slot_claim.is_none(), "a stripe being made with two slots");
                s.slot_claim = Some(h.into_claim());
                s.new_stripe.k_mut().p = iter.pos().into();
                return Ok(LoopFlow::Break(()));
            }
        }
        Ok(LoopFlow::Continue)
    })
}

/// A full stripe of new buckets if they can be had without waiting; else
/// packed into an old stripe and the rest waited for. Packed first where
/// devices are low on space.
fn alloc_or_reuse_buckets(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>, dev_stripe: &EcDevStripeState,
                          s: &mut InternalGuard<'_>) -> Result<(), BchError> {
    if s.reuse.is_none() && should_reuse_stripe(t.fs(), s) {
        try_stripe_reuse(t, s)?;
    }

    let saved = (req.watermark, req.flags);
    req.watermark = Watermark::stripe;
    req.flags |= WriteFlags::alloc_nowait;
    let ret = new_stripe_alloc_buckets(t, req, dev_stripe, s, false);
    (req.watermark, req.flags) = saved;

    match ret {
        Err(e) if !e.is_restart() && !e.matches(Errno::ENOMEM) => {}
        ret => return ret,
    }

    if s.reuse.is_none() {
        try_stripe_reuse(t, s)?;
    }
    new_stripe_alloc_buckets(t, req, dev_stripe, s, true)
}

pub(crate) fn stripe_alloc_or_reuse(t: &TransAttempt<'_>, req: &mut AllocRequest<'_, '_>,
                                    dev_stripe: &EcDevStripeState, s: &mut InternalGuard<'_>)
    -> Result<(), BchError>
{
    if s.slot_claim.is_none() {
        stripe_idx_alloc(t, s)?;
    }
    alloc_or_reuse_buckets(t, req, dev_stripe, s)?;

    if s.res.sectors() == 0 {
        let nr_parity = s.new_stripe.stripe().v().nr_redundant.into();
        let _ = s.reserve_blocks(t.fs(), nr_parity, ReservationFlags::nofail);
    }

    t.allocate_dropping_locks(|| {
        t.fs().ec.stripes_new_buckets.make_room().map_err(|_| BchError::from(Errcode::ENOMEM_stripe_new_bucket))
    })?;
    s.buckets_add(t.fs())?;
    s.allocated = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::alloc::kbox_pin_init;

    struct Key {
        k: StripeKey,
    }

    #[test]
    fn new_stripe_every_shape() {
        let key = kbox_pin_init::<_, BchError>(::pin_init::init!(Key { k <- StripeKey::empty() }? BchError))
            .expect("a key's room");
        let mut key = core::pin::Pin::into_inner(key);

        for csum_type in [CsumType::crc32c, CsumType::crc64, CsumType::xxhash,
                          CsumType::chacha20_poly1305_80, CsumType::chacha20_poly1305_128] {
            for nr_blocks in 2..=BKEY_PTRS_MAX as u8 {
                for sectors in (3..16).map(|bits| 1u16 << bits) {
                    let mut v = Stripe::default();
                    v.sectors = sectors.into();
                    v.nr_blocks = nr_blocks;
                    v.nr_redundant = 1;
                    v.csum_granularity_bits = 7;
                    v.csum_type.set(csum_type);
                    coarsen_checksums_to_fit(&mut v);
                    key.k.init(&v);

                    let shape = std::format!("{nr_blocks} blocks, {sectors} sectors, {csum_type:?}");
                    let k = key.k.stripe();
                    assert_eq!(k.k.val_u64s(), v.val_u64s() as usize, "{shape}");

                    let s = k.v();
                    assert!(s.block_ptrs().iter().all(|p| *p == ExtentPtr::from_bits(Align8U64(0))), "{shape}");
                    assert_eq!(s.block_ptrs().len(), usize::from(nr_blocks), "{shape}");
                    let checksums = s.checksums().expect("a known checksum type");
                    assert_eq!(Some(checksums.len()), v.checksums_len(), "{shape}");
                    assert!(checksums.iter().all(|&b| b == 0), "{shape}");
                    let counts = s.blockcounts().expect("a known checksum type");
                    assert_eq!(counts.len(), usize::from(nr_blocks), "{shape}");
                    assert!(counts.iter().all(|c| c.get() == 0), "{shape}");
                }
            }
        }
    }
}
