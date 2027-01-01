// SPDX-License-Identifier: GPL-2.0

//! Names and the inodes they name (fs/namei.c): create, link, unlink and
//! rename - each a dirent and the inodes on both sides of it, updated
//! together in one transaction - walking from an inode back up to its path,
//! and fsck's check that a dirent and the inode it names agree.
//!
//! Every inode keeps a backpointer to a dirent naming it - (bi_dir,
//! bi_dir_offset), cleared when that dirent goes - and the walk up to the
//! root goes through those. A directory has exactly one name; a file may
//! have as many as its link count. A subvolume's root is named in its
//! parent subvolume, by a DT_SUBVOL dirent naming the subvolume, and
//! doesn't count towards its parent directory's link count
//! (is_subdir_for_nlink()).
//!
//! BCH_INODE_has_case_insensitive is set on every directory with a
//! casefolded directory below it, up to the root - for overlayfs, which
//! refuses a casefolded lower layer. Making or moving a directory propagates
//! it up; fsck checks it.
//!
//! On the inodes in memory - InodeInfo's, both builds': the kernel's VFS
//! ops and FUSE's - each op takes the update locks of the inodes it changes,
//! runs its transaction, and brings the VFS's inodes up to date with what it
//! wrote. Lookup writes nothing, unless a dirent and its inode disagree,
//! which it repairs. The inodes they return come from the inode cache. A
//! create's VFS part - the LSMs' labels - runs in its transaction, before the
//! commit; with a umask it gets ACLs as POSIX has them (acl::create_acls()).
//! A symlink is made unlinked, its target written, then linked: never a
//! symlink with no target.
//!
//! A link count or depth that's wrong is fsck's to repair, and must not be a
//! panic here: link counts saturate and schedule the repair
//! (inode::nlink_add()), depths wrap, as C's did.

use crate::os::posix_acl::AclType;
use crate::posix::acl;
use cstruct_macros::stable_enum;
use crate::btree::bkey::{pos, spos, BkeySC};
use crate::btree::bkey::prelude::*;
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt,
    UpdateTriggerFlags,
};
use crate::data::reconcile::format::ExtentReconcile;
use crate::posix::{dirent_format, inode, str_hash};
use crate::posix::dirent_format::DType;
use crate::posix::inode::{InodeUnpacked, Owner};
use crate::posix::dev::dev_t;
use crate::posix::mode::umode_t;
use crate::posix::inode_format::{BCACHEFS_ROOT_INO, InodeFlags};
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Subvolume};
use crate::snapshots::subvolume::SubvolInum;
use crate::posix::dirent::{self, Dirent, DirentTarget, Dirents, RenameMode};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::init::error::{count_fsck_err, id};
use crate::posix::inode_opts::{reinherit_attrs, InodeOptChange};
use crate::snapshots::subvolume;
use crate::util::{alloc::{self, Vec}, errno::Errno, os_str::{OsStr, OsStrExt}, Printbuf, ToText};
use crate::types::Biased;
use crate::{fs_inconsistent, fsck_err, fsck_err_on, prt};
use core::ops::ControlFlow;
use crate::format::{Bpos, Btree, MetadataVersion};
use crate::btree::iter::CommitOpts;
use crate::init::{passes::{RecoveryPass, RunRecoveryPassFlags}, passes};
use crate::os::iattr::{ATTR_CTIME, ATTR_MTIME, ATTR_SIZE};
use crate::posix::inode_info::{InodeInfo, InodeInfoFlag, InodeRef, ThisVfs, VfsCache};
use crate::posix::mode::{S_IFCHR, S_IFLNK, S_IRWXUGO, WHITEOUT_MODE};
use crate::os::bio::io_buf;
use crate::posix::quota::{self, QuotaAcctMode, QuotaWarnings};
use crate::posix::quota_format::QuotaTypes;

/// create_trans()'s flags.
#[stable_enum(closed)]
#[mask(CreateFlags: u32)]
#[repr(u32)]
pub enum CreateFlag {
    TMPFILE = 0,
    SUBVOL = 1,
    SNAPSHOT = 2,
    SNAPSHOT_RO = 3,
}

pub(crate) fn subvol_inum_eq(l: SubvolInum, r: SubvolInum) -> bool {
    l.subvol == r.subvol && l.inum == r.inum
}

fn is_root(inode: &InodeUnpacked) -> bool {
    inode.bi_subvol == BCACHEFS_ROOT_SUBVOL && inode.bi_inum == BCACHEFS_ROOT_INO as u64
}

/// The directory @inode, which is @inum, is named in: in the parent
/// subvolume, for a subvolume's root.
pub fn parent_inum(inum: SubvolInum, inode: &InodeUnpacked) -> SubvolInum {
    SubvolInum {
        subvol: if inode.bi_parent_subvol != 0 { inode.bi_parent_subvol } else { inum.subvol },
        inum:   inode.bi_dir,
    }
}

/// Whether @dir's new inodes go below 2^32: its own inodes_32bit, else the
/// filesystem's.
pub(crate) fn inodes_32bit(fs: &Fs, dir: &InodeUnpacked) -> bool {
    dir.opts.inodes_32bit.get().unwrap_or_else(|| fs.opts().inodes_32bit.get())
}

// ── Create, link, unlink, rename ─────────────────────────────────────────

/// Create @name in directory @dir, an inode of @mode - filled in from @owner,
/// @rdev, and its parent - or, with SNAPSHOT, a snapshot of subvolume
/// @snapshot_src, its root found if @snapshot_src.inum is 0. SUBVOL makes the
/// new directory a subvolume's root, SNAPSHOT_RO the snapshot read-only, and
/// TMPFILE gives the inode no name - @name is None then, and only then.
///
/// @dir_u and @new_inode are read and returned; @new_subvol is @dir's
/// subvolume, or the new one if one's created.
#[allow(clippy::too_many_arguments)]
pub fn create_trans(
    t:                &TransAttempt<'_>,
    dir:              SubvolInum,
    dir_u:            &mut InodeUnpacked,
    new_inode:        &mut InodeUnpacked,
    new_subvol:       &mut Subvolume,
    name:             Option<&OsStr>,
    owner:            Owner,
    mut mode:         umode_t,
    rdev:             dev_t,
    umask:            Option<umode_t>,
    mut snapshot_src: SubvolInum,
    mut flags:        CreateFlags,
) -> Result<Option<acl::NewAcls>, BchError> {
    let fs = t.fs();
    let mut dir_iter = BtreeIter::uninit(t.trans());
    let mut inode_iter = BtreeIter::uninit(t.trans());
    let now = fs.current_time();

    *new_subvol = subvolume::lookup_live(t, dir.subvol)?;
    if new_subvol.ro() {
        return fs.throw(Errcode::erofs_create_subvol_ro);
    }

    let mut dir_snapshot = new_subvol.snapshot();
    let mut child_snapshot = dir_snapshot;

    inode::peek_snapshot_into(t, &mut dir_iter, dir, dir_snapshot, BtreeIterFlags::INTENT, dir_u)?;

    let acls = match umask {
        Some(umask) if !flags.contains(CreateFlags::SNAPSHOT) => Some(acl::create_acls(t, dir, dir_u, &mut mode, umask)?),
        _ => None,
    };

    if !flags.contains(CreateFlags::SNAPSHOT) {
        // Normal create path - allocate a new inode:
        inode::init_late(fs, new_inode, now, owner, mode, rdev, Some(dir_u));

        if flags.contains(CreateFlags::TMPFILE) {
            new_inode.set_flag(InodeFlags::unlinked, true);
        }

        if let Some(acls) = &acls {
            if acls.access.is_some() {
                new_inode.set_flag(InodeFlags::has_access_acl, true);
            }
            if acls.default.is_some() {
                new_inode.set_flag(InodeFlags::has_default_acl, true);
            }
        }

        inode::create(t, &mut inode_iter, new_inode, dir_snapshot, inodes_32bit(fs, dir_u))?;

        snapshot_src = SubvolInum::default();
    } else {
        // Creating a snapshot - we're not allocating a new inode, but we do
        // have to look up the root inode of the subvolume we're snapshotting
        // and update it (in the new snapshot):
        if snapshot_src.inum == 0 {
            // Inode wasn't specified, just snapshot:
            let s = subvolume::lookup_live(t, snapshot_src.subvol)?;
            snapshot_src.inum = s.inode.get();
        }

        inode::peek_into(t, &mut inode_iter, snapshot_src, BtreeIterFlags::INTENT, new_inode)?;

        // Not a subvolume root?
        if new_inode.bi_subvol != snapshot_src.subvol {
            return Err(fs.err(Errcode::EINVAL_snapshot_not_subvol_root));
        }

        flags |= CreateFlags::SUBVOL;
    }

    let mut dir_target = DirentTarget::Inode { inum: new_inode.bi_inum, d_type: mode.d_type() };

    if flags.contains(CreateFlags::SUBVOL) {
        let created = subvolume::create(t, new_inode.bi_inum, dir.subvol,
                                        snapshot_src.subvol,
                                        flags.contains(CreateFlags::SNAPSHOT_RO))?;
        child_snapshot = created.snapshot;
        *new_subvol    = created.v;

        new_inode.bi_parent_subvol = dir.subvol;
        new_inode.bi_subvol        = created.subvol;
        dir_target                 = DirentTarget::Subvol { child: created.subvol,
                                                            parent: dir.subvol };

        dir_snapshot = subvolume::lookup_live(t, dir.subvol)?.snapshot();

        dir_iter.set_snapshot(dir_snapshot);
        dir_iter.traverse(t)?;
    }

    if let Some(acls) = &acls {
        // In the new subvolume, if one was made:
        let new_inum = SubvolInum {
            subvol: if flags.contains(CreateFlags::SUBVOL) {
                new_inode.bi_subvol
            } else {
                dir.subvol
            },
            inum:   new_inode.bi_inum,
        };

        if acls.default.is_some() {
            acl::set_acl_trans(t, new_inum, new_inode, acls.default.as_deref(), AclType::Default)?;
        }
        if acls.access.is_some() {
            acl::set_acl_trans(t, new_inum, new_inode, acls.access.as_deref(), AclType::Access)?;
        }
    }

    if !flags.contains(CreateFlags::TMPFILE) {
        let name = name.expect("create_trans: no name, and not CreateFlags::TMPFILE");

        inode::nlink_add(t, dir_u, new_inode.is_subdir_for_nlink() as i32)?;
        dir_u.bi_mtime = now;
        dir_u.bi_ctime = now;

        let mut dir_offset = 0;
        dirent::create_snapshot(t, dir.subvol, dir_snapshot, dir_u, name, dir_target, &mut dir_offset,
                                str_hash::SetFlags::MUST_CREATE,
                                UpdateTriggerFlags::empty())?;
        inode::write(t, &mut dir_iter, dir_u)?;

        new_inode.bi_dir        = dir_u.bi_inum;
        new_inode.bi_dir_offset = dir_offset;
    }

    if mode.is_dir() {
        let subvol = if new_inode.bi_subvol != 0 { new_inode.bi_subvol } else { dir.subvol };
        let inum = SubvolInum { subvol, inum: new_inode.bi_inum };
        maybe_propagate_has_case_insensitive(t, inum, new_inode)?;
    }

    if mode.is_dir() && new_inode.bi_subvol == 0 {
        new_inode.bi_depth = dir_u.bi_depth.wrapping_add(1);
    }

    inode_iter.clear_flags(BtreeIterFlags::ALL_SNAPSHOTS);
    inode_iter.set_snapshot(child_snapshot);

    inode_iter.traverse(t)?;
    inode::write(t, &mut inode_iter, new_inode)?;
    Ok(acls)
}

/// Link inode @inum into directory @dir as @name - not across subvolumes,
/// or into a directory whose options it would have to take on. @dir_u and
/// @inode_u are read and returned.
pub fn link_trans(
    t:       &TransAttempt<'_>,
    dir:     SubvolInum,
    dir_u:   &mut InodeUnpacked,
    inum:    SubvolInum,
    inode_u: &mut InodeUnpacked,
    name:    &OsStr,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut dir_iter = BtreeIter::uninit(t.trans());
    let mut inode_iter = BtreeIter::uninit(t.trans());
    let now = fs.current_time();
    let mut dir_offset = 0;

    if dir.subvol != inum.subvol {
        return fs.throw(Errcode::EXDEV_link_cross_subvol);
    }
    subvolume::is_ro_trans(t, dir.subvol)?;

    inode::peek_into(t, &mut inode_iter, inum, BtreeIterFlags::INTENT, inode_u)?;

    inode_u.bi_ctime = now;
    inode::nlink_inc(t, inode_u)?;

    inode::peek_into(t, &mut dir_iter, dir, BtreeIterFlags::INTENT, dir_u)?;

    if reinherit_attrs(inode_u, dir_u) {
        return fs.throw(Errcode::EXDEV_link_reinherit_attrs);
    }

    dir_u.bi_mtime = now;
    dir_u.bi_ctime = now;

    let target = DirentTarget::Inode { inum: inum.inum, d_type: inode_u.bi_mode.d_type() };
    dirent::create(t, dir, dir_u, name, target, &mut dir_offset, str_hash::SetFlags::MUST_CREATE,
                   UpdateTriggerFlags::empty())?;

    inode_u.bi_dir        = dir.inum;
    inode_u.bi_dir_offset = dir_offset;

    inode::write(t, &mut dir_iter, dir_u)?;
    inode::write(t, &mut inode_iter, inode_u)
}

/// The VFS asked to unlink @wanted as @name, and @name names @got: the
/// dcache and the btree disagree, and neither can be trusted - go emergency
/// read-only, and say so with @wanted's path.
#[cold]
fn report_bad_unlink(
    t:      &TransAttempt<'_>,
    wanted: SubvolInum,
    got:    SubvolInum,
    name:   &OsStr,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut msg = fs.log().msg();

    writeln!(msg, "vfs did bad unlink: wanted inum {}:{}, got {}:{}",
             wanted.subvol, wanted.inum, got.subvol, got.inum);
    writeln!(msg, "vfs d_name {:?}", name);
    write!(msg, "path ");

    inum_to_path(t, wanted, &mut msg)?;
    fs.emergency_read_only(&mut msg);

    let log = count_fsck_err(fs, id::vfs_unlink_got_wrong_inum, &mut msg);
    msg.set_suppressed(!log);
    Ok(())
}

/// The guts of an unlink.
#[allow(clippy::too_many_arguments)]
pub fn __unlink_trans<'t>(
    t:               &TransAttempt<'t>,
    dir_iter:        &mut BtreeIter<'t>,
    dir_u:           &mut InodeUnpacked,
    dir_hash:        &str_hash::HashInfo<'_>,
    dirent_iter:     &mut BtreeIter<'t>,
    inode:           SubvolInum,
    inode_iter:      &mut BtreeIter<'t>,
    inode_u:         &mut InodeUnpacked,
    deleting_subvol: bool,
    snapshot:        u32,
) -> Result<(), BchError> {
    let fs = t.fs();
    let now = fs.current_time();

    if !deleting_subvol && inode_u.is_dir() {
        dirent::empty_dir_snapshot(t, inode.inum, inode.subvol, snapshot)?;
    }

    if deleting_subvol && inode_u.bi_subvol == 0 {
        return Err(fs.err(Errcode::ENOENT_not_subvol));
    }

    // Recursive subvolume destroy not allowed (yet?)
    if inode_u.bi_subvol != 0 {
        subvolume::require_no_children(t, inode_u.bi_subvol)?;
    }

    if deleting_subvol || inode_u.bi_subvol != 0 {
        subvolume::unlink(t, inode_u.bi_subvol)?;

        // No dirent will ever point at this inode again - deletion belongs
        // to the subvolume path, though: the inode reaper keys off
        // is_subvolume_root() to leave it alone.
        inode_u.set_flag(InodeFlags::unlinked, true);

        // If we're deleting a subvolume, we need to really delete the
        // dirent, not just emit a whiteout in the current snapshot:
        let k = dirent_iter.peek_slot(t)?.expect("a slot always has a key");
        let k_snapshot = k.k.p.snapshot;

        dirent_iter.set_snapshot(k_snapshot);
        dirent_iter.traverse(t)?;
    } else {
        inode::nlink_dec(t, inode_u);
    }

    let dirent_pos = dirent_iter.pos();
    if inode_u.bi_dir        == dirent_pos.inode &&
       inode_u.bi_dir_offset == dirent_pos.offset {
        inode_u.clear_backpointer();
    }

    dir_u.bi_mtime   = now;
    dir_u.bi_ctime   = now;
    inode_u.bi_ctime = now;
    inode::nlink_add(t, dir_u, -(inode_u.is_subdir_for_nlink() as i32))?;

    str_hash::delete_at::<Dirents>(t, dir_hash, dirent_iter,
                                   UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    inode::write(t, dir_iter, dir_u)?;
    inode::write(t, inode_iter, inode_u)
}

#[allow(clippy::too_many_arguments)]
pub fn unlink_trans<'t>(
    t:               &TransAttempt<'t>,
    dir:             SubvolInum,
    dir_u:           &mut InodeUnpacked,
    inode:           SubvolInum,
    inode_u:         &mut InodeUnpacked,
    name:            &OsStr,
    deleting_subvol: bool,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut dir_iter = BtreeIter::uninit(t.trans());
    let mut dirent_iter = BtreeIter::uninit(t.trans());
    let mut inode_iter = BtreeIter::uninit(t.trans());

    let snapshot = if !deleting_subvol {
        subvolume::is_ro_trans(t, dir.subvol)?
    } else {
        subvolume::lookup_live(t, dir.subvol)?.snapshot()
    };

    inode::peek_snapshot_into(t, &mut dir_iter, dir, snapshot, BtreeIterFlags::INTENT, dir_u)?;

    let dir_hash = str_hash::hash_info_init(fs, dir_u)?;

    let inum = dirent::lookup_snapshot(t, &mut dirent_iter, dir, snapshot, &dir_hash, name,
                                       BtreeIterFlags::INTENT)?;

    if (inode.subvol != 0 || inode.inum != 0) && !subvol_inum_eq(inode, inum) {
        report_bad_unlink(t, inode, inum, name)?;
    }

    inode::peek_into(t, &mut inode_iter, inum, BtreeIterFlags::INTENT, inode_u)?;

    __unlink_trans(t, &mut dir_iter, dir_u, &dir_hash, &mut dirent_iter,
                   inum, &mut inode_iter, inode_u, deleting_subvol, snapshot)
}

/// Subvolume @subvol's path in the filesystem now starts in subvolume
/// @new_parent.
fn subvol_update_parent(t: &TransAttempt<'_>, subvol: u32, new_parent: u32)
    -> Result<(), BchError>
{
    t.bkey_get_mut::<Subvolume, _>(Btree::subvolumes, pos(0, subvol as u64),
                                   BtreeIterFlags::CACHED, UpdateTriggerFlags::empty(),
                                   |s| Ok(s.v_mut().fs_path_parent = new_parent.into()))
}

/// Rename @src_name in directory @src_dir to @dst_name in @dst_dir - for
/// BCH_RENAME_OVERWRITE replacing what's there, for BCH_RENAME_EXCHANGE
/// swapping the two. The directories and inodes are read and returned;
/// @dst_dir_u isn't touched if it's the same directory.
///
/// An inode moved to another directory takes on its options, and if that
/// changes what its data should be, @src_opt_change and @dst_opt_change say
/// so: their finish(), after the commit, acts on them.
#[allow(clippy::too_many_arguments)]
pub fn rename_trans(
    t:              &TransAttempt<'_>,
    src_dir:        SubvolInum,
    src_dir_u:      &mut InodeUnpacked,
    dst_dir:        SubvolInum,
    dst_dir_u:      &mut InodeUnpacked,
    src_inode_u:    &mut InodeUnpacked,
    dst_inode_u:    &mut InodeUnpacked,
    src_name:       &OsStr,
    dst_name:       &OsStr,
    mode:           RenameMode,
    src_opt_change: &mut InodeOptChange,
    dst_opt_change: &mut InodeOptChange,
) -> Result<(), BchError> {
    use crate::posix::dirent::RenameMode::*;

    let fs = t.fs();
    let mut src_dir_iter = BtreeIter::uninit(t.trans());
    let mut dst_dir_iter = BtreeIter::uninit(t.trans());
    let mut src_inode_iter = BtreeIter::uninit(t.trans());
    let mut dst_inode_iter = BtreeIter::uninit(t.trans());
    let now = fs.current_time();
    let same_dir = subvol_inum_eq(dst_dir, src_dir);

    // The destination directory - the source directory, if they're the
    // same: C aliased the two pointers.
    macro_rules! dst_dir_u {
        () => { if same_dir { &mut *src_dir_u } else { &mut *dst_dir_u } };
    }

    *src_opt_change = InodeOptChange::new();
    *dst_opt_change = InodeOptChange::new();

    inode::peek_into(t, &mut src_dir_iter, src_dir, BtreeIterFlags::INTENT, src_dir_u)?;

    let src_hash = str_hash::hash_info_init(fs, src_dir_u)?;

    let dst_dir_hash;
    let dst_hash = if !same_dir {
        inode::peek_into(t, &mut dst_dir_iter, dst_dir, BtreeIterFlags::INTENT, dst_dir_u)?;

        dst_dir_hash = str_hash::hash_info_init(fs, dst_dir_u)?;
        &dst_dir_hash
    } else {
        &src_hash
    };

    let r = dirent::rename(t, src_dir, &src_hash, dst_dir, dst_hash, src_name, dst_name, mode)?;
    let (src_inum, dst_inum) = (r.src_inum, r.dst_inum);

    inode::peek_into(t, &mut src_inode_iter, src_inum, BtreeIterFlags::INTENT, src_inode_u)?;
    let src_old_r = inode::reconcile_opts_get(fs, src_inode_u);

    let mut dst_old_r = ExtentReconcile::default();
    if dst_inum.inum != 0 {
        inode::peek_into(t, &mut dst_inode_iter, dst_inum, BtreeIterFlags::INTENT, dst_inode_u)?;
        dst_old_r = inode::reconcile_opts_get(fs, dst_inode_u);
    }

    if src_inode_u.bi_subvol != 0 &&
       dst_dir.subvol != src_inode_u.bi_parent_subvol {
        subvol_update_parent(t, src_inode_u.bi_subvol, dst_dir.subvol)?;
    }

    if mode == BCH_RENAME_EXCHANGE &&
       dst_inode_u.bi_subvol != 0 &&
       src_dir.subvol != dst_inode_u.bi_parent_subvol {
        subvol_update_parent(t, dst_inode_u.bi_subvol, src_dir.subvol)?;
    }

    // Can't move across subvolumes, unless it's a subvolume root:
    if src_dir.subvol != dst_dir.subvol &&
       (src_inode_u.bi_subvol == 0 ||
        (dst_inum.inum != 0 && dst_inode_u.bi_subvol == 0)) {
        return t.fs().throw(Errcode::EXDEV_rename_cross_subvol);
    }

    if src_inode_u.bi_parent_subvol != 0 {
        src_inode_u.bi_parent_subvol = dst_dir.subvol;
    }

    if mode == BCH_RENAME_EXCHANGE && dst_inode_u.bi_parent_subvol != 0 {
        dst_inode_u.bi_parent_subvol = src_dir.subvol;
    }

    src_inode_u.bi_dir        = dst_dir_u!().bi_inum;
    src_inode_u.bi_dir_offset = r.dst_offset;

    if mode == BCH_RENAME_EXCHANGE {
        dst_inode_u.bi_dir        = src_dir_u.bi_inum;
        dst_inode_u.bi_dir_offset = r.src_offset;
    }

    if mode == BCH_RENAME_OVERWRITE &&
       dst_inode_u.bi_dir        == dst_dir_u!().bi_inum &&
       dst_inode_u.bi_dir_offset == r.src_offset {
        dst_inode_u.clear_backpointer();
    }

    if mode == BCH_RENAME_OVERWRITE {
        if src_inode_u.is_dir() != dst_inode_u.is_dir() {
            return t.fs().throw(Errcode::ENOTDIR_rename_overwrite_type);
        }

        if dst_inode_u.is_dir() {
            dirent::empty_dir_trans(t, dst_inum)?;
        }
    }

    if !same_dir {
        let tmpdir_before = src_inode_u.tmpdir();
        let reinherited = reinherit_attrs(src_inode_u, dst_dir_u!());
        let tmpdir_after = src_inode_u.tmpdir();

        if reinherited && src_inode_u.is_dir() {
            return t.fs().throw(Errcode::EXDEV_rename_reinherit_src);
        }

        if mode == BCH_RENAME_EXCHANGE {
            let dst_tmpdir_before = dst_inode_u.tmpdir();
            let dst_reinherited = reinherit_attrs(dst_inode_u, src_dir_u);

            if dst_reinherited && dst_inode_u.is_dir() {
                return t.fs().throw(Errcode::EXDEV_rename_reinherit_dst);
            }

            // Don't allow tmpdirs to do this with another directory that's not
            // a tmpdir because the files aren't made durable
            if dst_tmpdir_before && !dst_inode_u.tmpdir() {
                return Err(Errno::EXDEV.into());
            }
        }

        // Don't allow renaming from a tmpdir to a non-tmpdir because users
        // will expect the file outside the tmpdir to be durable. tmpdirs don't
        // make files durable so that guarantee outside the tmpdir won't be
        // there.
        if tmpdir_before && !tmpdir_after {
            return Err(Errno::EXDEV.into());
        }

        // Reinherited options have to reach existing data too
        src_opt_change.record(t, &src_old_r, src_inode_u, src_inode_iter.snapshot())?;
        if mode == BCH_RENAME_EXCHANGE {
            dst_opt_change.record(t, &dst_old_r, dst_inode_u, dst_inode_iter.snapshot())?;
        }

        if src_inode_u.is_subdir_for_nlink() {
            inode::nlink_add(t, src_dir_u, -1)?;
            inode::nlink_add(t, dst_dir_u!(), 1)?;
        }

        if src_inode_u.is_dir() && src_inode_u.bi_subvol == 0 {
            src_inode_u.bi_depth = dst_dir_u!().bi_depth.wrapping_add(1);
        }

        if mode == BCH_RENAME_EXCHANGE &&
           dst_inode_u.is_dir() && dst_inode_u.bi_subvol == 0 {
            dst_inode_u.bi_depth = src_dir_u.bi_depth.wrapping_add(1);
        }
    }

    if dst_inum.inum != 0 && dst_inode_u.is_subdir_for_nlink() {
        inode::nlink_add(t, dst_dir_u!(), -1)?;
        inode::nlink_add(t, src_dir_u, (mode == BCH_RENAME_EXCHANGE) as i32)?;
    }

    if mode == BCH_RENAME_OVERWRITE {
        // Overwriting a subvolume root deletes the subvolume, same as unlink
        // (the victim was empty or a bare file, per the checks above): hand
        // it to the subvolume deletion path, don't treat it as an ordinary
        // inode losing its last link - see unlink_trans():
        if dst_inode_u.bi_subvol != 0 {
            subvolume::require_no_children(t, dst_inode_u.bi_subvol)?;
            subvolume::unlink(t, dst_inode_u.bi_subvol)?;
            dst_inode_u.set_flag(InodeFlags::unlinked, true);
        } else {
            inode::nlink_dec(t, dst_inode_u);
        }
    }

    src_dir_u.bi_mtime = now;
    src_dir_u.bi_ctime = now;

    if src_dir.inum != dst_dir.inum {
        dst_dir_u!().bi_mtime = now;
        dst_dir_u!().bi_ctime = now;
    }

    src_inode_u.bi_ctime = now;

    if dst_inum.inum != 0 {
        dst_inode_u.bi_ctime = now;
    }

    inode::write(t, &mut src_dir_iter, src_dir_u)?;
    if !same_dir {
        inode::write(t, &mut dst_dir_iter, dst_dir_u)?;
    }

    inode::write(t, &mut src_inode_iter, src_inode_u)?;
    if dst_inum.inum != 0 {
        inode::write(t, &mut dst_inode_iter, dst_inode_u)?;
    }

    if !same_dir {
        maybe_propagate_has_case_insensitive(t, src_inum, src_inode_u)?;
        if mode == BCH_RENAME_EXCHANGE {
            maybe_propagate_has_case_insensitive(t, dst_inum, dst_inode_u)?;
        }
    }

    Ok(())
}

// ── From an inode to its path ────────────────────────────────────────────

/// The dirent naming @inode, looked up through @iter. @snapshot is where to
/// look, and on return where the lookup looked - a subvolume root is named in
/// its parent subvolume.
pub fn inode_get_dirent<'i, 'a>(
    t:        &'a TransAttempt<'_>,
    iter:     &'i mut BtreeIter<'a>,
    inode:    &InodeUnpacked,
    snapshot: &mut u32,
) -> Result<BkeySC<'i>, BchError> {
    if inode.bi_parent_subvol != 0 {
        *snapshot = subvolume::lookup(t, inode.bi_parent_subvol)?.snapshot();
    }

    // If we're running after an interrupted snapshot deletion, the dirent
    // may have been moved to a child snapshot (when cleaning up redundant
    // interior node snapshots) but not the inode - do the lookup in the
    // child snapshot we'll be moving to:
    *snapshot = t.fs().snapshots.redundant_interior(*snapshot).unwrap_or(*snapshot);

    *iter = BtreeIter::new(t, Btree::dirents,
                           spos(inode.bi_dir, inode.bi_dir_offset, *snapshot),
                           BtreeIterFlags::empty());
    iter.peek_slot_typed::<dirent_format::Dirent>(t).map(BkeySC::untyped)
}

/// A path, as inum_to_path walks it: up from the inode, a name per step;
/// printed from the root down. @note is why the walk stopped short of the
/// root, if it did.
pub(crate) struct PathUp {
    names: Vec<u8>,
    ends:  Vec<usize>,
    note:  Printbuf,
}

impl PathUp {
    pub(crate) fn new() -> Self {
        PathUp { names: Vec::new(), ends: Vec::new(), note: Printbuf::new() }
    }

    pub(crate) fn push(&mut self, name: &OsStr) -> Result<(), BchError> {
        self.names.extend_from_slice(name.as_bytes())?;
        self.ends.push(self.names.len())?;
        Ok(())
    }

    /// The names from the top down.
    pub(crate) fn names(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.ends.len()).rev().map(|i| {
            let start = if i > 0 { self.ends[i - 1] } else { 0 };
            &self.names[start..self.ends[i]]
        })
    }

    fn print(&self, out: &mut Printbuf) {
        write!(out, "{}", self.note);

        for name in self.names() {
            write!(out, "/");
            out.write_bytes(name);
        }
    }

    fn is_empty(&self) -> bool {
        self.ends.is_empty() && self.note.as_bytes().is_empty()
    }
}

/// The snapshot of the first version of inode @inum.
fn first_inode_snapshot(t: &TransAttempt<'_>, inum: u64) -> Result<u32, BchError> {
    let mut iter = BtreeIter::new(t, Btree::inodes, pos(0, inum),
                                  BtreeIterFlags::ALL_SNAPSHOTS);

    iter.for_each_max_norestart(t, spos(0, inum, u32::MAX), |_, k| Ok(
        if k.is::<inode::Inodes>() {
            ControlFlow::Break(Some(k.k.p.snapshot))
        } else {
            ControlFlow::Continue(())
        }))?
        .ok_or_else(|| t.fs().err(Errcode::ENOENT_snapshot))
}

/// Walk up from inode @inum - in subvolume @subvol, or in @snapshot -
/// through the dirents naming each inode, to the root, collecting the names
/// into @path. A loop, or a walk that can't go on, ends it with a note in
/// @path. Allocation failure is an error.
fn inum_to_path_up(
    t:            &TransAttempt<'_>,
    mut subvol:   u32,
    mut inum:     u64,
    mut snapshot: u32,
    path:         &mut PathUp,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut seen: Vec<(u32, u64)> = Vec::new();

    let mut ret = Ok(());

    if snapshot == 0 {
        ret = if subvol != 0 {
            subvolume::lookup(t, subvol).map(|s| s.snapshot())
        } else {
            first_inode_snapshot(t, inum)
        }.map(|s| snapshot = s);
    }

    while ret.is_ok() {
        let n = (if subvol != 0 { subvol } else { snapshot }, inum);

        if seen.contains(&n) {
            write!(path.note, "(loop at {}:{})", inum, snapshot);
            break;
        }

        seen.push(n)?;

        let inode = match inode::find_by_inum_snapshot(t, inum, snapshot, BtreeIterFlags::empty()) {
            Ok(inode) => inode,
            Err(e)    => { ret = Err(e); break; }
        };

        if is_root(&inode) {
            break;
        }

        if inode.bi_dir == 0 && inode.bi_dir_offset == 0 {
            ret = Err(fs.err(Errcode::ENOENT_inode_no_backpointer));
            break;
        }

        let mut d_iter = BtreeIter::uninit(t.trans());
        match inode_get_dirent(t, &mut d_iter, &inode, &mut snapshot) {
            Ok(d)  => path.push(Dirent::new(d).expect("a dirent").name())?,
            Err(e) => { ret = Err(e); break; }
        }

        // Track the subvol as we cross boundaries: the loop-detection key
        // above is (subvol ?: snapshot, inum), and inode numbers repeat
        // across subvolumes (a snapshot shares its source's root inum), so
        // without this the key collides and a valid path reads as a loop.
        if inode.bi_parent_subvol != 0 {
            subvol = inode.bi_parent_subvol;
        }

        inum = inode.bi_dir;
    }

    match ret {
        Err(e) if !e.is_restart() => {
            write!(path.note, "({}: disconnected at {}.{})", e, inum, snapshot);
            Ok(())
        }
        ret => ret,
    }
}

/// Print @inum's path, as inum_to_path_up() finds it, to @out - nothing on a
/// restart, which is retried, but what was found on any other error.
fn __inum_to_path(
    t:        &TransAttempt<'_>,
    subvol:   u32,
    inum:     u64,
    snapshot: u32,
    out:      &mut Printbuf,
) -> Result<(), BchError> {
    let mut path = PathUp::new();
    let ret = inum_to_path_up(t, subvol, inum, snapshot, &mut path);

    match &ret {
        Err(e) if e.is_restart() => {}
        Ok(()) if path.is_empty() => write!(out, "/"),
        _ => path.print(out),
    }
    ret
}

/// Print @inum's path - its names through its dirents, from the root - to
/// @out. In the caller's transaction attempt.
pub fn inum_to_path(t: &TransAttempt<'_>, inum: SubvolInum, out: &mut Printbuf)
    -> Result<(), BchError>
{
    __inum_to_path(t, inum.subvol, inum.inum, 0, out)
}

/// Print the path of inode @inum as seen in @snapshot. In the caller's
/// transaction attempt.
pub fn inum_snapshot_to_path(
    t:        &TransAttempt<'_>,
    inum:     u64,
    snapshot: u32,
    out:      &mut Printbuf,
) -> Result<(), BchError> {
    __inum_to_path(t, 0, inum, snapshot, out)
}

// ── A dirent and the inode it names ──────────────────────────────────────

/// Whether @d names @inode - a DT_SUBVOL dirent by subvolume, any other by
/// inode number: as dirent_points_to_inode_nowarn().
pub fn dirent_points_to_inode(d: Dirent<'_>, inode: &InodeUnpacked) -> bool {
    match d.target() {
        DirentTarget::Subvol { child, .. } => child == inode.bi_subvol,
        DirentTarget::Inode { inum, .. }   => inum == inode.bi_inum,
    }
}

/// Whether @inode's backpointer is @d: as inode_points_to_dirent().
fn inode_points_to_dirent(inode: &InodeUnpacked, d: Dirent<'_>) -> bool {
    inode.bi_dir        == d.k().k.p.inode &&
    inode.bi_dir_offset == d.k().k.p.offset
}

/// How @k, a dirent, fails to match @inode, which it was expected to point
/// at - for formatting with {}.
pub fn dirent_inode_mismatch<'a, 'k>(
    fs:    &'a Fs,
    k:     BkeySC<'k>,
    inode: &'a InodeUnpacked,
) -> DirentInodeMismatch<'a, 'k> {
    DirentInodeMismatch { fs, k, inode }
}

pub struct DirentInodeMismatch<'a, 'k> {
    fs:    &'a Fs,
    k:     BkeySC<'k>,
    inode: &'a InodeUnpacked,
}

impl ToText for DirentInodeMismatch<'_, '_> {
    fn to_text(&self, out: &mut Printbuf) {
        prt!(out, "inode points to dirent that does not point back:\n{}\n{}",
                    self.k.to_text(self.fs), self.inode);
    }
}

/// Is @d the name of @target, given that @target is a subvolume root?
///
/// A subvolume root's name is not ambiguous: it is the DT_SUBVOL dirent that
/// names its subvolume, and inode::d_type() says so from the other side.
/// dirent_points_to_inode() is not enough to pick it out - for a subvolume
/// root it also accepts a DT_DIR dirent naming bi_inum, which is exactly
/// what a reattach into lost+found manufactures.
fn dirent_is_subvol_root_name(d: Dirent<'_>, target: &InodeUnpacked) -> bool {
    d.d_type() == DType::subvol && dirent_points_to_inode(d, target)
}

/// @d names @target: check that @target's backpointer is @d, or failing that
/// another dirent naming it, repairing whichever is wrong - as fsck with
/// @in_fsck; otherwise, for a directory or subvolume with two names, the
/// filesystem is inconsistent. Whether @d is still there.
fn check_dirent_inode_dirent(
    t:       &TransAttempt<'_>,
    d:       Dirent<'_>,
    target:  &mut InodeUnpacked,
    in_fsck: bool,
) -> Result<bool, BchError> {
    let fs = t.fs();
    let d_pos = Bpos::from(d.k().k.p);

    if inode_points_to_dirent(target, d) {
        return Ok(true);
    }

    if !target.has_backpointer() {
        fsck_err_on!(t, target.is_dir(), inode_dir_missing_backpointer,
                     "directory with missing backpointer\n{}\n{}",
                     d.k().to_text(fs), target)?;

        fsck_err_on!(t, target.flag(InodeFlags::unlinked), inode_unlinked_but_has_dirent,
                     "inode unlinked but has dirent\n{}\n{}",
                     d.k().to_text(fs), target)?;

        target.set_flag(InodeFlags::unlinked, false);
        target.bi_dir        = d_pos.inode;
        target.bi_dir_offset = d_pos.offset;
        return inode::fsck_write(t, target).map(|()| true);
    }

    // Where check_inodes resolves it: a subvolume root's is in its parent
    // subvolume, another snapshot tree
    let mut bp_iter = BtreeIter::uninit(t.trans());
    let mut bp_snapshot = target.bi_snapshot;
    let bp = inode_get_dirent(t, &mut bp_iter, target, &mut bp_snapshot).found()?;

    let Some(bp) = bp else {
        if fsck_err!(t, inode_wrong_backpointer,
                     "inode has wrong backpointer:\n\
                      got       {}:{}\n\
                      should be {}:{}\n{}\n{}",
                     target.bi_dir, target.bi_dir_offset,
                     { d_pos.inode }, { d_pos.offset },
                     target, d.k().to_text(fs))? {
            target.bi_dir        = d_pos.inode;
            target.bi_dir_offset = d_pos.offset;
            inode::fsck_write(t, target)?;
        }
        return Ok(true);
    };

    let mut buf = Printbuf::new();
    prt!(&mut buf, "{}\n{}", d.k().to_text(fs), bp.to_text(fs));

    if target.is_dir() || target.bi_subvol != 0 {
        // Which of the two is wrong?
        //
        // For a subvolume root we can say: its name is the DT_SUBVOL dirent
        // naming its subvolume, so if exactly one of the two qualifies, the
        // other one goes - whichever of them we happen to be holding. A
        // reattach that didn't recognise a subvolume root manufactures a
        // DT_DIR dirent naming bi_inum in lost+found and points the inode's
        // backpointer at it, so the impostor is routinely the one the
        // backpointer names; dropping the dirent in hand would take the real
        // name instead (field report 2026-08-04).
        //
        // If neither or both qualify we're guessing again, so fall back to
        // dropping the dirent in hand.
        //
        // XXX: for a plain directory we still can't tell, and verifying
        // connectivity of the other dirent up to the root before removing
        // this one is still to do.
        //
        // Additionally, lookup() would need to cope with the dirent it
        // found being removed - or should we remove the other one, even
        // though the inode points to it?
        let mut remove = d_pos;
        let mut repoint_backpointer = false;

        if target.bi_subvol != 0 &&
           dirent_is_subvol_root_name(d, target) &&
           !dirent_is_subvol_root_name(Dirent::new(bp).expect("a dirent"), target) {
            remove              = bp.k.p.into();
            repoint_backpointer = true;

            write!(buf, "\nremoving {}:{}: a subvolume root's name is its DT_SUBVOL dirent",
                   { remove.inode }, { remove.offset });
        }

        let what = if target.is_dir() { "directory" } else { "subvolume" };

        if in_fsck {
            if fsck_err!(t, inode_dir_multiple_links,
                         "{} {}:{} with multiple links\n{}",
                         what, target.bi_inum, target.bi_snapshot, buf)? {
                dirent::fsck_remove(t, remove)?;
                if remove == d_pos {
                    return Ok(false);
                }

                // We just removed the dirent the inode named - point it at
                // the survivor, or we've left a dangling backpointer.
                if repoint_backpointer {
                    target.bi_dir        = d_pos.inode;
                    target.bi_dir_offset = d_pos.offset;
                    inode::fsck_write(t, target)?;
                }
            }
        } else {
            fs_inconsistent!(fs, "{} {}:{} with multiple links\n{}",
                             what, target.bi_inum, target.bi_snapshot, buf);
        }
    } else {
        // hardlinked file with nlink 0:
        // We're just adjusting nlink here so check_nlinks() will pick it up,
        // it ignores inodes with nlink 0
        if fsck_err_on!(t, target.bi_nlink == 0, inode_multiple_links_but_nlink_0,
                        "inode {}:{} type {} has multiple links but i_nlink 0\n{}",
                        target.bi_inum, target.bi_snapshot,
                        d.d_type(), buf)? {
            target.bi_nlink = target.bi_nlink.wrapping_add(1);
            target.set_flag(InodeFlags::unlinked, false);
            inode::fsck_write(t, target)?;
        }
    }

    Ok(true)
}

/// The slow path of check_dirent_target().
fn __check_dirent_target(
    t:           &TransAttempt<'_>,
    dirent_iter: &BtreeIter<'_>,
    d:           Dirent<'_>,
    target:      &mut InodeUnpacked,
    in_fsck:     bool,
) -> Result<bool, BchError> {
    let fs = t.fs();

    // A subvolume root is reached by its subvolume, through a DT_SUBVOL dirent:
    // one by inode number goes - not retyped, which would name its subvolume a
    // second time, or BCACHEFS_GONE_SUBVOL for an old version whose subvolume is
    // gone
    if matches!(d.target(), DirentTarget::Inode { .. }) && target.bi_subvol != 0 {
        if !in_fsck {
            return Err(fs.err(Errcode::ENOENT_dirent_doesnt_match_inode));
        }

        if fsck_err!(t, dirent_to_subvol_root_by_inum,
                     "dirent points to a subvolume root by inode number:\n{}\n{}",
                     d.k().to_text(fs), target)? {
            dirent::fsck_remove(t, d.k().k.p.into())?;
            return Ok(false);
        }
        return Ok(true);
    }

    if !check_dirent_inode_dirent(t, d, target, in_fsck)? {
        return Ok(false);
    }

    let d_type = target.d_type();

    if fsck_err_on!(t, d.d_type() != d_type, dirent_d_type_wrong,
                    "incorrect d_type: got {}, should be {}:\n{}",
                    d.d_type(),
                    d_type,
                    d.k().to_text(fs))? {
        let mut n = t.bkey_reassemble(d.k())?;
        n.v_mut().set_target(target.dirent_target());
        t.update(dirent_iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    }

    Ok(true)
}

/// Check that @d, a dirent at @iter, and @target, the inode it points at,
/// agree - the inode's backpointer and the dirent's d_type - repairing
/// whichever is wrong, as fsck does with @in_fsck. Whether @d is still there:
/// fsck may remove it, as one of a directory's two names, or as pointing at a
/// subvolume root by inode number.
pub fn check_dirent_target(
    t:       &TransAttempt<'_>,
    iter:    &BtreeIter<'_>,
    d:       Dirent<'_>,
    target:  &mut InodeUnpacked,
    in_fsck: bool,
) -> Result<bool, BchError> {
    if inode_points_to_dirent(target, d) && d.d_type() == target.d_type() {
        return Ok(true);
    }

    __check_dirent_target(t, iter, d, target, in_fsck)
}

// ── BCH_INODE_has_case_insensitive ───────────────────────────────────────

/// Set BCH_INODE_has_case_insensitive on directory @inum and up from it, as
/// far as a directory that has it already.
fn propagate_has_case_insensitive(t: &TransAttempt<'_>, mut inum: SubvolInum)
    -> Result<(), BchError>
{
    loop {
        let mut iter = BtreeIter::uninit(t.trans());
        let mut found = inode::peek(t, &mut iter, inum, BtreeIterFlags::empty());
        let inode = found.as_mut()?; // not found?, which copies it: rust-lang/rust#42047

        if inode.flag(InodeFlags::has_case_insensitive) {
            break;
        }

        inode.set_flag(InodeFlags::has_case_insensitive, true);
        inode::write(t, &mut iter, inode)?;

        if subvol_inum_eq(inum, SubvolInum::ROOT) {
            break;
        }

        inum = parent_inum(inum, &inode);
    }

    Ok(())
}

/// Directory @inode, which is @inum, was made or moved: if it's casefolded,
/// or has a casefolded directory below it, its parents have to say so.
pub fn maybe_propagate_has_case_insensitive(
    t:     &TransAttempt<'_>,
    inum:  SubvolInum,
    inode: &mut InodeUnpacked,
) -> Result<(), BchError> {
    if inode.casefold(t.fs()) {
        inode.set_flag(InodeFlags::has_case_insensitive, true);
    }

    if !inode.flag(InodeFlags::has_case_insensitive) {
        return Ok(());
    }

    propagate_has_case_insensitive(t, parent_inum(inum, inode))
}

/// Check BCH_INODE_has_case_insensitive on @inode against the casefolded
/// directories on its path, as fsck. Sets @do_update if @inode was repaired;
/// ENOENT for an inode that's not connected, which a later pass fixes.
///
/// Only the first parent is checked, unless it was wrong: then the walk goes
/// on up, repairing as it goes, and commits - restarting the caller, to see
/// the repairs.
pub fn check_inode_has_case_insensitive(
    t:         &TransAttempt<'_>,
    inode:     &mut InodeUnpacked,
    do_update: &mut bool,
) -> Result<(), BchError> {
    let fs = t.fs();
    let mut repairing_parents = false;

    if !inode.is_dir() {
        // Old versions set bi_casefold for non dirs, but that's unnecessary
        // and wasteful
        if inode.opts.casefold.is_some() {
            inode.opts.casefold = Biased::NONE;
            *do_update = true;
        }
        return Ok(());
    }

    if fs.version() <
       MetadataVersion::inode_has_case_insensitive {
        return Ok(());
    }

    if inode.casefold(fs) && !inode.flag(InodeFlags::has_case_insensitive) {
        let mut buf = Printbuf::new();
        write!(buf,"casefolded dir with has_case_insensitive not set\ninum {}:{} ",
               inode.bi_inum, inode.bi_snapshot);

        inum_snapshot_to_path(t, inode.bi_inum, inode.bi_snapshot, &mut buf)?;

        if fsck_err!(t, inode_has_case_insensitive_not_set, "{}", buf)? {
            inode.set_flag(InodeFlags::has_case_insensitive, true);
            *do_update = true;
        }
    }

    if !inode.flag(InodeFlags::has_case_insensitive) {
        return Ok(());
    }

    let mut dir = *inode;
    let mut snapshot = dir.bi_snapshot;

    while !is_root(&dir) {
        if dir.bi_parent_subvol != 0 {
            snapshot = subvolume::lookup(t, dir.bi_parent_subvol)?.snapshot();
        }

        let found = inode::find_by_inum_snapshot(t, dir.bi_dir, snapshot, BtreeIterFlags::empty());
        found.as_ref()?; // not found?, which copies it: rust-lang/rust#42047
        dir = found.unwrap();

        if !dir.flag(InodeFlags::has_case_insensitive) {
            let mut buf = Printbuf::new();
            writeln!(buf,"parent of casefolded dir with has_case_insensitive not set");

            inum_snapshot_to_path(t, dir.bi_inum, dir.bi_snapshot, &mut buf)?;

            if fsck_err!(t, inode_parent_has_case_insensitive_not_set, "{}", buf)? {
                dir.set_flag(InodeFlags::has_case_insensitive, true);
                inode::fsck_write(t, &mut dir)?;
                repairing_parents = true;
            }
        }

        // We only need to check the first parent, unless we find an
        // inconsistency
        if !repairing_parents {
            break;
        }
    }

    if repairing_parents {
        t.commit(None, CommitFlags::NO_ENOSPC)?;
        return Err(t.restart(Errcode::transaction_restart_nested));
    }

    Ok(())
}

const DIR_ENTRIES_CHANGED: u32 = ATTR_MTIME | ATTR_CTIME | ATTR_SIZE;

type NewInode = <ThisVfs as VfsCache>::New;

impl InodeInfo {
    #[allow(clippy::too_many_arguments)]
    pub fn create(&self, owner: Owner, name: Option<&OsStr>, mode: umode_t, rdev: dev_t,
                  umask: Option<umode_t>, snapshot_src: SubvolInum, flags: CreateFlags,
                  mut security: impl FnMut(&TransAttempt<'_>, &mut NewInode, SubvolInum, &InodeUnpacked)
                                           -> Result<(), BchError>)
        -> Result<InodeRef, BchError>
    {
        let fs = self.fs();
        let tmpfile = flags.contains(CreateFlags::TMPFILE);

        // preallocate vfs inode before btree transaction, so that nothing can
        // fail after the transaction succeeds:
        let mut inode = ThisVfs::alloc(fs, alloc::flags::NOIO).ok_or_else(|| fs.err(Errcode::ENOMEM_new_inode))?;
        // so that inserting it, which can't fail, rarely has to allocate
        fs.inode_cache.make_room();

        let mut inode_u = InodeUnpacked::default();
        inode::init_early(fs, &mut inode_u);

        // ei->update_lock must be taken before our transaction:
        let dir_lock = (!tmpfile).then(|| self.update_lock());
        let trans = crate::btree_trans!(fs);
        let mut held = None;
        let mut dir_u = InodeUnpacked::default();
        let mut subvol = Subvolume::default();
        let mut cached_acls = None;

        // Quotas count only master subvolume inodes; a new subvolume's root is
        // in a new snapshot tree, and is its master unless it's a snapshot:
        let quota = if flags.contains(CreateFlags::SUBVOL) {
            !flags.contains(CreateFlags::SNAPSHOT)
        } else {
            !self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT)
        };

        let inum = trans.lockrestart_do(|t| {
            let acls = create_trans(t, self.inum(), &mut dir_u, &mut inode_u, &mut subvol,
                                    name, owner, mode, rdev, umask, snapshot_src, flags)?;
            let qid = quota::qid(&inode_u);
            if quota {
                quota::acct(fs, qid, quota::Q_INO, 1, QuotaAcctMode::PREALLOC, &mut QuotaWarnings::new(fs))?;
            }

            let inum = SubvolInum {
                subvol: if inode_u.bi_subvol != 0 { inode_u.bi_subvol } else { self.inum().subvol },
                inum:   inode_u.bi_inum,
            };

            let ret = (|| {
                // Before the commit publishes the key. Only a tmpfile needs it:
                // every other create commits with a dirent and nlink 1, which
                // check_inode() doesn't touch.
                if tmpfile {
                    drop(held.take());
                    held = Some(fs.inode_cache.hold(fs, inum)?);
                }
                if let Some(acls) = &acls {
                    cached_acls = Some([(AclType::Default, inode.alloc_cached_acl(t, acls.default.as_deref())?),
                                        (AclType::Access,  inode.alloc_cached_acl(t, acls.access.as_deref())?)]);
                }
                security(t, &mut inode, inum, &inode_u)?;
                t.commit(None, CommitFlags::empty())
            })();
            if ret.is_err() && quota {
                let _ = quota::acct(fs, qid, quota::Q_INO, -1, QuotaAcctMode::WARN, &mut QuotaWarnings::new(fs));
            }
            ret.map(|()| inum)
        })?;

        if !tmpfile {
            self.update_after_write(&trans, &dir_u, DIR_ENTRIES_CHANGED);
        }
        drop(dir_lock);

        ThisVfs::init(&mut inode, &trans, inum, &inode_u, &subvol);
        // its create's trigger found no inode in the cache to raise
        inode.journal_seq_update(trans.journal_res_seq());

        // Before it's in the cache, where a set_acl() could get to it first
        for (ty, acl) in cached_acls.into_iter().flatten() {
            inode.set_cached_acl(ty, acl);
        }

        // we must insert the new inode into the inode cache before dropping
        // the transaction and its locks, else we could race with another
        // thread pulling the inode in and modifying it:
        //
        // also, inserting without passing in the transaction is sketchy - if
        // we could ever end up waiting on an inode being freed, we'd risk
        // deadlock.
        //
        // But that shouldn't be possible, since we still have the inode locked
        // that we just created, and we _really_ can't take a transaction
        // restart here.
        Ok(fs.inode_cache.insert_nofail(inode))
    }

    pub fn lookup(&self, name: &OsStr) -> Result<InodeRef, BchError> {
        let dir = self.inum();
        let hash = &self.fs().log().err_fn(str_hash::hash_info_init(self.fs(), &self.inode()))?;
        // before the locks an insert of what we find would be under
        self.fs().inode_cache.make_room();
        let trans = crate::btree_trans!(self.fs());

        trans.lockrestart_do(|t| {
            let mut iter = BtreeIter::uninit(t.trans());
            let k = dirent::lookup_key(t, &mut iter, dir, hash, name, BtreeIterFlags::empty())?;
            let inum = dirent::lookup_target(t, dir, k)?;

            if let Some(inode) = t.fs().inode_cache.find(Some(t), inum)? {
                return Ok(inode);
            }

            // Peeked again for the iterator and the dirent together, as
            // check_dirent_target() takes them
            let (iter, k) = iter.peek_slot_with(t)?.expect("the dirent lookup_key() found");
            let d = Dirent::new(k).expect("a dirent");

            // check_dirent_target()'s repairs are committed before the insert,
            // past which no restart can be taken
            let mut subvol = Subvolume::default();
            let ret = (|| {
                subvol = subvolume::lookup_live(t, inum.subvol)?;
                let mut bi = inode::find_by_inum_snapshot(t, inum.inum, subvol.snapshot.get(),
                                                          BtreeIterFlags::CACHED)?;
                check_dirent_target(t, iter, d, &mut bi, false)?;
                t.commit(None, CommitFlags::NO_ENOSPC)?;
                InodeInfo::cache_insert(t, inum, &mut bi, &mut subvol)
            })();

            match ret {
                // The dirent stays: check_inodes may find an inode that points
                // back to it
                Err(e) if e.matches(Errno::ENOENT) => {
                    dirent_to_missing_inode(t, d, dir, inum, subvol.snapshot.get(), &e)?;
                    Err(e)
                }
                ret => ret,
            }
        })
    }

    /// Only this inode's update lock, as C took: the directory's VFS inode is
    /// updated under its btree position's lock, which serializes that.
    pub fn link(&self, dir: &InodeInfo, name: &OsStr) -> Result<(), BchError> {
        let _lock = self.update_lock();
        let trans = crate::btree_trans!(self.fs());
        let [mut dir_u, mut inode_u] = [InodeUnpacked::default(); 2];

        trans.commit_do(None, CommitOpts::new(), |t| {
            dir.fold_times_trans(t)?;
            self.fold_times_trans(t)?;
            link_trans(t, dir.inum(), &mut dir_u, self.inum(), &mut inode_u, name)
        })?;

        dir.update_after_write(&trans, &dir_u, DIR_ENTRIES_CHANGED);
        self.update_after_write(&trans, &inode_u, ATTR_CTIME);
        Ok(())
    }

    pub fn symlink(&self, owner: Owner, name: &OsStr, target: &[u8],
                   security: impl FnMut(&TransAttempt<'_>, &mut NewInode, SubvolInum, &InodeUnpacked)
                                        -> Result<(), BchError>)
        -> Result<InodeRef, BchError>
    {
        let inode = self.create(owner, None, S_IFLNK | S_IRWXUGO, dev_t::NONE, None, SubvolInum::default(),
                                CreateFlags::TMPFILE, security)?;

        // As page_symlink() writes it: without a NUL, i_size its length - the
        // data ends at i_size, rounded up to a block; a block past that would
        // be an extent past the end of the inode, which fsck deletes
        let len = target.len();
        let fs = self.fs();
        let mut buf = io_buf(len.next_multiple_of(fs.block_bytes() as usize), alloc::Flags::empty())
            .map_err(|_| fs.err(Errcode::ENOMEM_symlink_buf))?;
        buf[..len].copy_from_slice(target);
        inode.write_buf(0, buf, len as u64)?;

        inode.link(self, name)?;
        Ok(inode)
    }

    pub fn unlink(&self, inode: &InodeInfo, name: &OsStr, deleting_subvol: bool) -> Result<(), BchError> {
        let _locks = InodeInfo::update_lock_all([self, inode]);
        let trans = crate::btree_trans!(self.fs());
        let [mut dir_u, mut inode_u] = [InodeUnpacked::default(); 2];

        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            self.fold_times_trans(t)?;
            inode.fold_times_trans(t)?;
            unlink_trans(t, self.inum(), &mut dir_u, inode.inum(), &mut inode_u,
                         name, deleting_subvol)
        })?;

        self.update_after_write(&trans, &dir_u, DIR_ENTRIES_CHANGED);
        inode.update_after_write(&trans, &inode_u, ATTR_CTIME);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rename(&self, src_name: &OsStr, src_inode: &InodeInfo,
                  dst_dir: &InodeInfo, dst_name: &OsStr, dst_inode: Option<&InodeInfo>,
                  mode: RenameMode, whiteout: Option<Owner>) -> Result<(), BchError> {
        let (fs, src_dir) = (self.fs(), self);

        // Without a dst_inode, src_inode in its place: locked once all the same
        let locks = InodeInfo::update_lock_all([src_dir, dst_dir, src_inode,
                                                dst_inode.unwrap_or(src_inode)]);
        let ret = (|| {
            let trans = crate::btree_trans!(fs);

            trans.lockrestart_do(|t| {
                subvolume::is_ro_trans(t, src_dir.inum().subvol)?;
                subvolume::is_ro_trans(t, dst_dir.inum().subvol)?;
                Ok(())
            })?;

            // An inode moved into a directory whose project it inherits is
            // charged to that project from here: put back below to the project
            // the inode was written with, whatever happens
            locks.get(src_inode).inherit_project(dst_dir)?;
            if mode == RenameMode::BCH_RENAME_EXCHANGE {
                let dst_inode = dst_inode.expect("an exchange with nothing to exchange");
                locks.get(dst_inode).inherit_project(src_dir)?;
            }

            let [mut src_dir_u, mut dst_dir_u, mut src_inode_u, mut dst_inode_u] =
                [InodeUnpacked::default(); 4];
            // Outside the attempts: the propagates they start are finished after
            // the commit
            let mut src_opt_change = InodeOptChange::new();
            let mut dst_opt_change = InodeOptChange::new();

            trans.lockrestart_do(|t| {
                for inode in [src_dir, dst_dir, src_inode].into_iter().chain(dst_inode) {
                    inode.fold_times_trans(t)?;
                }
                rename_trans(t, src_dir.inum(), &mut src_dir_u, dst_dir.inum(), &mut dst_dir_u,
                             &mut src_inode_u, &mut dst_inode_u,
                             src_name, dst_name, mode,
                             &mut src_opt_change, &mut dst_opt_change)?;

                if let Some(owner) = whiteout {
                    // In the transaction's memory, as C had it: off the stack
                    let mut w = t.alloc(::pin_init::init_zeroed::<InodeUnpacked>())?;
                    inode::init_early(fs, &mut w);

                    let mut new_subvol = Subvolume::default();
                    create_trans(t, src_dir.inum(), &mut src_dir_u, &mut w, &mut new_subvol,
                                 Some(src_name), owner,
                                 S_IFCHR | WHITEOUT_MODE, dev_t::NONE,
                                 None, SubvolInum::default(), CreateFlags::empty())?;
                    if !src_dir.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
                        quota::acct(fs, quota::qid(&w), quota::Q_INO, 1,
                                    QuotaAcctMode::PREALLOC, &mut QuotaWarnings::new(fs))?;
                    }
                }

                t.commit(None, CommitOpts::new())
            })?;

            assert_eq!(src_inode.inum().inum, src_inode_u.bi_inum, "renamed the wrong inode");
            if let Some(dst_inode) = dst_inode {
                assert_eq!(dst_inode.inum().inum, dst_inode_u.bi_inum, "renamed over the wrong inode");
            }

            src_dir.update_after_write(&trans, &src_dir_u, DIR_ENTRIES_CHANGED);
            if !core::ptr::eq(src_dir, dst_dir) {
                dst_dir.update_after_write(&trans, &dst_dir_u, DIR_ENTRIES_CHANGED);
            }
            src_inode.update_after_write(&trans, &src_inode_u, ATTR_CTIME);
            if let Some(dst_inode) = dst_inode {
                dst_inode.update_after_write(&trans, &dst_inode_u, ATTR_CTIME);
            }

            src_opt_change.finish(&trans)?;
            dst_opt_change.finish(&trans)
        })();

        // Whether it happened or not, the project quota is the inode's, as
        // written:
        let prj = QuotaTypes::QTYP_PRJ;
        for inode in [Some(src_inode), dst_inode].into_iter().flatten() {
            let _ = locks.get(inode).quota_transfer(quota::qid(&inode.inode()), prj,
                                                    QuotaAcctMode::NOCHECK);
        }
        ret
    }
}

/// Dirent @d, in @dir, points at @inum, which isn't there: @err, looking for
/// it in @snapshot. Not a reason to take the filesystem read-only - logged, and
/// check_dirents scheduled.
fn dirent_to_missing_inode(t: &TransAttempt<'_>, d: Dirent<'_>, dir: SubvolInum,
                           inum: SubvolInum, snapshot: u32, err: &BchError)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let mut msg = fs.log().msg();

    write!(msg, "dirent to missing inode: ({err})\n{}\n in: ", d.k().to_text(fs));
    inum_to_path(t, dir, &mut msg)?;
    write!(msg, "\ndir subvol {} inum subvol {} snapshot {snapshot}\n", dir.subvol, inum.subvol);

    // Scheduling the pass takes sb_lock, and may write the superblock
    t.unlock();
    passes::run_explicit(fs, &mut msg, RecoveryPass::check_dirents,
                         RunRecoveryPassFlags::empty())
}
