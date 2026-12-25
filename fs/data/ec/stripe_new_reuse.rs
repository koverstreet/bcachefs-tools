// SPDX-License-Identifier: GPL-2.0

//! Stripe reuse: packing a new stripe into an old one, when devices are low on
//! space or a full stripe of new buckets can't be had.
//!
//! The reuse lru orders stripes by what must match - algorithm, redundancy,
//! disk label, block size - then by live data blocks, fewest first, so a new
//! stripe walks only the range it fits, most room first. The old stripe's live
//! data blocks come forward (carried in place, or moved if their device is
//! bad); its empty blocks and parity are dropped, and new buckets fill the
//! rest.
//!
//! The old stripe is held open from when it's picked until the new stripe's
//! teardown, keeping the trigger and other reusers off it. The new stripe's
//! task reads its carried blocks and folds them in.
//!
//! A repair's rebuild (repair.rs) reuses the stripe it replaces the same way,
//! carrying or moving every data block it can.

use crate::btree::bkey::{pos, BkeySC, BkeyV};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::util::errno::Errno;
use crate::data::ec::format::Stripe;
use crate::data::ec::buf::StripeBuf;
use crate::data::ec::open::{OpenStripe, StripeClaim};
use crate::data::ec::repair::StripeBlocks;
use crate::data::ec::stripe::{stripe_reuse_lru, StripeBlockMask, StripeKey, STRIPE_LRU_POS_EMPTY};
use crate::data::ec::stripe_new::{Internal, Slot};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::init::dev::devs_weight;
use crate::util::{alloc::{kbox_into_inner, kbox_pin_init, KBox}, vstructs::Validated};
use core::ops::ControlFlow;
use core::pin::Pin;
use pin_init::{init, Init};
use crate::format::Btree;

/// The old stripe a stripe being made reuses. Boxed: the key is kilobytes, and
/// pin-init can't initialize an Option in place.
pub(crate) struct Reuse {
    pub(crate) stripe: StripeKey,
    open:              StripeClaim,
    /// Its carried blocks, until the task has folded them in
    pub(crate) buf:    Option<OldBuf>,
}

pub(crate) enum OldBuf {
    /// Memory for the carried blocks, for the task to read into
    ToRead(KBox<StripeBuf>),
    /// A repair's, which read the stripe itself
    Read(KBox<StripeBuf>),
}

impl OldBuf {
    pub(crate) fn buf(&self) -> &StripeBuf {
        match self {
            OldBuf::ToRead(b) | OldBuf::Read(b) => b,
        }
    }
}

impl Reuse {
    /// On allocation failure, the claim back for the caller to put.
    pub(crate) fn new(old: BkeySC<'_, Stripe<Validated>>, open: StripeClaim)
        -> Result<KBox<Self>, StripeClaim>
    {
        // the initializer only runs once there's memory for it
        let mut open = Some(open);
        let claim = &mut open;
        let init = init!(Reuse {
            stripe <- StripeKey::empty(),
            open:   claim.take().expect("a claim, taken once"),
            buf:    None,
        }? BchError).chain(|r| {
            r.stripe.set(old);
            Ok(())
        });
        match kbox_pin_init(init) {
            Ok(r) => Ok(Pin::into_inner(r)),
            Err(_) => Err(open.expect("a claim the initializer didn't run to take")),
        }
    }

    pub(crate) fn put(self: KBox<Self>, fs: &Fs) {
        let Reuse { open, .. } = kbox_into_inner(self);
        open.put(fs);
    }
}

// ── Finding one ───────────────────────────────────────────────────────────

fn may_reuse_stripe(s: &Internal, old: &Stripe<Validated>, b: StripeBlocks) -> bool {
    let new = s.new_stripe.stripe().v();
    if old.disk_label != new.disk_label ||
       old.bits.algorithm() != new.bits.algorithm() ||
       old.nr_redundant != new.nr_redundant ||
       old.sectors != new.sectors {
        return false;
    }

    let mut devs = s.devs;
    for i in (b.live & !b.bad).iter_ones() {
        devs.set(old.block_ptrs()[i].dev().into(), false);
    }

    (b.live.count_ones() as u32) < new.nr_data() && devs_weight(&devs) > new.nr_redundant.into()
}

/// Stripe @idx opened as @s's Reuse, if @s may be packed into it. None if it's
/// gone or changed (the lru races with the write buffer) or open already. An
/// empty one that isn't open is deleted - a commit, restarting the caller's
/// walk.
fn get_old_stripe(t: &TransAttempt<'_>, s: &mut Internal, idx: u64)
    -> Result<Option<StripeBlocks>, BchError>
{
    let fs = t.fs();
    // intent locked until it's open: the stripe trigger deletes empty
    // stripes that aren't open, and can't open them
    let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx),
                                  BtreeIterFlags::INTENT | BtreeIterFlags::NOPRESERVE);
    let (iter, k) = iter.peek_slot_shared(t)?;
    let Some(old) = k.arm::<Stripe>() else { return Ok(None) };
    let v = old.v();

    if v.fragmentation_lru_pos() == STRIPE_LRU_POS_EMPTY {
        // the trigger doesn't always delete them: a stripe may still have
        // been open when the last of its data went
        if fs.stripe_is_open(idx) {
            return Ok(None);
        }
        t.delete_at(iter, UpdateTriggerFlags::empty())?;
        return t.commit_lazy(None, CommitFlags::NO_ENOSPC).map(|()| None);
    }

    let b = StripeBlocks::get(fs, old)?;
    if !may_reuse_stripe(s, v, b) {
        return Ok(None);
    }
    let Some(h) = OpenStripe::tryget_existing(t, iter)? else { return Ok(None) };
    assert!(s.reuse.is_none(), "a stripe being made with two old stripes");
    match Reuse::new(old, h.into_claim()) {
        Ok(r) => s.reuse = Some(r),
        Err(claim) => {
            claim.put(fs);
            return fs.throw(Errcode::ENOMEM_ec_new_stripe_alloc);
        }
    }
    Ok(Some(b))
}

/// The buckets @s had are put: they may clash with the old stripe's. A repair
/// may carry every data block; reuse leaves room for a new one.
pub(crate) fn init_new_stripe_from_old(s: &mut Internal, carry: StripeBlockMask, move_: StripeBlockMask, repair: bool) {
    let old_stripe = s.reuse.as_ref().expect("a new stripe laid out from an old one it doesn't have").stripe.stripe();
    let new = s.new_stripe.stripe().v();
    let (nr_blocks, nr_data) = (usize::from(new.nr_blocks), new.nr_data());
    // a reuse keeps the old stripe's redundancy; a repair keeps it, or raises it
    let (old_r, new_r) = (old_stripe.v().nr_redundant, new.nr_redundant);
    assert!(new_r == old_r || (repair && new_r > old_r),
            "a new stripe of redundancy {new_r} from an old one of {old_r}");
    debug_assert!((carry & move_).not_any(), "blocks {:?} both carried and moved", carry & move_);

    for b in &mut s.blocks[..nr_blocks] {
        assert!(matches!(b, Slot::Empty | Slot::Bucket(_)), "a new stripe laid out from an old one twice");
        *b = Slot::Empty;
    }

    for (j, i) in (carry | move_).iter_ones().enumerate() {
        let b = old_stripe.data_block(i).unwrap_or_else(|| {
            let idx = old_stripe.k.p.offset;
            panic!("a new stripe laid out from block {i} of stripe {idx}, not one of its data blocks")
        });
        assert!(j as u32 + 1 + u32::from(!repair) <= nr_data,
                "a new stripe of {nr_data} data blocks, from {} of an old one", j + 1);

        let old = b.idx();
        s.blocks[j] = if carry[i] { Slot::Carried { old } } else { Slot::Moving { old, bucket: None } };
        s.new_stripe.stripe_mut().block_ptrs_mut()[j] = b.ptr();
    }
}

fn stripe_reuse(t: &TransAttempt<'_>, s: &mut Internal) -> Result<(), BchError> {
    let fs = t.fs();
    let Some(lru) = stripe_reuse_lru(s.new_stripe.stripe().v()) else {
        return fs.throw(Errcode::stripe_alloc_blocked);
    };
    let mut iter = BtreeIter::new(t, Btree::lru, lru.start().to_bpos(), BtreeIterFlags::empty());
    let found = iter.for_each_max_norestart(t, lru.end().to_bpos(), |_, k| {
        Ok(match get_old_stripe(t, s, k.k.p.offset)? {
            Some(b) => ControlFlow::Break(Some(b)),
            None    => ControlFlow::Continue(()),
        })
    })?;

    let b = fs.require(found, Errcode::stripe_alloc_blocked)?;
    init_new_stripe_from_old(s, b.live & !b.bad, b.live & b.bad, false);
    Ok(())
}

/// Reuse is an optimization: only errors that mean allocating can't work
/// either are returned.
pub(crate) fn try_stripe_reuse(t: &TransAttempt<'_>, s: &mut Internal) -> Result<(), BchError> {
    match stripe_reuse(t, s) {
        Err(e) if e.is_restart() || e.matches(Errno::EROFS) => Err(e),
        _ => Ok(()),
    }
}

/// Reuse first if @s can't have its blocks on devices that aren't low on
/// space. low_on_space, not wants_space: that's copygc's own trigger, and
/// gating on it would start packing only once copygc already has work.
pub(crate) fn should_reuse_stripe(fs: &Fs, s: &Internal) -> bool {
    let mut avail = s.devs;
    avail &= !fs.copygc.low_on_space.get();
    avail.count_ones() < s.new_stripe.stripe().v().nr_blocks.into()
}
