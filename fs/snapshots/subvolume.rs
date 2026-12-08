// SPDX-License-Identifier: GPL-2.0

//! Subvolumes: independent directory trees, each with a root inode and a
//! snapshot, the leaf its writes go to.
//!
//! State is live, unlinked or deleted, stored as codewords so check_subvol()
//! can correct a damaged field to the nearest one. set_state() also writes
//! the legacy UNLINKED_OBSOLETE flag; a key with state 0 predates the field,
//! and the flag is its state.
//!
//! unlink() marks a subvolume unlinked, which revokes it: get_snapshot() and
//! get_live(), which operations on it go through, return ESTALE from then on.
//! On commit it queues the delete work, which drops what open files of the
//! subvolume can reach without the btree - revoke_subvolume_inodes() - and
//! calls set_deleted(). A deleted subvolume is a tombstone, for good, so its ID
//! is never reused - what still holds it, a revoked inode or a stale file
//! handle, finds it deleted: get() returns ENOENT for it, __get_snapshot()
//! doesn't. One still unlinked at shutdown is deleted by the next mount's
//! delete_dead_inodes(), through its root inode.
//!
//! subvolume_children has a bit at (fs_path_parent, subvolume) for each nested
//! subvolume, maintained by the trigger.

use core::mem::offset_of;
use crate::alloc::capacity::DiskReserved;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeyI, BkeyOps, BkeySC, BkeyVal, BkeyValidateFrom,
    BkeyWhole, POS_MIN};
use crate::btree::cow_key::CowKey;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts, KeyFn,
    Keys, LoopControl, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::trigger::{Trigger, TriggerOp};
use crate::util::errno::Errno;
use crate::errcode::{BchError, Errcode, Found};
use crate::format::{Bpos, Btree, MetadataVersion, Set};
use crate::fs::{Fs, FsFlag};
use crate::init::error::{count_fsck_err, id, BkeyValidate};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::posix::dev::dev_t;
use crate::posix::inode::{self, InodeUnpacked};
use crate::posix::inode_format::BCACHEFS_ROOT_INO;
use crate::posix::mode::{umode_t, S_IFDIR};
use crate::snapshots::delete::node_set_deleted;
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Snapshot, SnapshotState, SnapshotTree,
    Subvolume, SubvolumeState};
use crate::snapshots::{snapshot, FsSnapshots};
use crate::util::alloc::Vec;
use crate::util::place::Contained;
use crate::util::vstructs::{InPlace, Unvalidated, Validated, Whole};
use crate::util::Printbuf;
use crate::{bkey_fsck_err_on, fs_inconsistent, fsck_err, fsck_err_on, fsck_err_report,
    message, prt, ratelimit};
use cstruct_macros::MaybeZeroable;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, MaybeZeroable)]
pub struct SubvolInum {
    pub subvol: u32,
    pub inum: u64,
}

impl SubvolInum {
    /// The root directory, in the root subvolume.
    pub const ROOT: Self = Self { subvol: BCACHEFS_ROOT_SUBVOL, inum: BCACHEFS_ROOT_INO as u64 };
}

/// Whether subvolume key @k is long enough to have @field.
macro_rules! has_field {
    ($k:expr, $field:ident) => {
        $k.val_bytes().len() >=
            offset_of!(Subvolume, repr.$field) + size_of_val(&Subvolume::default().$field)
    };
}

// ── Lookups ──────────────────────────────────────────────────────────────

/// Report @subvol missing, and schedule check_inodes to recreate it.
#[cold]
fn missing(fs: &Fs, subvol: u32) -> Result<(), BchError> {
    let mut msg = fs.log().msg();
    writeln!(msg, "missing subvolume {subvol}");
    let log = count_fsck_err(fs, id::subvol_missing, &mut msg);
    msg.set_suppressed(!log);

    passes::run_explicit(fs, &mut msg, RecoveryPass::check_inodes,
                         RunRecoveryPassFlags::from_bits_retain(0))
}

/// A tombstone is ENOENT_subvolume_deleted.
pub fn get_key(
    t:                         &TransAttempt<'_, '_>,
    subvol:                    u32,
    inconsistent_if_not_found: bool,
) -> Result<BkeyI<Subvolume>, BchError> {
    let fs = t.fs();

    let mut ret = t.bkey_get_key::<Subvolume>(Btree::subvolumes, pos(0, subvol as u64),
                                                BtreeIterFlags::CACHED);
    if matches!(&ret, Ok(k) if k.v.state_decoded() == Some(SubvolumeState::deleted)) {
        ret = Err(fs.err(Errcode::ENOENT_subvolume_deleted));
    }
    if let Err(e) = &ret {
        if e.matches(Errno::ENOENT) && inconsistent_if_not_found {
            missing(fs, subvol)?;
        }
    }
    ret
}

pub fn get(
    t:                         &TransAttempt<'_, '_>,
    subvol:                    u32,
    inconsistent_if_not_found: bool,
) -> Result<Subvolume, BchError> {
    Ok(get_key(t, subvol, inconsistent_if_not_found)?.v)
}

/// The subvolume whatever its state - a tombstone too; missing reported if
/// @warn.
fn get_any(t: &TransAttempt<'_, '_>, subvol: u32, warn: bool) -> Result<Subvolume, BchError> {
    let ret = t.bkey_get_val::<Subvolume>(Btree::subvolumes, pos(0, subvol as u64), BtreeIterFlags::CACHED);
    if warn && matches!(&ret, Err(e) if e.matches(Errno::ENOENT)) {
        missing(t.fs(), subvol)?;
    }
    ret
}

/// get(), for an operation on it. One being deleted is revoked from its
/// unlink's commit: ESTALE_subvolume_revoked. Its key stays locked for the
/// rest of the attempt, as unlink writes it: what commits in this attempt
/// commits before the unlink, or doesn't.
pub fn get_live(t: &TransAttempt<'_, '_>, subvol: u32, warn: bool) -> Result<Subvolume, BchError> {
    let s = get_any(t, subvol, warn)?;
    if s.state_decoded() != Some(SubvolumeState::live) {
        return Err(t.fs().err(Errcode::ESTALE_subvolume_revoked));
    }
    Ok(s)
}

/// get_snapshot(), whatever the subvolume's state: for fsck, and for what has
/// to see a subvolume being deleted.
pub(crate) fn __get_snapshot(t: &TransAttempt<'_, '_>, subvol: u32, warn: bool) -> Result<u32, BchError> {
    Ok(get_any(t, subvol, warn)?.snapshot())
}

pub fn get_snapshot(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<u32, BchError> {
    Ok(get_live(t, subvol, true)?.snapshot())
}

/// For callers that handle a missing subvolume themselves: not reported.
pub fn get_snapshot_nowarn(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<u32, BchError> {
    Ok(get_live(t, subvol, false)?.snapshot())
}

/// Whether I/O to @inum failed because its subvolume is revoked - logged once
/// per file, not per I/O: a loop device or an NFS client can go on retrying.
pub(crate) fn revoked_io(fs: &Fs, inum: SubvolInum, e: &BchError) -> bool {
    if !e.matches(Errcode::ESTALE_subvolume_revoked) {
        return false;
    }

    #[cfg(kernel)]
    if fs.vfs.inode_cache.with_cached(inum, |inode| {
        inode.ei_flags.swap(crate::vfs::inode::InodeInfoFlag::EI_INODE_REVOKED_REPORTED, true)
    }) == Some(true) {
        return true;
    }

    ratelimit!(fs.log()).info(message!(
        "inode {}:{}: its subvolume is being deleted - its I/O fails with ESTALE",
        inum.subvol, inum.inum));
    true
}

/// Unlinked is the only state in which a subvolume's root may be an unlinked
/// directory.
pub fn is_unlinked(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<bool, BchError> {
    Ok(get(t, subvol, false).found()?.is_some_and(|s| s.state_decoded() == Some(SubvolumeState::unlinked)))
}

/// EROFS if @subvol is read-only or unlinked, else its snapshot.
pub fn is_ro_trans(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<u32, BchError> {
    let s = get(t, subvol, true)?;

    if s.ro() || s.state_decoded() == Some(SubvolumeState::unlinked) {
        return t.fs().throw(Errcode::erofs_subvol_ro);
    }
    Ok(s.snapshot())
}

pub fn is_ro(fs: &Fs, subvol: u32) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    trans.lockrestart_do(|t| is_ro_trans(t, subvol).map(|_| ()))
}

/// ENOTEMPTY_subvol_not_empty if @subvol has subvolumes under it.
pub fn require_no_children(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<(), BchError> {
    let mut iter = BtreeIter::new(t, Btree::subvolume_children, pos(subvol as u64, 0),
                                  BtreeIterFlags::empty());
    match iter.peek(t)? {
        Some(k) if k.k.p.inode == subvol as u64 =>
            Err(t.fs().err(Errcode::ENOTEMPTY_subvol_not_empty)),
        _ => Ok(()),
    }
}

/// Walk @iter to @end at @subvol's snapshot, calling @f on each key - with
/// the iterator, to update at - until it breaks. Each key in an attempt of
/// its own, the snapshot read again for each: a restart retries the key.
pub fn for_each_in_subvolume_max<'t, F, R>(
    trans:  &TransGuard<'t>,
    iter:   &mut BtreeIter<'t>,
    end:    Bpos,
    subvol: u32,
    flags:  BtreeIterFlags,
    f:      F,
) -> Result<R::Break, BchError>
where
    F: KeyFn<'t, R>,
    R: LoopControl,
{
    iter.walk(trans, Keys::InSubvolume(end, flags, subvol), f)
}

/// for_each_in_subvolume_max(), committing @f's updates after each key, as
/// BtreeIter::for_each_max_commit().
#[allow(clippy::too_many_arguments)]
pub fn for_each_in_subvolume_max_commit<'t, F>(
    trans:    &TransGuard<'t>,
    iter:     &mut BtreeIter<'t>,
    end:      Bpos,
    subvol:   u32,
    flags:    BtreeIterFlags,
    disk_res: Option<&DiskReserved>,
    commit:   impl Into<CommitOpts>,
    f:        F,
) -> Result<(), BchError>
where
    F: KeyFn<'t, ()>,
{
    iter.walk_commit(trans, Keys::InSubvolume(end, flags, subvol), Some((disk_res, commit.into())), f)
}

/// for_each_in_subvolume_max(), in one attempt for the walk, not one per key
/// - readdir doesn't need a begin per key. A restart re-reads the snapshot
/// and retries the current key, so @f must not restart after doing
/// something it can't redo. @f may unlock: the next peek relocks. An attempt
/// @f ends with ignore_restarts() is followed by a new one, as a restart's
/// is.
pub fn for_each_in_subvolume_max_in_trans<'t, F, R>(
    trans:  &TransGuard<'t>,
    iter:   &mut BtreeIter<'t>,
    end:    Bpos,
    subvol: u32,
    flags:  BtreeIterFlags,
    f:      F,
) -> Result<R::Break, BchError>
where
    F: KeyFn<'t, R>,
    R: LoopControl,
{
    iter.walk_in_trans(trans, Keys::InSubvolume(end, flags, subvol), f)
}

// ── The state field ──────────────────────────────────────────────────────

/// Zero padded past the fields an older key lacks.
pub fn val<V: ?Sized + BkeyVal<State = Validated>>(k: BkeySC<'_, V>) -> Option<Subvolume> {
    Subvolume::val_copy_pad(k)
}

/// Any subvolume, in place or whole - the struct reaches these too.
impl<S: InPlace> Subvolume<S> {
    pub fn snapshot(&self) -> u32 { self.snapshot.get() }

    /// None if the field is 0 - the key predates it - or damaged.
    pub fn state_field(&self) -> Option<SubvolumeState> {
        SubvolumeState::decode(self.state().get())
    }

    /// The state the legacy UNLINKED_OBSOLETE flag implies.
    pub fn state_from_flags(&self) -> SubvolumeState {
        if self.unlinked_obsolete() { SubvolumeState::unlinked } else { SubvolumeState::live }
    }

    /// From the legacy flag if the key predates the state field; None if the
    /// field is damaged.
    pub fn state_decoded(&self) -> Option<SubvolumeState> {
        if self.state() == 0 { Some(self.state_from_flags()) } else { self.state_field() }
    }
}

/// The struct: a field an older key lacks, to set.
impl Subvolume<Whole> {
    /// Also sets the legacy flag for either non-live state: a state field
    /// wiped and recovered from the flag comes back unlinked, so the deletion
    /// reruns rather than being reverted, and an old kernel keeps deleting a
    /// tombstone.
    pub fn set_state(&mut self, state: SubvolumeState) {
        self.set_unlinked_obsolete(state != SubvolumeState::live);
        self.state = state.0.into();
    }
}

// ── Validate, to_text, the trigger ───────────────────────────────────────

impl BkeyOps for Subvolume {
    fn validate(v: &BkeyValidate<'_, '_, Subvolume<Unvalidated>>) -> Result<(), BchError> {
        let k = v.k;
        let s = k.v();

        bkey_fsck_err_on!(v, k.k.p.inode != 0 || k.k.p.offset < 1 || k.k.p.offset > i32::MAX as u64,
                          subvol_pos_bad, "invalid pos")?;
        bkey_fsck_err_on!(v, s.snapshot == 0, subvol_snapshot_bad, "invalid snapshot")?;
        bkey_fsck_err_on!(v, s.inode == 0, subvol_inode_bad, "invalid inode")?;

        if has_field!(k, pad) {
            bkey_fsck_err_on!(v, s.pad() != 0, subvol_pad_nonzero, "reserved pad field nonzero")?;
        }

        // Only at commit, never on existing keys. Only Ok(false) fails: is_leaf()
        // errors for ids not in the table yet, and create() commits the subvolume
        // with its new snapshot nodes, before their trigger adds them.
        if v.from.from() == BkeyValidateFrom::commit &&
           v.fs.opts().no_commit_validate.get() == 0 {
            if has_field!(k, state) {
                bkey_fsck_err_on!(v, s.state() != 0 && s.state_field().is_none(), subvol_state_bad,
                                  "invalid state {:#x}", s.state().get())?;
            }

            let snapshot = s.snapshot.get();
            bkey_fsck_err_on!(v, matches!(v.fs.snapshots.is_leaf(snapshot), Ok(false)),
                              subvol_snapshot_not_leaf,
                              "snapshot {snapshot} is an interior node (subvolumes only reference leaves)")?;
        }
        Ok(())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Subvolume<Unvalidated>>) {
        let s = k.v();

        write!(out, "root {} snapshot id {}", s.inode.get(), s.snapshot.get());

        if has_field!(k, creation_parent) {
            write!(out, " creation_parent {}", s.creation_parent().get());
            write!(out, " fs_parent {}", s.fs_path_parent().get());
        }

        if s.ro() {
            write!(out, " ro");
        }
        if s.snap() {
            write!(out, " snapshot");
        }

        let state = s.state().get();
        if state == 0 {
            write!(out, " {} (not upgraded, unlinked_obsolete={})",
                   s.state_from_flags(), s.unlinked_obsolete() as u32);
        } else if let Some(state) = s.state_field() {
            write!(out, " {state}");

            // The legacy flag disagreeing with the state
            if s.unlinked_obsolete() != (state != SubvolumeState::live) {
                write!(out, " unlinked_obsolete={}", s.unlinked_obsolete() as u32);
            }
        } else {
            write!(out, " state {state:#x} invalid (unlinked_obsolete={})", s.unlinked_obsolete() as u32);
        }
    }

    const TRIGGER: Option<&'static Trigger> = Some(&SUBVOLUME);
}

/// POS_MIN if it isn't nested.
fn children_pos(k: BkeySC<'_>) -> Bpos {
    match val(k) {
        Some(s) if s.fs_path_parent() != 0 => pos(s.fs_path_parent().get() as u64, k.k.p.offset),
        _                                   => POS_MIN,
    }
}

fn children_mod(t: &TransAttempt<'_, '_>, p: Bpos, set: bool) -> Result<(), BchError> {
    if p == POS_MIN {
        return Ok(());
    }
    t.bit_mod(Btree::subvolume_children, p, set)
}

fn trigger(t: &TransAttempt<'_, '_>, op: &TriggerOp<'_, '_>) -> Result<(), BchError> {
    if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        passes::clear_btree_clean(t.fs(), Btree::subvolumes);

        let old = children_pos(op.old);
        let new = children_pos(BkeySC::from(&op.new));

        if old != new {
            children_mod(t, old, false)?;
            children_mod(t, new, true)?;
        }
    }
    Ok(())
}

static SUBVOLUME: Trigger = Trigger(|t, op| trigger(t, op));

// ── fsck ─────────────────────────────────────────────────────────────────

fn check_subvol<'a, 't>(
    t:    &TransAttempt<'a, 't>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
) -> Result<(), BchError> {
    let fs = t.fs();

    let Some(mut s) = CowKey::<Subvolume>::new(iter, k) else { return Ok(()) };
    let id = s.pos().offset;

    // Predates the state field, or was wiped: silent mid-upgrade, an error
    // after.
    if s.v().state().get() == 0 {
        let upgrading = fs.version_upgrade_complete() <
            MetadataVersion::per_dev_fragmentation_lru;
        if upgrading ||
           fsck_err!(t, subvol_state_bad,
                     "subvolume state unset, recovering from legacy flags:\n{}", s.to_text(fs))? {
            let state = s.v().state_from_flags();
            s.v_mut(t)?.state = state.0.into();
        }
    }

    // The repairs below go by the state, so it has to be readable first.
    if s.v().state_field().is_none() {
        let raw = s.v().state().get();
        let (nearest, dist) = SubvolumeState::nearest(raw);

        // Codewords are >= 14 bits apart: within 6 bits, the nearest is the
        // original
        let fix = if dist <= 2 {
            fsck_err!(t, subvol_state_bitflip,
                      "subvolume state {raw:#x} is a {dist}-bit flip of {nearest} - correcting:\n{}",
                      s.to_text(fs))?
        } else if dist <= 6 {
            fsck_err!(t, subvol_state_bad,
                      "subvolume state {raw:#x} is {dist} bits from {nearest} - correcting:\n{}",
                      s.to_text(fs))?
        } else {
            fsck_err_report!(fs, subvol_state_bad,
                             "subvolume has invalid state {raw:#x} (nearest codeword {nearest} is {dist} bits away):\n{}",
                             s.to_text(fs));
            return fs.throw(Errcode::fsck_repair_unimplemented);
        };

        if fix {
            s.v_mut(t)?.set_state(nearest);
        }
    }

    // A tombstone's snapshot is deleted or on its way; none of the checks
    // below apply, and its root inode may already be gone.
    if s.v().state_decoded() == Some(SubvolumeState::deleted) {
        return Ok(());
    }

    // set_deleted() reparents a subvolume's children before it's a tombstone:
    // a creation_parent naming no key at all is one that wasn't
    let parent = s.v().creation_parent.get();
    if parent != 0 {
        match __get_snapshot(t, parent, false) {
            Err(e) if e.matches(Errno::ENOENT) => {
                if fsck_err!(t, subvol_creation_parent_missing,
                             "subvolume {id} has creation_parent {parent}, which doesn't exist:\n{}",
                             s.to_text(fs))? {
                    s.v_mut(t)?.creation_parent = 0.into();
                }
            }
            Err(e) => return Err(e),
            Ok(_)  => {}
        }
    }

    let snapid = s.v().snapshot();
    let mut snap_iter = BtreeIter::new(t, Btree::snapshots, pos(0, snapid as u64),
                                       BtreeIterFlags::INTENT);
    let (snap_iter, sk) = match snap_iter.peek_slot_typed_shared::<Snapshot>(t) {
        Ok(r) => r,
        Err(e) if e.matches(Errno::ENOENT) => {
            let mut msg = fs.log().msg().notice();
            prt!(&mut msg, "subvolume points to missing snapshot\n{}\n", s.to_text(fs));
            passes::run_explicit(fs, &mut msg, RecoveryPass::reconstruct_snapshots,
                                 RunRecoveryPassFlags::from_bits_retain(0))?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    let mut n = CowKey::<Snapshot>::new(snap_iter, sk.into()).expect("a snapshot");

    // The repairs below assume we own this snapshot. If it backrefs another
    // subvolume that also points at it, that one is the owner - don't let
    // whichever is checked last take it.
    let backref = n.v().subvol();

    if backref != 0 && backref as u64 != id {
        match get(t, backref, false) {
            Ok(other) if other.snapshot() == snapid => {
                fsck_err_report!(fs, snapshot_subvol_backref_wrong,
                                 "snapshot {snapid} is claimed by subvolume {backref}, which it backrefs, and also by {id}:\n{}\n{}",
                                 s.to_text(fs), n.v());
                return fs.throw(Errcode::fsck_repair_unimplemented);
            }
            Err(e) if !e.matches(Errno::ENOENT) => return Err(e),
            _ => {}
        }
    }

    // Subvolumes only point at leaves. No repair: which descendant to point
    // at isn't decidable here. Before the unlinked branch, since
    // set_deleted() would mark an interior node will_delete.
    if n.v().children()[0] != 0 {
        fsck_err_report!(fs, subvol_snapshot_not_leaf,
                         "subvolume points to interior snapshot node:\n{}\n{}",
                         s.to_text(fs), n.v());
        return fs.throw(Errcode::fsck_repair_unimplemented);
    }

    if s.v().state_decoded() == Some(SubvolumeState::unlinked) {
        // Repairs above may still be queued: commit them, and rerun
        // check_subvol() - whose fixes are then in, and don't refire -
        // before deleting. Free when nothing's queued.
        t.commit_lazy(None, CommitFlags::NO_ENOSPC)?;
        return Err(t.close(CommitFlags::NO_ENOSPC, |trans|
            fs.log().err_msg(set_deleted(trans, id as u32), message!("deleting subvolume {id}"))));
    }

    // A live subvolume's snapshot must be live and point back at it. This is
    // the side that can repair it: check_snapshots' state repair needs the
    // backref, and its backref repair needs the state live, so a torn snapshot
    // deletion - will_delete set, backref cleared, no tombstone - gets past
    // both. Backref first: set_state() derives SUBVOL_OBSOLETE from it.
    if fsck_err_on!(t, backref as u64 != id, snapshot_subvol_backref_wrong,
                    "subvolume points to a snapshot that doesn't point back:\n{}\n{}",
                    s.to_text(fs), n.v())? {
        n.v_mut(t)?.subvol = (id as u32).into();
    }

    if fsck_err_on!(t, n.v().state_decoded() != Some(SnapshotState::live),
                    snapshot_subvol_state_mismatch,
                    "subvolume points to a snapshot that isn't live:\n{}\n{}",
                    s.to_text(fs), n.v())? {
        n.v_mut(t)?.set_state(SnapshotState::live);
    }

    if fsck_err_on!(t, id == BCACHEFS_ROOT_SUBVOL as u64 && s.v().fs_path_parent() != 0,
                    subvol_root_fs_path_parent_nonzero,
                    "root subvolume has nonzero fs_path_parent\n{}", s.to_text(fs))? {
        s.v_mut(t)?.fs_path_parent = 0.into();
    }

    if s.v().fs_path_parent() != 0 {
        let p = children_pos(s.key());
        let mut children_iter = BtreeIter::new(t, Btree::subvolume_children, p,
                                               BtreeIterFlags::empty());
        let ck = children_iter.peek_slot(t)?.expect("a slot always has a key");

        if fsck_err_on!(t, !ck.is::<Set>(),
                        subvol_children_not_set,
                        "subvolume not set in subvolume_children btree at {}:{}\n{}",
                        { p.inode }, { p.offset }, s.to_text(fs))? {
            t.bit_mod(Btree::subvolume_children, p, true)?;
        }
    }

    let root = SubvolInum { subvol: id as u32, inum: s.v().inode.get() };
    match inode::peek(t, &mut BtreeIter::uninit(t.trans()), root, BtreeIterFlags::empty()) {
        Ok(mut inode) => {
            if fsck_err_on!(t, inode.bi_subvol as u64 != id, subvol_root_wrong_bi_subvol,
                            "subvol root {}:{} has wrong bi_subvol field: got {}, should be {id}\n{}\nsnapshot {snapid}: {}\n{}",
                            inode.bi_inum, inode.bi_snapshot, inode.bi_subvol,
                            s.to_text(fs), n.v(), inode)? {
                inode.bi_subvol = id as u32;
                inode.bi_snapshot = s.v().snapshot();
                inode::fsck_write(t, &mut inode)?;
            }
        }
        Err(e) if e.matches(Errno::ENOENT) => {
            if fsck_err!(t, subvol_to_missing_root,
                         "subvolume {id} points to missing subvolume root {}:{}",
                         root.inum, s.v().snapshot())? {
                // Recreated empty; check_directory_structure reattaches its
                // contents under lost+found
                let mut inode = InodeUnpacked::default();
                inode::init_early(fs, &mut inode);
                inode::init_late(fs, &mut inode, fs.current_time(), 0, 0,
                                 S_IFDIR | umode_t(0o700), dev_t::NONE, None);
                inode.bi_inum          = root.inum;
                inode.bi_snapshot      = s.v().snapshot();
                inode.bi_subvol        = id as u32;
                inode.bi_parent_subvol = s.v().fs_path_parent().get();
                inode::fsck_write(t, &mut inode)?;
            }
        }
        Err(e) => return Err(e),
    }

    if !s.v().snap() {
        let snapshot_root = fs.snapshots.root(s.v().snapshot());
        let tree = fs.snapshots.tree(snapshot_root);

        let st = match snapshot::tree_lookup(t, tree) {
            Ok(st) => st,
            Err(e) => {
                if e.matches(Errno::ENOENT) {
                    fs_inconsistent!(fs, "check_subvol: snapshot tree {tree} not found");
                }
                return Err(e);
            }
        };

        if fsck_err_on!(t, st.master_subvol.get() as u64 != id,
                        subvol_not_master_and_not_snapshot,
                        "subvolume {id} is not set as snapshot but is not master subvolume")? {
            s.v_mut(t)?.set_snap(true);
        }
    }
    Ok(())
}

fn check_subvols(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::subvolumes, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC,
                         |t, iter, k| check_subvol(t, iter, k))?;

    // A clean pass lets check_key_has_snapshot trust the in-memory table
    if !fs.flags.get(FsFlag::error) {
        passes::set_btree_clean(fs, Btree::subvolumes);
    }
    Ok(())
}

crate::recovery_pass!(check_subvols => check_subvols);

fn check_subvol_child(
    t:    &TransAttempt<'_, '_>,
    iter: &BtreeIter<'_>,
    k:    BkeySC<'_>,
) -> Result<(), BchError> {
    let mut s_iter = BtreeIter::new(t, Btree::subvolumes, pos(0, k.k.p.offset),
                                    BtreeIterFlags::empty());
    let s = val(s_iter.peek_slot(t)?.expect("a slot always has a key"));

    // A missing subvolume means a stray entry, not a failed pass
    if fsck_err_on!(t, s.is_none_or(|s| s.state_decoded() != Some(SubvolumeState::live) ||
                                        s.fs_path_parent().get() as u64 != k.k.p.inode),
                    subvol_children_bad,
                    "incorrect entry in subvolume_children btree {}:{}",
                    { k.k.p.inode }, { k.k.p.offset })? {
        t.delete_at(iter, UpdateTriggerFlags::empty())?;
    }
    Ok(())
}

fn check_subvol_children(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::subvolume_children, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC,
                         |t, iter, k| check_subvol_child(t, iter, k))
}

crate::recovery_pass!(check_subvol_children => check_subvol_children);

// ── Unlinking, deleting ──────────────────────────────────────────────────

/// @subvol's key to edit, not yet queued, and the iterator to queue it at.
fn lookup_mut<'a, 't>(t: &TransAttempt<'a, 't>, subvol: u32)
    -> Result<(BtreeIter<'a>, TransBkey<'a, 't, Subvolume>), BchError>
{
    let mut iter = BtreeIter::new(t, Btree::subvolumes, pos(0, subvol as u64),
                                  BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
    let k = match iter.peek_slot_typed::<Subvolume>(t) {
        Err(e) if e.matches(Errno::ENOENT) => {
            missing(t.fs(), subvol)?;
            return Err(e);
        }
        r => t.bkey_make_mut_noupdate(r?)?,
    };
    Ok((iter, k))
}

/// @subvol's key for @edit, then queued for update.
fn edit<'a, 't, R>(t: &TransAttempt<'a, 't>, subvol: u32,
                   edit: impl FnOnce(&mut TransBkey<'a, 't, Subvolume>) -> Result<R, BchError>)
    -> Result<R, BchError>
{
    let (iter, k) = lookup_mut(t, subvol)?;
    t.edit_update(&iter, k, UpdateTriggerFlags::empty(), edit)
}

/// For unlinking and deleting: also takes it out of the filesystem tree.
fn set_state_trans(t: &TransAttempt<'_, '_>, subvol: u32, state: SubvolumeState)
    -> Result<(), BchError>
{
    edit(t, subvol, |k| {
        let s = k.v_mut();
        s.set_state(state);
        s.fs_path_parent = 0.into();
        Ok(())
    })
}

/// @old is being deleted: subvolumes created from it name @new instead.
fn reparent(
    t:    &TransAttempt<'_, '_>,
    iter: &BtreeIter<'_>,
    k:    BkeySC<'_>,
    old:  u32,
    new:  u32,
) -> Result<(), BchError> {
    let Some(k) = k.arm::<Subvolume>() else { return Ok(()) };
    let s = k.v();

    // A key without creation_parent predates the field: nobody's child. A
    // tombstone's is never read again.
    if !has_field!(k, creation_parent) || s.creation_parent().get() != old ||
       s.state_decoded() == Some(SubvolumeState::deleted) {
        return Ok(());
    }

    t.bkey_make_mut(iter, k, UpdateTriggerFlags::empty(),
                    |u| Ok(u.v_mut().creation_parent = new.into()))
}

/// Point @subvol's snapshots at @subvol's own creation_parent.
fn reparent_children(trans: &BtreeTrans<'_>, subvol: u32) -> Result<(), BchError> {
    let s = trans.lockrestart_do(|t| get(t, subvol, true))?;
    let new = s.creation_parent.get();

    let mut iter = BtreeIter::new(trans, Btree::subvolumes, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each_commit(trans, None, CommitFlags::NO_ENOSPC,
                         |t, iter, k| reparent(t, iter, k, subvol, new))
}

/// Make @subvol a tombstone, clear it as its tree's master, and mark its
/// snapshot will_delete.
fn __set_deleted(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<(), BchError> {
    let fs = t.fs();

    let mut iter = BtreeIter::new(t, Btree::subvolumes, pos(0, subvol as u64),
                                  BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
    let k = match iter.peek_slot_typed::<Subvolume>(t) {
        Err(e) if e.matches(Errno::ENOENT) => {
            missing(fs, subvol)?;
            return Err(e);
        }
        r => r?,
    };
    let snapid = k.v().snapshot();

    let mut snapshot_iter = BtreeIter::new(t, Btree::snapshots, pos(0, snapid as u64),
                                           BtreeIterFlags::empty());
    let sk = snapshot_iter.peek_slot_typed::<Snapshot>(t)
        .inspect_err(|e| if e.matches(Errno::ENOENT) {
            fs_inconsistent!(fs, "missing snapshot {snapid}");
        })?;
    let tree = sk.v().tree();

    let mut tree_iter = BtreeIter::new(t, Btree::snapshot_trees, pos(0, tree as u64),
                                       BtreeIterFlags::empty());
    let (tree_iter, tk) = tree_iter
        .peek_slot_typed_shared::<SnapshotTree>(t)
        .inspect_err(|e| if e.matches(Errno::ENOENT) {
            fs_inconsistent!(fs, "missing snapshot tree {tree}");
        })?;

    if tk.v().master_subvol.get() == subvol {
        t.bkey_make_mut(tree_iter, tk, UpdateTriggerFlags::empty(),
                        |u| Ok(u.v_mut().master_subvol = 0.into()))?;
    }

    set_state_trans(t, subvol, SubvolumeState::deleted)?;
    node_set_deleted(t, snapid)
}

pub(crate) fn set_deleted(trans: &BtreeTrans<'_>, subvol: u32) -> Result<(), BchError> {
    reparent_children(trans, subvol)?;
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| __set_deleted(t, subvol))
}

#[cfg(kernel)]
fn revoke_inodes(fs: &Fs, subvols: &[u32]) {
    crate::vfs::inode::revoke_subvolume_inodes(fs, subvols)
}

#[cfg(not(kernel))]
fn revoke_inodes(_fs: &Fs, _subvols: &[u32]) {}

crate::module_param! {
    /// Leave unlinked subvolumes unlinked, as a shutdown before the delete
    /// work gets to them does: for a test of what the next mount does with
    /// them.
    pub(crate) static subvol_delete_hold: bool = false;
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    perm = 0o644, desc = "Don't delete unlinked subvolumes";
}

/// Deletes unlinked subvolumes: unlink() queues it, holding a write ref. They
/// were revoked when their unlinks committed, so nothing they have open is
/// waited for.
pub(crate) fn delete_unlinked(snapshots: &FsSnapshots) {
    let fs = snapshots.container();
    if subvol_delete_hold.get() {
        return;
    }
    loop {
        let subvols = core::mem::replace(&mut *snapshots.unlinked.lock(), Vec::new());
        if subvols.is_empty() {
            break;
        }

        revoke_inodes(fs, &subvols);

        let trans = crate::btree_trans!(fs);
        for &id in subvols.iter() {
            if fs.log().err_msg(set_deleted(&trans, id), message!("deleting subvolume {id}")).is_err() {
                return;
            }
        }
    }
}

/// On commit, queues the delete work.
pub fn unlink(t: &TransAttempt<'_, '_>, subvol: u32) -> Result<(), BchError> {
    t.commit_hook(move |t| {
        let fs = t.fs();

        {
            let mut unlinked = fs.snapshots.unlinked.lock();
            if !unlinked.contains(&subvol) {
                unlinked.push(subvol)?;
            }
        }

        if !fs.snapshots.delete_work.queue(fs.write_ref_wq()) {
            return fs.throw(Errcode::erofs_subvol_unlink_work);
        }
        Ok(())
    })?;

    // If we shut down or crash before it's deleted, delete_dead_inodes() finds
    // it at the next mount: the caller flags its root inode unlinked, which
    // puts the root on the deleted_inodes list
    set_state_trans(t, subvol, SubvolumeState::unlinked)
}

// ── Creating ─────────────────────────────────────────────────────────────

pub struct Created {
    pub subvol:   u32,
    pub snapshot: u32,
    pub v:        Subvolume,
}

/// A subvolume rooted at @inode, under @parent in the filesystem tree; a
/// snapshot of @src, or empty if @src is 0.
pub fn create(
    t:      &TransAttempt<'_, '_>,
    inode:  u64,
    parent: u32,
    src:    u32,
    ro:     bool,
) -> Result<Created, BchError> {
    let fs = t.fs();

    let mut dst_iter = BtreeIter::uninit(t.trans());
    match t.bkey_get_empty_slot(&mut dst_iter, Btree::subvolumes, POS_MIN,
                                pos(0, u32::MAX as u64)) {
        Err(e) if e.matches(Errcode::ENOSPC_btree_slot) =>
            return fs.throw(Errcode::ENOSPC_subvolume_create),
        r => r?,
    }
    let new_id = dst_iter.pos().offset as u32;

    let mut new_nodes = [0u32; 2];
    let snapshot_subvols = [new_id, src];

    // Creating a snapshot:
    let mut src_k = None;
    let mut parent_snapshot = 0;
    if src != 0 {
        let (iter, k) = lookup_mut(t, src)?;
        parent_snapshot = k.v().snapshot.get();
        src_k = Some((iter, k));
    }

    let nr = if src != 0 { 2 } else { 1 };
    snapshot::node_create(t, parent_snapshot, &mut new_nodes[..nr], &snapshot_subvols[..nr])?;

    if let Some((iter, k)) = src_k {
        t.edit_update(&iter, k, UpdateTriggerFlags::empty(),
                      |k| Ok(k.v_mut().snapshot = new_nodes[1].into()))?;
    }

    let mut k = t.bkey_alloc_typed::<Subvolume>()?;
    k.k_mut().p = dst_iter.pos();
    let v = k.v_mut();
    v.flags           = Default::default();
    v.snapshot        = new_nodes[0].into();
    v.inode           = inode.into();
    v.creation_parent = src.into();
    v.fs_path_parent  = parent.into();
    v.otime.lo        = fs.current_time().into();
    v.otime.hi        = 0.into();
    v.set_ro(ro);
    v.set_snap(src != 0);
    v.set_state(SubvolumeState::live);
    let v = *k.v();

    t.update(&dst_iter, k, UpdateTriggerFlags::empty())?;

    Ok(Created { subvol: new_id, snapshot: new_nodes[0], v })
}

// ── A new filesystem, an upgrade ─────────────────────────────────────────

/// The root snapshot tree, snapshot and subvolume of a new filesystem.
pub(crate) fn initialize(fs: &Fs) -> Result<(), BchError> {
    let mut root_tree = BkeyI::<SnapshotTree>::new();
    root_tree.k.p.offset = 1;
    let v = &mut root_tree.v;
    v.master_subvol = (1u32).into();
    v.root_snapshot = (u32::MAX).into();

    let mut root_snapshot = BkeyI::<Snapshot>::new();
    root_snapshot.k.p.offset = u32::MAX as u64;
    let v = &mut root_snapshot.v;
    v.flags  = Default::default();
    v.parent = 0.into();
    v.subvol = (BCACHEFS_ROOT_SUBVOL).into();
    v.tree   = (1u32).into();
    v.set_state(SnapshotState::live);

    let mut root_volume = BkeyI::<Subvolume>::new();
    root_volume.k.p.offset = BCACHEFS_ROOT_SUBVOL as u64;
    let v = &mut root_volume.v;
    v.flags    = Default::default();
    v.snapshot = (u32::MAX).into();
    v.inode    = ((BCACHEFS_ROOT_INO as u64)).into();
    v.set_state(SubvolumeState::live);

    fs.btree_insert(Btree::snapshot_trees, &mut root_tree, None, CommitFlags::empty(),
                    BtreeIterFlags::empty())?;
    fs.btree_insert(Btree::snapshots, &mut root_snapshot, None, CommitFlags::empty(),
                    BtreeIterFlags::empty())?;
    fs.btree_insert(Btree::subvolumes, &mut root_volume, None, CommitFlags::empty(),
                    BtreeIterFlags::empty())
}

crate::recovery_pass!(initialize_subvolumes => initialize);

/// Set bi_subvol on the root inode, upgrading to subvolumes.
fn fs_upgrade_for_subvolumes(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        let mut iter = BtreeIter::new(t, Btree::inodes,
                                      Bpos { inode: 0, offset: BCACHEFS_ROOT_INO as u64,
                                                snapshot: u32::MAX },
                                      BtreeIterFlags::empty());
        let k = iter.peek_slot(t)?.expect("a slot always has a key");

        let Some(k) = k.arm::<inode::Inodes>() else {
            fs.log().err(message!("root inode not found"));
            return fs.throw(Errcode::ENOENT_inode);
        };

        let mut inode = inode::unpack(fs, k);
        inode.bi_subvol = BCACHEFS_ROOT_SUBVOL;
        inode::write(t, &mut iter, &mut inode)
    })
}

crate::recovery_pass!(fs_upgrade_for_subvolumes => fs_upgrade_for_subvolumes);
