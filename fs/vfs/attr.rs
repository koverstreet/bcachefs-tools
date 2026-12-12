// SPDX-License-Identifier: GPL-2.0

//! An inode's attributes, as the kernel's VFS reads and changes them:
//! getattr, setattr - posix/attr.rs's, after a size change's truncate
//! (io.rs) - and fileattr - posix/fileattr.rs's - ACLs, listxattr.
//!
//! getattr reads the VFS inode - its times are the VFS's, newer than the
//! btree's under lazytime - and of ei_inode only what the VFS inode doesn't
//! have: the creation time and the flags stat(2) reports.

use core::ffi::CStr;

use crate::c;
use crate::errcode::BchError;
use crate::os::{inode_ops::InodeAttrs, kernel::dev_to_kernel, posix_acl::{AclType, PosixAcl}};
use crate::os::{iattr::SetAttr, super_block::IsInode};
use crate::posix::fileattr::FileattrSet;
use crate::posix::inode_format::InodeFlags as F;
use crate::posix::inode_info::InodeInfo;
use crate::posix::mode::umode_t;
use crate::snapshots::subvolume;

use super::dentry::Dentry;
use super::{acl, xattr};

impl InodeAttrs for InodeInfo {
    type Error = BchError;

    fn getattr(&self, stat: &mut c::kstat, request_mask: u32) {
        let fs = self.fs();
        let v = self.vfs();
        let block_bytes = fs.block_bytes() as u32;

        stat.dev     = self.sb().dev();
        stat.ino     = self.inum().inum;
        stat.mode    = v.mode().0;
        stat.nlink   = v.nlink();
        stat.rdev    = dev_to_kernel(v.rdev());
        stat.size    = v.size() as i64;
        if stat.size == 0 && v.is_dir() {
            stat.size = block_bytes as i64;
        }
        stat.atime   = v.atime();
        stat.mtime   = v.mtime();
        stat.ctime   = v.ctime();
        stat.blksize = block_bytes;
        stat.blocks  = v.blocks();

        stat.subvol = self.inum().subvol.into();
        stat.result_mask |= c::STATX_SUBVOL;

        if request_mask & c::STATX_DIOALIGN != 0 && v.is_reg() {
            stat.result_mask |= c::STATX_DIOALIGN;
            // Not right: it should be the superblock's, and checked against
            // the open devices' alignment
            stat.dio_mem_align    = 512;
            stat.dio_offset_align = block_bytes;
        }

        if request_mask & c::STATX_BTIME != 0 {
            stat.result_mask |= c::STATX_BTIME;
            stat.btime = fs.time_to_timespec(self.ei_inode.bi_otime.get() as i64);
        }

        let flags = self.ei_inode.bi_flags.get().flags();
        for (flag, attr) in [(F::immutable, c::STATX_ATTR_IMMUTABLE),
                             (F::append,    c::STATX_ATTR_APPEND),
                             (F::nodump,    c::STATX_ATTR_NODUMP)] {
            if flags.contains(flag) {
                stat.attributes |= attr as u64;
            }
            stat.attributes_mask |= attr as u64;
        }
    }

    fn fileattr_get(&self, fa: &mut c::file_kattr) {
        let a = self.fileattr();

        // the flags fill_xflags() makes of them have no FS_PROJINHERIT_FL, as C's had
        crate::os::fileattr::fill_xflags(fa, a.xflags & !c::FS_XFLAG_PROJINHERIT);
        fa.fsx_xflags = a.xflags;
        fa.flags |= a.flags;
        fa.fsx_projid = a.projid;
    }

    fn fileattr_set(&self, fa: &mut c::file_kattr) -> Result<(), BchError> {
        InodeInfo::fileattr_set(self, match fa.fsx_valid() {
            true  => FileattrSet::Xattr { xflags: fa.fsx_xflags, projid: fa.fsx_projid },
            false => FileattrSet::Flags(fa.flags),
        })
    }

    fn setattr(&self, attr: SetAttr) -> Result<(), BchError> {
        self.vfs().assert_locked();
        subvolume::is_ro(self.fs(), self.inum().subvol)?;

        if let Some(size) = attr.size {
            self.truncate(size, attr)
        } else {
            self.setattr_nonsize(&attr)
        }
    }

    fn get_acl(&self, ty: AclType) -> Result<Option<PosixAcl>, BchError> {
        acl::get_acl(self, ty)
    }

    fn set_acl(&self, acl: Option<&PosixAcl>, ty: AclType, mode: Option<umode_t>) -> Result<(), BchError> {
        acl::set_acl(self, acl, ty, mode)
    }

    fn listxattr(dentry: Dentry<'_>, buf: Option<&mut [u8]>) -> Result<usize, BchError> {
        crate::posix::xattr::listxattr(&dentry.inode(), |ty| xattr::list_prefix(ty, dentry).map(CStr::to_bytes), buf)
    }
}
