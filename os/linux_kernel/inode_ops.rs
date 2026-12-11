// SPDX-License-Identifier: GPL-2.0

//! An inode's operations as a trait, InodeOps, declared by vfs_ops!
//! (ops.rs), as the super ops are.
//!
//! A filesystem has a table per kind of inode - a directory's, a regular
//! file's - each a zero-sized type implementing it, with no state: each op is
//! an associated fn. The ops every table has - getattr, setattr, listxattr,
//! the ACLs, fileattr - are the inode's own, InodeAttrs: provided, their
//! HAS_* true unless an impl says otherwise; the rest are each table's.

use core::ffi::CStr;
use core::mem::ManuallyDrop;

use crate::c;
use crate::os::dentry::Dentry;
use crate::os::fiemap::Fiemap;
use crate::os::file::OpeningTmpfile;
use crate::os::iattr::{Chown, Iattr};
use crate::os::caller::{Caller, RawIdmap};
use crate::posix::{dev::dev_t, inode::Owner, mode::umode_t};
use crate::os::ops::{FromRaw, IntoRaw};
use crate::os::path::Path;
use crate::os::posix_acl::{AclType, PosixAcl};
use crate::os::super_block::{FsError, IsInode};
use crate::util::errno::Errno;
use crate::util::ffi::{c_char, opt_bytes_mut};

/// What an inode does whichever of its type's tables it has: InodeOps'
/// provided ops.
pub trait InodeAttrs: IsInode + Sized {
    type Error: Into<Errno>;

    /// All but the owner, which the adapter fills in.
    fn getattr(&self, stat: &mut c::kstat, request_mask: u32);
    /// @attr has passed setattr_prepare(), and its mode is final.
    fn setattr(&self, attr: &mut Iattr, chown: Chown) -> Result<(), Self::Error>;
    fn get_acl(&self, ty: AclType) -> Result<Option<PosixAcl>, Self::Error>;
    /// @acl and @mode as posix_acl_update_mode() left them: @mode only for an
    /// access ACL.
    fn set_acl(&self, acl: Option<&PosixAcl>, ty: AclType, mode: Option<umode_t>) -> Result<(), Self::Error>;
    fn fileattr_get(&self, fa: &mut c::file_kattr);
    fn fileattr_set(&self, dentry: Dentry<'_, Self>, fa: &mut c::file_kattr) -> Result<(), Self::Error>;
    fn listxattr(dentry: Dentry<'_, Self>, buf: Option<&mut [u8]>) -> Result<usize, Self::Error>;
}

crate::vfs_ops! {
    pub trait InodeOps for c::inode_operations, InodeVTable<T: InodeOps> = T;
    type Error: Into<Errno> = FsError<Self::Inode>;
    type Inode: InodeAttrs<Error = Self::Error>;

    /// What d_splice_alias() makes of the inode @dentry names.
    fn lookup(dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, flags: u32) -> *mut c::dentry;
    #[cfg(not(linux_ge = "7.3"))]
    fn create(owner: Owner, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t,
                  excl: bool) -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t,
                 excl: bool)
        { (caller.new_owner(dir.vfs()), dir, dentry, mode, excl) };
    #[cfg(linux_ge = "7.3")]
    fn create(owner: Owner, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t)
        -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t)
        { (caller.new_owner(dir.vfs()), dir, dentry, mode) };
    fn link(old: Dentry<'_, Self::Inode>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>)
        -> Result<(), Self::Error>;
    fn unlink(dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>) -> Result<(), Self::Error>;
    fn symlink(owner: Owner, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, target: &CStr)
        -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, target: &CStr)
        { (caller.new_owner(dir.vfs()), dir, dentry, target) };
    /// NULL for the dentry it was given, instantiated.
    fn mkdir(owner: Owner, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t)
        -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t)
        { (caller.new_owner(dir.vfs()), dir, dentry, mode) };
    fn rmdir(dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>) -> Result<(), Self::Error>;
    fn mknod(owner: Owner, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t,
                 rdev: dev_t) -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, dentry: Dentry<'_, Self::Inode>, mode: umode_t,
                 rdev: dev_t)
        { (caller.new_owner(dir.vfs()), dir, dentry, mode, rdev) };
    /// @whiteout replaces RENAME_WHITEOUT in @flags: the whiteout's owner.
    fn rename(src_dir: &Self::Inode, src: Dentry<'_, Self::Inode>, dst_dir: &Self::Inode,
              dst: Dentry<'_, Self::Inode>, flags: u32, whiteout: Option<Owner>) -> Result<(), Self::Error>
        => from (caller: Caller<'_>, src_dir: &Self::Inode, src: Dentry<'_, Self::Inode>,
                 dst_dir: &Self::Inode, dst: Dentry<'_, Self::Inode>, flags: u32)
        {
            let whiteout = (flags & c::RENAME_WHITEOUT != 0).then(|| caller.new_owner(src_dir.vfs()));
            (src_dir, src, dst_dir, dst, flags & !c::RENAME_WHITEOUT, whiteout)
        };
    fn tmpfile(owner: Owner, dir: &Self::Inode, file: OpeningTmpfile<'_, Self::Inode>, mode: umode_t)
        -> Result<(), Self::Error>
        => from (caller: Caller<'_>, dir: &Self::Inode, file: OpeningTmpfile<'_, Self::Inode>, mode: umode_t)
        { (caller.new_owner(dir.vfs()), dir, file, mode) };

    fn getattr(path: &Path<Self::Inode>, stat: &mut c::kstat, request_mask: u32, _query_flags: u32)
        -> Result<(), Self::Error>
    {
        path.dentry().inode().getattr(stat, request_mask);
        Ok(())
    }
        => extern (idmap: RawIdmap, path: *const c::path, stat: *mut c::kstat, request_mask: u32,
                   query_flags: u32) -> i32
    {
        // After the op, so no override can report stored ids unmapped
        let (caller, path, stat): (Caller<'_>, &Path<T::Inode>, &mut c::kstat) =
            unsafe { (FromRaw::from_raw(idmap), FromRaw::from_raw(path), FromRaw::from_raw(stat)) };
        let ret = T::getattr(path, &mut *stat, request_mask, query_flags);
        (stat.uid, stat.gid) = caller.owner(path.dentry().inode().vfs());
        IntoRaw::into_raw(ret)
    };
    fn setattr(dentry: Dentry<'_, Self::Inode>, attr: &mut Iattr, chown: Chown)
        -> Result<(), Self::Error>
    {
        dentry.inode().setattr(attr, chown)
    }
        => try_from (caller: Caller<'_>, dentry: Dentry<'_, Self::Inode>, attr: &mut Iattr)
    {
        caller.setattr_prepare(dentry, attr)?;
        let v = dentry.inode().into_ref().vfs();
        caller.setattr_mode(v, attr);
        let chown = caller.chown(v, attr);
        Ok((dentry, attr, chown))
    };
    fn get_inode_acl(inode: &Self::Inode, ty: AclType) -> Result<Option<PosixAcl>, Self::Error>
    {
        inode.get_acl(ty)
    }
        => extern (inode: *mut c::inode, ty: i32, rcu: bool) -> *mut c::posix_acl
    {
        // An RCU walk can't sleep, as a lookup may: ECHILD, to try again
        // without
        if rcu {
            return Errno::ECHILD.err_ptr();
        }
        IntoRaw::into_raw(unsafe { T::get_inode_acl(FromRaw::from_raw(inode), FromRaw::from_raw(ty)) })
    };
    fn set_acl(dentry: Dentry<'_, Self::Inode>, acl: Option<ManuallyDrop<PosixAcl>>, ty: AclType,
               mode: Option<umode_t>) -> Result<(), Self::Error>
    {
        dentry.inode().set_acl(acl.as_deref(), ty, mode)
    }
        => try_from (caller: Caller<'_>, dentry: Dentry<'_, Self::Inode>, acl: Option<ManuallyDrop<PosixAcl>>,
                     ty: AclType)
    {
        if ty == AclType::Access {
            let (mode, acl) = caller.acl_update_mode(dentry.inode().vfs(), acl)?;
            Ok((dentry, acl, ty, Some(mode)))
        } else {
            Ok((dentry, acl, ty, None))
        }
    };
    fn fileattr_get(dentry: Dentry<'_, Self::Inode>, fa: &mut c::file_kattr) -> Result<(), Self::Error>
    {
        dentry.inode().fileattr_get(fa);
        Ok(())
    };
    /// vfs_fileattr_set() has checked the caller owns the inode.
    fn fileattr_set(dentry: Dentry<'_, Self::Inode>, fa: &mut c::file_kattr) -> Result<(), Self::Error>
    {
        dentry.inode().fileattr_set(dentry, fa)
    }
        => from (_caller: Caller<'_>, dentry: Dentry<'_, Self::Inode>, fa: &mut c::file_kattr)
        { (dentry, fa) };

    /// @dentry None in an RCU walk.
    fn get_link(dentry: Option<Dentry<'_, Self::Inode>>, inode: &Self::Inode, done: &mut c::delayed_call)
        -> *const c_char;
    fn fiemap(inode: &Self::Inode, info: Fiemap<'_>, start: u64, len: u64) -> Result<(), Self::Error>;
    /// @buf None for how many bytes the list would take.
    fn listxattr(dentry: Dentry<'_, Self::Inode>, buf: Option<&mut [u8]>) -> Result<usize, Self::Error>
    {
        <Self::Inode as InodeAttrs>::listxattr(dentry, buf)
    }
        => extern (dentry: *mut c::dentry, buf: *mut c_char, size: usize) -> isize
    {
        // SAFETY: the VFS's: a dentry of ours, and @size bytes at @buf, or NULL
        let r = unsafe { T::listxattr(Dentry::borrow_raw(dentry), opt_bytes_mut(buf.cast(), size)) };
        IntoRaw::into_raw(r)
    };
}
