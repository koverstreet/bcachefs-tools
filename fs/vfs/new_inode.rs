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
use crate::os::posix_acl::{AclType, PosixAcl};
use crate::posix::acl_format::AclEntry;
use crate::posix::inode::InodeUnpacked;
use crate::posix::mode::{S_IFDIR, S_IFLNK, S_IFREG};
use crate::snapshots::{format::Subvolume, subvolume::SubvolInum};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::util::alloc::Flags;
use crate::os::{module::{Quiesced, ThisModule}, slab::KmemCache, workqueue::WorkAt};
use crate::os::iattr::{ATTR_ATIME, ATTR_CTIME, ATTR_MTIME};
use crate::os::super_block::IsInode;
use core::mem::offset_of;
use core::ptr::NonNull;

use super::inode::VfsInodeInfo;
use crate::posix::inode_info::{InodeInfo, InodeRef, Vfs, VfsCache};
use crate::os::vfs_inode::{Live, New, VfsInode};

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

    fn set_blocks(&self, blocks: u64) {
        VfsInode::set_blocks(self, blocks);
    }

    fn size(&self) -> u64 {
        VfsInode::size(self)
    }

    fn set_size(&self, size: u64) {
        VfsInode::set_size(self, size);
    }

    fn size_extend(&self, size: u64) {
        VfsInode::size_extend(self, size);
    }

    fn casefold_changed(&self) {
        VfsInode::casefold_changed(self);
    }

    type CachedAcl = Option<PosixAcl>;

    fn alloc_cached_acl(t: &TransAttempt<'_>, acl: Option<&[AclEntry]>)
        -> Result<Option<Self::CachedAcl>, BchError>
    {
        acl.map_or(Ok(None), |acl| PosixAcl::from_entries(t, acl)).map(Some)
    }

    fn set_cached_acl(&self, ty: AclType, acl: Option<PosixAcl>) {
        VfsInode::set_cached_acl(self, ty, acl.as_ref());
    }
}

impl VfsCache for VfsInode<Fs, Live> {
    type NewV = VfsInode<Fs, New>;
    type New = NewInode;

    fn alloc(fs: &Fs, gfp: Flags) -> Option<NewInode> {
        let sb = fs.vfs_super().expect("an inode for a filesystem with no VFS superblock");
        let _gfp = MemallocFlags::for_gfp(gfp);
        let slot = fs.vfs.inodes.get_slot().ok()?;

        NewInode::alloc(sb, gfp, VfsInodeInfo::<New>::init(sb, slot, gfp))
    }

    fn init(new: &mut NewInode, trans: &BtreeTrans<'_>, inum: SubvolInum, bi: &InodeUnpacked,
            subvol: &Subvolume) {
        let block_bytes = new.fs().block_bytes();

        new.v.set_ino(inum.inum);
        *new.ei_inum = inum;
        new.init_from(trans, bi, subvol);

        new.v.set_blocks(bi.bi_sectors);
        new.v.set_rdev(bi.rdev());
        new.v.set_generation(bi.bi_generation);

        match new.v.mode().file_type() {
            S_IFREG => {
                new.v.set_ops(&super::inode_ops::FILE_INODE_OPS);
                new.v.set_fop(&super::file::FILE_OPS);
            }
            S_IFDIR => {
                new.v.set_ops(&super::inode_ops::DIR_INODE_OPS);
                new.v.set_fop(&super::dir::DIR_FILE_OPS);
            }
            S_IFLNK => {
                new.v.nohighmem();
                new.v.set_ops(&super::inode_ops::SYMLINK_INODE_OPS);
            }
            _ => {
                new.v.init_special();
                new.v.set_ops(&super::inode_ops::SPECIAL_INODE_OPS);
            }
        }
        new.v.set_folio_min_size(block_bytes as usize);
    }

    fn publish<E>(new: NewInode, f: impl FnOnce(&VfsInodeInfo<New>, NonNull<InodeInfo>) -> Result<(), E>)
        -> Result<InodeRef, E>
    {
        let inode = new.publish(f)?;
        inode.vfs().fake_hash();
        inode.vfs().sb_list_add();
        inode.ei_listed.publish();
        Ok(inode)
    }

    fn uncached(inode: &InodeInfo) {
        inode.vfs().unfake_hash();
    }
}

/// The writeback timer's: writeback of the inode's dirty pages started. Evict
/// cancels it first, waiting it out, so it needs no ref - and takes none: its
/// put could be the last, and evict, run in the work, would wait for itself.
impl WorkAt for InodeInfo {
    const WORK: usize = offset_of!(InodeInfo, ei_writeback_timer) + offset_of!(c::delayed_work, work);

    unsafe fn run(this: NonNull<Self>) {
        let _ = unsafe { this.as_ref() }.vfs().mapping().flush();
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
