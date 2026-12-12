// SPDX-License-Identifier: GPL-2.0

//! An inode's attributes, as the kernel's VFS reads and changes them:
//! getattr, setattr - posix/attr.rs's, after a size change's truncate
//! (io.rs) - and fileattr, ACLs, listxattr.
//!
//! getattr reads the VFS inode - its times are the VFS's, newer than the
//! btree's under lazytime - and of ei_inode only what the VFS inode doesn't
//! have: the creation time and the flags stat(2) reports.
//!
//! fileattr is the inode flags FS_IOC_GETFLAGS and FS_IOC_FSGETXATTR show,
//! each its own bit there - FLAGS - the project, and casefolding. Setting
//! them checks the flags against the inode as the btree has it, not i_flags:
//! the btree's locks are what keep two setters apart.

use core::ffi::CStr;

use crate::btree::iter::TransAttempt;
use crate::c;
use crate::errcode::{BchError, Errcode};
use crate::os::{inode_ops::InodeAttrs, kernel::dev_to_kernel, posix_acl::{AclType, PosixAcl}};
use crate::os::{iattr::{SetAttr, ATTR_CTIME}, super_block::IsInode};
use crate::posix::{acl, inode};
use crate::posix::inode::InodeUnpacked;
use crate::posix::inode_format::{InodeFlags as F, InodeOptId};
use crate::posix::inode_info::InodeInfo;
use crate::posix::inode_opts::InodeOpt;
use crate::posix::mode::{umode_t, S_IFDIR, S_IFREG};
use crate::posix::quota_format::QuotaType;
use crate::snapshots::subvolume;
use crate::types::Biased;

use super::dentry::Dentry;

/// Each flag's bit in FS_IOC_GETFLAGS's flags, and in FS_IOC_FSGETXATTR's.
const FLAGS: [(F, u32, u32); 5] = [
    (F::sync,      c::FS_SYNC_FL,      c::FS_XFLAG_SYNC),
    (F::immutable, c::FS_IMMUTABLE_FL, c::FS_XFLAG_IMMUTABLE),
    (F::append,    c::FS_APPEND_FL,    c::FS_XFLAG_APPEND),
    (F::nodump,    c::FS_NODUMP_FL,    c::FS_XFLAG_NODUMP),
    (F::noatime,   c::FS_NOATIME_FL,   c::FS_XFLAG_NOATIME),
];

/// The inode flags of @fl, each flag's bit there given by @bit - and those
/// bits cleared from @fl, leaving any it has no flag for.
fn flags_from(fl: &mut u32, bit: impl Fn(&(F, u32, u32)) -> u32) -> F {
    let mut flags = F::empty();
    for f in &FLAGS {
        if *fl & bit(f) != 0 {
            *fl &= !bit(f);
            flags |= f.0;
        }
    }
    flags
}

/// What a fileattr_set() changes: the inode flags of @mask to @flags, and
/// the project and casefolding if they're Some.
#[derive(Default)]
struct FileattrSet {
    mask:     F,
    flags:    F,
    project:  Option<u32>,
    casefold: Option<bool>,
}

impl FileattrSet {
    fn apply(&self, t: &TransAttempt<'_, '_>, inode: &InodeInfo, bi: &mut InodeUnpacked)
        -> Result<(), BchError>
    {
        let fs = t.fs();
        let file_type = bi.bi_mode.file_type();
        let others_may = F::nodump | F::noatime;
        if file_type != S_IFREG && file_type != S_IFDIR && !others_may.contains(self.flags) {
            return fs.throw(Errcode::EINVAL_setattr_bad_file_type);
        }

        if let Some(casefold) = self.casefold.filter(|&cf| cf != bi.casefold(fs)) {
            inode::set_casefold(t, inode.inum(), bi, casefold)?;
        }

        if let Some(project) = self.project {
            bi.opts.project = Biased::new(Some(project)).map_err(|()| fs.err(Errcode::projid_too_big))?;
            InodeOpt::of(InodeOptId::project).set_own(bi, true);
        }

        bi.set_flags((bi.flags() - self.mask) | self.flags);
        bi.bi_ctime = fs.timespec_to_time(inode.vfs().current_time()) as u64;
        Ok(())
    }
}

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
        let bi = self.inode();
        let xflags = FLAGS.iter().filter(|f| bi.flag(f.0)).fold(0, |x, f| x | f.2);

        crate::os::fileattr::fill_xflags(fa, xflags);
        if InodeOpt::of(InodeOptId::project).is_own(&bi) {
            fa.fsx_xflags |= c::FS_XFLAG_PROJINHERIT;
        }
        if bi.casefold(self.fs()) {
            fa.flags |= c::FS_CASEFOLD_FL;
        }
        fa.fsx_projid = self.ei_quota.lock().ei_qid.q[QuotaType::QTYP_PRJ];
    }

    /// @dentry is this inode's.
    fn fileattr_set(&self, dentry: Dentry<'_>, fa: &mut c::file_kattr)
        -> Result<(), BchError>
    {
        let fs = self.fs();
        let all = FLAGS.iter().fold(F::empty(), |m, f| m | f.0);
        let mut s = FileattrSet::default();

        if fa.fsx_valid() {
            fa.fsx_xflags &= !c::FS_XFLAG_PROJINHERIT;
            s.mask = all;
            s.flags |= flags_from(&mut fa.fsx_xflags, |f| f.2);
            if fa.fsx_xflags != 0 {
                return fs.throw(Errcode::unsupported_fsx_flag);
            }

            if fa.fsx_projid >= u32::MAX {
                return fs.throw(Errcode::projid_too_big);
            }
            // none is project 0
            if self.ei_inode.opts.get().project.get().unwrap_or(0) != fa.fsx_projid {
                s.project = Some(fa.fsx_projid);
            }
        }

        if fa.flags_valid() {
            s.mask = all;
            s.casefold = Some(fa.flags & c::FS_CASEFOLD_FL != 0);
            fa.flags &= !c::FS_CASEFOLD_FL;
            s.flags |= flags_from(&mut fa.flags, |f| f.1);
            if fa.flags != 0 {
                return fs.throw(Errcode::unsupported_fa_flag);
            }
        }

        {
            let lock = self.update_lock();
            subvolume::is_ro(fs, self.inum().subvol)?;
            if s.project.is_some() {
                lock.set_projid(fa.fsx_projid)?;
            }
            lock.write_inode(ATTR_CTIME, |t, bi| s.apply(t, self, bi))?;
        }

        if s.casefold.is_some() {
            dentry.casefold_changed();
        }
        Ok(())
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
        crate::posix::xattr::listxattr(&dentry.inode(), |ty| dentry.xattr_list_prefix(ty).map(CStr::to_bytes), buf)
    }
}
