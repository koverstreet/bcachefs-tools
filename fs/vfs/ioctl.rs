// SPDX-License-Identifier: GPL-2.0

//! A mounted filesystem's file ioctls, and their dispatch,
//! fs_file_ioctl() - the filesystem's file_operations'. Here are those
//! tied to the VFS: to the file, its inode, the mount. Those that only need
//! the filesystem are posix/ioctl.rs's, and the rest go to the filesystem's
//! dispatch, fs_ioctl().
//!
//! A subvolume is created as mkdir(2) makes a directory - the same lookup,
//! permission and security checks, the caller's umask - and destroyed as
//! rmdir(2) removes one, with MAY_WRITE on the subvolume's root; the path
//! handling is path.rs's. Each takes create_lock, for write, around the
//! create: a snapshot is of the subvolume as written, so new dirtiers are
//! held off and the dirty pages flushed - writeback write-protects every
//! mapping of a dirty folio, so a store through mmap traps to page_mkwrite,
//! which takes create_lock for read, and waits.
//!
//! FS_IOC_GETVERSION and FS_IOC_{GET,SET}FSLABEL are the VFS's numbers, bound
//! from the kernel's headers, so their Ioctl impls are here: bcachefs_ioctl.rs's
//! ioctl! table is of numbers it defines.

#![allow(non_camel_case_types)]

use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt};
use crate::c;
use crate::os::kernel::FSLABEL_MAX;
use crate::alloc::disk_groups_format;
use crate::bcachefs_ioctl::{IoctlPreadRaw, IoctlSubvolume, IoctlSubvolumeV2,
    FSOP_GOING_FLAGS_DEFAULT, FSOP_GOING_FLAGS_LOGFLUSH, FSOP_GOING_FLAGS_NOLOGFLUSH,
    PreadRawFlags, BCH_IOCTL_SNAPSHOT_TREE, BCH_IOCTL_SNAPSHOT_TREE_v2,
    BCH_IOCTL_SUBVOLUME_CREATE, BCH_IOCTL_SUBVOLUME_CREATE_v2, BCH_IOCTL_SUBVOLUME_DESTROY,
    BCH_IOCTL_SUBVOLUME_DESTROY_v2, BCH_IOCTL_SUBVOLUME_LIST, BCH_IOCTL_SUBVOLUME_TO_PATH,
    BCHFS_IOC_CLEAR_DAMAGE, BCHFS_IOC_GET_DAMAGE, BCHFS_IOC_PREAD_RAW,
    BCHFS_IOC_PROPAGATE_REFLINK_P_OPTS, BCHFS_IOC_READDIR_FLAGS, BCHFS_IOC_REINHERIT_ATTRS,
    BCHFS_IOC_SET_REFLINK_P_MAY_UPDATE_OPTS, BCHFS_IOC_UNPOISON, FS_IOC_GOINGDOWN};
use crate::data::{extents::ReadFlags, read::ReadErrReport};
use crate::posix::dirent_format::{DType, DIRENT_NAME_MAX};
use crate::posix::dev::dev_t;
use crate::posix::mode::{umode_t, S_IFDIR};
use crate::posix::dirent::Dirent;
use crate::posix::inode::find_by_inum_snapshot;
use crate::posix::namei::{CreateFlags, PathUp};
use crate::snapshots::subvolume::{self, SubvolInum};
use crate::posix::{dirent, str_hash, namei};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::posix::inode_opts::reinherit_attrs as reinherit;
use crate::util::os_str::{OsStr, OsStrExt};
use crate::posix::ioctl::{get_damage, get_label, readdir_flags, reflink_p_propagate_opts, reflink_p_set_may_update_opts, snapshot_tree_v1, snapshot_tree_v2, subvolume_list, subvolume_to_path, unpoison};
use crate::init::{chardev::{ioctl_ret, copy_err_msg, fs_ioctl, ErrMsg, V2}, damage};
use crate::util::alloc::Vec;
use crate::os::file::File;
use super::file::InodeFile;
use super::super_block::SuperBlock;
use crate::os::ioctl::{Handle as _, UserArg, UserStr};
use crate::util::ioctl::{dir, Ioctl};
use crate::os::kernel::{capable, current_umask, Capability};
use crate::util::Printbuf;
use crate::os::iov_iter::IovIter;
use crate::posix::inode_info::{InodeInfo, InodeRef};
use crate::vfs::direct::direct_io_read;
use crate::os::kiocb::{Kiocb, Taken};
use crate::os::caller::Caller;
use crate::util::errno::Errno;
use crate::os::mount::WriteAccess;
use crate::os::path::{Creating, Removing, UserPath};
use crate::os::super_block::IsInode;
use crate::{message, btree_trans, prt};
use core::mem::{offset_of, MaybeUninit};
use pin_init::stack_try_pin_init;
use kernel::uaccess::UserPtr;

const LABEL_SIZE: usize = disk_groups_format::LABEL_SIZE as usize;

pub struct FS_IOC_GETVERSION;
impl Ioctl for FS_IOC_GETVERSION {
    const OPCODE: u32 = c::FS_IOC_GETVERSION;
    /// A long, by the number: every filesystem's written a u32.
    type Arg = u32;
    type Dir = dir::R;
}

pub struct FS_IOC_GETFSLABEL;
impl Ioctl for FS_IOC_GETFSLABEL {
    const OPCODE: u32 = c::FS_IOC_GETFSLABEL;
    type Arg = [u8; FSLABEL_MAX];
    type Dir = dir::R;
}

pub struct FS_IOC_SETFSLABEL;
impl Ioctl for FS_IOC_SETFSLABEL {
    const OPCODE: u32 = c::FS_IOC_SETFSLABEL;
    type Arg = [u8; FSLABEL_MAX];
    type Dir = dir::W;
}

/* The dispatch */

/// @file's - @inode's, and @regular if it's a regular file's.
fn file_ioctl(file: &File, inode: &InodeInfo, regular: Option<&File<InodeFile>>, cmd: u32, user: UserPtr)
    -> Result<isize, BchError>
{
    let fs = inode.fs();
    let subvol = inode.inum().subvol;

    match cmd {
        <FS_IOC_GETVERSION as Ioctl>::OPCODE =>
            FS_IOC_GETVERSION::output(user, || Ok(inode.vfs().generation())),
        <FS_IOC_GETFSLABEL as Ioctl>::OPCODE =>
            FS_IOC_GETFSLABEL::arg(user, |a| get_label(fs, a)),
        <FS_IOC_SETFSLABEL as Ioctl>::OPCODE =>
            FS_IOC_SETFSLABEL::arg(user, |a| set_label(fs, file, a)),
        <FS_IOC_GOINGDOWN as Ioctl>::OPCODE =>
            FS_IOC_GOINGDOWN::arg(user, |a| goingdown(inode.sb(), a)),
        <BCHFS_IOC_GET_DAMAGE as Ioctl>::OPCODE =>
            BCHFS_IOC_GET_DAMAGE::vstruct(user, |a| get_damage(fs, inode.inum(), a)),
        <BCHFS_IOC_CLEAR_DAMAGE as Ioctl>::OPCODE =>
            BCHFS_IOC_CLEAR_DAMAGE::no_arg(|| clear_damage(file, inode)),
        <BCHFS_IOC_READDIR_FLAGS as Ioctl>::OPCODE => {
            let (dir, caller) = (inode.inum(), file.caller());
            let is_dir = inode.vfs().is_dir();
            BCHFS_IOC_READDIR_FLAGS::arg(user, |a| readdir_flags(fs, dir, is_dir,
                |t, n, out| readdir_visible(t, caller, n, dir, out), a))
        }
        <BCH_IOCTL_SUBVOLUME_LIST as Ioctl>::OPCODE => {
            let (start, caller) = (subvol_root(fs, subvol)?, file.caller());
            BCH_IOCTL_SUBVOLUME_LIST::arg(user, |a| subvolume_list(fs, subvol,
                |t, root, out| subvol_visible(t, caller, root, start, out), a))
        }
        <BCH_IOCTL_SUBVOLUME_TO_PATH as Ioctl>::OPCODE => {
            let caller = file.caller();
            BCH_IOCTL_SUBVOLUME_TO_PATH::arg(user, |a| subvolume_to_path(fs,
                |t, root, out| to_path_visible(t, caller, root, out), a))
        }
        <BCH_IOCTL_SNAPSHOT_TREE as Ioctl>::OPCODE =>
            BCH_IOCTL_SNAPSHOT_TREE::arg(user, |a| snapshot_tree_v1(fs, subvol, a)),
        <BCH_IOCTL_SNAPSHOT_TREE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_SNAPSHOT_TREE_v2::arg(user, |a| snapshot_tree_v2(fs, subvol, a)),
        <BCHFS_IOC_SET_REFLINK_P_MAY_UPDATE_OPTS as Ioctl>::OPCODE =>
            BCHFS_IOC_SET_REFLINK_P_MAY_UPDATE_OPTS::no_arg(|| {
                let _write = WriteAccess::get(file)?;
                reflink_p_set_may_update_opts(fs, inode.inum())
            }),
        <BCHFS_IOC_PROPAGATE_REFLINK_P_OPTS as Ioctl>::OPCODE =>
            BCHFS_IOC_PROPAGATE_REFLINK_P_OPTS::no_arg(|| {
                if !file.caller().owns(inode.vfs()) && !capable(Capability::SysAdmin) {
                    return fs.throw(Errcode::EPERM_non_admin_or_owner);
                }
                let _write = WriteAccess::get(file)?;
                reflink_p_propagate_opts(fs, inode.inum())
            }),
        <BCHFS_IOC_UNPOISON as Ioctl>::OPCODE =>
            BCHFS_IOC_UNPOISON::input(user, |a| {
                let _write = WriteAccess::get(file)?;
                unpoison(fs, inode.inum(), || file.caller().owns(inode.vfs()), a)
            }),
        // The argument is the name's address
        <BCHFS_IOC_REINHERIT_ATTRS as Ioctl>::OPCODE => {
            let name = UserStr::read(user.as_mut_ptr() as u64, DIRENT_NAME_MAX as usize + 1)?;
            reinherit_attrs(file, inode, OsStr::from_bytes(name.as_cstr().to_bytes()))
        }
        c::FS_IOC_SETVERSION => Err(Errcode::ENOTTY_setversion.into()),
        <BCH_IOCTL_SUBVOLUME_CREATE as Ioctl>::OPCODE =>
            BCH_IOCTL_SUBVOLUME_CREATE::input(user, |a| subvolume_create(inode.sb(), file, a, ErrMsg::Log)),
        <BCH_IOCTL_SUBVOLUME_CREATE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_SUBVOLUME_CREATE_v2::input(user, |a| {
                let (a, err) = a.split();
                subvolume_create(inode.sb(), file, a, err)
            }),
        <BCH_IOCTL_SUBVOLUME_DESTROY as Ioctl>::OPCODE =>
            BCH_IOCTL_SUBVOLUME_DESTROY::input(user, |a| subvolume_destroy(inode.sb(), file, a, ErrMsg::Log)),
        <BCH_IOCTL_SUBVOLUME_DESTROY_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_SUBVOLUME_DESTROY_v2::input(user, |a| {
                let (a, err) = a.split();
                subvolume_destroy(inode.sb(), file, a, err)
            }),
        <BCHFS_IOC_PREAD_RAW as Ioctl>::OPCODE =>
            BCHFS_IOC_PREAD_RAW::arg(user, |a| match regular {
                Some(file) => pread_raw(file, inode, a),
                None       => Err(Errcode::EINVAL_pread_raw_not_regular.into()),
            }),
        _ => fs_ioctl(fs, cmd, user),
    }
}

pub(crate) fn fs_file_ioctl(file: &File, inode: &InodeInfo, regular: Option<&File<InodeFile>>,
                            cmd: u32, arg: usize) -> isize {
    ioctl_ret(file_ioctl(file, inode, regular, cmd, UserPtr::from_addr(arg as usize)))
}

/// A 32-bit caller's: the ioctls whose numbers differ only by their
/// argument's size - misnamed, they take an int either way - as the native
/// ones, and the label's. None for any other.
#[cfg(CONFIG_COMPAT)]
pub(crate) fn fs_file_compat_ioctl(file: &File, inode: &InodeInfo, regular: Option<&File<InodeFile>>,
                                   cmd: u32, arg: usize) -> Option<isize> {
    let cmd = match cmd {
        c::FS_IOC32_GETFLAGS   => c::FS_IOC_GETFLAGS,
        c::FS_IOC32_SETFLAGS   => c::FS_IOC_SETFLAGS,
        c::FS_IOC32_GETVERSION => c::FS_IOC_GETVERSION,
        c::FS_IOC_GETFSLABEL | c::FS_IOC_SETFSLABEL => cmd,
        _ => return None,
    };
    Some(fs_file_ioctl(file, inode, regular, cmd, crate::os::ioctl::compat_ptr(arg as u32)))
}

/* The handlers */

/// BCHFS_IOC_REINHERIT_ATTRS: the inode named @name in @dir takes on again the
/// options it would inherit from @dir - and the project, quota and all.
///
/// No permission check: opening @dir took MAY_READ, which lists @name
/// already, and the inode only takes on what a rename into @dir would give it.
fn reinherit_attrs(file: &File, dir: &InodeInfo, name: &OsStr) -> Result<isize, BchError> {
    let fs = dir.fs();
    let hash = str_hash::hash_info_init(fs, &dir.inode())?;
    let inum = dirent::lookup(fs, dir.inum(), &hash, name)?;
    let trans = btree_trans!(fs);
    let inode = trans.lockrestart_do(|t| InodeInfo::get_trans(t, inum))?;
    // Ended before the update locks, which are taken outside transactions
    drop(trans);

    let _write = WriteAccess::get(file)?;
    let locks = InodeInfo::update_lock_all([dir, &inode]);
    let lock = locks.get(&inode);

    lock.inherit_project(dir)?;
    lock.write_inode_if(0, |_, bi| Ok(reinherit(bi, &dir.inode())))?;
    // C's "did work": always, as C's inode write returned 0 whether or not
    // it wrote
    Ok(1)
}

impl V2 for IoctlSubvolumeV2 {
    type V1 = IoctlSubvolume;
    fn split(self) -> (IoctlSubvolume, ErrMsg) {
        (IoctlSubvolume { flags: self.flags, dirfd: self.dirfd, mode: self.mode, pad: self.pad,
                               dst_ptr: self.dst_ptr, src_ptr: self.src_ptr },
         ErrMsg::User(self.err))
    }
}

fn subvolume_create(sb: &SuperBlock, file: &File, a: IoctlSubvolume, err: ErrMsg)
    -> Result<(), BchError>
{
    let mut msg = Printbuf::new();
    let ret = create_subvolume(sb, file, a, &mut msg);
    err.report(&mut msg, ret, |ret, msg| sb.fs().log().err_msg(ret, crate::message!("{}", msg)))
}

/// BCH_IOCTL_SUBVOLUME_CREATE: a subvolume at @a.dst_ptr - with
/// SubvolFlags::SNAPSHOT_CREATE a snapshot, of the subvolume @a.src_ptr is in,
/// or else the one the new directory's in.
fn create_subvolume(sb: &SuperBlock, file: &File, a: IoctlSubvolume, err: &mut Printbuf)
    -> Result<(), BchError>
{
    use Errcode as E;
    use crate::bcachefs_ioctl::SubvolFlags as F;
    let fs = sb.fs();

    let Some(flags) = a.flags.known() else {
        prt!(err, "invalid flags");
        return fs.throw(E::EINVAL_subvol_create_bad_flags);
    };
    if !flags.contains(F::SNAPSHOT_CREATE) && (a.src_ptr != 0 || flags.contains(F::SNAPSHOT_RO)) {
        prt!(err, "invalid flags");
        return fs.throw(E::EINVAL_subvol_create_flags_mismatch);
    }

    let mut create_flags = CreateFlags::SUBVOL;
    if flags.contains(F::SNAPSHOT_CREATE) {
        create_flags |= CreateFlags::SNAPSHOT;
    }
    if flags.contains(F::SNAPSHOT_RO) {
        create_flags |= CreateFlags::SNAPSHOT_RO;
    }

    // Held until the snapshot's made, as C held it
    let src = (a.src_ptr != 0).then(|| UserPath::at(file, sb, a.dirfd as i32, a.src_ptr, c::LOOKUP_FOLLOW))
        .transpose()
        .map_err(|e| if e == Errno::EXDEV {
            prt!(err, "src_path not on the mount the ioctl was called on");
            fs.err(Errcode::EXDEV_create_subvol_src)
        } else {
            e.into()
        })?;
    let mut snapshot_src = src.as_ref().map_or_else(SubvolInum::default, |src| src.dentry().inode().inum());

    let dst = Creating::start(file, sb, a.dirfd as i32, a.dst_ptr)
        .map_err(|e| if e == Errno::EXDEV {
            prt!(err, "dst_path not on the mount the ioctl was called on");
            fs.err(Errcode::EXDEV_create_subvol_dst)
        } else {
            e.into()
        })?;
    let (dentry, dir) = (dst.dentry(), dst.dir().inode());
    let caller = file.caller();
    caller.may_create(dir.vfs(), dentry).map_err(|e| {
        if e == Errno::EEXIST {
            fs.err(E::EEXIST_subvolume_create)
        } else if e == Errno::ENOENT {
            fs.err(E::ENOENT_directory_dead)
        } else if e == Errno::EOVERFLOW {
            prt!(err, "current uid/gid not mapped into fs namespace");
            fs.err(E::EOVERFLOW_create_subvol_ids)
        } else {
            e.into()
        }
    })?;

    let mut mode = umode_t(a.mode);
    if sb.flags() & c::SB_POSIXACL == 0 {
        mode &= !current_umask();
    }
    dst.may_mkdir(mode)?;

    if flags.contains(F::SNAPSHOT_CREATE) && a.src_ptr == 0 {
        snapshot_src.subvol = dir.inum().subvol;
    }

    // As btrfs: anyone may make a subvolume, but only snapshot one they own
    if flags.contains(F::SNAPSHOT_CREATE) &&
       !caller.owns(InodeInfo::get(fs, subvol_root(fs, snapshot_src.subvol)?)?.vfs()) {
        return fs.throw(E::EPERM_non_admin_or_owner);
    }

    let inode = {
        let _create = fs.snapshots.create_lock.write();
        if flags.contains(F::SNAPSHOT_CREATE) {
            let umount = sb.umount().read();
            sb.sync_inodes(&umount);
        }
        dir.create_dentry(caller.new_owner(dir.vfs()), dentry, mode | S_IFDIR, dev_t::NONE, snapshot_src, create_flags)?
    };

    dentry.set_casefold_ops(inode.vfs());
    dentry.instantiate(inode);
    dst.notify_mkdir();
    Ok(())
}

fn subvol_root(fs: &Fs, subvol: u32) -> Result<SubvolInum, BchError> {
    let trans = btree_trans!(fs);
    let inum = trans.lockrestart_do(|t| Ok(subvolume::lookup_not_deleted(t, subvol)?.inode.get()))?;
    Ok(SubvolInum { subvol, inum })
}

/// BCH_IOCTL_SUBVOLUME_DESTROY: the subvolume whose root is @a.dst_ptr,
/// unlinked, and deleted.
fn subvolume_destroy(sb: &SuperBlock, file: &File, a: IoctlSubvolume, err: ErrMsg)
    -> Result<(), BchError>
{
    let fs = sb.fs();
    let ret = (|| {
        if !a.flags.is_empty() {
            return fs.throw(Errcode::EINVAL_subvol_destroy_bad_flags);
        }

        let r = Removing::start(file, sb, a.dirfd as i32, a.dst_ptr)
            .map_err(|e| if e == Errno::EXDEV { fs.err(Errcode::EXDEV_destroy_subvol) } else { e.into() })?;
        let (victim, dir) = (r.victim(), r.dir().inode());

        file.caller().may(victim.inode().vfs(), c::MAY_WRITE)?;
        dir.unlink_dentry(victim, true)?;
        r.notify_rmdir();
        victim.invalidate();
        Ok(())
    })();
    // Nothing here says more than the error: no message, to log or copy
    err.report(&mut Printbuf::new(), ret, |ret, _| ret)
}

/// BCHFS_IOC_PREAD_RAW: an O_DIRECT read that reports the errors it hit -
/// checksum, I/O, decompression - rather than failing on them, and with
/// PreadRawFlags::NO_POISON_CHECK, reads poisoned extents. The bytes read.
fn pread_raw(file: &File<InodeFile>, inode: &InodeInfo, user: UserArg<IoctlPreadRaw>)
    -> Result<isize, BchError>
{
    let fs = inode.fs();
    let a = user.read()?;
    if a.flags.known().is_none() || a.err.pad != 0 {
        return fs.throw(Errcode::EINVAL_pread_raw_args);
    }
    if a.len == 0 {
        return Ok(0);
    }
    if file.flags() & c::O_DIRECT == 0 {
        return fs.throw(Errcode::EINVAL_pread_raw_not_direct);
    }
    if !file.caller().owns(inode.vfs()) {
        return fs.throw(Errcode::EPERM_non_admin_or_owner);
    }

    let pos = a.offset as c::loff_t;
    file.verify_read(pos, a.len as usize)?;

    let mut iter = MaybeUninit::uninit();
    let mut iter = IovIter::user_dest(&mut iter, a.buf, a.len as usize)?;
    let mut kiocb = MaybeUninit::uninit();
    let mut kiocb = Kiocb::sync(&mut kiocb, file, pos);

    let flags = if a.flags.contains(PreadRawFlags::NO_POISON_CHECK) {
        ReadFlags::no_poison_check
    } else {
        ReadFlags::empty()
    };

    // The reads' completions add to it, under its lock
    stack_try_pin_init!(let report: ReadErrReport =? ReadErrReport::init());

    let mut ret = direct_io_read(&mut kiocb, &mut iter, flags, Some(&*report)).map(|n| match n {
        Taken::Done(n)   => n as isize,
        Taken::Queued(_) => unreachable!("a sync kiocb, queued"),
    });

    let mut errs = report.errs.lock();
    if user.write_at(offset_of!(IoctlPreadRaw, errors), &errs.errors.into_bits()).is_err() {
        ret = Err(Errcode::EFAULT_pread_raw_errors.into());
    }
    let msg = &mut errs.msg;
    // The message's copy fails the call only if the read succeeded but read
    // nothing, as C had it
    if let (Err(e), Ok(0)) = (copy_err_msg(&a.err, msg, ret.map(|_| ())), &ret) {
        ret = Err(e);
    }
    ret
}

fn set_label(fs: &Fs, file: &File, user: UserArg<[u8; FSLABEL_MAX]>) -> Result<(), BchError> {
    if !capable(Capability::SysAdmin) {
        return fs.throw(Errcode::EPERM_non_admin);
    }

    let mut label = [0u8; LABEL_SIZE];
    user.bytes_at(0, LABEL_SIZE).reader().read_slice(&mut label)?;
    let Some(len) = label.iter().position(|&b| b == 0) else {
        fs.log().err(message!("unable to set label with more than {} bytes", LABEL_SIZE - 1));
        return fs.throw(Errcode::EINVAL_setlabel_too_long);
    };

    let _write = WriteAccess::get(file)?;

    let mut sb = fs.sb_lock();
    // strscpy(): the string and its NUL, what's after left as it was
    sb.sb_mut().label[..=len].copy_from_slice(&label[..=len]);
    fs.write_super_ret(&mut sb)
}

fn goingdown(sb: &SuperBlock, user: UserArg<u32>) -> Result<(), BchError> {
    let fs = sb.fs();
    if !capable(Capability::SysAdmin) {
        return fs.throw(Errcode::EPERM_non_admin);
    }
    let flags = user.read()?;

    let mut msg = fs.log().msg();
    msg.set_suppressed(true); /* cleared by ERO */
    prt!(&mut *msg, "shutdown by ioctl type {flags}");

    match flags {
        // frozen, everything written is on disk; thawed, it stays read-only:
        // unfreeze_fs() sees the shutdown
        FSOP_GOING_FLAGS_DEFAULT => {
            let who = c::freeze_holder_FREEZE_HOLDER_KERNEL;
            sb.freeze(who)?;
            fs.emergency_read_only(&mut msg);
            let _ = sb.thaw(who);
            Ok(())
        }
        FSOP_GOING_FLAGS_LOGFLUSH => {
            let _ = fs.journal_flush();
            fs.emergency_read_only(&mut msg);
            Ok(())
        }
        FSOP_GOING_FLAGS_NOLOGFLUSH => {
            fs.emergency_read_only(&mut msg);
            Ok(())
        }
        _ => fs.throw(Errcode::EINVAL_goingdown_bad_flags),
    }
}

fn clear_damage(file: &File, inode: &InodeInfo) -> Result<(), BchError> {
    // forensic metadata: erasing it takes ownership, as chattr does
    if !file.caller().owns(inode.vfs()) {
        return Err(Errcode::EPERM_clear_damage.into());
    }

    let _write = WriteAccess::get(file)?;

    let trans = btree_trans!(inode.fs());
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| damage::clear(t, inode.inum()))
}

/// The directories from @n's parent up to @start, and @n's path from @start,
/// from one walk: the path given is the one whose permissions were checked.
/// @d_type is None if @n is @start.
struct WalkDown {
    dirs:   Vec<InodeRef>,
    path:   PathUp,
    d_type: Option<DType>,
}

impl WalkDown {
    /// None if the walk doesn't reach @start: @n isn't under it, a rename
    /// raced it, or an inode's gone.
    fn find(t: &TransAttempt<'_, '_>, n: SubvolInum, start: SubvolInum) -> Result<Option<Self>, BchError> {
        let mut path = PathUp::new();
        let mut d_type = None;
        let mut chain: Vec<SubvolInum> = Vec::new();
        let mut snapshot = subvolume::lookup_live(t, n.subvol)?.snapshot();
        let mut cur = n;

        while !namei::subvol_inum_eq(cur, start) {
            // the cap ends a loop: corruption, or a racing rename
            if chain.len() >= 4096 {
                return Ok(None);
            }
            let Some(bi) = find_by_inum_snapshot(t, cur.inum, snapshot, BtreeIterFlags::empty()).found()? else {
                return Ok(None);
            };
            if bi.bi_dir == 0 {
                return Ok(None);
            }

            let mut iter = BtreeIter::uninit(t.trans());
            let Some(d) = namei::inode_get_dirent(t, &mut iter, &bi, &mut snapshot).found()? else {
                return Ok(None);
            };
            let d = Dirent::new(d).expect("a dirent");
            d_type.get_or_insert(d.d_type());
            path.push(d.name())?;

            cur = namei::parent_inum(cur, &bi);
            chain.push(cur)?;
        }

        // Only for a walk that got there: a candidate outside the listing
        // doesn't fill the inode cache
        let mut dirs = Vec::new();
        for inum in chain {
            let Some(dir) = InodeInfo::get_trans(t, inum).found()? else { return Ok(None) };
            dirs.push(dir)?;
        }
        Ok(Some(WalkDown { dirs, path, d_type }))
    }

    /// The permissions a walk down would check: @listing on @n's parent,
    /// MAY_EXEC on the directories above, less @opened, what open() checked
    /// on the start. If they pass, @n's path goes to @out. Unlocked: reading
    /// an ACL takes its own transaction.
    fn visible(&self, t: &TransAttempt<'_, '_>, caller: Caller<'_>, listing: u32, opened: u32,
               out: &mut Printbuf) -> Result<bool, BchError> {
        t.unlock();
        for (k, i) in self.dirs.iter().enumerate() {
            let mut mask = if k == 0 { listing } else { c::MAY_EXEC };
            if k + 1 == self.dirs.len() {
                mask &= !opened;
            }
            if mask != 0 && caller.may(i.vfs(), mask).is_err() {
                return Ok(false);
            }
        }
        t.relock()?;

        out.join("/", self.path.names(), |out, name| out.write_bytes(name));
        Ok(true)
    }
}

/// A recursive READDIR_FLAGS entry's d_type, if the caller may see it. open()
/// checked MAY_READ on @dir.
fn readdir_visible(t: &TransAttempt<'_, '_>, caller: Caller<'_>, n: SubvolInum, dir: SubvolInum,
                   out: &mut Printbuf) -> Result<Option<DType>, BchError> {
    let Some(w) = WalkDown::find(t, n, dir)? else { return Ok(None) };
    let Some(d_type) = w.d_type else { return Ok(None) };
    Ok(w.visible(t, caller, c::MAY_READ, c::MAY_READ, out)?.then_some(d_type))
}

/// No open checked the root.
fn to_path_visible(t: &TransAttempt<'_, '_>, caller: Caller<'_>, n: SubvolInum,
                   out: &mut Printbuf) -> Result<bool, BchError> {
    let Some(w) = WalkDown::find(t, n, SubvolInum::ROOT)? else { return Ok(false) };
    w.visible(t, caller, c::MAY_READ, 0, out)
}

/// @start is the root of @root's parent subvolume.
fn subvol_visible(t: &TransAttempt<'_, '_>, caller: Caller<'_>, root: SubvolInum, start: SubvolInum,
                  out: &mut Printbuf) -> Result<bool, BchError> {
    let Some(w) = WalkDown::find(t, root, start)? else { return Ok(false) };
    w.visible(t, caller, c::MAY_EXEC, 0, out)
}
