// SPDX-License-Identifier: GPL-2.0

//! The inode cache: every VFS inode of ours, by subvolume and inode number -
//! bcachefs's own, never the VFS's inode hash (inode_fake_hash()). Only fully
//! made inodes go in, after their commit, so there's no I_NEW protocol.
//!
//! And which subvolumes hold an inode number - a cached inode, or a tmpfile's
//! guard before it has one: fsck asks, before it deletes an unlinked inode,
//! whether a version of it in a descendant snapshot is open.
//!
//! An inode's in if it's in the table: a lookup holds RCU from the table to
//! the inode's i_lock, so it needs nothing else to know. One that finds an
//! inode the VFS is freeing - evict's to remove, which the VFS calls with
//! I_FREEING set - waits for it to go.

use crate::btree::iter::TransAttempt;
use crate::snapshots::{subvolume::SubvolInum, snapshot, subvolume};
use crate::data_structures::cuckoo::{Cuckoo, CuckooMultimap, Entry};
use crate::errcode::{Errcode, BchError};
use crate::format::Bpos;
use crate::fs::{Fs, FsFlag};
use crate::locking::MemallocFlags;
use crate::util::{alloc::Vec, rcu::read_lock, siphash::SipHash13Key, Printbuf, ToText};
use crate::util::refcount::TryRefcount;
use crate::util::{futex::EventCount, sleep::Sleep};
use crate::os::kernel::HZ;
use crate::prt;
use core::ptr::NonNull;

use super::inode_info::{InodeInfo, InodeRef, ThisVfs, VfsCache};

type NewInode = <ThisVfs as VfsCache>::New;

/// An inode as the cache keys it: by its subvol_inum, set before it's in and
/// unchanged while it is.
#[repr(transparent)]
pub struct Cached(InodeInfo);

impl Cached {
    fn of(inode: &InodeInfo) -> NonNull<Cached> {
        NonNull::from(inode).cast()
    }
}

crate::keyed_by!(Cached, |e| &e.0.ei_inum => SubvolInum);

#[derive(Default)]
pub struct InodeCache {
    inodes:  Cuckoo<Entry<Cached>, SipHash13Key, 3>,
    /// Inode number -> subvolumes holding it
    by_inum: CuckooMultimap<u64, u32, 2, SipHash13Key, 3>,
    removed: EventCount,
}

impl InodeCache {
    /// @inum's, if it's in: referenced. One being freed is waited for - up to
    /// ten seconds, then looked up again - unlocking @t, if there's one: a
    /// restart, then.
    pub fn find(&self, t: Option<&TransAttempt<'_, '_>>, inum: SubvolInum)
        -> Result<Option<InodeRef>, BchError>
    {
        loop {
            let freeing = {
                let g = read_lock();
                let Some(cached) = self.inodes.get_entry(&inum, &g) else { return Ok(None) };
                let inode = &cached.0;
                if let Some(r) = inode.tryget() {
                    return Ok(Some(r));
                }
                NonNull::from(inode)
            };

            // remove()'s wake comes after it takes the inode out: one after
            // the snapshot, if it's still in
            let wait = || {
                let seen = self.removed.snapshot();
                let still = {
                    let g = read_lock();
                    self.inodes.get_entry(&inum, &g).is_some_and(|c| NonNull::from(&c.0) == freeing)
                };
                if still {
                    let _ = self.removed.wait(seen, Sleep::UNINTERRUPTIBLE.timeout(10 * HZ as usize));
                }
                Ok(())
            };
            match t {
                Some(t) => t.drop_locks_do(wait)?,
                None => wait()?,
            }
        }
    }

    /// @inode in - or the one a racing lookup put in first, @inode given up.
    /// Fails, @inode given up, only if there's no memory.
    pub fn insert(&self, t: &TransAttempt<'_, '_>, inode: NewInode) -> Result<InodeRef, BchError> {
        self.insert_mode(Some(t), inode, false)
    }

    /// insert(), for a new inode, whose create has committed: there's no other
    /// to race with, and no failing - __GFP_NOFAIL, if it has to allocate.
    pub fn insert_nofail(&self, inode: NewInode) -> InodeRef {
        self.insert_mode(None, inode, true).expect("a nofail insert of a new inode failed")
    }

    /// Room made ahead, by a caller that can block: Cuckoo::make_room().
    /// Failing, insert() is left to make it.
    pub fn make_room(&self) {
        let _noio = MemallocFlags::noio();
        let _ = self.inodes.make_room();
        let _ = self.by_inum.make_room();
    }

    fn insert_mode(&self, t: Option<&TransAttempt<'_, '_>>, inode: NewInode, nofail: bool)
        -> Result<InodeRef, BchError>
    {
        // under the caller's btree locks, often: reclaim mustn't recurse into them
        let _noio = MemallocFlags::noio();
        let inum = inode.ei_inum;

        if nofail {
            let (i, subvol) = holder(inum);
            self.by_inum.add_nofail(i, subvol);
        } else {
            self.add_holder(inode.fs(), inum)?;
        }

        // in the cache, it's published: lookups find it
        let published = ThisVfs::publish(inode, |inode, p| loop {
            // SAFETY: freed a grace period after it's out, as the VFS frees
            // inodes, by RCU; its key set
            let e = unsafe { Entry::new(p.cast::<Cached>()) };
            let inserted = if nofail { Ok(self.inodes.insert_new_nofail(e)) } else { self.inodes.insert_new(e) };
            match inserted {
                Ok(Ok(())) => break Ok(()),
                // another's in first: it, if it's still there
                Ok(Err(_)) => match self.find(t, inum).transpose() {
                    Some(old) => break Err(old),
                    None => continue,
                },
                Err(_) => break Err(Err(inode.fs().err(Errcode::ENOMEM_inode_cache_insert))),
            }
        });
        let inode = published.or_else(|ret| {
            self.remove_holder(inum);
            ret
        })?;

        // Another instance can be written and evicted between init and
        // insertion. Sample after publication and preserve any newer write.
        inode.journal_seq_update(inode.fs().journal_cur_seq());
        Ok(inode)
    }

    /// @f of @inum's inode, if it's in - one being freed too: no reference
    /// taken, and nothing waited for.
    pub fn with_cached<R>(&self, inum: SubvolInum, f: impl FnOnce(&InodeInfo) -> R) -> Option<R> {
        let g = read_lock();
        self.inodes.get_entry(&inum, &g).map(|c| f(&c.0))
    }

    /// @inode out, if it's in - and lookups waiting for it to go woken.
    pub fn remove(&self, inode: &InodeInfo) {
        if !self.inodes.remove_entry(&inode.ei_inum, Cached::of(inode)) {
            return;
        }
        self.remove_holder(inode.ei_inum);
        ThisVfs::uncached(inode);
        self.removed.wake();
    }

    /// @inum held, for or_descendents_is_open(), until the guard's dropped.
    pub fn hold(&self, fs: &Fs, inum: SubvolInum) -> Result<Held<'_>, BchError> {
        self.add_holder(fs, inum)?;
        Ok(Held { cache: self, inum })
    }

    /// @inum held by an inode in the cache - or by a Held.
    fn add_holder(&self, fs: &Fs, inum: SubvolInum) -> Result<(), BchError> {
        let _noio = MemallocFlags::noio();
        let (i, subvol) = holder(inum);
        self.by_inum.add(i, subvol).map_err(|_| fs.err(Errcode::ENOMEM_inode_cache_insert))
    }

    fn remove_holder(&self, inum: SubvolInum) {
        let (i, subvol) = holder(inum);
        let was = self.by_inum.remove(&i, &subvol);
        assert!(was, "inode cache: {}:{} not held by its subvolume", inum.subvol, inum.inum);
    }

    /// The subvolumes holding inode number @inum.
    fn holders(&self, inum: u64) -> Result<Vec<u32>, BchError> {
        let _noio = MemallocFlags::noio();
        let mut subvols = Vec::new();
        loop {
            // copied out under a spinlock: room made first, outside it
            let n = self.by_inum.with(&inum, |s| s.len());
            subvols.reserve(n)?;
            let fit = self.by_inum.with(&inum, |s| {
                s.len() <= subvols.capacity() && {
                    subvols.clear();
                    subvols.extend_from_slice(s).is_ok()
                }
            });
            if fit {
                return Ok(subvols);
            }
        }
    }
}

impl ToText for InodeCache {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        prt!(out, "inodes:\n");
        self.inodes.to_text(&mut out.indent(2));
        prt!(out, "by inode number:\n");
        self.by_inum.to_text(&mut out.indent(2));
    }
}

/// Marks an inode number as held for as long as the guard is in scope, without
/// an inode to hang it on.
///
/// O_TMPFILE commits an inode that is already unlinked, so from the commit
/// onwards a scanning fsck pass can see the key - while create() is still
/// several steps away from having an inode in the cache.
/// or_descendents_is_open() would answer "not open" for a file the caller is
/// about to be handed a descriptor for, and check_inode() deletes exactly
/// that.
pub struct Held<'c> {
    cache: &'c InodeCache,
    inum:  SubvolInum,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.cache.remove_holder(self.inum)
    }
}

/// @inum as by_inum has it: its inode number, held by its subvolume.
fn holder(inum: SubvolInum) -> (u64, u32) {
    (inum.inum, inum.subvol)
}

/// Whether the inode at @pos, or a version of it in a descendant snapshot, is
/// open - so fsck mustn't delete it.
pub fn or_descendents_is_open(t: &TransAttempt<'_, '_>, pos: Bpos) -> Result<bool, BchError> {
    let fs = t.fs();
    if !fs.flags.get(FsFlag::started) {
        return Ok(false);
    }

    for subvol in fs.inode_cache.holders(pos.offset)? {
        let snap = subvolume::lookup(t, subvol)?.snapshot();
        if snapshot::is_ancestor(t, snap, pos.snapshot) {
            return Ok(true);
        }
    }
    Ok(false)
}
