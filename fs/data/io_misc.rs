// SPDX-License-Identifier: GPL-2.0

//! fallocate, fpunch, truncate, finsert/fcollapse: data/io_misc.c.
//!
//! fallocate overwrites a range with zeroes a piece at a time: a reservation,
//! the space reserved - or on a nocow inode, an unwritten extent, the space
//! allocated now - as much as one reservation and one allocation give.
//!
//! fpunch deletes a range of an inode's extents in a loop of its own, a commit
//! each.
//!
//! truncate and finsert/fcollapse are logged ops (posix/logged_ops.rs): the op
//! key goes in first, each step commits with the op advanced to it, and
//! recovery resumes an op a crash interrupted. Logged ops aren't atomic w.r.t.
//! snapshot creation - creating a snapshot while one is in progress, then
//! crashing, resumes it in only one of the snapshots - so both run under
//! snapshots.create_lock, for read.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_lt, pos, spos, BkeyI, BkeySC, BkeyOps};
use crate::util::{vstructs::Unvalidated, max_of, Printbuf};
use crate::alloc::capacity::DiskReservation;
use crate::alloc::foreground::{AllocWait, OpenBuckets, Watermark};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans,
                         CommitFlags, CommitOpts, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::alloc::capacity::ReservationFlags;
use crate::alloc::disk_groups::Target;
use crate::alloc::write_point::WritePointSpecifier;
use crate::data::extent_update::ExtentUpdateOpts;
use crate::data::extents_format::{Extent, Reservation};
use crate::data::reflink_format::ReflinkP;
use crate::data::write::WriteFlags;
use crate::init::dev::DevsList;
use crate::opts::IoOpts;
use crate::posix::{logged_ops_format::{LoggedOpFinsert, LoggedOpTruncate}, inode, logged_ops};
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::data::{extents::Extents, ptrs::PtrsMut};
use crate::data::reflink;
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::os::kernel::{MAX_FILE_SIZE, WRITE};
use crate::{message, ratelimit};
use crate::format::{Bpos, Btree, MetadataVersion, SbFeature, Deleted};

// ── fallocate ────────────────────────────────────────────────────────────

/// From @iter's position, zeroes over up to @sectors - of one key, the slot
/// there cut to @sectors - as a reservation, or unwritten extents of space
/// allocated now; @i_sectors_delta has what it added, @iter's past it after.
/// Space short of a block per replica is ENOSPC. Unwritten extents can't go on
/// a zoned device, so where they'd wait for space that only a zoned device
/// has, it's a reservation.
pub fn extent_fallocate<'t>(t: &TransAttempt<'t>, inum: SubvolInum, iter: &mut BtreeIter<'t>,
                            sectors: u64, opts: &IoOpts, i_sectors_delta: &mut i64,
                            write_point: WritePointSpecifier) -> Result<(), BchError> {
    let fs = t.fs();
    let unwritten = opts.nocow &&
        fs.version() >= MetadataVersion::unwritten_extents &&
        !fs.target_has_sequential_zones(opts.foreground_target.into());

    // the slot, trimmed whatever @iter's flags
    let (mut sectors, nr_overwritable) = {
        let mut slot = iter.copy();
        slot.set_flags(BtreeIterFlags::TRIM);
        let end = pos(iter.pos().inode, iter.pos().offset + sectors);
        let k = slot.peek_slot_max(t, end)?.expect("a slot");
        (u64::from(k.k.size), k.durability_safe(fs).nr_overwritable)
    };

    // Reserved before the allocator runs. PARTIAL takes whatever's left, which
    // on a full filesystem may be less than a block per replica: the key is
    // cut to what's reserved, rounded down to a block.
    let new_replicas = u32::from(opts.data_replicas).saturating_sub(nr_overwritable.into());
    let res = DiskReservation::new(fs);
    let _ = res.add(sectors, new_replicas, ReservationFlags::partial);
    if res.sectors() == 0 && new_replicas != 0 {
        return Err(fs.err(Errcode::ENOSPC_disk_reservation));
    }
    // write_degraded may have reserved fewer copies than asked for
    let shortfall = new_replicas - res.nr_replicas.get();
    let nr_replicas = u32::from(opts.data_replicas) - shortfall;
    if new_replicas != 0 {
        sectors = (res.sectors() / u64::from(res.nr_replicas.get())) >> fs.block_bits() << fs.block_bits();
        if sectors == 0 {
            return Err(fs.err(Errcode::ENOSPC_disk_reservation));
        }
    }

    let mut obs = OpenBuckets::default();
    let mut sectors_allocated = 0;

    let ret = (|| {
        let devs_have = DevsList::default();
        let wp = match unwritten {
            false => None,
            true => {
                let mut req = t.alloc_request(opts.foreground_target, false, Some(&devs_have),
                                              nr_replicas, nr_replicas, Watermark::normal,
                                              WriteFlags::no_zoned_devs, AllocWait::Sync(None))?;
                match t.alloc_sectors(&mut req, write_point) {
                    Ok(wp) => Some(wp),
                    Err(e) if e.matches(Errcode::operation_blocked) &&
                              fs.target_has_sequential_zones(Target::Null) => None,
                    Err(e) if e.matches(Errcode::operation_blocked) => {
                        t.wait_on_allocator(&mut req, e)?;
                        return Err(t.restart(Errcode::transaction_restart_nested));
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        let Some(wp) = wp else {
            let v = Reservation { nr_replicas: nr_replicas as u8, ..Default::default() };
            let mut r = t.bkey_reassemble(BkeySC::<Reservation>::from(&BkeyI { v, ..BkeyI::at(iter.pos()) }))?;
            r.k_mut().resize(sectors as u32);
            return t.extent_update(iter, r, &res, Some(&mut *i_sectors_delta), ExtentUpdateOpts::check_enospc());
        };
        let (ptrs, got) = wp.unwritten_ptrs(sectors as u32, &mut obs);
        let mut e = TransBkey::new_in(BkeyI::new(iter.pos(), Extent::new(ptrs.iter().map(Into::into))), t.allocator())?;
        e.k_mut().resize(got);
        sectors_allocated = got.into();
        t.extent_update(iter, e, &res, Some(&mut *i_sectors_delta), ExtentUpdateOpts::check_enospc())
    })();

    match &ret {
        Ok(()) if sectors_allocated != 0 => fs.io_clock[WRITE].increment(sectors_allocated),
        Err(e) if !e.is_restart() => {
            let mut buf = Printbuf::new();
            let pos = iter.pos();
            let _ = t.trans().lockrestart_do(|t| {
                crate::init::error::inum_offset_err_msg(t, &mut buf, inum.subvol, pos)
            });
            write!(buf, "fallocate error: {e}");
            ratelimit!(fs.log()).err(message!("{}", buf.as_str()));
        }
        _ => {}
    }
    obs.into_iter().for_each(|i| i.put(fs));
    ret
}

// ── fpunch ───────────────────────────────────────────────────────────────

/// For fsck: delete the extents from @start to @end in @start's snapshot, in a
/// commit loop of its own. Called through TransAttempt::close(), which does
/// the bookends: commits what the caller queued first
/// - an fsck_err()'s log of the repair, which the repair won't re-trigger to
/// queue again once the extents are gone - and returns
/// transaction_restart_nested after.
pub fn fpunch_snapshot(trans: &BtreeTrans<'_>, start: Bpos, end: Bpos) -> Result<(), BchError> {
    let fs = trans.fs();
    let res = DiskReservation::new(fs);
    let mut iter = BtreeIter::new(trans, Btree::extents, start, BtreeIterFlags::TRIM);

    iter.for_each_max_commit(trans, end, BtreeIterFlags::empty(), Some(&res), CommitFlags::NO_ENOSPC,
                             |t, iter, _| {
        let mut delete = t.bkey_reassemble(BkeySC::<Deleted>::from(&BkeyI::at(iter.pos())))?;

        /* create the biggest key we can */
        let max_sectors = max_of(&delete.k().size) & (!0 << fs.block_bits());
        delete.k_mut().resize(max_sectors);
        let mut delete = delete.arm::<Extents>().expect("sized just above")
            .cut_back(end).expect("peek_max() of an extents btree stops at end: iter.pos() < end");

        t.extent_trim_atomic(iter, &mut delete)?;
        t.update(iter, delete, UpdateTriggerFlags::empty())
    })
}

/// The next of @inum's extents from @iter's position to @end deleted and
/// committed, in @t, @iter moved past it - or with none left, @iter moved to
/// @end, and true.
pub fn fpunch_one<'t>(
    t:               &TransAttempt<'t>,
    iter:            &mut BtreeIter<'t>,
    inum:            SubvolInum,
    end:             u64,
    i_sectors_delta: Option<&mut i64>,
) -> Result<bool, BchError> {
    let end_pos = pos(inum.inum, end);
    let res = DiskReservation::new(t.fs());

    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    iter.set_snapshot(snapshot);

    // Trimmed through a copy, @iter's flags being the caller's; @iter is
    // moved where the peek would have left it - at the extent, or with
    // none left at @end, which reflink's remap loops on
    let next = {
        let mut window = iter.copy();
        window.set_flags(BtreeIterFlags::TRIM);
        let k = window.peek_max(t, end_pos)?;
        k.map(|k| k.k.size).map(|sectors| (window.pos(), sectors))
    };
    let Some((start, sectors)) = next else {
        iter.set_pos(end_pos);
        return Ok(true);
    };
    iter.set_pos(start);

    let mut delete = t.bkey_reassemble(BkeySC::<Deleted>::from(&BkeyI::at(start)))?;
    delete.k_mut().resize(sectors);

    t.extent_update(iter, delete, &res, i_sectors_delta, ExtentUpdateOpts::nofail())?;
    Ok(false)
}

/// Delete @inum's extents from @iter's position to @end, a commit each.
pub fn fpunch_at<'t>(
    trans:               &'t BtreeTrans<'t>,
    iter:                &mut BtreeIter<'t>,
    inum:                SubvolInum,
    end:                 u64,
    mut i_sectors_delta: Option<&mut i64>,
) -> Result<(), BchError> {
    while !trans.lockrestart_do(|t| fpunch_one(t, iter, inum, end, i_sectors_delta.as_deref_mut()))? {}
    Ok(())
}

/// Delete @inum's extents from @start to @end.
pub fn fpunch(fs: &Fs, inum: SubvolInum, start: u64, end: u64, i_sectors_delta: &mut i64)
    -> Result<(), BchError>
{
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::extents, pos(inum.inum, start), BtreeIterFlags::INTENT);

    fpunch_at(&trans, &mut iter, inum, end, Some(i_sectors_delta))
}

// ── truncate ─────────────────────────────────────────────────────────────

impl BkeyOps for LoggedOpTruncate {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, LoggedOpTruncate<Unvalidated>>) {
        let op = k.v();

        write!(out, "subvol={}", op.subvol.get());
        write!(out, " inum={}", op.inum.get());
        write!(out, " new_i_size={}", op.new_i_size.get());
    }
}

fn truncate_set_isize(t: &TransAttempt<'_>, inum: SubvolInum, new_i_size: u64, warn: bool)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::uninit(t.trans());
    let mut inode_u = inode::peek_warn(t, &mut iter, inum, BtreeIterFlags::INTENT,
                                       warn.then_some(c"truncate_set_isize"))?;

    inode_u.bi_size = new_i_size;
    inode::write(t, &mut iter, &mut inode_u)
}

/// Errors are reported when there's @i_sectors_delta: not on resume.
fn __resume_truncate(
    trans:           &BtreeTrans<'_>,
    op:              &BkeyI<LoggedOpTruncate>,
    i_sectors_delta: Option<&mut i64>,
) -> Result<(), BchError> {
    let fs = trans.fs();
    let inum = SubvolInum { subvol: op.v.subvol.get(), inum: op.v.inum.get() };
    let new_i_size = op.v.new_i_size.get();
    let warn_errors = i_sectors_delta.is_some();

    let ret = (|| {
        trans.commit_do(None, CommitFlags::NO_ENOSPC,
                        |t| truncate_set_isize(t, inum, new_i_size, warn_errors))?;

        // An i_size within a block of U64_MAX has nothing past its block
        let from = new_i_size.checked_next_multiple_of(fs.block_bytes()).unwrap_or(u64::MAX) >> 9;
        let mut fpunch_iter = BtreeIter::new(trans, Btree::extents, pos(inum.inum, from),
                                             BtreeIterFlags::INTENT);

        fpunch_at(trans, &mut fpunch_iter, inum, u64::MAX, i_sectors_delta)
    })();

    if warn_errors {
        fs.log().err_fn(ret)
    } else {
        ret
    }
}

/// For recovery's logged ops table.
pub fn resume_truncate(trans: &TransGuard<'_>, op_k: &mut BkeyI) -> Result<(), BchError> {
    __resume_truncate(trans, op_k.arm::<LoggedOpTruncate>().expect("a truncate op"), None)
}

/// Set @inum's i_size to @new_i_size and delete its extents past that block.
pub fn truncate(fs: &Fs, inum: SubvolInum, new_i_size: u64, i_sectors_delta: &mut i64)
    -> Result<(), BchError>
{
    let mut op = BkeyI::<LoggedOpTruncate>::blank();
    op.v.subvol     = (inum.subvol).into();
    op.v.inum       = inum.inum.into();
    op.v.new_i_size = new_i_size.into();

    let _create_lock = fs.snapshots.create_lock.read();
    let trans = crate::btree_trans!(fs);

    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| logged_ops::start(t, op.as_mut()))?;
    let ret = __resume_truncate(&trans, &op, Some(i_sectors_delta));
    logged_ops::finish(&trans, op.as_ref(), ret, CommitOpts::new())
}

// ── finsert/fcollapse ────────────────────────────────────────────────────

impl BkeyOps for LoggedOpFinsert {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, LoggedOpFinsert<Unvalidated>>) {
        let op = k.v();

        write!(out, "subvol={}", op.subvol.get());
        write!(out, " inum={}", op.inum.get());
        write!(out, " dst_offset={}", op.dst_offset.get() as i64);
        write!(out, " src_offset={}", op.src_offset.get());
    }
}

fn adjust_i_size(t: &TransAttempt<'_>, inum: SubvolInum, offset: u64, len: i64, warn: bool)
    -> Result<(), BchError>
{
    let offset = offset << 9;
    let len    = len << 9;

    let mut iter = BtreeIter::uninit(t.trans());
    let mut inode_u = inode::peek_warn(t, &mut iter, inum, BtreeIterFlags::INTENT,
                                       warn.then_some(c"adjust_i_size"))?;

    if len > 0 {
        if MAX_FILE_SIZE.wrapping_sub(inode_u.bi_size) < len as u64 {
            return t.fs().throw(Errcode::EFBIG_adjust_i_size);
        }

        if offset >= inode_u.bi_size {
            return t.fs().throw(Errcode::EINVAL_finsert_offset_past_eof);
        }
    }

    inode_u.bi_size = inode_u.bi_size.wrapping_add_signed(len);
    let now = t.fs().current_time();
    inode_u.bi_mtime = now;
    inode_u.bi_ctime = now;

    inode::write(t, &mut iter, &mut inode_u)
}

/*
 * The shift reached @k, an extent with data, in an ancestor snapshot, where it
 * stays - the ancestor and its other descendants still see it - so moving it
 * here is sharing it. Returns the key to move.
 *
 * Data is shared by reflink, as remap does: the ancestor's extent becomes
 * indirect in place, in its own snapshot, and what moves is the reflink_p.
 * Copying the extent's pointers instead would leave two keys at different
 * offsets in the same space with no reflink_v between them: backpointers
 * collide, the space is counted twice, and a move of one leaves the other
 * pointing at freed space.
 */
fn finsert_take_ancestor_extent<'a, 't>(t: &'a TransAttempt<'t>, k: BkeySC<'_>)
    -> Result<TransBkey<'a, 't>, BchError>
{
    let fs = t.fs();

    /*
     * As remap; asked for only here, as it may set the superblock's
     * incompat version:
     */
    fs.check_set_feature(SbFeature::reflink);
    let reflink_p_may_update_opts = fs.request_incompat_feature(
        MetadataVersion::reflink_p_may_update_opts).is_ok();

    let mut src_iter = BtreeIter::new(t, Btree::extents, k.k.p.into(),
                                      BtreeIterFlags::INTENT |
                                      BtreeIterFlags::ALL_SNAPSHOTS |
                                      BtreeIterFlags::NOT_EXTENTS);
    src_iter.traverse(t)?;

    /* Made a reflink_p in place: a one pointer extent's value is smaller */
    let orig = t.bkey_reassemble_room(k, k.k.u64s as usize * size_of::<u64>() + size_of::<ReflinkP>())?;

    /* the ancestor's reflink_p, queued as its update */
    let r_p = reflink::make_extent_indirect(t, &src_iter, orig, reflink_p_may_update_opts)?;
    t.bkey_make_mut_noupdate(BkeySC::<ReflinkP>::from(&r_p).untyped())
}

/*
 * The shift reached @k, an unwritten extent, in an ancestor snapshot. Its
 * space is the ancestor's, and stays - a snapshot doesn't change under an op
 * in a descendant - and there's no data to share. What moves is what
 * fallocate promised: space reserved, reading as zeroes. A reservation, which
 * the caller takes disk space for.
 */
fn finsert_ancestor_unwritten<'a, 't>(t: &'a TransAttempt<'t>, k: BkeySC<'_>)
    -> Result<TransBkey<'a, 't>, BchError>
{
    let nr_replicas = k.durability_safe(t.fs()).total;
    let v = Reservation { nr_replicas, ..Default::default() };
    let mut r = t.bkey_reassemble(BkeySC::<Reservation>::from(&BkeyI { v, ..BkeyI::at(k.k.p.into()) }))?;
    r.k_mut().size = k.k.size;
    Ok(r.into())
}

/// Errors are reported when there's @i_sectors_delta: not on resume.
fn __resume_finsert(
    trans:               &BtreeTrans<'_>,
    op:                  &mut BkeyI<LoggedOpFinsert>,
    mut i_sectors_delta: Option<&mut i64>,
) -> Result<(), BchError> {
    use crate::posix::logged_ops_format::LoggedOpFinsertState as S;

    let fs = trans.fs();
    let inum = SubvolInum { subvol: op.v.subvol.get(), inum: op.v.inum.get() };
    let dst_offset = op.v.dst_offset.get();
    let src_offset = op.v.src_offset.get();
    let shift = dst_offset.wrapping_sub(src_offset) as i64;
    let len = shift.unsigned_abs();
    let mut shift_pos = op.v.pos.get();
    let insert = shift > 0;
    let warn_errors = i_sectors_delta.is_some();
    let src_pos = pos(inum.inum, src_offset);

    /*
     * check for missing subvolume before fpunch, as in resume we don't want
     * it to be a fatal error
     */
    trans.lockrestart_do(|t| if warn_errors { subvolume::lookup(t, inum.subvol) } else { subvolume::find(t, inum.subvol) })?;

    let ret = (|| {
        let mut iter = BtreeIter::new(trans, Btree::extents, pos(inum.inum, 0), BtreeIterFlags::INTENT);
        let state = op.v.state.get();
        if !matches!(state, S::LOGGED_OP_FINSERT_start | S::LOGGED_OP_FINSERT_shift_extents) {
            return Ok(());
        }

        if state == S::LOGGED_OP_FINSERT_start {
            op.v.state = S::LOGGED_OP_FINSERT_shift_extents.into();

            if insert {
                trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
                    adjust_i_size(t, inum, src_offset, len as i64, warn_errors)?;
                    logged_ops::update(t, op.as_ref())
                })?;
            } else {
                iter.set_pos(pos(inum.inum, src_offset));

                fpunch_at(trans, &mut iter, inum, src_offset.wrapping_add(len), i_sectors_delta.as_deref_mut())?;

                // Unchecked, as in C: the shift below runs either way
                let _ = trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| logged_ops::update(t, op.as_ref()));
            }
        }

        loop {
            let done = trans.lockrestart_do(|t| -> Result<bool, BchError> {
                let disk_res = DiskReservation::new(fs);
                let snapshot = if warn_errors { subvolume::lookup(t, inum.subvol) } else { subvolume::find(t, inum.subvol) }?.snapshot();

                iter.set_snapshot(snapshot);
                iter.set_pos(spos(inum.inum, shift_pos, snapshot));

                let k = if insert {
                    iter.peek_prev_min(t, pos(inum.inum, 0))?
                } else {
                    iter.peek_max(t, pos(inum.inum, u64::MAX))?
                };

                let Some(k) = k.filter(|k| k.k.p.inode == inum.inum && bkey_lt(src_pos, k.k.p)) else {
                    return Ok(true);
                };

                let from_ancestor = snapshot != k.k.p.snapshot;
                let ancestor_unwritten = from_ancestor && k.extent_is_unwritten(fs);
                let shared_data = from_ancestor && !ancestor_unwritten && k.is::<PtrsMut>();
                let k_start = k.k.start_pos();
                let k_snapshot = k.k.p.snapshot;

                let mut copy = if shared_data {
                    finsert_take_ancestor_extent(t, k)?
                } else if ancestor_unwritten {
                    finsert_ancestor_unwritten(t, k)?
                } else {
                    t.bkey_make_mut_noupdate(k)?
                };

                let nr_replicas = BkeySC::from(&copy).durability_safe(fs).total as u32;

                /*
                 * Only one of these fires: either the key lives in an ancestor
                 * snapshot and we're adding a reference to it here - a
                 * reservation, the ancestor's unwritten extent's included;
                 * shared data is a reflink_p now, adding no space - or it's
                 * already ours and only a split adds anything.
                 */
                if from_ancestor && !shared_data {
                    disk_res.add(copy.k().size as u64, nr_replicas, ReservationFlags::empty())?;
                }

                if bkey_lt(k_start, src_pos) {
                    copy.reborrow().arm::<Extents>().and_then(|e| e.cut_front(fs, src_pos))
                        .expect("it starts before src_pos and ends after");

                    /* Splitting compressed extent? */
                    if snapshot == k_snapshot {
                        let _ = disk_res.add(copy.k().size as u64, nr_replicas,
                                             ReservationFlags::nofail);
                    }
                }

                let at = Bpos::from(copy.k().p).with_snapshot(snapshot);
                let mut delete = t.bkey_reassemble(BkeySC::<Deleted>::from(&BkeyI::at(at)))?;
                delete.k_mut().size = copy.k().size;

                let p = &mut copy.k_mut().p;
                p.offset = p.offset.wrapping_add_signed(shift);
                p.snapshot = snapshot;

                op.v.pos = if insert { delete.k().start_offset() } else { delete.k().p.offset }.into();

                t.insert(Btree::extents, delete, UpdateTriggerFlags::empty())?;
                t.insert(Btree::extents, copy, UpdateTriggerFlags::empty())?;
                logged_ops::update(t, op.as_ref())?;
                t.commit(Some(&disk_res), CommitFlags::NO_ENOSPC)?;
                Ok(false)
            })?;
            if done {
                break;
            }
            shift_pos = op.v.pos.get();
        }

        op.v.state = S::LOGGED_OP_FINSERT_finish.into();

        /*
         * A collapse's i_size comes down last; an insert's went up first, but
         * we need an inode update for its journal seq, for fsync:
         */
        let (offset, len) = if insert { (0, 0) } else { (src_offset, shift) };
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            adjust_i_size(t, inum, offset, len, warn_errors)?;
            logged_ops::update(t, op.as_ref())
        })
    })();

    if warn_errors {
        fs.log().err_fn(ret)
    } else {
        ret
    }
}

/// For recovery's logged ops table.
pub fn resume_finsert(trans: &TransGuard<'_>, op_k: &mut BkeyI) -> Result<(), BchError> {
    __resume_finsert(trans, op_k.arm::<LoggedOpFinsert>().expect("a finsert op"), None)
}

/// Insert @len sectors of hole into @inum at @offset, shifting what's after
/// up - or, not @insert, collapse them out, shifting it down.
pub fn fcollapse_finsert(
    fs:              &Fs,
    inum:            SubvolInum,
    offset:          u64,
    len:             u64,
    insert:          bool,
    i_sectors_delta: &mut i64,
) -> Result<(), BchError> {
    let shift = if insert { len as i64 } else { (len as i64).wrapping_neg() };

    let mut op = BkeyI::<LoggedOpFinsert>::blank();
    op.v.subvol     = (inum.subvol).into();
    op.v.inum       = inum.inum.into();
    op.v.dst_offset = offset.wrapping_add_signed(shift).into();
    op.v.src_offset = offset.into();
    op.v.pos        = if insert { u64::MAX } else { offset }.into();

    let _create_lock = fs.snapshots.create_lock.read();
    let trans = crate::btree_trans!(fs);

    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| logged_ops::start(t, op.as_mut()))?;
    let ret = __resume_finsert(&trans, &mut op, Some(i_sectors_delta));
    logged_ops::finish(&trans, op.as_ref(), ret, CommitOpts::new())
}
