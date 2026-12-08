// SPDX-License-Identifier: GPL-2.0

//! btree_path: the low level path to a btree node, which holds its locks.

use core::cmp::Ordering;
use core::marker::PhantomData;
use core::mem::{offset_of, ManuallyDrop};
use core::ops::{Deref, DerefMut, Index, IndexMut};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use crate::btree::bkey::{bkey_eq, bkey_ge, bkey_le, BkeyI, BkeyV};
use crate::btree::cache::{btree_id_level_to_text, OwnedNode};
use crate::btree::iter::{BtreeIterFlags, BtreeNodeRef, BtreeTrans};
use crate::btree::key_cache::{BkeyCached, EntryContents};
use crate::btree::locking::{BtreeBkeyCachedCommon, BtreeNodeLockedType::{self, *}};
use crate::btree::node::iter::KeyIter;
use crate::btree::node::keys::{BsetTreeMut, Keys, LastBsetMut};
use crate::btree::node::{BtreeNode, NodeContents, NodeKey};
use crate::btree::traverse::advance_to_pos;
use crate::btree::trans::TransWaiter;
use crate::btree::update::BtreeInsertEntry;
use crate::data_structures::bitmap::{AtomicBitmap, Bitmap};
use crate::debug::{params::debug_check_iterators, trace::{events, TraceEvent}};
use crate::errcode::{err_ptr, ptr_err, BchError, Errcode};
use crate::format::{levels, BTREE_MAX_DEPTH, Bkey, BkeyType, Bpos, Btree, Level, Val};
use crate::fs::Fs;
use crate::locking::six::{six_trylock_ip, SixHold, SixLock, SixLockType};
use crate::locking::{Alone, Guard, Locked, LockedBy, Publish};
#[cfg(CONFIG_BCACHEFS_LOCK_TIME_STATS)]
use crate::os::kernel::local_clock;
use crate::prt;
use crate::types::bits_to_longs;
use crate::util::alloc::{kfree_rcu_mightsleep, kvzalloc_nofail};
use crate::util::backtrace::prt_symbol;
use crate::util::rcu::{rcu_assign_pointer, ReadGuard};
use crate::util::Printbuf;
use cstruct_macros::{bitfield, BitfieldMembers, MaybeZeroable, NoUninit, Publish};

/* Number of btree paths we preallocate, usually enough */
pub const BTREE_ITER_INITIAL: u32 = 64;

/* never exceed limit */
pub const BTREE_ITER_MAX: u32 = 1 << 10;

#[repr(C)]
#[derive(Default, MaybeZeroable)]
pub struct BtreeTransPaths {
    pub nr_paths: usize,
    pub paths: [BtreePath; 0],
}

pub type PathIdx = u16;

/// Clone and Copy, which #[derive] would bound on T: these have their T only
/// by pointer.
macro_rules! copy {
    ([$($g:tt)*] $t:ty) => {
        impl<$($g)*> Clone for $t {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<$($g)*> Copy for $t {}
    };
}

/// What a peek found: a key's value - HOLE for a hole - its header where the
/// peek unpacked or copied it - for an iterator's peek, its own, iter->k.
#[derive(Clone, Copy)]
pub(crate) struct KeyVal(pub(crate) *const Val);

impl KeyVal {
    /// A hole's value, synthesized: empty, at a dangling address - aligned
    /// and never null, as a slice of it has to be.
    pub(crate) const HOLE: KeyVal = KeyVal(NonNull::dangling().as_ptr());
}

/// A path level's node, as C has it: NULL above the root, an error pointer
/// saying why there's no node, or the node - only had by decoding it. An
/// enum can't be one pointer, as Rust's only pointer niche is NULL.
#[repr(transparent)]
#[derive(::pin_init::Zeroable, NoUninit)]
pub struct NodePtr<T>(*mut T);
copy!([T] NodePtr<T>);
crate::volatile_word!(impl<T> NodePtr<T>);

impl<T> PartialEq for NodePtr<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T> NodePtr<T> {
    pub fn null() -> Self {
        NodePtr(core::ptr::null_mut())
    }

    pub fn err(e: BchError) -> Self {
        NodePtr(err_ptr(e))
    }

    pub fn node(node: NonNull<T>) -> Self {
        NodePtr(node.as_ptr())
    }

    pub fn get(self) -> Result<Option<NonNull<T>>, BchError> {
        ptr_err(self.0).map_or(Ok(NonNull::new(self.0)), Err)
    }

    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    pub fn is_node(self) -> bool {
        matches!(self.get(), Ok(Some(_)))
    }

    /// Whether it's @b: by address, reading nothing.
    pub fn is(self, b: *const T) -> bool {
        core::ptr::eq(self.0, b)
    }

    pub fn as_ptr(self) -> *mut T {
        self.0
    }
}

#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct BtreePathLevel<T: PathNode = BtreeBkeyCachedCommon> {
    /* a cached path's is a struct bkey_cached's */
    pub b: NodePtr<T>,
    #[unpublished] pub iter: KeyIter,
    #[unpublished] pub lock_seq: u32,
    #[cfg(CONFIG_BCACHEFS_LOCK_TIME_STATS)]
    #[unpublished] pub lock_taken_time: u64,
}
copy!([T: PathNode] BtreePathLevel<T>);

/// A path's levels, indexed by level.
#[repr(transparent)]
#[derive(Clone, Copy, MaybeZeroable)]
pub struct Levels<T> {
    levels: [T; BTREE_MAX_DEPTH as usize],
}

impl<T> Index<Level> for Levels<T> {
    type Output = T;

    #[inline(always)]
    fn index(&self, level: Level) -> &T {
        &self.levels[usize::from(level)]
    }
}

impl<T> IndexMut<Level> for Levels<T> {
    #[inline(always)]
    fn index_mut(&mut self, level: Level) -> &mut T {
        &mut self.levels[usize::from(level)]
    }
}

// a transparent [T; N], published as it is
unsafe impl<T: Publish> Publish for Levels<T> {
    type Peek = Levels<T::Peek>;
    type Mut = Levels<T::Mut>;
}

impl<T> Levels<T> {
    pub fn iter(&self) -> core::slice::Iter<'_, T> {
        self.levels.iter()
    }

    pub fn iter_mut(&mut self) -> core::slice::IterMut<'_, T> {
        self.levels.iter_mut()
    }
}

impl<'a, T> IntoIterator for &'a Levels<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Levels<T> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// A path's level as C has it, BTREE_MAX_DEPTH above the root: its bitfield's,
/// its lock order's and what's printed.
const fn level_from_bits(v: u8) -> Option<Level> {
    Level::new(v)
}

pub(crate) const fn level_into_bits(level: Option<Level>) -> u8 {
    match level {
        Some(l) => l.get(),
        None    => BTREE_MAX_DEPTH as u8,
    }
}

#[bitfield(u16)]
pub struct BtreePathBits {
    #[bits(7)] pub btree_id: Btree,
    cached:           bool,
    preserve:         bool,
    /*
     * When true, failing to relock this path will cause the transaction to
     * restart:
     */
    should_be_locked: bool,
    #[bits(3, from = level_from_bits, into = level_into_bits)]
    level:            Option<Level>,
    locks_want:       u3,
}

/// A path whose levels are Ts: BtreePath<BtreeNode>, a key cache path's
/// BtreePath<bkey_cached>, or - the default - any path, its levels seen as
/// their common parts. All are C's struct btree_path.
#[repr(C)]
#[derive(MaybeZeroable, BitfieldMembers, Publish)]
pub struct BtreePath<T: PathNode = BtreeBkeyCachedCommon> {
    #[unpublished] pub sorted_idx: PathIdx,
    #[unpublished] pub ref_: u8,
    #[unpublished] pub intent_ref: u8,

    /* btree_iter_copy starts here: */
    pub pos: Bpos,

    #[members(published)]
    pub bits: BtreePathBits,
    pub nodes_locked: u8,

    pub l: Levels<BtreePathLevel<T>>,
    /* C's TRACK_PATH_ALLOCATED, which btree/types_inline.h defines from
     * these: rustc sees only the configuration */
    #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
    #[unpublished] pub ip_allocated: usize,
}

/// A path as it was, for a trace: a copy that can't be had as a path, so
/// nothing takes its record of locks for locks held.
pub(crate) struct PathSnapshot(BtreePath);

impl PathSnapshot {
    pub(crate) fn of(path: &BtreePath) -> Self {
        PathSnapshot(BtreePath { ..*path })
    }

    pub(crate) fn to_text(&self, out: &mut Printbuf, idx: PathIdx) {
        self.0.to_text(out, idx)
    }
}

/// A transaction's path table, borrowed: one borrow at a time, by a bit in
/// the transaction's flags - a RefCell's - so a Rust entry into the btree code
/// made while it's in there panics rather than aliasing the table. Growing it
/// will take it &mut, so it can't grow under a path borrowed from it.
pub struct Paths<'t> {
    trans: &'t BtreeTrans<'t>,
    /// trans->paths, held for the borrow: growing it, the one thing that moves
    /// it, takes the borrow &mut, as does lending it to code that may grow it
    table: *mut [BtreePath],
}

impl Paths<'_> {
    fn table_of(trans: &BtreeTrans<'_>) -> *mut [BtreePath] {
        ptr::slice_from_raw_parts_mut(trans.paths.get(), trans.nr_paths.get() as usize)
    }
}

impl BtreeTrans<'_> {
    /// The path table, for a Rust entry into the btree code.
    #[inline]
    pub(crate) fn paths(&self) -> Paths<'_> {
        if self.paths_borrowed() {
            self.paths_borrowed_twice();
        }
        self.set_paths_borrowed(true);
        Paths { trans: self, table: Paths::table_of(self) }
    }

    #[cold]
    #[inline(never)]
    fn paths_borrowed_twice(&self) -> ! {
        panic!("{}: the path table borrowed twice - the btree code reentered", self.fn_name())
    }
}

impl Paths<'_> {
    /// Write over the intent path @idx holds at @level, which nodes_locked
    /// already says is write - marked before the wait, for the cycle detector
    /// to see - waited for with @wait, the transaction's own read holds on the
    /// node set aside meanwhile. On failure, six's error: the lock's back to
    /// intent, and the caller marks the level so, after the wait.
    pub(crate) fn lock_write_marked(&self, idx: PathIdx, level: Level, wait: &TransWaiter<'_>, may_not_fail: bool,
                                    should_sleep_fn: impl FnMut() -> Result<(), BchError>, ip: usize)
        -> Result<(), BchError>
    {
        let (node, intent) = self[idx].hold_marked_write(level);
        let readers = self.trans.node_lock_counts(self, None, NonNull::from(node), level)[SixLockType::SIX_LOCK_read] as i32;

        match unsafe { node.common().lock.write_waiting_over(ManuallyDrop::into_inner(intent), readers, wait,
                                                             may_not_fail, should_sleep_fn, ip) } {
            Ok(write) => {
                write.into_raw();
                Ok(())
            }
            Err((intent, e)) => {
                intent.into_raw();
                Err(e)
            }
        }
    }
}

impl Paths<'_> {
    /// @f, a call out that may enter the btree code again - the btree's public
    /// side, as a walk's body - with this borrow idle across it.
    pub(crate) fn lend<R>(&mut self, f: impl FnOnce() -> R) -> R {
        self.trans.set_paths_borrowed(false);
        let ret = f();
        assert!(!self.trans.paths_borrowed(), "{}: the path table still borrowed after a call out",
                self.trans.fn_name());
        self.trans.set_paths_borrowed(true);
        /* @f may have grown it: */
        self.table = Paths::table_of(self.trans);
        ret
    }
}

impl Drop for Paths<'_> {
    #[inline]
    fn drop(&mut self) {
        self.trans.set_paths_borrowed(false);
    }
}

impl Deref for Paths<'_> {
    type Target = [BtreePath];

    #[inline]
    fn deref(&self) -> &[BtreePath] {
        self.arrays().paths
    }
}

impl DerefMut for Paths<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [BtreePath] {
        self.arrays_mut().paths
    }
}

impl Index<PathIdx> for Paths<'_> {
    type Output = BtreePath;

    #[inline(always)]
    fn index(&self, idx: PathIdx) -> &BtreePath {
        let paths = &**self;
        invariant!((idx as usize) < paths.len());
        &paths[idx as usize]
    }
}

impl IndexMut<PathIdx> for Paths<'_> {
    #[inline(always)]
    fn index_mut(&mut self, idx: PathIdx) -> &mut BtreePath {
        let paths = &mut **self;
        invariant!((idx as usize) < paths.len());
        &mut paths[idx as usize]
    }
}

impl Paths<'_> {
    /// Two different paths, the second mutably: for a hold from one's level
    /// to go to the other's.
    pub(crate) fn pair(&mut self, a: PathIdx, b: PathIdx) -> (&BtreePath, &mut BtreePath) {
        assert!(a != b, "a path paired with itself");
        let (a, b) = (a as usize, b as usize);
        invariant!(a < self.len(), b < self.len());
        if a < b {
            let (l, r) = self.split_at_mut(b);
            (&l[a], &mut r[0])
        } else {
            let (l, r) = self.split_at_mut(a);
            (&r[0], &mut l[b])
        }
    }

    /// Path @idx's node at @level, which it holds, and path @linked's iterator
    /// there: @idx's own, if it's @linked.
    pub(crate) fn node_and_iter_mut(&mut self, idx: PathIdx, level: Level, linked: PathIdx)
        -> Option<(LockedNode<'_, BtreeNode>, &mut KeyIter)>
    {
        if linked == idx {
            return self[idx].locked_level_mut(level);
        }
        let (src, dst) = self.pair(idx, linked);
        Some((src.locked_btree_node(level)?, &mut dst.l[level].iter))
    }

    fn check_live(&self, idx: PathIdx) {
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            /*
             * Safe to read: the retired array is RCU-freed, so it's still mapped -
             * that readability is exactly what makes this bug class silent.
             */
            crate::warn_once!(self[idx].l[Level::LEAF].b == btree_path_poison(), no_fs,
                              "{}: btree path {:p} outlived trans->paths ({:p})",
                              self.trans.fn_name(), &self[idx], self.trans.paths.get());
        }
        #[cfg(not(CONFIG_BCACHEFS_DEBUG))]
        let _ = idx;
    }

    /// A ref on path @idx put - an intent ref, with @intent: whether it was
    /// the last.
    pub(crate) fn put_ll(&mut self, idx: PathIdx, intent: bool) -> bool {
        self.check_live(idx);

        let t = self.trans;
        ebug_assert!(idx < t.nr_paths.get());
        ebug_assert!(t.path_allocated(idx));
        invariant!(self[idx].ref_ != 0, self[idx].intent_ref != 0 || !intent);
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        t.fs().event_trace(events::btree_path_put_ll, |out| {
            prt!(out, "{}: path {:3} ref {} btree {} pos {}",
                 t.fn_name(), idx, self[idx].ref_, self[idx].btree_id(), self[idx].pos);
        });

        let path = &mut self[idx];
        path.intent_ref -= u8::from(intent);
        path.ref_ -= 1;
        if path.ref_ != 0 {
            return false;
        }

        crate::warn_once!(path.intent_ref != 0, no_fs,
                          "path {} released with intent_ref {} - lock will never be dropped",
                          idx, path.intent_ref);
        true
    }
}

/// Where a path table's parts are, in bytes from its start, for @nr paths:
/// the allocated bitmap, then the header's nr_paths right before the paths,
/// then sorted and updates. One block, so that what reads another thread's -
/// the cycle detector, btree_trans_to_text() - has all of it from the
/// one pointer it rcu_dereference()s, trans->paths, stepping back from it as
/// C's trans_paths_nr() and trans_paths_allocated() do; and so that one free
/// retires it. A transaction's first table is embedded in it; past that, one
/// is kvzalloc()ed.
struct TableLayout {
    header:  usize,
    paths:   usize,
    sorted:  usize,
    updates: usize,
    size:    usize,
}

impl TableLayout {
    const fn of(nr: usize) -> Self {
        let header  = bits_to_longs(nr) * size_of::<usize>();
        let paths   = header + offset_of!(BtreeTransPaths, paths);
        let sorted  = paths + nr * size_of::<BtreePath>();
        let updates = sorted + (nr + 4) * size_of::<PathIdx>();
        TableLayout { header, paths, sorted, updates, size: updates + nr * size_of::<BtreeInsertEntry>() }
    }
}

/* the embedded table, laid out as any other */
const _: () = {
    let base = offset_of!(BtreeTrans<'static>, _paths_allocated);
    let l = TableLayout::of(BTREE_ITER_INITIAL as usize);
    assert!(offset_of!(BtreeTrans<'static>, trans_paths) - base == l.header &&
            offset_of!(BtreeTrans<'static>, _paths) - base == l.paths &&
            offset_of!(BtreeTrans<'static>, _sorted) - base == l.sorted &&
            offset_of!(BtreeTrans<'static>, _updates) - base == l.updates);
};

/// The header of the table whose paths start at @paths: trans_paths_nr()'s.
pub(crate) fn table_header(paths: *mut BtreePath) -> *mut BtreeTransPaths {
    paths.wrapping_byte_sub(offset_of!(BtreeTransPaths, paths)).cast()
}

/// The rest of the table whose @nr paths start at @paths: its allocated
/// bitmap - trans_paths_allocated()'s, its start - sorted and updates.
pub(crate) fn table_arrays(paths: *mut BtreePath, nr: usize)
    -> (*mut usize, *mut PathIdx, *mut BtreeInsertEntry)
{
    let l = TableLayout::of(nr);
    let start = paths.cast::<u8>().wrapping_sub(l.paths);
    (start.cast(), start.wrapping_add(l.sorted).cast(), start.wrapping_add(l.updates).cast())
}

/// A path table another thread may be using, as it's peeked at: its paths and
/// their allocated bitmap - which, then nr_paths, sit before them.
#[derive(Clone, Copy)]
pub(crate) struct PeekPaths<'a> {
    allocated: &'a AtomicBitmap,
    paths:     &'a [BtreePathPeek],
}

impl<'a> PeekPaths<'a> {
    /// # Safety
    /// @paths is a path table, live till a grace period after it's retired.
    pub(crate) unsafe fn of(paths: *mut BtreePath, _rcu: &'a ReadGuard) -> Self {
        unsafe {
            let nr = (*table_header(paths)).nr_paths;
            let words = table_arrays(paths, nr).0.cast::<AtomicUsize>();
            Self {
                allocated: AtomicBitmap::from_words(core::slice::from_raw_parts(words, bits_to_longs(nr))),
                paths:     core::slice::from_raw_parts(paths.cast::<BtreePathPeek>(), nr),
            }
        }
    }

    /// The first allocated path from @from on, and its index.
    pub(crate) fn next(self, from: usize) -> Option<(usize, &'a BtreePathPeek)> {
        self.allocated.next(from, self.paths.len()).map(|i| (i, &self.paths[i]))
    }

    /// The node at @l, a level of one of these paths: freed only after a
    /// grace period, as the table is.
    pub(crate) fn node(self, l: &'a BtreePathLevelPeek) -> Result<Option<&'a BtreeBkeyCachedCommon>, BchError> {
        l.b.get().get().map(|b| b.map(|b| unsafe { b.as_ref() }))
    }
}

impl BtreeTrans<'_> {
    /// A table of @nr paths the transaction's done with, from its allocated
    /// bitmap: freed once readers are done with it, unless it's the embedded
    /// one.
    fn table_retire(&self, allocated: *mut usize, nr: usize) {
        if allocated != self._paths_allocated.as_ptr().cast() {
            // kfree_rcu_mightsleep() is kvfree_rcu_mightsleep()
            unsafe { kfree_rcu_mightsleep(allocated.cast(), TableLayout::of(nr).size) };
        }
    }
}

impl Paths<'_> {
    /// The table at twice the size, what's in it copied over, and the old one
    /// retired. Nothing borrowed from it outlives that - this takes &mut self
    /// - but a pointer C kept into it can.
    pub(crate) fn grow(&mut self) {
        let t = self.trans;
        let (old_paths, old_nr) = (t.paths.get(), t.nr_paths.get() as usize);
        let nr = old_nr * 2;
        let l = TableLayout::of(nr);
        let paths = kvzalloc_nofail::<[BtreePath]>(l.size).as_ptr().wrapping_add(l.paths).cast::<BtreePath>();
        let (old_allocated, old_sorted, old_updates) = table_arrays(old_paths, old_nr);
        let (allocated, sorted, updates) = table_arrays(paths, nr);

        unsafe {
            ptr::copy_nonoverlapping(old_allocated, allocated, bits_to_longs(old_nr));
            (*table_header(paths)).nr_paths = nr;
            ptr::copy_nonoverlapping(old_paths, paths, old_nr);
            ptr::copy_nonoverlapping(old_sorted, sorted, t.nr_sorted.get() as usize);
            ptr::copy_nonoverlapping(old_updates, updates, old_nr);
        }

        /*
         * Anything still holding a pointer into the old arrays is now stale,
         * and the RCU grace period means it stays readable for a while yet -
         * so a stale access reads a correct-looking copy and silently diverges
         * instead of faulting. That's the whole reason this bug class has been
         * so quiet: neither KASAN nor valgrind sees anything, because nothing
         * is freed at the point of the bad access.
         *
         * Poison the node pointers so a stale path is instead obviously wrong
         * the moment it's used. IS_ERR() paths already exist all over the
         * iterator code, so this lands as no_btree_node rather than as a wild
         * pointer, and the specific errcode names what happened.
         *
         * Note the first realloc retires trans->_paths, which is embedded in
         * the trans and never freed - so that poison has to be cleared when a
         * trans is initialized, or it shows up in the next transaction's live
         * paths. See trans_paths_init().
         */
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            for path in self.iter_mut() {
                for l in levels() {
                    path.set_node(l, btree_path_poison());
                }
            }
        }

        rcu_assign_pointer(&t.paths, paths);
        t.nr_paths.set(nr as PathIdx);
        self.table = Paths::table_of(t);

        t.table_retire(old_allocated, old_nr);
    }
}

// ── Lock order, and the sorted list ─────────────────────────────────────────

impl<T: PathNode> BtreePath<T> {
    pub(crate) fn cmp_to(&self, btree: Btree, cached: bool, pos: Bpos, level: Option<Level>) -> Ordering {
        /*
         * Must match lock ordering as defined by __bch2_btree_node_lock:
         */
        self.btree_id().0.cmp(&btree.0)
            .then(self.cached().cmp(&cached))
            .then(self.pos.cmp(&pos))
            .then(level_into_bits(level).cmp(&level_into_bits(self.level())))
    }

    pub(crate) fn lock_order(&self, r: &BtreePath<T>) -> Ordering {
        self.cmp_to(r.btree_id(), r.cached(), r.pos, r.level())
    }
}

pub(in crate::btree) struct PathsUpdates<'a, 't> {
    pub(in crate::btree) paths:   &'a mut Paths<'t>,
    pub(in crate::btree) updates: &'a mut [BtreeInsertEntry],
}

/// A path table's arrays, where TableLayout has them for as many paths as
/// there are: the sorted list's room, and room for an update per path.
struct Arrays<'a> {
    paths:   &'a [BtreePath],
    sorted:  &'a [PathIdx],
    updates: &'a [BtreeInsertEntry],
}

struct ArraysMut<'a> {
    paths:     &'a mut [BtreePath],
    allocated: &'a mut Bitmap,
    sorted:    &'a mut [PathIdx],
    updates:   &'a mut [BtreeInsertEntry],
}

impl<'t> Paths<'t> {
    /// Paths in the table: grown by doubling, to BTREE_ITER_MAX - so its
    /// layout's arithmetic can't overflow, and needs no checks.
    #[inline]
    fn nr(&self) -> usize {
        let nr = self.table.len();
        invariant!(nr <= BTREE_ITER_MAX as usize);
        nr
    }

    // inlined: out of line, every path access returns all four arrays through a stack slot
    #[inline]
    fn arrays(&self) -> Arrays<'_> {
        let nr = self.nr();
        let (_, sorted, updates) = table_arrays(self.table.cast(), nr);
        unsafe {
            Arrays {
                paths:   &*self.table,
                sorted:  core::slice::from_raw_parts(sorted, nr + 4),
                updates: core::slice::from_raw_parts(updates, nr),
            }
        }
    }

    #[inline]
    fn arrays_mut(&mut self) -> ArraysMut<'_> {
        let nr = self.nr();
        let (allocated, sorted, updates) = table_arrays(self.table.cast(), nr);
        unsafe {
            ArraysMut {
                paths:     &mut *self.table,
                allocated: Bitmap::from_words_mut(core::slice::from_raw_parts_mut(allocated, bits_to_longs(nr))),
                sorted:    core::slice::from_raw_parts_mut(sorted, nr + 4),
                updates:   core::slice::from_raw_parts_mut(updates, nr),
            }
        }
    }

    /// Every allocated path but the sentinel, path 0: fewer than the table's.
    pub(crate) fn sorted(&self) -> &[PathIdx] {
        let nr = self.trans.nr_sorted.get() as usize;
        invariant!(nr < self.nr());
        &self.arrays().sorted[..nr]
    }

    /// Where @idx, a listed path, is in sorted().
    fn sorted_idx(&self, idx: PathIdx) -> usize {
        let i = self[idx].sorted_idx as usize;
        invariant!(i < self.sorted().len());
        i
    }

    /// All of the array: longer than the list, for list_add() to insert into.
    fn sorted_buf(&mut self) -> &mut [PathIdx] {
        self.arrays_mut().sorted
    }

    /// The key updates queued: trans_for_each_update(). They're in the
    /// table's allocation, after the paths - growing moves them, and the
    /// transaction beginning drops them, both with the table borrowed mutably.
    pub(crate) fn updates(&self) -> &[BtreeInsertEntry] {
        &self.arrays().updates[..self.nr_updates()]
    }

    /// Updates queued: one per path at most, insert_update() checks.
    fn nr_updates(&self) -> usize {
        let nr = self.trans.nr_updates.get() as usize;
        invariant!(nr <= self.nr());
        nr
    }

    /// updates(), each with its key: in the transaction's memory while it's
    /// queued.
    pub(crate) fn update_keys(&self) -> impl Iterator<Item = (&BtreeInsertEntry, &BkeyI)> {
        self.updates().iter().map(|i| (i, i.key()))
    }

    pub(crate) fn update_mut(&mut self, i: usize) -> &mut BtreeInsertEntry {
        let nr = self.nr_updates();
        &mut self.arrays_mut().updates[..nr][i]
    }

    /// @n queued at @i, the updates from @i on moved up one: there's room for
    /// one per path.
    pub(crate) fn insert_update(&mut self, i: usize, n: BtreeInsertEntry) -> &mut BtreeInsertEntry {
        let t = self.trans;
        let nr = t.nr_updates.get() as usize;
        assert!(i <= nr, "queueing update {i} of {nr}");
        assert!(nr < t.nr_paths.get() as usize, "{nr} updates queued, and {} paths", t.nr_paths.get());
        let updates = self.arrays_mut().updates;
        updates.copy_within(i..nr, i + 1);
        updates[i] = n;
        t.nr_updates.set(t.nr_updates.get() + 1);
        self.update_mut(i)
    }

    pub(in crate::btree) fn paths_and_updates(&mut self) -> PathsUpdates<'_, 't> {
        let nr = self.nr_updates();
        let updates = self.arrays_mut().updates;
        let updates: *mut [BtreeInsertEntry] = &mut updates[..nr];
        PathsUpdates { paths: self, updates: unsafe { &mut *updates } }
    }

    fn set_allocated(&mut self, idx: PathIdx, allocated: bool) {
        invariant!((idx as usize) < self.nr());
        self.arrays_mut().allocated.assign_published(idx as usize, allocated);
    }

    fn sorted_renumber(&mut self, from: usize) {
        for i in from..self.sorted().len() {
            let idx = self.sorted()[i];
            self[idx].sorted_idx = i as PathIdx;
        }
    }

    fn list_remove(&mut self, idx: PathIdx) {
        let (i, nr) = (self.sorted_idx(idx), self.sorted().len());

        self.sorted_buf().copy_within(i + 1..nr, i);
        self.trans.nr_sorted.set(nr as PathIdx - 1);
        self.sorted_renumber(i);
    }

    fn list_add(&mut self, pos: PathIdx, idx: PathIdx) {
        let nr = self.sorted().len();
        let i = if pos != 0 { self.sorted_idx(pos) + 1 } else { nr };

        let sorted = self.sorted_buf();
        sorted.copy_within(i..nr, i + 1);
        sorted[i] = idx;
        self.trans.nr_sorted.set(nr as PathIdx + 1);
        self.sorted_renumber(i);

        self.verify_sorted_refs();
    }

    fn prev_sorted(&self, idx: PathIdx) -> Option<PathIdx> {
        let i = self.sorted_idx(idx);
        (i != 0).then(|| self.sorted()[i - 1])
    }

    fn next_sorted(&self, idx: PathIdx) -> Option<PathIdx> {
        self.sorted().get(self.sorted_idx(idx) + 1).copied()
    }

    pub(crate) fn sort(&mut self) {
        if cfg!(CONFIG_BCACHEFS_DEBUG) || !self.trans.paths_sorted() {
            self.sort_now();
        }
    }

    fn sort_now(&mut self) {
        self.verify_sorted_refs();

        if !self.trans.paths_sorted() {
            /*
             * Cocktail shaker sort: this is efficient because iterators will be
             * mostly sorted.
             */
            let (mut l, mut r) = (0, self.sorted().len());
            loop {
                let mut swapped = false;
                for i in l..r.saturating_sub(1) {
                    swapped |= self.sort_swap(i);
                }
                r = r.saturating_sub(1);
                if !swapped {
                    break;
                }

                swapped = false;
                for i in (l..r.saturating_sub(1)).rev() {
                    swapped |= self.sort_swap(i);
                }
                l += 1;
                if !swapped {
                    break;
                }
            }

            self.trans.set_paths_sorted(true);
        }

        self.verify_sorted();
    }

    /// Entries @i and @i + 1 swapped if they're out of order: whether they were.
    fn sort_swap(&mut self, i: usize) -> bool {
        invariant!(i < self.sorted().len(), i + 1 < self.sorted().len());
        let (a, b) = (self.sorted()[i], self.sorted()[i + 1]);
        let out_of_order = self[a].lock_order(&self[b]).is_gt();
        if out_of_order {
            self.sorted_buf().swap(i, i + 1);
            self[b].sorted_idx = i as PathIdx;
            self[a].sorted_idx = i as PathIdx + 1;
        }
        out_of_order
    }

    fn verify_sorted_refs(&self) {
        if !cfg!(CONFIG_BCACHEFS_DEBUG) {
            return;
        }

        let t = self.trans;
        assert!(self.sorted().len() == t.nr_paths_allocated() - 1);

        for i in t.path_idxs() {
            assert!((self[i].sorted_idx as usize) < self.sorted().len());
            assert!(self.sorted()[self[i].sorted_idx as usize] == i);
        }

        for (i, &idx) in self.sorted().iter().enumerate() {
            assert!(t.path_allocated(idx));
            assert!(self[idx].sorted_idx as usize == i);
        }
    }

    fn verify_sorted(&self) {
        if !(cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_iterators()) {
            return;
        }

        if self.sorted().windows(2).any(|w| self[w[0]].lock_order(&self[w[1]]).is_gt()) {
            self.trans.dump_paths_updates_as_is(self);
            panic!("trans paths out of order!");
        }
    }

    pub(crate) fn get_ll(&mut self, idx: PathIdx, intent: bool) {
        self.check_live(idx);

        let t = self.trans;
        ebug_assert!(idx < t.nr_paths.get());
        ebug_assert!(t.path_allocated(idx));
        if self[idx].ref_ == u8::MAX {
            t.dump_paths_updates(self);
            panic!("path {idx} refcount overflow");
        }

        let path = &mut self[idx];
        path.ref_ += 1;
        path.intent_ref += u8::from(intent);
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        t.fs().event_trace(events::btree_path_get_ll, |out| {
            prt!(out, "{}: path {:3} ref {} btree {} pos {}",
                 t.fn_name(), idx, self[idx].ref_, self[idx].btree_id(), self[idx].pos);
        });
    }

    fn copy(&mut self, dst: PathIdx, src: PathIdx) {
        let (src, dst) = self.pair(src, dst);
        let w = dst.writer_mut();
        w.pos.set(src.pos);
        w.bits.set(src.bits);
        w.nodes_locked.set(src.nodes_locked);

        /* do not use memcpy for path->l; we cannot have torn writes to path->l[0].b,
         * and we're guaranteed them since the memcpy starts misaligned */

        for l in levels() {
            dst.copy_level(l, src.l[l]);
        }

        for l in levels() {
            if let Some((_, hold)) = src.hold(l) {
                hold.increment(hold.ty()).into_raw();
            }
        }
    }
}

// ── Getting and putting ─────────────────────────────────────────────────────

impl BtreeTrans<'_> {
    pub(crate) fn path_free(&self, paths: &mut Paths<'_>, idx: PathIdx) {
        self.path_unlock(paths, idx);
        paths.list_remove(idx);
        paths.set_allocated(idx, false);
    }

    pub(crate) fn path_put(&self, paths: &mut Paths<'_>, idx: PathIdx, intent: bool) {
        if !paths.put_ll(idx, intent) {
            return;
        }

        let (preserve, should_be_locked) = (paths[idx].preserve(), paths[idx].should_be_locked());
        let mut dup = None;

        if preserve || should_be_locked {
            let is_dup = |paths: &Paths<'_>, d: PathIdx| {
                let (path, d) = (&paths[idx], &paths[d]);
                if preserve {
                    d.lock_order(path).is_eq()
                } else {
                    d.level() == path.level() && d.node(d.level()) == path.node(path.level())
                }
            };

            dup = paths.prev_sorted(idx).filter(|&d| is_dup(paths, d))
                .or_else(|| paths.next_sorted(idx).filter(|&d| is_dup(paths, d)));
            let Some(d) = dup else { return };

            /*
             * If we need this path locked, the duplicate also has te be locked
             * before we free this one:
             */
            if should_be_locked && !paths[d].should_be_locked() && self.restarted().is_none() {
                let relocked = if self.locked() {
                    self.path_relock_norestart(paths, d)
                } else {
                    paths[d].can_relock()
                };
                if !relocked {
                    return;
                }

                paths[d].set_should_be_locked(true);
            }

            ebug_assert!(!(should_be_locked && self.restarted().is_none() && self.locked() &&
                           !paths[d].locked(paths[d].level())));

            paths[idx].set_should_be_locked(false);
            let preserve = paths[d].preserve() | preserve;
            paths[d].set_preserve(preserve);
        }

        self.fs().event_trace(events::btree_path_free, |out| {
            prt!(out, "{}: dup {}\n", self.fn_name(), dup.unwrap_or(0));
            self.path_to_text_short(out, paths, idx);
        });
        self.path_free(paths, idx);
    }

    fn path_alloc(&self, paths: &mut Paths<'_>, pos: PathIdx) -> PathIdx {
        let (allocated, nr) = self.paths_allocated();
        let Some(idx) = allocated.next_zero(0, nr).map(|i| i as PathIdx).or_else(|| self.paths_realloc(paths)) else {
            return 0;
        };

        /*
         * Do this before marking the new path as allocated, since it won't be
         * initialized yet:
         */
        if idx > self.nr_paths_max.get() {
            self.update_max_paths(paths);
        }

        paths.set_allocated(idx, true);
        self.path_init(paths, pos, idx);
        idx
    }

    /// The table grown, for its first new path: None at BTREE_ITER_MAX.
    #[inline(never)]
    fn paths_realloc(&self, paths: &mut Paths<'_>) -> Option<PathIdx> {
        if self.nr_paths.get() as u32 == BTREE_ITER_MAX {
            self.path_overflow(paths);
            return None;
        }

        let idx = self.nr_paths.get();
        paths.grow();
        Some(idx)
    }

    fn path_init(&self, paths: &mut Paths<'_>, pos: PathIdx, idx: PathIdx) {
        let path = &mut paths[idx];
        path.ref_         = 0;
        path.intent_ref   = 0;
        path.writer_mut().nodes_locked.set(0);

        paths.list_add(pos, idx);
        self.set_paths_sorted(false);
    }

    #[cold]
    #[inline(never)]
    fn path_overflow(&self, paths: &mut Paths<'_>) {
        self.dump_paths_updates(paths);
        self.fs().log().err(crate::message!("trans path overflow"));
    }

    fn path_clone(&self, paths: &mut Paths<'_>, src: PathIdx, intent: bool, ip: usize) -> PathIdx {
        let new = self.path_alloc(paths, src);
        paths.copy(new, src);
        paths.get_ll(new, intent);
        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        {
            paths[new].ip_allocated = ip;
        }
        #[cfg(not(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG)))]
        let _ = ip;
        new
    }

    pub(crate) fn path_make_mut(&self, paths: &mut Paths<'_>, idx: PathIdx, intent: bool, ip: usize) -> PathIdx {
        let idx = if paths[idx].ref_ > 1 || paths[idx].preserve() {
            self.path_make_mut_clone(paths, idx, intent, ip)
        } else {
            idx
        };
        paths[idx].set_should_be_locked(false);
        idx
    }

    pub(crate) fn path_make_mut_clone(&self, paths: &mut Paths<'_>, old: PathIdx, intent: bool, ip: usize)
        -> PathIdx
    {
        paths.put_ll(old, intent);
        let new = self.path_clone(paths, old, intent, ip);

        self.fs().event_trace(events::btree_path_clone, |out| {
            prt!(out, "{}: old {}\n", self.fn_name(), old);
            self.path_to_text_short(out, paths, new);
        });

        paths[new].set_preserve(false);
        new
    }

    #[inline]
    pub(crate) fn path_set_pos(&self, paths: &mut Paths<'_>, idx: PathIdx, new_pos: Bpos, intent: bool,
                               ip: usize) -> PathIdx {
        if new_pos == paths[idx].pos {
            idx
        } else {
            self.__path_set_pos(paths, idx, new_pos, intent, ip)
        }
    }

    #[inline(never)]
    fn __path_set_pos(&self, paths: &mut Paths<'_>, idx: PathIdx, new_pos: Bpos, intent: bool,
                      ip: usize) -> PathIdx {
        if !<events::btree_path_set_pos as TraceEvent>::trace_enabled() {
            return self.path_set_pos_notrace(paths, idx, new_pos, intent, ip);
        }

        let mut out = Printbuf::new();
        out.indent_add_nextline(2);
        prt!(&mut out, "{} caller: ", self.fn_name());
        prt_symbol(&mut out, ip);
        prt!(&mut out, "\n\n");
        self.path_to_text(&mut out, paths, idx);

        let idx = self.path_set_pos_notrace(paths, idx, new_pos, intent, ip);

        prt!(&mut out, "\n");
        self.path_to_text(&mut out, paths, idx);
        prt!(&mut out, "\n");

        <events::btree_path_set_pos as TraceEvent>::trace(self.fs(), &out);
        idx
    }

    fn path_set_pos_notrace(&self, paths: &mut Paths<'_>, idx: PathIdx, new_pos: Bpos, intent: bool,
                            ip: usize) -> PathIdx {
        let cmp = new_pos.cmp(&paths[idx].pos);

        self.verify_not_unlocked_or_in_restart();
        ebug_assert!(paths[idx].ref_ != 0);

        let idx = self.path_make_mut(paths, idx, intent, ip);

        paths[idx].pos.assign_fieldwise_fixme_rustc(&new_pos);
        self.set_paths_sorted(false);

        if paths[idx].cached() {
            self.node_unlock(paths, idx, Level::LEAF);
            paths[idx].set_node(Level::LEAF, NodePtr::err(Errcode::no_btree_node_up.into()));
        } else {
            let level = self.path_up_until_good_node(paths, idx, cmp);

            if let Some(l) = level && !paths[idx].node(l).is_null() {
                ebug_assert!(paths[idx].locked(l));

                let (b, iter) = paths[idx].locked_level_mut(l).expect("a good node is locked");
                let keys = b.keys(b.contents());

                /*
                 * We might have to skip over many keys, or just a few: try
                 * advancing the node iterator, and if we have to skip over too
                 * many keys just reinit it (or if we're rewinding, since that
                 * is expensive).
                 */
                if cmp.is_lt() || !advance_to_pos(iter, &keys, &new_pos, 8) {
                    iter.init(self.fs(), &keys, &new_pos);
                }

                /*
                 * Iterators to interior nodes should always be pointed at the first non
                 * whiteout:
                 */
                if l != Level::LEAF {
                    iter.peek(&keys);
                }
            }

            if level != paths[idx].level() {
                self.path_unlock(paths, idx);
            }
        }

        self.path_verify(paths, idx);
        idx
    }

    pub(crate) fn path_get(&self, paths: &mut Paths<'_>, btree: Btree, pos: Bpos, mut locks_want: u32,
                           level: Option<Level>, flags: BtreeIterFlags, ip: usize) -> PathIdx {
        let cached = flags.contains(BtreeIterFlags::CACHED);
        let intent = flags.contains(BtreeIterFlags::INTENT);

        self.verify_not_unlocked_or_in_restart();
        self.verify_locks(paths);

        paths.sort();

        if intent {
            locks_want = locks_want.max(u32::from(level_into_bits(level)) + 1);
        }
        locks_want = locks_want.min(BTREE_MAX_DEPTH);

        let path_pos = paths.sorted().iter().copied()
            .take_while(|&idx| !paths[idx].cmp_to(btree, cached, pos, level).is_gt())
            .last().unwrap_or(0);

        let reuse = path_pos != 0 && {
            let path = &paths[path_pos];
            path.cached() == cached && path.btree_id() == btree && path.level() == level
        } && (locks_want <= paths[path_pos].locks_want() as u32 ||
              self.path_upgrade_norestart(paths, path_pos, locks_want as usize));

        let idx = if reuse {
            self.fs().event_trace(events::btree_path_get, |out| {
                prt!(out, "{}\n", self.fn_name());
                self.path_to_text_short(out, paths, path_pos);
                prt!(out, "new pos: {}", pos);
            });

            paths.get_ll(path_pos, intent);
            self.path_set_pos(paths, path_pos, pos, intent, ip)
        } else {
            let idx = self.path_alloc(paths, path_pos);
            paths.get_ll(idx, intent);

            let path = &mut paths[idx];
            let bits = path.bits.with_btree_id(btree).with_cached(cached).with_should_be_locked(false)
                .with_level(level).with_locks_want(locks_want as u8);
            let w = path.writer_mut();
            w.pos.set(pos);
            w.bits.set(bits);
            w.nodes_locked.set(0);
            for l in levels() {
                path.set_node(l, NodePtr::err(Errcode::no_btree_node_init.into()));
            }
            #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
            {
                path.ip_allocated = ip;
            }
            self.set_paths_sorted(false);

            self.fs().event_trace(events::btree_path_alloc, |out| {
                prt!(out, "{}\n", self.fn_name());
                self.path_to_text_short(out, paths, idx);
            });
            idx
        };

        if !flags.contains(BtreeIterFlags::NOPRESERVE) {
            paths[idx].set_preserve(true);
        }

        /*
         * If the path has locks_want greater than requested, we don't downgrade
         * it here - on transaction restart because btree node split needs to
         * upgrade locks, we might be putting/getting the iterator again.
         * Downgrading iterators only happens via bch2_trans_downgrade(), after
         * a successful transaction commit.
         */

        idx
    }

    pub(crate) fn path_get_unlocked_mut(&self, paths: &mut Paths<'_>, btree: Btree, level: Level, pos: Bpos,
                                        cached: bool, ip: usize) -> PathIdx {
        let flags = BtreeIterFlags::NOPRESERVE | BtreeIterFlags::INTENT |
            if cached { BtreeIterFlags::CACHED } else { BtreeIterFlags::empty() };
        let idx = self.path_get(paths, btree, pos, u32::from(level) + 1, Some(level), flags, ip);
        let idx = self.path_make_mut(paths, idx, true, ip);

        self.path_downgrade(paths, idx);
        self.path_unlock(paths, idx);
        idx
    }
}

impl BtreePath {
    fn can_relock(&self) -> bool {
        let mut l = self.level();

        while let Some(level) = l && !self.node(level).is_null() {
            if !self.is_btree_node(level) {
                return false;
            }

            if !self.lock_seq_matches(level) {
                return false;
            }

            l = level.parent().filter(|l| l.get() < self.locks_want());
        }

        true
    }

    /// The level's node, if it's a btree node the path holds locked.
    #[inline(always)]
    pub(crate) fn locked_btree_node(&self, level: impl Into<Option<Level>>) -> Option<LockedNode<'_, BtreeNode>> {
        self.downcast::<BtreeNode>()?.locked_node(level.into()?)
    }

    /// locked_btree_node()'s node, for as long as its filesystem: a path's
    /// nodes are the cache's, which it never frees while it runs.
    pub(crate) fn cached_btree_node<'f>(&self, fs: &'f Fs, level: Level) -> Option<&'f BtreeNode> {
        Some(BtreeNodeRef::from(self.locked_btree_node(level)?).node(fs))
    }

    /// Its key cache entry, if it's a cached path holding it locked.
    #[inline(always)]
    pub(crate) fn locked_key_cached(&self) -> Option<LockedNode<'_, BkeyCached>> {
        self.downcast::<BkeyCached>()?.locked_node(Level::LEAF)
    }

    /// The level's node, to write: a btree node the path holds write locked.
    #[inline(always)]
    pub(crate) fn locked_btree_node_mut(&mut self, level: Level) -> Option<LockedNode<'_, BtreeNode, Write>> {
        self.locked_node_mut(level)
    }

    /// Its key cache entry, to write: locked_btree_node_mut()'s, of a cached
    /// path.
    #[inline(always)]
    pub(crate) fn locked_key_cached_mut(&mut self) -> Option<LockedNode<'_, BkeyCached, Write>> {
        self.locked_node_mut(Level::LEAF)
    }

    /// The level, held for intent, write locked too if no one holds it for
    /// read: whether it was. It's marked write locked first - the cycle
    /// detector has to see that before the lock's taken - and left so if the
    /// lock wasn't had: node_lock_write_at()'s, which waits for it.
    #[inline(always)]
    pub(crate) fn try_lock_write(&mut self, level: Level, ip: usize) -> bool {
        assert!(self.locked(level), "write locking a node the path doesn't hold");
        ebug_assert!(self.intent_locked(level));
        self.mark_locked_noreset(level, BTREE_NODE_WRITE_LOCKED);

        let (node, _) = self.hold_marked_write(level);
        ebug_assert!(self.l[level].lock_seq == node.common().lock.six().seq.get());

        six_trylock_ip(node.common().lock.six(), SixLockType::SIX_LOCK_write, ip)
    }

    /// try_lock_write()'s mark undone, the write lock not had: held for
    /// intent, as it was.
    pub(crate) fn unmark_write(&mut self, level: Level) {
        assert!(self.write_locked(level), "unmarking a level not marked write");
        self.mark_locked_noreset(level, BTREE_NODE_INTENT_LOCKED);
    }

    /// The level, held for intent, write locked too if that's had without
    /// waiting: its node's Write view. Marked write locked after - nothing
    /// waits on it, for the cycle detector to see.
    pub(crate) fn trylock_write<T: PathNode>(&mut self, level: Level, ip: usize) -> Option<LockedNode<'_, T, Write>> {
        assert!(self.locked_type(level) == BTREE_NODE_INTENT_LOCKED,
                "write locking a node the path doesn't hold for intent only");
        let node = self.downcast::<T>().expect("write locking a node as another type").locked_node(level)?.node();
        if !six_trylock_ip(node.common().lock.six(), SixLockType::SIX_LOCK_write, ip) {
            return None;
        }

        self.mark_locked_noreset(level, BTREE_NODE_WRITE_LOCKED);
        self.locked_node_mut(level)
    }

    #[inline(always)]
    fn locked_node_mut<T: PathNode>(&mut self, level: Level) -> Option<LockedNode<'_, T, Write>> {
        let node = self.downcast::<T>()?.locked_node(level)?.node();
        (self.locked_type(level) == BTREE_NODE_WRITE_LOCKED).then(|| LockedNode { node, _mode: PhantomData })
    }

    /// The level's locked node, and its iterator to move: the node isn't the
    /// path's memory, and with only the iterator borrowed it stays locked.
    #[inline(always)]
    pub(crate) fn locked_level_mut(&mut self, level: Level) -> Option<(LockedNode<'_, BtreeNode>, &mut KeyIter)> {
        self.locked_level_as(level)
    }

    /// locked_level_mut(), of a node the path holds write locked: its Write
    /// view.
    #[inline(always)]
    pub(crate) fn locked_level_write(&mut self, level: Level)
        -> Option<(LockedNode<'_, BtreeNode, Write>, &mut KeyIter)>
    {
        self.locked_level_as(level)
    }

    #[inline(always)]
    fn locked_level_as<M: NodeMode>(&mut self, level: Level) -> Option<(LockedNode<'_, BtreeNode, M>, &mut KeyIter)> {
        if !M::held_by(self.locked_type(level)) {
            return None;
        }
        let b = ptr::from_ref(self.locked_btree_node(level)?.node());
        Some((LockedNode { node: unsafe { &*b }, _mode: PhantomData }, &mut self.l[level].iter))
    }

    pub(crate) fn peek_slot(&self, u: &mut Bkey) -> Option<KeyVal> {
        let level = self.level()?;

        if self.l[level].b.is_null() {
            return None;
        }

        ebug_assert!(self.locked(level));

        if !self.cached() {
            let b = self.locked_btree_node(level).expect("a path's slot is in its locked node");
            let keys = b.keys(b.contents());

            if let Some(k) = self.l[level].iter.peek_all() {
                let k = keys.disassemble(k, u);
                let (ty, p) = (k.k.key_type(), k.k.p);

                ebug_assert!(!(ty == BkeyType::deleted && p == self.pos));

                if p == self.pos {
                    return Some(KeyVal(k.val_ptr()));
                }
            }

            *u = Bkey::new();
            u.p = self.pos;
            Some(KeyVal::HOLE)
        } else {
            let ck = self.downcast::<BkeyCached>()?.locked_node(Level::LEAF)?;

            ebug_assert!({ let key = ck.key.get(); Btree(key.btree_id) == self.btree_id() && key.pos == self.pos });

            let k = ck.contents().key();
            *u = k.k;
            Some(KeyVal((&raw const k.v).cast()))
        }
    }

    #[inline(always)]
    pub(crate) fn pos_in_node(&self, b: LockedNode<'_, BtreeNode>) -> bool {
        u32::from(b.c.btree_id.get()) == self.btree_id().0 && !self.pos_before_node(b) && !self.pos_after_node(b)
    }

    #[inline(always)]
    pub(crate) fn pos_before_node(&self, b: LockedNode<'_, BtreeNode>) -> bool {
        self.pos < b.contents().data().min_key
    }

    #[inline(always)]
    pub(crate) fn pos_after_node(&self, b: LockedNode<'_, BtreeNode>) -> bool {
        self.pos > b.key().k.p
    }
}

// ── To text ─────────────────────────────────────────────────────────────────

fn btree_node_locked_str(t: BtreeNodeLockedType) -> &'static str {
    match t {
        BTREE_NODE_UNLOCKED      => "unlocked",
        BTREE_NODE_READ_LOCKED   => "read",
        BTREE_NODE_INTENT_LOCKED => "intent",
        BTREE_NODE_WRITE_LOCKED  => "write",
    }
}

impl BtreePath {
    pub(crate) fn to_text_short(&self, out: &mut Printbuf, idx: PathIdx) {
        prt!(out, "path: idx {:3} ref {}:{} {} {} {} ", idx, self.ref_, self.intent_ref,
             if self.preserve() { 'P' } else { ' ' },
             if self.should_be_locked() { 'S' } else { ' ' },
             if self.cached() { 'C' } else { 'B' });
        btree_id_level_to_text(out, self.btree_id(), level_into_bits(self.level()).into());
        prt!(out, " pos {}", self.pos);

        if let Some(b) = self.locked_btree_node(self.level()) {
            prt!(out, " {}-{}", b.contents().data().min_key, b.key().k.p);
        }

        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        {
            prt!(out, " ");
            prt_symbol(out, self.ip_allocated);
        }
    }

    pub(crate) fn to_text(&self, out: &mut Printbuf, idx: PathIdx) {
        self.to_text_short(out, idx);
        prt!(out, "\n\nlocks_want {}\n", self.locks_want());

        let out = &mut *out.indent(2);
        for l in levels() {
            prt!(out, "l={} locks {} seq {} node ", l, btree_node_locked_str(self.locked_type(l)), self.l[l].lock_seq);
            match self.l[l].b.get() {
                Err(e)  => prt!(out, "{}", e),
                Ok(b)   => prt!(out, "{:p}", b.map_or(ptr::null_mut(), NonNull::as_ptr)),
            }
            prt!(out, "\n");
        }
    }
}

impl BtreeTrans<'_> {
    pub(crate) fn path_to_text_short(&self, out: &mut Printbuf, paths: &Paths<'_>, idx: PathIdx) {
        paths[idx].to_text_short(out, idx)
    }

    pub(crate) fn path_to_text(&self, out: &mut Printbuf, paths: &Paths<'_>, idx: PathIdx) {
        paths[idx].to_text(out, idx)
    }

    fn paths_to_text_as_is(&self, out: &mut Printbuf, paths: &Paths<'_>) {
        for &idx in paths.sorted() {
            paths[idx].to_text_short(out, idx);
            prt!(out, "\n");
        }
    }

    pub(crate) fn paths_to_text(&self, out: &mut Printbuf, paths: &mut Paths<'_>) {
        paths.sort();
        self.paths_to_text_as_is(out, paths);
    }

    fn dump_paths_updates_as_is(&self, paths: &Paths<'_>) {
        let mut msg = self.fs().log().msg();
        self.paths_to_text_as_is(&mut msg, paths);
        self.updates_to_text(&mut msg);
    }

    pub(crate) fn dump_paths_updates(&self, paths: &mut Paths<'_>) {
        paths.sort();
        self.dump_paths_updates_as_is(paths);
    }

    #[cold]
    #[inline(never)]
    fn update_max_paths(&self, paths: &mut Paths<'_>) {
        let s = &self.fs().btree.trans.stats[self.fn_idx.get() as usize];
        let nr = self.nr_paths_allocated();
        let mut buf = Printbuf::new();

        self.paths_to_text(&mut buf, paths);

        if !buf.allocation_failure() {
            let mut locked = s.lock.lock();
            if nr as u32 > s.lock.nr_max_paths.get() {
                locked.published().nr_max_paths.set(nr as u32);
                core::mem::swap(&mut locked.max_paths_text, &mut buf);
            }
        }

        self.nr_paths_max.set(nr as PathIdx);
    }
}

// ── Debug ───────────────────────────────────────────────────────────────────

impl BtreeTrans<'_> {
    pub(crate) fn verify_iterators(&self) -> bool {
        cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_iterators()
    }

    pub(crate) fn path_verify(&self, paths: &mut Paths<'_>, idx: PathIdx) {
        if self.verify_iterators() {
            self.path_verify_now(paths, idx);
        }
    }

    pub(crate) fn verify_paths(&self, paths: &mut Paths<'_>) {
        if self.verify_iterators() {
            self.verify_paths_now(paths);
        }
    }

    fn verify_paths_now(&self, paths: &mut Paths<'_>) {
        for idx in self.path_idxs() {
            self.path_verify_now(paths, idx);
        }
    }

    pub(crate) fn path_verify_level(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level) {
        if self.verify_iterators() {
            self.path_verify_level_now(paths, idx, level);
        }
    }

    pub(crate) fn path_verify_now(&self, paths: &mut Paths<'_>, idx: PathIdx) {
        let nr = if !paths[idx].cached() { BTREE_MAX_DEPTH as usize } else { 1 };

        for l in levels().take(nr) {
            let path = &paths[idx];
            assert!(!(path.level().is_none_or(|p| l < p) && path.l[l].b.get().is_ok()));

            if path.l[l].b.is_null() {
                assert!(!(!path.cached() &&
                          self.fs().btree_id_root(path.btree_id().0).is_some_and(|r| r.c.level() > l)));
                break;
            }

            self.path_verify_level_now(paths, idx, l);
        }

        self.verify_path_locks(paths, idx);
    }

    fn path_verify_cached(&self, paths: &mut Paths<'_>, idx: PathIdx) {
        let locked = paths[idx].locked(Level::LEAF);

        if !self.node_relock(paths, idx, Level::LEAF) {
            return;
        }

        let path = &paths[idx];
        let key = path.locked_key_cached().expect("a relocked key cache path's entry").key.get();
        assert!(Btree(key.btree_id) == path.btree_id() && key.pos == path.pos);

        if !locked {
            self.node_unlock(paths, idx, Level::LEAF);
        }
    }

    fn path_verify_level_now(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level) {
        let locked = paths[idx].locked(level);

        if paths[idx].cached() {
            if level == Level::LEAF {
                self.path_verify_cached(paths, idx);
            }
            return;
        }

        if paths[idx].node(level).is_null() {
            return;
        }

        if !self.node_relock_notrace(paths, idx, level) {
            return;
        }

        let path = &paths[idx];
        let b = path.locked_btree_node(level).expect("a relocked level is locked");

        /* had under READ_ERRORS: nothing read to check against */
        if b.flags.read_error(Relaxed) {
            if !locked {
                self.node_unlock(paths, idx, level);
            }
            return;
        }

        if !path.pos_in_node(b) {
            let mut buf = Printbuf::new();
            prt!(&mut buf, "level {} path->pos {}\n{}", level, path.pos, b.node().pos_to_text(self.fs()));
            panic!("{}", buf.as_str());
        }

        let keys = b.keys(b.contents());
        let iter = &path.l[level].iter;
        iter.verify(&keys);

        /* For interior nodes, the iterator may have skipped past deleted keys: */
        let mut tmp = *iter;
        let p = if level != Level::LEAF { tmp.prev(&keys) } else { tmp.prev_all(&keys) };
        let mut tmp = *iter;
        let k = if level != Level::LEAF { tmp.peek(&keys) } else { tmp.peek_all() };

        if !(path.level().is_some_and(|p| level > p) && self.journal_replay_not_finished()) {
            /*
             * We can't run these checks for interior nodes when we're still
             * using the journal overlay because there might be a key in
             * the interior node that points midway through the current leaf
             * node - which is deleted in the journal overlay, but set_pos()
             * will skip past it and cause the interior node iterators to be
             * inconsistent in a way that doesn't matter and it can't check
             * for.
             */

            if p.is_some_and(|p| keys.bkey_iter_pos_cmp(p, &path.pos).is_ge()) {
                path_verify_level_err(path, level, &keys, p, k, "before");
            }

            if k.is_some_and(|k| keys.bkey_iter_pos_cmp(k, &path.pos).is_lt()) {
                path_verify_level_err(path, level, &keys, p, k, "after");
            }
        }

        if !locked {
            self.node_unlock(paths, idx, level);
        }
    }

    pub(crate) fn assert_pos_locked_now(&self, paths: &mut Paths<'_>, btree: Btree, pos: Bpos) {
        self.verify_not_unlocked_or_in_restart();

        paths.sort();

        for &idx in paths.sorted() {
            let path = &paths[idx];
            if path.btree_id() != btree || !path.locked(Level::LEAF) || !path.should_be_locked() {
                continue;
            }

            if let Some(b) = path.locked_btree_node(Level::LEAF) {
                if bkey_ge(pos, b.contents().data().min_key) && bkey_le(pos, b.key().k.p) {
                    return;
                }
            } else if bkey_eq(pos, path.pos) {
                return;
            }
        }

        self.dump_paths_updates(paths);
        panic!("not locked: {} {}", btree, pos);
    }
}

#[cold]
fn path_verify_level_err(path: &BtreePath, level: Level, keys: &Keys<'_>, p: Option<u16>, k: Option<u16>,
                         msg: &str) -> ! {
    let mut buf = Printbuf::new();
    prt!(&mut buf, "path should be {} key at level {}", msg, level);
    prt!(&mut buf, "\npath pos {}", path.pos);

    let key = |buf: &mut Printbuf, k: Option<u16>| match k {
        Some(k) => {
            let Ok(u) = keys.key_at(k).unpack(keys.contents());
            prt!(buf, "{u}")
        }
        None    => prt!(buf, "(none)"),
    };
    prt!(&mut buf, "\nprev key ");
    key(&mut buf, p);
    prt!(&mut buf, "\ncur  key ");
    key(&mut buf, k);

    panic!("{}", buf.as_str());
}

/// A transaction's path table, as it starts: its own, embedded.
pub fn trans_paths_init(trans: &BtreeTrans<'_>) {
    trans.nr_paths.set(BTREE_ITER_INITIAL as PathIdx);
    trans.paths.set(trans._paths.as_ptr().cast());
    unsafe { (*trans.trans_paths.as_ptr()).nr_paths = BTREE_ITER_INITIAL as usize };
    let mut paths = trans.paths();

    /*
     * If this trans previously grew out of _paths, grow() poisoned it on the
     * way out - and _paths is embedded in the trans, so it isn't freed and
     * the poison outlives the transaction that retired it. A trans off the
     * percpu cache would then start with poison sitting in paths that are
     * live for this transaction. Clear it here rather than skip poisoning
     * _paths: growing out of _paths is the common realloc, so it's where
     * stale pointers most want catching.
     */
    if cfg!(CONFIG_BCACHEFS_DEBUG) {
        for path in paths.iter_mut() {
            for l in levels() {
                path.set_node(l, NodePtr::null());
            }
        }
    }

    /* Reserve path 0 for our sentinal value */
    let allocated = paths.arrays_mut().allocated;
    for w in allocated.words_mut() {
        w.writer_mut().set(0);
    }
    allocated.assign_published(0, true);
}

pub fn trans_paths_exit(trans: &BtreeTrans<'_>) {
    let nr = trans.nr_paths.get().into();
    let (allocated, _, _) = table_arrays(trans.paths.replace(ptr::null_mut()), nr);
    trans.table_retire(allocated, nr);
}

pub fn btree_path_to_text(out: &mut Printbuf, _trans: &BtreeTrans<'_>, path_idx: PathIdx, path: &BtreePath) {
    path.to_text(out, path_idx)
}

/// What a path's levels point at: a btree node, or - a cached path's - a key
/// cache entry, each starting with a BtreeBkeyCachedCommon. The common part
/// is one too, for code over any path: relocking, the cycle detector.
///
/// # Safety
/// Self starts with a BtreeBkeyCachedCommon, and a common part whose cached
/// flag is CACHED is the start of one. It's freed only by what's locked it for
/// intent and write: a hold on its lock keeps it.
pub unsafe trait PathNode: 'static {
    /// The cached flag of a common part that's one of these; None for any.
    const CACHED: Option<bool>;

    fn common(&self) -> &BtreeBkeyCachedCommon;

    /// What a common part is the start of, if it's one of these: by its
    /// cached flag.
    fn from_common(b: &BtreeBkeyCachedCommon) -> Option<&Self> where Self: Sized {
        Self::CACHED.map_or(true, |cached| cached == b.cached)
            .then(|| unsafe { &*core::ptr::from_ref(b).cast() })
    }
}

unsafe impl PathNode for BtreeBkeyCachedCommon {
    const CACHED: Option<bool> = None;

    fn common(&self) -> &BtreeBkeyCachedCommon {
        self
    }
}

unsafe impl PathNode for BtreeNode {
    const CACHED: Option<bool> = Some(false);

    fn common(&self) -> &BtreeBkeyCachedCommon {
        &self.c
    }
}

unsafe impl PathNode for BkeyCached {
    const CACHED: Option<bool> = Some(true);

    fn common(&self) -> &BtreeBkeyCachedCommon {
        &self.c
    }
}

const _: () = assert!(offset_of!(BtreeNode, c) == 0 && offset_of!(BkeyCached, c) == 0 &&
                      offset_of!(BtreeBkeyCachedCommon, lock) == 0);

impl BtreePath {
    /// As a path of Ts, if it is one: by its cached flag.
    pub fn downcast<T: PathNode>(&self) -> Option<&BtreePath<T>> {
        T::CACHED.map_or(true, |cached| cached == self.bits.cached())
            .then(|| unsafe { &*core::ptr::from_ref(self).cast() })
    }
}

/// A PathNode whose lock protects only part of it: the part only a hold on the
/// lock reaches.
pub trait PathNodeContents: PathNode + Sized {
    type Contents;
    type Published;

    fn locked_contents(&self) -> &LockedBy<Self::Contents, Self::Published, NodeLock<Self>>;
}

/// The lock a node's contents are under, as LockedBy names it: the node's
/// own, its common part's six lock - what a LockedNode of it holds.
pub struct NodeLock<T>(PhantomData<T>);

impl PathNodeContents for BtreeNode {
    type Contents = NodeContents;
    type Published = NodeKey;

    fn locked_contents(&self) -> &LockedBy<NodeContents, NodeKey, NodeLock<Self>> {
        &self.contents
    }
}

impl PathNodeContents for BkeyCached {
    type Contents = EntryContents;
    type Published = ();

    fn locked_contents(&self) -> &LockedBy<EntryContents, (), NodeLock<Self>> {
        &self.contents
    }
}

// a LockedNode is had only while its node's lock is held, as its mode says
impl<T: PathNodeContents, M> Guard for LockedNode<'_, T, M> {
    type Name = NodeLock<T>;
    type Root = T;

    fn root(&self) -> &T {
        self.node
    }
}

impl<T: PathNodeContents> Alone for LockedNode<'_, T, Write> {}

/// How a LockedNode's node is held: Held any way, its contents had by &; or
/// for Write, its contents by &mut.
pub struct Held;
pub struct Write;

/// A LockedNode mode, by what a path level has to hold for it.
trait NodeMode {
    fn held_by(locked: BtreeNodeLockedType) -> bool;
}

impl NodeMode for Held {
    fn held_by(locked: BtreeNodeLockedType) -> bool {
        locked != BTREE_NODE_UNLOCKED
    }
}

impl NodeMode for Write {
    fn held_by(locked: BtreeNodeLockedType) -> bool {
        locked == BTREE_NODE_WRITE_LOCKED
    }
}

/// A node a path has locked, borrowed from the path table - or from the hold on
/// its lock, before it's a path's - which keeps it locked while it's had.
// XXX: node() is the view's lifetime, though a btree node lives as long as its
// Fs: with the Fs's lifetime there, a view wouldn't be needed for the node's
// identity and flags alone (the key cache's flush and drop, node_evict())
pub struct LockedNode<'p, T: PathNode, M = Held> {
    node:  &'p T,
    _mode: PhantomData<M>,
}
copy!([T: PathNode] LockedNode<'_, T>);

impl<'p, T: PathNode> LockedNode<'p, T> {
    /// @node, by @hold on its lock.
    pub fn of_hold(node: &'p T, hold: &'p SixHold<'_>) -> Self {
        assert!(ptr::eq(hold.lock().six(), node.common().lock.six()), "a LockedNode by a hold on another node's lock");
        LockedNode { node, _mode: PhantomData }
    }

    pub fn contents(&self) -> &'p T::Contents
    where
        T: PathNodeContents,
    {
        unsafe { self.node.locked_contents().protected() }
    }
}

impl<'p, T: PathNode> LockedNode<'p, T, Write> {
    /// # Safety
    /// @node is locked for write, for 'p, and nothing else has it as Write.
    pub unsafe fn new_write(node: &'p T) -> Self {
        LockedNode { node, _mode: PhantomData }
    }

    pub fn contents(&self) -> &T::Contents
    where
        T: PathNodeContents,
    {
        self.get_of(self.node.locked_contents())
    }

    pub fn contents_mut(&mut self) -> &mut T::Contents
    where
        T: PathNodeContents,
    {
        let node = self.node;
        self.get_mut_of(node.locked_contents())
    }
}

impl<'p> LockedNode<'p, BtreeNode, Write> {
    pub(crate) fn of_owned(n: &'p mut OwnedNode) -> Self {
        LockedNode { node: n, _mode: PhantomData }
    }
}

impl<'p> LockedNode<'p, BtreeNode> {
    pub(crate) fn of_owned_held(n: &'p OwnedNode) -> Self {
        LockedNode { node: n, _mode: PhantomData }
    }
}

impl<'p> LockedNode<'p, BtreeNode> {
    pub fn key(&self) -> &'p BkeyI {
        self.node.key(self.contents())
    }
}

impl LockedNode<'_, BtreeNode, Write> {
    pub fn set_mut(&mut self, set: usize) -> BsetTreeMut<'_> {
        let b = self.node;
        b.set_mut(self.contents_mut(), set)
    }

    pub fn last_set_mut(&mut self) -> LastBsetMut<'_> {
        let b = self.node;
        b.last_set_mut(self.contents_mut())
    }

    pub fn key(&self) -> &BkeyI {
        self.node.key(self.contents())
    }

    pub fn set_key(&mut self, k: impl BkeyV) {
        let b = self.node;
        b.set_key(self.contents_mut(), k)
    }

    pub fn update_key<R>(&mut self, f: impl FnOnce(&mut NodeKey) -> R) -> R {
        let b = self.node;
        b.update_key(self.contents_mut(), f)
    }
}

impl<'p, T: PathNode, M> LockedNode<'p, T, M> {
    pub fn node(&self) -> &'p T {
        self.node
    }

    /// Held, for as long as this is borrowed.
    pub fn held(&self) -> LockedNode<'_, T> {
        LockedNode { node: self.node, _mode: PhantomData }
    }
}

impl<T: PathNode, M> Deref for LockedNode<'_, T, M> {
    type Target = T;

    fn deref(&self) -> &T {
        self.node
    }
}

/// A path level's node, its lock not had through this: see unlocked_node().
pub struct UnlockedNode<'p, T: PathNode> {
    node:  NonNull<T>,
    _path: PhantomData<&'p BtreePath<T>>,
}
copy!([T: PathNode] UnlockedNode<'_, T>);

impl<'p, T: PathNode> UnlockedNode<'p, T> {
    pub fn ptr(self) -> NonNull<T> {
        self.node
    }

    /// Its lock: of a node, what's had without it.
    pub fn lock(self) -> &'p Locked<SixLock> {
        unsafe { &*self.node.as_ptr().cast::<Locked<SixLock>>() }
    }
}

/// What every level of a path table the transaction has reallocated away from
/// holds, in debug builds: for a path pointer kept across the realloc.
pub(crate) fn btree_path_poison<T>() -> NodePtr<T> {
    NodePtr::err(BchError::from(Errcode::no_btree_node_stale_paths))
}

impl BtreeNodeLockedType {
    /// The lock at @level in a path's nodes_locked: two bits a level, the six
    /// lock type plus one.
    pub fn of(nodes_locked: u8, level: Level) -> Self {
        Self::from_bits(BTREE_NODE_UNLOCKED as i32 + ((i32::from(nodes_locked) >> (level.get() << 1)) & 3))
    }

    /// Held as six lock type @ty: the two number them the same.
    pub fn from_six(ty: SixLockType) -> Self {
        Self::from_bits(ty as i32)
    }

    /// The six lock type it's held as, locked.
    pub fn six(self) -> SixLockType {
        SixLockType::from_bits(self as u32)
    }
}

impl<T: PathNode> BtreePath<T> {
    /// The level's node and its hold, still the path's: a guard never dropped,
    /// had for as long as the path is borrowed. What nodes_locked says is held
    /// is put_level()'s node and hold, till take_level() - but for a level
    /// marked write before it's had, hold_marked_write()'s.
    pub fn hold(&self, level: Level) -> Option<(&T, ManuallyDrop<SixHold<'_>>)> {
        let locked = self.locked_type(level);
        if locked == BTREE_NODE_UNLOCKED {
            return None;
        }
        unsafe {
            let node = self.held_node(level).as_ref();
            Some((node, ManuallyDrop::new(SixHold::from_raw(&node.common().lock, locked.six()))))
        }
    }

    /// hold(), of a level marked write before the write lock's had - for the
    /// cycle detector to see the wait: its intent hold, which is all it has.
    pub(crate) fn hold_marked_write(&self, level: Level) -> (&T, ManuallyDrop<SixHold<'_>>) {
        assert!(self.write_locked(level), "a level marked write, that isn't");
        unsafe {
            let node = self.held_node(level).as_ref();
            (node, ManuallyDrop::new(SixHold::from_raw(&node.common().lock, SixLockType::SIX_LOCK_intent)))
        }
    }
    /// The level's node, relocked as @ty if nothing's written it since the
    /// level's lock_seq: if it's still the node the level had.
    pub fn relock_level(&mut self, level: Level, ty: SixLockType) -> bool {
        let Some(node) = self.l[level].b.get().ok().flatten() else { return false };
        let node = unsafe { node.as_ref() };
        let Some(hold) = node.common().lock.relock_as(ty, self.l[level].lock_seq) else { return false };
        self.put_level(level, node, hold);
        true
    }

    /// The level's hold, through @f - which has what the level holds after:
    /// None, unlocked, its node and lock_seq kept for a relock.
    fn change_level(&mut self, level: Level, f: impl FnOnce(SixHold<'_>) -> Option<SixHold<'_>>) {
        let Some((_, hold)) = self.take_level(level) else { return };

        let locked = f(hold).map_or(BTREE_NODE_UNLOCKED, |hold| BtreeNodeLockedType::from_six(hold.into_raw()));
        self.mark_locked_noreset(level, locked);
    }

    /// @hold on @node's lock, at a level holding none: the path's now, as of
    /// the lock's seq.
    pub fn put_level(&mut self, level: Level, node: &T, hold: SixHold<'_>) {
        ebug_assert!(!self.locked(level), "a level already locked");
        assert!(core::ptr::eq(hold.lock().six(), node.common().lock.six()), "a level given a hold on another node's lock");

        self.set_node(level, NodePtr::node(NonNull::from(node)));
        self.l[level].lock_seq = node.common().lock.six().seq.get();
        self.mark_locked_noreset(level, BtreeNodeLockedType::from_six(hold.into_raw()));
    }

    /// For a lock just taken - not one changed or handed between paths: its
    /// hold time starts.
    pub fn lock_taken(&mut self, level: Level) {
        #[cfg(CONFIG_BCACHEFS_LOCK_TIME_STATS)]
        {
            self.l[level].lock_taken_time = local_clock();
        }
        #[cfg(not(CONFIG_BCACHEFS_LOCK_TIME_STATS))]
        let _ = level;
    }

    /// The level's node and its hold, the path's no more: its node and lock_seq
    /// kept for a relock.
    pub fn take_level(&mut self, level: Level) -> Option<(&T, SixHold<'_>)> {
        let locked = self.locked_type(level);
        if locked == BTREE_NODE_UNLOCKED {
            return None;
        }

        self.mark_locked_noreset(level, BTREE_NODE_UNLOCKED);
        unsafe {
            let node = self.held_node(level).as_ref();
            Some((node, SixHold::from_raw(&node.common().lock, locked.six())))
        }
    }

    /// Whether there was a lock to drop.
    pub fn unlock_level(&mut self, level: Level) -> bool {
        let locked = self.locked(level);
        self.change_level(level, |_| None);
        locked
    }

    /// A level held for write, back to intent.
    pub fn unlock_write_level(&mut self, level: Level) {
        assert!(self.write_locked(level), "unlocking a node for write that the path hasn't write locked");
        self.change_level(level, |hold| Some(hold.downgrade()));
    }

    /// A level held for intent, down to read.
    pub fn downgrade_level(&mut self, level: Level) {
        if self.locked_type(level) == BTREE_NODE_INTENT_LOCKED {
            self.change_level(level, |hold| Some(hold.downgrade()));
        }
    }

    /// A level held for read, up to intent if it can be: whether it's held
    /// for intent.
    pub fn try_upgrade_level(&mut self, level: Level) -> bool {
        self.change_level(level, |hold| {
            let (Ok(hold) | Err(hold)) = hold.try_upgrade();
            Some(hold)
        });
        self.locked_type_nowrite(level) == BTREE_NODE_INTENT_LOCKED
    }

    /// The node of a level nodes_locked says is held.
    fn held_node(&self, level: Level) -> NonNull<T> {
        self.l[level].b.get().ok().flatten().expect("a locked level has its node")
    }

    /// The level's node, if the path holds its lock: what makes it the path's,
    /// and keeps it while the path's borrowed.
    pub fn locked_node(&self, level: Level) -> Option<LockedNode<'_, T>> {
        self.hold(level).map(|(node, _)| LockedNode { node, _mode: PhantomData })
    }

    /// The level's node, as far as it's known without its lock: its memory
    /// the transaction's SRCU read lock keeps, but whether it's still the
    /// path's node, only a relock against the level's lock_seq says.
    pub fn unlocked_node(&self, level: Level) -> Option<UnlockedNode<'_, T>> {
        let node = self.l[level].b.get().ok()??;
        Some(UnlockedNode { node, _path: PhantomData })
    }

    /// NULL above the root, or an error pointer: why there's no node. A
    /// cached path's is a key cache entry's.
    pub(crate) fn node(&self, level: impl Into<Option<Level>>) -> NodePtr<T> {
        let Some(level) = level.into() else { return NodePtr::null() };
        let b = self.l[level].b;

        /*
         * Spot check, deliberately not exhaustive: most level accesses go
         * direct to path->l[] rather than through here. Sites that dereference
         * b fault on the poison unaided; this catches some of the ones that
         * only compare it, which otherwise read as "not the node I wanted" and
         * take a plausible wrong branch.
         */
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            crate::warn_once!(b == btree_path_poison(), no_fs,
                              "using a btree path that outlived trans->paths");
        }
        b
    }

    /// Stored through its Mut: other threads' cycle checks read it.
    pub(crate) fn set_node(&mut self, level: Level, b: NodePtr<T>) {
        self.writer_mut().l[level].b.set(b)
    }

    /// @from at @level: its node as set_node() stores it.
    pub(crate) fn copy_level(&mut self, level: Level, from: BtreePathLevel<T>) {
        self.set_node(level, from.b);

        let l = &mut self.l[level];
        l.iter     = from.iter;
        l.lock_seq = from.lock_seq;
        #[cfg(CONFIG_BCACHEFS_LOCK_TIME_STATS)]
        {
            l.lock_taken_time = from.lock_taken_time;
        }
    }

    /// Whether nothing's written the level's node since its lock_seq.
    pub(crate) fn lock_seq_matches(&self, level: Level) -> bool {
        self.unlocked_node(level).is_some_and(|b| self.l[level].lock_seq == b.lock().six().seq.get())
    }

    /// Whether the level has @b, as of its lock's seq @seq.
    pub(crate) fn has_node(&self, level: Level, b: *const T, seq: u32) -> bool {
        self.l[level].b.is(b) && self.l[level].lock_seq == seq
    }

    pub(crate) fn is_btree_node(&self, level: impl Into<Option<Level>>) -> bool {
        level.into().is_some_and(|level| self.l[level].b.is_node())
    }

    pub(crate) fn locked_type(&self, level: Level) -> BtreeNodeLockedType {
        BtreeNodeLockedType::of(self.nodes_locked, level)
    }

    pub(crate) fn locked_type_nowrite(&self, level: Level) -> BtreeNodeLockedType {
        match self.locked_type(level) {
            BTREE_NODE_WRITE_LOCKED => BTREE_NODE_INTENT_LOCKED,
            have => have,
        }
    }

    pub(crate) fn write_locked(&self, level: Level) -> bool {
        self.locked_type(level) == BTREE_NODE_WRITE_LOCKED
    }

    pub(crate) fn intent_locked(&self, level: Level) -> bool {
        self.locked_type(level) == BTREE_NODE_INTENT_LOCKED
    }

    pub(crate) fn locked(&self, level: impl Into<Option<Level>>) -> bool {
        level.into().is_some_and(|l| self.locked_type(l) != BTREE_NODE_UNLOCKED)
    }

    pub(crate) fn mark_locked_noreset(&mut self, level: Level, ty: BtreeNodeLockedType) {
        /* relying on this to avoid a branch */
        const { assert!(SixLockType::SIX_LOCK_read as i32 == 0 && SixLockType::SIX_LOCK_intent as i32 == 1) };

        let shift = level.get() << 1;
        let locked = (self.nodes_locked & !(3 << shift)) | (((ty as i32 + 1) as u8) << shift);
        self.writer_mut().nodes_locked.set(locked);
    }

    pub(crate) fn lock_want_six(&self, level: Level) -> SixLockType {
        if level.get() < self.locks_want() {
            SixLockType::SIX_LOCK_intent
        } else {
            SixLockType::SIX_LOCK_read
        }
    }

    pub(crate) fn lock_want(&self, level: Level) -> BtreeNodeLockedType {
        let path_level = self.level();

        if path_level.is_none_or(|p| level < p) {
            BTREE_NODE_UNLOCKED
        } else if level.get() < self.locks_want() {
            BTREE_NODE_INTENT_LOCKED
        } else if Some(level) == path_level {
            BTREE_NODE_READ_LOCKED
        } else {
            BTREE_NODE_UNLOCKED
        }
    }

    pub(crate) fn lowest_level_locked(&self) -> Option<Level> {
        Level::new(self.nodes_locked.trailing_zeros() as u8 >> 1)
    }

    pub(crate) fn highest_level_locked(&self) -> Option<Level> {
        Level::new(self.nodes_locked.checked_ilog2()? as u8 >> 1)
    }

    /// 0 where C has _THIS_IP_, which Rust can't name.
    pub(crate) fn ip_allocated(&self) -> usize {
        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        return self.ip_allocated;
        #[cfg(not(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG)))]
        0
    }
}
