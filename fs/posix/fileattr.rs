// SPDX-License-Identifier: GPL-2.0

//! fileattr: the inode flags FS_IOC_GETFLAGS and FS_IOC_FSGETXATTR show, each
//! its own bit there - FLAGS - the project, and casefolding. The kernel's VFS
//! asks in a file_kattr (vfs/attr.rs), FUSE in those ioctls. The caller has
//! checked permission - the owner, and CAP_LINUX_IMMUTABLE to change
//! immutable or append - with the inode locked, which keeps two setters
//! apart: vfs_fileattr_set(), in the kernel and in FUSE's client.

use crate::c;
use crate::errcode::{BchError, Errcode};
use crate::os::iattr::ATTR_CTIME;
use crate::posix::inode;
use crate::posix::inode_format::{InodeFlags as F, InodeOptId};
use crate::posix::inode_info::{InodeInfo, Vfs};
use crate::posix::inode_opts::InodeOpt;
use crate::posix::mode::{S_IFDIR, S_IFREG};
use crate::posix::quota_format::QuotaType;
use crate::snapshots::subvolume;
use crate::types::Biased;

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

pub struct Fileattr {
    pub flags:  u32,
    pub xflags: u32,
    pub projid: u32,
}

pub enum FileattrSet {
    Flags(u32),
    Xattr { xflags: u32, projid: u32 },
}

impl InodeInfo {
    pub fn fileattr(&self) -> Fileattr {
        let bi = self.inode();
        let bits = |bit: fn(&(F, u32, u32)) -> u32| FLAGS.iter().filter(|f| bi.flag(f.0)).fold(0, |b, f| b | bit(f));
        let bit_if = |on, bit| if on { bit } else { 0 };
        Fileattr {
            flags:  bits(|f| f.1) | bit_if(bi.casefold(self.fs()), c::FS_CASEFOLD_FL),
            xflags: bits(|f| f.2) | bit_if(InodeOpt::of(InodeOptId::project).is_own(&bi), c::FS_XFLAG_PROJINHERIT),
            projid: self.ei_quota.lock().ei_qid.q[QuotaType::QTYP_PRJ],
        }
    }

    pub fn fileattr_set(&self, set: FileattrSet) -> Result<(), BchError> {
        let fs = self.fs();
        let (flags, projid, casefold) = match set {
            FileattrSet::Xattr { mut xflags, projid } => {
                xflags &= !c::FS_XFLAG_PROJINHERIT;
                let flags = flags_from(&mut xflags, |f| f.2);
                if xflags != 0 {
                    return fs.throw(Errcode::unsupported_fsx_flag);
                }

                if projid >= u32::MAX {
                    return fs.throw(Errcode::projid_too_big);
                }
                // none is project 0
                let changed = self.ei_inode.opts.get().project.get().unwrap_or(0) != projid;
                (flags, changed.then_some(projid), None)
            }
            FileattrSet::Flags(mut fl) => {
                let casefold = fl & c::FS_CASEFOLD_FL != 0;
                fl &= !c::FS_CASEFOLD_FL;
                let flags = flags_from(&mut fl, |f| f.1);
                if fl != 0 {
                    return fs.throw(Errcode::unsupported_fa_flag);
                }
                (flags, None, Some(casefold))
            }
        };

        {
            let lock = self.update_lock();
            subvolume::is_ro(fs, self.inum().subvol)?;
            if let Some(projid) = projid {
                lock.set_projid(projid)?;
            }
            lock.write_inode(ATTR_CTIME, |t, bi| {
                let file_type = bi.bi_mode.file_type();
                if file_type != S_IFREG && file_type != S_IFDIR && !(F::nodump | F::noatime).contains(flags) {
                    return fs.throw(Errcode::EINVAL_setattr_bad_file_type);
                }

                if let Some(casefold) = casefold.filter(|&cf| cf != bi.casefold(fs)) {
                    inode::set_casefold(t, self.inum(), bi, casefold)?;
                }

                if let Some(projid) = projid {
                    bi.opts.project = Biased::new(Some(projid)).map_err(|()| fs.err(Errcode::projid_too_big))?;
                    InodeOpt::of(InodeOptId::project).set_own(bi, true);
                }

                let all = FLAGS.iter().fold(F::empty(), |m, f| m | f.0);
                bi.set_flags((bi.flags() - all) | flags);
                bi.bi_ctime = fs.current_time();
                Ok(())
            })?;
        }

        if casefold.is_some() {
            self.v.casefold_changed();
        }
        Ok(())
    }
}
