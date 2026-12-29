// SPDX-License-Identifier: GPL-2.0

//! Paths: Path, one the VFS passes an op; and from userspace, resolved and
//! held until they drop: UserPath, a path looked up; and Creating and
//! Removing, a path's last component to create or remove, with its parent
//! locked and its mount's write access held.
//!
//! Each ends on the mount of the ioctl's file, or is EXDEV: the ioctl's
//! permission checks and new owners go through that mount. The walk there
//! may cross other mounts - an absolute path from AT_FDCWD starts on / -
//! each directory on the way checked by the VFS through its own mount; only
//! where it ends is the ioctl's.
//!
//! The VFS's helpers for the last two changed twice. Before 6.18 they're
//! user_path_create() and done_path_create(), and the removal lookup,
//! user_path_locked_at(), takes the parent's lock without the write access -
//! which nests outside it - so that's dropped, the access taken, the lock
//! retaken, and the victim revalidated: still hashed, still the parent's.
//! 7.2 dropped the removal lookup by dirfd and user pointer: it's
//! user_path_at(), then start_removing_dentry() to lock the parent and
//! revalidate the victim under the lock.

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ptr::NonNull;

use crate::c;
use crate::errcode::{BchError, Errcode};
use crate::util::errno::{Errno, errptr_to_result, ret_to_result_void};
use crate::util::ffi::c_char;

use crate::os::dentry::Dentry;
use crate::os::file::{Any, File};
use crate::os::ioctl::UserStr;
use crate::os::kernel::PATH_MAX;
use crate::os::ops::from_raw;
use crate::os::super_block::{IsInode, SuperBlock, SuperOps};
use crate::posix::mode::umode_t;

fn user_ptr(addr: u64) -> *const c_char {
    addr as usize as *const c_char
}

/// EXDEV unless @path is on @file's mount, and of @sb, whose inodes it then
/// has.
fn on_mount<T: SuperOps>(path: &c::path, file: &File, sb: &SuperBlock<T>) -> Result<(), BchError> {
    // SAFETY: held by @path
    let dentry = unsafe { Dentry::<Any>::borrow_raw(path.dentry) };
    if path.mnt == file.mnt() && dentry.on(sb).is_some() { Ok(()) } else { Err(Errcode::EXDEV_not_on_ioctl_mount.into()) }
}

/// A path the VFS passes an op - getattr's - held for the call: of the
/// filesystem whose inodes are I.
#[repr(transparent)]
pub struct Path<I = Any>(c::path, PhantomData<I>);

from_raw! {
    &'a Path<I> [I: IsInode] = *const c::path => |r| &*r.cast();
}

impl<I> Path<I> {
    pub fn dentry(&self) -> Dentry<'_, I> {
        // SAFETY: held, its inode an I, as the FromRaw row has it
        unsafe { Dentry::borrow_raw(self.0.dentry) }
    }
}

/// A path looked up, on @file's mount: path_put() when it drops.
pub struct UserPath<I = Any>(c::path, PhantomData<I>);

impl UserPath {
    pub fn at<T: SuperOps>(file: &File, sb: &SuperBlock<T>, dirfd: i32, name: u64) -> Result<UserPath<T::Inode>, BchError> {
        Self::lookup(file, sb, |p| unsafe { c::user_path_at(dirfd, user_ptr(name), c::LOOKUP_FOLLOW, p) })
    }

    /// @name, a userspace string naming one entry in @file, a directory:
    /// EINVAL if it's empty, has a '/', or is "." or "..".
    pub fn child<T: SuperOps>(file: &File, sb: &SuperBlock<T>, name: u64) -> Result<UserPath<T::Inode>, BchError> {
        let name = UserStr::read(name, PATH_MAX)?;
        let n = name.as_cstr().to_bytes();
        if n.is_empty() || n.contains(&b'/') || n == b"." || n == b".." {
            return Err(Errno::EINVAL.into());
        }
        Self::lookup(file, sb, |p| unsafe {
            c::vfs_path_lookup(file.dentry(), file.mnt().cast(), name.as_cstr().as_ptr().cast(), 0, p)
        })
    }

    fn lookup<T: SuperOps>(file: &File, sb: &SuperBlock<T>, lookup: impl FnOnce(*mut c::path) -> i32)
        -> Result<UserPath<T::Inode>, BchError>
    {
        let mut p = MaybeUninit::uninit();
        ret_to_result_void(lookup(p.as_mut_ptr()))?;
        // SAFETY: the lookup filled it in
        let p = UserPath(unsafe { p.assume_init() }, PhantomData);
        on_mount(&p.0, file, sb)?;
        Ok(p)
    }
}

impl<I> UserPath<I> {
    pub fn dentry(&self) -> Dentry<'_, I> {
        unsafe { Dentry::borrow_raw(self.0.dentry) }
    }
}

impl<I> Drop for UserPath<I> {
    fn drop(&mut self) {
        unsafe { c::path_put(&self.0) }
    }
}

/// A last component to create - @dentry, negative unless it exists - in
/// @path, the parent, locked, its mount writable and @file's.
pub struct Creating<I = Any> {
    path:   c::path,
    dentry: *mut c::dentry,
    _inode: PhantomData<I>,
}

impl Creating {
    pub fn start<T: SuperOps>(file: &File, sb: &SuperBlock<T>, dirfd: i32, name: u64)
        -> Result<Creating<T::Inode>, BchError>
    {
        let mut path = MaybeUninit::uninit();
        // SAFETY: the VFS's, filling in @path if it succeeds
        let dentry = unsafe {
            #[cfg(linux_ge = "6.18")]
            let d = c::start_creating_user_path(dirfd, user_ptr(name), path.as_mut_ptr(), 0);
            #[cfg(not(linux_ge = "6.18"))]
            let d = c::user_path_create(dirfd, user_ptr(name), path.as_mut_ptr(), 0);
            d
        };
        let dentry = errptr_to_result(NonNull::new(dentry).expect("a dentry, or an error"))?.as_ptr();
        let c = Creating { path: unsafe { path.assume_init() }, dentry, _inode: PhantomData };
        on_mount(&c.path, file, sb)?;
        Ok(c)
    }
}

impl<I> Creating<I> {
    /// The dentry to create: negative.
    pub fn dentry(&self) -> Dentry<'_, I> {
        unsafe { Dentry::borrow_raw(self.dentry) }
    }

    /// The directory it's in, held and locked.
    pub fn dir(&self) -> Dentry<'_, I> {
        unsafe { Dentry::borrow_raw(self.path.dentry) }
    }

    /// Whether the LSMs allow a directory of @mode here: security_path_mkdir().
    pub fn may_mkdir(&self, mode: umode_t) -> Result<(), Errno> {
        ret_to_result_void(unsafe { c::security_path_mkdir(&self.path, self.dentry, mode.0) })
    }

    /// The directory made here, told to fsnotify: fsnotify_mkdir().
    pub fn notify_mkdir(&self) {
        unsafe { c::fsnotify_mkdir((*self.path.dentry).d_inode, self.dentry) }
    }
}

impl<I> Drop for Creating<I> {
    fn drop(&mut self) {
        #[cfg(linux_ge = "6.18")]
        unsafe { c::end_creating_path(&self.path, self.dentry) }
        #[cfg(not(linux_ge = "6.18"))]
        unsafe { c::done_path_create(&mut self.path, self.dentry) }
    }
}

/// A last component to remove, @victim, in @path, the parent, locked, its
/// mount writable and @file's.
pub struct Removing<I = Any> {
    path:   c::path,
    victim: *mut c::dentry,
    _inode: PhantomData<I>,
}

impl Removing {
    pub fn start<T: SuperOps>(file: &File, sb: &SuperBlock<T>, dirfd: i32, name: u64)
        -> Result<Removing<T::Inode>, BchError>
    {
        let mut path = MaybeUninit::<c::path>::uninit();
        let victim = unsafe { start_removing(dirfd, user_ptr(name), path.as_mut_ptr()) };
        let victim = errptr_to_result(NonNull::new(victim).expect("a dentry, or an error"))?.as_ptr();
        let r = Removing { path: unsafe { path.assume_init() }, victim, _inode: PhantomData };
        on_mount(&r.path, file, sb)?;
        Ok(r)
    }
}

impl<I> Removing<I> {
    /// The dentry to remove.
    pub fn victim(&self) -> Dentry<'_, I> {
        unsafe { Dentry::borrow_raw(self.victim) }
    }

    /// The directory it's in, held and locked.
    pub fn dir(&self) -> Dentry<'_, I> {
        unsafe { Dentry::borrow_raw(self.path.dentry) }
    }

    /// The directory removed, told to fsnotify: fsnotify_rmdir().
    pub fn notify_rmdir(&self) {
        unsafe { c::fsnotify_rmdir((*self.path.dentry).d_inode, self.victim) }
    }
}

impl<I> Drop for Removing<I> {
    fn drop(&mut self) {
        #[cfg(linux_ge = "6.18")]
        unsafe { c::end_removing_path(&self.path, self.victim) }
        #[cfg(not(linux_ge = "6.18"))]
        unsafe { c::done_path_create(&mut self.path, self.victim) }
    }
}

/// # Safety
/// @name a user pointer, @path for the parent: filled in, held, if it succeeds.
#[cfg(all(linux_ge = "6.18", not(linux_ge = "7.2")))]
unsafe fn start_removing(dirfd: i32, name: *const c_char, path: *mut c::path) -> *mut c::dentry {
    unsafe { c::start_removing_user_path_at(dirfd, name, path) }
}

#[cfg(linux_ge = "7.2")]
unsafe fn start_removing(dirfd: i32, name: *const c_char, path: *mut c::path) -> *mut c::dentry {
    unsafe {
        let mut victim = MaybeUninit::<c::path>::uninit();
        let ret = c::user_path_at(dirfd, name, 0, victim.as_mut_ptr());
        if let Some(e) = Errno::new(ret) {
            return e.err_ptr();
        }
        let victim = victim.assume_init();

        let ret = c::mnt_want_write(victim.mnt);
        if let Some(e) = Errno::new(ret) {
            c::path_put(&victim);
            return e.err_ptr();
        }

        let parent = c::dget_parent(victim.dentry);
        let child = c::start_removing_dentry(parent, victim.dentry);
        if errptr_to_result(NonNull::new(child).expect("a dentry, or an error")).is_err() {
            c::dput(parent);
            c::mnt_drop_write(victim.mnt);
            c::path_put(&victim);
            return child;
        }
        // The parent's path, with the victim's mount reference: child is a
        // reference of its own
        *path = c::path { mnt: victim.mnt, dentry: parent };
        c::dput(victim.dentry);
        child
    }
}

#[cfg(not(linux_ge = "6.18"))]
unsafe fn start_removing(dirfd: i32, name: *const c_char, path: *mut c::path) -> *mut c::dentry {
    unsafe {
        let victim = c::user_path_locked_at(dirfd, name, path);
        if errptr_to_result(NonNull::new(victim).expect("a dentry, or an error")).is_err() {
            return victim;
        }
        let dir = (*(*path).dentry).d_inode;

        c::inode_unlock(dir);
        let mut ret = c::mnt_want_write((*path).mnt);
        c::inode_lock(dir);

        // A NULL pprev: unhashed, d_unhashed()
        if ret == 0 && ((*victim).d_hash.pprev.is_null() || (*victim).d_parent != (*path).dentry) {
            c::mnt_drop_write((*path).mnt);
            ret = -(c::ENOENT as i32);
        }
        if let Some(e) = Errno::new(ret) {
            c::inode_unlock(dir);
            c::dput(victim);
            c::path_put(path);
            return e.err_ptr();
        }
        victim
    }
}
