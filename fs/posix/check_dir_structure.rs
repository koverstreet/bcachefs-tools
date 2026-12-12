// SPDX-License-Identifier: GPL-2.0

//! check_subvolume_structure and check_directory_structure: earlier passes
//! fixed every other connectivity problem, so what's left is part of the tree
//! looping back on itself, or a subvolume whose path up doesn't reach the
//! root. The repair for both cuts the loop - removes the dirent naming it - and
//! reattaches in lost+found.
//!
//! Subvolumes walk their fs_path_parent chain to the root subvolume
//! (subvol_loop, subvol_unreachable); directories walk their backpointers to a
//! subvolume root (dir_loop).
//!
//! bi_depth makes the directory walk cheap: if every directory is deeper than
//! its parent, every chain decreases to a root, so each directory only checks
//! its own edge. One whose parent isn't shallower walks to the root, and the
//! path is renumbered after. Sound, because a loop has an edge that doesn't
//! decrease, and the walk from its child goes around and sees the repeat.
//!
//! Renumbering commits per inode in nested transactions - a path needn't fit
//! in one - which silently drops anything the outer attempt queued: nothing
//! may be queued on a path that renumbers. Today the walk only reads, and
//! repairs return before it.

use crate::data_structures::dst_room::Cursor;
use crate::posix::{dirent_format, inode, lostfound, namei};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, BkeySC, POS_MIN, SPOS_MAX};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt,
};
use crate::util::errno::Errno;
use crate::posix::inode_format::InodeFlags;
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Subvolume, SubvolumeState};
use crate::snapshots::subvolume::SubvolInum;
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::init::progress::Progress;
use crate::snapshots::subvolume;
use crate::posix::dirent::{self, Dirent};
use crate::posix::inode::{Inodes, InodeUnpacked};
use crate::util::{alloc::Vec, Printbuf};
use crate::{message, here, inode_fsck_err, prt};
use crate::format::Btree;

/// @k: a dirent, from a dirent lookup.
fn dirent_points_to_inode(
    fs:    &Fs,
    k:     BkeySC<'_>,
    inode: &mut InodeUnpacked,
) -> Result<(), BchError> {
    let d = Dirent::new(k).expect("dirent lookups only return dirents");

    if namei::dirent_points_to_inode(d, inode) {
        return Ok(());
    }

    fs.log().warn(message!("{}", namei::dirent_inode_mismatch(fs, k, inode)));
    fs.throw(Errcode::ENOENT_dirent_doesnt_match_inode)
}

fn remove_backpointer(
    t:     &TransAttempt<'_>,
    inode: &mut InodeUnpacked,
) -> Result<(), BchError> {
    if !inode.has_backpointer() {
        return Ok(());
    }

    let mut snapshot = inode.bi_snapshot;
    let mut iter = BtreeIter::uninit(t.trans());

    // For a subvolume root, a missing parent subvolume reads as ENOENT here, like
    // a missing dirent - what reattach_subvol() is for. Nothing to remove is
    // success: the caller reattaches next.
    let Some(k) = namei::inode_get_dirent(t, &mut iter, inode, &mut snapshot).found()? else {
        return Ok(());
    };

    dirent_points_to_inode(t.fs(), k, inode)?;
    dirent::fsck_remove(t, k.k.p.into())
}

/// @root: the subvolume and its root inode.
fn reattach_subvol(t: &TransAttempt<'_>, root: SubvolInum) -> Result<(), BchError> {
    let fs = t.fs();

    let mut r = inode::find_by_inum_trans(t, root, here!());
    let inode = r.as_mut()?; // not r?, which copies it: rust-lang/rust#42047

    let ret = remove_backpointer(t, inode);
    if !matches!(&ret, Err(e) if e.matches(Errno::ENOENT)) {
        fs.log().err_msg(ret, message!("removing dirent"))?;
    }
    ret?;

    fs.log().err_msg(lostfound::reattach_inode(t, inode),
                     message!("reattaching inode {}", inode.bi_inum))
}

fn check_subvol_path(t: &TransAttempt<'_>, k: BkeySC<'_>) -> Result<(), BchError> {
    let fs = t.fs();

    let Some(start_sv) = subvolume::val(k) else {
        return Ok(());
    };

    // Unlinking zeroes fs_path_parent: a subvolume on its way to deletion has
    // no path by design, and isn't ours to reattach.
    if start_sv.state_compat() != SubvolumeState::live {
        return Ok(());
    }

    let mut subvol_path: Vec<u32> = Vec::new();
    let mut parent_iter = BtreeIter::new(t, Btree::subvolumes, POS_MIN,
                                         BtreeIterFlags::empty());

    let start = SubvolInum {
        subvol: k.k.p.offset as u32,
        inum:   start_sv.inode.get(),
    };

    // A copy: from the second step on the key is parent_iter's, whose unpacked
    // header looking up the parent overwrites
    let mut cur = BkeyBuf::from_key(k);

    loop {
        let s = BkeySC::from(&cur);
        let sv = subvolume::val(s).expect("cur only ever holds subvolume keys");

        if s.k.p.offset == BCACHEFS_ROOT_SUBVOL as u64 {
            return Ok(());
        }

        subvol_path.push(s.k.p.offset as u32)?;

        let root = SubvolInum { subvol: s.k.p.offset as u32, inum: sv.inode.get() };

        inode::find_by_inum_trans(t, root, here!()).as_ref()?; // not ?: rust-lang/rust#42047

        let parent = sv.fs_path_parent.get();
        let inode_pos = spos(0, sv.inode.get(), sv.snapshot.get());

        if subvol_path.contains(&parent) {
            let mut buf = Printbuf::new();
            write!(buf, "subvolume loop: ");
            namei::inum_to_path(t, start, &mut buf)?;

            if inode_fsck_err!(t, inode_pos, subvol_loop, "{}", buf)? {
                return reattach_subvol(t, root);
            }
            return Ok(());
        }

        parent_iter.set_pos(pos(0, parent as u64));
        match parent_iter.peek_slot(t)? {
            Some(pk) if pk.is::<Subvolume>() => {
                cur.set(pk).unwrap_or_else(|e| panic!("a key, in a BkeyBuf: {e}"));
            }
            _ => {
                if inode_fsck_err!(t, inode_pos, subvol_unreachable,
                                   "unreachable subvolume {}", s.to_text(fs))? {
                    return reattach_subvol(t, root);
                }
                return Ok(());
            }
        }
    }
}

fn check_subvolume_structure(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let progress = Progress::recovery(fs, c"check_subvolume_structure",
                                      &[Btree::subvolumes], &[]);

    let mut iter = BtreeIter::new(&trans, Btree::subvolumes, POS_MIN,
                                  BtreeIterFlags::PREFETCH);

    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC,
        |t, iter, k| {
            progress.update(t, iter)?;
            check_subvol_path(t, k)
        })
}

fn bi_depth_renumber_one(
    t:         &TransAttempt<'_>,
    inum:      u64,
    snapshot:  u32,
    new_depth: u32,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, snapshot),
                                  BtreeIterFlags::empty());

    let Some(k) = iter.peek_slot(t)?.and_then(|k| k.arm::<Inodes>()) else {
        return Err(Errcode::ENOENT_inode.into());
    };

    let mut inode = inode::unpack(fs, k);

    if inode.bi_depth != new_depth {
        inode.bi_depth = new_depth;
        inode::fsck_write(t, &mut inode)?;
        t.commit(None, CommitFlags::empty())?;
    }

    Ok(())
}

fn bi_depth_renumber(
    t:                &TransAttempt<'_>,
    path:             &[u64],
    snapshot:         u32,
    new_bi_depth:     u32,
) -> Result<(), BchError> {
    let fs = t.fs();

    // A nested attempt that restarted returns transaction_restart_nested, so the
    // outer one retries too
    path.iter().rev().zip(new_bi_depth..).try_for_each(|(&inum, depth)| {
        fs.log().err_fn(t.nested(|t| bi_depth_renumber_one(t, inum, snapshot, depth)))
    })
}

fn check_path_loop(t: &TransAttempt<'_>, inode_k: BkeySC<'_, Inodes>) -> Result<(), BchError> {
    let fs = t.fs();
    let mut path: Vec<u64> = Vec::new();
    let mut snapshot = inode_k.k.p.snapshot;
    let mut redo_bi_depth = false;
    let mut min_bi_depth = u32::MAX;

    let start = inode_k.k.p;

    let mut inode = inode::unpack(fs, inode_k);

    // At a redundant interior node delete_dead_snapshots will collapse, walk in
    // the live descendant's view: an interrupted collapse moved the dirents and
    // parents down there, and a half-moved dirent would read as unreachable.
    // No-op on a healthy fs.
    if let Some(terminal) = fs.snapshots.redundant_interior(snapshot) {
        snapshot = terminal;
    }

    // Not all_snapshots: the parent we want is the one visible in @snapshot,
    // and a filtered iterator looks in the snapshot it was initialized with -
    // set_pos() keeps it.
    let mut inode_iter = BtreeIter::new(t, Btree::inodes, spos(0, 0, snapshot),
                                        BtreeIterFlags::empty());

    // After check_dirents, a missing dirent or backpointer is
    // check_unreachable_inodes'
    while inode.bi_subvol == 0 && inode.has_backpointer() {
        let mut dirent_iter = BtreeIter::new(t, Btree::dirents,
                                             spos(inode.bi_dir, inode.bi_dir_offset, snapshot),
                                             BtreeIterFlags::empty());

        if let Err(e) = dirent_iter.peek_slot_typed::<dirent_format::Dirent>(t) {
            if !e.matches(Errno::ENOENT) {
                return Err(e);
            }

            // The dirent is gone, and the name with it, but bi_dir says which directory:
            // print its path. A restart propagates to the commit loop, unprinted.
            let mut msg = fs.log().msg();
            write!(msg, "unreachable inode, naming dirent missing; was in directory ");
            if let Err(e) = namei::inum_snapshot_to_path(t, inode.bi_dir, snapshot, &mut msg) {
                msg.set_suppressed(true);
                return Err(e);
            }
            msg.newline();
            prt!(msg, "{}", inode);
            return Err(e);
        }

        path.push(inode.bi_inum)?;

        inode_iter.set_pos(spos(0, inode.bi_dir, snapshot));
        // Should have been caught in dirents pass
        let parent_inode = fs.log().err_msg(match inode_iter.peek_slot(t) {
            Ok(k) => k.and_then(|k| k.arm::<Inodes>()).map(|k| inode::unpack(fs, k))
                .ok_or(Errcode::ENOENT_inode.into()),
            Err(e) => Err(e),
        }, message!("error looking up parent directory"))?;

        min_bi_depth = parent_inode.bi_depth;

        // Depths decrease towards the root, so a shallower parent means the
        // rest of the path has been checked - unless this walk has already
        // crossed a depth that's wrong. Around a loop the depths can't all
        // decrease, so trusting them past a wrong one always stops the walk
        // before it comes back around.
        if !redo_bi_depth &&
            parent_inode.bi_depth < inode.bi_depth &&
            min_bi_depth < u16::MAX as u32
        {
            break;
        }

        inode = parent_inode;
        redo_bi_depth = true;

        if path.contains(&inode.bi_inum) {
            let mut buf = Printbuf::new();
            write!(buf, "directory structure loop in snapshot {}: ", snapshot);

            namei::inum_snapshot_to_path(t, start.offset, start.snapshot, &mut buf)?;

            if fs.opts().verbose() {
                buf.newline();
                for i in path.iter() {
                    write!(buf, "{} ", i);
                }
            }

            if inode_fsck_err!(t, spos(0, inode.bi_inum, inode.bi_snapshot), dir_loop,
                               "{}", buf)? {
                fs.log().err_msg(remove_backpointer(t, &mut inode), message!("removing dirent"))?;

                // Done with this path: it was a loop, there are no depths
                // along it to renumber - and on error or restart, nothing more
                // may run in this transaction.
                return fs.log().err_msg(lostfound::reattach_inode(t, &mut inode),
                                        message!("reattaching inode {}", inode.bi_inum));
            }

            break;
        }
    }

    if inode.bi_subvol != 0 {
        min_bi_depth = 0;
    }

    if redo_bi_depth {
        return bi_depth_renumber(t, &path, snapshot, min_bi_depth);
    }

    Ok(())
}

/// Check for directory loops.
fn check_directory_structure(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::inodes, SPOS_MAX,
        BtreeIterFlags::INTENT | BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);

    iter.for_each_reverse_commit(&trans, POS_MIN, None,
        CommitFlags::NO_ENOSPC,
        |t, _, k| {
            let Some(k) = k.arm::<Inodes>().filter(|k| k.mode().is_dir()) else {
                return Ok(());
            };

            // check_inodes has already stripped BCH_INODE_unlinked from every
            // directory but the root of an unlinked subvolume, and a subvolume
            // root ends every walk - so skipping these can't hide a directory
            // loop:
            if k.flags().contains(InodeFlags::unlinked) {
                return Ok(());
            }

            check_path_loop(t, k)
        })
}

crate::recovery_pass!(check_subvolume_structure => check_subvolume_structure);
crate::recovery_pass!(check_directory_structure => check_directory_structure);
