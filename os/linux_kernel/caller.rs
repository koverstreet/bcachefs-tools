// SPDX-License-Identifier: GPL-2.0

//! The calling task, as a mount sees it: through the mount's idmap, which
//! maps the ids its users see to the filesystem's. Ownership and permission
//! are as it maps the inode's ids.
//!
//! An id comes two ways: as the mount's users see it - vfsuid_t and
//! vfsgid_t, an iattr's - and as the inode's filesystem has it, kuid_t and
//! kgid_t. What leaves here is what an inode stores: new_owner() and
//! chown().

use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::read_volatile;

use crate::c;
use crate::util::errno::{Errno, ret_to_result_void as ret_to_result};
use crate::os::dentry::Dentry;
use crate::os::file::File;
use crate::os::iattr::{Chown, Iattr};
use crate::os::kernel::{current_fsgid, current_fsuid};
use crate::os::ops::from_raw;
use crate::os::posix_acl::PosixAcl;
use crate::os::super_block::IsInode;
#[cfg(not(linux_ge = "7.0"))]
use crate::os::super_block::SuperOps;
use crate::os::vfs_inode::VfsInode;
use crate::posix::inode::Owner;
use crate::posix::mode::{umode_t, S_ISGID};

/// The VFS's idmap pointer: const from 7.4.
#[cfg(linux_ge = "7.4")]
pub type RawIdmap = *const c::mnt_idmap;
#[cfg(not(linux_ge = "7.4"))]
pub type RawIdmap = *mut c::mnt_idmap;

/// The calling task, through a mount: a file's, borrowed for 'f - an open
/// file pins its mount - or a VFS op's, for the call. Not Send: its answers
/// are the current task's.
#[derive(Clone, Copy)]
pub struct Caller<'f>(RawIdmap, PhantomData<&'f c::mnt_idmap>);

from_raw! {
    Caller<'a> = RawIdmap => |r| Caller::borrow_raw(r);
}

impl<'f> Caller<'f> {
    /// # Safety
    /// @idmap is the mount's, live for 'f.
    pub(in crate::os) unsafe fn borrow_raw(idmap: RawIdmap) -> Self {
        Caller(idmap, PhantomData)
    }

    pub(in crate::os) fn of(file: &'f File) -> Self {
        let file = file.as_ptr();
        // SAFETY: an open file's mount. READ_ONCE(), as mnt_idmap(): the
        // idmap is published by do_idmap_mount()'s smp_store_release()
        let idmap = unsafe {
            // 6.18 made f_path a const union member, __f_path its writable alias
            #[cfg(linux_ge = "6.18")]
            let mnt = (*file).__bindgen_anon_1.f_path.mnt;
            #[cfg(not(linux_ge = "6.18"))]
            let mnt = (*file).f_path.mnt;
            read_volatile(&raw const (*mnt).mnt_idmap)
        };
        Caller(idmap, PhantomData)
    }

    pub(in crate::os) fn as_ptr(self) -> RawIdmap {
        self.0
    }

    /// inode_permission()
    pub fn may<S>(self, inode: &VfsInode<S>, mask: u32) -> Result<(), Errno> {
        ret_to_result(unsafe { c::inode_permission(self.0, inode.as_ptr(), mask as i32) })
    }

    /// inode_owner_or_capable()
    pub fn owns<S>(self, inode: &VfsInode<S>) -> bool {
        unsafe { c::inode_owner_or_capable(self.0, inode.as_ptr()) }
    }

    pub fn new_owner<S>(self, dir: &VfsInode<S>) -> Owner {
        let (uid, gid) = self.mapped_fs_ids(dir);
        Owner::stored(dir.uid_of(uid), dir.gid_of(gid))
    }

    /// may_create_dentry(), mkdir(2)'s checks: EEXIST, ENOENT for a dead
    /// @dir, EOVERFLOW for unmapped ids, then MAY_WRITE and MAY_EXEC.
    #[cfg(linux_ge = "7.0")]
    pub fn may_create<S, I: IsInode>(self, dir: &VfsInode<S>, child: Dentry<'_, I>) -> Result<(), Errno> {
        ret_to_result(unsafe { c::may_create_dentry(self.0, dir.as_ptr(), child.as_ptr()) })
    }

    /// may_create_dentry(), which kernels before 7.0 don't export.
    #[cfg(not(linux_ge = "7.0"))]
    pub fn may_create<S: SuperOps, I: IsInode>(self, dir: &VfsInode<S>, child: Dentry<'_, I>)
        -> Result<(), Errno>
    {
        if child.inode_opt().is_some() {
            return Err(Errno::EEXIST);
        }
        if dir.flag(c::S_DEAD) {
            return Err(Errno::ENOENT);
        }
        let (uid, gid) = self.mapped_fs_ids(dir);
        if !dir.sb().maps_ids(uid, gid) {
            return Err(Errno::EOVERFLOW);
        }
        self.may(dir, c::MAY_WRITE | c::MAY_EXEC)
    }

    /// Whether the caller may make @attr's changes to @dentry's inode -
    /// which may clear some of them: setattr_prepare().
    pub(in crate::os) fn setattr_prepare<I>(self, dentry: Dentry<'_, I>, attr: &mut Iattr) -> Result<(), Errno> {
        // The kernel crate's struct iattr, codegen's the same
        ret_to_result(unsafe { c::setattr_prepare(self.0, dentry.as_ptr(), core::ptr::from_mut(attr.raw_mut()).cast()) })
    }

    /// @inode's owner as the mount's users see it, as stat(2) has it: a
    /// vfsuid_t and vfsgid_t, in the kuid_t and kgid_t they're carried as.
    pub(in crate::os) fn owner<S>(self, inode: &VfsInode<S>) -> (c::kuid_t, c::kgid_t) {
        let uid = unsafe { c::make_vfsuid(self.0, inode.user_ns(), inode.kuid()) };
        let gid = unsafe { c::make_vfsgid(self.0, inode.user_ns(), inode.kgid()) };
        (c::kuid_t { val: uid.val }, c::kgid_t { val: gid.val })
    }

    /// setattr_copy()'s setgid rule. setattr_prepare() applies it too, but not
    /// with ATTR_FORCE, which a write killing suid sets.
    pub(in crate::os) fn setattr_mode<S>(self, inode: &VfsInode<S>, attr: &mut Iattr) {
        if let Some(mode) = attr.mode() {
            let gid = attr.vfsgid().map_or_else(|| inode.kgid(), |gid| self.kgid(inode, gid));
            if !self.in_group_or_capable(inode, gid) {
                attr.set_mode(mode & !S_ISGID);
            }
        }
    }

    pub(in crate::os) fn chown<S>(self, inode: &VfsInode<S>, attr: &Iattr) -> Chown {
        Chown {
            uid: attr.vfsuid().map(|uid| inode.uid_of(self.kuid(inode, uid))),
            gid: attr.vfsgid().map(|gid| inode.gid_of(self.kgid(inode, gid))),
        }
    }

    /// The mode @acl, an access ACL, gives @inode, and @acl - None if the mode
    /// says all it would: posix_acl_update_mode().
    pub(in crate::os) fn acl_update_mode<S>(self, inode: &VfsInode<S>, acl: Option<ManuallyDrop<PosixAcl>>)
        -> Result<(umode_t, Option<ManuallyDrop<PosixAcl>>), Errno>
    {
        let mut mode = inode.mode();
        let mut raw = acl.as_deref().map_or(core::ptr::null_mut(), PosixAcl::as_raw);
        ret_to_result(unsafe { c::posix_acl_update_mode(self.0, inode.as_ptr(), &mut mode.0, &mut raw) })?;
        Ok((mode, acl.filter(|_| !raw.is_null())))
    }

    /// mapped_fsuid(), mapped_fsgid()
    fn mapped_fs_ids<S>(self, inode: &VfsInode<S>) -> (c::kuid_t, c::kgid_t) {
        (self.kuid(inode, c::vfsuid_t { val: current_fsuid().val }),
         self.kgid(inode, c::vfsgid_t { val: current_fsgid().val }))
    }

    fn kuid<S>(self, inode: &VfsInode<S>, vfsuid: c::vfsuid_t) -> c::kuid_t {
        unsafe { c::from_vfsuid(self.0, inode.user_ns(), vfsuid) }
    }

    fn kgid<S>(self, inode: &VfsInode<S>, vfsgid: c::vfsgid_t) -> c::kgid_t {
        unsafe { c::from_vfsgid(self.0, inode.user_ns(), vfsgid) }
    }

    fn in_group_or_capable<S>(self, inode: &VfsInode<S>, gid: c::kgid_t) -> bool {
        unsafe {
            c::in_group_or_capable(self.0, inode.as_ptr(), c::make_vfsgid(self.0, inode.user_ns(), gid))
        }
    }
}
