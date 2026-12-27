// SPDX-License-Identifier: GPL-2.0

//! The inode in memory, InodeInfo - C's struct bch_inode_info - both builds':
//! the kernel's VFS inode, and FUSE's in userspace. One borrowed for a VFS call
//! is a &InodeInfo: the call holds a reference on the inode for as long as it
//! runs. InodeRef is one Rust holds a reference on itself: a RefGuard on its
//! count, i_count in the kernel.
//!
//! ei_inode, the inode as last written, is read without a lock: its writers
//! are serialized by the inode's btree position, which a transaction still
//! holds locked after its commit, through update_after_write().
//!
//! Its VFS side is @v, a Vfs: in the kernel its struct inode, a VfsInode
//! (vfs/inode.rs has the rest of the kernel's side), and in userspace a
//! UserVfs, which keeps nothing of the inode. A Vfs keeps what it caches
//! current: the inode after each write, its times folded into one, i_blocks,
//! i_size, an ACL - made before the commit that writes it, so caching it can't
//! fail after, and cached under the update lock, or before the inode's in the
//! inode cache. VfsCache is an inode's life in the cache: made, published - by
//! a closure that puts it in at its address, the inode dropped if that fails -
//! and freed once its last reference is put: tried for, as the cache finds
//! inodes it doesn't hold.
//!
//! ei_update_lock, UpdateLock, serializes what the btree doesn't: a quota
//! transfer and the inode write that goes with it - set_projid(), setattr's,
//! rename's and the reinherit ioctl's - so the inode and its quota agree.
//!
//! ei_quota_lock, ei_quota, serializes the inode's quota accounting -
//! reservations and i_sectors_acct, against a transfer. ei_qid changes only
//! with both held, so either is enough to read it. ei_blocks is i_blocks:
//! bi_sectors as the inode's writes change it, ahead of ei_inode, which only
//! an inode write updates.
//!
//! parent() is the directory its backpointer names - the parent subvolume's,
//! for a subvolume's root; a file with more than one link is in more than
//! one.
//!
//! The times go both ways: the btree's writes set them, and
//! update_after_write() copies them in; the VFS sets them itself - atime on
//! access, mtime and ctime on a data write - and ->write_inode writes them
//! back. Every other field is the btree's.
//!
//! The VFS's updates reach the btree only at writeback - with lazytime, as
//! late as sync or eviction - so an inode write made meanwhile has to carry
//! them, or a crash can keep it and lose them (generic/622): fold_times(),
//! before the write's own changes, which still win - assigned, not max()ed,
//! as times can be set backwards. posix/namei.rs's writes peek the inode
//! themselves: fold_times_trans() writes the folded times first, in the same
//! transaction.

#![allow(non_camel_case_types)]

use crate::data_structures::sort::insertion_sort_by_key;
use crate::data_structures::{array_vec::ArrayVec, enum_set::EnumSet};
use core::ffi::CStr;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::btree::bkey::pos;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, TransAttempt};
use crate::init::dev::AtomicDevsMask;
use crate::os::posix_acl::AclType;
use crate::posix::acl_format::AclEntry;
use crate::posix::inode::{InodeUnpacked, VolatileInodeUnpacked};
use crate::posix::inode_format::InodeOptId;
use crate::posix::quota_format::{QuotaType, QuotaTypes};
use crate::snapshots::{format::Subvolume, subvolume::SubvolInum, subvolume};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::posix::{inode, inode_cache::{Cached, Evicted}, quota};
use crate::posix::inode_opts::{self, InodeOpt, InodeOptChange};
use crate::opts::IoOpts;
use crate::locking::{ExclusiveGuard, Locked, Mutex, SpinLock, TwoStateLock, TwoState, TwoStateGuard};
use crate::new_lock;
use crate::posix::quota::{QuotaAcctMode, QuotaWarnings, Qid};
use crate::util::place::PlacedSum;
use crate::util::projections::Volatile;
use crate::os::iattr::{ATTR_ATIME, ATTR_CTIME, ATTR_MTIME, ATTR_SIZE};
use cstruct_macros::{stable_enum, Init, MaybeZeroable, TypeInfo};
use pin_init::pin_data;

#[cfg(kernel)]
use {crate::data_structures::fast_list::{Listed, Slot},
     crate::locking::SpinLockIrq,
     cstruct_macros::Publish,
     pin_init::Zeroable,
     crate::os::vfs_inode::{Live, New, VfsInode},
     crate::os::workqueue::{run_raw, RawDelayedWork},
     crate::util::place::Placed,
     crate::vfs::{folio_state::FolioSectorState, inode::VfsInodeInfo, super_block::SuperBlock}};
use crate::util::alloc::{flags, AllocError, Flags};
use crate::util::refcount::{RefGuard, RefSlot, TryRefcount};
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
#[cfg(not(kernel))]
use crate::fs::FsRef;

use crate::format::Btree;

/*
 * The VFS's inode, and what we keep beside it. Shared - the kernel and C use it
 * while Rust has a &InodeInfo - so what Rust touches is typed for that: @v,
 * the VFS's side of it, a Vfs; ei_inode a VolatileInodeUnpacked;
 * ei_update_lock and ei_quota_lock Locked, the second over what it protects.
 */
#[pin_data]
#[repr(C)]
#[derive(TypeInfo, Init)]
#[cfg_attr(kernel, init_for(VfsInodeInfo<New>))]
#[cfg_attr(kernel, init_args(sb: &SuperBlock, list_slot: Slot<'_, InodeInfo>, gfp: Flags))]
#[cfg_attr(not(kernel), init_for(InodeInfo))]
#[cfg_attr(not(kernel), init_args(fs: FsRef))]
pub struct InodeInfo<V = ThisVfs> {
    #[pin]
    #[cfg_attr(kernel, init(VfsInode::new(sb, gfp)))]
    #[cfg_attr(not(kernel), init(super::user_vfs::UserVfs::new(fs)))]
    pub v: V,
    /* the inode cache's key: set before it's in, unchanged while it is */
    #[pin]
    #[init(SubvolInum::default())]
    pub ei_inum: PlacedSum<Cached, crate::at!(InodeInfo<V>.ei_inum)>,

    #[cfg(kernel)]
    #[pin]
    #[init(new_lock!(InodeReserved { ei_reserved_replicas: 0,
                                     ei_reserved_state: FolioSectorState::unallocated },
                     InodeReservedRange { ei_reserved_start: Zeroable::zeroed(),
                                          ei_reserved_end: Zeroable::zeroed() },
                     "InodeInfo::ei_reserved"))]
    pub ei_reserved: Locked<SpinLockIrq, InodeReserved, InodeReservedRange>,
    #[cfg(kernel)]
    pub ei_reserved_hits: AtomicU64,
    #[cfg(kernel)]
    pub ei_last_request_end: AtomicU64,
    #[cfg(kernel)]
    pub ei_writeback_hits: AtomicU64,

    /* its place on the filesystem's list, from before it's made: on it once it's in the cache */
    #[cfg(kernel)]
    #[pin]
    #[init(unsafe { Listed::reserved(list_slot) })]
    pub ei_listed: Placed<Listed<InodeInfo>, crate::at!(InodeInfo<V>.ei_listed)>,
    pub ei_flags: EnumSet<InodeInfoFlag, AtomicUsize>,

    #[pin]
    #[init(new_lock!((), "InodeInfo::ei_update_lock"))]
    pub ei_update_lock: Locked<Mutex>,
    pub ei_last_dirtied: Volatile<usize>,
    #[pin]
    #[init(TwoStateLock::new())]
    pub ei_pagecache_lock: TwoStateLock,

    /*
     * The quota the inode's usage is charged to: ei_blocks +
     * ei_quota_reserved is charged to ei_qid. ei_qid changes with
     * ei_update_lock held as well, so C reads it under either.
     */
    #[pin]
    #[init(new_lock!(InodeQuota { ei_qid: Default::default(), ei_quota_reserved: 0, ei_blocks: 0 },
                     "InodeInfo::ei_quota"))]
    pub ei_quota: Locked<SpinLock, InodeQuota>,

    /*
     * When we've been doing nocow writes we'll need to issue flushes to the
     * underlying block devices
     *
     * XXX: a device may have had a flush issued by some other codepath. It
     * would be better to keep for each device a sequence number that's
     * incremented when we isusue a cache flush, and track here the sequence
     * number that needs flushing.
     */
    pub ei_devs_need_flush: AtomicDevsMask,

    /* fsync's: the latest journal seq of an update to it (inode_cache.rs) */
    pub ei_journal_seq: AtomicU64,
    /* what it leaves in the cache in its place, evicted unflushed (inode_cache.rs) */
    pub ei_evicted: RefSlot<MaybeRcuAlloc<Evicted>>,

    /*
     * copy of inode in btree: written after a commit, the inode's btree
     * position still locked - which serializes its writers, not
     * ei_update_lock - and read without a lock
     */
    pub ei_inode: VolatileInodeUnpacked,

    #[cfg(kernel)]
    #[pin]
    #[init(crate::new_delayed_work!(run_raw::<InodeInfo>, "InodeInfo::ei_writeback_timer"))]
    pub ei_writeback_timer: RawDelayedWork,
}

pub trait Vfs {
    fn fs(&self) -> &Fs;
    fn update_after_write(&self, _fs: &Fs, _bi: &InodeUnpacked, _fields: u32) {}
    fn fold_times(&self, _fs: &Fs, _bi: &mut InodeUnpacked) {}
    fn set_blocks(&self, _blocks: u64) {}
    fn size(&self) -> u64;
    fn set_size(&self, size: u64);
    fn size_extend(&self, size: u64);
    fn casefold_changed(&self) {}

    type CachedAcl;
    fn alloc_cached_acl(_t: &TransAttempt<'_>, _acl: Option<&[AclEntry]>)
        -> Result<Option<Self::CachedAcl>, BchError>
    {
        Ok(None)
    }
    fn set_cached_acl(&self, _ty: AclType, _acl: Self::CachedAcl) {}
}

pub trait VfsCache: Vfs + Sized
    where InodeInfo<Self>: TryRefcount<Target = InodeInfo<Self>>
{
    type NewV: Vfs;
    type New: Deref<Target = InodeInfo<Self::NewV>>;

    fn alloc(fs: &Fs, gfp: Flags) -> Option<Self::New>;
    fn init(new: &mut Self::New, trans: &BtreeTrans<'_>, inum: SubvolInum, bi: &InodeUnpacked,
            subvol: &Subvolume);
    fn publish<E>(new: Self::New, f: impl FnOnce(&InodeInfo<Self::NewV>, NonNull<InodeInfo<Self>>) -> Result<(), E>)
        -> Result<RefGuard<InodeInfo<Self>>, E>;
    fn uncached(_inode: &InodeInfo<Self>) {}
}

#[cfg(kernel)]
pub type ThisVfs = VfsInode<Fs, Live>;
#[cfg(not(kernel))]
pub type ThisVfs = super::user_vfs::UserVfs;

pub type InodeRef = RefGuard<InodeInfo>;

#[stable_enum(closed)]
#[repr(u32)]
pub enum InodeInfoFlag {
    /*
     * A btree error on this inode: the VFS inode and the btree's may
     * disagree
     */
    EI_INODE_ERROR = 0,
    /* in a snapshot subvolume, which quotas don't count */
    EI_INODE_SNAPSHOT = 1,
    /*
     * set by a truncate of a nonempty file to 0: start writeback on
     * close - see DOC(replace-in-place) in vfs/file.rs
     */
    EI_INODE_FLUSH_ON_CLOSE = 2,
    /* its subvolume's deletion made its I/O fail, and that's been logged */
    EI_INODE_REVOKED_REPORTED = 3,
}

/*
 * Cached extent allocation state for [start, end), for skipping btree
 * lookups when initializing FolioSectors state in sequential buffered
 * writes.
 *
 * Staleness contract: extents may change toward allocated without
 * notice (worst case we over-reserve); anything that deallocates must
 * clear the range, under pagecache_block so no fill (under
 * pagecache_add) can straddle the deallocation. Fillers build their
 * result in locals and publish it in one go: fillers aren't
 * serialized against each other (page_mkwrite fills without i_rwsem),
 * and incremental publishing would let two fills interleave into a
 * range neither of them scanned.
 *
 * A lookup walks ahead to fill the range only while requests are landing
 * in it: ei_reserved_hits is an EWMA (weight 1/8, 1024 a hit) of whether each
 * request started between the last one's end, ei_last_request_end, and the
 * range's end - where a walk ahead would have covered it - and a lookup
 * walks ahead while it's at least half.
 */
#[cfg(kernel)]
#[repr(C)]
#[derive(MaybeZeroable, TypeInfo)]
pub struct InodeReserved {
    pub ei_reserved_replicas: u8,
    pub ei_reserved_state: FolioSectorState,
}

/// InodeReserved's range: written under ei_reserved_lock, and read without
/// it by the buffered write path, to take the lock only for a folio in it.
#[cfg(kernel)]
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct InodeReservedRange {
    pub ei_reserved_start: u64,
    pub ei_reserved_end: u64,
}

/// An inode's quota accounting, under ei_quota_lock.
#[repr(C)]
#[derive(MaybeZeroable, TypeInfo)]
pub struct InodeQuota {
    pub ei_qid: Qid,
    pub ei_quota_reserved: u64,
    pub ei_blocks: u64,
}

/// ei_pagecache_lock's states: adding to the page cache, or blocking adds.
pub enum PagecacheAdd {}
pub enum PagecacheBlock {}

impl TwoState for PagecacheAdd {
    const S: bool = false;
}

impl TwoState for PagecacheBlock {
    const S: bool = true;
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable)]
pub struct QuotaRes {
    pub sectors: u64,
}

impl InodeInfo {
    /// @inum's, looked up in @t, the inode cache first.
    pub fn get_trans(t: &TransAttempt<'_>, inum: SubvolInum) -> Result<InodeRef, BchError> {
        Self::get_in(t, inum, Some(crate::here!()))
    }

    /// get_trans(), logging as @warn if it isn't there.
    fn get_in(t: &TransAttempt<'_>, inum: SubvolInum, warn: Option<&CStr>) -> Result<InodeRef, BchError> {
        if let Some(inode) = t.fs().inode_cache.find(Some(t), inum)? {
            return Ok(inode);
        }
        let subvol = if warn.is_some() { subvolume::lookup_live(t, inum.subvol) } else { subvolume::find_live(t, inum.subvol) }?;
        let bi = inode::find_by_inum_in_snapshot(t, inum, subvol.snapshot.get(), warn)?;
        Self::cache_insert(t, inum, &bi, &subvol)
    }

    /// @inum's, the inode cache first, in a transaction of its own - and no
    /// warning if it isn't there, as a file handle's may not be.
    pub fn get(fs: &Fs, inum: SubvolInum) -> Result<InodeRef, BchError> {
        Self::get_outside(fs, inum, None)
    }

    /// The cache, then a transaction.
    pub(crate) fn get_outside(fs: &Fs, inum: SubvolInum, warn: Option<&CStr>) -> Result<InodeRef, BchError> {
        if let Some(inode) = fs.inode_cache.find(None, inum)? {
            return Ok(inode);
        }
        // before the locks its insert will be under
        fs.inode_cache.make_room();
        let trans = crate::btree_trans!(fs);
        trans.lockrestart_do(|t| Self::get_in(t, inum, warn))
    }

    /// A new VFS inode for @inum, made from @bi and put in the inode cache -
    /// or the one already there, if another lookup got there first. No
    /// restart is taken from here on but in allocating the inode, and nothing
    /// after: commit what the caller has first.
    pub(crate) fn cache_insert(t: &TransAttempt<'_>, inum: SubvolInum,
                               bi: &InodeUnpacked, subvol: &Subvolume)
        -> Result<InodeRef, BchError>
    {
        let fs = t.fs();
        let mut inode = match ThisVfs::alloc(fs, flags::NOWAIT) {
            Some(inode) => inode,
            None => t.drop_locks_do(|| ThisVfs::alloc(fs, flags::NOIO).ok_or_else(|| AllocError.into()))?,
        };
        ThisVfs::init(&mut inode, t.trans(), inum, bi, subvol);
        fs.inode_cache.insert(t, inode)
    }

    /// Whether evicting it deletes it: it has no links left. An unlinked
    /// subvolume's root inode reads nlink 0, but its deletion belongs to the
    /// subvolume deletion path, not us (see is_subvolume_root()): the
    /// snapshot sweep takes its keys.
    pub(crate) fn unlinked(&self, nlink: u32) -> bool {
        nlink == 0 && !self.ei_inode.get().is_subvolume_root()
    }

    pub(crate) fn evict_with(&self, delete: bool, vfs: impl FnOnce()) {
        let fs = self.fs();

        // evict() has waited for outstanding writeback, we'll do no more IO
        // through this inode: it's safe to remove from VFS inode hashtable here
        //
        // Do that now so that other threads aren't blocked from pulling it back
        // in, there's no reason for them to be:
        if !delete {
            fs.inode_cache.evict(self);
        }

        vfs();

        if delete {
            let (qid, blocks) = {
                let q = self.ei_quota.lock();
                (q.ei_qid, q.ei_blocks)
            };
            if !self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
                let w = &mut QuotaWarnings::new(fs);
                let _ = quota::acct(fs, qid, quota::Q_SPC, -(blocks as i64), QuotaAcctMode::WARN, w);
                let _ = quota::acct(fs, qid, quota::Q_INO, -1, QuotaAcctMode::WARN, w);
            }
            let _ = inode::rm(fs, self.inum());

            // If we are deleting, we need it present in the vfs hash table
            // so that fsck can check if unlinked inodes are still open:
            fs.inode_cache.remove(self);
        }
    }
}

// a new inode's too, NewInode::init()'s
impl<V: Vfs> InodeInfo<V> {
    pub fn fs(&self) -> &Fs {
        self.v.fs()
    }

    pub(crate) fn journal_seq_update(&self, seq: u64) {
        // The sequence only increases. A stale load can at worst cost
        // an extra fetch_max when writes complete out of order.
        if seq > self.ei_journal_seq.load(Ordering::Relaxed) {
            self.ei_journal_seq.fetch_max(seq, Ordering::Relaxed);
        }
    }

    pub fn inum(&self) -> SubvolInum {
        *self.ei_inum
    }

    /// A copy of ei_inode.
    pub fn inode(&self) -> InodeUnpacked {
        self.ei_inode.get()
    }

    #[inline(never)]
    pub fn io_opts(&self) -> IoOpts {
        inode_opts::get_inode(self.fs(), &self.ei_inode.io_opts.get())
    }

    /// Update the VFS inode to @bi, just committed in @trans - which still
    /// holds the inode's btree position locked. @fields: the ATTR_* that
    /// changed.
    pub fn update_after_write(&self, trans: &BtreeTrans<'_>, bi: &InodeUnpacked, fields: u32) {
        assert_eq!(bi.bi_inum, self.inum().inum, "updating the VFS inode {} to inode {}",
                   self.inum().inum, bi.bi_inum);
        trans.assert_pos_locked(Btree::inodes, pos(0, bi.bi_inum));

        self.v.update_after_write(self.fs(), bi, fields);
        if fields & ATTR_SIZE != 0 {
            self.v.set_size(bi.bi_size);
        }
        self.ei_inode.set(bi);
    }

    pub fn init_from(&self, trans: &BtreeTrans<'_>, bi: &InodeUnpacked, subvol: &Subvolume) {
        self.update_after_write(trans, bi, !0);
        *self.ei_quota.lock() = InodeQuota {
            ei_qid:            crate::posix::quota::qid(bi),
            ei_quota_reserved: 0,
            ei_blocks:         bi.bi_sectors,
        };
        if subvol.snap() {
            self.ei_flags.set(InodeInfoFlag::EI_INODE_SNAPSHOT, true);
        }
    }

    pub(crate) fn alloc_cached_acl(&self, t: &TransAttempt<'_>, acl: Option<&[AclEntry]>)
        -> Result<Option<V::CachedAcl>, BchError>
    {
        V::alloc_cached_acl(t, acl)
    }

    pub(crate) fn set_cached_acl(&self, ty: AclType, acl: Option<V::CachedAcl>) {
        if let Some(acl) = acl {
            self.v.set_cached_acl(ty, acl);
        }
    }
}

impl InodeInfo {
    pub fn parent(&self) -> SubvolInum {
        crate::posix::namei::parent_inum(self.inum(), &self.inode())
    }

    /// @bi, about to be written, with the VFS's times: see the file comment.
    pub(crate) fn fold_times(&self, bi: &mut InodeUnpacked) {
        self.v.fold_times(self.fs(), bi);
    }

    /// fold_times(), written in @t: for a write of this inode later in @t,
    /// whose peek sees it.
    pub(crate) fn fold_times_trans(&self, t: &TransAttempt<'_>) -> Result<(), BchError> {
        let mut iter = BtreeIter::uninit(t.trans());
        let mut bi = inode::peek(t, &mut iter, self.inum(), BtreeIterFlags::INTENT)?;
        self.fold_times(&mut bi);
        inode::write(t, &mut iter, &mut bi)
    }

    /// Forget the cached allocation state, as anything that deallocates must:
    /// see InodeReserved.
    #[cfg(kernel)]
    pub fn clear_reserved(&self) {
        let mut r = self.ei_reserved.lock();
        let range = r.published();
        range.ei_reserved_start.set(0);
        range.ei_reserved_end.set(0);
    }

    pub fn update_lock(&self) -> UpdateLock<'_> {
        UpdateLock { inode: self, _guard: self.ei_update_lock.lock() }
    }

    /// Take the update locks of @inodes, together, in lock_order().
    pub fn update_lock_all<const N: usize>(inodes: [&InodeInfo; N]) -> UpdateLocks<'_, N> {
        UpdateLocks(lock_order(inodes).map(|(subclass, inode)| {
            UpdateLock { inode, _guard: inode.ei_update_lock.lock_nested(subclass) }
        }).collect())
    }

    /// Block page cache adds to @inodes, together, in lock_order().
    pub fn pagecache_block_all<const N: usize>(inodes: [&InodeInfo; N])
        -> ArrayVec<TwoStateGuard<'_, PagecacheBlock>, N>
    {
        lock_order(inodes).map(|(_, inode)| inode.ei_pagecache_lock.lock()).collect()
    }
}

/// @inodes in address order, each once, with its lockdep subclass - so two
/// lockers of the same inodes can't deadlock.
fn lock_order<const N: usize>(mut inodes: [&InodeInfo; N]) -> impl Iterator<Item = (u32, &InodeInfo)> {
    insertion_sort_by_key(&mut inodes, |i| core::ptr::from_ref(*i));

    // C's subclasses start at 1
    (0..N).filter(move |&i| i == 0 || !core::ptr::eq(inodes[i], inodes[i - 1]))
          .map(move |i| (i as u32 + 1, inodes[i]))
}

pub struct UpdateLocks<'i, const N: usize>(ArrayVec<UpdateLock<'i>, N>);

impl<'i, const N: usize> UpdateLocks<'i, N> {
    /// @inode's, one of those locked.
    pub fn get(&self, inode: &InodeInfo) -> &UpdateLock<'i> {
        self.0.iter().find(|l| core::ptr::eq(l.inode, inode))
            .expect("UpdateLocks::get() of an inode not locked")
    }
}


/// ei_update_lock, held.
pub struct UpdateLock<'i> {
    inode:  &'i InodeInfo,
    _guard: ExclusiveGuard<'i, Mutex>,
}

impl<'i> UpdateLock<'i> {
    /// Move the inode's quota charges - its usage, i_blocks +
    /// ei_quota_reserved, and the inode itself - to @qid, in the quota types
    /// of @qtypes that are accounted.
    pub fn quota_transfer(&self, qid: Qid, qtypes: QuotaTypes, mode: QuotaAcctMode)
        -> Result<(), BchError>
    {
        let inode = self.inode;
        let fs = inode.fs();
        // @qid's entries, made before ei_quota, a spinlock: ours are there
        quota::prealloc(fs, qid)?;
        let w = &mut QuotaWarnings::new(fs);
        let mut q = inode.ei_quota.lock();

        let qtypes: QuotaTypes = (qtypes & quota::enabled_qtypes(fs)).into_iter()
            .filter(|&t| qid.q[t] != q.ei_qid.q[t])
            .collect();
        if qtypes.is_empty() {
            return Ok(());
        }

        // Quotas don't count snapshot inodes: only the qid changes.
        if !inode.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
            quota::transfer(fs, qtypes, qid, q.ei_qid, q.ei_blocks + q.ei_quota_reserved, mode, w)?;
        }

        for i in qtypes {
            q.ei_qid.q[i] = qid.q[i];
        }
        Ok(())
    }

    /// Move the inode to project @projid, quota and all.
    pub fn set_projid(&self, projid: u32) -> Result<(), BchError> {
        let mut qid = self.inode.ei_quota.lock().ei_qid;
        qid.q[QuotaType::QTYP_PRJ] = projid;

        self.quota_transfer(qid, QuotaTypes::QTYP_PRJ, QuotaAcctMode::PREALLOC)
    }

    /// Move the inode to @dir's project, if moving it into @dir would: it has
    /// no project of its own, and @dir's is different.
    pub fn inherit_project(&self, dir: &InodeInfo) -> Result<(), BchError> {
        let project = InodeOpt::of(InodeOptId::project);
        let (bi, dir_bi) = (self.inode.inode(), dir.inode());
        if project.is_own(&bi) || project.get(&dir_bi) == project.get(&bi) {
            return Ok(());
        }
        // dir's quota lock dropped before ours is taken: the same class, either order
        let projid = dir.ei_quota.lock().ei_qid.q[QuotaType::QTYP_PRJ];
        self.set_projid(projid)
    }

    /// Change the inode with @set, in a transaction of its own that's
    /// committed, then update the VFS inode - @fields, the ATTR_* that
    /// changed. @set runs in each attempt, on the inode as it is in the btree,
    /// its times the VFS's.
    pub fn write_inode<F>(&self, fields: u32, mut set: F) -> Result<(), BchError>
    where
        F: FnMut(&TransAttempt<'_>, &mut InodeUnpacked) -> Result<(), BchError>,
    {
        self.write_inode_if(fields, |t, bi| set(t, bi).map(|()| true)).map(|_| ())
    }

    /// write_inode(), but @set says whether there's anything to write: if
    /// not, nothing's written or updated. Whether it wrote.
    pub fn write_inode_if<F>(&self, fields: u32, mut set: F) -> Result<bool, BchError>
    where
        F: FnMut(&TransAttempt<'_>, &mut InodeUnpacked) -> Result<bool, BchError>,
    {
        let inode = self.inode;
        let fs = inode.fs();
        let trans = crate::btree_trans!(fs);
        // Outside the attempt: the propagate it starts is finished after the
        // commit
        let mut opt_change = InodeOptChange::new();

        let wrote = trans.lockrestart_do(|t| {
            opt_change = InodeOptChange::new();

            let mut iter = BtreeIter::uninit(t.trans());
            let mut bi = inode::peek_warn(t, &mut iter, inode.inum(), BtreeIterFlags::INTENT,
                                          Some(crate::here!()))?;
            let old_r = inode::reconcile_opts_get(fs, &bi);

            inode.fold_times(&mut bi);
            if !set(t, &mut bi)? {
                return Ok(false);
            }

            // iter's snapshot, not bi_snapshot: peek can find the inode at an
            // ancestor, but it's written here
            opt_change.record(t, &old_r, &bi, iter.snapshot())?;
            inode::write(t, &mut iter, &mut bi)?;
            t.commit(None, CommitFlags::NO_ENOSPC)?;

            inode.update_after_write(t.trans(), &bi, fields);
            Ok(true)
        })?;

        if wrote {
            opt_change.finish(&trans)?;
        }
        Ok(wrote)
    }

    /// i_size to @new_size, and the times of @fields to now.
    pub fn write_size(&self, new_size: u64, fields: u32) -> Result<(), BchError> {
        let now = self.inode.fs().current_time();

        self.write_inode(fields, |_, bi| {
            bi.bi_size = new_size;
            if fields & ATTR_ATIME != 0 {
                bi.bi_atime = now;
            }
            if fields & ATTR_MTIME != 0 {
                bi.bi_mtime = now;
            }
            if fields & ATTR_CTIME != 0 {
                bi.bi_ctime = now;
            }
            Ok(())
        })
    }
}

