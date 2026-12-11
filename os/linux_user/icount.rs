// SPDX-License-Identifier: GPL-2.0

//! An inode's reference count in userspace, as i_count is the kernel's -
//! but only we take references: there's no VFS here to hold inodes or walk
//! them. A reference is tried for all the same, as the inode cache finds
//! inodes it doesn't hold. The last put evicts the inode - deleting it, if it
//! has no links left - and its memory goes a grace period on, as the cache's
//! lookups read it under RCU.

use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicU32, Ordering::{Acquire, Relaxed, Release}};

use crate::posix::inode_info::InodeInfo;
use crate::posix::user_vfs::UserVfs;
use crate::util::atomic::try_update;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::rcu::RcuMember;
use crate::util::refcount::{RefGuard, Refcount, TryRefcount};

pub struct ICount {
    count: AtomicU32,
    _rcu:  RcuMember,
}

impl ICount {
    pub fn new() -> Self {
        ICount { count: AtomicU32::new(1), _rcu: RcuMember::default() }
    }
}

pub fn into_ref(new: MaybeRcuAlloc<InodeInfo<UserVfs>>) -> RefGuard<InodeInfo<UserVfs>> {
    unsafe { RefGuard::adopt(new.into_raw().as_ref()) }
}

unsafe impl Refcount for InodeInfo<UserVfs> {
    type Target = Self;

    fn target(&self) -> &Self {
        self
    }

    unsafe fn inc(&self) {
        self.v.count.count.fetch_add(1, Relaxed);
    }

    unsafe fn dec(&self) {
        if self.v.count.count.fetch_sub(1, Release) != 1 {
            return;
        }
        fence(Acquire);

        self.evict_with(self.unlinked(self.inode().nlink()), || {});
        // into_ref()'s: a count that started at one reaches zero only once
        // its creator's reference is put
        drop(unsafe { MaybeRcuAlloc::<Self>::from_raw(NonNull::from(self)) });
    }
}

unsafe impl TryRefcount for InodeInfo<UserVfs> {
    fn try_inc(&self) -> bool {
        try_update(&self.v.count.count, Relaxed, Relaxed, |c| (c != 0).then_some(c + 1)).is_ok()
    }
}
