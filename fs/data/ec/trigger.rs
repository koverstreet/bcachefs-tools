// SPDX-License-Identifier: GPL-2.0

//! The stripe key's trigger, and gc's copy of the stripes.
//!
//! The trigger owns: each block's bucket - a parity block's sectors, every
//! block's stripe_refcount and bucket_to_stripe entry - and its backpointer;
//! parity replicas, reconcile work and fragmentation accounting; the stripe
//! lru (which the deleter and copygc walk) and the reuse lru; and deleting a
//! stripe gone empty, unless it's open. Data blocks' sectors are their
//! extents', counted from the extent side (trigger_stripe_ptr()), which
//! updates the stripe key and so runs this.
//!
//! A stripe key's shape doesn't change, but for its trailing parity blocks
//! dropped - each parity row is independent of the rest (util/raid.rs). Its
//! extents' sectors are accounted to its replicas entry, which that changes:
//! they move with it, summed from the block counts.

use crate::init::{passes::{RecoveryPass, RunRecoveryPassFlags}, passes};
use crate::fs::{Dev, Fs};
use crate::alloc::accounting::ReconcileType;
use crate::alloc::backpointers::{bucket_backpointer_mod, extent_ptr_to_bp};
use crate::alloc::buckets::bucket_to_u64;
use crate::alloc::lru::{lru_change, LruId};
use crate::alloc::replicas::{bkey_to_replicas, ReplicasPadded};
use crate::btree::bkey::{pos, BkeyS, BkeySC, BkeyV, BkeyVMut};
use crate::btree::trigger::{Trigger, TriggerOp};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, UpdateTriggerFlags};
use crate::data::ec::format::Stripe;
use crate::alloc::format::AllocV4;
use crate::btree::check_allocations::GcPhase;
use crate::data::ec::FsEc;
use crate::data::extents_format::ExtentPtr;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::ec::stripe::{StripeK, STRIPE_LRU_POS_EMPTY};
use crate::data::ptrs::BkeyVPtrs;
use crate::data::reconcile::trigger::data_to_rb_work_pos;
use crate::errcode::{Errcode, BchError};
use crate::util::alloc::AllocError;
use crate::os::kernel::{cold_path, unlikely};
use crate::{message, fs_inconsistent, fsck_err_on, prt};
use crate::alloc::accounting;
use crate::data_structures::array_vec::ArrayVec;
use core::ops::ControlFlow;
use crate::format::{Bpos, Btree, DataType, BKEY_PTRS_MAX};
use crate::locking::{ByteLock, Locked};
use cstruct_macros::{bitfield, BitfieldMembers, MaybeZeroable};
use nestify::nest;

/// What check_allocations counts its blocks' sectors into.
#[repr(C)]
#[derive(MaybeZeroable)]
pub struct GcStripe {
    pub lock: Locked<ByteLock, GcStripeData>,
}
crate::genradix_entry!(GcStripe);

nest! {
    /// Not packed, as a bucket's is: @ptrs are referenced, and there's one
    /// per stripe, not per bucket.
    #[repr(C)]
    #[derive(Clone, Copy, MaybeZeroable, BitfieldMembers)]
    pub struct GcStripeData {
        #[members]
        #>[bitfield(u8)]
        pub bits: pub struct GcStripeBits {
            /* does a corresponding key exist in stripes btree? */
            alive: bool,
            __pad: u7,
        },
        pub sectors: u16,
        pub nr_blocks: u8,
        pub nr_redundant: u8,
        pub block_sectors: [u16; BKEY_PTRS_MAX as usize],
        pub ptrs: [ExtentPtr; BKEY_PTRS_MAX as usize],

        pub r: ReplicasPadded,
    }
}

impl TransAttempt<'_, '_> {
    pub fn bucket_nr_stripes(&self, bucket: Bpos) -> Result<u32, BchError> {
        let b = bucket_to_u64(bucket);
        let mut nr = 0;
        BtreeIter::new(self, Btree::bucket_to_stripe, pos(b, 0), BtreeIterFlags::empty())
            .for_each_max_norestart(self, pos(b, u64::MAX), |_, _| {
                nr += 1;
                Ok(ControlFlow::<()>::Continue(()))
            })?;
        Ok(nr)
    }
}

impl FsEc {
    pub fn gc_stripe(&self, idx: u64) -> Option<&GcStripe> {
        self.gc_stripes.get(idx as usize)
    }

    /// Zeroed, not alive, if it wasn't allocated.
    pub fn gc_stripe_alloc(&self, idx: u64) -> Result<&GcStripe, AllocError> {
        self.gc_stripes.prealloc(idx as usize)?;
        Ok(self.gc_stripe(idx).expect("an entry, allocated"))
    }
}

fn stripe_of(k: BkeySC<'_>) -> Option<StripeK<'_>> {
    k.arm::<Stripe>()
}

fn fragmentation_lru_pos(s: Option<StripeK<'_>>) -> u64 {
    s.map_or(0, |s| s.v().fragmentation_lru_pos())
}

fn reuse_lru_pos(s: Option<StripeK<'_>>) -> u64 {
    s.map_or(0, |s| s.v().reuse_lru_pos())
}

fn needs_reconcile(s: Option<StripeK<'_>>) -> i64 {
    s.map_or(0, |s| s.v().needs_reconcile().into())
}

/// No block's bucket or backpointer changes.
fn blocks_unchanged(old: StripeK<'_>, new: StripeK<'_>) -> bool {
    let (o, n) = (old.v(), new.v());

    o.needs_reconcile() == n.needs_reconcile() &&
        o.nr_blocks == n.nr_blocks &&
        o.nr_redundant == n.nr_redundant &&
        o.block_ptrs() == n.block_ptrs()
}

/// Else an update committing after reconcile's stripes scan passed the
/// stripe would keep a stale one, and the scan's cookie be cleared with it
/// wrong.
fn refresh_can_widen(fs: &Fs, new: &mut BkeyS<'_>) {
    let Some(mut s) = new.as_s().arm::<Stripe>() else { return };
    let v = s.v();
    let want = v.want_can_widen(fs.ec_rw_member_devs_nr(v.disk_label, v.sectors.get()),
                                fs.opts().ec_max_data_blocks.get().into());
    if v.can_widen() != want {
        s.v_mut().bits.set_can_widen(want);
    }
}

/// Keyed by how many data blocks are empty, so added and taken away as two
/// mods, not one delta.
fn stripe_frag_acct(t: &TransAttempt<'_, '_>, s: Option<StripeK<'_>>, gc: bool, sign: i64) -> Result<(), BchError> {
    let Some(s) = s else { return Ok(()) };
    let sectors = i64::from(s.v().sectors.get());
    let nr_data = s.data_blocks().count() as i64;
    let nr_empty = s.data_blocks().filter(|b| b.sectors() == 0).count();

    accounting::add(t, accounting::StripeFrag { nr_empty: nr_empty as u8 }, accounting::StripeFragCounters {
        data: sign * nr_data * sectors, empty: sign * nr_empty as i64 * sectors,
    }, gc)
}

/// Summed by device first, so an unchanged block nets to zero and the common
/// case is one mod, not one per block.
fn dev_stripe_frag_acct(t: &TransAttempt<'_, '_>, old: Option<StripeK<'_>>, new: Option<StripeK<'_>>, gc: bool)
    -> Result<(), BchError>
{
    type Deltas = ArrayVec<(u8, accounting::DevStripeFragCounters<i64>), { 2 * BKEY_PTRS_MAX as usize }>;

    fn add(d: &mut Deltas, s: Option<StripeK<'_>>, sign: i64) {
        let Some(s) = s else { return };
        let sectors = i64::from(s.v().sectors.get());

        for b in s.data_blocks() {
            let dev = b.ptr().dev();
            let i = match d.iter().position(|e| e.0 == dev) {
                Some(i) => i,
                None    => { d.push((dev, Default::default())); d.len() - 1 }
            };
            d[i].1.data += sign * sectors;
            d[i].1.empty += if b.sectors() == 0 { sign * sectors } else { 0 };
        }
    }

    let mut d = Deltas::new();
    add(&mut d, old, -1);
    add(&mut d, new, 1);

    for &(dev, v) in &d {
        if v != Default::default() {
            accounting::add(t, accounting::DevStripeFrag { dev }, v, gc)?;
        }
    }
    Ok(())
}

/// The alloc key and bucket_to_stripe disagree. Saturate rather than wrap:
/// alloc_data_type() derives data_type from the refcount, so wrapping changes
/// what the bucket *is*. 0 - 1 makes an empty bucket a stripe bucket, and the
/// alloc trigger takes the filesystem read-only. U32_MAX + 1 is worse: a
/// stripe block with no live extents is held only by the refcount, so zero
/// reads as empty and the bucket can be discarded and reused while the stripe
/// still points at it. check_alloc_info recounts the true value.
#[cold]
fn stripe_refcount_saturated(fs: &Fs, bucket: Bpos, stripe: u64, overflow: bool) {
    let mut msg = fs.log().msg();
    prt!(&mut msg, "stripe_refcount {} at bucket {}:{} {} stripe {stripe}\n",
         if overflow { "overflow" } else { "underflow" }, { bucket.inode }, { bucket.offset },
         if overflow { "adding ref to" } else { "dropping ref to" });

    let _ = passes::run_explicit(fs, &mut msg, RecoveryPass::check_alloc_info,
                                 RunRecoveryPassFlags::empty());
}

/// A parity block's sectors are the stripe's; a data block's are its
/// extents', which their triggers count.
#[allow(clippy::too_many_arguments)]
fn mark_stripe_bucket_alloc(t: &TransAttempt<'_, '_>, ca: &Dev, s: StripeK<'_>, i: u32, deleting: bool,
                            bucket: Bpos, a: &mut AllocV4, flags: UpdateTriggerFlags) -> Result<(), BchError> {
    let fs = t.fs();
    let v = s.v();
    let ptr = &s.v().block_ptrs()[i as usize];
    let parity = i >= v.nr_data();
    let data_type = if parity { DataType::parity } else { DataType::stripe };

    let sectors = if parity { i64::from(v.sectors.get()) } else { 0 };
    if sectors != 0 {
        let sectors = if deleting { -sectors } else { sectors };
        t.bucket_ref_update(ca, s.into(), ptr, data_type, sectors, a, |a| &mut a.dirty_sectors)?;
    }

    if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        t.bit_mod(Btree::bucket_to_stripe, pos(bucket_to_u64(bucket), s.k.p.offset), !deleting)?;
    }

    if !deleting {
        match a.stripe_refcount.checked_add(1) {
            Some(n) => a.stripe_refcount = n,
            None    => stripe_refcount_saturated(fs, bucket, s.k.p.offset, true),
        }
    } else {
        match a.stripe_refcount.checked_sub(1) {
            Some(n) => a.stripe_refcount = n,
            None    => stripe_refcount_saturated(fs, bucket, s.k.p.offset, false),
        }
    }

    let inconsistent = |a: &AllocV4| (a.stripe_refcount == 0) != (a.dirty_sectors == 0);
    if parity && inconsistent(a) {
        // XXX: with gc this runs under the gc bucket's lock - gc_bucket_mod()
        // - and a btree walk and an fsck error can sleep. As C's.
        let nr_stripes = t.bucket_nr_stripes(bucket)?;

        if fsck_err_on!(t, a.stripe_refcount != nr_stripes, alloc_key_stripe_refcount_wrong,
                        "bucket {}:{} with incorrect stripe_refcount, should be {nr_stripes}",
                        { bucket.inode }, { bucket.offset })? {
            a.stripe_refcount = nr_stripes;
        }

        if inconsistent(a) {
            let mut msg = fs.log().msg();
            prt!(&mut msg, "Parity bucket with dirty_sectors/stripe_refcount inconsistency at {}:{}\n",
                 { bucket.inode }, { bucket.offset });
            prt!(&mut msg, "stripe_refcount {} but dirty_sectors {}\n", a.stripe_refcount, a.dirty_sectors);

            let flags = RunRecoveryPassFlags::empty();
            let _ = passes::run_explicit(fs, &mut msg, RecoveryPass::check_allocations, flags);
            let _ = passes::run_explicit(fs, &mut msg, RecoveryPass::check_alloc_info, flags);

            // so the bucket isn't reused until it's repaired
            a.stripe_refcount = a.stripe_refcount.max(1);
            a.dirty_sectors   = a.dirty_sectors.max(1);
        }
    }

    a.set_data_type(if a.stripe_refcount != 0 { data_type } else { DataType::user });
    Ok(())
}

fn mark_stripe_bucket(t: &TransAttempt<'_, '_>, s: StripeK<'_>, i: u32, deleting: bool, flags: UpdateTriggerFlags)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let ptr = &s.v().block_ptrs()[i as usize];
    let dev = u32::from(ptr.dev());

    // dev_bkey_tryget()'s error scheduling a repair is dropped, as C's
    let Some(ca) = fs.dev_bkey_tryget(s.into(), dev).unwrap_or(None) else {
        cold_path();
        if dev != MEMBER_INVALID && !flags.contains(UpdateTriggerFlags::OVERWRITE) {
            return fs.throw(Errcode::mark_stripe);
        }
        return Ok(());
    };
    let bucket = ca.ptr_bucket_pos(ptr);

    if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        t.start_alloc_update(bucket, UpdateTriggerFlags::empty(),
                             |a| mark_stripe_bucket_alloc(t, &ca, s, i, deleting, bucket, a.v_mut(), flags))?;
    }

    if flags.contains(UpdateTriggerFlags::GC) {
        let Some(g) = ca.gc_bucket(bucket.offset) else {
            fs_inconsistent!(fs, "reference to invalid bucket on device {dev}\n{}", s.to_text(fs));
            return fs.throw(Errcode::mark_stripe);
        };
        t.gc_bucket_mod(&ca, g, flags, |a| mark_stripe_bucket_alloc(t, &ca, s, i, deleting, bucket, a, flags))?;
    }
    Ok(())
}

fn mark_stripe_bp(t: &TransAttempt<'_, '_>, s: StripeK<'_>, i: u32, insert: bool) -> Result<(), BchError> {
    let fs = t.fs();
    let d = s.ptrs_decoded(fs).nth(i as usize).expect("a block of the stripe's");
    if u32::from(d.p.ptr.dev()) == MEMBER_INVALID {
        return Ok(());
    }

    let mut bp = extent_ptr_to_bp(fs, Btree::stripes, 0, s.into(), &d);
    bucket_backpointer_mod(t, s.into(), &mut bp, insert)
}

/// A change in needs_reconcile moves the backpointers too: they carry the
/// reconcile phys bits.
fn mark_stripe_buckets(t: &TransAttempt<'_, '_>, old: Option<StripeK<'_>>, new: Option<StripeK<'_>>,
                       flags: UpdateTriggerFlags) -> Result<(), BchError> {
    fn block<'a>(s: Option<StripeK<'a>>, i: u32) -> Option<&'a ExtentPtr> {
        s.and_then(|s| s.v().block_ptrs().get(i as usize))
    }
    let nr_blocks = |s: Option<StripeK<'_>>| s.map_or(0, |s| u32::from(s.v().nr_blocks));
    let reconcile_changed = needs_reconcile(old) != needs_reconcile(new);

    for i in 0..nr_blocks(old).max(nr_blocks(new)) {
        let (old_ptr, new_ptr) = (block(old, i), block(new, i));
        let changing = match (old_ptr, new_ptr) {
            (Some(o), Some(n)) => o != n,
            _                  => true,
        };

        if changing {
            if let (Some(n), Some(_)) = (new, new_ptr) {
                mark_stripe_bucket(t, n, i, false, flags)?;
            }
            if let (Some(o), Some(_)) = (old, old_ptr) {
                mark_stripe_bucket(t, o, i, true, flags)?;
            }
        }

        if (changing || reconcile_changed) && flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
            if let (Some(o), Some(_)) = (old, old_ptr) {
                mark_stripe_bp(t, o, i, false)?;
            }
            if let (Some(n), Some(_)) = (new, new_ptr) {
                mark_stripe_bp(t, n, i, true)?;
            }
        }
    }
    Ok(())
}

fn trigger(t: &TransAttempt<'_, '_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    use UpdateTriggerFlags as F;
    let fs = t.fs();
    let flags = op.flags;
    let gc = flags.contains(F::GC);
    let idx = op.new.k().p.offset;

    // before anything reads the new key: its csum check, below, doesn't
    // look at can_widen
    if flags.contains(F::TRANSACTIONAL) {
        refresh_can_widen(fs, &mut op.new.as_s());
    }

    let old = stripe_of(op.old);
    let new = stripe_of(BkeySC::from(&op.new));

    if let Some(s) = old {
        s.v().csum_type_check(fs)?;
    }
    if let Some(s) = new {
        s.v().csum_type_check(fs)?;
    }
    if let (Some(o), Some(n)) = (old, new) {
        let (o, n) = (o.v(), n.v());
        assert!(n.sectors.get() == o.sectors.get() && n.nr_data() == o.nr_data() &&
                n.nr_redundant <= o.nr_redundant,
                "a stripe update changing its shape, other than dropping parity");
    }

    let needs_reconcile_delta = needs_reconcile(new) - needs_reconcile(old);

    if flags & (F::ATOMIC | F::GC) == F::ATOMIC && new.is_some() && fragmentation_lru_pos(new) == STRIPE_LRU_POS_EMPTY {
        fs.do_stripe_deletes();
    }

    if flags.contains(F::TRANSACTIONAL) {
        let (old_lru, new_lru) = (fragmentation_lru_pos(old), fragmentation_lru_pos(new));

        // stripes is key-cached: editing @op.new into a deletion would bypass
        // the key cache's flush and trip the commit's assert. The btree's
        // delete runs this trigger again, which cleans up after it.
        if unlikely(new_lru == STRIPE_LRU_POS_EMPTY) && !fs.stripe_is_open(idx) {
            return t.delete(Btree::stripes, op.new.k().p, F::OVERWRITE_TRIGGERED);
        }

        lru_change(t, LruId::StripeFragmentation, idx, old_lru, new_lru)?;
        lru_change(t, LruId::StripeReuse, idx, reuse_lru_pos(old), reuse_lru_pos(new))?;

        if needs_reconcile_delta != 0 {
            t.bit_mod_buffered(Btree::reconcile_hipri, data_to_rb_work_pos(Btree::stripes, op.new.k().p),
                               needs_reconcile_delta > 0)?;
        }
    }

    if !flags.intersects(F::TRANSACTIONAL | F::GC) {
        return Ok(());
    }

    let reconcile_work = |s: Option<StripeK<'_>>| {
        s.map_or(0, |s| i64::from(s.v().nr_blocks) * i64::from(s.v().sectors.get()) * needs_reconcile(Some(s)))
    };
    let data = reconcile_work(new) - reconcile_work(old);
    if data != 0 {
        let acct = accounting::ReconcileWork { type_: ReconcileType::stripes.into() };
        accounting::add(t, acct, accounting::ReconcileWorkCounters { data, metadata: 0 }, gc)?;
    }

    // above the unchanged return: block counts change without the pointers
    // changing, and they're what this counts
    stripe_frag_acct(t, old, gc, -1)?;
    stripe_frag_acct(t, new, gc, 1)?;
    dev_stripe_frag_acct(t, old, new, gc)?;

    if old.zip(new).is_some_and(|(o, n)| blocks_unchanged(o, n)) {
        return Ok(());
    }

    // XXX: wrong when runtime gc comes back, which should unmark the old key
    // and mark the new - with locking
    let m = if gc {
        let new = new.expect("gc marks keys going in");
        let Ok(m) = fs.ec.gc_stripe_alloc(idx) else {
            fs.log().err(message!("error allocating memory for gc_stripes, idx {idx}"));
            return fs.throw(Errcode::ENOMEM_mark_stripe);
        };

        let v = new.v();
        let mut d = m.lock.lock();
        d.set_alive(true);
        d.sectors      = v.sectors.get();
        d.nr_blocks    = v.nr_blocks;
        d.nr_redundant = v.nr_redundant;
        for (i, p) in v.block_ptrs().iter().enumerate() {
            d.ptrs[i] = *p;
        }
        // gc counts them from the stripe pointers
        d.block_sectors = Default::default();
        Some(m)
    } else {
        None
    };

    let parity = DataType::parity;
    if let Some(n) = new {
        let r = bkey_to_replicas(fs, n.into());
        let sectors = i64::from(n.v().sectors.get()) * i64::from(n.v().nr_redundant);
        accounting::add_at(t, &r.accounting_pos(parity), &[sectors], gc)?;
        if let Some(m) = m {
            m.lock.lock().r = r;
        }
    }
    if let Some(o) = old {
        let sectors = -(i64::from(o.v().sectors.get()) * i64::from(o.v().nr_redundant));
        accounting::add_at(t, &bkey_to_replicas(fs, o.into()).accounting_pos(parity), &[sectors], gc)?;
    }

    if let (Some(o), Some(n)) = (old, new) && o.v().nr_blocks != n.v().nr_blocks {
        let data: i64 = n.data_blocks().map(|b| i64::from(b.sectors())).sum();
        let user = DataType::user;
        accounting::add_at(t, &bkey_to_replicas(fs, o.into()).accounting_pos(user), &[-data], gc)?;
        accounting::add_at(t, &bkey_to_replicas(fs, n.into()).accounting_pos(user), &[data], gc)?;
    }

    mark_stripe_buckets(t, old, new, flags)
}

pub(super) static STRIPE: Trigger = Trigger(trigger);

/// While gc's running: allocated before the commit whose trigger fills it in.
pub fn ec_stripe_mem_alloc(t: &TransAttempt<'_, '_>, iter: &BtreeIter<'_>) -> Result<(), BchError> {
    let fs = t.fs();
    let idx = iter.pos().offset;

    t.allocate_dropping_locks(|| {
        if fs.gc.phase() != GcPhase::not_running && fs.ec.gc_stripe_alloc(idx).is_err() {
            return fs.throw(Errcode::ENOMEM_ec_stripe_mem_alloc);
        }
        Ok(())
    })
}
