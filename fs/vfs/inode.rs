// SPDX-License-Identifier: GPL-2.0

//! InodeInfo's kernel side (posix/inode_info.rs has the inode): its struct
//! inode, a VfsInode - is_inode!(), and evict -, the writeback timer,
//! revoking a subvolume's inodes, and for the page cache and direct IO,
//! i_blocks and quota reservations.

use core::ffi::CStr;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::AtomicUsize;

use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::init::error::{count_fsck_err, id};
use crate::locking::TwoState;
use crate::os::kernel::HZ;
use crate::os::vfs_inode::{DioCount, Live, VfsInode};
use crate::posix::inode;
use crate::posix::inode_info::{InodeInfo, InodeInfoFlag, InodeQuota, InodeRef, PagecacheBlock,
                               QuotaRes};
use crate::posix::quota::{self, QuotaAcctMode, QuotaWarnings};
use crate::prt;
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

    /// fold_times(), written in @t: for a write of this inode later in @t,
    /// whose peek sees it.
    pub(crate) fn fold_times_trans(&self, t: &TransAttempt<'_, '_>) -> Result<(), BchError> {
        let mut iter = BtreeIter::uninit(t.trans());
        let mut bi = inode::peek(t, &mut iter, self.inum(), BtreeIterFlags::INTENT)?;
        self.fold_times(&mut bi);
        inode::write(t, &mut iter, &mut bi)
    }

    /// Writeback of it scheduled, writeback_timeout from now.
    pub(crate) fn queue_writeback(&self) {
        let fs = self.fs();
        let timeout = fs.opts.writeback_timeout.get();

        if timeout != 0 {
            unsafe { self.ei_writeback_timer.queue(&fs.vfs.writeback_wq, usize::from(timeout) * HZ) };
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

/// i_blocks gone below 0 - @blocks, less @sectors - and clamped there.
#[must_use = "an underflow is logged, once ei_quota is unlocked"]
struct IBlocksUnderflow {
    blocks:  u64,
    sectors: i64,
}

/// i_blocks and quota reservations, under ei_quota_lock: the _locked() forms
/// take it as @q. A spinlock - a folio's dirtying charges the quota, and
/// mustn't sleep - so what's found under it that would is done after: quota
/// warnings by a QuotaWarnings made first, an underflow's log by the caller.
impl InodeInfo {
    /// i_blocks changed by @sectors, and the quota charged - from @quota_res
    /// for an allocation it reserved.
    fn i_sectors_acct_locked(&self, q: &mut InodeQuota, quota_res: Option<&mut QuotaRes>,
                             mut sectors: i64, w: &mut QuotaWarnings<'_>) -> Option<IBlocksUnderflow> {
        let blocks = q.ei_blocks;
        let underflow = ((blocks as i64) + sectors < 0).then(|| {
            let u = IBlocksUnderflow { blocks, sectors };
            sectors = -(blocks as i64);
            u
        });

        q.ei_blocks = blocks.wrapping_add_signed(sectors);
        // the VFS inode's too, read without the lock: getattr()'s
        self.vfs().set_blocks(q.ei_blocks);

        if !cfg!(CONFIG_BCACHEFS_QUOTA) || self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
            return underflow;
        }

        match quota_res {
            Some(res) if sectors > 0 => {
                let sectors = sectors as u64;
                assert!(sectors <= res.sectors && sectors <= q.ei_quota_reserved,
                        "i_sectors_acct: {sectors} sectors from a quota reservation of {}, {} reserved",
                        res.sectors, q.ei_quota_reserved);

                res.sectors -= sectors;
                q.ei_quota_reserved -= sectors;
            }
            _ => {
                let _ = quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, sectors,
                                    QuotaAcctMode::WARN, w);
            }
        }
        underflow
    }

    pub fn i_sectors_acct(&self, quota_res: Option<&mut QuotaRes>, sectors: i64) {
        if sectors != 0 {
            let w = &mut QuotaWarnings::new(self.fs());
            let underflow = self.i_sectors_acct_locked(&mut self.ei_quota.lock(), quota_res, sectors, w);
            if let Some(u) = underflow {
                self.i_blocks_underflow(u);
            }
        }
    }

    /// An underflow i_sectors_acct_locked() clamped, logged with ei_quota
    /// unlocked: an fsck error's count takes a mutex.
    #[cold]
    #[inline(never)]
    fn i_blocks_underflow(&self, IBlocksUnderflow { blocks, sectors }: IBlocksUnderflow) {
        let fs = self.fs();
        let inum = self.inum();
        let mut msg = fs.log().msg();
        prt!(&mut msg, "subvol {} inode {} i_blocks underflow: {} + {} < 0 (ondisk {})",
             inum.subvol, inum.inum, blocks, sectors, self.inode().bi_sectors as i64);

        let log = count_fsck_err(fs, id::vfs_inode_i_blocks_underflow, &mut msg);
        msg.set_suppressed(!log);
    }

    pub(crate) fn quota_reservation_add(&self, res: &mut QuotaRes, sectors: u64, check_enospc: bool)
        -> Result<(), BchError>
    {
        if !cfg!(CONFIG_BCACHEFS_QUOTA) || self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
            return Ok(());
        }

        let w = &mut QuotaWarnings::new(self.fs());
        let mut q = self.ei_quota.lock();
        let mode = if check_enospc {
            QuotaAcctMode::PREALLOC
        } else {
            QuotaAcctMode::NOCHECK
        };
        quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, sectors as i64, mode, w)?;

        q.ei_quota_reserved += sectors;
        res.sectors += sectors;
        Ok(())
    }

    fn quota_reservation_put_locked(&self, q: &mut InodeQuota, res: &mut QuotaRes,
                                    w: &mut QuotaWarnings<'_>) {
        if !cfg!(CONFIG_BCACHEFS_QUOTA) {
            return;
        }

        assert!(res.sectors <= q.ei_quota_reserved,
                "quota_reservation_put: a reservation of {} sectors, {} reserved",
                res.sectors, q.ei_quota_reserved);

        let _ = quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, -(res.sectors as i64),
                            QuotaAcctMode::PREALLOC, w);
        q.ei_quota_reserved -= res.sectors;
        res.sectors = 0;
    }

    pub(crate) fn quota_reservation_put(&self, res: &mut QuotaRes) {
        if cfg!(CONFIG_BCACHEFS_QUOTA) && res.sectors != 0 {
            let w = &mut QuotaWarnings::new(self.fs());
            self.quota_reservation_put_locked(&mut self.ei_quota.lock(), res, w);
        }
    }

    /// i_sectors_acct() from @res, and what's left of it put, under one hold
    /// of the quota lock: a DIO write's, as each of its bios is written.
    pub(crate) fn i_sectors_acct_put(&self, res: &mut QuotaRes, sectors: i64) {
        let w = &mut QuotaWarnings::new(self.fs());
        let underflow = {
            let mut q = self.ei_quota.lock();
            let underflow = self.i_sectors_acct_locked(&mut q, Some(&mut *res), sectors, w);
            self.quota_reservation_put_locked(&mut q, res, w);
            underflow
        };
        if let Some(u) = underflow {
            self.i_blocks_underflow(u);
        }
    }

    /// A direct write started: inode_dio_begin(), and the page cache blocked,
    /// till the DioStarted is dropped.
    pub(crate) fn dio_start(&self) -> DioStarted {
        let count = DioCount::begin(self);
        self.ei_pagecache_lock.lock_raw(<PagecacheBlock as TwoState>::S);
        DioStarted(count)
    }

    /// An empty quota reservation of @self's: added to, and put when dropped.
    pub fn quota_reservation(&self) -> QuotaReservation<'_> {
        QuotaReservation { inode: self, res: QuotaRes::default() }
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

pub struct QuotaReservation<'i> {
    inode: &'i InodeInfo,
    res:   QuotaRes,
}

impl<'i> QuotaReservation<'i> {
    pub fn inode(&self) -> &'i InodeInfo {
        self.inode
    }

    pub fn add(&mut self, sectors: u64, check_enospc: bool) -> Result<(), BchError> {
        self.inode.quota_reservation_add(&mut self.res, sectors, check_enospc)
    }
}

impl Deref for QuotaReservation<'_> {
    type Target = QuotaRes;

    fn deref(&self) -> &QuotaRes {
        &self.res
    }
}

impl DerefMut for QuotaReservation<'_> {
    fn deref_mut(&mut self) -> &mut QuotaRes {
        &mut self.res
    }
}

impl Drop for QuotaReservation<'_> {
    fn drop(&mut self) {
        self.inode.quota_reservation_put(&mut self.res)
    }
}
