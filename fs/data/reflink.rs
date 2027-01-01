// SPDX-License-Identifier: GPL-2.0

//! Reflink: extents shared by more than one file, or one file at more than
//! one offset. An extent made indirect moves to BTREE_ID_reflink as a
//! reflink_v (or indirect_inline_data), with a refcount; the extents btree
//! maps it with reflink_p keys, each a range of the reflink btree's offsets
//! from its idx.
//!
//! A reflink_p's references: one on every indirect extent its refd range -
//! idx - front_pad to idx + size + back_pad - overlaps. Its trigger takes them
//! on insert, an indirect extent at a time, and widens the pads to take in all
//! of each one it found; overwriting it walks the refd range again and drops
//! them. The pads are what makes that the same set: an indirect extent can be
//! split later (copygc, reconcile), and a fragment past the live range would
//! otherwise keep a reference no reflink_p drops.
//!
//! An indirect extent whose refcount reaches zero is deleted by its own
//! trigger. gc recounts the references from scratch (ReflinkGc).
//!
//! A refd range with nothing there in the reflink btree is a fsck error,
//! repaired by narrowing the pads, or flagging the reflink_p REFLINK_P_ERROR
//! over the missing part of its live range - which stops the error from
//! being reported again, and is cleared if the indirect extent is found.
//!
//! Flagging cuts the pointer. The cut changes nothing it references - each
//! present range still is, once - so the repair inserts raw, and accounts
//! what did change itself: the snapshot's count of keys. Where it runs
//! (RepairFrom) says what else it owes. From the read path it commits. Under
//! gc it commits, and counts into gc's copies the pieces its walk has passed
//! - the walk counts the one ending where the pointer did when it retries.
//! From the reflink_p's own trigger, the pointer is the update being
//! triggered, which the repair's insert takes over. The trigger repairs only
//! what's being inserted - a pointer being overwritten is going, and a
//! repaired copy of it would take over its update.
//!
//! An indirect extent is a key of the Indirect family, its value an IndirectVal: a
//! key narrows to one with arm::<Indirect>() - bkey_is_indirect() - and its
//! refcount is read and edited through it (IndirectVal, IndirectValMut), in
//! whichever form it's held.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_eq, bkey_ge, bkey_gt, bkey_lt, pos, AnyVal, BkeyI, BkeyS,
    BkeySC, BkeyV, BkeyVMut, POS_MAX, POS_MIN, BkeyOps};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::check_allocations::gc_mark;
use sum_refinements::sum_refinement;
use crate::alloc::{accounting, capacity::DiskReservation};
use crate::btree::trigger::TriggerOp;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags,
                         TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::data::reflink_format::{IndirectInlineData, IndirectInlineDataV2, ReflinkP,
    ReflinkPIdxFlags, ReflinkV};
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::data::extent_update::ExtentUpdateOpts;
use crate::data::extents::{Data, Extents};
use crate::data::io_misc::fpunch_one;
use crate::errcode::{Errcode, BchError};
use crate::data::inline_data::{InlineDataRef, InlineVal};
use crate::data::ptrs::{HasPtrsMut, PtrsMut};
use crate::fs::Fs;
use crate::init::error::BkeyValidate;
use crate::sb::errors::FsckFlags;
use crate::data_structures::{dst_room::CopyOf, gaps::{RangeShaped, Segment, WithGapsExt},
    genradix::SharedGenRadix, indexed::Indexed};
use crate::types::{Le32, Le64};
use crate::os::kernel::{fatal_signal_pending, unlikely};
use crate::util::refcount::TryRefcount;
use crate::util::vstructs::{InPlace, Unvalidated};
use crate::util::Printbuf;
use crate::{message, bkey_fsck_err_on, fsck_err_flags, fsck_err_on, inode_fsck_err, prt};
use crate::posix::inode;
use core::mem::size_of;
use core::ops::{Index, Range};
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use cstruct_macros::MaybeZeroable;
use crate::format::{Bpos, Btree, BkeyType, MetadataVersion, SbFeature};

/// An indirect extent's value, of any type, in any state: what makes its key
/// type one of Indirect's - an indirect extent, refcounted, in the reflink
/// btree, what a reflink_p points to. A key armed to it is a
/// BkeySC<'_, Indirect>, BkeyS<'_, Indirect>, &BkeyI<Indirect>.
#[sum_refinement(AnyVal => Indirect)]
pub trait IndirectVal<'a> {
    /// bkey_refcount_c().
    fn refcount(self) -> &'a Le64;
}

#[sum_refinement(AnyVal)]
pub trait IndirectValMut<'a> {
    /// bkey_refcount().
    fn refcount_mut(self) -> &'a mut Le64;
}

macro_rules! indirect_vals {
    ($($ty:ident),*) => { $(
        impl<'a, S: InPlace> IndirectVal<'a> for &'a $ty<S> {
            fn refcount(self) -> &'a Le64 {
                &self.refcount
            }
        }

        impl<'a, S: InPlace> IndirectValMut<'a> for &'a mut $ty<S> {
            fn refcount_mut(self) -> &'a mut Le64 {
                &mut self.refcount
            }
        }
    )* };
}
indirect_vals!(ReflinkV, IndirectInlineData, IndirectInlineDataV2);

// ── gc ───────────────────────────────────────────────────────────────────

/// An indirect extent, as gc counts the reflink_p references to it. Relaxed
/// throughout: offset and size are published with the table, as its len() is.
#[derive(MaybeZeroable)]
pub struct GcEntry {
    offset:   AtomicU64,
    size:     AtomicU32,
    refcount: AtomicI32,
}
crate::genradix_entry!(GcEntry);

/*
 * gc's table of indirect extents: gc counts every reflink_p's references into
 * it, and at its end checks the reflink btree's refcounts against it.
 *
 * Who uses it when - gc's phase, c->gc.pos, is what orders them:
 *
 *  - Emptied by bch2_gc_reflink_start(), in gc's own thread, gc.lock held
 *    for write and gc.pos still not_running; then built by gc_reflink_add(),
 *    as gc walks the reflink btree - from each key as check_repair left it, so
 *    a reflink_v repaired into an error key isn't in it. Nothing else reads
 *    it then: the readers are reflink_ps' gc triggers, and commits run those
 *    only for keys gc.visited(), and gc walks reflink before any btree with
 *    reflink_ps - bch2_gc_btree_order(). gc.set_pos() is a SeqLock write, which
 *    the read in gc.visited() pairs with: a reader that sees gc past reflink
 *    sees the table as built.
 *
 *  - Read while gc marks: by gc's thread, and by commits' gc triggers, at
 *    once. Only an entry's refcount changes - atomically; offset, size and the
 *    entries' number are as built.
 *
 *  - Its number zeroed by gc_reflink_done() - while commits' gc triggers may
 *    still read it, which then find nothing to count, as C's did. And the
 *    table freed, by bch2_gc_free(), once gc.pos is back to not_running,
 *    under mark_lock for write.
 *
 * Not fenced: the free from commits' gc triggers. A commit runs those outside
 * mark_lock, after gc.visited(), so one that saw gc running can still be
 * counting into the table when it's freed. Nothing commits during
 * check_allocations today, so it isn't reached; nothing stops it either. The
 * fix is a grace period between not_running and the free - a dedicated SRCU,
 * read around commit's gc trigger run, gc.visited() rechecked inside. Not
 * btree.trans.barrier, which every transaction already holds: gc would wait
 * for it holding gc.lock, which a btree update waits for holding it.
 *
 * So it's shared through &Fs, its entries atomic: the phase is what keeps the
 * counts right - a reader out of turn would count against a part-built table,
 * wrongly but safely. The free is what's unsafe - SharedGenRadix::free()'s
 * nothing using it, which the hole above leaves its caller unable to keep.
 */
pub struct ReflinkGc {
    table: SharedGenRadix<GcEntry>,
    nr:    AtomicUsize,
}

impl ReflinkGc {
    pub(crate) fn new() -> Self {
        ReflinkGc { table: SharedGenRadix::new(), nr: AtomicUsize::new(0) }
    }
}

impl Index<usize> for ReflinkGc {
    type Output = GcEntry;

    // Not checked against len(): gc_reflink_done() zeroes it under readers,
    // and an entry below what it was is still there
    fn index(&self, i: usize) -> &GcEntry {
        self.table.get(i).expect("a gc table entry below its number")
    }
}

impl Indexed for ReflinkGc {
    fn len(&self) -> usize {
        // Relaxed: set before gc.pos passes reflink, whose seqcount publishes it; read
        // after gc_reflink_done() zeroes it, it's 0, and nothing is counted
        self.nr.load(Relaxed)
    }
}

impl RangeShaped for &GcEntry {
    type Idx = u64;

    fn range(&self) -> Range<u64> {
        let end = self.offset.load(Relaxed);
        end - u64::from(self.size.load(Relaxed))..end
    }
}

/// Count @p's references over @refs into gc's table: as reflink_p_gc_idx().
/// With @check_repair, what isn't there is the missing indirect extent error.
fn gc_idx(
    t:            &TransAttempt<'_>,
    p:            BkeySC<'_, ReflinkP>,
    refs:         Range<u64>,
    flags:        UpdateTriggerFlags,
    check_repair: bool,
) -> Result<(), BchError> {
    let gc = &t.fs().reflink_gc;
    let add = if flags.contains(UpdateTriggerFlags::OVERWRITE) { -1 } else { 1 };
    let first = gc.partition_point(|r| r.offset.load(Relaxed) <= refs.start);

    for s in (first..gc.len()).map(|i| &gc[i]).with_gaps(refs) {
        match s {
            Segment::Item(r) if flags.contains(UpdateTriggerFlags::GC) =>
                assert!(r.refcount.fetch_add(add, Relaxed) + add >= 0,
                        "reflink gc refcount underflow at {}", r.offset.load(Relaxed)),
            Segment::Gap(missing) if check_repair =>
                indirect_extent_missing_error(t, p, missing, RepairFrom::Gc)?,
            _ => {}
        }
    }
    Ok(())
}

/// Check @k's refcount against gc's count.
fn gc_write_reflink_key(
    t:    &TransAttempt<'_>,
    iter: &BtreeIter<'_>,
    k:    BkeySC<'_>,
    idx:  &mut usize,
) -> Result<(), BchError> {
    let fs = t.fs();
    let Some(k) = k.arm::<Indirect>() else { return Ok(()) };
    let refcount = k.refcount();
    let table = &fs.reflink_gc.table;

    let r = loop {
        match table.get(*idx) {
            Some(r) if r.offset.load(Relaxed) < k.k.p.offset => *idx += 1,
            r                                                 => break r,
        }
    };

    let Some(r) = r.filter(|r| r.offset.load(Relaxed) == k.k.p.offset && r.size.load(Relaxed) == k.k.size) else {
        fs.log().err(message!("unexpected inconsistency walking reflink table at gc finish"));
        return fs.throw(Errcode::EINVAL_reflink_gc_table_mismatch);
    };

    let r_refcount = r.refcount.load(Relaxed) as u32;

    if fsck_err_on!(t, r_refcount as u64 != refcount.get(), reflink_v_refcount_wrong,
                    "reflink key has wrong refcount:\n{}\nshould be {}", k.to_text(fs), r_refcount)? {
        let mut new = t.bkey_make_mut_noupdate(k)?;

        if r_refcount == 0 {
            new.k_mut().set_key_type(BkeyType::deleted);
        } else {
            *new.as_s().refcount_mut() = (r_refcount as u64).into();
        }
        t.update(iter, new, UpdateTriggerFlags::empty())?;
    }
    Ok(())
}

/// gc's end: the reflink btree's refcounts, checked against its counts.
pub(crate) fn gc_reflink_done(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::reflink, POS_MIN, BtreeIterFlags::PREFETCH);
    let mut idx = 0;

    let ret = iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC,
                                   |t, iter, k| gc_write_reflink_key(t, iter, k, &mut idx));
    fs.reflink_gc.nr.store(0, Relaxed);
    ret
}

/// gc's start: the table empty, for gc_reflink_add() to fill.
pub(crate) fn gc_reflink_start(fs: &Fs) {
    fs.reflink_gc.nr.store(0, Relaxed);
}

/// A table entry for @k, its count zero, if it's an indirect extent: gc's walk
/// of the reflink btree, in order, from each key as check_repair left it. A
/// restart marks a key again, and its entry is the last.
pub(crate) fn gc_reflink_add(fs: &Fs, k: BkeySC<'_>) -> Result<(), BchError> {
    if !k.is::<Indirect>() {
        return Ok(());
    }

    let gc = &fs.reflink_gc;
    let mut nr = gc.len();
    let offset = k.k.p.offset;

    if let Some(last) = nr.checked_sub(1).and_then(|i| gc.get(i)) {
        let last = last.offset.load(Relaxed);
        if last == offset {
            nr -= 1;
        } else {
            assert!(last < offset, "reflink gc table built out of order: {offset} after {last}");
        }
    }

    gc.table.prealloc(nr)
        .map_err(|_| fs.err(Errcode::ENOMEM_gc_reflink_start))?;
    let r = gc.table.get(nr).expect("a gc table entry, just allocated");
    r.offset.store(offset, Relaxed);
    r.size.store(k.k.size, Relaxed);
    r.refcount.store(0, Relaxed);
    gc.nr.store(nr + 1, Relaxed);
    Ok(())
}

/// For gc_free(): the table, freed.
///
/// # Safety
/// gc.pos is back to not_running, and nothing is still counting into the
/// table - which isn't guaranteed: see ReflinkGc.
pub(crate) unsafe fn gc_reflink_free(fs: &Fs) {
    unsafe { fs.reflink_gc.table.free() }
}

// ── reflink pointers ─────────────────────────────────────────────────────

impl BkeySC<'_, ReflinkP> {
    /// What it maps, in the reflink btree's offsets.
    pub(crate) fn live(&self) -> Range<u64> {
        let idx = self.v().idx();
        idx..idx + self.k.size as u64
    }

    /// What it holds references on: live(), and its pads.
    pub(crate) fn refd(&self) -> Range<u64> {
        let (live, v) = (self.live(), self.v());
        live.start - v.front_pad.get() as u64..live.end + v.back_pad.get() as u64
    }
}

impl BkeyOps for ReflinkP {
    fn validate(v: &BkeyValidate<'_, '_, ReflinkP<Unvalidated>>) -> Result<(), BchError> {
        let p = v.k.v();

        bkey_fsck_err_on!(v, p.idx() < p.front_pad.get() as u64, reflink_p_front_pad_bad,
                          "idx < front_pad ({} < {})", p.idx(), p.front_pad.get())?;

        // what it covers ends at an indirect position there can be: what's
        // added to idx - cutting its front, remapping it - stays within that
        let end = p.idx() + v.k.k.size as u64 + p.back_pad.get() as u64;
        bkey_fsck_err_on!(v, end > ReflinkPIdxFlags::IDX_MAX, reflink_p_idx_bad,
                          "past the maximum indirect position: idx {} + size {} + back_pad {} > {}",
                          p.idx(), { v.k.k.size }, p.back_pad.get(), ReflinkPIdxFlags::IDX_MAX)
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, ReflinkP<Unvalidated>>) {
        let p = k.v();

        write!(out, "idx {} front_pad {} back_pad {}", p.idx(), p.front_pad.get(), p.back_pad.get());

        if p.error() {
            write!(out, " error");
        }

        if p.may_update_options() {
            write!(out, " may_update_opts");
        }
    }

    #[allow(unreachable_code, unused_variables, unused_mut)]
    fn merge(_fs: &Fs, mut l: BkeyS<'_>, r: BkeySC<'_>) -> bool {
        /*
         * Disabled for now, the triggers code needs to be reworked for merging
         * of reflink pointers to work:
         */
        return false;

        let (l_idx, l_error) = {
            let l = l.arm::<ReflinkP>().expect("a reflink_p");
            (l.v().idx(), l.v().error())
        };
        let r_p = r.arm::<ReflinkP>().expect("a reflink_p").v();

        if l_idx + l.k.size as u64 != r_p.idx() {
            return false;
        }

        if l_error != r_p.error() {
            return false;
        }

        l.k.resize(l.k.size + r.k.size);
        true
    }

    fn check_repair(t: &TransAttempt<'_>, _iter: &BtreeIter<'_>, _btree: Btree, _level: u32,
                    k: BkeySC<'_>) -> Result<(), BchError> {
        let p = k.arm::<ReflinkP>().expect("a reflink_p");
        gc_idx(t, p, p.refd(), UpdateTriggerFlags::empty(), true)
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::reflink_p);

    fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        trigger_reflink_p(t, op)
    }
}

// ── indirect extents ─────────────────────────────────────────────────────

/// Either kind: reflink_ps' indices are offsets in inode 0, so nothing past it
/// can be referenced - and gc's table, built in key order, is in offset order.
fn indirect_pos_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    bkey_fsck_err_on!(v, bkey_gt(v.k.k.p, pos(0, ReflinkPIdxFlags::IDX_MAX)), reflink_v_pos_bad,
                      "indirect extent above maximum position 0:{}", ReflinkPIdxFlags::IDX_MAX)
}

impl BkeyOps for ReflinkV {
    fn validate(v: &BkeyValidate<'_, '_, ReflinkV<Unvalidated>>) -> Result<(), BchError> {
        indirect_pos_validate(&v.into())?;
        crate::data::ptrs::bkey_ptrs_validate(&v.into())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, ReflinkV<Unvalidated>>) {
        write!(out, "refcount: {} ", k.v().refcount.get());

        crate::data::ptrs::bkey_ptrs_to_text(out, fs, k.into());
    }

    crate::data::ptrs::ptrs_ops!();

    const TRIGGER: Option<BkeyType> = Some(BkeyType::reflink_v);

    fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::INSERT) {
            check_indirect_extent_deleting(op);
        }
        crate::alloc::buckets::trigger_extent(t, op)
    }
}

/*
 * Currently disabled, needs to be debugged:
 */
// ── indirect inline data ─────────────────────────────────────────────────

#[cold]
fn indirect_inline_data_to_text(out: &mut Printbuf, refcount: &Le64, d: InlineDataRef<'_>) {
    write!(out, "refcount {} ", refcount.get());
    d.to_text(out);
}

impl BkeyOps for IndirectInlineData {
    fn validate(v: &BkeyValidate<'_, '_, IndirectInlineData<Unvalidated>>) -> Result<(), BchError> {
        indirect_pos_validate(&v.into())
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, IndirectInlineData<Unvalidated>>) {
        indirect_inline_data_to_text(out, &k.v().refcount, k.v().inline_data())
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::indirect_inline_data);

    fn trigger(_t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        check_indirect_extent_deleting(op);
        Ok(())
    }
}

impl BkeyOps for IndirectInlineDataV2 {
    fn validate(v: &BkeyValidate<'_, '_, IndirectInlineDataV2<Unvalidated>>) -> Result<(), BchError> {
        indirect_pos_validate(&v.into())?;
        crate::data::inline_data::csum_validate(&v.into(), &v.k.v().csum)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, IndirectInlineDataV2<Unvalidated>>) {
        indirect_inline_data_to_text(out, &k.v().refcount, k.v().inline_data())
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::indirect_inline_data);
}

// ── lookup ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RepairFrom {
    Read,
    Gc,
    Trigger,
}

impl RepairFrom {
    fn insert_flags(self) -> UpdateTriggerFlags {
        match self {
            RepairFrom::Trigger => UpdateTriggerFlags::NORUN | UpdateTriggerFlags::OVERWRITE_TRIGGERED,
            _                   => UpdateTriggerFlags::NORUN,
        }
    }
}

/// A reflink_p to an indirect extent that's there after all: its error flag
/// cleared.
#[cold]
fn indirect_extent_not_missing(t: &TransAttempt<'_>, p: BkeySC<'_, ReflinkP>, from: RepairFrom)
    -> Result<(), BchError>
{
    let mut new = t.bkey_make_mut_noupdate(p)?;

    new.v_mut().set_error(false);
    t.insert(Btree::extents, new, from.insert_flags())?;

    if from != RepairFrom::Read {
        return Ok(());
    }

    t.commit(None, CommitFlags::NO_ENOSPC)?;
    Err(t.restart(Errcode::transaction_restart_nested))
}

/// @p refers to @missing, which the reflink btree has nothing in: an fsck
/// error. Fixed by narrowing @p's pads, if it's only those that are missing,
/// or else by flagging @p's missing part REFLINK_P_ERROR.
#[cold]
fn indirect_extent_missing_error(
    t:       &TransAttempt<'_>,
    p:       BkeySC<'_, ReflinkP>,
    missing: Range<u64>,
    from:    RepairFrom,
) -> Result<(), BchError> {
    let fs = t.fs();

    if p.v().error() {
        return Ok(());
    }

    let (live, refd) = (p.live(), p.refd());

    assert!(refd.start <= missing.start && missing.end <= refd.end,
            "missing range {missing:?} outside the reflink_p's references {refd:?}");

    /* Wrapping: a missing range in the front pad starts before live.start */
    let mut missing_pos = p.k.start_pos();
    missing_pos.offset = missing_pos.offset.wrapping_add(missing.start.wrapping_sub(live.start));

    let mut buf = Printbuf::new();
    write!(buf, "pointer to missing indirect extent in ");
    crate::init::error::inum_offset_err_msg(t, &mut buf, 0, missing_pos)?;

    write!(buf, "-{}\n", missing_pos.offset.wrapping_add(missing.end - missing.start) << 9);
    prt!(&mut buf, "{}", p.to_text(fs));
    write!(buf, "\nmissing reflink btree range {}-{}", missing.start, missing.end);

    if inode_fsck_err!(t, p.k.p.into(), reflink_p_to_missing_reflink_v, "{}", buf.as_str())? {
        let mut new = t.bkey_make_mut_noupdate(p)?;

        /*
         * Is the missing range not actually needed?
         *
         * p.v->idx refers to the data that we actually want, but if the
         * indirect extent we point to was bigger, front_pad and back_pad
         * indicate the range we took a reference on.
         */

        let (mut front, mut cut) = (None, None);

        if missing.end <= live.start {
            new.v_mut().front_pad = ((live.start - missing.end) as u32).into();
        } else if missing.start >= live.end {
            new.v_mut().back_pad = ((missing.start - live.end) as u32).into();
        } else {
            let mut new_start = new.k().start_pos();
            let mut new_end   = Bpos::from(new.k().p);

            new_start.offset += missing.start.saturating_sub(live.start);
            new_end.offset   -= live.end.saturating_sub(missing.end);

            let overlap = "the missing range overlaps the live range";

            if missing.start > live.start {
                let mut f = t.bkey_make_mut_noupdate(p)?;
                f.reborrow().arm::<Extents>().expect("a reflink_p is an extent")
                    .cut_back(new_start).expect(overlap);
                front = Some(BkeyBuf::from_key(f.as_sc()));
            }

            new.reborrow().arm::<Extents>().expect("a reflink_p is an extent")
                .cut_front(fs, new_start).expect(overlap)
                .cut_back(new_end).expect(overlap);

            new.v_mut().set_error(true);

            if missing.end < live.end {
                cut = Some(BkeyBuf::from_key(new.as_sc()));
            }
        }

        let fragments = i64::from(front.is_some()) + i64::from(cut.is_some());

        t.insert_snapshot_whiteouts(Btree::extents, p.k.p.into(), new.k().p.into())?;
        t.insert(Btree::extents, new, from.insert_flags())?;

        if fragments != 0 {
            accounting::add(t, accounting::Snapshot { id: p.k.p.snapshot, btree: Btree::extents },
                            accounting::SnapshotCounters {
                                keys: fragments, key_bytes: fragments * p.k.bytes() as i64, sectors: 0,
                            }, false)?;
        }

        match from {
            RepairFrom::Read => t.commit_lazy(Some(&DiskReservation::new(fs)), CommitFlags::NO_ENOSPC)?,
            RepairFrom::Gc => {
                t.commit(Some(&DiskReservation::new(fs)), CommitFlags::NO_ENOSPC)?;

                for k in front.iter().chain(&cut) {
                    gc_mark(t, Btree::extents, 0, BkeySC::from(k))?;
                }
                return Err(t.restart(Errcode::transaction_restart_commit));
            }
            RepairFrom::Trigger => {}
        }
    }

    Ok(())
}

/// The indirect extent @p points to, at @offset_into_extent into @p - which
/// becomes the offset into what's found - @p repaired as @repair allows.
pub fn lookup_indirect_extent<'a, 'k>(
    t:                  &'a TransAttempt<'_>,
    iter:               &'k mut BtreeIter<'a>,
    offset_into_extent: &mut i64,
    p:                  BkeySC<'_, ReflinkP>,
    repair:             Option<RepairFrom>,
    iter_flags:         BtreeIterFlags,
) -> Result<BkeySC<'k>, BchError> {
    let refd = p.refd();
    let reflink_offset = p.v().idx().wrapping_add_signed(*offset_into_extent);

    assert!(refd.contains(&reflink_offset),
            "offset {} into the reflink_p, outside its references {refd:?}", *offset_into_extent);

    *iter = BtreeIter::new(t, Btree::reflink, pos(0, reflink_offset), iter_flags);
    let k = iter.peek_slot(t)?.expect("peek_slot() returns a key");

    if let Some(from) = repair {
        if unlikely(!k.is::<Indirect>()) {
            let missing_end = k.k.p.offset.min(refd.end);
            assert!(reflink_offset != missing_end);

            indirect_extent_missing_error(t, p, reflink_offset..missing_end, from)?;
        } else if unlikely(p.v().error()) {
            indirect_extent_not_missing(t, p, from)?;
        }
    }

    *offset_into_extent = reflink_offset.wrapping_sub(k.k.start_offset()) as i64;
    Ok(k)
}

// ── reflink pointer trigger ──────────────────────────────────────────────

/// The indirect extent of @p's range at @idx: its refcount taken, or dropped,
/// and on insert, @p's pads widened to cover it. @idx moves to its end.
fn trans_trigger_reflink_p_segment(
    t:     &TransAttempt<'_>,
    p:     &mut BkeyI<ReflinkP>,
    idx:   &mut u64,
    flags: UpdateTriggerFlags,
) -> Result<(), BchError> {
    let fs = t.fs();
    let overwrite = flags.contains(UpdateTriggerFlags::OVERWRITE);
    let mut offset_into_extent = idx.wrapping_sub(p.v.idx()) as i64;
    let mut iter = BtreeIter::uninit(t.trans());
    let k = lookup_indirect_extent(t, &mut iter, &mut offset_into_extent, BkeySC::from(&*p),
                                   (!overwrite).then_some(RepairFrom::Trigger), BtreeIterFlags::INTENT)?;
    *idx = k.k.p.offset;

    let Some(k) = k.arm::<Indirect>() else {
        return if overwrite || flags.contains(UpdateTriggerFlags::INSERT_NOFAIL) {
            Ok(())
        } else {
            fs.throw(Errcode::missing_indirect_extent)
        };
    };
    let refcount = k.refcount();

    if refcount.get() == 0 && overwrite {
        fsck_err_flags!(t, POS_MIN, FsckFlags::CAN_IGNORE, reflink_refcount_underflow,
                        "indirect extent refcount underflow while marking\n{}\n{}",
                        p.to_text(fs), k.to_text(fs))?;
        return Ok(());
    }

    let mut new = t.bkey_make_mut_noupdate(k)?;

    if flags.contains(UpdateTriggerFlags::INSERT) {
        let front_pad = p.v.idx().saturating_sub(new.k().start_offset())
            .max(p.v.front_pad.get().into());
        let back_pad  = new.k().p.offset.saturating_sub(BkeySC::from(&*p).live().end)
            .max(p.v.back_pad.get().into());

        assert!(front_pad.max(back_pad) <= u32::MAX.into(), "reflink_p pads {front_pad}, {back_pad} past u32");
        p.v.front_pad = (front_pad as u32).into();
        p.v.back_pad  = (back_pad as u32).into();
    }

    let refcount = new.as_s().refcount_mut();
    *refcount = if overwrite { refcount.get() - 1 } else { refcount.get() + 1 }.into();

    iter.set_pos_to_extent_start();
    t.update(&iter, new, UpdateTriggerFlags::empty())
}

/// @p's references, taken or dropped - transactionally, a segment at a time,
/// and for gc, counted in its table.
fn trigger_reflink_p_key(t: &TransAttempt<'_>, p: &mut BkeyI<ReflinkP>, flags: UpdateTriggerFlags)
    -> Result<(), BchError>
{
    let refd = BkeySC::from(&*p).refd();
    let mut idx = refd.start;

    if flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        while idx < refd.end {
            trans_trigger_reflink_p_segment(t, p, &mut idx, flags)?;
        }
    }

    if flags.contains(UpdateTriggerFlags::GC) {
        gc_idx(t, BkeySC::from(&*p), idx..refd.end, flags, false)?;
    }
    Ok(())
}

fn set_pads(k: &mut BkeyS<'_>, front_pad: Le32, back_pad: Le32) {
    let mut p = k.as_s().arm::<ReflinkP>().expect("a reflink_p");
    let v = p.v_mut();
    v.front_pad = front_pad;
    v.back_pad  = back_pad;
}

/*
 * Each key is walked as a copy. Inserting, the segments widen its pads as they
 * go, and check offsets against them - C writes them into @op.new itself, cast
 * from the const key it walks - and the pads the walk ends with are written
 * back to @op.new.
 */
fn trigger_reflink_p(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::INSERT) {
        set_pads(&mut op.new.as_s(), 0.into(), 0.into());
    }

    let mut new_pads = None;
    op.run_overwrite_then_insert(|k, flags| {
        let mut p = BkeyI::<ReflinkP>::from_key(k).expect("a reflink_p");

        trigger_reflink_p_key(t, &mut p, flags)?;
        if flags.contains(UpdateTriggerFlags::INSERT) {
            new_pads = Some((p.v.front_pad, p.v.back_pad));
        }
        Ok(())
    })?;

    if let Some((front_pad, back_pad)) = new_pads {
        set_pads(&mut op.new.as_s(), front_pad, back_pad);
    }
    Ok(())
}

// ── indirect extent trigger ──────────────────────────────────────────────

/// An indirect extent whose refcount reaches zero is deleted, not inserted.
fn check_indirect_extent_deleting(op: &mut TriggerOp<'_, '_>) {
    if op.flags.contains(UpdateTriggerFlags::INSERT) &&
       BkeySC::from(&op.new).arm::<Indirect>().expect("an indirect extent").refcount().get() == 0 {
        let k = op.new.k_mut();
        k.set_key_type(BkeyType::deleted);
        k.size  = 0;
        k.set_val_bytes(0);
        op.flags -= UpdateTriggerFlags::INSERT;
    }
}

// ── create ───────────────────────────────────────────────────────────────

/// Make @orig indirect, and update it: its data moves to a new indirect
/// extent in the reflink btree, and @orig becomes a reflink_p to it, in its
/// buffer - which has to have room for one. The reflink_p is returned.
pub fn make_extent_indirect<'a, 't>(
    t:                               &'a TransAttempt<'t>,
    extent_iter:                     &BtreeIter<'a>,
    mut orig:                        TransBkey<'a, 't>,
    reflink_p_may_update_opts_field: bool,
) -> Result<BkeyI<ReflinkP>, BchError> {
    let fs = t.fs();

    if orig.is::<crate::data::extents_format::InlineData>() {
        fs.check_set_feature(SbFeature::reflink_inline_data);
    }

    /*
     * A non-degraded extent carries no ExtentReconcile entry - for a
     * data extent that's fine, reconcile re-derives the io options from the
     * inode each pass. But once it's indirect there's no inode to derive
     * from, so snapshot the inode's options onto the reflink_v now;
     * otherwise reconcile would reconcile it against the filesystem
     * defaults instead. (If the source extent already carries the entry,
     * or the inode's options match the defaults, this is a no-op.)
     */
    let opts = crate::posix::inode_opts::get_io_opts(t, None, BkeySC::from(&orig))?;

    let mut reflink_iter = BtreeIter::new(t, Btree::reflink, POS_MAX, BtreeIterFlags::INTENT);
    reflink_iter.peek_prev(t)?;

    /*
     * XXX: we're assuming that 56 bits will be enough for the life of the
     * filesystem: we need to implement wraparound, with a cursor in the
     * logged ops btree:
     */
    if bkey_ge(reflink_iter.pos(), pos(0, ReflinkPIdxFlags::IDX_MAX - orig.k().size as u64)) {
        return fs.throw(Errcode::ENOSPC_reflink_idx_max);
    }

    let src = BkeySC::from(&orig);
    let at  = reflink_iter.pos();
    let mut r_v = match InlineDataRef::of(src) {
        Some(InlineDataRef { csum: Some(&csum), data }) =>
            TransBkey::new_in(BkeyI::new(at, IndirectInlineDataV2::new(csum, data.iter().copied())), t.allocator())?,
        Some(d) =>
            TransBkey::new_in(BkeyI::new(at, IndirectInlineData::new(d.data.iter().copied())), t.allocator())?,
        None => {
            let ptrs = src.arm::<PtrsMut>().expect("made indirect, a key with pointers or inline data");
            TransBkey::new_in(BkeyI::new(at, ReflinkV::with_entries(CopyOf(ptrs.list()))), t.allocator())?
        }
    };

    let k = r_v.k_mut();
    k.resize(orig.k().size);
    k.bversion = orig.k().bversion;

    r_v.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other, 0)?;

    let r_v_start = r_v.k().start_offset();
    t.update(&reflink_iter, r_v, UpdateTriggerFlags::empty())?;

    /* orig, rewritten as the reflink_p */
    let mut r_p = BkeyI::<ReflinkP>::new_at(orig.k());
    r_p.v.set_idx(r_v_start);

    if reflink_p_may_update_opts_field {
        r_p.v.set_may_update_options(true);
    }
    orig.set(&r_p)?;
    t.update(extent_iter, orig, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    Ok(r_p)
}

// ── remap ────────────────────────────────────────────────────────────────

/// Point @dst_inum's range at @src_inum's data, as remap_file_range: each
/// source extent made indirect, if it isn't already, and a reflink_p to it put
/// in the destination - and what the source has no data for, punched there.
/// How much was remapped - or, if none was, the error.
#[allow(clippy::too_many_arguments)]
pub fn remap_range(
    fs:                          &Fs,
    dst_inum:                    SubvolInum,
    dst_offset:                  u64,
    src_inum:                    SubvolInum,
    src_offset:                  u64,
    remap_sectors:               u64,
    mut new_i_size:              u64,
    i_sectors_delta:             &mut i64,
    may_change_src_io_path_opts: bool,
) -> Result<u64, BchError> {
    let dst_start = pos(dst_inum.inum, dst_offset);
    let src_start = pos(src_inum.inum, src_offset);
    let dst_end   = pos(dst_inum.inum, dst_offset + remap_sectors);
    let src_end   = pos(src_inum.inum, src_offset + remap_sectors);
    let reflink_p_may_update_opts_field = fs.request_incompat_feature(
        MetadataVersion::reflink_p_may_update_opts).is_ok();

    let Some(_write_ref) = fs.writes.tryget() else {
        return fs.throw(Errcode::erofs_no_writes_remap_range);
    };

    fs.check_set_feature(SbFeature::reflink);

    let trans = crate::btree_trans!(fs);
    let mut src_iter = BtreeIter::new(&trans, Btree::extents, src_start, BtreeIterFlags::INTENT);
    let mut dst_iter = BtreeIter::new(&trans, Btree::extents, dst_start, BtreeIterFlags::INTENT);
    let mut ret = Ok(());

    while ret.is_ok() && bkey_lt(dst_iter.pos(), dst_end) {
        ret = trans.lockrestart_do(|t| -> Result<(), BchError> {
            if fatal_signal_pending() {
                return fs.throw(Errcode::EINTR_remap_range_fatal_signal);
            }

            src_iter.set_snapshot(subvolume::lookup_live(t, src_inum.subvol)?.snapshot());
            dst_iter.set_snapshot(subvolume::lookup_live(t, dst_inum.subvol)?.snapshot());

            if dst_inum.inum < src_inum.inum {
                /* Avoid some lock cycle transaction restarts */
                dst_iter.traverse(t)?;
            }

            let dst_done = dst_iter.pos().offset - dst_start.offset;
            let src_want = pos(src_start.inode, src_start.offset + dst_done);
            src_iter.set_pos(src_want);

            /*
             * The next source extent with data, as a copy: with room to be
             * made a reflink_p in place, and not borrowing src_iter, which
             * moves before we're done with it.
             */
            let src = src_iter.find_max_norestart(t, src_end, |_, k| {
                Ok(!k.extent_is_unwritten(fs) && k.is::<Data>())
            })?
            .map(|k| t.bkey_reassemble_room(k, size_of::<BkeyI<ReflinkP>>()))
            .transpose()?;
            if src.is_none() && bkey_ge(src_iter.pos(), src_end) {
                src_iter.set_pos(src_end);
            }

            if bkey_lt(src_want, src_iter.pos()) {
                let end = dst_end.offset.min(dst_iter.pos().offset + src_iter.pos().offset - src_want.offset);
                return fpunch_one(t, &mut dst_iter, dst_inum, end, Some(&mut *i_sectors_delta)).map(|_| ());
            }

            let src = src.expect("source data: the source iterator didn't move past it");

            let src_p = if !src.is::<ReflinkP>() {
                src_iter.set_pos_to_extent_start();

                make_extent_indirect(t, &src_iter, src, reflink_p_may_update_opts_field)?
            } else {
                BkeyI::from_key(src.as_sc()).expect("a reflink_p")
            };

            let mut v = ReflinkP::default();

            v.set_idx(src_p.v.idx() + (src_want.offset - src_p.k.start_offset()));

            if reflink_p_may_update_opts_field &&
               may_change_src_io_path_opts &&
               src_p.v.may_update_options() {
                v.set_may_update_options(true);
            }

            let mut dst_p = t.alloc_dst(BkeyI::new(dst_iter.pos(), v))?;
            dst_p.k_mut().resize((src_p.k.p.offset - src_want.offset)
                                 .min(dst_end.offset - dst_iter.pos().offset) as u32);

            let res = DiskReservation::new(fs);
            t.extent_update(&mut dst_iter, dst_p, &res, Some(&mut *i_sectors_delta),
                            ExtentUpdateOpts { new_i_size, ..ExtentUpdateOpts::check_enospc() })
        });
    }

    assert!(ret.is_err() || bkey_eq(dst_iter.pos(), dst_end),
            "remap ended at {}, not {}", dst_iter.pos(), dst_end);
    assert!(!bkey_gt(dst_iter.pos(), dst_end), "remap ended at {}, past {}", dst_iter.pos(), dst_end);

    let dst_done = dst_iter.pos().offset - dst_start.offset;
    new_i_size = new_i_size.min(dst_iter.pos().offset << 9);

    let ret2 = trans.lockrestart_do(|t| {
        let mut inode_iter = BtreeIter::uninit(t.trans());
        let mut inode_u = inode::peek_warn(t, &mut inode_iter, dst_inum, BtreeIterFlags::INTENT,
                                           Some(c"remap_range"))?;

        if inode_u.bi_size < new_i_size {
            inode_u.bi_size = new_i_size;
            inode::write(t, &mut inode_iter, &mut inode_u)?;
            t.commit(None, CommitFlags::NO_ENOSPC)?;
        }
        Ok(())
    });

    match dst_done {
        0 => ret.and(ret2).map(|()| 0),
        n => Ok(n),
    }
}
