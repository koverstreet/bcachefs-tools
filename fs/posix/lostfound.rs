// SPDX-License-Identifier: GPL-2.0

//! lost+found, and reattaching unreachable inodes in it.
//!
//! There's one lost+found per snapshot tree, in the tree's root snapshot, so
//! every branch inherits it. lookup_lostfound() finds it from a snapshot,
//! creating it if the tree has none or restoring its dirent where a snapshot
//! deleted it. reattach_inode() names an inode there - its number, or
//! "subvol-<n>" for a subvolume root - then points the descendant versions that
//! also need reattaching at the new dirent, and hides it from the rest.
//!
//! fsck-inject tests each path: creating vs restoring lost+found, adopting a
//! reattach dirent after a partial commit, a taken name, the descendant fixup.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, POS_MIN};
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags,
};
use crate::util::errno::Errno;
use crate::posix::inode::InodeUnpacked;
use crate::posix::dev::dev_t;
use crate::posix::mode::{umode_t, S_IFDIR};
use crate::posix::inode_format::{BCACHEFS_ROOT_INO, InodeFlags};
use crate::posix::str_hash::HashInfo;
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Snapshot, Subvolume};
use crate::snapshots::subvolume::SubvolInum;
use crate::posix::dirent::{self, DType, Dirent, DirentTarget, Dirents};
use crate::errcode::{Errcode, BchError, Found};
use crate::posix::{check_dirents, inode, namei, str_hash};
use crate::snapshots::{snapshot, subvolume};
use crate::util::{alloc::Vec, os_str::{OsStr, OsStrExt}, Printbuf, log::{LogLevel, LogMsg}};
use crate::message;
use core::ops::ControlFlow;
use crate::format::{Bpos, Btree, Whiteout};

const LOSTFOUND: &[u8] = b"lost+found";

const CREATE: (str_hash::SetFlags, UpdateTriggerFlags) =
    (str_hash::SetFlags::MUST_CREATE, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE);

/// The inode lost+found names in @root at @snapshot. Not a directory is an
/// error, not None: we'd fail to create one over it.
fn lostfound_dirent(
    t:         &TransAttempt<'_, '_>,
    root_hash: &HashInfo,
    root:      SubvolInum,
    snapshot:  u32,
) -> Result<Option<u64>, BchError> {
    let fs = t.fs();
    let mut iter = BtreeIter::uninit(t.trans());
    let Some(k) = str_hash::lookup_in_snapshot::<Dirents>(t, &mut iter, root_hash, root,
                                                           OsStr::from_bytes(LOSTFOUND),
                                                           BtreeIterFlags::empty(), snapshot)
        .found()? else { return Ok(None) };

    let d = Dirent::from(k);
    match d.target() {
        DirentTarget::Inode { inum, d_type: DType::dir } => Ok(Some(inum)),
        _ => {
            fs.log().err(message!("lost+found in snapshot {snapshot} is not a directory:\n  {}",
                                  k.to_text(fs)));
            Err(fs.err(Errcode::ENOENT_not_directory))
        }
    }
}

/// Any subvolume in @tree: master_subvol may have been deleted.
fn find_snapshot_tree_subvol(t: &TransAttempt<'_, '_>, tree: u32) -> Result<u32, BchError> {
    let mut iter = BtreeIter::new(t, Btree::snapshots, POS_MIN, BtreeIterFlags::empty());
    iter.for_each_norestart(t, |_, k| Ok(
        match k.arm::<Snapshot>().map(|k| k.v()) {
            Some(s) if s.tree.get() == tree && s.subvol.get() != 0 =>
                ControlFlow::Break(Some(s.subvol.get())),
            _ => ControlFlow::Continue(()),
        }))?
        .ok_or_else(|| t.fs().err(Errcode::ENOENT_no_snapshot_tree_subvol))
}

/// @msg goes out at err if this fails.
fn create_lostfound_dirent(
    t:          &TransAttempt<'_, '_>,
    msg:        &mut LogMsg<'_>,
    root_inum:  SubvolInum,
    root_inode: &mut InodeUnpacked,
    snapshot:   u32,
    inum:       u64,
    dir_offset: &mut u64,
) -> Result<(), BchError> {
    let r = dirent::create_snapshot(t, root_inum.subvol, snapshot, root_inode,
                                    OsStr::from_bytes(LOSTFOUND),
                                    DirentTarget::Inode { inum, d_type: DType::dir },
                                    dir_offset,
                                    CREATE.0, CREATE.1);
    match &r {
        Err(e) if !e.is_restart() => {
            write!(msg, "\nerror creating dirent: {}", e);
            msg.set_level(LogLevel::ERR);
        }
        _ => {}
    }
    r
}

/// Create lost+found in @snapshot, the snapshot tree's root.
fn create_lostfound(
    t:          &TransAttempt<'_, '_>,
    snapshot:   u32,
    root_inum:  SubvolInum,
    root_inode: &mut InodeUnpacked,
) -> Result<InodeUnpacked, BchError> {
    let fs = t.fs();

    let mut msg = fs.log().msg().notice();
    write!(msg, "creating ");
    namei::inum_to_path(t, root_inum, &mut msg)?;
    write!(msg, "/lost+found in subvol {} snapshot {snapshot}", root_inum.subvol);

    let mut lostfound = inode::init(fs, inode::Owner::ROOT, S_IFDIR | umode_t(0o700), dev_t::NONE,
                                    Some(root_inode));
    lostfound.bi_dir      = root_inode.bi_inum;
    lostfound.bi_snapshot = snapshot;

    let mut iter = BtreeIter::uninit(t.trans());
    inode::create(t, &mut iter, &mut lostfound, snapshot, namei::inodes_32bit(fs, root_inode))?;

    iter.set_snapshot(snapshot);
    iter.traverse(t)?;

    let inum = lostfound.bi_inum;
    create_lostfound_dirent(t, &mut msg, root_inum, root_inode, snapshot, inum,
                            &mut lostfound.bi_dir_offset)?;

    inode::write_flags(t, &mut iter, &mut lostfound, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    Ok(lostfound)
}

/// The tree has a lost+found but @snapshot deleted its dirent: give @snapshot a
/// new dirent for the same inode, in whatever slot the hash table picks, rather
/// than removing the whiteout. Different positions in different snapshots are
/// what a directory renamed after a snapshot has anyway.
fn restore_lostfound(
    t:             &TransAttempt<'_, '_>,
    snapshot:      u32,
    root_snapshot: u32,
    root_inum:     SubvolInum,
    root_inode:    &mut InodeUnpacked,
    inum:          u64,
) -> Result<InodeUnpacked, BchError> {
    let fs = t.fs();

    // Normally still visible here; if the directory was deleted rather than
    // unlinked, only in the root snapshot
    let mut r = fs.log().err_msg(
        match inode::find_by_inum_snapshot(t, inum, snapshot, BtreeIterFlags::empty()) {
            Err(e) if e.matches(Errno::ENOENT) =>
                inode::find_by_inum_snapshot(t, inum, root_snapshot, BtreeIterFlags::empty()),
            found => found,
        },
        message!("looking up lost+found inode {inum} in snapshot {snapshot} or {root_snapshot}"));
    let lostfound = r.as_mut()?; // not r?, which copies it: rust-lang/rust#42047

    let mut msg = fs.log().msg().notice();
    write!(msg, "restoring ");
    namei::inum_to_path(t, root_inum, &mut msg)?;
    write!(msg, "/lost+found in subvol {} snapshot {snapshot}: inode {inum}, deleted here, \
                 still in snapshot {root_snapshot}", root_inum.subvol);

    lostfound.bi_dir      = root_inode.bi_inum;
    lostfound.bi_snapshot = snapshot;

    create_lostfound_dirent(t, &mut msg, root_inum, root_inode, snapshot, inum,
                            &mut lostfound.bi_dir_offset)?;

    inode::fsck_write(t, lostfound)?;
    r
}

/// Written at @snapshot, not where the version it reads lives: that would give
/// the link to branches without a lost+found.
fn lostfound_dir_link(t: &TransAttempt<'_, '_>, dir_inum: u64, snapshot: u32)
    -> Result<(), BchError>
{
    let mut r = inode::find_by_inum_snapshot(t, dir_inum, snapshot, BtreeIterFlags::empty());
    let dir = r.as_mut()?; // not r?, which copies it: rust-lang/rust#42047
    inode::nlink_add(t, dir, 1)?;
    dir.bi_snapshot = snapshot;
    inode::fsck_write(t, dir)?;
    check_dirents::subdir_linked(t, dir_inum, snapshot)
}

/// @snapshot has no lost+found: the tree has none, or it was deleted here.
#[cold]
#[inline(never)]
fn create_or_restore_lostfound(
    t:          &TransAttempt<'_, '_>,
    tree:       u32,
    snapshot:   u32,
    root_inum:  SubvolInum,
    root_inode: &mut InodeUnpacked,
    root_hash:  &HashInfo,
) -> Result<InodeUnpacked, BchError> {
    let fs = t.fs();

    let st = snapshot::tree_lookup(t, tree)?;
    let tree_root = st.root_snapshot.get();

    let Ok(Some(root_snapshot)) = fs.snapshots.live_descendent(tree_root) else {
        fs.log().err(message!(
            "snapshot tree {tree} has no live snapshot, cannot create lost+found"));
        return Err(fs.err(Errcode::ENOENT_snapshot));
    };

    // One lost+found per tree works only if every branch inherits from where
    // it is
    if !snapshot::is_ancestor(t, snapshot, root_snapshot) {
        fs.log().err(message!(
            "lost+found for snapshot {snapshot} belongs in snapshot {root_snapshot}, \
             which it does not inherit from (snapshot tree {tree}, root snapshot {tree_root})"));
        return Err(fs.err(Errcode::snapshot_lostfound_unreachable));
    }

    // Hashing at root_snapshot with @snapshot's root_hash: check_dirents has
    // made every version's hash seed and type the same
    let (lostfound, dirent_snapshot) =
        match lostfound_dirent(t, root_hash, root_inum, root_snapshot)? {
            Some(inum) => (restore_lostfound(t, snapshot, root_snapshot, root_inum, root_inode,
                                             inum)?, snapshot),
            None => (create_lostfound(t, root_snapshot, root_inum, root_inode)?, root_snapshot),
        };

    lostfound_dir_link(t, root_inum.inum, dirent_snapshot)?;
    t.commit_lazy(None, CommitFlags::NO_ENOSPC)?;
    Ok(lostfound)
}

/// lost+found as @snapshot sees it, created if it doesn't exist.
fn lookup_lostfound(t: &TransAttempt<'_, '_>, snapshot: u32)
    -> Result<InodeUnpacked, BchError>
{
    let fs = t.fs();
    let tree = fs.snapshots.tree(snapshot);

    let subvolid = fs.log().err_msg(find_snapshot_tree_subvol(t, tree),
                                    message!("finding subvol associated with snapshot tree {tree}"))?;
    let subvol = fs.log().err_msg(subvolume::get_key(t, subvolid, false),
                                  message!("looking up subvol {subvolid} for snapshot {snapshot}"))?;

    let root_inum = SubvolInum { subvol: subvolid, inum: subvol.v.inode.get() };

    // The subvolume key's snapshot says whether the root inode is missing or
    // we're looking in the wrong place
    let mut r = fs.log().err_msg(
        inode::find_by_inum_snapshot(t, root_inum.inum, snapshot, BtreeIterFlags::empty()),
        message!("looking up root inode {} in snapshot {snapshot}, from\n  {}",
        root_inum.inum, (&subvol).to_text(fs)));
    let root_inode = r.as_mut()?; // not r?, which copies it: rust-lang/rust#42047

    let root_hash = str_hash::hash_info_init(fs, root_inode)?;

    let Some(inum) = fs.log().err_msg(lostfound_dirent(t, &root_hash, root_inum, snapshot),
                                      message!("looking up lost+found"))? else {
        // Commits, so this returns a restart
        return fs.log().err_msg(create_or_restore_lostfound(t, tree, snapshot, root_inum,
                                                            root_inode, &root_hash),
                                message!("getting lost+found for snapshot {snapshot}"));
    };

    // check_dirents has already run, dangling dirents shouldn't exist here
    fs.log().err_msg(
        inode::find_by_inum_snapshot(t, inum, snapshot, BtreeIterFlags::empty()),
        message!("looking up lost+found {inum}:{snapshot} in (root inode {}, snapshot root {})",
        root_inum.inum, fs.snapshots.root(snapshot)))
}

/// Whether @inode is unreachable and has to be reattached: no backpointer,
/// not unlinked, and not the root or an old version of a subvolume root.
/// @subvol_root: whether its inum is one, which an old version's bi_subvol
/// can't say - it may predate the subvolume, or fsck may have stripped it.
pub fn inode_should_reattach(inode: &InodeUnpacked, subvol_root: bool) -> bool {
    if inode.bi_inum == BCACHEFS_ROOT_INO as u64 && inode.bi_subvol == BCACHEFS_ROOT_SUBVOL {
        return false;
    }

    // A subvolume root has one dirent, in the parent subvolume, unversioned:
    // renamed after a snapshot, its old version is disconnected, as expected.
    // Taking a snapshot always rewrites the root inode, so a version with
    // has_child_snapshot is never the visible one. Reattached, it would go in
    // the lost+found of its own snapshot tree - inside itself.
    if subvol_root && inode.flag(InodeFlags::has_child_snapshot) {
        return false;
    }

    !inode.has_backpointer() && !inode.flag(InodeFlags::unlinked)
}

/// Hide the dirent at @d_pos from @snapshot, a descendant of its snapshot,
/// if it's visible there.
fn maybe_delete_dirent(t: &TransAttempt<'_, '_>, d_pos: Bpos, snapshot: u32)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::new(t, Btree::dirents,
                                  spos(d_pos.inode, d_pos.offset, snapshot),
                                  BtreeIterFlags::INTENT);
    let visible = iter.peek_slot(t)?.expect("a slot always has a key").k.p == d_pos;
    if !visible {
        return Ok(());
    }

    // Explicit: delete_at() needs need_whiteout_for_snapshot() to see the
    // uncommitted dirent, which iterators couldn't when this was written.
    // XXX: they can now - switch once fault injection covers this path.
    let whiteout = t.bkey_alloc_init::<Whiteout>(0, iter.pos())?;
    t.update(&iter, whiteout, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

/// Link @inode into lost+found.
pub fn reattach_inode(t: &TransAttempt<'_, '_>, inode: &mut InodeUnpacked)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let mut name = Printbuf::new();

    let mut dirent_snapshot = inode.bi_snapshot;
    if inode.bi_subvol != 0 {
        inode.bi_parent_subvol = BCACHEFS_ROOT_SUBVOL;

        t.bkey_get_mut::<Subvolume, _>(Btree::subvolumes,
                                       pos(0, inode.bi_subvol as u64),
                                       BtreeIterFlags::empty(),
                                       UpdateTriggerFlags::empty(),
                                       |s| Ok(s.v_mut().fs_path_parent = BCACHEFS_ROOT_SUBVOL.into()))?;

        dirent_snapshot = subvolume::__get_snapshot(t, inode.bi_parent_subvol, true)?;
        write!(name, "subvol-{}", inode.bi_subvol);
    } else {
        write!(name, "{}", inode.bi_inum);
    }

    let mut lostfound = lookup_lostfound(t, dirent_snapshot)?;
    fs.log().verbose(message!("got lostfound inum {}", lostfound.bi_inum));

    // The descendant fixup below commits in chunks, so a re-drive can find our
    // dirent already there: adopt it rather than create a second. A name taken
    // by something else - a file made in lost+found, an earlier repair's entry -
    // is skipped for "<name>.1", "<name>.2", ...: the same sequence every time,
    // so a re-drive finds what it made.
    let lostfound_hash = str_hash::hash_info_init(fs, &lostfound)?;

    let base = name;
    let mut adopted = false;
    let mut chosen = None;
    for i in 0..1000 {
        let mut probe = Printbuf::new();
        probe.write_bytes(base.as_bytes());
        if i > 0 {
            write!(probe, ".{i}");
        }

        let mut d_iter = BtreeIter::uninit(t.trans());
        let existing = str_hash::lookup_in_snapshot::<Dirents>(
            t, &mut d_iter, &lostfound_hash,
            SubvolInum { subvol: inode.bi_parent_subvol, inum: lostfound.bi_inum },
            probe.as_os_str(), BtreeIterFlags::empty(), dirent_snapshot).found()?;

        match existing {
            Some(k) if namei::dirent_points_to_inode(Dirent::from(k), inode) => {
                inode.bi_dir        = lostfound.bi_inum;
                inode.bi_dir_offset = k.k.p.offset;
                adopted = true;
            }
            Some(_) => continue,
            None    => {}
        }
        chosen = Some(probe);
        break;
    }

    let Some(name) = chosen else {
        fs.log().err(message!(
            "reattaching inode {}:{}: lost+found entries {base} through {base}.999 all taken",
            inode.bi_inum, inode.bi_snapshot));
        return Err(fs.err(Errcode::fsck_repair_unimplemented));
    };

    // Not is_dir(): a subvolume root's DT_SUBVOL dirent doesn't count towards
    // its parent's links
    if !adopted && inode.is_subdir_for_nlink() {
        inode::nlink_add(t, &mut lostfound, 1)?;
        check_dirents::subdir_linked(t, lostfound.bi_inum, dirent_snapshot)?;
    }

    // lost+found needs a version where the dirent goes, or the dirent is in a
    // snapshot its directory isn't: snapshot_key_missing_inode_snapshot.
    // lookup_lostfound() resolved it from dirent_snapshot: the version found
    // is there or in an ancestor.
    assert!(snapshot::is_ancestor(t, dirent_snapshot, lostfound.bi_snapshot));
    lostfound.bi_snapshot = dirent_snapshot;

    inode::fsck_write(t, &mut lostfound)?;

    if !adopted {
        inode.bi_dir = lostfound.bi_inum;

        let target = inode.dirent_target();
        fs.log().err_msg(
            dirent::create_snapshot(t, inode.bi_parent_subvol, dirent_snapshot, &lostfound,
                                    name.as_os_str(), target, &mut inode.bi_dir_offset,
                                    CREATE.0, CREATE.1),
            message!("error creating dirent"))?;
    }

    inode::fsck_write(t, inode)?;

    let mut path = Printbuf::new();
    namei::inum_snapshot_to_path(t, inode.bi_inum, inode.bi_snapshot, &mut path)?;
    if adopted {
        fs.log().verbose(message!("resuming reattach at {path}"));
    } else {
        fs.log().info(message!("reattached at {path}"));
    }

    // Descendant versions: point those that also need reattaching at the new
    // dirent, and hide it from the rest, and from where the inode's deleted
    if inode.bi_subvol != 0 || fs.snapshots.is_leaf(inode.bi_snapshot)? {
        return Ok(());
    }

    let mut whiteouts_done: Vec<u32> = Vec::new();
    let mut iter = BtreeIter::new(t, Btree::inodes,
                                  spos(0, inode.bi_inum, inode.bi_snapshot - 1),
                                  BtreeIterFlags::ALL_SNAPSHOTS | BtreeIterFlags::INTENT);
    while let Some(k) = iter.peek_prev_min(t, pos(0, inode.bi_inum))? {
        let id = k.k.p.snapshot;
        let mut child = k.arm::<inode::Inodes>().map(|k| inode::unpack(fs, k));

        // An update per version can overflow the transaction: commit as we go.
        // The restart re-drives us, the adopt path above resumes, and versions
        // already fixed are skipped below.
        t.commit_lazy_if_full(CommitFlags::NO_ENOSPC)?;

        let below = snapshot::is_ancestor(t, id, inode.bi_snapshot) &&
            !whiteouts_done.iter().any(|&w| snapshot::is_ancestor(t, id, w));

        // Deleted there: the dirent would name nothing (dirent_to_overwritten_inode)
        let mut hide = below && child.is_none();

        let child = child.as_mut().filter(|child| {
            below &&
            // Fixed by an earlier partial commit. Before inode_should_reattach():
            // with a backpointer, it would take the whiteout arm and dangle
            (child.bi_dir, child.bi_dir_offset) != (inode.bi_dir, inode.bi_dir_offset)
        });

        if let Some(child) = child {
            if inode_should_reattach(child, child.bi_subvol != 0) {
                iter.set_snapshot(id);
                child.bi_dir        = inode.bi_dir;
                child.bi_dir_offset = inode.bi_dir_offset;
                inode::write_flags(t, &mut iter, child,
                                   UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
            } else {
                hide = true;
            }
        }

        if hide {
            maybe_delete_dirent(t, spos(lostfound.bi_inum, inode.bi_dir_offset,
                                        dirent_snapshot), id)?;
            whiteouts_done.push(id)?;
        }

        if !iter.rewind() {
            break;
        }
    }

    Ok(())
}
