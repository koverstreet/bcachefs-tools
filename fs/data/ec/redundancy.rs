// SPDX-License-Identifier: GPL-2.0

//! A stripe's redundancy against what its extents want, and lowering in place.
//!
//! The option scan marks a stripe decide (StripeRedundancy) when it meets an
//! extent wanting another redundancy than the stripe has - without walking
//! it, which the scanned key's attempt can't hold. An extent in a stripe to
//! decide isn't flagged for its redundancy; reconcile's stripe repair walks
//! the stripe's extents (BpExtents), and changes it to the redundancy t of
//! least IO, with S[w] sectors wanting w and k live data blocks of B sectors:
//!
//!   cost(t) = change(t) + sum over w != t of S[w] * (2 + w/k)
//!
//! - raise: change is (k + t) * B - read the data, write the parity;
//! - lower: free - trailing parity dropped, each parity row being independent
//!   (util/raid.rs) - to the most any extent wanting less wants, never 0. The
//!   misfits, extents wanting what it has or more, are moved out first: the
//!   stripe is left lower, its misfits flagged and the rest not, and parked
//!   till data moves;
//! - keep: none again, the extents wanting otherwise flagged and moved out.
//!
//! Costs are computed scaled by k. A changed stripe is none: the extents left
//! wanting otherwise are moved out, as their cost assumed. A scan marks a
//! lower stripe decide again: options changed may have changed its misfits.

use crate::alloc::backpointers::BpCoverage;
use crate::alloc::capacity::DiskReservation;
use crate::btree::bkey::{pos, BkeyI, BkeySC};
use crate::btree::bkey::prelude::*;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts, UpdateTriggerFlags,
                         Watermark};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::{WbFlush, WbMaybeFlush};
use crate::data::ec::format::{Stripe, StripeRedundancy};
use crate::data::ec::repair::StripeBlocks;
use crate::data::ec::stripe::StripeKey;
use crate::data::ec::update::{block_extents, create_watermark, stripe_lower_extents,
                              stripe_update_inject_crash};
use crate::data::ptrs::{BkeyVPtrs, Ptrs};
use crate::data::reconcile::needs_reconcile::update_reconcile_opts;
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::errcode::BchError;
use crate::format::{Btree, REPLICAS_MAX};
use crate::posix::{inode_opts::get_io_opts, logged_ops, logged_ops_format::LoggedOpStripeUpdate};
use crate::util::vstructs::Validated;
use core::ops::ControlFlow;
use pin_init::stack_pin_init;

pub(crate) enum Change {
    Keep,
    Raise(u32),
    Lower { to: u32, blocked: bool },
}

#[derive(Default)]
struct Wants([u64; REPLICAS_MAX as usize]);

impl Wants {
    fn wanted(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.0.iter().enumerate().filter(|&(_, &s)| s != 0).map(|(w, &s)| (w as u32, s))
    }

    fn moves(&self, t: u32, k: u64) -> u64 {
        self.wanted().filter(|&(w, _)| w != t).map(|(w, s)| s * (2 * k + u64::from(w))).sum()
    }

    fn decide(&self, cur: u32, k: u64, sectors: u64) -> Change {
        let mut best = (Change::Keep, self.moves(cur, k));
        let mut consider = |c, cost| if cost < best.1 { best = (c, cost) };

        if let Some(to) = self.wanted().map(|(w, _)| w).filter(|&w| w < cur).max().filter(|&t| t != 0) {
            let blocked = self.wanted().any(|(w, _)| w >= cur);
            consider(Change::Lower { to, blocked }, self.moves(to, k));
        }
        for (t, _) in self.wanted().filter(|&(w, _)| w > cur) {
            consider(Change::Raise(t), k * (k + u64::from(t)) * sectors + self.moves(t, k));
        }
        best.0
    }
}

pub(crate) fn stripe_decide(trans: &BtreeTrans<'_>, s: BkeySC<'_, Stripe<Validated>>, mut last_flushed: WbFlush<'_>)
    -> Result<Change, BchError>
{
    let fs = trans.fs();
    let live = StripeBlocks::get(fs, s)?.live;
    let mut wants = Wants::default();

    for block in live.iter_ones().map(|b| b as u32) {
        let coverage = block_extents(fs, s, block).for_each(trans, BtreeIterFlags::empty(),
                                                            last_flushed.reborrow(), |t, bp, ext| {
            if let Some((_, e)) = ext &&
               let Some(kp) = e.arm::<Ptrs>() &&
               kp.ptrs_decoded(fs).any(|d| d.p.in_stripe_block(s.k.p.offset, block)) {
                let opts = get_io_opts(t, None, e)?;
                let want = usize::from(opts.data_replicas).wrapping_sub(1);
                if opts.erasure_code && let Some(s) = wants.0.get_mut(want) {
                    *s += u64::from(bp.v().bucket_len);
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if coverage == BpCoverage::Short {
            return Ok(Change::Keep);
        }
    }
    Ok(wants.decide(s.v().nr_redundant.into(), live.count_ones() as u64, s.v().sectors.get().into()))
}

pub(crate) fn stripe_redundancy_set(trans: &TransGuard<'_>, idx: u64, r: StripeRedundancy) -> Result<(), BchError> {
    let fs = trans.fs();
    stack_pin_init!(let copy = StripeKey::empty());
    let copy = copy.get_mut();

    let mut changed = false;
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::INTENT);
        let (iter, k) = iter.peek_slot_shared(t)?;
        let k = k.arm::<Stripe>().filter(|k| k.v().redundancy() != r);
        changed = k.is_some();
        let Some(k) = k else { return Ok(()) };
        copy.set(k);
        t.bkey_make_mut(iter, k, UpdateTriggerFlags::empty(), |n| n.set_redundancy(t, r))
    })?;
    if !changed {
        return Ok(());
    }

    let s = copy.stripe();
    let res = DiskReservation::new(fs);
    for block in StripeBlocks::get(fs, s)?.live.iter_ones() {
        block_extents(fs, s, block as u32)
            .for_each_commit(trans, BtreeIterFlags::INTENT, WbMaybeFlush::new().borrow(),
                             Some(&res), CommitFlags::NO_ENOSPC.into(), |t, _, ext| {
                let Some((iter, k)) = ext else { return Ok(()) };
                let opts = get_io_opts(t, None, k)?;
                update_reconcile_opts(t, None, &opts, iter, 0, k, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change)
            })?;
    }
    Ok(())
}

pub(crate) fn stripe_lower(trans: &TransGuard<'_>, idx: u64, redundancy: u32) -> Result<(), BchError> {
    let fs = trans.fs();
    let watermark = create_watermark(Watermark::normal);
    let opts = CommitOpts::new().watermark(watermark).flags(CommitFlags::NO_ENOSPC);
    stack_pin_init!(let new = StripeKey::empty());
    let new = new.get_mut();

    let mut op = BkeyI::<LoggedOpStripeUpdate>::new();
    op.v.old_idx = idx.into();
    op.v.new_idx = idx.into();

    let mut lowered = false;
    trans.commit_do(None, opts, |t| {
        let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::INTENT);
        let (iter, k) = iter.peek_slot_shared(t)?;
        let k = k.arm::<Stripe>().filter(|k| u32::from(k.v().nr_redundant) > redundancy);
        lowered = k.is_some();
        let Some(k) = k else { return Ok(()) };
        k.v().csum_type_check(fs)?;

        new.set_lowered(k, redundancy as u8);
        let mut n = t.bkey_make_mut_noupdate(new.stripe())?;
        n.set_redundancy(t, StripeRedundancy::none)?;
        t.update(iter, n, UpdateTriggerFlags::empty())?;
        logged_ops::start(t, op.as_mut())
    })?;
    if !lowered {
        return Ok(());
    }

    stripe_update_inject_crash(trans)?;
    let ret = stripe_lower_extents(trans, new.stripe(), watermark);
    logged_ops::finish(trans, op.as_ref(), ret, CommitOpts::new().watermark(watermark))
}
