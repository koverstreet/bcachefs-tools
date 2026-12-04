// SPDX-License-Identifier: GPL-2.0

//! Stripe heads - the stripe being made for a disk label, algorithm,
//! redundancy and watermark - and the devices stripes are made on.
//!
//! A stripe's devices are its disk label's (label 0: every device), in two
//! views. disk_label_ec_devs() is what a stripe can be made on now - rw for
//! user data, durable, with the most common bucket size: what heads allocate
//! from and repair works with. disk_label_ec_rw_member_devs() is the
//! configured view, online or not, that can_widen is measured against, so a
//! device going offline and back doesn't have reconcile rewrite every stripe.

#![allow(non_camel_case_types)]

use crate::fs::{Dev, FsFlag, Fs};
use crate::alloc::disk_groups::Target;
use crate::alloc::foreground::{AllocWait, Blocked, OpenBucket, alloc_request, Watermark};
use crate::btree::{bkey::BkeyV, iter::TransAttempt};
use crate::alloc::dev_select::DevStripeState;
use crate::init::dev::DevsMask;
use crate::data::ec::buf::{MemWait, StripeBuf};
use crate::data::ec::stripe_new::{self, Internal, Slot, StripeBlock, StripeNew, StripeNewBox};
use crate::data::ec::stripe_new_reuse::OldRead;
use crate::data::ec::stripe_new_blocks::stripe_alloc_or_reuse;
use crate::errcode::{Errcode, BchError};
use crate::format::{DataType, MemberState, MetadataVersion, BKEY_PTRS_MAX};
use crate::locking::{ByteLock, ExclusiveGuard, Locked, Lockdep};
use crate::types::bits_to_longs;
use crate::data_structures::bitmap::BitArray;
use crate::debug::trace::events;
use crate::util::{alloc::kbox_pin_init, rcu::{read_lock, ReadGuard}, Printbuf};
use crate::{message, new_lock, prt};
use cstruct_macros::{bch_enum, MaybeZeroable};
use pin_init::{pin_data, pin_init};

/// How a disk label's new stripes' buckets are spread across its devices:
/// shared by its heads and repairs, freed only with the filesystem.
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable)]
pub struct EcDevStripeState {
    #[pin]
    pub lock: Locked<Lockdep<ByteLock>, DevStripes>,

    pub disk_label: u32,
}

#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable)]
pub struct DevStripes {
    pub block_stripe: DevStripeState,
    pub parity_stripe: DevStripeState,
}

/*
 * open:	the sector allocator can still hand blocks out of this stripe;
 *		it's the stripe head's h->s.
 * filling:	every block has been handed to a writer, but the writers haven't
 *		finished - buckets are still checked out, and the stripe can
 *		only be completed by the writers that already hold them.
 * in_flight:	every bucket has come back, the data is all in, and its task
 *		is creating it. This is the only state guaranteed to make
 *		progress on its own.
 *
 * The filling/in_flight split is what makes it possible to wait on stripe
 * buffer memory safely: a stripe that is filling may never complete (its
 * writers can go away), so blocking on one can deadlock, while an in_flight
 * stripe always drains.
 */
#[bch_enum(closed)]
#[nr]
#[repr(u32)]
pub enum EcStripeNewState {
    open,
    filling,
    in_flight,
}

pub type StripeBlockMask = BitArray<{ bits_to_longs(BKEY_PTRS_MAX as usize) }>;

/// The sector allocator's source of erasure coded buckets. Made on first use,
/// freed with the filesystem.
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable)]
pub struct EcStripeHead {
    #[pin]
    pub lock: Locked<Lockdep<ByteLock>, HeadState>,

    pub disk_label: u32,
    pub algo: u32,
    pub redundancy: u32,
    pub watermark: Watermark,
}

/// All as of one rw_devs_change_count, set together.
#[repr(C)]
#[derive(Default, MaybeZeroable)]
pub struct HeadDevs {
    pub change_count: usize,
    pub mask:         DevsMask,
    pub nr_active:    u32,
    pub blocksize:    u32,
    /// Too few for the head's redundancy: it makes no stripes
    pub insufficient: bool,
}

#[repr(C)]
#[derive(Default, MaybeZeroable)]
pub struct HeadState {
    pub devs: HeadDevs,

    pub nr_created: u64,

    pub s: Option<StripeNewBox>,
}

fn disk_label_target(disk_label: u32) -> Target {
    if disk_label != 0 { Target::Group(disk_label - 1) } else { Target::Null }
}

impl Fs {
    /// The most common bucket size among @devs; on a tie, the smaller.
    fn ec_pick_blocksize(&self, devs: &DevsMask, rcu: &ReadGuard) -> u32 {
        let sizes = || self.devs_rcu_in(devs.iter(), rcu).map(|ca| u32::from(ca.mi.get().bucket_size));

        sizes()
            .map(|size| (sizes().filter(|&s| s == size).count(), size))
            .fold((0, 0), |best, (nr, size)| {
                if nr > best.0 || (nr == best.0 && size < best.1) { (nr, size) } else { best }
            })
            .1
    }

    /// @blocksize 0: the most common size among them.
    pub fn disk_label_ec_devs(&self, disk_label: u32, blocksize: u32) -> (DevsMask, u32) {
        let mut devs = self.target_rw_devs(DataType::user, disk_label_target(disk_label));
        let rcu = read_lock();

        let all = devs;
        for ca in self.devs_rcu_in(all.iter(), &rcu).filter(|ca| ca.mi.get().durability == 0) {
            devs.clear(ca.dev_idx.into());
        }

        let blocksize = if blocksize != 0 { blocksize } else { self.ec_pick_blocksize(&devs, &rcu) };

        let all = devs;
        for ca in self.devs_rcu_in(all.iter(), &rcu).filter(|ca| u32::from(ca.mi.get().bucket_size) != blocksize) {
            devs.clear(ca.dev_idx.into());
        }
        (devs, blocksize)
    }

    /// redundancy + 2, not + 1: one data block plus parity is worse than
    /// replication. Failure domains count separately: the allocator won't put
    /// two blocks in one.
    pub fn ec_devs_sufficient(&self, devs: &DevsMask, disk_label: u32, redundancy: u32,
                              out: Option<&mut Printbuf>) -> bool {
        let nr_devs = devs.weight();
        let nr_domains = self.target_nr_domains(devs);
        let need = redundancy + 2;

        if nr_devs >= need && nr_domains >= need {
            return true;
        }

        if let Some(out) = out {
            write!(out, "disk_label {disk_label}: {nr_devs} devs, {nr_domains} domains, need {need} of each\n\
                         (bch2_disk_label_ec_devs() drops durability 0, and every\n\
                         device whose bucket size isn't the most common one)");
        }
        false
    }

    /// For reconcile, so it doesn't queue EC work that can't progress.
    pub fn can_form_ec_stripe(&self, target: u32, redundancy: u32, mut trace: Option<&mut Printbuf>) -> bool {
        if redundancy == 0 {
            if let Some(t) = trace.as_deref_mut() {
                write!(t, "redundancy 0");
            }
            return false;
        }

        let disk_label = match Target::decode(target) {
            // not folded to label 0, which would say yes to a target the
            // allocator won't serve
            Target::Group(g) if g > u8::MAX.into() => {
                if let Some(t) = trace.as_deref_mut() {
                    write!(t, "target group {g} > U8_MAX");
                }
                return false;
            }
            Target::Group(g) => g + 1,
            _                => 0,
        };

        let (devs, _) = self.disk_label_ec_devs(disk_label, 0);
        self.ec_devs_sufficient(&devs, disk_label, redundancy, trace)
    }

    /// Configured rw, online or not: what can_widen is measured against. A
    /// label whose group is gone counts every device, as label 0.
    pub fn disk_label_ec_rw_member_devs(&self, disk_label: u32, blocksize: u32) -> DevsMask {
        let rcu = read_lock();
        let mut devs = DevsMask::default();

        let label = match disk_label {
            0 => None,
            l => self.target_to_mask(disk_label_target(l), &rcu),
        };
        let in_label = |ca: &&Dev| label.is_none_or(|t| t.test(ca.dev_idx.into()));

        for ca in self.devs_rcu_in(0..self.nr_devices() as usize, &rcu).filter(in_label) {
            let mi = ca.mi.get();
            // not rw_durability(): a device leaves that going offline
            if mi.state == MemberState::rw &&
               mi.durability != 0 &&
               mi.data_allowed.contains(DataType::user.into()) &&
               u32::from(mi.bucket_size) == blocksize
            {
                devs.set(ca.dev_idx.into());
            }
        }
        devs
    }

    pub fn ec_rw_member_devs_nr(&self, disk_label: u8, sectors: u16) -> u32 {
        self.disk_label_ec_rw_member_devs(disk_label.into(), sectors.into()).weight()
    }
}

// A head is locked from lookup until stripe_head_put(). It hands its stripe on
// when every data block's claimed, when its devices change under a stripe not
// yet allocated, or when the filesystem or a device goes read-only.

pub(crate) type HeadGuard<'f> = ExclusiveGuard<'f, Lockdep<ByteLock>, HeadState>;

fn head_stripe<'g>(g: &'g HeadGuard<'_>) -> Option<&'g StripeNew> {
    g.s.as_deref()
}

/// Hand the stripe @g is filling on to the create path, as it is, with
/// error @err if it's cancelled.
fn stripe_head_detach(fs: &Fs, g: &mut HeadGuard<'_>, err: Option<BchError>) {
    let s = g.s.take().expect("detaching a stripe head's stripe, with none");
    if let Some(err) = err {
        s.err.set_first(err);
    }
    set_pending(fs, s);
}

/// A stripe not yet allocated that devices have left is cancelled.
fn stripe_head_devs_update(fs: &Fs, h: &EcStripeHead, g: &mut HeadGuard<'_>, change_count: usize) {
    let (mask, blocksize) = fs.disk_label_ec_devs(h.disk_label, 0);
    let mut leaving = mask;
    leaving.not_and(&g.devs.mask);

    g.devs.change_count = change_count;
    g.devs.nr_active    = mask.weight();
    g.devs.insufficient = !fs.ec_devs_sufficient(&mask, h.disk_label, h.redundancy, None);
    g.devs.blocksize    = blocksize;
    g.devs.mask         = mask;

    if head_stripe(g).is_some_and(|s| !s.lock().allocated) && !leaving.is_empty() {
        stripe_head_detach(fs, g, Some(fs.err(Errcode::EINTR_stripe_head_devs_changed)));
    }
}

/// Locked, made if there's none, its devices brought up to date.
pub(crate) fn stripe_head_get<'f>(t: &TransAttempt<'_, 'f>, disk_label: u32, algo: u32, redundancy: u32,
                       watermark: Watermark) -> Result<(&'f EcStripeHead, HeadGuard<'f>), BchError> {
    let fs = t.fs();
    if redundancy == 0 {
        return fs.throw(Errcode::ec_alloc_failed_no_redundancy);
    }
    // boxed, and freed only with @fs
    let fs_lifetime = |h: &EcStripeHead| -> &'f EcStripeHead { unsafe { &*core::ptr::from_ref(h) } };

    let mut heads = fs.ec.stripe_heads.lock_trans(t)?;
    if fs.flags.get(FsFlag::going_ro) {
        return fs.throw(Errcode::erofs_no_writes_stripe_head_get);
    }

    let found = heads.iter()
        .find(|h| h.disk_label == disk_label && h.algo == algo && h.redundancy == redundancy &&
                  h.watermark == watermark)
        .map(|h| fs_lifetime(h));

    let (h, mut g) = match found {
        Some(h) => {
            // not under the list's lock, or one head's waiters hold up every
            // other head's
            drop(heads);
            let g = h.lock.lock_trans(t)?;
            // the ec stop may have been through this head while we waited
            if fs.flags.get(FsFlag::going_ro) {
                return fs.throw(Errcode::erofs_no_writes_stripe_head_get_waited);
            }
            (h, g)
        }
        None => {
            let new = kbox_pin_init(pin_init!(EcStripeHead {
                lock <- new_lock!(HeadState::default()),
                disk_label,
                algo,
                redundancy,
                watermark,
            }? BchError));
            let pushed = new.and_then(|h| Ok(heads.push(h)?));
            if pushed.is_err() {
                return fs.throw(Errcode::ENOMEM_stripe_head_alloc);
            }
            let h = fs_lifetime(heads.last().expect("just pushed"));
            let g = h.lock.try_lock().expect("a new stripe head, locked");
            drop(heads);
            (h, g)
        }
    };

    let count = fs.allocator.rw_devs_change_count.get();
    if g.devs.change_count != count {
        stripe_head_devs_update(fs, h, &mut g, count);
    }

    if g.devs.insufficient {
        return fs.throw(Errcode::ec_alloc_failed_insufficient_devs);
    }
    Ok((h, g))
}

/// Its stripe handed on if every data block's been claimed.
pub(crate) fn stripe_head_put(fs: &Fs, mut g: HeadGuard<'_>) {
    let full = head_stripe(&g).is_some_and(|s| {
        let s = s.lock();
        s.allocated && s.blocks[..s.nr_data() as usize].iter().all(Slot::allocated)
    });
    if full {
        stripe_head_detach(fs, &mut g, None);
    }
}

/// @ca None: the filesystem.
fn stripe_on_dev(s: &Internal, ca: Option<&Dev>) -> bool {
    let Some(ca) = ca else { return true };
    let v = s.new_stripe.stripe().v();

    (0..usize::from(v.nr_blocks)).any(|i| {
        let ob_dev = s.blocks[i].bucket().map(|b| u32::from(b.id().dev()));
        // a carried block has no bucket of ours, only the key's pointer
        ob_dev == Some(ca.dev_idx.into()) ||
            (s.blocks[i].allocated() && v.block_ptrs()[i].dev() == ca.dev_idx)
    })
}

/// @ca None: every stripe, for going read-only - already set, so heads stay
/// empty after.
pub(crate) fn stripe_heads_stop(fs: &Fs, ca: Option<&Dev>) {
    let heads = fs.ec.stripe_heads.lock();
    for h in heads.iter() {
        let mut g = h.lock.lock();
        if head_stripe(&g).is_some_and(|s| stripe_on_dev(&s.lock(), ca)) {
            stripe_head_detach(fs, &mut g, Some(BchError::from(Errcode::erofs_no_writes_stripe_heads_stop)));
        }
    }
}

/// Nothing to read now, but passes keep their numbers.
fn stripes_read(_fs: &Fs) -> Result<(), BchError> {
    Ok(())
}
crate::recovery_pass!(stripes_read => stripes_read);

pub fn ec_exit(fs: &Fs) {
    let heads = core::mem::take(&mut *fs.ec.stripe_heads.lock());

    for h in heads {
        let mut g = h.lock.lock();
        if let Some(s) = head_stripe(&g) {
            let s = s.lock();
            let nr_blocks = usize::from(s.new_stripe.stripe().v().nr_blocks);
            assert!(s.blocks[..nr_blocks].iter().all(|b| b.bucket().is_none()),
                    "shutting down with a stripe head's stripe holding buckets");
            drop(s);
            stripe_new::discard_held(fs, g.s.take().expect("just seen"));
        }
    }
    assert!(fs.ec.new_stripes.lock().is_empty(), "shutting down with stripes still being made, or room kept for them");
}

pub(crate) fn stripe_heads_to_text(out: &mut Printbuf, fs: &Fs) {
    let heads = fs.ec.stripe_heads.lock();
    for h in heads.iter() {
        let g = h.lock.lock();
        prt!(out, "disk label {} algo {} redundancy {} {} nr created {}:\n",
             h.disk_label, h.algo, h.redundancy, h.watermark.name(), g.nr_created);
        if let Some(s) = head_stripe(&g) {
            stripe_new::new_stripe_to_text(out, fs, s);
        }
    }
}

/// Made on first use, freed only with the filesystem, so borrowed unlocked.
pub(crate) fn dev_stripe_state_get<'f>(t: &TransAttempt<'_, 'f>, disk_label: u32)
    -> Result<&'f EcDevStripeState, BchError>
{
    let fs = t.fs();
    let mut states = fs.ec.dev_stripe_states.lock_trans(t)?;

    let s = match states.iter().find(|s| s.disk_label == disk_label) {
        Some(s) => s,
        None => {
            let s = kbox_pin_init(pin_init!(EcDevStripeState {
                lock <- new_lock!(::pin_init::zeroed::<DevStripes>()),
                disk_label,
            }? BchError))?;
            states.push(s)?;
            states.last().expect("just pushed")
        }
    };
    Ok(unsafe { &*core::ptr::from_ref::<EcDevStripeState>(s) })
}

/// As wide as @h's devices allow, and capped by failure domains: one block per
/// domain is a hard requirement.
fn alloc_for_head(fs: &Fs, h: &EcStripeHead, g: &mut HeadGuard<'_>, max_data_blocks: u32)
    -> Result<StripeNewBox, BchError>
{
    let active = g.devs.nr_active.min(BKEY_PTRS_MAX);
    let nr_data = (active - h.redundancy).min(if max_data_blocks != 0 { max_data_blocks } else { !0 });

    // insufficiency was checked: at least redundancy + 2 domains
    let nr_domains = fs.target_nr_domains(&g.devs.mask);
    let nr_data = nr_data.min(nr_domains - h.redundancy);

    let failed = || {
        fs.log().err(message!("failed to allocate new stripe"));
        fs.err(Errcode::ENOMEM_ec_new_stripe_alloc)
    };
    fs.ec.new_stripes.lock().reserve().map_err(|_| failed())?;
    let s = StripeNew::alloc(fs, g.devs.mask, h.watermark, h.disk_label, h.algo, nr_data, h.redundancy, g.devs.blocksize)
        .map_err(|_| {
            stripe_new::release_held(fs);
            failed()
        })?;
    g.nr_created += 1;
    Ok(s)
}

/// Into new_stripes, in the room kept for it: no longer its maker's.
pub(crate) fn set_pending(fs: &Fs, b: StripeNewBox) {
    {
        let i = b.lock();
        assert!(i.allocated || b.err.load().is_some(),
                "stripe {} handed on, neither allocated nor cancelled", i.new_stripe.idx());
    }

    let mut v = fs.ec.new_stripes.lock();
    v.push_reserved(b);
    v.last().expect("just pushed").fill(&v);
}

/// The first unclaimed block on a device this write may allocate from.
fn pick_block(req: &alloc_request, i: &Internal) -> Option<usize> {
    let nr_data = i.nr_data() as usize;
    req.devs_sorted.data[..req.devs_sorted.nr as usize].iter().find_map(|&dev| {
        (0..nr_data).find(|&j| matches!(&i.blocks[j], Slot::Bucket(StripeBlock::Pinned(b)) if b.id().dev() == dev))
    })
}

fn claim_block(s: &StripeNew, i: &mut Internal, idx: usize) -> OpenBucket {
    let Slot::Bucket(StripeBlock::Pinned(b)) = core::mem::take(&mut i.blocks[idx]) else {
        unreachable!("block {idx}, picked: a pinned block")
    };
    let io = i.io_ref();
    let (claimed, ob) = b.claim(s, idx as u8, io);
    i.blocks[idx] = Slot::Bucket(StripeBlock::Claimed(claimed));
    ob
}

/// @h's stripe allocated, its buffers made and its task started, and a block
/// claimed for this write if given @wp_stripe.
fn head_stage(t: &TransAttempt<'_, '_>, req: &mut alloc_request, h: &EcStripeHead, g: &mut HeadGuard<'_>,
              wp_stripe: Option<&mut DevStripeState>) -> Result<Option<OpenBucket>, BchError> {
    let fs = t.fs();
    if g.s.is_none() {
        let s = alloc_for_head(fs, h, g, req.ec_max_data_blocks.into())?;
        g.s = Some(s);
    }

    let s = g.s.as_deref().expect("the head's stripe, just made");
    let mut i = s.lock();
    if !i.allocated {
        stripe_alloc_or_reuse(t, req, dev_stripe_state_get(t, h.disk_label)?, &mut i)?;

        fs.event_inc_trace(events::stripe_alloc, |out| {
            prt!(out, "\nnew: {}", i.new_stripe.stripe().to_text(fs));
            if let Some(r) = &i.reuse {
                prt!(out, "\nold: {}", r.stripe.stripe().to_text(fs));
            }
        });
    }

    // after the stripe's allocation, which clobbers devs_sorted
    let idx = wp_stripe.and_then(|stripe| {
        fs.dev_alloc_list(stripe, req);
        pick_block(req, &i)
    });

    // the buffers are the stripe's as soon as they're made: a retry makes only
    // what's still missing
    t.allocate_dropping_locks_big(|| {
        let wait = match req.wait {
            AllocWait::Never => MemWait::Never,
            AllocWait::Sync(_) | AllocWait::Async(_) => MemWait::Blocked,
        };
        let seen = Blocked::StripeBuf.events(fs).snapshot();
        let ret = (|| {
            if i.new_buf.is_none() {
                i.make_bufs(fs, wait)?;
            }
            idx.map_or(Ok(()), |idx| i.new_buf.as_mut().expect("a new stripe's buffer").alloc_block(idx, wait))
        })();
        if let (Err(e), AllocWait::Sync(blocked) | AllocWait::Async(blocked)) = (&ret, &mut req.wait) {
            if e.matches(Errcode::stripe_buf_mem_blocked) {
                *blocked = Some((Blocked::StripeBuf, seen));
            }
        }
        ret?;

        if let Some(r) = i.reuse.as_mut().filter(|r| r.read == OldRead::NoBuf) {
            r.buf = Some(StripeBuf::new_whole(fs, r.stripe.stripe(), MemWait::Never)?);
            r.read = OldRead::ToRead;
        }
        Ok(())
    })?;

    s.launch(&mut i);
    let ob = idx.map(|idx| claim_block(s, &mut i, idx));

    t.verify_not_restarted();
    Ok(ob)
}

/// Errors are ec_alloc_failed subtypes naming the reason: not fatal to the
/// write, which falls back to replication.
pub(crate) fn head_get<'f>(t: &TransAttempt<'_, 'f>, req: &mut alloc_request, algo: u32,
                           wp_stripe: Option<&mut DevStripeState>)
    -> Result<(&'f EcStripeHead, HeadGuard<'f>, Option<OpenBucket>), BchError>
{
    let fs = t.fs();
    let redundancy = u32::from(req.ec_replicas).wrapping_sub(1);
    // more parity than raid6's: 1.40's
    if redundancy > 2 && fs.request_incompat_feature(MetadataVersion::inline_data_csum).is_err() {
        return fs.throw(Errcode::ec_alloc_failed_redundancy_incompat);
    }
    let disk_label = match Target::decode(req.target) {
        Target::Group(g) if g > u8::MAX.into() => return fs.throw(Errcode::ec_alloc_failed_disk_label_too_big),
        Target::Group(g) => g + 1, /* 0 == no label */
        _ => 0,
    };

    let (h, mut g) = stripe_head_get(t, disk_label, algo, redundancy, req.watermark)?;
    match head_stage(t, req, h, &mut g, wp_stripe) {
        Ok(ob) => Ok((h, g, ob)),
        Err(e) => {
            stripe_head_put(fs, g);
            Err(if e.matches(Errcode::stripe_insufficient_devices) {
                fs.err(Errcode::ec_alloc_failed_stripe_alloc)
            } else {
                e
            })
        }
    }
}

