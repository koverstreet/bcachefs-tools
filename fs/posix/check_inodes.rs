// SPDX-License-Identifier: GPL-2.0

//! check_inodes: each inode version on its own - that its fields agree with
//! each other and with what they point at, and that the flags caching facts
//! about other btrees (has_child_snapshot, has_inode_opts, the ACL flags) are
//! right. Repairs edit an unpacked copy, written once at the end.

use crate::os::posix_acl::AclType;
use crate::btree::bkey::{spos, BkeySC, POS_MIN};
use crate::btree::bkey::prelude::*;
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt,
};
use crate::posix::inode_format::InodeFlags;
use crate::posix::inode::InodeUnpacked;
use crate::posix::dev::dev_t;
use crate::posix::mode::{S_IFBLK, S_IFCHR};
use crate::snapshots::format::{BCACHEFS_GONE_SUBVOL, BCACHEFS_ROOT_SUBVOL, Snapshot, SnapshotState};
use crate::snapshots::subvolume::SubvolInum;
use crate::posix::{check, inode, inode_opts, namei, str_hash};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::{Fs, FsFlag};
use crate::init::progress::Progress;
use crate::snapshots::{snapshot, subvolume};
use crate::util::os_str::{OsStr, OsStrExt};
use crate::posix::xattr::{XattrType, self, Xattrs};
use crate::{message, fsck_err, fsck_err_on, inode_fsck_err};
use crate::posix::dirent::{self, Dirent};
use core::fmt;
use crate::format::{Bpos, Btree, Set};

struct CheckInodes {
    /// The oldest version the current key sees: check_inode_versions() holds
    /// every version to it.
    snapshot_root: InodeUnpacked,
}

/// The dirent @u names must exist and name @u back. Whether @u changed.
fn check_inode_dirent_inode(t: &TransAttempt<'_>, u: &mut InodeUnpacked) -> Result<bool, BchError> {
    let fs = t.fs();
    let pos = spos(0, u.bi_inum, u.bi_snapshot);

    let mut snapshot = u.bi_snapshot;
    let mut dirent_iter = BtreeIter::uninit(t.trans());
    let d = namei::inode_get_dirent(t, &mut dirent_iter, u, &mut snapshot).found()?;
    let points = d.is_some_and(|k| namei::dirent_points_to_inode(Dirent::new(k).expect("a dirent"), u));

    if !points && u.bi_subvol != 0 && u.flag(InodeFlags::has_child_snapshot) {
        // An old version of a renamed subvolume root has no dirent, as
        // expected: the rename can't clear arbitrarily many old backpointers
        u.clear_backpointer();
        return Ok(true);
    }

    let mut changed = false;

    let repair = match d {
        None =>
            inode_fsck_err!(t, pos, inode_points_to_missing_dirent,
                            "inode points to missing dirent\n{u}")?,
        Some(k) if !points =>
            inode_fsck_err!(t, pos, inode_points_to_wrong_dirent,
                            "{}", namei::dirent_inode_mismatch(fs, k, u))?,
        Some(_) => false,
    };
    if repair {
        // check_dirents sets it again if a dirent points here;
        // check_unreachable_inodes reattaches it if none does
        u.clear_backpointer();
        changed = true;
    }

    if let Some(k) = d {
        if points &&
           fsck_err_on!(t, u.flag(InodeFlags::unlinked), inode_unlinked_but_has_dirent,
                        "inode unlinked but has dirent\n{u}\n{}", k.to_text(fs))? {
            // A dirent points here, so the unlinked flag is wrong, and
            // clearing it is the whole repair: nlink becomes 1 (check_nlinks
            // recounts hardlinks), and the trigger drops the deleted_inodes
            // entry
            u.set_flag(InodeFlags::unlinked, false);
            changed = true;
        }
    }

    Ok(changed)
}

/// Whether the inode at @pos is on the deleted_inodes list.
fn on_deleted_list(t: &TransAttempt<'_>, pos: Bpos) -> Result<bool, BchError> {
    let mut iter = BtreeIter::new(t, Btree::deleted_inodes, pos, BtreeIterFlags::empty());
    Ok(iter.peek_slot(t)?.is_some_and(|k| k.is::<Set>()))
}

/// What the has_*_acl flags record.
fn has_xattr_type(t: &TransAttempt<'_>, u: &InodeUnpacked, ty: XattrType)
    -> Result<bool, BchError>
{
    let hash = str_hash::hash_info_init(t.fs(), u)?;
    let key = xattr::XattrKey { ty, name: OsStr::from_bytes(b"") };
    let mut iter = BtreeIter::uninit(t.trans());

    Ok(str_hash::lookup_in_snapshot::<Xattrs>(t, &mut iter, &hash,
                                              SubvolInum { subvol: 0, inum: u.bi_inum },
                                              &key, BtreeIterFlags::empty(), u.bi_snapshot)
       .found()?.is_some())
}

/// A snapshot node, or that there isn't one, for messages.
struct MaybeSnapshot<'a>(Option<&'a Snapshot>);

impl fmt::Display for MaybeSnapshot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(s) => write!(f, "{s}"),
            None    => f.write_str("(missing)"),
        }
    }
}

/// The subvolume must exist and point back at this inode, at a snapshot that
/// sees this version. Whether @u changed.
///
/// Only for a version at a leaf. bi_subvol at an interior node means something
/// only as seen through a leaf, and that's checked from the subvolume's side:
/// check_subvol() looks the root inode up in the subvolume's own snapshot,
/// which finds the visible version wherever it is (subvol_root_wrong_bi_subvol).
/// A version no subvolume sees is history, and may be stale: taking a snapshot
/// writes the new subvolume's root at its own leaf and leaves the source's
/// where it was, at what is now an interior node - which stays interior when
/// the source is deleted, if it has other descendants. A subvolume key that
/// went missing is reconstructed by check_snapshots(), from the leaf snapshot
/// that still names it.
fn check_inode_subvol(
    t:     &TransAttempt<'_>,
    pos:   Bpos,
    u:     &mut InodeUnpacked,
) -> Result<bool, BchError> {
    let fs = t.fs();

    let subvol   = subvolume::find_not_deleted(t, u.bi_subvol).found()?;
    let snapshot = snapshot::lookup(t, u.bi_snapshot).found()?;

    // Reconstruct a missing subvolume if the subvolumes btree lost data, or if
    // the live snapshot this inode is at backrefs the same subvolume: two keys
    // agree, only the subvolume is gone. Not if the snapshot is will_delete:
    // that's a deletion in flight, which reconstructing would revert. Anything
    // else strips the reference, below.
    let snapshot_agrees = snapshot.as_ref().is_some_and(|s| {
        s.state_compat() == SnapshotState::live &&
            s.subvol.get() == u.bi_subvol
    });

    if subvol.is_none() && (fs.btree_lost_data(Btree::subvolumes) || snapshot_agrees) {
        let root = check::reconstruct_subvol_root(t, pos.snapshot(), u.bi_subvol, Some(u.bi_inum))?;
        check::reconstruct_subvol(t, pos.snapshot(), u.bi_subvol, root)?;
        return Ok(false);
    }

    // No exemption for a missing subvolume: an unlinked one still resolves, and
    // a tombstone's snapshot is will_delete, which we never get here for. Left
    // alone, check_unreachable_inodes() fails on an orphan whose bi_subvol
    // points nowhere (field report, 2026-07-21).
    //
    // Except the root subvolume, which always exists (check_root() recreates
    // it): stripping bi_subvol would reattach the root directory in lost+found.
    if subvol.is_none() && u.bi_subvol == BCACHEFS_ROOT_SUBVOL {
        return Ok(false);
    }

    let snap = MaybeSnapshot(snapshot.as_ref());
    let repair = match subvol {
        None =>
            fsck_err!(t, inode_bi_subvol_missing,
                      "inode bi_subvol points to missing subvolume {}\n{u}\nsnapshot {}: {snap}",
                      u.bi_subvol, u.bi_snapshot)?,
        Some(s) =>
            fsck_err_on!(t,
                         s.inode.get() != u.bi_inum ||
                         !snapshot::is_ancestor(t, s.snapshot.get(), pos.snapshot()),
                         inode_bi_subvol_wrong,
                         "inode points to subvol {}, but subvol points to {}:{}\n{u}\nsnapshot {}: {snap}",
                         u.bi_subvol, s.inode.get(), s.snapshot.get(),
                         u.bi_snapshot)?,
    };
    if !repair {
        return Ok(false);
    }

    u.bi_subvol        = 0;
    u.bi_parent_subvol = 0;
    Ok(true)
}

/// An unlinked directory is allowed if it's an unlinked subvolume's root -
/// the snapshot sweep deletes its contents - or empty: rmdir'd, and still open
/// or not yet reaped, on the deleted list like any unlinked file. Non-empty is
/// damage: clear the flag, so check_unreachable_inodes() reattaches it. Whether
/// @u changed.
fn check_unlinked_dir(
    t:     &TransAttempt<'_>,
    pos:   Bpos,
    u:     &mut InodeUnpacked,
) -> Result<bool, BchError> {
    if u.is_subvolume_root() && subvolume::is_unlinked(t, u.bi_subvol)? {
        return Ok(false);
    }

    match dirent::empty_dir_snapshot(t, pos.offset, 0, pos.snapshot()) {
        Ok(()) => return Ok(false),
        Err(e) if e.matches(Errcode::ENOTEMPTY_dir_not_empty) => {}
        Err(e) => return Err(e),
    }

    if !inode_fsck_err!(t, pos, inode_dir_unlinked_but_not_empty,
                        "dir unlinked but not empty\n{u}")? {
        return Ok(false);
    }

    u.set_flag(InodeFlags::unlinked, false);
    Ok(true)
}

fn check_empty_dir_nlink(
    t:     &TransAttempt<'_>,
    pos:   Bpos,
    u:     &mut InodeUnpacked,
) -> Result<bool, BchError> {
    match dirent::empty_dir_snapshot(t, pos.offset, 0, pos.snapshot()) {
        Ok(()) => {}
        Err(e) if e.matches(Errcode::ENOTEMPTY_dir_not_empty) => return Ok(false),
        Err(e) => return Err(e),
    }

    if !inode_fsck_err!(t, pos, inode_dir_wrong_nlink,
                        "empty directory with subdirectory count {}\n{u}", u.bi_nlink)? {
        return Ok(false);
    }

    u.bi_nlink = 0;
    Ok(true)
}

/// The device a device inode names, if its bi_dev is in userspace's encoding:
/// copy_fs and fusemount wrote st_rdev and FUSE's rdev as they came, before
/// they converted. Of those, a number with a major below 4096 and a minor
/// below 256 is major 0 as ours - which no device node is - so it's known by
/// that; one with a bigger minor can't be told from a real number.
fn rdev_in_user_encoding(u: &InodeUnpacked) -> Option<dev_t> {
    let ty = u.bi_mode.file_type();
    let rdev = u.rdev();
    ((ty == S_IFCHR || ty == S_IFBLK) && rdev != dev_t::NONE && rdev.major() == 0)
        .then(|| dev_t::from_user(rdev.to_disk() as u64))
}

fn write_if_changed(
    t:       &TransAttempt<'_>,
    u:       &mut InodeUnpacked,
    changed: bool,
) -> Result<(), BchError> {
    if !changed {
        return Ok(());
    }
    let fs = t.fs();
    fs.log().err_msg(inode::fsck_write(t, u), message!("in fsck updating inode"))
}

/// The snapshot versions of an inum agree on what's the inum's, not the
/// version's: its hash info, and whether it's a subvolume root. Each version
/// is checked against its snapshot root, the oldest version it descends from.
/// Whether @u, at a leaf if @leaf, changed.
fn check_inode_versions(
    t:    &TransAttempt<'_>,
    u:    &mut InodeUnpacked,
    leaf: bool,
    st:   &mut CheckInodes,
) -> Result<bool, BchError> {
    if st.snapshot_root.bi_inum != u.bi_inum ||
       !snapshot::is_ancestor(t, u.bi_snapshot, st.snapshot_root.bi_snapshot) {
        st.snapshot_root = inode::find_oldest_snapshot(t, u.bi_inum, u.bi_snapshot)?;
    }
    let root = &mut st.snapshot_root;

    if u.bi_hash_seed != root.bi_hash_seed ||
       u.str_hash() != root.str_hash() {
        str_hash::repair_inode_hash_info(t, u, root)?;
    }

    // Leaves say whether it's a subvolume root: check_subvol() and
    // check_inode_subvol() hold them to the subvolumes btree. What disagrees
    // with them is an old version an older fsck stripped, when its subvolume
    // was deleted - so of two versions that disagree, the one that says no is
    // wrong, unless it's a leaf.
    if (u.bi_subvol != 0) == (root.bi_subvol != 0) {
        return Ok(false);
    }

    if u.bi_subvol != 0 {
        // Ancestors have higher IDs: the snapshot root is repaired when the
        // walk gets to it, against this. Not written from here - the walk
        // wouldn't see the write.
        root.bi_subvol = BCACHEFS_GONE_SUBVOL;
        return Ok(false);
    }

    if leaf ||
       !fsck_err!(t, inode_snapshot_subvol_root_mismatch,
                  "inum {}: old version in snapshot {} of a subvolume root has bi_subvol 0\n{u}\n\
                   marking it as one whose subvolume is gone",
                  u.bi_inum, u.bi_snapshot)? {
        return Ok(false);
    }

    u.bi_subvol = BCACHEFS_GONE_SUBVOL;
    Ok(true)
}

fn check_inode<'t>(
    t:    &TransAttempt<'t>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
    st:   &mut CheckInodes,
) -> Result<(), BchError> {
    let fs = t.fs();

    if snapshot::check_key_has_snapshot(t, iter, k)? {
        return Ok(());
    }

    let Some(k) = k.arm::<inode::Inodes>() else {
        return Ok(());
    };

    let pos = Bpos::from(k.k.p);
    let mut u = inode::unpack(fs, k);
    assert_eq!(u.bi_snapshot, pos.snapshot());

    let mut changed = false;

    // First: the rest - and the passes after - read bi_subvol, and a leaf's is
    // what says whether the inum is a subvolume root
    let leaf = fs.snapshots.is_leaf(pos.snapshot())?;
    if u.bi_subvol != 0 && leaf {
        changed |= check_inode_subvol(t, pos, &mut u)?;
    }

    // After the leaf check, whose answer it carries to the old versions above;
    // before the backpointer check, which exempts an old version of a root
    changed |= check_inode_versions(t, &mut u, leaf, st)?;

    // ENOENT: a disconnected inode, which a later pass fixes
    fs.log().err_msg(namei::check_inode_has_case_insensitive(t, &mut u, &mut changed)
                     .found(), message!("check_inode_has_case_insensitive()"))?;

    // Before the backpointer check: the dirent is looked up through
    // bi_parent_subvol, and a bogus one makes a good backpointer look broken.
    if fsck_err_on!(t, u.bi_parent_subvol != 0 &&
                    (u.bi_subvol == 0 || u.bi_subvol == BCACHEFS_ROOT_SUBVOL),
                    inode_bi_parent_nonzero,
                    "inode has nonzero bi_parent_subvol but is not a subvolume root\n{u}")? {
        u.bi_parent_subvol = 0;
        changed = true;
    }

    if u.has_backpointer() {
        changed |= check_inode_dirent_inode(t, &mut u)?;
    }

    if u.is_dir() && u.flag(InodeFlags::unlinked) {
        changed |= check_unlinked_dir(t, pos, &mut u)?;
    }

    if u.is_dir() && u.bi_nlink != 0 {
        changed |= check_empty_dir_nlink(t, pos, &mut u)?;
    }

    if fsck_err_on!(t, u.is_dir() && u.bi_size != 0, inode_dir_has_nonzero_i_size,
                    "directory with nonzero i_size\n{u}")? {
        u.bi_size = 0;
        changed = true;
    }

    if let Some(rdev) = rdev_in_user_encoding(&u) &&
       fsck_err!(t, inode_rdev_user_encoding,
                 "device inode's number {} is in userspace's encoding: should be {rdev}\n{u}",
                 u.rdev())? {
        u.bi_dev = rdev.to_disk();
        changed = true;
    }

    let has_child = inode::has_child_snapshots(t, pos)?;
    if fsck_err_on!(t, has_child != u.flag(InodeFlags::has_child_snapshot),
                    inode_has_child_snapshots_wrong,
                    "inode has_child_snapshots flag wrong (should be {})\n{u}", has_child as u32)? {
        u.set_flag(InodeFlags::has_child_snapshot, has_child);
        changed = true;
    }

    // An unlinked subvolume root is the subvolume path's to delete - its
    // deleted_inodes entry has delete_dead_inodes() finish it - not the inode
    // reaper's
    if inode::to_delete(u.flags()) && !u.is_subvolume_root() {
        if !fs.flags.get(FsFlag::started) {
            // Offline, only make sure it's on the deleted list: a logged
            // operation may still refer to it - a crash mid-truncate of an open
            // unlinked file - so delete_dead_inodes runs after logged ops
            // resume. (The online arm isn't reached: check_inodes isn't
            // PASS_ONLINE.)
            if fs.snapshots.is_leaf(pos.snapshot()).unwrap_or(true) &&
               !on_deleted_list(t, pos)? &&
               fsck_err!(t, unlinked_inode_not_on_deleted_list,
                         "inode unlinked, but not on deleted list\n{u}")? {
                t.bit_mod_buffered(Btree::deleted_inodes, pos, true)?;
            }
        } else if !crate::posix::inode_cache::or_descendents_is_open(t, pos)? &&
                  fsck_err!(t, inode_unlinked_and_not_open,
                            "inode unlinked and not open\n{u}")? {
            return Err(t.close(CommitFlags::NO_ENOSPC, |trans|
                fs.log().err_msg(inode::rm_snapshot(trans, u.bi_inum, pos.snapshot()),
                                 message!("in fsck deleting inode"))));
        }
    }

    let has_opts = u.has_opts();
    if fsck_err_on!(t, u.flag(InodeFlags::has_inode_opts) != has_opts,
                    inode_has_inode_opts_flag_wrong,
                    "inode has_inode_opts flag wrong, should be {}\n{u}", has_opts as u32)? {
        u.set_flag(InodeFlags::has_inode_opts, has_opts);
        changed = true;
    }

    // After the flag check: the flag gates the walk
    inode_opts::check_propagated(t, &u)?;

    // Only flag set, xattr missing: a lookup per flagged inode, which are
    // rare. Flag clear with an xattr - which breaks get_acl()'s short
    // circuit - is check_xattrs'.
    for acl in AclType::ALL {
        if u.flag(acl.inode_flag()) &&
           fsck_err_on!(t, !has_xattr_type(t, &u, acl.xattr_type())?, (acl.flag_wrong()),
                        "inode has BCH_INODE_has_{}_acl set but no acl xattr\n{u}", acl.name())? {
            u.set_flag(acl.inode_flag(), false);
            changed = true;
        }
    }

    let cur_seq = fs.journal_cur_seq();
    if fsck_err_on!(t, u.bi_journal_seq > cur_seq, inode_journal_seq_in_future,
                    "inode journal seq in future (currently at {cur_seq})\n{u}")? {
        u.bi_journal_seq = cur_seq;
        changed = true;
    }

    write_if_changed(t, &mut u, changed)
}

fn check_inodes(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let progress = Progress::recovery(fs, c"check_inodes", &[Btree::inodes], &[]);
    let mut st = CheckInodes {
        snapshot_root: Default::default(),
    };

    let mut iter = BtreeIter::new(&trans, Btree::inodes, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);

    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
        progress.update(t, iter)?;
        check_inode(t, iter, k, &mut st)
    })
}

crate::recovery_pass!(check_inodes => check_inodes);
