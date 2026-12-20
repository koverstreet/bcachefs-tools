// SPDX-License-Identifier: GPL-2.0

//! InodeInfo's kernel side (posix/inode_info.rs has the inode): its struct
//! inode, a VfsInode - is_inode!(), and evict -, the writeback timer,
//! revoking a subvolume's inodes, and a direct write's start.

use core::ffi::CStr;

use crate::errcode::BchError;
use crate::fs::Fs;
use crate::locking::TwoState;
use crate::os::time::{Deadline, Duration, Slack};
use crate::os::vfs_inode::{DioCount, Live, VfsInode};
use crate::posix::inode_info::{InodeInfo, InodeRef, PagecacheBlock};
use crate::snapshots::subvolume::SubvolInum;
use crate::util::rcu::read_lock;
use crate::util::refcount::TryRefcount;

/// The kernel's: St is the VfsInode's state, New while it's a NewInode's.
pub type VfsInodeInfo<St = Live> = InodeInfo<VfsInode<Fs, St>>;

// to_bch_ei(): an InodeInfo is where its struct inode is
crate::is_inode!(VfsInodeInfo { v }: Fs, super::new_inode::INODE_CACHE);

impl<St> VfsInodeInfo<St> {
    pub fn vfs(&self) -> &VfsInode<Fs, St> {
        &self.v
    }
}

impl InodeInfo {
    /// As get(), warning as @func if it isn't there: one that has to be, the
    /// root at mount.
    pub(crate) fn get_warn(fs: &Fs, inum: SubvolInum, func: &CStr) -> Result<InodeRef, BchError> {
        Self::get_outside(fs, inum, Some(func))
    }

    /// The VFS done with it: deleted, if it has no links left.
    pub(super) fn evict(&self) {
        let v = self.vfs();
        let delete = !v.is_bad() && self.unlinked(v.nlink());

        self.evict_with(delete, || {
            if cfg!(CONFIG_BCACHEFS_DEBUG) && delete {
                let _ = v.write_now(true);
            }
            v.truncate_pages_final();

            self.ei_writeback_timer.cancel_sync();

            v.clear();

            let reserved = self.ei_quota.lock().ei_quota_reserved;
            assert!(v.is_bad() || reserved == 0, "evicting inode {}:{} with {reserved} sectors of quota reserved",
                    self.ei_inum.subvol, self.ei_inum.inum);
        });

        self.ei_listed.unlist();
    }

    /// Writeback of it scheduled, writeback_timeout from now.
    pub(crate) fn queue_writeback(&self) {
        let fs = self.fs();
        let timeout = fs.opts.writeback_timeout.get();

        if timeout != 0 {
            let at = Deadline::after(Duration::from_secs(timeout.into()), Slack::Quarter);
            unsafe { self.ei_writeback_timer.queue(&fs.vfs.writeback_wq, at) };
        }
    }
}

/// @subvols are revoked (subvolume::lookup_live()): drop what their open files
/// can still reach without the btree - cached pages, and mappings of them -
/// and have their inodes and dentries evicted once they're unused.
pub fn revoke_subvolume_inodes(fs: &Fs, subvols: &[u32]) {
    // Marked with d_mark_dontcache(). One pass does it: no inode is made in a
    // revoked subvolume.
    //
    // The page cache goes under pagecache_block, which waits out the fills in
    // progress; a fill after reads the btree, and gets ESTALE.
    //
    // The scan tracks position by slot, so we can drop rcu around the dcache
    // work (held safe by our ref) and resume from the next slot.
    let ours = |inode: &InodeInfo| subvols.contains(&(inode.inum().subvol));

    let mut pos = 0;
    loop {
        let next = {
            let g = read_lock();
            fs.vfs.inodes.items_from(pos, &g).find_map(|(i, inode)| {
                ours(inode).then(|| inode.tryget()).flatten()
                    .map(|r| (i, r))
            })
        };
        let Some((i, inode)) = next else { break };
        let v = inode.vfs();
        v.mark_dontcache();
        v.prune_aliases();

        let _block = inode.ei_pagecache_lock.lock::<PagecacheBlock>();
        v.truncate_pagecache(0);
        pos = i + 1;
    }
}

impl InodeInfo {
    /// A direct write started: inode_dio_begin(), and the page cache blocked,
    /// till the DioStarted is dropped.
    pub(crate) fn dio_start(&self) -> DioStarted {
        let count = DioCount::begin(self);
        self.ei_pagecache_lock.lock_raw(<PagecacheBlock as TwoState>::S);
        DioStarted(count)
    }
}

/// A direct write in flight on an inode: its i_dio_count, and the page cache
/// blocked. The count holds the inode, and so its filesystem.
pub(crate) struct DioStarted(DioCount<InodeInfo>);

impl Drop for DioStarted {
    fn drop(&mut self) {
        /* the count, our ref on the inode, ends after: it's dropped last */
        self.0.ei_pagecache_lock.unlock_raw(<PagecacheBlock as TwoState>::S);
    }
}
