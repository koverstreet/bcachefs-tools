// SPDX-License-Identifier: GPL-2.0

//! check_dirents: every dirent belongs to a live directory in its snapshot,
//! sits where its hash says, and points at something that agrees with it - an
//! inode whose backpointer and type match, or for DT_SUBVOL a subvolume whose
//! root and fs_path_parent match. Each directory's subdirectories are counted
//! and checked against i_nlink as the walk leaves it - a directory the walk
//! finds a dirent in: an empty one's count is check_inodes'.
//!
//! @dir walks the directories in key order; @target is loaded per dirent with
//! the versions of its inode visible from it.
//!
//! The target must exist in an ancestor of the dirent's snapshot, so every
//! subvolume that sees the dirent sees the inode. One only in descendants gets
//! the dirent moved down to them - ahead of the walk, so the pass runs twice,
//! and a second pass that still finds work is an error. A target deleted in a
//! descendant, a whiteout there, gets the dirent whited out there too.
//!
//! Subdirectory counts are per dir walker entry, incremented as each DT_DIR
//! dirent commits; if the walker refetches partway through a directory, they're
//! recounted from the btree (recalculate_sums).

use crate::posix::{dirent_format, inode, namei, str_hash};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, BkeySC, POS_MIN};
use crate::util::vstructs::Validated;
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt,
    UpdateTriggerFlags,
};
use crate::posix::inode::InodeUnpacked;
use crate::posix::inode_format::BCACHEFS_ROOT_INO;
use crate::posix::str_hash::HashInfo;
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Subvolume, SubvolumeState};
use crate::snapshots::subvolume::SubvolInum;
use crate::posix::check::{self, InodeWalker, SnapshotsSeen};
use crate::posix::dirent::{self, DType, Dirent, DirentTarget, Dirents};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::init::progress::Progress;
use crate::snapshots::{snapshot, subvolume};
use crate::util::{Msg, Printbuf};
use crate::{message, prt, ratelimit, fsck_err, fsck_err_on, inode_fsck_err};
use core::ops::ControlFlow;
use crate::format::{Bpos, Btree, Whiteout};

struct CheckDirents<'f> {
    s:                SnapshotsSeen,
    dir:              InodeWalker,
    target:           InodeWalker,
    hash_info:        HashInfo<'f>,
    need_second_pass: bool,
}

// ---------------------------------------------------------------------------
// Subdirectory counts

/// The subdirectories of @inum as @snapshot sees them. In the caller's attempt,
/// a restart returned, not retried: a walk of its own would begin, retrying the
/// key even when the repair is declined (see check_dir_nlink()).
fn count_subdirs(t: &TransAttempt<'_>, inum: u64, snapshot: u32) -> Result<u64, BchError> {
    let mut subdirs = 0;
    let mut iter = BtreeIter::new(t, Btree::dirents, spos(inum, 0, snapshot),
                                  BtreeIterFlags::empty());

    iter.for_each_max_norestart(t, pos(inum, u64::MAX), |_, k| {
        if Dirent::new(k).is_some_and(|d| d.d_type() == DType::dir) {
            subdirs += 1;
        }
        Ok(())
    })?;

    Ok(subdirs)
}

/// Check one version of directory @inum, @i, against the subdirectories
/// counted for it - recounting from the btree if the count disagrees, or
/// is known to be partial (@recalculate_sums) - and repair i_nlink.
fn check_dir_nlink(
    t:                &TransAttempt<'_>,
    inum:             u64,
    recalculate_sums: bool,
    i:                &mut check::WalkerEntry,
) -> Result<(), BchError> {
    let fs = t.fs();

    if i.inode.bi_nlink as u64 == i.count {
        return Ok(());
    }

    let snapshot = i.inode.bi_snapshot;
    let count = count_subdirs(t, inum, snapshot)?;

    if !recalculate_sums && i.count != count {
        ratelimit!(fs.log()).err(message!(
            "fsck counted subdirectories wrong for inum {inum}:{snapshot}: got {} should be {count}",
            i.count));
    }
    i.count = count;

    if i.inode.bi_nlink as u64 == i.count {
        return Ok(());
    }

    let mut path = Printbuf::new();
    // For the message only. In the caller's attempt: beginning one retries the
    // key, and a declined repair would find the same count and begin another,
    // forever.
    if let Err(e) = namei::inum_snapshot_to_path(t, inum, snapshot, &mut path) {
        if e.is_restart() {
            return Err(e);
        }
    }

    if fsck_err!(t, inode_dir_wrong_nlink,
                 "directory with wrong i_nlink: got {}, should be {}\n{path}\n{}",
                 i.inode.bi_nlink, i.count, i.inode)? {
        // The walker learns the fix only with the write: a restart before
        // it, from the close's commit, leaves it to be found again
        return Err(t.close(CommitFlags::NO_ENOSPC, |trans| {
            i.inode.bi_nlink = i.count as u32;
            inode::fsck_write_inode(trans, &mut i.inode)
        }));
    }

    Ok(())
}

/// Check i_nlink of each version of the directory @w has walked against its
/// subdirectory count. A repair commits for itself, closing the attempt -
/// see check_subdir_dirents_count().
fn check_subdir_count_notnested(t: &TransAttempt<'_>, w: &mut InodeWalker)
    -> Result<(), BchError>
{
    let Some(inum) = w.cur_inum() else { return Ok(()) };
    let recalculate_sums = w.recalculate_sums();

    t.fs().log().err_fn(w.inodes_mut().iter_mut()
        .try_for_each(|i| check_dir_nlink(t, inum, recalculate_sums, i)))
}

/// check_subdir_count_notnested() from inside the commit loop. A repair
/// closes the attempt - committing what it queued, the fsck_err log entry
/// with it - to commit for itself, and the key is retried: the rerun finds
/// the versions already fixed, and goes on to the rest.
fn check_subdir_dirents_count(t: &TransAttempt<'_>, w: &mut InodeWalker) -> Result<(), BchError> {
    check_subdir_count_notnested(t, w)
}

/// A pass after this one gave directory @inum a subdirectory at @snapshot,
/// linking it in only @snapshot's version: check_nlinks recounts the rest.
pub fn subdir_linked(t: &TransAttempt<'_>, inum: u64, snapshot: u32) -> Result<(), BchError> {
    let fs = t.fs();

    if fs.snapshots.is_leaf(snapshot)? {
        return Ok(());
    }

    let mut dirs = fs.recovery.recount_subdirs.lock();
    if !dirs.contains(&inum) {
        dirs.push(inum)?;
    }
    Ok(())
}

/// The subdirectories of every version of directory @inum, counted as this
/// pass counts them - one walk of its dirents - and i_nlink set to match. For
/// subdir_linked()'s directories, whose versions it didn't link.
pub fn recount_subdirs(fs: &Fs, inum: u64) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut s = SnapshotsSeen::new();
    let mut dir = InodeWalker::new();

    // Not a committing walk: its commit, after the count, could restart and
    // count the key again
    let mut iter = BtreeIter::new(&trans, Btree::dirents, pos(inum, 0), BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_max(&trans, pos(inum, u64::MAX), |t, iter, k| {
        s.update(k.k.p.into())?;

        if k.is::<Whiteout>() || dir.walk(t, iter, k)?.is_none() {
            return Ok(());
        }

        if Dirent::new(k).is_some_and(|d| d.d_type() == DType::dir) {
            for i in dir.visible_mut(t, &s, k.k.p.snapshot) {
                i.count += 1;
            }
        }
        Ok(())
    })?;

    let recalculate_sums = dir.recalculate_sums();

    for i in dir.inodes_mut().iter_mut().filter(|i| !i.whiteout) {
        let snapshot = i.inode.bi_snapshot;
        // Refetched partway: count this one on its own
        let count = if recalculate_sums {
            trans.lockrestart_do(|t| count_subdirs(t, inum, snapshot))?
        } else {
            i.count
        };

        if i.inode.bi_nlink as u64 != count {
            fs.log().verbose(message!("directory {inum}:{snapshot}: i_nlink {} -> {count}, \
                                       for a subdirectory linked in above it",
                                      i.inode.bi_nlink));
            i.inode.bi_nlink = count as u32;
            inode::fsck_write_inode(&trans, &mut i.inode)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DT_SUBVOL dirents

/// A live subvolume whose snapshot is @snapshot or a descendant of it.
fn find_snapshot_subvol(t: &TransAttempt<'_>, snapshot: u32) -> Result<Option<u32>, BchError> {
    let mut iter = BtreeIter::new(t, Btree::subvolumes, POS_MIN, BtreeIterFlags::empty());

    iter.for_each_norestart(t, |_, k| Ok(
        match k.arm::<Subvolume>().map(|k| k.v()) {
            Some(s) if s.state_compat() == SubvolumeState::live &&
                       snapshot::is_ancestor(t, s.snapshot.get(), snapshot) =>
                ControlFlow::Break(Some(k.k.p.offset as u32)),
            _ => ControlFlow::Continue(()),
        }))
}

/// Whether the dirent at @d_pos is the one @snapshot sees at its position.
fn dirent_visible_from(t: &TransAttempt<'_>, d_pos: Bpos, snapshot: u32) -> Result<bool, BchError> {
    let mut iter = BtreeIter::new(t, Btree::dirents, spos(d_pos.inode, d_pos.offset, snapshot),
                                  BtreeIterFlags::empty());
    Ok(iter.peek_slot(t)?.expect("a slot always has a key").k.p == d_pos)
}

fn parent_named_by_root(t: &TransAttempt<'_>, root: Option<&InodeUnpacked>, d_pos: Bpos)
    -> Result<Option<u32>, BchError>
{
    let Some(root) = root.filter(|r| r.bi_parent_subvol != 0) else { return Ok(None) };

    let mut iter = BtreeIter::uninit(t.trans());
    let mut snapshot = root.bi_snapshot;
    let named = namei::inode_get_dirent(t, &mut iter, root, &mut snapshot).found()?
        .is_some_and(|d| d.k.p == d_pos);
    Ok(named.then_some(root.bi_parent_subvol))
}

fn set_dirent_parent_subvol<'t>(
    t:      &TransAttempt<'t>,
    iter:   &BtreeIter<'t>,
    k:      BkeySC<'_, dirent_format::Dirent<Validated>>,
    parent: u32,
) -> Result<(), BchError> {
    // The dirent is rewritten at its own position, which may be an interior
    // snapshot node - dirents in old snapshots need this repair too:
    let mut n = t.bkey_reassemble(k)?;
    n.v_mut().set_parent_subvol(parent);
    t.update(iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

/// The subvolume @k, a DT_SUBVOL dirent, lives in: it must exist and see the
/// dirent. Returns the subvolume, after any repair, or None if the dirent was
/// removed.
fn check_dirent_parent_subvol<'t>(
    t:      &TransAttempt<'t>,
    iter:   &BtreeIter<'t>,
    k:      BkeySC<'_, dirent_format::Dirent<Validated>>,
    parent: u32,
    root:   Option<&InodeUnpacked>,
) -> Result<Option<u32>, BchError> {
    let fs = t.fs();
    let d_snapshot = k.k.p.snapshot;

    let parent_snapshot = subvolume::find(t, parent).found()?.map(|s| s.snapshot());

    // The root subvolume always exists (check_root() recreates it): rewiring
    // around its absence would reparent the root's subvolume dirents onto
    // arbitrary subvolumes.
    if parent_snapshot.is_none() && parent == BCACHEFS_ROOT_SUBVOL {
        return Ok(Some(parent));
    }

    // Seen, not just an ancestor: a whiteout or a newer dirent between the two
    // hides it, and check_inodes, which looks the name up from the parent
    // (inode_get_dirent()), wouldn't find it.
    if let Some(s) = parent_snapshot {
        if snapshot::is_ancestor(t, s, d_snapshot) && dirent_visible_from(t, k.k.p.into(), s)? {
            return Ok(Some(parent));
        }

        // The parent exists and doesn't see it: a subvolume has the one dirent,
        // visible in its parent - rename and unlink delete it, never white it
        // out. If the subvolume's root names it, from a parent that sees it,
        // it's the subvolume's name with a wrong parent field. Otherwise it
        // isn't its name, and moving it to a subvolume that does see it would
        // make it one: it goes, and a subvolume with no other name is
        // reattached.
        let named_by_root = parent_named_by_root(t, root, k.k.p.into())?;

        if fsck_err!(t, dirent_not_visible_in_parent_subvol,
                     "dirent not visible from its parent subvolume (snapshot {s}): {}\n{}",
                     Msg(|out: &mut Printbuf| match named_by_root {
                         Some(p) => prt!(out, "its subvolume's root names it, its parent should be {p}"),
                         None    => prt!(out, "removing"),
                     }),
                     k.to_text(fs))? {
            match named_by_root {
                Some(p) => set_dirent_parent_subvol(t, iter, k, p)?,
                None    => dirent::fsck_remove(t, k.k.p.into())?,
            }
            return Ok(named_by_root);
        }
        return Ok(Some(parent));
    }

    let new_parent = find_snapshot_subvol(t, d_snapshot)?;

    if new_parent.is_none() && fs.btree_lost_data(Btree::subvolumes) {
        // No subvolume sees the dirent's snapshot - but we lost subvolumes,
        // so reconstruct the one it names:
        let root = check::reconstruct_subvol_root(t, d_snapshot, parent, None)?;
        check::reconstruct_subvol(t, d_snapshot, parent, root)?;
        return Ok(Some(parent));
    }

    // The parent is missing: move the dirent to a subvolume that sees it
    if !fsck_err!(t, dirent_to_missing_parent_subvol,
                  "dirent parent_subvol points to missing subvolume\n{}", k.to_text(fs))? {
        return Ok(Some(parent));
    }

    let Some(new_parent) = new_parent else {
        fs.log().err(message!("could not find a subvol for snapshot {d_snapshot}"));
        return Err(fs.err(Errcode::fsck_repair_unimplemented));
    };

    set_dirent_parent_subvol(t, iter, k, new_parent)?;

    // The fs_path_parent check next repairs the subvolume to agree with the dirent:
    // the one just written, or each fsck after moves one to match the other's
    // stale value.
    Ok(Some(new_parent))
}

fn check_dirent_to_subvol<'t>(
    t:      &TransAttempt<'t>,
    iter:   &BtreeIter<'t>,
    d:      Dirent<'_>,
    child:  u32,
    parent: u32,
) -> Result<(), BchError> {
    let k = d.k();
    let fs = t.fs();

    // Before the parent: a dirent to a missing subvolume goes, whatever its
    // parent - with both missing, there's no subvolume to move it to. A deleted
    // subvolume is a tombstone awaiting the sweep, missing as find_not_deleted_key() says:
    // else the dirent outlives it, and fsck stops converging once the sweep
    // removes it.
    let Some(s) = subvolume::find_not_deleted_key(t, child).found()? else {
        if inode_fsck_err!(t, k.k.p.into(), dirent_to_missing_subvol,
                           "dirent points to missing subvolume\n{}", k.to_text(fs))? {
            dirent::fsck_remove(t, k.k.p.into())?;
        }
        return Ok(());
    };

    let target_inum     = s.v.inode.get();
    let target_snapshot = s.v.snapshot.get();
    let root = inode::find_by_inum_snapshot(t, target_inum, target_snapshot, BtreeIterFlags::empty()).found()?;

    let Some(parent) = check_dirent_parent_subvol(t, iter, k, parent, root.as_ref())? else {
        return Ok(());
    };

    if s.v.fs_path_parent().get() != parent {
        let mut path = Printbuf::new();
        namei::inum_to_path(t, SubvolInum { subvol: child, inum: target_inum }, &mut path)?;

        if fsck_err!(t, subvol_fs_path_parent_wrong,
                     "subvol with wrong fs_path_parent, should be {parent}\n{path}\n{}",
                     (&s).to_text(fs))? {
            // grown to a whole subvolume: one from before fs_path_parent is
            // shorter than the field
            t.bkey_get_mut::<Subvolume, _>(Btree::subvolumes, pos(0, child as u64),
                                           BtreeIterFlags::CACHED, UpdateTriggerFlags::empty(), |n| {
                n.v_mut().fs_path_parent = parent.into();
                Ok(())
            })?;
        }
    }

    let Some(mut subvol_root) = root else {
        fs.log().err(message!("subvol {child} points to missing inode root {target_inum}"));
        return Err(fs.err(Errcode::fsck_repair_unimplemented));
    };

    if fsck_err_on!(t, parent != subvol_root.bi_parent_subvol, inode_bi_parent_wrong,
                    "subvol root {target_inum} has wrong bi_parent_subvol: got {}, should be {parent}",
                    subvol_root.bi_parent_subvol)? {
        subvol_root.bi_parent_subvol = parent;
        subvol_root.bi_snapshot      = target_snapshot;
        inode::fsck_write(t, &mut subvol_root)?;
    }

    namei::check_dirent_target(t, iter, d, &mut subvol_root, true)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Dirents to inodes

/// The target is missing but @inum has keys in @snapshot: offer to recreate it,
/// as what its keys say it was - or for xattrs, which don't say, as @d_type.
/// Xattrs count, or a file of only xattrs would lose its name. Whether the
/// repair was declined: the dirent is then left alone.
fn maybe_reconstruct_inum(
    t:        &TransAttempt<'_>,
    inum:     u64,
    snapshot: u32,
    d_type:   DType,
) -> Result<bool, BchError> {
    for (btree, type_) in [(Btree::extents, "reg"),
                           (Btree::dirents, "dir"),
                           (Btree::xattrs,  "with xattrs")] {
        let has_contents = {
            let mut iter = BtreeIter::new(t, btree, spos(inum, 0, snapshot), BtreeIterFlags::TRIM);
            iter.peek_max(t, pos(inum, u64::MAX))?.is_some()
        };
        if !has_contents {
            continue;
        }

        if !inode_fsck_err!(t, spos(0, inum, snapshot), missing_inode_with_contents,
                            "inode {inum}:{snapshot} type {type_} missing, but contents found: reconstruct?")? {
            return Ok(true);
        }

        check::reconstruct_inode(t, btree, snapshot, inum, Some(d_type))?;
        t.commit(None, CommitFlags::NO_ENOSPC)?;
        return Err(t.restart(Errcode::transaction_restart_commit));
    }

    Ok(false)
}

/// The dirent's target exists only in snapshots descending from the dirent's:
/// subvolumes in a sibling branch see the dirent and not the inode. Deleting
/// the dirent would orphan the inodes, so copy it down to each snapshot the
/// inode exists in, and delete the original.
fn move_dirent_to_inode_snapshots(
    t:  &TransAttempt<'_>,
    k:  BkeySC<'_>,
    st: &CheckDirents<'_>,
) -> Result<(), BchError> {
    for i in st.target.inodes() {
        t.commit_lazy_if_full(CommitFlags::NO_ENOSPC)?;

        let snapshot = i.inode.bi_snapshot;

        // The state firing this is unchanged by the copies: skip those already
        // committed, or a re-drive after a partial commit makes no progress
        let copied = {
            let mut probe = BtreeIter::new(t, Btree::dirents,
                                           spos(k.k.p.inode, k.k.p.offset, snapshot),
                                           BtreeIterFlags::empty());
            let old = probe.peek_slot(t)?.expect("a slot always has a key");
            old.k.p.snapshot == snapshot &&
                old.k.key_type() == k.k.key_type() &&
                old.val_bytes() == k.val_bytes()
        };
        if copied {
            continue;
        }

        let mut n = t.bkey_make_mut_noupdate(k)?;
        n.k_mut().p.snapshot = snapshot;
        t.insert(Btree::dirents, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    }

    // Delete with the hash info we already have - dirent::fsck_remove()
    // rederives it from the first inode version it finds:
    let mut del_iter = BtreeIter::new(t, Btree::dirents, k.k.p.into(), BtreeIterFlags::INTENT);
    del_iter.traverse(t)?;
    str_hash::delete_at::<Dirents>(t, &st.hash_info, &mut del_iter,
                                   UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

/// Returns whether the rest of the key is to be skipped.
fn check_dirent_to_inode<'t>(
    t:    &TransAttempt<'t>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
    inum: u64,
    st:   &mut CheckDirents<'_>,
) -> Result<bool, BchError> {
    let fs = t.fs();
    let d_snapshot = k.k.p.snapshot;

    st.target.get_visible(t, &st.s, inum)?;

    if st.target.inodes().is_empty() {
        let d_type = Dirent::new(k).expect("a dirent").d_type();
        if maybe_reconstruct_inum(t, inum, d_snapshot, d_type)? {
            return Ok(true);
        }
    }

    // The inode must exist in an ancestor of the dirent's snapshot, for every
    // subvolume that sees the dirent to see it: one only in descendants is
    // invisible from a sibling branch. Versions come newest snapshot first, from
    // the dirent's down, so an ancestor's is first.
    if let Some(first) = st.target.inodes().first() {
        if !snapshot::is_ancestor(t, d_snapshot, first.inode.bi_snapshot) &&
           inode_fsck_err!(t, k.k.p.into(), dirent_to_inode_in_descendant_snapshot,
                           "dirent with inode(s) only in descendant snapshots:\n{}", k.to_text(fs))? {
            move_dirent_to_inode_snapshots(t, k, st)?;
            // The copies are ahead of the walk: a second pass checks them,
            // and counts them in their directories.
            st.need_second_pass = true;
            return Ok(true);
        }
    }

    if st.target.inodes().is_empty() &&
       inode_fsck_err!(t, k.k.p.into(), dirent_to_missing_inode,
                       "dirent points to missing inode:\n{}", k.to_text(fs))? {
        dirent::fsck_remove(t, k.k.p.into())?;
    }

    let d_pos = k.k.p;
    let mut removed = false;
    for i in st.target.inodes_mut() {
        // One repair per snapshot version of the target inode, bounded only
        // by snapshot count. The re-drive converges: get_visible() rereads
        // the versions, and committed repairs no longer fire.
        t.commit_lazy_if_full(CommitFlags::NO_ENOSPC)?;
        check::own_version(t, &mut i.inode, d_snapshot);
        if !namei::check_dirent_target(t, iter, Dirent::new(k).expect("a dirent"), &mut i.inode, true)? {
            removed = true;
            break;
        }
    }

    // Removed, as one of a directory's two names: nothing to check the other
    // versions against, and none may go on pointing at it
    if removed {
        for i in st.target.inodes_mut().iter_mut()
            .filter(|i| (i.inode.bi_dir, i.inode.bi_dir_offset) == (d_pos.inode, d_pos.offset)) {
            check::own_version(t, &mut i.inode, d_snapshot);
            i.inode.clear_backpointer();
            inode::fsck_write(t, &mut i.inode)?;
        }
        return Ok(true);
    }

    for &snapshot in st.target.deletes() {
        if st.s.has_id(snapshot) {
            continue;
        }

        t.commit_lazy_if_full(CommitFlags::NO_ENOSPC)?;

        let mut delete_iter = BtreeIter::new(t, Btree::dirents,
                                             spos(k.k.p.inode, k.k.p.offset, snapshot),
                                             BtreeIterFlags::INTENT);

        // Still visible here? A re-drive after a partial commit must skip the
        // whiteouts already committed to make progress, and a dirent no longer
        // visible mustn't be reported again.
        let visible = delete_iter.peek_slot(t)?.expect("a slot always has a key");
        if !visible.is::<dirent_format::Dirent>() {
            continue;
        }
        let visible_pos = Bpos::from(visible.k.p);

        if inode_fsck_err!(t, visible_pos, dirent_to_overwritten_inode,
                           "dirent points to inode overwritten in snapshot {snapshot}:\n{}",
                           k.to_text(fs))? {
            str_hash::delete_at::<Dirents>(t, &st.hash_info, &mut delete_iter,
                                           UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
        }
    }

    Ok(false)
}

// ---------------------------------------------------------------------------

fn check_dirent<'t>(
    t:    &TransAttempt<'t>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
    st:   &mut CheckDirents<'t>,
) -> Result<(), BchError> {
    let fs = t.fs();

    if snapshot::check_key_has_snapshot(t, iter, k)? {
        return Ok(());
    }

    st.s.update(k.k.p.into())?;

    if k.is::<Whiteout>() {
        return Ok(());
    }

    // The walk has left the last directory: its subdirectory counts are done.
    if st.dir.cur_inum().is_some_and(|inum| inum != k.k.p.inode) {
        check_subdir_dirents_count(t, &mut st.dir)?;
    }

    let Some(w) = st.dir.walk(t, iter, k)? else { return Ok(()) };
    if w.first_this_inode {
        st.hash_info = str_hash::hash_info_init(fs, w.inode)?;
    }
    st.hash_info.cf_encoding = inode::cf_encoding(fs, w.inode);

    match str_hash::check_key::<Dirents>(t, Some(&mut st.s), &mut st.hash_info,
                                         k, &mut st.need_second_pass) {
        Ok(()) => {}
        // A casefold mismatch repair deletes the dirent and recreates it
        // where it hashes to: nothing more to check here.
        Err(e) if e.matches(Errcode::str_hash_key_repaired) => return Ok(()),
        Err(e) => {
            // A hash info repair leaves the walker's inodes - and hash_info,
            // initialized from them - stale:
            st.dir.invalidate();
            return Err(e);
        }
    }

    let Some(d) = Dirent::new(k) else { return Ok(()) };
    let d_snapshot = k.k.p.snapshot;
    // Key values aren't valid after a commit without revalidating:
    let have_dir = d.d_type() == DType::dir;

    match d.target() {
        DirentTarget::Subvol { child, parent } => check_dirent_to_subvol(t, iter, d, child, parent)?,
        DirentTarget::Inode { inum, .. } => {
            if check_dirent_to_inode(t, iter, k, inum, st)? {
                return Ok(());
            }
        }
    }

    t.commit(None, CommitFlags::NO_ENOSPC)?;

    if have_dir {
        for i in st.dir.visible_mut(t, &st.s, d_snapshot) {
            i.count += 1;
        }
    }

    Ok(())
}

fn check_dirents(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut st = CheckDirents {
        s:                SnapshotsSeen::new(),
        dir:              InodeWalker::new(),
        target:           InodeWalker::new(),
        hash_info:        ::pin_init::zeroed(),
        need_second_pass: false,
    };
    let mut did_second_pass = false;

    loop {
        let progress = Progress::recovery(fs, c"check_dirents", &[Btree::dirents], &[]);
        let mut iter = BtreeIter::new(&trans, Btree::dirents,
                                      pos(BCACHEFS_ROOT_INO as u64, 0),
                                      BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);

        iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
            progress.update(t, iter)?;
            check_dirent(t, iter, k, &mut st)
        })?;

        // The last directory's subdirectory counts, as in the loop, with the
        // restart it may end in retried here.
        trans.lockrestart_do(|t| check_subdir_dirents_count(t, &mut st.dir))?;

        // A directory that's become a file, or the reverse, may have been
        // counted in its parent before the walk got to it:
        st.need_second_pass |= st.dir.take_changed_inode_type();

        if !st.need_second_pass {
            return Ok(());
        }

        if did_second_pass {
            fs.log().err(message!("dirents not repairing"));
            return fs.throw(Errcode::EINVAL_dirents_not_repairing);
        }

        fs.log().info(message!("check_dirents requires second pass"));
        did_second_pass = true;
        st.need_second_pass = false;
    }
}

crate::recovery_pass!(check_dirents => check_dirents);
