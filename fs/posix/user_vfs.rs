// SPDX-License-Identifier: GPL-2.0

//! An inode's VFS side in userspace, which has no VFS - FUSE's: the
//! filesystem, and what the kernel's VFS inode keeps that we need too - its
//! reference count for the inode cache, os::icount's, and i_size.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::btree::iter::BtreeTrans;
use crate::fs::{Fs, FsRef};
use crate::os::icount::{self, ICount};
use crate::posix::inode::InodeUnpacked;
use crate::snapshots::{format::Subvolume, subvolume::SubvolInum};
use crate::util::alloc::Flags;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::refcount::{RefGuard, TryRefcount};

use super::inode_info::{InodeInfo, Vfs, VfsCache};

pub struct UserVfs {
    fs:               FsRef,
    pub(crate) count: ICount,
    size:             AtomicU64,
}

impl UserVfs {
    pub fn new(fs: FsRef) -> Self {
        UserVfs { fs, count: ICount::new(), size: AtomicU64::new(0) }
    }
}

impl Vfs for UserVfs {
    fn fs(&self) -> &Fs {
        &self.fs
    }

    fn size(&self) -> u64 {
        self.size.load(Relaxed)
    }

    fn set_size(&self, size: u64) {
        self.size.store(size, Relaxed);
    }

    fn size_extend(&self, size: u64) {
        self.size.fetch_max(size, Relaxed);
    }

    type CachedAcl = core::convert::Infallible;
}

impl VfsCache for UserVfs {
    type NewV = UserVfs;
    type New = MaybeRcuAlloc<InodeInfo>;

    fn alloc(fs: &Fs, gfp: Flags) -> Option<Self::New> {
        // its caller's in a filesystem op, which holds it
        let fs = fs.kobj.tryget().expect("an inode made on a filesystem being freed");
        MaybeRcuAlloc::new_gfp(InodeInfo::init(fs), gfp).ok()
    }

    fn init(new: &mut Self::New, trans: &BtreeTrans<'_>, inum: SubvolInum, bi: &InodeUnpacked,
            subvol: &Subvolume) {
        *new.as_pin_mut().project().ei_inum.head_mut() = inum;
        new.init_from(trans, bi, subvol);
    }

    fn publish<E>(new: Self::New, f: impl FnOnce(&InodeInfo, NonNull<InodeInfo>) -> Result<(), E>)
        -> Result<RefGuard<InodeInfo>, E>
    {
        f(&new, NonNull::from(&*new))?;
        Ok(icount::into_ref(new))
    }
}
