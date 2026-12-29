// SPDX-License-Identifier: GPL-2.0

//! Stripe repair.
//!
//! A degraded stripe - a block on a device that's lost its durability:
//! missing, evacuating, or durability 0 - is rebuilt at its width if there
//! are devices for it. If not, it's narrowed: enough live data blocks
//! evacuated that what's left fits, and reconcile repairs it again once the
//! moves are done. One that can't be reconstructed is rebuilt around the
//! blocks that read clean, after taking every other block's extents out of it.
//! Scrub repairs a block that failed the stripe's checksums the same way, but
//! leaves what may pass (Transient::Leave): a block that failed to read is
//! carried, not moved, a stripe it then can't reconstruct is left as it is,
//! and one too few devices short isn't narrowed.
//! A stripe marked to decide its redundancy (ec/redundancy.rs) is raised by a
//! rebuild with more parity, or lowered in place.
//!
//! Repair runs in rounds, on a stripe its caller has opened (stripe_open()),
//! each deciding from the stripe as it is then. A narrowing round issues its
//! moves and returns, for the caller to wait them out and go again; a rebuild
//! hands the new stripe to its task. A round drops the locks to read and
//! write, and runs attempts of its own.

use crate::fs::{Dev, Fs};
use crate::alloc::backpointers::{BackpointerPos, Extent};
use crate::alloc::capacity::DiskReservation;
use crate::alloc::foreground::{AllocWait, Watermark};
use crate::os::kernel::WRITE;
use crate::alloc::{disk_groups::Target, disk_groups_format::TargetEncoded};
use crate::btree::bkey::{pos, BkeySC, BkeyV};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::WbMaybeFlush;
use crate::data::ec::format::{Stripe, StripeRedundancy};
use crate::alloc::capacity::ReservationFlags;
use crate::data::extents_format::{ExtentPtr, BKEY_EXTENT_U64s_MAX};
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::data::write::WriteFlags;
use crate::init::{dev::{devs_weight, DevsMask}, damage};
use crate::sb::{members_format::MEMBER_INVALID, errors::SbErrorId};
use crate::data::ec::buf::{blocks_good, validate_msg, MemWait, StripeBuf, PRE};
use crate::data::ec::stripe::StripeBlockMask;
use crate::data::ec::delete::stripe_delete;
use crate::data::ec::head::{dev_stripe_state_get, set_pending};
use crate::data::ec::io::{read_sync, scrub_block};
use crate::data::ec::open::OpenStripe;
use crate::data::ec::redundancy::{stripe_decide, stripe_lower, stripe_redundancy_set, Change};
use crate::data::ec::stripe_new::{discard_held, release_held, StripeNew};
use crate::data::ec::stripe_new_blocks::{new_stripe_alloc_buckets, stripe_idx_alloc};
use crate::data::ec::stripe_new_reuse::{init_new_stripe_from_old, OldBuf, Reuse};
use crate::data::ec::update::block_extents;
use crate::data::moving::{BucketMoves, Moving, MovingShared};
use crate::data::moving_update;
use crate::data::move_data::evacuate_ptrs;
use crate::data::reconcile::plan::move_err_parks;
use crate::data::update::DataUpdateOpts;
use crate::data::ptrs::{extent_nonce, ptr_eq, BkeyVPtrs, Ptrs, PtrsMut};
use crate::data::reconcile::needs_reconcile::update_reconcile_opts;
use crate::bcachefs_ioctl::ScrubCounter;
use crate::errcode::{Errcode, BchError};
use crate::util::errno::Errno;
use crate::posix::inode_opts::get_io_opts;
use crate::debug::trace::events;
use crate::util::{alloc::KBox, rcu::read_lock, vstructs::Validated};
use crate::{message, fs_inconsistent, here, ratelimit, prt};
use pin_init::stack_pin_init;
use core::mem::size_of;
use core::ops::ControlFlow;
use crate::format::{Bpos, Btree, ErrorKeyReason, Backpointer, CsumType};

/// A block that failed the stripe checksum may still hold @k intact: if its
/// own checksum matches what was read.
fn extent_good_in_buf(fs: &Fs, k: BkeySC<'_>, s: BkeySC<'_, Stripe<Validated>>, b: &StripeBuf, block: u32)
    -> bool
{
    let sp = &s.v().block_ptrs()[block as usize];
    let block_sectors = u64::from(s.v().sectors.get());

    if b.err[PRE][block as usize] != Some(Errcode::stripe_read_csum_err.into()) ||
       !b.has(block as usize) {
        return false;
    }

    let Some(kp) = k.arm::<Ptrs>() else { return false };
    let Some(d) = kp.ptrs_decoded(fs).find(|d| {
        d.p.ptr.dev() == sp.dev() && d.p.ptr.offset() >= sp.offset() && d.p.ptr.offset() < sp.offset() + block_sectors
    }) else { return false };

    let p = d.p;
    let offset = p.ptr.offset() - sp.offset();
    if p.crc.csum_type == CsumType::none ||
       offset < b.offset.into() ||
       offset + u64::from(p.crc.compressed_size) > u64::from(b.offset + b.size) {
        return false;
    }

    let start = ((offset - u64::from(b.offset)) << 9) as usize;
    let extent = &b.block(block as usize)[start..start + ((p.crc.compressed_size as usize) << 9)];
    fs.checksum(p.crc.csum_type.get(), extent_nonce(k.k.bversion, &p.crc), extent) == p.crc.csum
}

/// Commits per extent: callers record before destroying the blocks, not
/// atomically with it.
///
/// @count: count the sb error as well as recording it - not when the read
/// already counted the failure. @buf: the stripe as read, if it was; an extent
/// that checks out against it isn't lost.
pub fn record_lost_blocks(trans: &TransGuard<'_>, s: BkeySC<'_, Stripe<Validated>>, blocks: StripeBlockMask,
                          err: SbErrorId, count: bool, buf: Option<&StripeBuf>) {
    let fs = trans.fs();

    for block in blocks.iter_ones().map(|i| i as u32) {
        let ret = block_extents(fs, s, block).for_each_commit(trans, BtreeIterFlags::INTENT, WbMaybeFlush::new().borrow(),
                                                              None, CommitFlags::NO_ENOSPC.into(), |t, bp, ext| {
            // reflink extents name no inode to record against
            let Some((_, k)) = ext else { return Ok(()) };
            if bp.v().target().btree != Btree::extents {
                return Ok(());
            }
            if buf.is_some_and(|buf| extent_good_in_buf(fs, k, s, buf, block)) {
                return Ok(());
            }
            if count {
                damage::record_data_loss(t, Btree::extents, k.k.p.into(), err)
            } else {
                damage::record_key(t, Btree::extents, k.k.p.into(), err)
            }
        });

        if let Err(e) = ret {
            fs.log().err(message!(
                "error recording damage for stripe {} block {block}: {e}", { s.k.p.offset }));
        }
    }
}

fn readable_now(fs: &Fs, k: BkeySC<'_>) -> bool {
    let rcu = read_lock();
    k.arm::<Ptrs>().is_some_and(|kp| kp.ptrs_decoded(fs).any(|d| {
        !d.p.ptr.cached() &&
            (d.p.ec.is_some() || fs.dev_rcu(d.p.ptr.dev().into(), &rcu).is_some_and(|ca| ca.is_online()))
    }))
}

/// A pointer to a member device keeps its data and loses the stripe; one to a
/// removed device goes, and an extent with no copy left becomes an error key.
/// Reconcile re-replicates the rest. Damage is recorded uncounted: validate
/// counted the failure once.
fn drop_block_extent(t: &TransAttempt<'_>, idx: u64, block: u32, bp: BkeySC<'_, Backpointer>,
                     ext: Extent<'_, '_>) -> Result<(), BchError> {
    let fs = t.fs();

    let Some((iter, k)) = ext else { return Ok(()) };
    let Some(kp) = k.arm::<Ptrs>() else { return Ok(()) };

    let ours = kp.ptrs_decoded(fs).find(|d| d.p.in_stripe_block(idx, block));
    let Some(dev) = ours.map(|d| u32::from(d.p.ptr.dev())) else {
        return Ok(());
    };

    let mut n = t.bkey_reassemble_room(k, BKEY_EXTENT_U64s_MAX * size_of::<u64>())?;
    {
        let mut kp = n.reborrow().arm::<PtrsMut>().expect("a key with pointers, as it had ours");
        if dev == MEMBER_INVALID {
            kp.drop_ptrs_noerror(fs, |d| d.p.in_stripe_block(idx, block));
        } else {
            kp.drop_ec(fs, dev);
        }
    }

    if n.as_sc().can_read(fs) {
        let opts = get_io_opts(t, None, k)?;
        n.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change, 0)?;
    } else {
        n.set_error(fs, ErrorKeyReason::device_removed)?;
    }

    // reflink extents name no inode to record against
    if !readable_now(fs, n.as_sc()) && bp.v().target().btree == Btree::extents {
        damage::record_key(t, Btree::extents, k.k.p.into(), SbErrorId::stripe_reconstruct_failed)?;
    }

    t.update(iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

fn drop_block_extents(trans: &TransGuard<'_>, s: BkeySC<'_, Stripe<Validated>>, block: u32) -> Result<(), BchError> {
    // set_needs_reconcile() may charge for padding pointers
    let res = DiskReservation::new(trans.fs());
    let idx = s.k.p.offset;

    block_extents(trans.fs(), s, block)
        .for_each_commit(trans, BtreeIterFlags::INTENT, WbMaybeFlush::new().borrow(), Some(&res),
                         CommitFlags::NO_ENOSPC.into(), |t, bp, ext| drop_block_extent(t, idx, block, bp, ext))
}

/// What a round of a repair came to.
#[must_use]
pub(crate) enum StripeRepair<'f> {
    /// Repaired, deleted, or nothing to repair
    Done,
    /// Moves issued off the blocks it's narrowing by: repaired again once
    /// they're done. @live, its data blocks' sectors before them; @parks, a
    /// move that failed for want of space or devices.
    Narrowing { h: OpenStripe<'f>, live: u64, parks: Option<BchError> },
    /// The last round's moves moved nothing
    NoProgress,
    /// A lower waiting on its misfits to be moved out
    Waiting,
}

/// Masks by block: data blocks holding live data, blocks on a device that's
/// lost its durability, and blocks on one that's only offline - carried in
/// place, as an offline replica is kept: never moved, never dropped.
#[derive(Clone, Copy)]
pub(crate) struct StripeBlocks {
    pub(crate) live:    StripeBlockMask,
    pub(crate) bad:     StripeBlockMask,
    pub(crate) offline: StripeBlockMask,
}

impl StripeBlocks {
    pub(crate) fn get(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>) -> Result<Self, BchError> {
        let v = s.v();
        let Some(counts) = v.blockcounts() else {
            return fs.throw(Errcode::stripe_unknown_csum_type);
        };
        let rcu = read_lock();
        let mut b = StripeBlocks { live: StripeBlockMask::ZERO, bad: StripeBlockMask::ZERO,
                                   offline: StripeBlockMask::ZERO };

        for ((i, ptr), n) in (0..).zip(v.block_ptrs()).zip(counts) {
            if i < v.nr_data() && n.get() != 0 {
                b.live.set(i as usize, true);
            }
            if fs.dev_durability(ptr.dev().into(), &rcu) == 0 {
                b.bad.set(i as usize, true);
            } else if fs.dev_rcu(ptr.dev().into(), &rcu).is_some_and(|ca| !ca.is_online()) {
                b.offline.set(i as usize, true);
            }
        }
        Ok(b)
    }
}

/// Good data blocks are carried in place, so a device holding one counts
/// whatever its free space or state - offline or ro: nothing's written to it;
/// any other only if it can take a new block now, or has space coming.
/// Counting full ones made a repair on a full filesystem skip narrowing and
/// fail in the allocator every pass, forever.
fn stripe_repair_usable_devs(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, b: StripeBlocks,
                             devs: &mut DevsMask) {
    let mut carried = DevsMask::default();
    for i in (b.live & !b.bad).iter_ones() {
        carried.set(s.v().block_ptrs()[i].dev().into(), true);
    }
    *devs |= carried;

    let mark = fs.mark_lock().read();
    let rcu = read_lock();

    let all = *devs;
    for i in all.iter_ones().filter(|&i| !carried[i]) {
        let usable = fs.dev_rcu(i as u32, &rcu).is_some_and(|ca| {
            let usage = ca.usage_read_fast();
            ca.free_buckets_at(&usage, Watermark::normal) != 0 || ca.space_coming(&usage, &mark)
        });
        if !usable {
            devs.set(i, false);
        }
    }
}

/// How many live data blocks to evacuate before what's left fits, at
/// @redundancy, on the devices a repair can use - and those devices.
fn stripe_repair_need_evacuate(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, b: StripeBlocks, redundancy: u32)
    -> (u32, DevsMask)
{
    let v = s.v();
    let (mut devs, _) = fs.disk_label_ec_devs(v.disk_label.into(), v.sectors.get().into());
    stripe_repair_usable_devs(fs, s, b, &mut devs);

    // at most one block of a stripe per failure domain
    let nr_usable = devs_weight(&devs).min(fs.target_nr_domains(&devs));

    ((b.live.count_ones() as u32 + redundancy).saturating_sub(nr_usable), devs)
}

/// Clear needs_reconcile, or the stripe stays on the hipri queue and reconcile
/// revisits it forever.
fn stripe_repair_nothing_to_do(t: &TransAttempt<'_>, iter: &BtreeIter<'_>, s: BkeySC<'_, Stripe<Validated>>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    fs.event_inc_trace(events::stripe_repair_race, |out| prt!(out, "{}", s.to_text(fs)));

    let opts = get_io_opts(t, None, s.into())?;
    update_reconcile_opts(t, None, &opts, iter, 0, s.into(),
                          SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other)?;
    t.commit(None, CommitFlags::NO_ENOSPC)
}

/// A round of a repair: its transaction, and what its moves are issued into -
/// @moving, each holding a ref on @moves.
pub(crate) struct RepairRound<'a, 't> {
    pub(crate) trans:  &'a TransGuard<'t>,
    pub(crate) moving: &'a MovingShared,
    pub(crate) moves:  &'a BucketMoves,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Transient {
    Leave,
    Restructure,
}

fn live_sectors(s: BkeySC<'_, Stripe<Validated>>) -> u64 {
    s.v().blockcounts().map_or(0, |c| c.iter().take(s.v().nr_data() as usize).map(|n| u64::from(n.get())).sum())
}

fn evacuate_block_extent(r: &RepairRound<'_, '_>, t: &TransAttempt<'_>, idx: u64, block: u32,
                         ext: Extent<'_, '_>, parks: &mut Option<BchError>) -> Result<(), BchError> {
    let Some((iter, k)) = ext else { return Ok(()) };
    let opts = get_io_opts(t, None, k)?;
    let mut d = DataUpdateOpts { read_dev: u32::MAX, ..::pin_init::zeroed() };
    // the copies killed free nothing till the stripe's rebuilt
    d.bits.set_reserve_killed(true);
    if !evacuate_ptrs(t, k, &opts, &mut d, |p| p.in_stripe_block(idx, block))? {
        return Ok(());
    }

    let ret = moving_update::move_extent(r.moving, None, t, Some(r.moves), iter, k, &opts, &d, None);
    t.restarts_handled();
    match ret {
        Err(e) if move_err_parks(e) => {
            parks.get_or_insert(e);
            Ok(())
        }
        Err(e) if e.matches(Errcode::data_update_fail) || e.matches(Errcode::nocow_lock_blocked) => Ok(()),
        r => r,
    }
}

/// Block @block's extents' moves issued, each killing its pointer to the
/// block: an error that failed one for want of space or devices kept in
/// @parks.
fn evacuate_block(r: &RepairRound<'_, '_>, s: BkeySC<'_, Stripe<Validated>>, block: u32,
                  parks: &mut Option<BchError>) -> Result<(), BchError> {
    let idx = s.k.p.offset;

    block_extents(r.trans.fs(), s, block).for_each(r.trans, BtreeIterFlags::INTENT, WbMaybeFlush::new().borrow(),
                                                   |t, _, ext| {
        evacuate_block_extent(r, t, idx, block, ext, parks)?;
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(())
}

/// Too few devices to rebuild @s at its width: evacuate @need_evacuate of its
/// live data blocks so it narrows to what's left, and repair it again once the
/// moves are done.
fn stripe_repair_narrow<'f>(r: &RepairRound<'_, '_>, s: BkeySC<'_, Stripe<Validated>>, b: StripeBlocks,
                            h: OpenStripe<'f>, need_evacuate: u32) -> Result<StripeRepair<'f>, BchError> {
    let fs = r.trans.fs();

    fs.event_inc_trace(events::stripe_repair_narrow, |out| {
        prt!(out, "evacuating {} blocks\n{}", need_evacuate.min(b.live.count_ones() as u32), s.to_text(fs));
    });

    // bad devices' blocks first: that data has to move anyway
    let (bad, good) = (b.live & b.bad, b.live & !b.bad & !b.offline);
    let mut parks = None;
    for i in bad.iter_ones().chain(good.iter_ones()).take(need_evacuate as usize) {
        evacuate_block(r, s, i as u32, &mut parks)?;
    }
    Ok(StripeRepair::Narrowing { h, live: live_sectors(s), parks })
}

/// Our own extent updates change its block counts.
fn stripe_repair_reload(t: &TransAttempt<'_>, s: Bpos) -> Result<BkeyBuf, BchError> {
    let mut iter = BtreeIter::new(t, Btree::stripes, s, BtreeIterFlags::empty());
    Ok(BkeyBuf::from_key(iter.peek_slot_typed::<Stripe>(t)?))
}

/// Rebuild around the blocks that read clean, after taking every other
/// block's extents out of the stripe. Not inlined: rare, and
/// stripe_repair_opened()'s frame is under every move of a repair.
#[inline(never)]
fn stripe_repair_unrebuildable<'f>(r: &RepairRound<'_, '_>, h: OpenStripe<'f>, s: BkeySC<'_, Stripe<Validated>>,
                                   buf: KBox<StripeBuf>, b: StripeBlocks, redundancy: u32)
    -> Result<StripeRepair<'f>, BchError>
{
    let trans = r.trans;
    let fs = trans.fs();
    let clean = b.live & !buf.failed_mask(PRE);

    // found by backpointer
    trans.write_buffer_flush_sync()?;

    for i in (b.live & !clean).iter_ones() {
        drop_block_extents(trans, s, i as u32)?;
    }

    let key = trans.lockrestart_do(|t| stripe_repair_reload(t, s.k.p.into()))?;
    let s = BkeySC::from(&key).arm::<Stripe>().expect("a stripe, as reloaded");
    let b = StripeBlocks::get(fs, s)?;

    if (b.live & !clean).any() {
        let mut msg = ratelimit!(fs.log()).msg();
        write!(msg, "stripe repair: extents left in blocks being dropped from an unreconstructable stripe:\n{}",
               s.to_text(fs));
        return Ok(StripeRepair::Narrowing { h, live: live_sectors(s), parks: None });
    }

    if b.live.not_any() {
        let idx = s.k.p.offset;
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| stripe_delete(t, idx, true))?;
        return Ok(StripeRepair::Done);
    }

    let (need_evacuate, devs) = stripe_repair_need_evacuate(fs, s, b, redundancy);
    if need_evacuate != 0 {
        return stripe_repair_narrow(r, s, b, h, need_evacuate);
    }

    // clean blocks on devices that have lost their durability still move
    repair_rebuild(r, s, h, buf, devs, b.live & !b.bad, b.live & b.bad, redundancy)?;
    Ok(StripeRepair::Done)
}

/// Rebuilt at @redundancy: the stripe's own, or for a raise, more.
fn stripe_repair_opened<'f>(r: &RepairRound<'_, '_>, s: BkeySC<'_, Stripe<Validated>>, mut b: StripeBlocks,
                            h: OpenStripe<'f>, redundancy: u32, transient: Transient)
    -> Result<StripeRepair<'f>, BchError>
{
    let fs = r.trans.fs();

    let (mut buf, read_all) = repair_read(r.trans, s, b.live)?;

    let invalid = read_all && validate_msg(fs, s, &mut buf, true, b.live, here!()).is_err();
    let may_pass = b.offline | match transient {
        Transient::Leave       => buf.read_failed_mask(PRE),
        Transient::Restructure => StripeBlockMask::ZERO,
    };

    if invalid {
        // it reconstructs once the device is back
        if (buf.failed_mask(PRE) & b.offline).any() {
            return fs.throw(Errcode::stripe_repair_block_offline);
        }
        if (buf.failed_mask(PRE) & may_pass).any() {
            return fs.throw(Errcode::stripe_repair_block_read_err);
        }
        let ret = stripe_repair_unrebuildable(r, h, s, buf, b, redundancy);
        // the blocks that didn't read clean are out of the stripe: for a scrub,
        // not a repair
        return match transient {
            Transient::Leave       => ret.and_then(|_| fs.throw(Errcode::stripe_repair_unreconstructable)),
            Transient::Restructure => ret,
        };
    }

    // a block that failed the read is rewritten, not carried
    if read_all {
        b.bad |= buf.failed_mask(PRE) & !may_pass;
    }

    let (need_evacuate, devs) = stripe_repair_need_evacuate(fs, s, b, redundancy);
    if need_evacuate != 0 {
        if transient == Transient::Leave {
            return fs.throw(Errcode::stripe_repair_too_few_devs);
        }
        return stripe_repair_narrow(r, s, b, h, need_evacuate);
    }

    repair_rebuild(r, s, h, buf, devs, b.live & !b.bad, b.live & b.bad, redundancy)?;
    Ok(StripeRepair::Done)
}

/// Stripe @idx opened for repair: None if it's gone, or someone else has it
/// open. Not inlined: its iterator needn't be in the repair's frame.
#[inline(never)]
pub(crate) fn stripe_open<'f>(trans: &TransGuard<'f>, idx: u64) -> Result<Option<OpenStripe<'f>>, BchError> {
    trans.lockrestart_do(|t| {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx),
                                      BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
        if !iter.peek_slot(t)?.is_some_and(|k| k.is::<Stripe>()) {
            return Ok(None);
        }
        // so the trigger and reuse stay off it once we drop our locks
        OpenStripe::tryget_existing(t, &iter)
    })
}

/// Open stripe @h, as it is now, and its blocks - a copy: repair drops the
/// locks. None once there's nothing to repair or raise, or nothing in it.
/// Not inlined: its iterator and key needn't be in the repair's frame.
#[inline(never)]
fn stripe_repair_read(trans: &TransGuard<'_>, h: &OpenStripe<'_>,
                      mut blocks: impl FnMut(BkeySC<'_, Stripe<Validated>>) -> Result<Option<StripeBlocks>, BchError>)
    -> Result<Option<(BkeyBuf, StripeBlocks)>, BchError>
{
    let idx = h.idx();
    trans.lockrestart_do(|t| {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
        let Some(k) = iter.peek_slot(t)?.filter(|k| k.is::<Stripe>()) else {
            fs_inconsistent!(t.fs(), "stripe repair: open stripe {idx} missing");
            return Ok(None);
        };
        let copy = BkeyBuf::from_key(k);
        let s = BkeySC::from(&copy).arm::<Stripe>().expect("a stripe");
        let Some(b) = blocks(s)? else { return Ok(None) };

        if b.live.not_any() {
            // holders delete theirs as they let go
            stripe_delete(t, idx, true)?;
            t.commit(None, CommitFlags::NO_ENOSPC)?;
            return Ok(None);
        }
        if b.bad.not_any() && !s.v().redundancy().changing() {
            stripe_repair_nothing_to_do(t, &iter, s)?;
            return Ok(None);
        }
        Ok(Some((copy, b)))
    })
}

/// Round @r of repairing stripe @h, which the caller holds open: in attempts
/// of its own. @last_live: the live sectors the last round left, if it
/// narrowed.
pub(crate) fn stripe_repair<'f>(r: &RepairRound<'_, '_>, h: OpenStripe<'f>, last_live: Option<u64>)
    -> Result<StripeRepair<'f>, BchError>
{
    let trans = r.trans;
    let fs = trans.fs();
    let Some((copy, b)) = stripe_repair_read(trans, &h, |s| StripeBlocks::get(fs, s).map(Some))? else {
        return Ok(StripeRepair::Done);
    };
    let idx = h.idx();
    let s = BkeySC::from(&copy).arm::<Stripe>().expect("a stripe");
    if last_live == Some(live_sectors(s)) {
        return Ok(StripeRepair::NoProgress);
    }
    if b.bad.any() {
        return stripe_repair_opened(r, s, b, h, s.v().nr_redundant.into(), Transient::Restructure);
    }

    match stripe_decide(trans, s, WbMaybeFlush::new().borrow())? {
        Change::Raise(to) => {
            fs.event_inc_trace(events::stripe_raise, |out| prt!(out, "to redundancy {to}\n{}", s.to_text(fs)));
            return stripe_repair_opened(r, s, b, h, to, Transient::Restructure);
        }
        Change::Lower { to, blocked: false } => {
            fs.event_inc_trace(events::stripe_lower, |out| prt!(out, "to redundancy {to}\n{}", s.to_text(fs)));
            stripe_lower(trans, idx, to)?;
        }
        Change::Lower { blocked: true, .. } => {
            stripe_redundancy_set(trans, idx, StripeRedundancy::lower)?;
            return Ok(StripeRepair::Waiting);
        }
        Change::Keep => stripe_redundancy_set(trans, idx, StripeRedundancy::none)?,
    }
    Ok(StripeRepair::Done)
}

fn stripe_block_at_bp(ca: &Dev, s: BkeySC<'_, Stripe<Validated>>, bp: BkeySC<'_, Backpointer>)
    -> Option<usize>
{
    let bucket = BackpointerPos::from_bpos(ca.fs(), bp.k.p).bucket(ca).offset;
    s.v().block_ptrs().iter()
        .position(|p| u32::from(p.dev()) == u32::from(ca.dev_idx) && ca.sector_to_bucket(p.offset()) == bucket)
}

/// Repair can't find the block itself - it may be parity, or not live, and
/// repair reads only live data blocks. False if the stripe is gone, or
/// rewritten without that block, since @read was read.
fn repair_bad_block(ctxt: &Moving<'_>, trans: &TransGuard<'_>, read: BkeySC<'_, Stripe<Validated>>,
                    block: usize) -> Result<bool, BchError> {
    let fs = trans.fs();
    let want = &read.v().block_ptrs()[block];
    let mut ours = false;

    let Some(h) = stripe_open(trans, read.k.p.offset)? else { return Ok(false) };
    let Some((copy, b)) = stripe_repair_read(trans, &h, |s| {
        ours = s.v().block_ptrs().get(block).is_some_and(|p| ptr_eq(p, want));
        if !ours {
            return Ok(None);
        }
        let mut b = StripeBlocks::get(fs, s)?;
        b.bad.set(block, true);
        Ok(Some(b))
    })? else { return Ok(ours) };

    let s = BkeySC::from(&copy).arm::<Stripe>().expect("a stripe");
    // a narrowing is reconcile's to finish
    stack_pin_init!(let moves = BucketMoves::new());
    let r = RepairRound { trans, moving: ctxt.shared(), moves: &moves };
    let ret = stripe_repair_opened(&r, s, b, h, s.v().nr_redundant.into(), Transient::Leave);
    ctxt.wait_until(|| moves.drained().then_some(()));
    ret.map(|_| ours)
}

/// None if the stripe is open: its blocks are being written, and its
/// checksums aren't final.
pub(crate) fn stripe_block_to_scrub(ca: &Dev, k: BkeySC<'_>, bp: BkeySC<'_, Backpointer>)
    -> Option<(BkeyBuf, usize)>
{
    let s = k.arm::<Stripe>()?;
    let block = stripe_block_at_bp(ca, s, bp).filter(|_| !ca.fs().stripe_is_open(s.k.p.offset))?;
    Some((BkeyBuf::from_key(k), block))
}

/// A bad block is repaired as reconcile would a degraded stripe, not by
/// invalidating it: its extents outside the bad granule are intact, and may
/// be needed if the stripe can't be reconstructed. Not inlined: the walk's
/// frame is under every move it issues.
#[inline(never)]
pub(crate) fn scrub_stripe_block(ctxt: &Moving<'_>, trans: &TransGuard<'_>, ca: &Dev,
                                 s: BkeySC<'_, Stripe<Validated>>, block: usize) -> Result<(), BchError> {
    let fs = trans.fs();

    let r = match scrub_block(fs, s, block) {
        Ok(r) if r.bad_sectors > 0 => r,
        Ok(_) => return Ok(()),
        Err(e) if e == Errcode::ENOMEM_stripe_buf.into() => return Err(e),
        // stale, the stripe went away; offline, the walk finds it
        Err(_) => return Ok(()),
    };

    let ret = match repair_bad_block(ctxt, trans, s, block) {
        Ok(false) => return Ok(()),
        Err(e) if e.is_restart() => return Err(e),
        r => r.map(|_| ()),
    };

    let c = match ret {
        Ok(())  => ScrubCounter::stripe_block_repaired,
        Err(e)  => ScrubCounter::of_err(e).unwrap_or(ScrubCounter::stripe_block_repair_failed),
    };
    ctxt.stats().scrub_found(c, r.bad_sectors);

    let ty = s.v().csum_type.get();
    let mut msg = ratelimit!(fs.log()).msg();
    write!(msg, "scrub: stripe block {block} on {}: {} sectors bad", ca, r.bad_sectors);
    if let Some((want, got)) = r.mismatch {
        write!(msg, ", checksum expected ");
        want.to_text(&mut msg, ty);
        write!(msg, " got ");
        got.to_text(&mut msg, ty);
    }
    if let Some(e) = r.read_err {
        write!(msg, ", read error {e}");
    }
    write!(msg, "\n{}\n", s.to_text(fs));
    match ret {
        Ok(()) => write!(msg, "repairing stripe\n"),
        Err(e) => write!(msg, "error repairing stripe: {e}\n"),
    };
    match ret {
        Err(e) if e.matches(Errno::EROFS) => Err(e),
        _ => Ok(()),
    }
}

/// The blocks in @required, then the rest if one of those is bad (the bool).
pub(crate) fn repair_read(trans: &TransGuard<'_>, s: BkeySC<'_, Stripe<Validated>>, required: StripeBlockMask)
    -> Result<(KBox<StripeBuf>, bool), BchError>
{
    let fs = trans.fs();
    let v = s.v();
    let bytes = (usize::from(v.sectors.get()) << 9) * usize::from(v.nr_blocks);

    let mut buf = loop {
        match StripeBuf::new_whole(fs, s, MemWait::Blocked) {
            Err(e) if e.matches(Errcode::operation_blocked) => {
                trans.unlock_long();
                fs.stripe_buf_mem_wait(bytes);
            }
            ret => break ret?,
        }
    };

    trans.unlock_long();

    read_sync(fs, s, &mut buf, required);
    let read_all = !blocks_good(s, &buf, required);
    if read_all {
        read_sync(fs, s, &mut buf, !required);
    }
    Ok((buf, read_all))
}

/// Takes over the caller's claim @h and its read @read; the new stripe's task
/// does the writes.
fn repair_rebuild(r: &RepairRound<'_, '_>, s: BkeySC<'_, Stripe<Validated>>, h: OpenStripe<'_>,
                  read: KBox<StripeBuf>, devs: DevsMask, carry: StripeBlockMask, move_: StripeBlockMask,
                  redundancy: u32) -> Result<(), BchError>
{
    let trans = r.trans;
    let fs = trans.fs();
    let v = s.v();
    let (nr_data, nr_new_data) = (v.nr_data(), (carry | move_).count_ones() as u32);

    fs.ec.new_stripes.lock().reserve()
        .map_err(|_| fs.err(Errcode::ENOMEM_ec_new_stripe_alloc))?;
    let b = match StripeNew::alloc(fs, devs, Watermark::normal, v.disk_label.into(),
                                   v.bits.algorithm().into(), nr_new_data, redundancy, v.sectors.get().into()) {
        Ok(b) => b,
        Err(_) => {
            release_held(fs);
            return fs.throw(Errcode::ENOMEM_ec_new_stripe_alloc);
        }
    };
    let ns: &StripeNew = &b;

    // locked in short sections, never across a transaction's begin
    {
        let mut i = ns.lock();
        match Reuse::new(s, h.into_claim()) {
            Ok(mut r) => {
                r.buf = Some(OldBuf::Read(read));
                i.reuse = Some(r);
            }
            Err(claim) => {
                claim.put(fs);
                drop(i);
                discard_held(fs, b);
                return fs.throw(Errcode::ENOMEM_ec_new_stripe_alloc);
            }
        }

        init_new_stripe_from_old(&mut i, carry, move_, true);
    }

    // New space, reserved here, where a full filesystem fails with ENOSPC,
    // rather than NOFAIL once the buckets are ours: a narrower stripe's
    // parity, parity a raise adds, and blocks moved off a device outside
    // capacity - as a move's
    let narrowing = nr_new_data < nr_data;
    let (leaving_data, leaving_parity) = {
        let rcu = read_lock();
        let leaving = |p: &ExtentPtr| !fs.dev_in_capacity(p.dev().into(), &rcu);
        let (data, parity) = v.block_ptrs().split_at(nr_data as usize);
        (data.iter().enumerate().filter(|&(i, p)| move_[i] && leaving(p)).count() as u32,
         parity.iter().filter(|p| leaving(p)).count() as u32)
    };
    let new_parity = if narrowing { redundancy } else { leaving_parity + redundancy - u32::from(v.nr_redundant) };

    let ret = ns.lock().reserve_blocks(fs, leaving_data + new_parity, ReservationFlags::empty());
    let ret = ret.and_then(|()| trans.lockrestart_do(|t| stripe_idx_alloc(t, &mut ns.lock())));
    if let Err(e) = ret {
        discard_held(fs, b);
        return Err(e);
    }

    let target = match v.disk_label {
        0 => TargetEncoded::NONE,
        l => TargetEncoded::try_from(Target::Group(u32::from(l) - 1))
            .expect("a stripe's disk label, a u8, is a group a target holds"),
    };

    let ret = trans.lockrestart_do(|t| {
        let dev_stripe = dev_stripe_state_get(t.fs(), v.disk_label.into())?;
        let mut req = t.alloc_request(target, false, None, 0, 0,
                                      Watermark::normal, WriteFlags::empty(), AllocWait::Sync(None))?;
        let ret = new_stripe_alloc_buckets(t, &mut req, dev_stripe, &mut ns.lock(), true);
        match ret {
            Err(e) if e.matches(Errcode::operation_blocked) => {
                t.wait_on_allocator(&mut req, e)?;
                Err(t.restart(Errcode::transaction_restart_nested))
            }
            ret => ret,
        }
    });

    if let Err(e) = ret {
        let mut msg = ratelimit!(fs.log()).msg();
        write!(msg, "stripe repair: error allocating buckets for the new stripe: {e}");
        prt!(&mut msg, "\nold: {}", s.to_text(fs));
        prt!(&mut msg, "\nnew: {}", ns.lock().new_stripe.stripe().to_text(fs));
        drop(msg);

        discard_held(fs, b);
        return Err(e);
    }

    trans.unlock_long();

    // the buffers once the allocation's settled the stripe's shape: it may
    // have shrunk
    let mut i = ns.lock();
    if let Err(e) = i.buckets_add(fs).and_then(|()| i.make_bufs(fs)) {
        drop(i);
        discard_held(fs, b);
        return Err(e);
    }
    i.allocated = true;

    let _ = i.reserve_blocks(fs, redundancy - new_parity, ReservationFlags::nofail);

    let v = i.new_stripe.stripe().v();
    let stripe_sectors = u32::from(v.sectors.get()) * u32::from(v.nr_blocks);
    i.write = Some(r.moving.io_start(WRITE, stripe_sectors));
    drop(i);

    set_pending(fs, b);
    Ok(())
}
