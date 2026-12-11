// SPDX-License-Identifier: GPL-2.0

//! A new VFS inode: allocated, made from the btree's inode, and not yet in
//! the inode cache - its creator's alone, so what's set of it is set through
//! &mut, until InodeCache::insert() takes it. Dropped instead, it's given up
//! as a bad inode, which evict doesn't delete.
//!
//! Inodes are INODE_CACHE's, a slab cache made at module init - InodeInfo's,
//! is_inode!() says - which the VFS frees them back to, a grace period after
//! evict.

use crate::btree::iter::{BtreeTrans, TransAttempt};
use crate::c;
use crate::posix::inode::InodeUnpacked;
use crate::posix::mode::{S_IFDIR, S_IFLNK, S_IFREG};
use crate::snapshots::{format::Subvolume, subvolume::SubvolInum};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::util::alloc::{flags, AllocError, Flags};
use crate::os::{module::{Quiesced, ThisModule}, slab::KmemCache, workqueue::WorkAt};
use crate::os::iattr::{ATTR_ATIME, ATTR_CTIME, ATTR_MTIME, ATTR_SIZE};
use core::mem::offset_of;
use core::ptr::NonNull;

use super::inode::VfsInodeInfo;
use crate::posix::inode_info::{InodeInfo, Vfs};
use crate::os::vfs_inode::{New, VfsInode};

pub(crate) static INODE_CACHE: KmemCache<VfsInodeInfo<New>> = KmemCache::new();

pub type NewInode = crate::os::vfs_inode::NewInode<InodeInfo>;

impl<St> Vfs for VfsInode<Fs, St> {
    fn fs(&self) -> &Fs {
        self.sb().fs()
    }

    fn update_after_write(&self, fs: &Fs, bi: &InodeUnpacked, fields: u32) {
        self.set_nlink(bi.nlink());
        self.set_uid(bi.bi_uid);
        self.set_gid(bi.bi_gid);
        self.set_mode(bi.bi_mode);

        if fields & ATTR_SIZE != 0 {
            self.set_size(bi.bi_size);
        }
        if fields & ATTR_ATIME != 0 {
            self.set_atime(fs.time_to_timespec(bi.bi_atime as i64));
        }
        if fields & ATTR_MTIME != 0 {
            self.set_mtime(fs.time_to_timespec(bi.bi_mtime as i64));
        }
        if fields & ATTR_CTIME != 0 {
            self.set_ctime(fs.time_to_timespec(bi.bi_ctime as i64));
        }

        use crate::posix::inode_format::InodeFlags as F;
        for (on, flag) in [(bi.flag(F::sync),      c::S_SYNC),
                           (bi.flag(F::immutable), c::S_IMMUTABLE),
                           (bi.flag(F::append),    c::S_APPEND),
                           (bi.flag(F::noatime),   c::S_NOATIME),
                           (bi.casefold(fs),                 c::S_CASEFOLD)] {
            self.set_flag(flag, on);
        }
    }

    fn fold_times(&self, fs: &Fs, bi: &mut InodeUnpacked) {
        bi.bi_atime = fs.timespec_to_time(self.atime()) as u64;
        bi.bi_mtime = fs.timespec_to_time(self.mtime()) as u64;
        bi.bi_ctime = fs.timespec_to_time(self.ctime()) as u64;
    }
}

#[cstruct_macros::incoherent]
impl NewInode {
    /// An inode with its locks, timer and place on the filesystem's list, and
    /// what inode_init_always() gives it - or none, if there's no memory as
    /// @gfp allows.
    pub fn new(fs: &Fs, gfp: Flags) -> Option<Self> {
        let sb = fs.vfs_super().expect("an inode for a filesystem with no VFS superblock");
        let _gfp = MemallocFlags::for_gfp(gfp);
        let slot = fs.vfs.inodes.get_slot().ok()?;

        NewInode::alloc(sb, gfp, VfsInodeInfo::<New>::init(sb, slot, gfp))
    }

    /// As new(), in @t: without blocking under its locks - else with them
    /// dropped, and a restart if they can't be had back.
    pub fn new_trans(t: &TransAttempt<'_, '_>) -> Result<Self, BchError> {
        let fs = t.fs();
        if let Some(inode) = Self::new(fs, flags::NOWAIT) {
            return Ok(inode);
        }
        t.drop_locks_do(|| Self::new(fs, flags::NOIO).ok_or_else(|| AllocError.into()))
    }

    /// Made from @bi - inode @inum, in @subvol.
    pub fn init(&mut self, trans: &BtreeTrans<'_>, inum: SubvolInum, bi: &InodeUnpacked,
                subvol: &Subvolume) {
        let block_bytes = self.fs().block_bytes();

        self.v.set_ino(inum.inum);
        self.ei_inum = inum;
        self.init_from(trans, bi, subvol);

        self.v.set_blocks(bi.bi_sectors);
        self.v.set_rdev(bi.rdev());
        self.v.set_generation(bi.bi_generation);
        self.v.set_size(bi.bi_size);

        match self.v.mode().file_type() {
            S_IFREG => {
                self.v.set_ops(&super::inode_ops::FILE_INODE_OPS);
                self.v.set_fop(&super::file::FILE_OPS);
            }
            S_IFDIR => {
                self.v.set_ops(&super::inode_ops::DIR_INODE_OPS);
                self.v.set_fop(&super::dir::DIR_FILE_OPS);
            }
            S_IFLNK => {
                self.v.nohighmem();
                self.v.set_ops(&super::inode_ops::SYMLINK_INODE_OPS);
            }
            _ => {
                self.v.init_special();
                self.v.set_ops(&super::inode_ops::SPECIAL_INODE_OPS);
            }
        }
        self.v.set_folio_min_size(block_bytes as usize);
    }
}

/// The writeback timer's: the inode written back, if it's live. Evict cancels
/// it before the inode's freed.
impl WorkAt for InodeInfo {
    const WORK: usize = offset_of!(InodeInfo, ei_writeback_timer) + offset_of!(c::delayed_work, work);

    unsafe fn run(this: NonNull<Self>) {
        if let Some(r) = unsafe { this.as_ref() }.vfs().igrab() {
            let _ = r.write_now(false);
        }
    }
}

/// At module init: the inode cache, then the filesystem type. Failed, module
/// exit undoes what was done.
pub fn vfs_init(m: &ThisModule) -> Result<(), BchError> {
    INODE_CACHE.create(c"bcachefs::InodeInfo", c::SLAB_RECLAIM_ACCOUNT | c::SLAB_ACCOUNT)?;
    super::direct::pools_init(m)?;
    super::direct_write::pools_init(m)?;
    super::writeback::pools_init(m)?;
    super::buffered::pools_init(m)?;
    super::fs_type::fs_type_register()
}

/// Past the grace period free() waits: the last inode's back in the cache.
pub fn vfs_exit(q: &Quiesced<'_>) {
    super::fs_type::fs_type_unregister();
    INODE_CACHE.destroy(q);
}
