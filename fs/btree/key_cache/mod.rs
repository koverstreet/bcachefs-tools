// SPDX-License-Identifier: GPL-2.0

/* DOC(btree-key-cache)
 *
 * Fast single-key lookups for btrees where the same keys are read and updated
 * frequently. The primary user is the alloc btree: extent updates need to
 * update allocation information for the affected buckets, and doing a full
 * btree lookup for each would be expensive. The key cache keeps recently
 * accessed alloc keys in a hash table, allowing updates to be applied directly
 * without a btree traversal. Cached entries are flushed to the btree by
 * journal reclaim.
 */

mod fill;
mod flush;
pub(crate) use flush::{btree_insert_key_cached, btree_key_cache_drop};

use core::hash::{Hash, Hasher};
use core::ops::Deref;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed};
use crate::data_structures::dst_room::{Cursor, DstRoom};
use crate::btree::bkey::{BkeyI, BkeySC, POS_MIN, SPOS_MAX};
use crate::btree::iter::TransAttempt;
use crate::btree::locking::BtreeBkeyCachedCommon;
use crate::btree::path::{LockedNode, NodeLock, Paths, Write};
use crate::btree::trans::BtreeTrans;
use crate::btree::FsBtree;
#[cfg(kernel)]
use crate::c;
use crate::util::errno::Errno;
use crate::data_structures::{cuckoo::{Cuckoo, Entry}, enum_array::{ArrayEnum, EnumArray}, enum_set::EnumSet,
                             fast_list::{FastList, Listed}};
use crate::errcode::{BchError, Errcode};
use crate::format::{Bpos, Btree, Deleted, DiskBpos};
use crate::fs::{Fs, FsFlag};
use crate::journal::pins::JournalEntryPin;
use crate::locking::six::SixLockType::{SIX_LOCK_intent, SIX_LOCK_write};
use crate::locking::six::{SixHold, SixLockInitFlags};
use crate::locking::LockedBy;
use crate::os::time::Instant;
use crate::os::module::Quiesced;
use crate::os::shrinker::{Shrink, Shrinker};
use crate::os::slab::KmemCache;
use crate::os::workqueue::{Queue, ReffedWork};
use crate::prt;
use crate::errcode::init_or;
use crate::util::alloc::{Box, Flags, Global};
use crate::util::backref::BackRef;
use crate::util::place::{Contained, Placed, PlacedDrop};
use crate::util::projections::{TearSafe, Volatile};
use crate::util::rcu::{read_lock, RcuDropMember, RcuHead, Srcu, SrcuReadGuard};
use crate::util::rcu_pending::{Allocated, RcuPending, RcuRealloc};
use crate::util::time_stats::TimeStat;
use crate::util::{vstructs::plain_bytes, Printbuf, ToText};
use cstruct_macros::{placed, stable_enum, Init, MaybeZeroable, Plain, TypeInfo};
use pin_init::{pin_data, pin_init, PinInit};

#[stable_enum(closed)]
#[repr(u32)]
pub enum BkeyCachedFlag {
    accessed = 0,
    dirty = 1,
    immediate_flush = 2,
}

#[pin_data]
#[repr(C)]
#[derive(RcuHead, Init)]
#[init_args(lock_flags: SixLockInitFlags)]
pub struct BkeyCached {
    #[pin]
    #[init(BtreeBkeyCachedCommon::init(true, lock_flags, Flags::empty()))]
    pub c: BtreeBkeyCachedCommon,

    #[init(EnumSet::<BkeyCachedFlag, AtomicUsize>::default())]
    pub flags: EnumSet<BkeyCachedFlag, AtomicUsize>,
    /* set write locked; read unlocked, by the table's lookups and the flush walk */
    pub key: Volatile<BkeyCachedKey>,

    pub journal: JournalEntryPin,

    #[init(LockedBy::new(Default::default(), ()))]
    pub contents: LockedBy<EntryContents, (), NodeLock<BkeyCached>>,
    /* on bc->keys while it's in the table */
    #[pin]
    #[init(Listed::none())]
    pub listed: Placed<Listed<BkeyCached>, crate::at!(BkeyCached.listed)>,
    /* the key cache's lookups lock it: dropped once they're past it */
    #[rcu_head]
    #[init(unsafe { RcuDropMember::new() })]
    pub rcu: RcuDropMember<RcuHead>,
}

impl BkeyCached {
    pub fn dirty(&self) -> bool {
        self.flags.get(BkeyCachedFlag::dirty)
    }

    pub fn accessed(&self) -> bool {
        self.flags.get(BkeyCachedFlag::accessed)
    }

    pub fn immediate_flush(&self) -> bool {
        self.flags.get(BkeyCachedFlag::immediate_flush)
    }
}

pub(crate) type KeyTable = Cuckoo<Entry<BkeyCached>>;

/* One buffer, three u64s: hashed whole */
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain)]
pub struct BkeyCachedKey {
    pub btree_id: u32,
    pub pos: DiskBpos,
}

// Torn, a mix of two keys: a lookup that matches one locks the entry and
// checks its key again
impl TearSafe for BkeyCachedKey {}

impl Hash for BkeyCachedKey {
    fn hash<H: Hasher>(&self, h: &mut H) {
        h.write(plain_bytes(self));
    }
}

crate::keyed_by_value!(BkeyCached, |ck| ck.key.get() => BkeyCachedKey);

fn btree_uses_pcpu_readers(id: Btree) -> bool {
    id == Btree::subvolumes
}

static KEY_CACHE: KmemCache<BkeyCached> = KmemCache::new();

/// What the shrinker did with an entry.
#[derive(Clone, Copy, ToText, ArrayEnum)]
#[allow(non_camel_case_types)]
pub enum Shrunk {
    freed,
    skipped_dirty,
    skipped_accessed,
    skipped_lock_fail,
}

/// An entry, by its lock's readers: percpu, or not. Reused before the btree
/// trans SRCU's readers are past it, as lookups lock what they find and then
/// check its key.
#[pin_data]
#[repr(transparent)]
#[derive(RcuHead)]
pub struct Cached<const PCPU: bool> {
    #[pin]
    #[rcu_head]
    ck: BkeyCached,
}

unsafe impl<const PCPU: bool> RcuRealloc for Cached<PCPU> {
    type Claim<'a> = SixHold<'a>;

    /*
     * Claimed by taking its intent+write locks: only if the lock is idle (no
     * SRCU readers still using it), so it can be reused without blocking.
     * Called under p->lock; six_trylock is safe there (atomic ops only).
     */
    fn try_claim(&self) -> Option<SixHold<'_>> {
        bkey_cached_trylock(&self.ck).map(|ck| ck.into_parts().1)
    }
}

impl<const PCPU: bool> Cached<PCPU> {
    /// One made of fresh memory.
    fn new() -> impl PinInit<Self, BchError> {
        let flags = if PCPU {
            SixLockInitFlags::pcpu
        } else {
            SixLockInitFlags::empty()
        };
        pin_init!(Self { ck <- BkeyCached::init(flags) }? BchError)
    }
}

/// Freed entries, held a grace period of the btree trans SRCU.
pub(crate) type Pending<const PCPU: bool> = RcuPending<Cached<PCPU>, &'static KmemCache<BkeyCached>, BackRef<Srcu>>;

#[placed(FsBtree.key_cache)]
#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init)]
#[init_args(srcu: &Srcu)]
pub struct FsBtreeKeyCache {
    #[pin]
    #[init(::pin_init::init_zeroed())]
    pub(crate) table: KeyTable,
    /*
     * what's in the table, to walk: an entry's slot is from insert to evict.
     * Private: its entries are freed past the btree trans SRCU, not RCU as
     * items_from() has it - keys_from() is the walk.
     */
    #[pin]
    #[init(init_or(FastList::new(), Errcode::ENOMEM_fs_btree_key_cache_init))]
    keys: FastList<BkeyCached>,

    #[pin]
    pub(crate) shrinker: BtreeKeyCacheShrinker,
    #[pin]
    #[init(AtomicUsize::new(0))]
    pub(crate) shrink_iter: AtomicUsize,

    /* exit() drains them before FsBtree drops the trans SRCU */
    #[pin]
    #[init(RcuPending::new(Some(unsafe { BackRef::new(srcu) }), &KEY_CACHE), ENOMEM_fs_btree_cache_init)]
    pub(crate) pending: Pending<false>,
    /* the entries with pcpu reader locks */
    #[pin]
    #[init(RcuPending::new(Some(unsafe { BackRef::new(srcu) }), &KEY_CACHE), ENOMEM_fs_btree_cache_init)]
    pub(crate) pending_pcpu: Pending<true>,

    pub nr_keys: AtomicIsize,
    pub nr_dirty: AtomicIsize,

    /* shrinker stats: bumped by concurrent scans, as C's plain counters were */
    pub(crate) stats: EnumArray<Shrunk, AtomicUsize>,
}

impl FsBtreeKeyCache {
    pub fn nr_keys_need_flush(&self) -> usize {
        let nr_dirty = self.nr_dirty.load(Relaxed);
        let nr_keys = self.nr_keys.load(Relaxed);
        let max_dirty = 1024 + nr_keys / 2;

        nr_dirty.saturating_sub(max_dirty).max(0) as usize
    }

    pub fn dirty_over_max(&self) -> isize {
        let nr_dirty = self.nr_dirty.load(Relaxed);
        let nr_keys = self.nr_keys.load(Relaxed);
        let max_dirty = 4096 + (nr_keys * 3) / 4;

        nr_dirty - max_dirty
    }

    pub fn must_wait(&self) -> bool {
        self.dirty_over_max() > 0
    }

    pub fn wait_done(&self) -> bool {
        let nr_dirty = self.nr_dirty.load(Relaxed);
        let nr_keys = self.nr_keys.load(Relaxed);
        let max_dirty = 2048 + (nr_keys * 5) / 8;

        nr_dirty <= max_dirty
    }
}

/// An entry, held write locked: what its contents are written through.
pub(super) struct LockedEntry<'a> {
    ck:   LockedNode<'a, BkeyCached, Write>,
    held: SixHold<'a>,
}

impl<'a> LockedEntry<'a> {
    fn new(ck: &'a BkeyCached, held: SixHold<'a>) -> Self {
        assert!(held.ty() == SIX_LOCK_write && ptr::eq(held.lock(), &*ck.c.lock),
                "a key cache entry's handle without its write lock");
        LockedEntry { ck: unsafe { LockedNode::new_write(ck) }, held }
    }

    fn into_parts(self) -> (&'a BkeyCached, SixHold<'a>) {
        (self.ck.node(), self.held)
    }

    fn held(&self) -> LockedNode<'_, BkeyCached> {
        self.ck.held()
    }

    fn contents(&self) -> &EntryContents {
        self.ck.contents()
    }

    fn contents_mut(&mut self) -> &mut EntryContents {
        self.ck.contents_mut()
    }
}

impl Deref for LockedEntry<'_> {
    type Target = BkeyCached;

    fn deref(&self) -> &BkeyCached {
        self.ck.node()
    }
}

fn bkey_cached_trylock(ck: &BkeyCached) -> Option<LockedEntry<'_>> {
    let intent = ck.c.lock.try_lock_as(SIX_LOCK_intent)?;
    Some(LockedEntry::new(ck, intent.try_write().ok()?))
}

impl BtreeTrans<'_> {
    /// @pos's entry, found unlocked: for as long as the transaction holds the
    /// btree trans SRCU, which an entry is freed a grace period of.
    pub(crate) fn btree_key_cache_find(&self, btree: Btree, pos: Bpos) -> Option<&BkeyCached> {
        let key = BkeyCachedKey { btree_id: btree.0, pos: pos.into() };

        self.fs().btree.key_cache.table.get_entry(&key, &read_lock()).map(|ck| unsafe { &*ptr::from_ref(ck) })
    }
}

fn bkey_cached_lock_for_evict(ck: &BkeyCached) -> Option<LockedEntry<'_>> {
    let intent = ck.c.lock.try_lock_as(SIX_LOCK_intent)?;

    if ck.dirty() {
        return None;
    }

    Some(LockedEntry::new(ck, intent.try_write().ok()?))
}

impl FsBtreeKeyCache {
    fn bkey_cached_evict(&self, ck: &mut LockedEntry<'_>) -> bool {
        let ret = self.table.remove_entry(&ck.key.get(), NonNull::from(ck.ck.node()));
        if ret {
            ck.ck.node().listed.unlist();
            ck.key.set(BkeyCachedKey { btree_id: !0, pos: SPOS_MAX.into() });
            self.nr_keys.fetch_sub(1, Relaxed);
        }

        ret
    }

    /// Its entries, from slot @idx: for as long as @srcu, the btree trans
    /// SRCU's, is held.
    fn keys_from<'s>(&'s self, idx: usize, srcu: &'s SrcuReadGuard<'_>) -> impl Iterator<Item = (usize, &'s BkeyCached)> {
        ebug_assert!(ptr::eq(srcu.srcu(), &self.fs().btree.trans.barrier));
        unsafe { self.keys.items_from_unguarded(idx) }
    }

    /*
     * On bc->keys from before it's in the table until it's evicted: walkers hold
     * the btree trans SRCU, and an evicted entry is freed a grace period of it
     * later - so the walks never see one that's been freed.
     */
    fn bkey_cached_keys_add(&self, ck: &mut LockedEntry<'_>) -> Result<(), BchError> {
        // exit() frees every entry before bc->keys goes
        unsafe { ck.ck.node().listed.list(&self.keys) }
            .map_err(|_| BchError::from(Errcode::ENOMEM_btree_key_cache_create))
    }

    fn bkey_cached_free_noassert(&self, mut ck: LockedEntry<'_>) {
        ck.contents_mut().k = None;

        let (ck, held) = ck.into_parts();
        drop(held);

        /* by the lock it has: percpu read counts may not have been allocated */
        let pcpu_readers = ck.c.lock.six().readers.allocated();
        let ck = NonNull::from(ck);
        unsafe {
            if pcpu_readers {
                self.pending_pcpu.free(ck.cast())
            } else {
                self.pending.free(ck.cast())
            }
        }
    }

    fn bkey_cached_free(&self, trans: &BtreeTrans<'_>, ck: LockedEntry<'_>) {
        /*
         * we'll hit strange issues in the SRCU code if we aren't holding an
         * SRCU read lock...
         */
        ebug_assert!(trans.srcu_held());

        self.bkey_cached_free_noassert(ck);
    }

    /// The first of @cks that's clean and not locked, evicted: to be freed or
    /// reused.
    fn evict_first<'a>(&self, cks: impl IntoIterator<Item = &'a BkeyCached>) -> Option<LockedEntry<'a>> {
        cks.into_iter().filter(|ck| !ck.dirty()).find_map(|ck| {
            let mut ck = bkey_cached_lock_for_evict(ck)?;
            self.bkey_cached_evict(&mut ck).then_some(ck)
        })
    }

    /// An entry out of @key's slots, freed, to make room for @key when the
    /// table can't grow: whether there was one.
    fn evict_for(&self, trans: &BtreeTrans<'_>, key: &BkeyCachedKey) -> bool {
        let g = read_lock();
        let Some(ck) = self.evict_first(self.table.entries_in_slots_of(key, &g).into_iter().flatten()) else {
            return false;
        };
        self.bkey_cached_free(trans, ck);
        true
    }

    /// When there's no memory for a new entry: the walk's out of line.
    #[cold]
    #[inline(never)]
    fn bkey_cached_reuse<'s>(&'s self, srcu: &'s SrcuReadGuard<'_>) -> Option<LockedEntry<'s>> {
        self.evict_first(self.keys_from(0, srcu).map(|(_, ck)| ck))
    }
}

/// An entry's key buffer: the commit path reallocates it as its key grows.
pub(crate) type KeyBuf = Box<DstRoom<BkeyI>, Global>;

/// A key buffer with room for @u64s, holding a deleted key: an entry's, which
/// a fill puts its key in.
pub(crate) fn key_buf(u64s: usize) -> Option<KeyBuf> {
    Box::with_capacity_in(BkeyI::new(POS_MIN, Deleted::default()), u64s * size_of::<u64>(), Global).ok()
}

/// What an entry's lock protects: written with it write locked, read with it
/// held.
#[derive(Default, MaybeZeroable)]
pub struct EntryContents {
    /* its newest update's journal seq, which its pin is moved up to */
    pub(crate) seq: u64,
    /* its key, in a buffer of its own: none once it's freed */
    pub(crate) k: Option<KeyBuf>,
}

impl EntryContents {
    /// Its key buffer's room, in u64s: 0 for no buffer.
    pub(crate) fn key_room(&self) -> usize {
        self.k.as_ref().map_or(0, |k| k.capacity() / size_of::<u64>())
    }

    pub(crate) fn key(&self) -> &BkeyI {
        self.k.as_deref().expect("a key cache entry's key")
    }

    fn set_key(&mut self, k: BkeySC<'_>) {
        self.k.as_mut().expect("a key cache entry's key buffer").set(k)
            .unwrap_or_else(|e| panic!("a key cache key, in its entry's buffer: {e}"))
    }
}

/// A new entry, from @pending's alloc(), claimed, with its key's buffer: back
/// to it, its key buffer freed and its locks dropped, if it's dropped - as
/// when its key buffer can't be had, or relocking after it fails.
struct NewEntry<'a, const PCPU: bool> {
    pending: &'a Pending<PCPU>,
    /* taken by into_entry() */
    ck:      Option<LockedEntry<'a>>,
}

impl<'a, const PCPU: bool> NewEntry<'a, PCPU> {
    /// Not inlined: bkey_cached_alloc() has one for each PCPU, and only one
    /// runs.
    #[inline(never)]
    fn alloc(t: &TransAttempt<'_>, paths: &mut Paths<'_>, pending: &'a Pending<PCPU>, key_u64s: usize)
        -> Result<LockedEntry<'a>, BchError>
    {
        let enomem = || BchError::from(Errcode::ENOMEM_btree_key_cache_create);

        t.allocate_dropping_locks_in(paths, || {
            let (ck, held) = match pending.alloc().map_err(|_| enomem())? {
                Allocated::Made(ck, held) => (ck, held),
                Allocated::Uninit(m) => {
                    let ck = m.init(Cached::new())?;
                    (ck, ck.try_claim().expect("a fresh entry, its claim refused"))
                }
            };
            let mut ck = NewEntry { pending, ck: Some(LockedEntry::new(&ck.ck, held)) };
            let k = key_buf(key_u64s).ok_or_else(enomem)?;
            ck.ck.as_mut().expect("a new entry").contents_mut().k = Some(k);
            Ok(ck)
        }).map(NewEntry::into_entry)
    }

    fn into_entry(mut self) -> LockedEntry<'a> {
        self.ck.take().expect("a new entry")
    }
}

impl<const PCPU: bool> Drop for NewEntry<'_, PCPU> {
    fn drop(&mut self) {
        let Some(mut ck) = self.ck.take() else { return };
        ck.contents_mut().k = None;
        let (ck, held) = ck.into_parts();
        drop(held);
        unsafe { self.pending.free(NonNull::from(ck).cast()) }
    }
}

impl BtreeTrans<'_> {
    /// An entry with its key's buffer of @key_u64s, locked; None if there's no
    /// memory for one.
    fn bkey_cached_alloc(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, btree: Btree, key_u64s: usize)
        -> Result<Option<LockedEntry<'_>>, BchError>
    {
        let bc = &self.fs().btree.key_cache;

        let ck = if btree_uses_pcpu_readers(btree) {
            NewEntry::alloc(t, paths, &bc.pending_pcpu, key_u64s)
        } else {
            NewEntry::alloc(t, paths, &bc.pending, key_u64s)
        };
        match ck {
            Ok(ck) => Ok(Some(ck)),
            Err(e) if e.matches(Errno::ENOMEM) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ── The shrinker ─────────────────────────────────────────────────────────

/// The key cache's shrinker, Sync - a shrinker's owner is - as the key cache,
/// with its per-CPU counter and fast_list, isn't.
#[placed(FsBtreeKeyCache.shrinker)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct BtreeKeyCacheShrinker {
    pub(crate) shrink: Shrinker<Self>,
    /* the table shrunk once scan() has emptied it: its allocation, off reclaim */
    #[pin]
    pub(crate) shrink_table_work: ReffedWork<shrink_table, crate::field!(super.super.super.ro_ref)>,
}

impl Shrink for BtreeKeyCacheShrinker {
    fn shrinker(&self) -> &Shrinker<Self> {
        &self.shrink
    }

    fn count(&self) -> usize {
        self.container().count()
    }

    fn scan(&self, nr: usize) -> Option<usize> {
        let freed = self.container().scan(nr);
        if freed.is_some_and(|n| n > 0) {
            self.shrink_table_work.queue(Queue::system_dfl());
        }
        freed
    }

    fn object_bytes(&self) -> usize {
        size_of::<BkeyCached>()
    }
}

/// shrink_table_work: scan() runs in reclaim, and a smaller table is an
/// allocation.
pub(crate) fn shrink_table(s: &BtreeKeyCacheShrinker) {
    let _ = s.container().table.shrink();
}

impl PlacedDrop for BtreeKeyCacheShrinker {
    unsafe fn placed_drop(&self) {
        unsafe { self.shrink.unregister() }
    }
}

impl FsBtreeKeyCache {
    fn count(&self) -> usize {
        let nr = self.nr_keys.load(Relaxed) - self.nr_dirty.load(Relaxed);

        /*
         * Avoid hammering our shrinker too much if it's nearly empty - the
         * shrinker code doesn't take into account how big our cache is, if it's
         * mostly empty but the system is under memory pressure it causes nasty
         * lock contention:
         */
        (nr - 128).max(0) as usize
    }

    fn shrunk(&self, s: Shrunk) {
        self.stats[s].fetch_add(1, Relaxed);
    }

    fn scan(&self, nr: usize) -> Option<usize> {
        let fs = self.fs();
        let (mut scanned, mut freed) = (0, 0);
        let start = self.shrink_iter.load(Relaxed);
        let mut pos = start;

        let start_time = Instant::now();
        let srcu = fs.btree.trans.barrier.read_lock();
        let mut wrapped = false;

        /*
         * From where the last scan stopped, round to it again. What's evicted
         * is freed outside the walk, which stops at each and picks up from the
         * slot after: the entries are the SRCU's, which we hold. One at a
         * time, not a batch: this runs in reclaim, on whatever stack is left.
         */
        loop {
            let mut evicted = None;
            let (mut done, mut at_end) = (false, true);

            for (i, ck) in self.keys_from(pos, &srcu) {
                if wrapped && i >= start {
                    (done, at_end) = (true, false);
                    break;
                }

                if ck.dirty() {
                    self.shrunk(Shrunk::skipped_dirty);
                } else if ck.accessed() {
                    ck.flags.set(BkeyCachedFlag::accessed, false);
                    self.shrunk(Shrunk::skipped_accessed);
                } else if let Some(mut ck) = bkey_cached_lock_for_evict(ck) {
                    if self.bkey_cached_evict(&mut ck) {
                        evicted = Some(ck);
                        self.shrunk(Shrunk::freed);
                        freed += 1;
                    }
                } else {
                    self.shrunk(Shrunk::skipped_lock_fail);
                }

                pos = i + 1;
                scanned += 1;
                if scanned >= nr {
                    (done, at_end) = (true, false);
                    break;
                }
                if evicted.is_some() {
                    at_end = false;
                    break;
                }
            }

            if let Some(ck) = evicted {
                self.bkey_cached_free_noassert(ck);
            }

            if done || (at_end && wrapped) {
                break;
            }
            if at_end {
                (wrapped, pos) = (true, 0);
            }
        }

        self.shrink_iter.store(pos, Relaxed);

        fs.time(TimeStat::btree_key_cache_scan).update(start_time);

        Some(freed)
    }

    fn fs(&self) -> &Fs {
        self.container().container()
    }

    /// Ask the shrinker to free @nr keys, as memory pressure would.
    pub fn shrink(&self, nr: usize) {
        let _ = self.scan(nr);
    }

    pub(crate) fn exit(&self) {
        let fs = self.fs();

        unsafe { self.shrinker.placed_drop() };

        /* freed as the shrinker frees, one at a time */
        let srcu = fs.btree.trans.barrier.read_lock();
        let mut pos = 0;
        loop {
            let evicted = self.keys_from(pos, &srcu).next().map(|(i, ck)| {
                let mut ck = bkey_cached_trylock(ck).expect("a key cache entry locked at shutdown");
                assert!(self.bkey_cached_evict(&mut ck), "a key cache entry on bc->keys not in the table");
                pos = i + 1;
                ck
            });

            let Some(ck) = evicted else { break };
            self.bkey_cached_free_noassert(ck);
        }
        drop(srcu);

        let nr_dirty = self.nr_dirty.load(Relaxed);
        if nr_dirty != 0 && fs.journal.error().is_ok() && fs.flags.get(FsFlag::was_rw) {
            panic!("btree key cache shutdown error: nr_dirty nonzero ({nr_dirty})");
        }

        let nr_keys = self.nr_keys.load(Relaxed);
        if nr_keys != 0 {
            panic!("btree key cache shutdown error: nr_keys nonzero ({nr_keys})");
        }

        /* every entry's freed, and the shrinker's gone: nothing frees or allocates */
        unsafe {
            self.pending.exit();
            self.pending_pcpu.exit();
        }
    }

    pub(crate) fn setup(&self) -> Result<(), BchError> {
        let fs = self.fs();

        let mut name = Printbuf::new();
        prt!(&mut name, "{}-btree_key_cache", fs.name().to_str().unwrap_or("?"));
        Shrinker::register(&self.shrinker, name.as_c_str(), 1, 0)
            .map_err(|_| fs.err(Errcode::ENOMEM_fs_btree_cache_init))
    }
}

impl ToText for FsBtreeKeyCache {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(24);
        out.tabstop_push(12);

        prt!(out, "keys:\t{}\r\n",               self.nr_keys.load(Relaxed));
        prt!(out, "dirty:\t{}\r\n",              self.nr_dirty.load(Relaxed));
        prt!(out, "table size:\t{}\r\n",         self.table.capacity());
        out.newline();
        prt!(out, "shrinker:\n");
        self.stats.map(|n| n.load(Relaxed)).to_text(out);
        out.newline();
        prt!(out, "pending:\t{}\r\n",            self.pending.nr_pending() + self.pending_pcpu.nr_pending());
    }
}

pub fn btree_key_cache_module_exit(_q: &Quiesced<'_>) {
    #[cfg(kernel)]
    KEY_CACHE.destroy(_q)
}

pub fn btree_key_cache_module_init() -> Result<(), BchError> {
    // Not SLAB_ACCOUNT, as the btree cache's nodes aren't: see NodeBufs::alloc()
    #[cfg(kernel)]
    KEY_CACHE.create(c"bcachefs::BkeyCached", c::SLAB_RECLAIM_ACCOUNT)?;
    Ok(())
}
