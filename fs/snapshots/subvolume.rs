// SPDX-License-Identifier: GPL-2.0

//! Subvolumes.
//!
//! A subvolume is a directory tree, as one snapshot sees it: a root inode
//! number, and the leaf snapshot node its writes go to. Its keys are every
//! key visible from that leaf - its own, and its ancestors' not overwritten -
//! so snapshotting is giving a new subvolume a sibling leaf, with nothing
//! copied. Everything above the btree names a file by (subvolume, inode
//! number); its snapshot turns that into the btree's (inode number,
//! snapshot).
//!
//! lookup(), lookup_live() and lookup_not_deleted() report a missing subvolume
//! as an inconsistency, and schedule check_inodes; find(), find_live() and
//! find_not_deleted() don't, for fsck and for a subvolume ID from userspace.
//!
//! How it relates to the other keys:
//! - Snapshot nodes: it owns exactly one leaf, which points back (subvol).
//!   Taking a snapshot moves the source onto one new child leaf and gives
//!   the snapshot the other; interior nodes belong to no subvolume.
//! - snapshot_tree: master_subvol is the tree's original subvolume - the one
//!   not flagged snap, and the one quotas charge.
//! - creation_parent: the subvolume it was snapshotted from - a tree of
//!   subvolumes, separate from the snapshot tree and the directory tree.
//! - The directory tree: it appears as a DT_SUBVOL dirent in a directory of
//!   subvolume fs_path_parent, naming (child, parent) - listed only where
//!   parent matches, not in snapshots of that directory. Its root inode's
//!   bi_subvol and bi_parent_subvol say the same. subvolume_children indexes
//!   it, a bit at (fs_path_parent, subvolume), kept by the trigger: a
//!   subvolume with children can't be deleted.
//! - flags.ro makes it read-only.
//!
//! States:
//! - live -> unlinked: unlink(), which revokes it. lookup_live(), which
//!   every operation goes through, returns ESTALE from
//!   its commit on; the key stays locked for the rest of the attempt that read
//!   it, so an operation commits before the unlink or not at all.
//! - unlinked -> deleted: the delete work, queued by the unlink's commit,
//!   drops what open files reach without the btree (revoke_subvolume_inodes()),
//!   reparents its snapshots, clears it as master, and marks its snapshot
//!   will_delete. Still unlinked at shutdown, it's deleted by the next mount's
//!   delete_dead_inodes(), through the root inode unlink flagged.
//! - deleted is a tombstone, for good: the ID is never reused.
//!   lookup_not_deleted() reports it as ENOENT; lookup() reads it, for fsck
//!   and deletion.
//!
//! The state is a codeword, so a damaged field is corrected to the nearest:
//! they're >= 14 bits apart, so within 6 the nearest is the original. A key
//! with state 0 predates the field, and its legacy UNLINKED_OBSOLETE flag is
//! its state; set_state() sets that flag for both non-live states, so a wiped
//! state comes back unlinked and the deletion reruns.
//!
//! Traps:
//! - for_each_in_subvolume_max_in_trans() is one attempt for the walk: a
//!   restart retries the current key, so @f mustn't restart after doing what
//!   it can't redo.
//! - Validate checks the snapshot is a leaf at commit only, and fails only on
//!   Ok(false): create() commits before its new nodes' trigger adds them to
//!   the table.
//! - check_subvol() doesn't repair a subvolume on an interior node - which
//!   descendant isn't decidable - and checks that before deleting an
//!   unlinked one, as set_deleted() would mark the interior will_delete. It
//!   repairs a live subvolume's snapshot state and backref, which
//!   check_snapshots can't after a torn deletion: each of its repairs needs
//!   the other done first.
//! - revoked_io() logs once per file: a loop device or NFS client retries.

use core::mem::offset_of;
use crate::alloc::capacity::DiskReserved;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeyI, BkeyOps, BkeySC, BkeyVal, BkeyValidateFrom,
    BkeyWhole, POS_MIN};
use crate::btree::cow_key::CowKey;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts, KeyFn,
    Keys, LoopControl, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::trigger::TriggerOp;
use crate::util::errno::Errno;
use crate::errcode::{BchError, Errcode, Found};
use crate::format::{BkeyType, Bpos, Btree, MetadataVersion, Set};
use crate::fs::{Fs, FsFlag};
use crate::init::error::{count_fsck_err, id, BkeyValidate};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::posix::dev::dev_t;
use crate::posix::inode::{self, InodeUnpacked};
use crate::posix::inode_format::BCACHEFS_ROOT_INO;
use crate::posix::mode::{umode_t, S_IFDIR};
use crate::snapshots::delete::node_set_will_delete;
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Snapshot, SnapshotState, SnapshotTree,
    Subvolume, SubvolumeState};
use crate::snapshots::{snapshot, FsSnapshots};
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
    pub const ROOT: Self = Self { subvol: BCACHEFS_ROOT_SUBVOL, inum: BCACHEFS_ROOT_INO as u64 };
}

macro_rules! has_field {
    ($k:expr, $field:ident) => {
        $k.val_bytes().len() >=
            offset_of!(Subvolume, repr.$field) + size_of_val(&Subvolume::default().$field)
    };
}

pub fn val<V: ?Sized + BkeyVal<State = Validated>>(k: BkeySC<'_, V>) -> Option<Subvolume> {
    Subvolume::val_copy_pad(k)
}

impl<S: InPlace> Subvolume<S> {
    pub fn snapshot(&self) -> u32 { self.snapshot.get() }

    fn state_field(&self) -> Option<SubvolumeState> {
        SubvolumeState::decode(self.state().get())
    }

    fn state_from_flags(&self) -> SubvolumeState {
        if self.unlinked_obsolete() { SubvolumeState::unlinked } else { SubvolumeState::live }
    }

    pub fn state_compat(&self) -> SubvolumeState {
        match self.state().get() {
            0 => self.state_from_flags(),
            s => SubvolumeState(s),
        }
    }
}

impl Subvolume<Whole> {
    pub fn set_state(&mut self, state: SubvolumeState) {
        self.set_unlinked_obsolete(state != SubvolumeState::live);
        self.state = state.0.into();
    }
}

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

        if v.from.from() == BkeyValidateFrom::commit &&
           !v.fs.opts().no_commit_validate.get() {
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

            if s.unlinked_obsolete() != (state != SubvolumeState::live) {
                write!(out, " unlinked_obsolete={}", s.unlinked_obsolete() as u32);
            }
        } else {
            write!(out, " state {state:#x} invalid (unlinked_obsolete={})", s.unlinked_obsolete() as u32);
        }
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::subvolume);

    fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
            passes::clear_btree_clean(t.fs(), Btree::subvolumes);

            let old = children_pos(op.old);
            let new = children_pos(BkeySC::from(&op.new));

            if old != new {
                if let Some(p) = old {
                    t.bit_mod(Btree::subvolume_children, p, false)?;
                }
                if let Some(p) = new {
                    t.bit_mod(Btree::subvolume_children, p, true)?;
                }
            }
        }
        Ok(())
    }
}

fn children_pos(k: BkeySC<'_>) -> Option<Bpos> {
    let parent = val(k)?.fs_path_parent().get();
    (parent != 0).then(|| pos(parent as u64, k.k.p.offset))
}

#[cold]
fn report_missing(fs: &Fs, subvol: u32) -> Result<(), BchError> {
    let mut msg = fs.log().msg();
    writeln!(msg, "missing subvolume {subvol}");
    let log = count_fsck_err(fs, id::subvol_missing, &mut msg);
    msg.set_suppressed(!log);

    passes::run_explicit(fs, &mut msg, RecoveryPass::check_inodes,
                         RunRecoveryPassFlags::empty())
}

pub(crate) fn find(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    t.bkey_get_val::<Subvolume>(Btree::subvolumes, pos(0, subvol as u64), BtreeIterFlags::CACHED)
}

fn require_live(t: &TransAttempt<'_>, s: &Subvolume) -> Result<(), BchError> {
    if s.state_compat() != SubvolumeState::live {
        return Err(t.fs().err(Errcode::ESTALE_subvolume_revoked));
    }
    Ok(())
}

pub(crate) fn find_live(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    let s = find(t, subvol)?;
    require_live(t, &s)?;
    Ok(s)
}

fn require_not_deleted(t: &TransAttempt<'_>, s: &Subvolume) -> Result<(), BchError> {
    if s.state_compat() == SubvolumeState::deleted {
        return Err(t.fs().err(Errcode::ENOENT_subvolume_deleted));
    }
    Ok(())
}

pub(crate) fn find_not_deleted_key(t: &TransAttempt<'_>, subvol: u32)
    -> Result<BkeyI<Subvolume>, BchError>
{
    let k = t.bkey_get_key::<Subvolume>(Btree::subvolumes, pos(0, subvol as u64),
                                        BtreeIterFlags::CACHED)?;
    require_not_deleted(t, &k.v)?;
    Ok(k)
}

pub(crate) fn find_not_deleted(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    Ok(find_not_deleted_key(t, subvol)?.v)
}

fn reported<T>(t: &TransAttempt<'_>, subvol: u32, ret: Result<T, BchError>) -> Result<T, BchError> {
    if let Err(e) = &ret && e.matches(Errno::ENOENT) {
        report_missing(t.fs(), subvol)?;
    }
    ret
}

pub fn lookup(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    reported(t, subvol, find(t, subvol))
}

pub fn lookup_live(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    reported(t, subvol, find_live(t, subvol))
}

pub fn lookup_not_deleted(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    reported(t, subvol, find_not_deleted(t, subvol))
}

/// lookup_not_deleted(), one of a scan's: its path isn't kept for the rest of
/// the scan's attempt, as a lookup's is for a restart to find again.
pub fn lookup_not_deleted_in_scan(t: &TransAttempt<'_>, subvol: u32) -> Result<Subvolume, BchError> {
    let mut iter = BtreeIter::new(t, Btree::subvolumes, pos(0, subvol as u64), BtreeIterFlags::CACHED);
    let s = iter.peek_slot(t).map(|k| k.and_then(val));
    iter.set_dontneed();

    let s = s.and_then(|s| t.fs().require(s, Errcode::ENOENT_bkey_type_mismatch))
        .and_then(|s| require_not_deleted(t, &s).map(|()| s));
    reported(t, subvol, s)
}

pub fn is_unlinked(t: &TransAttempt<'_>, subvol: u32) -> Result<bool, BchError> {
    Ok(find_not_deleted(t, subvol).found()?.is_some_and(|s| s.state_compat() == SubvolumeState::unlinked))
}

pub fn is_ro_trans(t: &TransAttempt<'_>, subvol: u32) -> Result<u32, BchError> {
    let s = lookup_live(t, subvol)?;

    if s.ro() {
        return t.fs().throw(Errcode::erofs_subvol_ro);
    }
    Ok(s.snapshot())
}

pub fn is_ro(fs: &Fs, subvol: u32) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    trans.lockrestart_do(|t| is_ro_trans(t, subvol).map(|_| ()))
}

pub fn require_no_children(t: &TransAttempt<'_>, subvol: u32) -> Result<(), BchError> {
    let mut iter = BtreeIter::new(t, Btree::subvolume_children, pos(subvol as u64, 0),
                                  BtreeIterFlags::empty());
    match iter.peek(t)? {
        Some(k) if k.k.p.inode == subvol as u64 =>
            Err(t.fs().err(Errcode::ENOTEMPTY_subvol_not_empty)),
        _ => Ok(()),
    }
}

fn lookup_mut<'a, 't>(t: &'a TransAttempt<'t>, subvol: u32)
    -> Result<(BtreeIter<'a>, TransBkey<'a, 't, Subvolume>), BchError>
{
    let mut iter = BtreeIter::new(t, Btree::subvolumes, pos(0, subvol as u64),
                                  BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
    let k = match iter.peek_slot_typed::<Subvolume>(t) {
        Err(e) if e.matches(Errno::ENOENT) => {
            report_missing(t.fs(), subvol)?;
            return Err(e);
        }
        r => t.bkey_make_mut_noupdate(r?)?,
    };
    Ok((iter, k))
}

fn edit<'a, 't, R>(t: &'a TransAttempt<'t>, subvol: u32,
                   edit: impl FnOnce(&mut TransBkey<'a, 't, Subvolume>) -> Result<R, BchError>)
    -> Result<R, BchError>
{
    let (iter, k) = lookup_mut(t, subvol)?;
    t.edit_update(&iter, k, UpdateTriggerFlags::empty(), edit)
}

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

pub struct Created {
    pub subvol:   u32,
    pub snapshot: u32,
    pub v:        Subvolume,
}

pub fn create(
    t:      &TransAttempt<'_>,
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

    let mut src_k = None;
    let mut parent_snapshot = 0;
    if src != 0 {
        let (iter, k) = lookup_mut(t, src)?;
        require_live(t, k.v())?;
        parent_snapshot = k.v().snapshot.get();
        src_k = Some((iter, k));
    }

    let nr = if src != 0 { 2 } else { 1 };
    snapshot::node_create(t, parent_snapshot, &mut new_nodes[..nr], &snapshot_subvols[..nr])?;

    if let Some((iter, k)) = src_k {
        t.edit_update(&iter, k, UpdateTriggerFlags::empty(),
                      |k| Ok(k.v_mut().snapshot = new_nodes[1].into()))?;
    }

    let mut v = Subvolume::default();
    v.snapshot        = new_nodes[0].into();
    v.inode           = inode.into();
    v.creation_parent = src.into();
    v.fs_path_parent  = parent.into();
    v.otime.lo        = fs.current_time().into();
    v.otime.hi        = 0.into();
    v.set_ro(ro);
    v.set_snap(src != 0);
    v.set_state(SubvolumeState::live);

    t.update(&dst_iter, t.alloc_dst(BkeyI::new(dst_iter.pos(), v))?, UpdateTriggerFlags::empty())?;

    Ok(Created { subvol: new_id, snapshot: new_nodes[0], v })
}

fn set_state_trans(t: &TransAttempt<'_>, subvol: u32, state: SubvolumeState)
    -> Result<(), BchError>
{
    edit(t, subvol, |k| {
        let s = k.v_mut();
        s.set_state(state);
        s.fs_path_parent = 0.into();
        Ok(())
    })
}

pub fn unlink(t: &TransAttempt<'_>, subvol: u32) -> Result<(), BchError> {
    t.commit_hook(move |t| {
        let fs = t.fs();

        fs.snapshots.unlinked.queue(subvol, ())?;

        if !fs.snapshots.delete_work.queue(fs.write_ref_wq()) {
            return fs.throw(Errcode::erofs_subvol_unlink_work);
        }
        Ok(())
    })?;

    set_state_trans(t, subvol, SubvolumeState::unlinked)
}

pub(crate) fn revoked_io(fs: &Fs, inum: SubvolInum, e: &BchError) -> bool {
    if !e.matches(Errcode::ESTALE_subvolume_revoked) {
        return false;
    }

    if fs.inode_cache.with_cached(inum, |inode| {
        inode.ei_flags.swap(crate::posix::inode_info::InodeInfoFlag::EI_INODE_REVOKED_REPORTED, true)
    }) == Some(true) {
        return true;
    }

    ratelimit!(fs.log()).info(message!(
        "inode {}:{}: its subvolume is being deleted - its I/O fails with ESTALE",
        inum.subvol, inum.inum));
    true
}

#[cfg(kernel)]
fn revoke_inodes(fs: &Fs, subvols: &[u32]) {
    crate::vfs::inode::revoke_subvolume_inodes(fs, subvols)
}

#[cfg(not(kernel))]
fn revoke_inodes(_fs: &Fs, _subvols: &[u32]) {}

crate::module_param! {
    pub(crate) static subvol_delete_hold: bool = false;
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    perm = 0o644, desc = "Don't delete unlinked subvolumes";
}

/// Unlinked subvolumes deleted at a time: their inodes revoked in one walk.
const DELETE_BATCH: usize = 64;

pub(crate) fn delete_unlinked(snapshots: &FsSnapshots) {
    let fs = snapshots.container();
    if subvol_delete_hold.get() {
        return;
    }
    while !snapshots.unlinked.queue_is_empty() {
        let ret = snapshots.unlinked.drain::<DELETE_BATCH, BchError>(|subvols| {
            revoke_inodes(fs, subvols);

            let trans = crate::btree_trans!(fs);
            for &id in subvols {
                fs.log().err_msg(set_deleted(&trans, id), message!("deleting subvolume {id}"))?;
            }
            Ok(())
        });
        if ret.is_err() {
            return;
        }
    }
}

fn reparent_snapshot(
    t:    &TransAttempt<'_>,
    iter: &BtreeIter<'_>,
    k:    BkeySC<'_>,
    old:  u32,
    new:  u32,
) -> Result<(), BchError> {
    let Some(k) = k.arm::<Subvolume>() else { return Ok(()) };
    let s = k.v();

    if !has_field!(k, creation_parent) || s.creation_parent().get() != old ||
       s.state_compat() == SubvolumeState::deleted {
        return Ok(());
    }

    t.bkey_make_mut(iter, k, UpdateTriggerFlags::empty(),
                    |u| Ok(u.v_mut().creation_parent = new.into()))
}

fn reparent_snapshots(trans: &BtreeTrans<'_>, subvol: u32) -> Result<(), BchError> {
    let s = trans.lockrestart_do(|t| lookup_not_deleted(t, subvol))?;
    let new = s.creation_parent.get();

    let mut iter = BtreeIter::new(trans, Btree::subvolumes, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each_commit(trans, None, CommitFlags::NO_ENOSPC,
                         |t, iter, k| reparent_snapshot(t, iter, k, subvol, new))
}

fn set_deleted_trans(t: &TransAttempt<'_>, subvol: u32) -> Result<(), BchError> {
    let fs = t.fs();
    let snapid = lookup(t, subvol)?.snapshot();
    let tree = snapshot::get_node(t, snapid)?.v().tree();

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
    node_set_will_delete(t, snapid)
}

pub(crate) fn set_deleted(trans: &BtreeTrans<'_>, subvol: u32) -> Result<(), BchError> {
    reparent_snapshots(trans, subvol)?;
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| set_deleted_trans(t, subvol))
}

type SubvolKey<'i, 'k, 'a, 't> = CowKey<'i, 'k, 'a, 't, Subvolume>;
type NodeKey<'i, 'k, 'a, 't> = CowKey<'i, 'k, 'a, 't, Snapshot>;

fn check_state<'a, 't>(t: &'a TransAttempt<'t>, subvol: &mut SubvolKey<'_, '_, 'a, 't>)
    -> Result<(), BchError>
{
    let fs = t.fs();

    if subvol.v().state().get() == 0 {
        let upgrading = fs.version_upgrade_complete() <
            MetadataVersion::per_dev_fragmentation_lru;
        if upgrading ||
           fsck_err!(t, subvol_state_bad,
                     "subvolume state unset, recovering from legacy flags:\n{}", subvol.to_text(fs))? {
            let state = subvol.v().state_from_flags();
            subvol.v_mut(t)?.state = state.0.into();
        }
    }

    if subvol.v().state_field().is_none() {
        let raw = subvol.v().state().get();
        let (nearest, dist) = SubvolumeState::nearest(raw);

        let fix = if dist <= 2 {
            fsck_err!(t, subvol_state_bitflip,
                      "subvolume state {raw:#x} is a {dist}-bit flip of {nearest} - correcting:\n{}",
                      subvol.to_text(fs))?
        } else if dist <= 6 {
            fsck_err!(t, subvol_state_bad,
                      "subvolume state {raw:#x} is {dist} bits from {nearest} - correcting:\n{}",
                      subvol.to_text(fs))?
        } else {
            fsck_err_report!(fs, subvol_state_bad,
                             "subvolume has invalid state {raw:#x} (nearest codeword {nearest} is {dist} bits away):\n{}",
                             subvol.to_text(fs));
            return fs.throw(Errcode::fsck_repair_unimplemented);
        };

        if fix {
            subvol.v_mut(t)?.set_state(nearest);
        }
    }
    Ok(())
}

fn check_creation_parent<'a, 't>(t: &'a TransAttempt<'t>, subvol: &mut SubvolKey<'_, '_, 'a, 't>)
    -> Result<(), BchError>
{
    let id = subvol.pos().offset;
    let parent = subvol.v().creation_parent.get();
    if parent == 0 {
        return Ok(());
    }

    match find(t, parent) {
        Err(e) if e.matches(Errno::ENOENT) => {
            if fsck_err!(t, subvol_creation_parent_missing,
                         "subvolume {id} has creation_parent {parent}, which doesn't exist:\n{}",
                         subvol.to_text(t.fs()))? {
                subvol.v_mut(t)?.creation_parent = 0.into();
            }
            Ok(())
        }
        Err(e) => Err(e),
        Ok(_)  => Ok(()),
    }
}

fn refuse_unrepairable_node(t: &TransAttempt<'_>, subvol: &SubvolKey<'_, '_, '_, '_>,
                            node: &NodeKey<'_, '_, '_, '_>) -> Result<(), BchError> {
    let fs = t.fs();
    let id = subvol.pos().offset;
    let snapid = subvol.v().snapshot();
    let backref = node.v().subvol();

    if backref != 0 && backref as u64 != id {
        match find_not_deleted(t, backref) {
            Ok(other) if other.snapshot() == snapid => {
                fsck_err_report!(fs, snapshot_subvol_backref_wrong,
                                 "snapshot {snapid} is claimed by subvolume {backref}, which it backrefs, and also by {id}:\n{}\n{}",
                                 subvol.to_text(fs), node.v());
                return fs.throw(Errcode::fsck_repair_unimplemented);
            }
            Err(e) if !e.matches(Errno::ENOENT) => return Err(e),
            _ => {}
        }
    }

    if node.v().children()[0] != 0 {
        fsck_err_report!(fs, subvol_snapshot_not_leaf,
                         "subvolume points to interior snapshot node:\n{}\n{}",
                         subvol.to_text(fs), node.v());
        return fs.throw(Errcode::fsck_repair_unimplemented);
    }
    Ok(())
}

fn check_node_live_and_ours<'a, 't>(t: &'a TransAttempt<'t>, subvol: &SubvolKey<'_, '_, '_, '_>,
                                    node: &mut NodeKey<'_, '_, 'a, 't>) -> Result<(), BchError> {
    let fs = t.fs();
    let id = subvol.pos().offset;

    if fsck_err_on!(t, node.v().subvol() as u64 != id, snapshot_subvol_backref_wrong,
                    "subvolume points to a snapshot that doesn't point back:\n{}\n{}",
                    subvol.to_text(fs), node.v())? {
        node.v_mut(t)?.subvol = (id as u32).into();
    }

    if fsck_err_on!(t, node.v().state_compat() != SnapshotState::live,
                    snapshot_subvol_state_mismatch,
                    "subvolume points to a snapshot that isn't live:\n{}\n{}",
                    subvol.to_text(fs), node.v())? {
        node.v_mut(t)?.set_state(SnapshotState::live);
    }
    Ok(())
}

fn check_fs_path<'a, 't>(t: &'a TransAttempt<'t>, subvol: &mut SubvolKey<'_, '_, 'a, 't>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let id = subvol.pos().offset;

    if fsck_err_on!(t, id == BCACHEFS_ROOT_SUBVOL as u64 && subvol.v().fs_path_parent() != 0,
                    subvol_root_fs_path_parent_nonzero,
                    "root subvolume has nonzero fs_path_parent\n{}", subvol.to_text(fs))? {
        subvol.v_mut(t)?.fs_path_parent = 0.into();
    }

    if let Some(p) = children_pos(subvol.key()) {
        let mut children_iter = BtreeIter::new(t, Btree::subvolume_children, p,
                                               BtreeIterFlags::empty());
        let ck = children_iter.peek_slot(t)?.expect("a slot always has a key");

        if fsck_err_on!(t, !ck.is::<Set>(),
                        subvol_children_not_set,
                        "subvolume not set in subvolume_children btree at {}:{}\n{}",
                        { p.inode }, { p.offset }, subvol.to_text(fs))? {
            t.bit_mod(Btree::subvolume_children, p, true)?;
        }
    }
    Ok(())
}

fn check_root_inode(t: &TransAttempt<'_>, subvol: &SubvolKey<'_, '_, '_, '_>,
                    node: &NodeKey<'_, '_, '_, '_>) -> Result<(), BchError> {
    let fs = t.fs();
    let id = subvol.pos().offset;
    let snapid = subvol.v().snapshot();

    let root = SubvolInum { subvol: id as u32, inum: subvol.v().inode.get() };
    match inode::peek(t, &mut BtreeIter::uninit(t.trans()), root, BtreeIterFlags::empty()) {
        Ok(mut inode) => {
            if fsck_err_on!(t, inode.bi_subvol as u64 != id, subvol_root_wrong_bi_subvol,
                            "subvol root {}:{} has wrong bi_subvol field: got {}, should be {id}\n{}\nsnapshot {snapid}: {}\n{}",
                            inode.bi_inum, inode.bi_snapshot, inode.bi_subvol,
                            subvol.to_text(fs), node.v(), inode)? {
                inode.bi_subvol = id as u32;
                inode.bi_snapshot = subvol.v().snapshot();
                inode::fsck_write(t, &mut inode)?;
            }
        }
        Err(e) if e.matches(Errno::ENOENT) => {
            if fsck_err!(t, subvol_to_missing_root,
                         "subvolume {id} points to missing subvolume root {}:{}",
                         root.inum, subvol.v().snapshot())? {
                let mut inode = InodeUnpacked::default();
                inode::init_early(fs, &mut inode);
                inode::init_late(fs, &mut inode, fs.current_time(), inode::Owner::ROOT,
                                 S_IFDIR | umode_t(0o700), dev_t::NONE, None);
                inode.bi_inum          = root.inum;
                inode.bi_snapshot      = subvol.v().snapshot();
                inode.bi_subvol        = id as u32;
                inode.bi_parent_subvol = subvol.v().fs_path_parent().get();
                inode::fsck_write(t, &mut inode)?;
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

fn check_master<'a, 't>(t: &'a TransAttempt<'t>, subvol: &mut SubvolKey<'_, '_, 'a, 't>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let id = subvol.pos().offset;

    if subvol.v().snap() {
        return Ok(());
    }

    let snapshot_root = fs.snapshots.root(subvol.v().snapshot());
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
        subvol.v_mut(t)?.set_snap(true);
    }
    Ok(())
}

fn check_subvol<'a, 't>(
    t:    &'a TransAttempt<'t>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
) -> Result<(), BchError> {
    let fs = t.fs();

    let Some(mut subvol) = CowKey::<Subvolume>::new(iter, k) else { return Ok(()) };
    let id = subvol.pos().offset;

    check_state(t, &mut subvol)?;

    if subvol.v().state_compat() == SubvolumeState::deleted {
        return Ok(());
    }

    check_creation_parent(t, &mut subvol)?;

    let mut snap_iter = BtreeIter::new(t, Btree::snapshots, pos(0, subvol.v().snapshot() as u64),
                                       BtreeIterFlags::INTENT);
    let (snap_iter, node_k) = match snap_iter.peek_slot_typed_shared::<Snapshot>(t) {
        Ok(r) => r,
        Err(e) if e.matches(Errno::ENOENT) => {
            let mut msg = fs.log().msg().notice();
            prt!(&mut msg, "subvolume points to missing snapshot\n{}\n", subvol.to_text(fs));
            passes::run_explicit(fs, &mut msg, RecoveryPass::reconstruct_snapshots,
                                 RunRecoveryPassFlags::empty())?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    let mut node = CowKey::<Snapshot>::new(snap_iter, node_k.into()).expect("a snapshot");

    refuse_unrepairable_node(t, &subvol, &node)?;

    if subvol.v().state_compat() == SubvolumeState::unlinked {
        t.commit_lazy(None, CommitFlags::NO_ENOSPC)?;
        return Err(t.close(CommitFlags::NO_ENOSPC, |trans|
            fs.log().err_msg(set_deleted(trans, id as u32), message!("deleting subvolume {id}"))));
    }

    check_node_live_and_ours(t, &subvol, &mut node)?;
    check_fs_path(t, &mut subvol)?;
    check_root_inode(t, &subvol, &node)?;
    check_master(t, &mut subvol)
}

fn check_subvols(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::subvolumes, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC,
                         |t, iter, k| check_subvol(t, iter, k))?;

    if !fs.flags.get(FsFlag::error) {
        passes::set_btree_clean(fs, Btree::subvolumes);
    }
    Ok(())
}

crate::recovery_pass!(check_subvols => check_subvols);

fn check_subvol_child(
    t:    &TransAttempt<'_>,
    iter: &BtreeIter<'_>,
    k:    BkeySC<'_>,
) -> Result<(), BchError> {
    let mut s_iter = BtreeIter::new(t, Btree::subvolumes, pos(0, k.k.p.offset),
                                    BtreeIterFlags::empty());
    let s = val(s_iter.peek_slot(t)?.expect("a slot always has a key"));

    if fsck_err_on!(t, s.is_none_or(|s| s.state_compat() != SubvolumeState::live ||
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

pub(crate) fn initialize(fs: &Fs) -> Result<(), BchError> {
    let mut root_tree = BkeyI::<SnapshotTree>::blank();
    root_tree.k.p.offset = 1;
    let v = &mut root_tree.v;
    v.master_subvol = (1u32).into();
    v.root_snapshot = (u32::MAX).into();

    let mut root_snapshot = BkeyI::<Snapshot>::blank();
    root_snapshot.k.p.offset = u32::MAX as u64;
    let v = &mut root_snapshot.v;
    v.flags  = Default::default();
    v.parent = 0.into();
    v.subvol = (BCACHEFS_ROOT_SUBVOL).into();
    v.tree   = (1u32).into();
    v.set_state(SnapshotState::live);

    let mut root_volume = BkeyI::<Subvolume>::blank();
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

fn fs_upgrade_for_subvolumes(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        let mut iter = BtreeIter::new(t, Btree::inodes,
                                      Bpos::new(0, BCACHEFS_ROOT_INO as u64, u32::MAX),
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
