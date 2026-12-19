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
//!
//! fsync flushes the journal to an inode's ei_journal_seq - raised by the
//! inode trigger, and by an extent update that leaves the inode alone - which
//! an inode leaving the cache would lose: one evicted with it unflushed
//! leaves an Evicted in its place, holding it, which the inode made next for
//! it starts from. The table's entries are the SumHead both have - places!()
//! - and a lookup sees no inode at an Evicted. The table owns its Evicted:
//! whoever takes one out frees it. Each is recorded in a fifo as it's made,
//! so the fifo's in roughly seq order: an eviction frees the Evicted whose
//! records the journal has flushed past, from the oldest, and if there are
//! still more than there are inodes, kicks the journal to flush the rest.

use crate::btree::iter::TransAttempt;
use crate::snapshots::{subvolume::SubvolInum, snapshot, subvolume};
use crate::data_structures::cuckoo::{Cuckoo, CuckooMultimap, Entry};
use crate::data_structures::fifo::{Fifo, FifoRead};
use crate::errcode::{Errcode, BchError};
use crate::format::Bpos;
use crate::fs::{Fs, FsFlag};
use crate::locking::{Locked, MemallocFlags, Mutex};
use crate::util::{alloc::Vec, maybe_rcu_alloc::MaybeRcuAlloc, place::{PlacedSum, SumHead},
                  rcu::{read_lock, RcuMember, ReadGuard}, siphash::SipHash13Key, Printbuf, ToText};
use crate::util::refcount::TryRefcount;
use crate::util::{futex::EventCount, sleep::Sleep};
use crate::os::kernel::HZ;
use crate::prt;
use core::ptr::NonNull;
use core::pin::Pin;
use core::sync::atomic::Ordering::Relaxed;
use cstruct_macros::Init;
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

use super::inode_info::{InodeInfo, InodeRef, ThisVfs, Vfs, VfsCache};

type NewInode = <ThisVfs as VfsCache>::New;

crate::places!(pub Cached: SubvolInum => CachedTyped {
    Inode(InodeInfo<V>.ei_inum) = 0,
    Evicted(Evicted.inum) = 1,
});

type Head = SumHead<Cached>;

#[pin_data]
#[derive(Init)]
#[init_args(inum: SubvolInum, seq: u64)]
pub struct Evicted {
    #[pin]
    #[init(inum)]
    inum:        PlacedSum<Cached, crate::at!(Evicted.inum)>,
    #[init(seq)]
    journal_seq: u64,
    #[init(RcuMember::default())]
    _rcu:        RcuMember,
}

fn head(inode: &InodeInfo) -> NonNull<Head> {
    NonNull::from(inode.ei_inum.sum())
}

#[derive(Clone, Copy)]
struct EvictedAt {
    inum: SubvolInum,
    seq:  u64,
}

const EVICTED_MIN: usize = 4096;

#[pin_data(PinnedDrop)]
pub struct InodeCache {
    inodes:  Cuckoo<Entry<Head>, SipHash13Key, 3>,
    /// Inode number -> subvolumes holding it
    by_inum: CuckooMultimap<u64, u32, 2, SipHash13Key, 3>,
    removed: EventCount,
    #[pin]
    evicted: Locked<Mutex, Fifo<EvictedAt>>,
}

#[pinned_drop]
impl PinnedDrop for InodeCache {
    fn drop(self: Pin<&mut Self>) {
        self.evicted_trim(&mut self.evicted.lock(), u64::MAX);
    }
}

impl InodeCache {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self {
            inodes:  Default::default(),
            by_inum: Default::default(),
            removed: Default::default(),
            evicted <- crate::new_lock!(Fifo::new(), "InodeCache::evicted"),
        })
    }

    fn get<'g>(&self, inum: &SubvolInum, g: &'g ReadGuard) -> Option<CachedTyped<'g>> {
        self.inodes.get_entry(inum, g).map(Head::typed)
    }

    /// @inum's, if it's in: referenced. One being freed is waited for - up to
    /// ten seconds, then looked up again - unlocking @t, if there's one: a
    /// restart, then.
    pub fn find(&self, t: Option<&TransAttempt<'_, '_>>, inum: SubvolInum)
        -> Result<Option<InodeRef>, BchError>
    {
        loop {
            let freeing = {
                let g = read_lock();
                let Some(CachedTyped::Inode(inode)) = self.get(&inum, &g) else { return Ok(None) };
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
                    matches!(self.get(&inum, &g), Some(CachedTyped::Inode(i)) if NonNull::from(i) == freeing)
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
        let inum = *inode.ei_inum;

        if nofail {
            let (i, subvol) = holder(inum);
            self.by_inum.add_nofail(i, subvol);
        } else {
            self.add_holder(inode.fs(), inum)?;
        }

        // in the cache, it's published: lookups find it
        let published = ThisVfs::publish(inode, |inode, _| loop {
            // SAFETY: freed a grace period after it's out, as the VFS frees
            // inodes, by RCU; its key set
            let e = unsafe { Entry::new(NonNull::from(inode.ei_inum.sum())) };
            let inserted = if nofail { Ok(self.inodes.insert_new_nofail(e)) } else { self.inodes.insert_new(e) };
            match inserted {
                Ok(Ok(())) => break Ok(()),
                Ok(Err(_)) if self.replace_evicted(inode, e) => break Ok(()),
                // another's in first: it, if it's still there
                Ok(Err(_)) => match self.find(t, inum).transpose() {
                    Some(old) => break Err(old),
                    None => continue,
                },
                Err(_) => break Err(Err(inode.fs().err(Errcode::ENOMEM_inode_cache_insert))),
            }
        });
        published.or_else(|ret| {
            self.remove_holder(inum);
            ret
        })
    }

    /// @entry, @inode's, in place of the Evicted its key has, if it has one -
    /// its seq @inode's first: whether it was.
    fn replace_evicted<V: Vfs>(&self, inode: &InodeInfo<V>, entry: Entry<Head>) -> bool {
        let g = read_lock();
        let Some(CachedTyped::Evicted(e)) = self.get(&inode.ei_inum, &g) else { return false };
        inode.journal_seq_update(e.journal_seq);
        let replaced = self.inodes.replace_entry(&*inode.ei_inum, NonNull::from(e.inum.sum()), entry);
        if replaced {
            self.evicted_free(e);
        }
        replaced
    }

    /// The journal seq of inode @inum in snapshot @snapshot raised to @seq, for
    /// its fsync, if it's cached: an update to one that isn't - fsck's - isn't
    /// a VFS op's, which fsync covers.
    pub fn journal_seq_update(&self, fs: &Fs, inum: u64, snapshot: u32, seq: u64) {
        let inum = SubvolInum { subvol: fs.snapshots.subvol(snapshot), inum };
        if let Some(CachedTyped::Inode(i)) = self.get(&inum, &read_lock()) {
            i.journal_seq_update(seq);
        }
    }

    /// @f of @inum's inode, if it's in - one being freed too: no reference
    /// taken, and nothing waited for.
    pub fn with_cached<R>(&self, inum: SubvolInum, f: impl FnOnce(&InodeInfo) -> R) -> Option<R> {
        let g = read_lock();
        match self.get(&inum, &g) {
            Some(CachedTyped::Inode(i)) => Some(f(i)),
            _ => None,
        }
    }

    /// @inode out, if it's in - and lookups waiting for it to go woken.
    pub fn remove(&self, inode: &InodeInfo) {
        if self.inodes.remove_entry(&*inode.ei_inum, head(inode)) {
            self.removed(inode);
        }
    }

    /// remove(), but an inode whose journal_seq is unflushed leaves an Evicted
    /// with it.
    pub fn evict(&self, inode: &InodeInfo) {
        let fs = inode.fs();
        let seq = inode.ei_journal_seq.load(Relaxed);
        if seq <= fs.journal.lock.flushed_seq_ondisk.get() || fs.opts.journal_flush_disabled.get() {
            return self.remove(inode);
        }

        let inum = *inode.ei_inum;
        let e = MaybeRcuAlloc::<Evicted>::new_nofail(Evicted::init(inum, seq)).expect("an Evicted, allocated nofail");
        // SAFETY: freed a grace period after it's out, by evicted_free()
        let entry = unsafe { Entry::new(NonNull::from(e.inum.sum())) };
        if !self.inodes.replace_entry(&inum, head(inode), entry) {
            return;
        }
        let _ = e.into_raw();
        self.removed(inode);

        let over = {
            // eviction runs from the inode shrinker: reclaim under this lock
            // mustn't recurse into it
            let _noio = MemallocFlags::noio();
            let mut evicted = self.evicted.lock();
            evicted.reserve_nofail(1);
            let _ = evicted.push_back(EvictedAt { inum, seq });
            self.evicted_trim(&mut evicted, fs.journal.lock.flushed_seq_ondisk.get());

            let nr = evicted.len();
            nr > EVICTED_MIN.max(self.inodes.len().saturating_sub(nr))
        };
        if over && (fs.journal.flushing_seq.load(Relaxed) as u64) < seq {
            fs.journal.flush_async();
        }
    }

    fn removed(&self, inode: &InodeInfo) {
        self.remove_holder(*inode.ei_inum);
        ThisVfs::uncached(inode);
        self.removed.wake();
    }

    /// The records from the oldest on that the journal has flushed past
    /// @flushed, out - and their Evicted, if they're still in: a later one
    /// for the same inode has a record of its own.
    fn evicted_trim(&self, evicted: &mut Fifo<EvictedAt>, flushed: u64) {
        while let Some(at) = evicted.peek_front().filter(|at| at.seq <= flushed).copied() {
            evicted.pop_front();

            let g = read_lock();
            if let Some(CachedTyped::Evicted(e)) = self.get(&at.inum, &g)
                && e.journal_seq <= flushed
                && self.inodes.remove_entry(&at.inum, NonNull::from(e.inum.sum()))
            {
                self.evicted_free(e);
            }
        }
    }

    /// @e, taken out of the table by the caller, freed - a grace period on.
    fn evicted_free(&self, e: &Evicted) {
        // SAFETY: the table's, from evict()'s into_raw(), which the caller
        // took out: once
        drop(unsafe { MaybeRcuAlloc::<Evicted>::from_raw(NonNull::from(e)) });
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
        let nr_evicted = self.evicted.lock().len();
        prt!(out, "evicted, journal seq unflushed:\t{}\n", nr_evicted);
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
