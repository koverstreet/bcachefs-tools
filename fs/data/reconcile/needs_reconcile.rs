// SPDX-License-Identifier: GPL-2.0

//! What a key's reconcile state should be, and setting it - trigger.c's
//! needs_reconcile family: the reconcile entry its pointers' work and the io
//! options call for, padding pointers for replicas it's short, a stripe's
//! needs_reconcile bit; and whether new work is allowed, or an fsck error.

use crate::fsck_err;
use crate::alloc::disk_groups_format::TargetEncoded;
use crate::btree::bkey::{AnyVal, BkeySC, BkeyV, BkeyVMut, BkeyVal, KeyCursor};
use sum_refinements::Form;
use crate::btree::trigger::TriggerOp;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::data::ec::format::{Stripe, StripeRedundancy};
use crate::data::{extents_format::ExtentPtr, reflink_format::ReflinkV};
use crate::data::reconcile::format::{ExtentReconcile, ReconcileOpt, ReconcileOpts, ReconcileOpt_arms};
use crate::data::reconcile::work::ReconcileScan;
use crate::init::dev::DevsMask;
use crate::opts::IoOpts;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::durability::BkeyVDurability;
use crate::data::ptrs::{BkeyVPtrs, BkeyVPtrsEdit, BtreePtrs, ExtentEntry, ExtentEntryMut, Ptrs, PtrsMut};
use crate::data::reconcile::trigger::{extent_reconcile_to_text, BkeyVReconcile,
    PerSnapshotIoOpts, SetNeedsReconcileCtx};
use crate::errcode::{BchError, Errcode};
use crate::format::{CompressionType, MetadataVersion, REPLICAS_MAX};
use crate::fs::Fs;
use crate::posix::inode_opts::get_io_opts;
use crate::os::kernel::unlikely;
use crate::util::{rcu::read_lock, vstructs::Validated, Msg, Printbuf};
use core::mem::size_of;

/// Whether a key should carry @r: while it has work - and a reflink_v while
/// it has any option its inode set, as it has no inode to take them from
/// after. bkey_should_have_rb_opts().
fn should_have_rb_opts(k: &impl BkeyV, r: &ExtentReconcile) -> bool {
    if k.is::<ReflinkV>() {
        macro_rules! any_from_inode {
            ($(($name:tt, $nr:expr, $ty:ty)),* $(,)?) => { crate::paste! { false $(|| r.[<$name _from_inode>]())* } };
        }
        if ReconcileOpt_arms!(any_from_inode) {
            return true;
        }
    }
    !r.need_rb().is_empty()
}

/// What a key's reconcile state should be: needs_reconcile()'s.
struct NeedsReconcile {
    r:            ExtentReconcile,
    /// Padding pointers to MEMBER_INVALID to drop, or - negative - to
    /// add, standing in for replicas the key is short.
    invalid_devs: i32,
}

/// What @k's reconcile entry should be for options @opts - the work its
/// pointers need, and which are moving - and the padding pointers it should
/// gain or lose; None if it has them already. A stripe goes by its
/// needs_reconcile bit: data_replicas work, or none.
fn needs_reconcile(t: &TransAttempt<'_>, k: BkeySC<'_, Ptrs>, opts: &IoOpts)
    -> Result<Option<NeedsReconcile>, BchError>
{
    use crate::data::reconcile::format::ReconcileOpt as o;
    let fs = t.fs();
    let btree = k.is::<BtreePtrs>();

    if btree && fs.request_incompat_feature(MetadataVersion::reconcile).is_err() {
        return Ok(None);
    }

    let mut r = ExtentReconcile::from_io_opts(opts);
    let need = |r: &mut ExtentReconcile, opt: ReconcileOpt| r.update_need_rb(|n| n | opt);

    let poisoned = k.poisoned(fs);
    let compression_type = r.background_compression().to_type(fs);
    let stripe = k.is::<Stripe>();

    let (mut incompressible, mut unwritten, mut ec) = (false, false, false);
    let (mut invalid, mut ec_redundancy) = (0u32, 0u32);
    {
        let rcu = read_lock();
        for (i, d) in k.ptrs_decoded(fs).enumerate() {
            let p = &d.p;
            let dev = u32::from(p.ptr.dev());

            invalid += u32::from(dev == MEMBER_INVALID);
            // padding, accounting for replicas the extent is short: the
            // durability check below decides their work
            if dev == MEMBER_INVALID && p.ec.is_none() && !stripe {
                continue;
            }

            incompressible |= p.crc.compression_type == CompressionType::incompressible;
            unwritten      |= p.ptr.unwritten();

            // A stripe block counts for nothing on a device of durability 0 -
            // missing, evacuating, or set to 0.
            // An extent's pointer there is legitimate - a cache device - but a
            // stripe block there leaves every extent in the stripe short.
            let evacuating = if stripe {
                fs.dev_durability(dev, &rcu) == 0
            } else {
                fs.dev_bad_or_evacuating(dev, &rcu) && p.ec.is_none()
            };

            if !poisoned && !btree && !p.ptr.cached() {
                let csum = p.crc.csum_type.get();
                if csum != fs.data_checksum_type(opts, Some(csum)) {
                    need(&mut r, o::data_checksum);
                }
                if p.crc.compression_type != compression_type {
                    need(&mut r, o::background_compression);
                }
            }

            if !poisoned && !evacuating && !p.ptr.cached() &&
                r.background_target() != TargetEncoded::NONE &&
                !fs.dev_in_target(dev, r.background_target().into(), &rcu) {
                need(&mut r, o::background_target);
                if dev != MEMBER_INVALID {
                    r.set_ptr_moving(i);
                }
            }

            if evacuating {
                need(&mut r, o::data_replicas);
                r.set_hipri(true);
                if dev != MEMBER_INVALID {
                    r.set_ptr_moving(i);
                }
            }

            if let Some(ec) = p.ec.filter(|_| r.erasure_code()) {
                ec_redundancy = ec_redundancy.max(ec.redundancy().into());
            }
            ec |= p.ec.is_some();
        }
    }

    if let Some(s) = k.arm::<Stripe>() {
        // both ways: a device that stops evacuating leaves the bit set on
        // stripes that no longer need anything (#929)
        let needs = s.v().should_need_reconcile(r.need_rb().has(o::data_replicas));
        return Ok((needs != (s.v().needs_reconcile())).then_some(NeedsReconcile { r, invalid_devs: 0 }));
    }

    if unwritten || incompressible {
        r.update_need_rb(|n| n - o::background_compression);
    }
    if unwritten {
        r.update_need_rb(|n| n - o::data_checksum);
    }

    // whole-key durability: a device shared between the extent's stripes
    // counted once, which a per-pointer sum can't see
    let dur = k.durability(t)?;
    let (durability, acct, min) = (u32::from(dur.total), u32::from(dur.acct), u32::from(dur.min_durability));
    let replicas = u32::from(r.data_replicas());

    if durability.max(ec_redundancy + 1) < replicas && !dur.stripes_deciding {
        need(&mut r, o::data_replicas);
        r.set_hipri(true);
    }
    let wrong_stripe = ec && r.erasure_code() && replicas > 1 && ec_redundancy + 1 != replicas;
    if (durability >= replicas + min || wrong_stripe) && !dur.stripes_deciding && !dur.stripes_lowering {
        need(&mut r, o::data_replicas);
    }
    if dur.stripes_lowering && ec_redundancy < replicas {
        need(&mut r, o::data_replicas);
    }
    if !unwritten && r.erasure_code() != ec {
        need(&mut r, o::erasure_code);
    }

    // The EC contribution floored at what the stripe can repair: a removed
    // stripe device reads as durability_desired 0, dropping acct below
    // ec_redundancy + 1, but stripe repair restores the block - so no padding
    // for durability the stripe gets back on its own.
    let mut invalid_devs = (acct.max(ec_redundancy + 1) as i32 + invalid as i32 - replicas as i32)
        .min(invalid as i32);

    // more than one pointer to MEMBER_INVALID is an incompat feature
    if invalid_devs < 0 && fs.request_incompat_feature(MetadataVersion::reconcile).is_err() {
        invalid_devs = 0;
    }

    let old = k.reconcile_opts(fs);
    if let Some(old) = old.filter(|old| r.need_rb().contains(old.need_rb())) {
        r.set_pending(old.pending());
        if r.hipri() && !old.hipri() {
            r.set_pending(false);
        }
    }

    let should_have = should_have_rb_opts(&k, &r);
    let changed = invalid_devs != 0 || match old {
        Some(old) => !should_have || old.into_bits() != r.into_bits(),
        None      => should_have,
    };

    Ok((changed && fs.request_incompat_feature(MetadataVersion::sb_field_extent_type_u64s).is_ok())
        .then_some(NeedsReconcile { r, invalid_devs }))
}

/// Whether @scan is requested - remembered in @cache once it is: a set
/// cookie stays set while a walk runs, an unset one can be set any time.
/// check_reconcile_scan_cookie().
fn scan_cookie_set(t: &TransAttempt<'_>, scan: ReconcileScan, cache: Option<&mut bool>)
    -> Result<bool, BchError>
{
    if cache.as_deref() == Some(&true) {
        return Ok(true);
    }
    let set = t.scan_requested(scan)?;
    if let Some(cache) = cache {
        *cache = set;
    }
    Ok(set)
}

/// Whether a scan cookie is set for a device @k points to - @cache, the ones
/// found set, checked first: check_dev_reconcile_scan_cookie().
fn dev_scan_cookie_set(t: &TransAttempt<'_>, k: &impl BkeyVPtrs, cache: Option<&mut DevsMask>)
    -> Result<bool, BchError>
{
    let fs = t.fs();
    let devs = || k.ptrs(fs).map(|p| u32::from(p.dev())).filter(|&dev| dev != MEMBER_INVALID);

    if cache.as_deref().is_some_and(|m| devs().any(|dev| m.test(dev as usize))) {
        return Ok(true);
    }
    for dev in devs() {
        if scan_cookie_set(t, ReconcileScan::Device(dev), None)? {
            if let Some(m) = cache {
                m.set(dev as usize, true);
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether new work @new_need_rb - pointers that don't match the options -
/// is allowed: propagating new options, always; a foreground write, except
/// what it can't match yet (background compression and target, erasure
/// coding before a stripe exists, replicas lost to a device going away), or
/// if options changed since it took them; anything with a scan pending, as
/// that propagates options. Otherwise it's an fsck error: new_needs_rb_allowed().
///
/// Checking for scan cookies is cached in @s - only their being set, so a
/// cookie set meanwhile isn't missed.
#[allow(clippy::too_many_arguments)]
fn new_needs_rb_allowed(t: &TransAttempt<'_>, s: Option<&mut PerSnapshotIoOpts>,
                        k: &impl BkeyVPtrs<Holds: BkeyVal<State = Validated>>,
                        ctx: SetNeedsReconcileCtx, opt_change_cookie: u32,
                        old: Option<&ExtentReconcile>, new: &ExtentReconcile,
                        mut new_need_rb: ReconcileOpts) -> Result<(), BchError> {
    use crate::data::reconcile::format::ReconcileOpt as o;
    use crate::data::reconcile::trigger::SetNeedsReconcileCtx as x;
    let fs = t.fs();

    if ctx == x::SET_NEEDS_RECONCILE_opt_change || ctx == x::SET_NEEDS_RECONCILE_opt_change_indirect {
        return Ok(());
    }

    // foreground writes aren't erasure coded at first, and we may crash
    // before a stripe is made
    if new_need_rb.has(o::erasure_code) &&
        !k.extent_entries(fs).any(|e| matches!(e, ExtentEntry::stripe_ptr(_))) {
        new_need_rb -= o::erasure_code;
    }

    if ctx == x::SET_NEEDS_RECONCILE_foreground {
        // XXX: a foreground write can end up degraded when a device is
        // yanked - retries in the write path would fix that, carefully
        new_need_rb -= o::background_compression | o::background_target | o::data_replicas;
        // the caller took @opt_change_cookie with its options: if they've
        // changed since, the write may rightly not match - and a scan for
        // the new ones is triggered on its own
        if opt_change_cookie != fs.opt_change_cookie.get() {
            return Ok(());
        }
    }
    if new_need_rb.is_empty() {
        return Ok(());
    }

    let (fs_cookie, inum_cookie, dev_cookie) = match s {
        Some(s) => (Some(&mut s.fs_scan_cookie), Some(&mut s.inum_scan_cookie), Some(&mut s.dev_cookie)),
        None    => (None, None, None),
    };

    // btree node pointers follow the metadata options, so theirs is the
    // metadata cookie
    if scan_cookie_set(t, ReconcileScan::Fs, fs_cookie)? ||
        if k.is::<BtreePtrs>() {
            scan_cookie_set(t, ReconcileScan::Metadata, None)?
        } else {
            scan_cookie_set(t, ReconcileScan::Inum(k.k().p.inode), inum_cookie)?
        } {
        return Ok(());
    }

    if new_need_rb == ReconcileOpts::data_replicas && dev_scan_cookie_set(t, k, dev_cookie)? {
        return Ok(());
    }

    let old = old.copied().unwrap_or(ExtentReconcile::from_bits(0));
    let diff = Msg(|out: &mut Printbuf| {
        macro_rules! diff {
            ($(($name:tt, $nr:expr, $ty:ty)),* $(,)?) => { $(
                if new_need_rb.has(o::$name) {
                    write!(out, "\n{} {} != {}", stringify!($name), old.$name(), new.$name());
                }
            )* };
        }
        ReconcileOpt_arms!(diff);
    });
    fsck_err!(t, extent_io_opts_not_set, "extent with incorrect/missing reconcile opts:\n{}\nnew reconcile : {}{}",
              k.to_text(fs), Msg(|out: &mut Printbuf| extent_reconcile_to_text(out, Some(fs), new)), diff)?;
    Ok(())
}

/// Of a key of any type, typed or not.
impl<V: ?Sized + BkeyVal<State = Validated>, C: KeyCursor> TransBkey<'_, '_, V, C>
where
    BchError: From<C::Err>,
{
    /// Its reconcile state brought in line with options @opts: a stripe's
    /// needs_reconcile bit; a data key's reconcile entry set, or dropped if
    /// it needs none, and its padding pointers to MEMBER_INVALID added
    /// or dropped. New work must be allowed - new_needs_rb_allowed().
    pub fn set_needs_reconcile(&mut self, t: &TransAttempt<'_>, s: Option<&mut PerSnapshotIoOpts>,
                               opts: &IoOpts, ctx: SetNeedsReconcileCtx,
                               opt_change_cookie: u32) -> Result<(), BchError> {
        let fs = t.fs();

        let Some(kp) = self.as_sc().arm::<Ptrs>() else { return Ok(()) };
        let Some(NeedsReconcile { r: new, mut invalid_devs }) = needs_reconcile(t, kp, opts)? else {
            return Ok(());
        };

        let Some(mut k) = self.reborrow().arm::<PtrsMut>() else {
            let stripe = self.reborrow().arm::<Stripe>().expect("with pointers, and not PtrsMut: a stripe");
            return set_needs_reconcile_stripe(t, s, stripe,
                new.need_rb().has(ReconcileOpt::data_replicas));
        };
        let old = k.reconcile_opts(fs).copied();
        let new_need_rb = new.need_rb() - old.map_or(ReconcileOpts::empty(), |old| old.need_rb());

        if unlikely(!new_need_rb.is_empty()) {
            new_needs_rb_allowed(t, s, &k, ctx, opt_change_cookie, old.as_ref(), &new, new_need_rb)?;
        }

        let should_have = should_have_rb_opts(&k, &new);
        let r = k.extent_entries_mut_at(fs).find_map(|(at, e)| match e {
            ExtentEntryMut::reconcile(r) => Some((at, r)),
            _ => None,
        });
        match r {
            Some((_, r)) if should_have => *r = new,
            Some((at, _)) => k.drop_entry(fs, at),
            None if should_have => {
                let end = k.entries_end();
                k.insert_entry(fs, end, ExtentEntry::reconcile(&new))?;
            }
            None => {}
        }

        if unlikely(invalid_devs > 0) {
            k.drop_ptrs_noerror(fs, |p| {
                let drop = p.p.ptr.dev() as u32 == MEMBER_INVALID && p.p.ec.is_none() && invalid_devs > 0;
                invalid_devs -= i32::from(drop);
                drop
            });
        } else if unlikely(invalid_devs < 0) {
            let n = invalid_devs.unsigned_abs();
            let sectors: u64 = if k.is::<BtreePtrs>() { fs.btree_sectors().into() } else { k.k().size.into() };
            t.extra_disk_res_add(u64::from(n) * sectors, n);

            for _ in 0..n {
                let end = k.entries_end();
                let ptr = ExtentPtr::new().with_dev(MEMBER_INVALID as u8);
                k.insert_entry(fs, end, ExtentEntry::ptr(&ptr))?;
            }
        }
        Ok(())
    }
}

impl TransBkey<'_, '_, Stripe<Validated>> {
    /// Its redundancy made @r - and needs_reconcile with it, which is what
    /// puts the stripe in reconcile's index.
    pub(crate) fn set_redundancy(&mut self, t: &TransAttempt<'_>, r: StripeRedundancy) -> Result<(), BchError> {
        self.v_mut().bits.set_redundancy(r);
        let opts = get_io_opts(t, None, self.as_sc().into())?;
        self.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change, 0)
    }
}

/// A stripe's needs_reconcile bit made what it should be, @devs_need being
/// what its devices need. Its devices needing it with no device scan pending
/// to explain the bit unset is an fsck error: set_needs_reconcile_stripe().
fn set_needs_reconcile_stripe(t: &TransAttempt<'_>, s: Option<&mut PerSnapshotIoOpts>,
                              mut k: TransBkey<'_, '_, Stripe<Validated>, impl KeyCursor>, devs_need: bool)
                              -> Result<(), BchError> {
    if devs_need && !k.v().needs_reconcile() && !dev_scan_cookie_set(t, &k, s.map(|s| &mut s.dev_cookie))? {
        fsck_err!(t, stripe_needs_reconcile_not_set, "stripe with needs_reconcile incorrectly unset\n{}",
                  k.to_text(t.fs()))?;
    }
    let needs = k.v().should_need_reconcile(devs_need);
    k.v_mut().bits.set_needs_reconcile(needs.into());
    Ok(())
}

/// What set_needs_reconcile() can grow a key by: a reconcile entry, and a
/// padding pointer for each replica.
const SET_NEEDS_RECONCILE_ROOM: u32 = 1 + REPLICAS_MAX;

/// The extent trigger's: the reconcile entry filled in on the key going in,
/// so callers needn't - its room made here, as callers like extent split
/// fragments don't reserve it - @op's @new repointed, if the key was grown.
/// Its io options are looked up each time:
pub(crate) fn extent_trigger_set_needs_reconcile(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    let opts = get_io_opts(t, None, BkeySC::from(&op.new))?;
    let needed = u32::from(op.new.k().u64s) + SET_NEEDS_RECONCILE_ROOM;
    op.new_with_room(t, needed)?
        .set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other, 0)
}

/// @k, at @iter, with its reconcile state brought in line with @opts, as an
/// update - or for a btree node pointer, @level the level it's at, the
/// pointer to the node below, updated in place: committed, and the
/// transaction restarted. Nothing if it's right already, or if the node isn't
/// reachable yet - its pointer, @k, is the split's, and completion computes its
/// reconcile state:
pub fn update_reconcile_opts(t: &TransAttempt<'_>, s: Option<&mut PerSnapshotIoOpts>,
                             opts: &IoOpts, iter: &BtreeIter<'_>, level: u32, k: BkeySC<'_>,
                             ctx: SetNeedsReconcileCtx) -> Result<(), BchError> {
    let flags = iter.iter_flags();
    assert!(!flags.contains(BtreeIterFlags::IS_EXTENTS), "update_reconcile_opts() on an extents iterator");
    assert!(!flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS),
            "update_reconcile_opts() on a snapshot filtering iterator");

    let Some(kp) = k.arm::<Ptrs>() else { return Ok(()) };
    if needs_reconcile(t, kp, opts)?.is_none() {
        return Ok(());
    }

    if level == 0 {
        let room = u32::from(k.k.u64s) + SET_NEEDS_RECONCILE_ROOM;
        let mut n = t.bkey_reassemble_room(k, room as usize * size_of::<u64>())?;
        n.set_needs_reconcile(t, s, opts, ctx, 0)?;
        return t.update(iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE);
    }

    if !t.btree_node_edit_key(iter.btree(), level, iter.pos(), |n| n.set_needs_reconcile(t, s, opts, ctx, 0))? {
        return Ok(());
    }
    Err(t.restart(Errcode::transaction_restart_commit))
}

/// @k's reconcile state taken off - its reconcile entries, and the padding
/// pointers to MEMBER_INVALID: for a node pointer whose triggers never
/// saw it.
pub(crate) fn strip_reconcile(fs: &Fs, k: TransBkey<'_, '_, AnyVal, impl KeyCursor>) {
    if k.k().key_type().is_deleted() {
        return;
    }
    let Some(mut kp) = k.arm::<PtrsMut>() else { return };

    loop {
        let Some(at) = kp.extent_entries_at(fs).find_map(|(at, e)| {
            matches!(e, ExtentEntry::reconcile(_) | ExtentEntry::reconcile_bp(_)).then_some(at)
        }) else { break };
        kp.drop_entry(fs, at);
    }

    kp.drop_ptrs_noerror(fs, |p| p.p.ptr.dev() as u32 == MEMBER_INVALID);

    assert!(kp.durability_safe(fs).nr_ptrs != 0, "a key with no pointers left once its reconcile state's off");
}
