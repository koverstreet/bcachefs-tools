// SPDX-License-Identifier: GPL-2.0

//! The backpointer btrees: an index of the extents and btree nodes by the
//! device and sector they point to - for evacuating a device or a bucket,
//! scrub, and fsck of the allocation information.
//!
//! A backpointer's position is dev:(sector << extent_bp_shift) + suboffset -
//! the sector its pointer is at, and the pointer's crc.offset: the extents an
//! encoded (checksummed or compressed) extent is split into share its
//! pointer's sector, at different offsets into its data. extent_bp_shift is
//! the filesystem's, in its superblock, grown to fit encoded_extent_max: the
//! encoding isn't a constant, and converting to and from bpos takes the
//! filesystem. A bucket's backpointers are one range of positions.
//!
//! In BTREE_ID_stripe_backpointers, for erasure coded pointers to a removed
//! device, "dev" is synthetic: (stripe idx << 8) | block - at least 256,
//! never a real device's.
//!
//! What's here:
//! - the key type, and an extent pointer's backpointer: extent_ptr_to_bp()
//! - inserting and deleting them, from the triggers: bucket_backpointer_mod()
//! - what one points to, checked that it points back: backpointer_get_key()
//! - a range's backpointers walked to their extents, once checked that
//!   they're all there: BpExtents
//! - walking a bucket's backpointers in the order of what they point to:
//!   BpScanIter
//!
//! Their fsck is check_backpointers.rs.
//!
//! Backpointers are maintained through the btree write buffer, so a lookup
//! can see a stale one: before calling a backpointer bad, a pass flushes the
//! write buffer, once per key (WbMaybeFlush), and looks again. A repair that
//! deletes one commits inside the caller's attempt - and get_key() returns
//! None for it - as looping on a restart wouldn't see the deletion without
//! another flush: the caller moves on to the next backpointer.
//!
//! And a walk can miss one not flushed yet: a new extent's. Nothing it looks
//! up fails, so it has to know what to expect. BpExtents is a range and the
//! key that owns it - an alloc key for a bucket's, a stripe for a block's -
//! which says what the range's backpointers add up to. Its walk sums those
//! that resolve, and checks the sum against the owner as it is after: what
//! leaves the range meanwhile only makes it over. Short, the write buffer is
//! flushed - once per owner key, as for a lookup - and the range walked again:
//! the body can see an extent twice. Still short, or no flush due, backpointers
//! are missing: reported, a bucket marked for
//! check_extents_to_backpointers as its audit would, and the repair
//! scheduled (BpCoverage::Short). A backpointer that resolves to nothing
//! isn't summed, so a stale one can't hide a missing one. A walk the body
//! stops isn't checked.

use core::ops::{ControlFlow, RangeInclusive};
use crate::btree::bbpos::Bbpos;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, BkeyI, BkeyOps, BkeyS, BkeySC};
use crate::btree::bkey_buf::BkeyBuf;
use crate::alloc::background::alloc_to_v4;
use crate::alloc::capacity::DiskReserved;
use crate::alloc::check_backpointers::schedule_backpointers_repair;
use crate::alloc::format::AllocV4;
use crate::btree::iter::{polonius_key, BtreeIter, BtreeIterFlags, BtreeNodeRef, BtreeTrans,
    CommitFlags, CommitOpts, TransAttempt, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::WbFlush;
use crate::data::ec::format::Stripe;
use crate::data::extents::ExtentPtrDecoded;
use crate::data::ptrs::{ptr_data_type, ptr_disk_sectors, DecodedPtr, Ptrs};
use crate::data::reconcile::format::ReconcileWorkId;
use crate::data::reconcile::trigger::BkeyVReconcile;
use crate::data_structures::sort::heapsort_by;
use crate::debug::params as debug_params;
use crate::errcode::{BchError, Errcode};
use crate::format::{BTREE_MAX_DEPTH, Backpointer, BackpointerFlags, BkeyType, Bpos, Btree, DataType,
    Deleted, MetadataVersion};
use crate::fs::{Dev, Fs};
use crate::init::error::BkeyValidate;
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::init::progress::Progress;
use crate::locking::MemallocFlags;
use crate::os::kernel::{totalram_bytes, unlikely, PAGE_SIZE};
use crate::sb::members_format::MEMBER_INVALID;
use crate::util::alloc::Vec;
use crate::util::rcu::read_lock;
use crate::util::vstructs::Unvalidated;
use crate::util::{Printbuf, ToText};
use crate::{bkey_fsck_err_on, fsck_err, prt};

/// A backpointer btree position, ordered as the bpos it's encoded in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackpointerPos {
    pub dev:       u64,
    pub sector:    u64,
    /// < 1 << extent_bp_shift
    pub suboffset: u32,
}

impl BackpointerPos {
    /// In stripe_backpointers, the dev of block @block of stripe @idx, on a
    /// removed device.
    pub fn ec_removed_dev(idx: u64, block: u32) -> u64 {
        idx << 8 | u64::from(block)
    }

    pub fn from_bpos(fs: &Fs, p: impl BposFields) -> Self {
        let shift = fs.sb.extent_bp_shift.get();
        Self {
            dev:       p.inode(),
            sector:    p.offset() >> shift,
            suboffset: (p.offset() & ((1 << shift) - 1)) as u32,
        }
    }

    pub fn to_bpos(self, fs: &Fs) -> Bpos {
        pos(self.dev, (self.sector << fs.sb.extent_bp_shift.get()) + u64::from(self.suboffset))
    }

    pub fn bucket(self, ca: &Dev) -> Bpos {
        self.bucket_and_offset(ca).0
    }

    pub fn bucket_and_offset(self, ca: &Dev) -> (Bpos, u32) {
        let (bucket, offset) = ca.sector_to_bucket_and_offset(self.sector);
        (pos(self.dev, bucket), offset)
    }

    pub fn bucket_range(ca: &Dev, bucket: Bpos) -> RangeInclusive<Bpos> {
        let fs = ca.fs();
        let start = |b: u64| Self { dev: bucket.inode, sector: ca.bucket_to_sector(b), suboffset: 0 }
            .to_bpos(fs);

        // stripe backpointers put the stripe index in the snapshot field
        start(bucket.offset)..=start(bucket.offset + 1).nosnap_predecessor().with_snapshot(u32::MAX)
    }
}

impl BkeyOps for Backpointer {
    fn validate(v: &BkeyValidate<'_, '_, Backpointer<Unvalidated>>) -> Result<(), BchError> {
        let level = v.k.v().level;

        bkey_fsck_err_on!(v, u32::from(level) > BTREE_MAX_DEPTH, backpointer_level_bad,
                          "backpointer level bad: {level} >= {}", BTREE_MAX_DEPTH)?;
        bkey_fsck_err_on!(v, v.k.k.p.inode == u64::from(MEMBER_INVALID), backpointer_dev_bad,
                          "backpointer for MEMBER_INVALID")
    }

    #[cold]
    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, Backpointer<Unvalidated>>) {
        let p = k.k.p;
        let v = k.v();

        let bucket = fs.and_then(|fs| {
            let rcu = read_lock();
            let ca = fs.dev_rcu(p.inode as u32, &rcu)?;
            Some(BackpointerPos::from_bpos(fs, p).bucket_and_offset(ca))
        });

        match (fs, bucket) {
            (_, Some((b, offset))) => prt!(out, "bucket={}:{}:{offset} ", { b.inode }, { b.offset }),
            (Some(fs), None)       => prt!(out, "sector={}:{} ", { p.inode }, { p.offset } >> fs.sb.extent_bp_shift.get()),
            (None, _)              => prt!(out, "pos={}:{} ", { p.inode }, { p.offset }),
        }

        prt!(out, "btree={} level={}", v.btree_id.get(), v.level);
        prt!(out, " data_type=");
        v.data_type.get().to_text(out);
        match fs {
            Some(fs) => prt!(out, " suboffset={} len={} gen={} pos=",
                             BackpointerPos::from_bpos(fs, p).suboffset, { v.bucket_len }, v.bucket_gen),
            None     => prt!(out, " len={} gen={} pos=", { v.bucket_len }, v.bucket_gen),
        }
        prt!(out, "{}", { v.pos });

        if v.reconcile_phys() != ReconcileWorkId::none {
            prt!(out, " reconcile_phys={}", v.reconcile_phys());
        }
        if v.erasure_coded() {
            prt!(out, " ec");
        }
        if v.stripe_ptr() {
            prt!(out, " stripe");
        }
    }

    fn swab(_fs: Option<&Fs>, k: BkeyS<'_, Backpointer<Unvalidated>>) {
        let v = k.into_v_mut();

        v.flags = BackpointerFlags::from_bits(v.flags.into_bits().swap_bytes());
        v.bucket_len = { v.bucket_len }.swap_bytes();
        let mut pos = v.pos;
        pos.swab();
        v.pos = pos;
    }
}

impl Backpointer {
    /// The btree it's in - not the one it points into, target()'s: stripe
    /// blocks on removed devices have a btree of their own.
    pub fn bp_btree(&self) -> Btree {
        if self.stripe_ptr() { Btree::stripe_backpointers } else { Btree::backpointers }
    }

    /// What it points to.
    pub fn target(&self) -> Bbpos {
        Bbpos { btree: self.btree_id.get(), pos: self.pos.into() }
    }
}

impl BkeySC<'_, Backpointer> {
    /// Its own position - target() is what it points to.
    pub fn bbpos(&self) -> Bbpos {
        Bbpos { btree: self.v().bp_btree(), pos: self.k.p.into() }
    }
}

/// All but the reconcile phys bits: a cache of the extent's pending work, which
/// goes stale when a device's rotational flag flips - check_reconcile_work's to
/// repair, not a mismatch.
pub fn backpointers_match(l: &Backpointer, r: &Backpointer) -> bool {
    let (mut l, mut r) = (*l, *r);
    l.set_reconcile_phys(ReconcileWorkId::none);
    r.set_reconcile_phys(ReconcileWorkId::none);
    l == r
}

/// Pending work isn't tracked by bucket.
pub fn bp_reconcile_phys(fs: &Fs, level: u32, dev: u32, k: BkeySC<'_>) -> ReconcileWorkId {
    if level != 0 || !fs.dev_rotational(dev) {
        return ReconcileWorkId::none;
    }
    k.reconcile_work_id(fs).phys()
}

/// A stripe's is past the end of its blocks, clear of its extents' backpointers
/// - and, with the stripe index, of each other's: while a new stripe reuses an
/// old stripe's block both reference it, and without the index, deleting the
/// old stripe deletes the new one's backpointer. Stripe indices are below
/// U32_MAX, so they fit.
pub(crate) fn extent_ptr_to_bp_pos(fs: &Fs, k: BkeySC<'_>, p: &ExtentPtrDecoded) -> Bpos {
    let shift = fs.sb.extent_bp_shift.get();
    let dev = u64::from(p.ptr.dev());

    if let Some(s) = k.arm::<Stripe>() {
        // 1.40's, with inline data's checksums
        let snapshot = if fs.version() >= MetadataVersion::inline_data_csum {
            s.k.p.offset as u32
        } else {
            0
        };
        return spos(dev, ((p.ptr.offset() + u64::from(s.v().sectors.get())) << shift).wrapping_sub(1), snapshot);
    }

    let mut ret = pos(dev, (p.ptr.offset() << shift) + u64::from(p.crc.offset));
    if u32::from(p.ptr.dev()) == MEMBER_INVALID && let Some(ec) = p.ec {
        ret.inode = BackpointerPos::ec_removed_dev(ec.idx(), ec.block().into());
    }
    ret
}

pub fn extent_ptr_to_bp(fs: &Fs, btree: Btree, level: u32, k: BkeySC<'_>, d: &DecodedPtr<'_>)
    -> BkeyI<Backpointer>
{
    let dev = u32::from(d.p.ptr.dev());
    let sectors = if level != 0 { fs.btree_sectors().into() } else { k.k.size.into() };

    let mut bp = BkeyI::<Backpointer>::at(extent_ptr_to_bp_pos(fs, k, &d.p));
    bp.v = Backpointer {
        btree_id:   btree.into(),
        level:      level as u8,
        data_type:  ptr_data_type(fs, k, d).into(),
        bucket_gen: d.p.ptr.generation(),
        bucket_len: ptr_disk_sectors(sectors, &d.p) as u32,
        pos:        k.k.p,
        ..Default::default()
    };
    bp.v.set_reconcile_phys(bp_reconcile_phys(fs, level, dev, k));
    bp.v.set_erasure_coded(d.p.ec.is_some());
    bp.v.set_stripe_ptr(d.p.ec.is_some() && dev == MEMBER_INVALID);
    bp
}

/// check_extents_to_backpointers repairs this: schedule it, if it isn't going to run.
#[cold]
fn backpointer_mod_err(t: &TransAttempt<'_>, orig_k: BkeySC<'_>, new_bp: &BkeyI<Backpointer>,
                       found_bp: BkeySC<'_>, insert: bool) -> Result<(), BchError> {
    let fs = t.fs();
    let pass = RecoveryPass::check_extents_to_backpointers;

    if passes::will_run(fs, pass) {
        return Ok(());
    }

    let new_bp = BkeySC::<Backpointer>::from(new_bp);
    let mut msg = fs.log().msg();
    if insert {
        prt!(&mut msg, "existing backpointer found when inserting {}\n", new_bp.to_text(fs));
        let mut out = msg.indent(2);
        prt!(&mut out, "found {}\n", found_bp.to_text(fs));
        prt!(&mut out, "for {}", orig_k.to_text(fs));
    } else {
        prt!(&mut msg, "backpointer not found when deleting\n");
        let mut out = msg.indent(2);
        prt!(&mut out, "searching for {}\n", new_bp.to_text(fs));
        prt!(&mut out, "got {}\n", found_bp.to_text(fs));
        prt!(&mut out, "for {}", orig_k.to_text(fs));
    }

    passes::run_explicit(fs, &mut msg, pass, RunRecoveryPassFlags::empty())
}

fn bucket_backpointer_mod_nowritebuffer(t: &TransAttempt<'_>, orig_k: BkeySC<'_>,
                                        bp: &mut BkeyI<Backpointer>, insert: bool)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::new(t, bp.v.bp_btree(), bp.k.p.into(), BtreeIterFlags::INTENT);
    let k = iter.peek_slot(t)?.expect("a slot always has a key");

    let wrong = if insert {
        !k.is::<Deleted>()
    } else {
        k.arm::<Backpointer>().is_none_or(|found| !backpointers_match(found.v(), &bp.v))
    };
    if wrong {
        backpointer_mod_err(t, orig_k, bp, k, insert)?;
    }

    if !insert {
        bp.k.set_key_type(BkeyType::deleted);
        bp.k.set_val_bytes(0);
    }

    // The update points at its key until commit: copied, as @bp is the caller's
    let n = t.bkey_copy(bp.as_ref())?;
    t.update(&iter, n, UpdateTriggerFlags::empty())
}

/// Also its reconcile phys btree entry. Deleting turns @bp into a deletion.
pub fn bucket_backpointer_mod(t: &TransAttempt<'_>, orig_k: BkeySC<'_>, bp: &mut BkeyI<Backpointer>,
                              insert: bool) -> Result<(), BchError> {
    let phys = bp.v.reconcile_phys();
    if phys != ReconcileWorkId::none {
        let btree = phys.phys_btree().expect("phys bits that are never pending: bp_reconcile_phys()'s");
        t.bit_mod_buffered(btree, bp.k.p.into(), insert)?;
    }

    if debug_params::backpointers_no_use_write_buffer() {
        return bucket_backpointer_mod_nowritebuffer(t, orig_k, bp, insert);
    }

    if !insert {
        bp.k.set_key_type(BkeyType::deleted);
        bp.k.set_val_bytes(0);
    }

    t.update_buffered(bp.v.bp_btree(), &*bp)
}

fn extent_matches_bp(fs: &Fs, btree: Btree, level: u32, k: BkeySC<'_>,
                     bp: BkeySC<'_, Backpointer>) -> bool {
    let Some(kp) = k.arm::<Ptrs>() else { return false };

    let matches = kp.ptrs_decoded(fs).any(|d| {
        let bp2 = extent_ptr_to_bp(fs, btree, level, k, &d);
        bp.k.p == bp2.k.p && backpointers_match(bp.v(), &bp2.v)
    });
    matches
}

/// Commits.
pub(super) fn backpointer_del(t: &TransAttempt<'_>, btree: Btree, pos: Bpos) -> Result<(), BchError> {
    if !debug_params::backpointers_no_use_write_buffer() {
        t.bit_mod_buffered(btree, pos, false)?;
    } else {
        t.delete(btree, pos, UpdateTriggerFlags::empty())?;
    }
    t.commit(None, CommitFlags::NO_ENOSPC)
}

pub(super) fn backpointers_maybe_flush(t: &TransAttempt<'_>, visiting_k: BkeySC<'_>,
                            mut last_flushed: WbFlush<'_>) -> Result<(), BchError> {
    if debug_params::backpointers_no_use_write_buffer() {
        return Ok(());
    }
    last_flushed.maybe_flush(t, visiting_k)
}

/// For bucket @alloc_k: a btree bucket's backpointers come from interior
/// updates.
pub(super) fn bucket_backpointers_maybe_flush(t: &TransAttempt<'_>, alloc_k: BkeySC<'_>, a: &AllocV4,
                                              mut last_flushed: WbFlush<'_>) -> Result<(), BchError> {
    if debug_params::backpointers_no_use_write_buffer() {
        return Ok(());
    }
    last_flushed.maybe_flush_interior(t, alloc_k, a.data_type() == DataType::btree)
}

/// Reported, and on repair deleted - a commit, and with @last_flushed another.
fn backpointer_target_not_found(t: &TransAttempt<'_>, bp: BkeySC<'_, Backpointer>,
                                target: BkeySC<'_>, last_flushed: Option<WbFlush<'_>>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let v = *bp.v();

    let commit = last_flushed.is_some();

    // If we're using the btree write buffer, the backpointer we were looking
    // at may have already been deleted - failure to find what it pointed to
    // is not an error:
    if let Some(last_flushed) = last_flushed {
        if last_flushed.defers() &&
           !debug_params::backpointers_no_use_write_buffer() &&
           fs.backpointer_pending_note(bp) {
            return Ok(());
        }
        backpointers_maybe_flush(t, bp.into(), last_flushed)?;
    }

    let mut buf = Printbuf::new();
    prt!(&mut buf, "backpointer doesn't match {} it points to:\n",
         if v.level != 0 { "btree node" } else { "extent" });
    prt!(&mut buf, "{}", target.to_text(fs));
    prt!(&mut buf, "\nfound: {}", bp.to_text(fs));

    if let Some(kp) = target.arm::<Ptrs>() {
        for d in kp.ptrs_decoded(fs).filter(|d| u64::from(d.p.ptr.dev()) == bp.k.p.inode) {
            let bp2 = extent_ptr_to_bp(fs, v.btree_id.get(), v.level.into(), target, &d);
            prt!(&mut buf, "\nwant:  {}", BkeySC::<Backpointer>::from(&bp2).to_text(fs));
        }
    }

    if fsck_err!(t, backpointer_to_missing_ptr, "{}", buf)? {
        backpointer_del(t, v.bp_btree(), bp.k.p.into())?;

        // Normally, on transaction commit from inside a transaction, we'll
        // return -transaction_restart_nested, since a transaction
        // commit invalidates pointers given out by peek().
        //
        // However, since we're updating a write buffer btree, if we return a
        // transaction restart and loop we won't see that the backpointer has
        // been deleted without an additional write buffer flush - and those
        // are expensive.
        //
        // So we're relying on the caller immediately advancing to the next
        // backpointer and starting a new transaction immediately after
        // backpointer_get_key() returns None:
        if commit {
            t.commit(None, CommitFlags::NO_ENOSPC)?;
        }
    }
    Ok(())
}

/// None if it isn't there, which is reported.
fn get_node<'t>(t: &'t TransAttempt<'_>, bp: BkeySC<'_, Backpointer>, iter: &mut BtreeIter<'t>,
                last_flushed: Option<WbFlush<'_>>) -> Result<Option<BtreeNodeRef>, BchError>
{
    let fs = t.fs();
    let v = *bp.v();
    let btree = v.btree_id.get();

    assert!(v.level != 0, "a btree node's backpointer at level 0");

    let pos = Bpos::from(v.pos);
    *iter = BtreeIter::new_level(t, btree, pos, u32::from(v.level) - 1, BtreeIterFlags::empty());
    let node_k = {
        let Some(n) = iter.peek_node(t)? else {
            // Backpointer for nonexistent tree depth:
            let hole = BkeyI::<Deleted>::at(pos);
            backpointer_target_not_found(t, bp, BkeySC::<Deleted>::from(&hole).into(), last_flushed)?;
            return Ok(None);
        };
        let b = n.node();

        assert_eq!(u32::from(b.c.level.get()), u32::from(v.level) - 1, "node at the wrong level");

        if extent_matches_bp(fs, btree, v.level.into(), BkeySC::from(b.key()), bp) {
            return Ok(Some(BtreeNodeRef::from(b)));
        }

        if b.will_make_reachable() {
            return fs.throw(Errcode::backpointer_to_overwritten_btree_node);
        }

        /* a copy: the report may commit */
        BkeyBuf::from_key(BkeySC::from(b.key()))
    };

    backpointer_target_not_found(t, bp, BkeySC::from(&*node_k), last_flushed)?;
    Ok(None)
}

/// None if it isn't there, which is reported, or is a node not yet reachable.
/// @last_flushed None for a lookup inside a repair of the caller's: one that
/// neither flushes the write buffer nor commits.
pub(super) fn get_key<'i, 't>(t: &'t TransAttempt<'_>, bp: BkeySC<'_, Backpointer>,
                   iter: &'i mut BtreeIter<'t>, flags: BtreeIterFlags,
                   last_flushed: Option<WbFlush<'_>>)
    -> Result<Option<BkeySC<'i>>, BchError>
{
    let fs = t.fs();
    let v = *bp.v();
    let btree = v.btree_id.get();

    if unlikely(v.btree_id.get().0 >= fs.btree_id_nr_alive()) {
        return Ok(None);
    }

    let pos = Bpos::from(v.pos);
    *iter = BtreeIter::new_level(t, btree, pos, v.level.into(), flags);

    // peek_slot() doesn't normally return None - except when we ask for a
    // key at a btree level that doesn't exist:
    let hole = BkeyI::<Deleted>::at(pos);
    let k = iter.peek_slot(t)?.unwrap_or_else(|| BkeySC::<Deleted>::from(&hole).into());

    if extent_matches_bp(fs, btree, v.level.into(), k, bp) {
        // SAFETY: returned, ending this function's use of @iter
        return Ok(Some(unsafe { polonius_key(k) }));
    }

    if v.level == 0 {
        backpointer_target_not_found(t, bp, k, last_flushed)?;
        return Ok(None);
    }

    match get_node(t, bp, iter, last_flushed) {
        Ok(Some(_)) => Ok(iter.node_key_at_iter_level(t)),
        Ok(None) => Ok(None),
        Err(e) if e.matches(Errcode::backpointer_to_overwritten_btree_node) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether an extent's @bp matches what's there, looked up without reporting.
/// A btree node's isn't looked up: false.
pub(super) fn backpointer_target_matches(t: &TransAttempt<'_>, bp: BkeySC<'_, Backpointer>)
    -> Result<bool, BchError>
{
    let v = *bp.v();
    let btree = v.btree_id.get();
    if v.level != 0 || btree.0 >= t.fs().btree_id_nr_alive() {
        return Ok(false);
    }
    let mut iter = BtreeIter::new(t, btree, Bpos::from(v.pos), BtreeIterFlags::empty());
    let Some(k) = iter.peek_slot(t)? else { return Ok(false) };
    Ok(extent_matches_bp(t.fs(), btree, 0, k, bp))
}

/// What @bp points to, and @iter, there - at its level, or for a btree node
/// pointer at the node below: None if there's nothing, reported, and the
/// backpointer maybe deleted, committing.
pub fn backpointer_get_key<'i, 't>(t: &'t TransAttempt<'_>, bp: BkeySC<'_, Backpointer>,
                                   iter: &'i mut BtreeIter<'t>, flags: BtreeIterFlags,
                                   last_flushed: WbFlush<'_>)
    -> Result<Option<(&'i BtreeIter<'t>, BkeySC<'i>)>, BchError>
{
    // SAFETY: @iter is only read past here, shared with the key
    let k = get_key(t, bp, iter, flags, Some(last_flushed))?.map(|k| unsafe { polonius_key(k) });
    Ok(k.map(|k| (&*iter, k)))
}

pub(crate) fn backpointer_get_node<'t>(t: &'t TransAttempt<'_>, bp: BkeySC<'_, Backpointer>,
                                iter: &mut BtreeIter<'t>, last_flushed: WbFlush<'_>)
    -> Result<Option<BtreeNodeRef>, BchError>
{
    get_node(t, bp, iter, Some(last_flushed))
}

/// None for a backpointer whose target is gone - or in a stripe's block, a
/// btree node's.
pub type Extent<'k, 'a> = Option<(&'k BtreeIter<'a>, BkeySC<'k>)>;

/// An alloc key's sector counts, or what its backpointers add up to.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct BucketSectors {
    pub(super) dirty:  u32,
    pub(super) cached: u32,
    pub(super) stripe: u32,
}

impl BucketSectors {
    pub(super) fn of(a: &AllocV4) -> Self {
        Self { dirty: a.dirty_sectors, cached: a.cached_sectors, stripe: a.stripe_sectors }
    }

    fn add(&mut self, bp: &Backpointer) {
        let counter = match bp.data_type.get() {
            DataType::btree | DataType::user    => &mut self.dirty,
            DataType::cached                       => &mut self.cached,
            DataType::stripe | DataType::parity => &mut self.stripe,
            _ => return,
        };
        *counter = counter.wrapping_add(bp.bucket_len);
    }

    pub(super) fn any_over(&self, a: &Self) -> bool {
        self.dirty > a.dirty || self.cached > a.cached || self.stripe > a.stripe
    }

    fn any_under(&self, a: &Self) -> bool {
        self.dirty < a.dirty || self.cached < a.cached || self.stripe < a.stripe
    }

    pub(super) fn is_empty(&self) -> bool {
        self.dirty.wrapping_add(self.stripe).wrapping_add(self.cached) == 0
    }
}

/// What a bucket's backpointers add up to: sectors, and stripe keys' - zero
/// length, counted against stripe_refcount.
#[derive(Default)]
pub(super) struct BpSums {
    pub(super) sectors: BucketSectors,
    pub(super) stripes: u32,
    last:               Option<Bpos>,
}

impl BpSums {
    /// Once per position: a walk retries a backpointer on restart.
    pub(super) fn add(&mut self, bp: BkeySC<'_, Backpointer>) {
        let p = Bpos::from(bp.k.p);
        if self.last >= Some(p) {
            return;
        }
        self.last = Some(p);

        let v = bp.v();
        if v.level == 0 && v.btree_id.get() == Btree::stripes {
            self.stripes += 1;
        }
        self.sectors.add(v);
    }
}

/// What a bucket's backpointers are checked against. Stripe backpointers are
/// zero length, so they never show up in the sector counts: they're counted
/// against stripe_refcount, one per stripe referencing the bucket - from 1.40,
/// when each stripe has its own. A parity bucket's only backpointers are the
/// stripes', so its sector counts aren't checked at all; nor anything of an sb
/// or journal bucket's.
pub(super) struct BucketCounts {
    pub(super) sectors: Option<BucketSectors>,
    pub(super) stripes: Option<u32>,
}

impl BucketCounts {
    pub(super) fn of(fs: &Fs, a: &AllocV4) -> Self {
        let checked = !matches!(a.data_type(), DataType::sb | DataType::journal);
        Self {
            sectors: (checked && a.data_type() != DataType::parity).then(|| BucketSectors::of(a)),
            stripes: (checked && fs.version() >= MetadataVersion::inline_data_csum).then_some(a.stripe_refcount),
        }
    }

    fn short(&self, sums: &BpSums) -> bool {
        self.sectors.is_some_and(|have| sums.sectors.any_under(&have)) ||
            self.stripes.is_some_and(|have| sums.stripes < have)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BpCoverage {
    Complete,
    Short,
}

#[derive(Clone, Copy)]
pub enum BpOwner {
    Bucket { pos: Bpos, copygc: bool },
    StripeBlock { idx: u64, block: u32 },
}

pub struct BpExtents {
    pub btree:      Btree,
    pub range:      RangeInclusive<Bpos>,
    /// Backpointers of other bucket generations skipped
    pub generation: Option<u8>,
    pub owner:      BpOwner,
}

impl BpExtents {
    pub fn bucket(ca: &Dev, bucket: u64, generation: Option<u8>, copygc: bool) -> Self {
        let pos = pos(ca.dev_idx.into(), bucket);
        Self {
            btree: Btree::backpointers,
            range: BackpointerPos::bucket_range(ca, pos),
            generation,
            owner: BpOwner::Bucket { pos, copygc },
        }
    }

    fn flush_if_short(&self, t: &TransAttempt<'_>, sums: &BpSums, flush: Option<WbFlush<'_>>)
        -> Result<bool, BchError>
    {
        let fs = t.fs();
        // Pre upgrade, we expect all the buckets to be wrong, a write buffer
        // flush is pointless:
        let flush = flush.filter(|_| fs.version_upgrade_complete() >= MetadataVersion::backpointer_bucket_gen);

        match self.owner {
            BpOwner::Bucket { pos, .. } => {
                let mut iter = BtreeIter::new(t, Btree::alloc, pos, BtreeIterFlags::empty());
                let alloc_k = iter.peek_slot(t)?.expect("a slot always has a key");
                let a = alloc_to_v4(alloc_k);

                let short = self.generation.is_none_or(|g| g == a.generation) && BucketCounts::of(fs, &a).short(sums);
                if let Some(last_flushed) = flush.filter(|_| short) {
                    bucket_backpointers_maybe_flush(t, alloc_k, &a, last_flushed)?;
                }
                Ok(short)
            }
            BpOwner::StripeBlock { idx, block } => {
                let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::empty());
                let Some(k) = iter.peek_slot(t)? else { return Ok(false) };
                let want = k.arm::<Stripe>()
                    .and_then(|s| s.v().blockcounts().map(|c| u64::from(c[block as usize].get())));

                let short = want.is_some_and(|want| u64::from(sums.sectors.stripe) < want);
                if let Some(last_flushed) = flush.filter(|_| short) {
                    backpointers_maybe_flush(t, k, last_flushed)?;
                }
                Ok(short)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn missing(&self, fs: &Fs, sums: &BpSums) -> Result<(), BchError> {
        match self.owner {
            BpOwner::Bucket { pos, copygc } => {
                let Some(ca) = fs.dev_get(pos.inode as u32) else { return Ok(()) };
                ca.bucket_backpointer_mismatch.put(&ca, pos.offset, true).or_else(|_| ca.fs().throw(Errcode::ENOMEM_backpointer_mismatches_bitmap))?;
                schedule_backpointers_repair(&ca, pos.offset, copygc);
            }
            BpOwner::StripeBlock { idx, block } => {
                let mut msg = crate::ratelimit!(fs.log()).msg();
                prt!(&mut msg, "missing backpointers in stripe {idx} block {block}: \
                                {} sectors found, short of its count\n", sums.sectors.stripe);
                let _ = passes::run_explicit(fs, &mut msg, RecoveryPass::check_extents_to_backpointers,
                                             RunRecoveryPassFlags::ratelimit);
            }
        }
        Ok(())
    }

    /// @f on backpointer @bp_k and what it points to, looked up with @flags,
    /// counted into @sums if it's there; @skip for one not walked.
    fn bp_extent<'k, 't, R>(&self, t: &'k TransAttempt<'t>, bp_k: BkeySC<'k>, sums: &mut BpSums,
                            flags: BtreeIterFlags, mut last_flushed: WbFlush<'_>, skip: R,
                            f: impl for<'a, 'j, 'e> FnOnce(&'a TransAttempt<'t>, BkeySC<'j, Backpointer>,
                                                          Extent<'e, 'a>) -> Result<R, BchError>)
        -> Result<R, BchError>
    {
        let Some(bp) = BkeyI::<Backpointer>::from_key(bp_k)
            .filter(|bp| self.generation.is_none_or(|g| g == bp.v.bucket_gen)) else {
            return Ok(skip);
        };
        let bp = BkeySC::<Backpointer>::from(&bp);

        if let BpOwner::StripeBlock { .. } = self.owner {
            if bp.v().target().btree == Btree::stripes {
                return Ok(skip);
            }
            if bp.v().level != 0 {
                return f(t, bp, None);
            }
        }

        last_flushed.inc();
        let mut iter = BtreeIter::uninit(t.trans());
        let k = backpointer_get_key(t, bp, &mut iter, flags, last_flushed)?;
        if k.is_some() {
            sums.add(bp);
        }
        f(t, bp, k)
    }

    /// @walk returns whether its body stopped it.
    fn checked(&self, trans: &TransGuard<'_>, mut last_flushed: WbFlush<'_>,
               mut walk: impl FnMut(&mut BpSums, WbFlush<'_>) -> Result<bool, BchError>)
        -> Result<BpCoverage, BchError>
    {
        let mut flushed = false;
        loop {
            let mut sums = BpSums::default();
            if walk(&mut sums, last_flushed.reborrow())? {
                return Ok(BpCoverage::Complete);
            }

            let nr_flushes = last_flushed.nr_flushes();
            if !trans.lockrestart_do(|t| self.flush_if_short(t, &sums, (!flushed).then(|| last_flushed.reborrow())))? {
                return Ok(BpCoverage::Complete);
            }
            if flushed || last_flushed.nr_flushes() == nr_flushes {
                self.missing(trans.fs(), &sums)?;
                return Ok(BpCoverage::Short);
            }
            flushed = true;
        }
    }

    pub fn for_each<'t, F>(&self, trans: &'t TransGuard<'t>, flags: BtreeIterFlags,
                           last_flushed: WbFlush<'_>, mut f: F) -> Result<BpCoverage, BchError>
    where
        F: for<'a, 'k, 'e> FnMut(&'a TransAttempt<'t>, BkeySC<'k, Backpointer>, Extent<'e, 'a>)
               -> Result<ControlFlow<()>, BchError>,
    {
        self.checked(trans, last_flushed, |sums, mut last_flushed| {
            BtreeIter::new(trans, self.btree, *self.range.start(), BtreeIterFlags::empty())
                .for_each_max(trans, *self.range.end(), |t, _, bp_k| {
                    let next = ControlFlow::Continue(());
                    Ok(self.bp_extent(t, bp_k, sums, flags, last_flushed.reborrow(), next, &mut f)?
                        .map_break(|()| true))
                })
        })
    }

    /// @res put before each.
    pub fn for_each_commit<'t, F>(&self, trans: &'t TransGuard<'t>, flags: BtreeIterFlags,
                                  last_flushed: WbFlush<'_>, res: Option<&DiskReserved>,
                                  opts: CommitOpts, mut f: F) -> Result<(), BchError>
    where
        F: for<'a, 'k, 'e> FnMut(&'a TransAttempt<'t>, BkeySC<'k, Backpointer>, Extent<'e, 'a>)
               -> Result<(), BchError>,
    {
        let fs = trans.fs();
        self.checked(trans, last_flushed, |sums, mut last_flushed| {
            BtreeIter::new(trans, self.btree, *self.range.start(), BtreeIterFlags::empty())
                .for_each_max_commit(trans, *self.range.end(), BtreeIterFlags::empty(), res, opts, |t, _, bp_k| {
                    if let Some(res) = res {
                        res.put(fs);
                    }
                    self.bp_extent(t, bp_k, sums, flags, last_flushed.reborrow(), (), &mut f)
                })?;
            Ok(false)
        })?;
        Ok(())
    }
}

/// A backpointer btree walked in the order of what its backpointers point to: read
/// in batches as big as memory allows, sorted by target. What it hands out are
/// copies in its batch, which a restart doesn't invalidate. Over one range, or
/// a run of them - each read in turn, a batch spanning as many as it holds.
///
/// A peek is in its caller's attempt, and refilling the batch is a nested
/// attempt: it walks the btree in attempts of its own, then returns
/// transaction_restart_nested - and the caller's retry is served from the
/// batch, so it converges.
pub struct BpScanIter<'p, R = core::iter::Once<RangeInclusive<Bpos>>> {
    /* BTREE_ID_backpointers, BTREE_ID_stripe_backpointers */
    btree:      Btree,
    ranges:     R,
    /* what's left of the range being read */
    cur:        Option<(Bpos, Bpos)>,
    nr_flushes: u64,
    progress:   Option<&'p Progress<'p>>,
    batch:      Vec<BkeyI<Backpointer>>,
    /* a refill found nothing: the scan's at its end */
    done:       bool,
}

impl<R: Iterator<Item = RangeInclusive<Bpos>>> BpScanIter<'_, R> {
    /// The next backpointer, or None past the last range: in the caller's
    /// attempt @t, which a refill ends - see BpScanIter.
    fn peek(&mut self, t: &TransAttempt<'_>, last_flushed: &WbFlush<'_>)
        -> Result<Option<BkeySC<'_, Backpointer>>, BchError>
    {
        if self.nr_flushes != last_flushed.nr_flushes() {
            if let Some(pos) = self.batch.last().map(|bp| Bpos::from(bp.k.p)) {
                let mut iter = BtreeIter::new(t, self.btree, pos, BtreeIterFlags::empty());
                let bp = iter.peek_slot(t)?.and_then(BkeyI::from_key);
                self.batch.pop();
                if let Some(bp) = bp {
                    self.batch.push(bp)?;
                }
            }
            self.nr_flushes = last_flushed.nr_flushes();
        }

        if self.batch.is_empty() && !self.done {
            return Err(t.owner_and_restart(|trans| self.refill(trans)));
        }
        Ok(self.batch.last().map(BkeySC::from))
    }

    fn advance(&mut self) {
        self.batch.pop().expect("advancing a backpointer scan with nothing peeked");
    }

    /// The next batch, from where the last stopped, sorted last to first by
    /// what they point to - peek() takes from the end. At most a sixteenth of
    /// memory's worth, grown as it's read with nothing locked: a page's worth,
    /// then doubling. When it can't grow, the batch is what's been read -
    /// unless that's nothing.
    fn refill(&mut self, trans: &TransGuard<'_>) -> Result<(), BchError> {
        let bp_size = size_of::<BkeyI<Backpointer>>();
        let max = totalram_bytes() / 16 / bp_size;
        let progress = self.progress;

        while let Some((pos, end)) = self.cur.or_else(|| self.ranges.next().map(RangeInclusive::into_inner)) {
            self.cur = Some((pos, end));

            let mut iter = BtreeIter::new(trans, self.btree, pos, BtreeIterFlags::PREFETCH);
            let full = iter.for_each_max(trans, end, |t, iter, k| {
                let Some(bp) = BkeyI::<Backpointer>::from_key(k) else {
                    return Ok(ControlFlow::Continue(()));
                };
                if self.batch.len() >= max {
                    return Ok(ControlFlow::Break(true));
                }
                if self.batch.len() == self.batch.capacity() {
                    // Dropping SRCU too means beginning again, from this key.
                    // NOWARN: a failed vmalloc() warns
                    t.unlock_long();
                    let more = self.batch.len().max(PAGE_SIZE / bp_size);
                    let grew = {
                        let _nowarn = MemallocFlags::nowarn();
                        self.batch.reserve(more).is_ok()
                    };
                    if grew {
                        return Err(t.restart(Errcode::transaction_restart_backpointer_scan_grow));
                    }
                    if self.batch.is_empty() {
                        return t.fs().throw(Errcode::ENOMEM_backpointer_scan);
                    }
                    return Ok(ControlFlow::Break(true));
                }
                self.batch.push(bp)?;
                self.cur = Some((Bpos::from(k.k.p).successor(), end));
                if let Some(p) = progress {
                    p.update(t, iter)?;
                }
                Ok(ControlFlow::Continue(()))
            })?;
            if full {
                break;
            }
            self.cur = None;
        }
        trans.unlock_long();

        // not sort_unstable(): its recursion overflows the kernel stack
        heapsort_by(&mut self.batch, |a, b| b.v().target().cmp(&a.v().target()));
        self.done = self.batch.is_empty();
        Ok(())
    }

    /// Each backpointer in an attempt of its own, retried on restart; the peek and @f
    /// share @last_flushed.
    pub fn for_each<F>(&mut self, trans: &BtreeTrans<'_>, mut last_flushed: WbFlush<'_>, mut f: F)
        -> Result<(), BchError>
    where
        F: for<'a> FnMut(&'a TransAttempt<'_>, BkeySC<'_, Backpointer>, WbFlush<'_>)
            -> Result<(), BchError>,
    {
        while trans.lockrestart_do(|t| {
            let Some(bp) = self.peek(t, &last_flushed)? else { return Ok(false) };
            f(t, bp, last_flushed.reborrow())?;
            Ok(true)
        })? {
            self.advance();
        }
        Ok(())
    }
}

impl<'p> BpScanIter<'p> {
    pub fn new(btree: Btree, range: RangeInclusive<Bpos>, progress: Option<&'p Progress<'_>>) -> Self {
        Self::ranges(btree, core::iter::once(range), progress)
    }
}

impl<'p, R: Iterator<Item = RangeInclusive<Bpos>>> BpScanIter<'p, R> {
    pub fn ranges(btree: Btree, ranges: R, progress: Option<&'p Progress<'_>>) -> Self {
        Self { btree, ranges, cur: None, nr_flushes: 0, progress, batch: Vec::new(), done: false }
    }
}
