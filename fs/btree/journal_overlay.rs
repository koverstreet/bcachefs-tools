// SPDX-License-Identifier: GPL-2.0

//! The journal keys: the keys recovery read from the journal, sorted, which
//! btree lookups see overlaid on the btree until journal replay has put them
//! in it - so the btree iterator, and BtreeAndJournalIter for walking a
//! node before the btree runs, read the two merged.
//!
//! Terms:
//!  - A key's index is its place in the order the keys are sorted in: btree,
//!    level - descending - and position. Equal keys sort oldest first, and
//!    sorting keeps only the newest, but for accounting keys, whose updates
//!    are deltas, each compared against the btree's version in replay.
//!  - The keys are a GapBuffer (data_structures/gap_buffer.rs): recovery's inserts come
//!    in order, so each moves little.
//!  - A key is overwritten when replay, or a btree update before replay is
//!    done, has made it obsolete: readers skip it. A run of overwritten keys
//!    is an overwrite range, [start, end) by index, which every key in the
//!    run names in its overwritten word - a key with no range is overwritten
//!    alone - so a reader skips the run in one step. Overwriting a key extends
//!    its neighbour's range, joins two, or starts one with a neighbour.
//!
//! Who changes what:
//!  - The keys themselves, and pre_sort, change only where nothing else reads
//!    them: before the filesystem can go rw - sorting, inserts, accounting
//!    read's merging - which a NotRw shows, their LockedBy's - and the last
//!    ref's put, which has them alone.
//!  - Overwriting happens later too, from any thread, under overwrite_lock -
//!    which journal replay's commits take, in C - while the keys are read
//!    without it. So a key's overwritten word is the lock's to publish, as the
//!    ranges are an RcuArray it publishes: a reader loads a key's, which is
//!    stored after its range, then reads the range.
//!  - An insert bumps seq, and an iterator that finds it changed searches
//!    again for where it was - from where it started, or the
//!    BtreeAndJournalIter's pos if that's later: what's before either it
//!    never returns.

use core::cmp::Ordering;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicU64, AtomicUsize};
use crate::alloc::accounting;
use crate::btree::bkey::{BkeyI, BkeySC, BkeyV, SPOS_MAX};
use sum_refinements::Form;
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{polonius_key, BtreeTrans, TransAttempt};
use crate::btree::node::{iter::KeyIter, BtreeNode};
use crate::btree::path::{LockedNode, PathIdx, Paths};
use crate::data::extents_format::BtreePtrV2;
use crate::data_structures::{gap_buffer::GapBuffer, indexed::Indexed};
use crate::errcode::{BchError, Errcode};
use crate::format::{Bkey, Bpos, Btree, Csum, Deleted, Jset, JsetEntryRef, Level};
use crate::fs::{btree_id_is_alloc, Fs, FsFlag};
use crate::init::recovery::NotRw;
use crate::journal::{journal::JournalRewindRange, read::{JournalEntries, Replay}};
use crate::locking::{ExclusiveGuard, Guard as _, Locked, LockedBy, Mut, Mutex, Ref};
use crate::os::kernel::{cond_resched, sort_nonatomic};
use crate::util::alloc::{Box, Global, Vec};
use crate::util::log::LogLevel;
use crate::util::place::Placed;
use crate::util::projections::VolatilePublish;
use crate::util::rcu::{self, RcuArray, ReadGuard};
use crate::util::refcount::{AtomicRef, RefGuard, TryRefcount, WaitableRef};
use crate::util::thin::{ThinBox, ThinMut};
use crate::util::vstructs::Unvalidated;
use crate::{field, message, new_lock, prt};
use cstruct_macros::{bitfield, BitfieldMembers, Init, MaybeZeroable, Publish, SelfSized};
use nestify::nest;
use pin_init::{pin_data, pinned_drop};

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable)]
pub struct JournalPtr {
    pub csum_good: bool,
    pub csum: Csum,
    pub dev: u8,
    pub bucket: u32,
    pub bucket_offset: u32,
    pub sector: u64,
}

/*
 * Only used for holding the journal entries we read in btree_journal_read()
 * during cache_registration
 */
#[repr(C)]
#[derive(SelfSized)]
pub struct JournalReplay {
    pub ptrs: Vec<JournalPtr>,

    pub csum_good: bool,
    pub ignore_blacklisted: bool,
    pub ignore_not_dirty: bool,
    /* must be last: */
    pub j: Jset<Unvalidated>,
}

nest! {
    #[derive(MaybeZeroable)]*
    #[derive(BitfieldMembers)]
    #[repr(C)]
    pub struct JournalKey {
        src: KeySrc,
        #[members]
        #>[derive(MaybeZeroable)]-
        #>[bitfield(u16)]
        pub id: pub struct JournalKeyId {
            #[bits(8)] pub btree_id: Btree,
            level:       u8,
        },
        #[members]
        #>[derive(MaybeZeroable)]-
        #>[bitfield(u8)]
        flags: pub struct JournalKeyFlags {
            rewind:      bool,
            __pad:       u7,
        },
        /*
         * 0, or its overwrite range - OVERWRITTEN_ALONE, for none: set under
         * overwrite_lock, while the keys are read without it
         */
        overwritten: VolatilePublish<u32, OverwriteRanges>,
    }
}

/* range 0 is a sentinel, and the ranges never get to u32::MAX */
const OVERWRITTEN_ALONE: u32 = u32::MAX;

#[repr(C)]
#[derive(Default, zerocopy_derive::FromBytes)]
pub struct OverwriteRange {
    pub start: AtomicUsize,
    pub end:   AtomicUsize,
}

/* overwrite_lock's: how many of the ranges are in use, the first a sentinel */
#[derive(MaybeZeroable)]
pub struct OverwriteRanges {
    pub overwrites_nr: usize,
}

/// The ranges, read without overwrite_lock under RCU: a key's overwritten
/// word indexes them.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct OverwriteRangesLive {
    pub ranges: RcuArray<OverwriteRange>,
}

/// The value of the filesystem's AtomicRef, Fs.journal_keys: recovery's ref
/// is its owner's, stopped once replay's done with the keys, and the last
/// put drops them.
#[pin_data(PinnedDrop)]
#[derive(MaybeZeroable, Init)]
pub struct JournalKeys {
    pub keys: LockedBy<GapBuffer<JournalKey>, (), NotRw<'static>>,
    /* Bumped by each insert: an iterator that saw another searches again */
    pub seq: AtomicU64,

    /*
     * Keys inserted before journal_keys_sort() (e.g. from
     * bch2_dev_usage_init during offline device add). These survive
     * the reset in journal_keys_sort and get merged into the main
     * array after sorting. Written as the keys are.
     */
    pub pre_sort: LockedBy<Vec<JournalKey>, (), NotRw<'static>>,

    /*
     * What the journal read kept, by seq from journal_entries_base_seq: the
     * keys'. Written only before the filesystem can go rw.
     */
    pub(crate) entries: LockedBy<JournalEntries, (), NotRw<'static>>,

    #[pin]
    #[init(new_lock!(<- ::pin_init::init_zeroed(), ::pin_init::zeroed(), "JournalKeys::overwrites"))]
    pub overwrites: Locked<Mutex, OverwriteRanges, OverwriteRangesLive>,
}

pub(crate) type OverwriteGuard<'a> = ExclusiveGuard<'a, Mutex, OverwriteRanges, OverwriteRangesLive>;

pub type JournalKeysRef = RefGuard<Placed<AtomicRef<JournalKeys>, crate::at!(Fs.journal_keys)>>;

impl Fs {
    /// A ref on the journal keys: None once recovery's done with them.
    pub fn journal_keys_get(&self) -> Option<JournalKeysRef> {
        self.journal_keys.tryget()
    }

    /// The journal keys, for a C transaction's ref: its
    /// journal_replay_not_finished.
    ///
    /// # Safety
    /// A ref is held for 'a.
    pub(crate) unsafe fn journal_keys_held(&self) -> &JournalKeys {
        unsafe { self.journal_keys.value_held() }
    }
}

impl JournalKey {
    pub(crate) fn is_overwritten(&self) -> bool {
        self.overwritten.get() != 0
    }

    /// Its overwrite range's index, if it's in one: the range published with it.
    fn range(&self) -> Option<u32> {
        Some(self.overwritten.get_acquire()).filter(|&r| r != 0 && r != OVERWRITTEN_ALONE)
    }

    /// Overwritten, in range @r - or OVERWRITTEN_ALONE.
    fn set_overwritten(&self, r: u32, g: &mut OverwriteGuard<'_>) {
        self.overwritten.set_release(r, g);
    }

    fn new(src: KeySrc, id: JournalKeyId, rewind: bool) -> Self {
        JournalKey { src, id, flags: JournalKeyFlags::new().with_rewind(rewind), overwritten: ::pin_init::zeroed() }
    }

    fn new_allocated(btree: Btree, level: u32, k: KeyBox) -> Self {
        Self::new(KeySrc { own: ManuallyDrop::new(k) },
                  JournalKeyId::new().with_btree_id(btree).with_level(level as u8), false)
    }

    /// Whether it's a key inserted since the journal was read.
    pub(crate) fn allocated(&self) -> bool {
        self.journal_pos().is_none()
    }

    /// Where in the journal it was read from: None for a key inserted since.
    pub(crate) fn journal_pos(&self) -> Option<JournalKeyJournalPos> {
        match self.src.get() {
            Src::Journal(pos) => Some(pos),
            Src::Own(_)       => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct JournalKeyJournalPos {
    pub journal_seq_offset: u32,
    pub journal_offset: u32,
}

/// Where a journal key's key is, in a word: its own box, or - bit 0 set,
/// which a box's address never has - where in the journal it was read from.
union KeySrc {
    word: u64,
    own:  ManuallyDrop<KeyBox>,
}

const _: () = assert!(size_of::<KeyBox>() == size_of::<u64>());

impl KeySrc {
    fn journal(pos: JournalKeyJournalPos) -> Self {
        assert!(pos.journal_offset < 1 << 31, "a journal key {} u64s into its entry", pos.journal_offset);
        KeySrc { word: u64::from(pos.journal_seq_offset) << 32 | u64::from(pos.journal_offset) << 1 | 1 }
    }

    fn get(&self) -> Src<'_> {
        unsafe {
            match self.word {
                w if w & 1 != 0 => Src::Journal(JournalKeyJournalPos {
                    journal_seq_offset: (w >> 32) as u32,
                    journal_offset:     w as u32 >> 1,
                }),
                _ => Src::Own(&self.own),
            }
        }
    }
}

impl Drop for KeySrc {
    fn drop(&mut self) {
        if let Src::Own(_) = self.get() {
            unsafe { ManuallyDrop::drop(&mut self.own) }
        }
    }
}

/// Where a journal key's key is.
#[derive(Clone, Copy)]
enum Src<'a> {
    /// In the journal entry it was read from
    Journal(JournalKeyJournalPos),
    /// Its own, inserted since
    Own(&'a KeyBox),
}

/// A key a journal key has of its own, inserted since the journal was read.
type KeyBox = ThinBox<BkeyI>;

#[inline]
fn btree_cmp(btree: Btree, level: u32, r: &JournalKey) -> Ordering {
    u32::from(r.level()).cmp(&level).then(btree.0.cmp(&r.btree_id().0))
}

impl Fs {
    /// The seq of the journal entry @k was read from: None for a key inserted
    /// since.
    pub(crate) fn journal_key_seq(&self, k: &JournalKey) -> Option<u64> {
        k.journal_pos().map(|pos| self.journal_entries_base_seq.get() + u64::from(pos.journal_seq_offset))
    }
}

impl JournalKeys {
    /// The entry a key at @pos was read from: it lives as long as the keys.
    fn entry(&self, pos: JournalKeyJournalPos) -> &Replay {
        self.entries().at_offset(pos.journal_seq_offset).expect("a journal key's entry")
    }

    /// Key @k: its own, or in the journal entry it was read from.
    #[inline]
    pub(crate) fn key<'a>(&'a self, k: &'a JournalKey) -> &'a BkeyI {
        match k.src.get() {
            Src::Own(k)       => k,
            Src::Journal(pos) => self.entry(pos).key_at(pos.journal_offset),
        }
    }

    #[inline]
    pub(crate) fn key_pos(&self, k: &JournalKey) -> Bpos {
        self.key(k).k.p
    }

    #[inline]
    pub(crate) fn key_cmp_pos(&self, btree: Btree, level: u32, pos: Bpos, r: &JournalKey) -> Ordering {
        btree_cmp(btree, level, r).then_with(|| pos.cmp(&self.key_pos(r)))
    }

    pub(crate) fn key_cmp(&self, l: &JournalKey, r: &JournalKey) -> Ordering {
        self.key_cmp_pos(l.btree_id(), l.level().into(), self.key_pos(l), r)
    }

    pub(crate) fn search(&self, btree: Btree, level: u32, pos: Bpos) -> usize {
        self.keys().partition_point(|k| self.key_cmp_pos(btree, level, pos, k).is_gt())
    }

    /// The entries the journal read kept, and their jsets, but those replay
    /// ignores.
    pub fn replays(&self) -> impl Iterator<Item = (&JournalReplay, &Jset)> {
        self.all_replays().filter(|(i, _)| !i.ignored())
    }

    /// Every entry the journal read kept, and its jset, ignored or not.
    pub fn all_replays(&self) -> impl Iterator<Item = (&JournalReplay, &Jset)> {
        self.entries().iter().map(|i| (&**i, i.jset()))
    }

    /// all_replays(), newest first.
    pub fn all_replays_rev(&self) -> impl Iterator<Item = (&JournalReplay, &Jset)> {
        self.entries().iter_rev().map(|i| (&**i, i.jset()))
    }

    pub fn entries(&self) -> &JournalEntries {
        unsafe { &*self.entries.data_ptr() }
    }

    pub fn keys(&self) -> &GapBuffer<JournalKey> {
        unsafe { &*self.keys.data_ptr() }
    }

    fn seq(&self) -> u64 {
        self.seq.load(Relaxed)
    }

    fn overwrite_range<'a>(&'a self, r: u32, rcu: &'a ReadGuard) -> &'a OverwriteRange {
        &self.overwrites.ranges.read(rcu)[r as usize]
    }

    /// Key @idx overwritten: and in a neighbour's range, joining the two if
    /// both have one, or a new range with the neighbours that are overwritten.
    /// Without a new range if there's no memory for one - readers step over
    /// it alone.
    fn overwrite(&self, g: &mut OverwriteGuard<'_>, idx: usize) {
        let keys = self.keys();
        let k = &keys[idx];
        k.set_overwritten(OVERWRITTEN_ALONE, g);

        let prev = idx.checked_sub(1).and_then(|i| keys.get(i)).filter(|k| k.is_overwritten());
        let next = keys.get(idx + 1).filter(|k| k.is_overwritten());
        let prev_r = prev.and_then(JournalKey::range);
        let next_r = next.and_then(JournalKey::range);

        if prev_r.is_none() && next_r.is_none() {
            if prev.is_none() && next.is_none() {
                return;
            }

            /* 0 is a sentinel */
            let r = g.overwrites_nr.max(1);
            if g.published().ranges.grow_to(r + 1).is_err() {
                return;
            }
            g.overwrites_nr = r + 1;

            let rcu = rcu::read_lock();
            let range = self.overwrite_range(r as u32, &rcu);
            range.start.store(idx - prev.is_some() as usize, Relaxed);
            range.end.store(idx + 1 + next.is_some() as usize, Relaxed);

            for k in [Some(k), prev, next].into_iter().flatten() {
                k.set_overwritten(r as u32, g);
            }
            return;
        }

        let rcu = rcu::read_lock();
        let prev_range = prev_r.map(|r| (r, self.overwrite_range(r, &rcu)));
        let next_range = next_r.map(|r| (r, self.overwrite_range(r, &rcu)));

        if let Some((_, p)) = prev_range {
            assert_eq!(p.end.load(Relaxed), idx, "overwrite range before key {idx}");
        }
        if let Some((_, n)) = next_range {
            assert_eq!(n.start.load(Relaxed), idx + 1, "overwrite range after key {idx}");
        }

        match (prev_range, next_range) {
            (Some((pr, p)), Some((nr, n))) => {
                p.end.store(n.end.load(Relaxed), Relaxed);
                k.set_overwritten(pr, g);

                for i in n.start.load(Relaxed)..n.end.load(Relaxed) {
                    let ik = &keys[i];
                    assert_eq!(ik.range(), Some(nr), "key {i} in overwrite range {nr}");
                    ik.set_overwritten(pr, g);
                }
            }
            (Some((pr, p)), None) => {
                p.end.fetch_add(1, Relaxed);
                k.set_overwritten(pr, g);
                if let Some(next) = next {
                    p.end.fetch_add(1, Relaxed);
                    next.set_overwritten(pr, g);
                }
            }
            (None, Some((nr, n))) => {
                n.start.fetch_sub(1, Relaxed);
                k.set_overwritten(nr, g);
                if let Some(prev) = prev {
                    n.start.fetch_sub(1, Relaxed);
                    prev.set_overwritten(nr, g);
                }
            }
            (None, None) => unreachable!(),
        }
    }

    pub(crate) fn mark_overwritten(&self, idx: usize) {
        let mut g = self.overwrites.lock();
        if !self.keys()[idx].is_overwritten() {
            self.overwrite(&mut g, idx);
        }
    }

    /// The keys freed, what they own and the buffer, and the overwrite
    /// ranges.
    fn reset(keys: &mut GapBuffer<JournalKey>, overwrites: &Locked<Mutex, OverwriteRanges, OverwriteRangesLive>) {
        keys.clear();

        let mut g = overwrites.lock();
        g.overwrites_nr = 0;
        g.published().ranges.clear();
    }

    /// The keys marked overwritten dropped, the rest kept in order.
    pub(crate) fn drop_overwritten(&self, not_rw: &mut NotRw<'_>) {
        not_rw.get_mut_of(&self.keys).retain(|k| !k.is_overwritten());
    }

    /// Key @k, to edit in place: its own, or in the journal entry it was read
    /// from - had alone, not rw.
    pub(crate) fn key_mut<'a>(&'a self, _not_rw: &'a mut NotRw<'_>, k: &JournalKey) -> &'a mut BkeyI {
        /* the pointer the key's box was made from, for a key to write */
        let p = match k.src.get() {
            Src::Own(k)       => ThinBox::as_ptr(k),
            Src::Journal(pos) => {
                let e = self.entry(pos);
                ThinBox::as_ptr(e).with_addr(NonNull::from(e.key_at(pos.journal_offset)).addr())
            }
        };
        unsafe { ThinMut::<BkeyI>::from_raw(p) }.into_mut()
    }
}

// ── Lookups, for the btree iterator ──────────────────────────────────────

/// The first key from @pos to @end, not overwritten: searched for, or from
/// *@idx if it's close, and *@idx left at it for the next.
pub(crate) fn peek_max<'a>(jk: &'a JournalKeys, btree: Btree, level: u32, pos: Bpos, end: Bpos,
                           idx: &mut usize) -> Option<&'a BkeyI>
{
    let keys = jk.keys();
    let mut iters = 0;

    assert!(*idx <= keys.len(), "journal key {} of {}", *idx, keys.len());
    'search: loop {
        if *idx == 0 {
            *idx = jk.search(btree, level, pos);
        }

        while *idx > 0 && jk.key_cmp_pos(btree, level, end, &keys[*idx - 1]).is_le() {
            *idx -= 1;
            iters += 1;
            if iters == 10 {
                *idx = 0;
                continue 'search;
            }
        }

        let rcu = rcu::read_lock();
        while let Some(k) = keys.get(*idx) {
            if jk.key_cmp_pos(btree, level, end, k).is_lt() {
                break;
            }

            if k.is_overwritten() {
                *idx = match k.range() {
                    None    => *idx + 1,
                    Some(r) => jk.overwrite_range(r, &rcu).end.load(Relaxed),
                };
                continue;
            }

            if jk.key_cmp_pos(btree, level, pos, k).is_le() {
                return Some(jk.key(k));
            }

            *idx += 1;
            iters += 1;
            if iters == 10 {
                *idx = 0;
                continue 'search;
            }
        }
        return None;
    }
}

pub(crate) fn peek_prev_min<'a>(jk: &'a JournalKeys, btree: Btree, level: u32, pos: Bpos, end: Bpos,
                                idx: &mut usize) -> Option<&'a BkeyI>
{
    let keys = jk.keys();
    let mut iters = 0;

    assert!(*idx <= keys.len(), "journal key {} of {}", *idx, keys.len());
    if keys.is_empty() {
        return None;
    }
    'search: loop {
        if *idx == 0 {
            *idx = jk.search(btree, level, pos);
        }

        while *idx < keys.len() && jk.key_cmp_pos(btree, level, end, &keys[*idx]).is_ge() {
            *idx += 1;
            iters += 1;
            if iters == 10 {
                *idx = 0;
                continue 'search;
            }
        }

        if *idx == keys.len() {
            *idx -= 1;
        }

        let rcu = rcu::read_lock();
        loop {
            let k = &keys[*idx];
            if jk.key_cmp_pos(btree, level, end, k).is_gt() {
                break;
            }

            if k.is_overwritten() {
                if let Some(r) = k.range() {
                    *idx = jk.overwrite_range(r, &rcu).start.load(Relaxed);
                }
                if *idx == 0 {
                    break;
                }
                *idx -= 1;
                continue;
            }

            if jk.key_cmp_pos(btree, level, pos, k).is_ge() {
                return Some(jk.key(k));
            }

            if *idx == 0 {
                break;
            }
            *idx -= 1;
            iters += 1;
            if iters == 10 {
                *idx = 0;
                continue 'search;
            }
        }
        return None;
    }
}

pub(crate) fn peek_slot(jk: &JournalKeys, btree: Btree, level: u32, pos: Bpos) -> Option<&BkeyI> {
    peek_max(jk, btree, level, pos, pos, &mut 0)
}

/// Whether the journal deletes @pos, before replay's done.
pub(crate) fn key_deleted_in_journal(t: &TransAttempt<'_, '_>, btree: Btree, level: u32, pos: Bpos) -> bool {
    let Some(jk) = t.journal_keys() else { return false };
    let Some(k) = jk.keys().get(jk.search(btree, level, pos)) else { return false };
    if k.btree_id() != btree || u32::from(k.level()) != level {
        return false;
    }

    let k = jk.key(k);
    k.k.p == pos && k.is::<Deleted>()
}

/// The key at @pos overwritten, if the journal has one that isn't - or with
/// @check, whether it has one that is.
pub(crate) fn check_or_overwrite(jk: &JournalKeys, g: &mut OverwriteGuard<'_>, btree: Btree, level: u32,
                                 pos: Bpos, check: bool) -> bool {
    let idx = jk.search(btree, level, pos);

    let Some(k) = jk.keys().get(idx) else { return false };
    if k.btree_id() != btree || u32::from(k.level()) != level || jk.key_pos(k) != pos {
        return false;
    }

    if k.is_overwritten() {
        return check;
    }

    if !check {
        jk.overwrite(g, idx);
    }
    false
}

/// The journal's key at @pos overwritten, if it has one that isn't: the btree
/// has its update now, before replay's done.
pub(crate) fn journal_key_overwrite(jk: &JournalKeys, btree: Btree, level: u32, pos: Bpos) {
    check_or_overwrite(jk, &mut jk.overwrites.lock(), btree, level, pos, false);
}

// ── Inserts, by recovery before the btree's read-write ───────────────────

/// @k inserted, as @btree and @level's key, replacing an equal key - adding
/// to it, for accounting - or before it. Taking @k: the keys' from here on -
/// on error too. Before the btree runs, into pre_sort, which sorting merges
/// in.
fn insert_take(not_rw: &mut NotRw<'_>, btree: Btree, level: u32, mut k: KeyBox) -> Result<(), BchError> {
    let fs = not_rw.fs;
    let jk = fs.journal_keys_get().expect("journal keys inserted after recovery was done with them");
    let jk = jk.value();

    if !fs.flags.get(FsFlag::btree_running) {
        return not_rw.get_mut_of(&jk.pre_sort).push(JournalKey::new_allocated(btree, level, k))
            .map_err(|_| fs.err(Errcode::ENOMEM_journal_key_insert));
    }

    let idx = jk.search(btree, level, k.k.p);

    let keys = not_rw.get_mut_of(&jk.keys);

    if let Some(o) = keys.get_mut(idx).filter(|o| jk.key_cmp_pos(btree, level, k.k.p, o).is_eq()) {
        let ok = jk.key(o);
        let accounting = k.is::<accounting::Accounting>() && ok.is::<accounting::Accounting>();

        if !(accounting && !o.allocated()) {
            if accounting {
                accounting::accumulate(&mut k, BkeySC::from(ok));
            }
            *o = JournalKey::new_allocated(btree, level, k);
            return Ok(());
        }
    }

    if keys.reserve().is_err() {
        fs.log().err(message!(
            "journal_overlay::insert_take: error allocating new key array (size {})",
            keys.capacity().max(8) * 2));
        return fs.throw(Errcode::ENOMEM_journal_key_insert);
    }
    keys.insert(idx, JournalKey::new_allocated(btree, level, k));
    jk.seq.fetch_add(1, Relaxed);
    Ok(())
}

pub(crate) fn insert(not_rw: &mut NotRw<'_>, btree: Btree, level: u32, k: &BkeyI) -> Result<(), BchError> {
    let k = Box::try_clone_from_ref_in(k, Global).map_err(|_| not_rw.fs.err(Errcode::ENOMEM_journal_key_insert))?;
    insert_take(not_rw, btree, level, ThinBox::new(k))
}

/// A deleted key at @pos: what's there in the btree, gone.
pub(crate) fn delete(not_rw: &mut NotRw<'_>, btree: Btree, level: u32, pos: Bpos) -> Result<(), BchError> {
    insert(not_rw, btree, level, BkeyI::<Deleted>::at(pos).as_ref())
}

// ── Iterating: a btree node's keys, with the journal's overlaid ──────────

/*
 * A btree and level's journal keys, from @pos: at index @idx, as of the keys'
 * seq @seq - after an insert, searched for again
 */
#[derive(Default, Clone, Copy, MaybeZeroable)]
pub struct JournalIter {
    pub btree_id: Btree,
    pub level: u32,
    pub idx: usize,
    pub seq: u64,
    pub pos: Bpos,
}

impl JournalIter {
    fn new(jk: &JournalKeys, btree: Btree, level: u32, pos: Bpos) -> Self {
        Self {
            btree_id: btree,
            level,
            idx: jk.search(btree, level, pos),
            seq: jk.seq(),
            pos,
        }
    }

    fn verify(&self, jk: &JournalKeys) {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            if let Some(k) = jk.keys().get(self.idx) {
                assert!(btree_cmp(self.btree_id, self.level, k).is_le(), "journal iter before its btree");
            }
        }
    }

    fn advance(&mut self, jk: &JournalKeys) {
        if self.idx < jk.keys().len() {
            self.idx += 1;
        }
    }

    /// The next key not overwritten, if it's in the iterator's btree and
    /// level; after an insert, the first from @pos or where the iterator
    /// started, whichever's later.
    fn peek<'j>(&mut self, jk: &'j JournalKeys, pos: Bpos) -> Option<&'j BkeyI> {
        let seq = jk.seq();
        if self.seq != seq {
            self.idx = jk.search(self.btree_id, self.level, pos.max(self.pos));
            self.seq = seq;
        }
        self.verify(jk);

        let keys = jk.keys();
        let rcu = rcu::read_lock();
        while let Some(k) = keys.get(self.idx) {
            match btree_cmp(self.btree_id, self.level, k) {
                Ordering::Less    => break,
                Ordering::Greater => panic!("journal iter past its btree"),
                Ordering::Equal   => {}
            }

            if !k.is_overwritten() {
                return Some(jk.key(k));
            }

            self.idx = match k.range() {
                None    => self.idx + 1,
                Some(r) => jk.overwrite_range(r, &rcu).end.load(Relaxed),
            };
        }
        None
    }
}

/*
 * Iterate over keys in the btree, with keys from the journal overlaid on top:
 */
#[derive(Clone, Copy)]
pub(crate) struct BtreeAndJournalIter<'a, 't> {
    trans: &'a BtreeTrans<'t>,
    jk: Option<&'a JournalKeys>,
    node_iter: KeyIter,
    unpacked: Bkey,

    journal: JournalIter,
    pos: Bpos,
    at_end: bool,
    pub(crate) fail_if_too_many_whiteouts: bool,
}

impl<'a, 't> BtreeAndJournalIter<'a, 't> {
    /// Over node @b's keys, from @node_iter, and the journal's from @pos: @b
    /// given again to each peek().
    pub(crate) fn new(t: &TransAttempt<'a, 't>, b: LockedNode<'_, BtreeNode>, node_iter: KeyIter,
                      pos: Bpos) -> Self {
        let jk = t.journal_keys();
        let mut iter = Self {
            trans: t.trans(),
            jk,
            node_iter,
            unpacked: Bkey::new(),
            journal: JournalIter::default(),
            pos: b.contents().data().min_key,
            at_end: false,
            fail_if_too_many_whiteouts: false,
        };

        if let Some(jk) = jk {
            iter.journal = JournalIter::new(jk, Btree(b.c.btree_id.get().into()), b.c.level.get().into(), pos);
        }
        iter
    }

    pub(crate) fn advance(&mut self) {
        if self.pos == SPOS_MAX {
            self.at_end = true;
        } else {
            self.pos = self.pos.successor();
        }
    }

    /// The next few keys' nodes read ahead, from a copy of the iterator: over
    /// path @idx's node, borrowed for each key. A read ahead's allocation can
    /// drop the transaction's locks, and give up: the caller relocks.
    pub(crate) fn prefetch(&self, paths: &mut Paths<'_>, idx: PathIdx) {
        let fs = self.trans.fs();
        let mut iter = *self;
        let Some(level) = u8::try_from(iter.journal.level).ok().and_then(Level::new) else { return };
        let Some(child) = level.child() else { return };
        let nr = if fs.flags.get(FsFlag::started) {
            if level.get() > 1 { 0 } else { 2 }
        } else if level.get() > 1 { 1 } else { 16 };

        iter.fail_if_too_many_whiteouts = true;

        let mut tmp = BkeyBuf::new();
        for _ in 0..nr {
            iter.advance();
            let Some(b) = paths[idx].locked_btree_node(level) else { break };
            let Some(k) = iter.peek(b) else { break };

            tmp.set_key(k);
            let _ = self.trans.btree_node_prefetch(paths, None, tmp.as_ref(), iter.journal.btree_id, child);
        }
    }

    /// The next key at or after pos, @b's or the journal's, whichever's first -
    /// the journal's if both - skipping whiteouts. Good until the iterator
    /// moves.
    pub(crate) fn peek<'s>(&'s mut self, b: LockedNode<'s, BtreeNode>) -> Option<BkeySC<'s>> {
        let mut iters = 0;

        loop {
            if self.at_end {
                return None;
            }

            iters += 1;
            if iters > 20 && self.fail_if_too_many_whiteouts {
                return None;
            }

            let btree_k = loop {
                let keys = b.keys(b.contents());
                match self.node_iter.peek_unpack(&keys, &mut self.unpacked) {
                    Some(k) if k.k.p < self.pos => self.node_iter.advance(&keys),
                    k => break k,
                }
            };

            let journal_k = self.jk.and_then(|jk| loop {
                let k = self.journal.peek(jk, self.pos).map(BkeySC::from);
                if k.is_none_or(|k| k.k.p >= self.pos) {
                    break k;
                }
                self.journal.advance(jk);
            });

            let k = match (journal_k, btree_k) {
                (Some(j), b) if b.is_none_or(|b| j.k.p <= b.k.p) => Some(j),
                (_, b) => b,
            }.filter(|k| k.k.p <= b.contents().data().max_key);

            let Some(k) = k else {
                self.pos = SPOS_MAX;
                self.at_end = true;
                return None;
            };

            self.pos = k.k.p;
            if !k.is::<Deleted>() {
                return Some(unsafe { polonius_key(k) });
            }
            self.advance();
        }
    }
}

// ── Sorting, and the keys' lifetime ───────────────────────────────────────

/// Journal keys @l and @r in sort order: of equal keys, the oldest first - of
/// two a rewind undoes, the newest - and what was read before what was
/// inserted.
fn sort_cmp(jk: &JournalKeys, l: &JournalKey, r: &JournalKey) -> Ordering {
    jk.key_cmp(l, r).then_with(|| {
        let (Some(lp), Some(rp)) = (l.journal_pos(), r.journal_pos()) else {
            return l.allocated().cmp(&r.allocated());
        };

        let o = lp.cmp(&rp);
        if l.flags.rewind() && r.flags.rewind() { o.reverse() } else { o }
    })
}

/// The keys sorted, and of equal keys the newest kept - but accounting keys,
/// which replay compares each against the btree's version.
fn sort_dedup(jk: &JournalKeys, keys: &mut GapBuffer<JournalKey>) {
    let s = keys.make_contiguous();
    sort_nonatomic(s, |l, r| sort_cmp(jk, l, r));
    cond_resched();

    let mut dst = 0;
    for src in 0..s.len() {
        let accounting = jk.key(&s[src]).is::<accounting::Accounting>();
        if !accounting && src + 1 < s.len() && jk.key_cmp(&s[src], &s[src + 1]).is_eq() {
            continue;
        }
        s.swap(dst, src);
        dst += 1;
    }
    keys.truncate(dst);
}

fn journal_seq_is_rewound(rewind_ranges: &[JournalRewindRange], seq: u64) -> bool {
    rewind_ranges.iter().any(|r| seq > r.to && seq <= r.from)
}

/// The keys, from the journal entries read - again, if they were already,
/// as for a rewind recovery decides on after a scrub of the recent entries.
pub(crate) fn keys_sort(fs: &Fs) -> Result<(), BchError> {
    let jk = fs.journal_keys_get().expect("journal keys sorted after recovery was done with them");
    let jk = jk.value();
    let mut not_rw = fs.not_rw();
    let (keys, pre_sort, rewind_ranges) = not_rw.split::<(Mut<field!(journal_keys.*.keys)>,
                                                          Mut<field!(journal_keys.*.pre_sort)>,
                                                          Ref<field!(journal.rewind_ranges)>)>();
    let (mut nr_read, mut nr_extra_sorts) = (0usize, 0usize);
    let start_seq = match fs.journal_scrub_seq.get() { 0 => fs.journal_replay_seq_start.get(), s => s };

    JournalKeys::reset(keys, &jk.overwrites);

    for (i, j) in jk.replays() {
        cond_resched();

        let seq = j.seq.get();
        let seq_rewound = journal_seq_is_rewound(rewind_ranges, seq);

        if seq_rewound && !j.has_overwrites() {
            fs.log().err(message!(
                "cannot rewind journal seq {seq}: no overwrite entries (journal_transaction_names was off)"));
            return fs.throw(Errcode::journal_rewind_no_overwrites);
        }

        for entry in j.start.iter() {
            let rewind = seq_rewound && entry.level == 0 && !btree_id_is_alloc(entry.btree_id.into());
            let entry_keys = match entry.typed() {
                Ok(JsetEntryRef::btree_keys(k)) if !rewind => k.start.iter(),
                Ok(JsetEntryRef::overwrite(k))  if rewind  => k.start.iter(),
                _ => continue,
            };

            /*
             * Keys from before the replay start are only for the journal
             * scrub - recovery re-sorts without them once it's done, before
             * anything replays them:
             */
            if !rewind && seq < start_seq {
                continue;
            }

            for k in entry_keys {
                let n = JournalKey::new(
                    KeySrc::journal(JournalKeyJournalPos {
                        journal_seq_offset: (seq - fs.journal_entries_base_seq.get()) as u32,
                        journal_offset: ((k.as_bytes().as_ptr() as usize - i.j.start.as_u64s().as_ptr() as usize)
                                         / size_of::<u64>()) as u32,
                    }),
                    JournalKeyId::new()
                        .with_btree_id(Btree(entry.btree_id.into()))
                        .with_level(entry.level),
                    rewind);

                if keys.reserve().is_err() {
                    sort_dedup(jk, keys);
                    nr_extra_sorts += 1;

                    if keys.len() * 8 > keys.capacity() * 7 {
                        fs.log().err(message!(
                            "Too many journal keys for slowpath; have {} compacted, buf size {}, \
                             processed {nr_read} keys at seq {seq}", keys.len(), keys.capacity()));
                        return fs.throw(Errcode::ENOMEM_journal_keys_sort);
                    }
                }
                keys.insert(keys.len(), n);
                nr_read += 1;
            }
        }
    }

    /*
     * Keys inserted before sorting, e.g. by dev_usage_init in an offline
     * device add: the main array's now
     */
    while !pre_sort.is_empty() {
        keys.reserve().map_err(|_| fs.err(Errcode::ENOMEM_journal_keys_sort))?;
        keys.insert(keys.len(), pre_sort.pop().expect("not empty"));
    }

    sort_dedup(jk, keys);

    for i in keys.iter() {
        if let Some(p) = BkeySC::from(jk.key(i)).arm::<BtreePtrV2>() {
            p.v().mem_ptr.set(0);
        }
    }

    let mut msg = fs.log().msg().with_level(if nr_extra_sorts != 0 { LogLevel::DEBUG } else { LogLevel::NOTICE });
    prt!(&mut msg, "Journal keys: {nr_read} read, {} after sorting and compacting", keys.len());
    if nr_extra_sorts != 0 {
        prt!(&mut msg, "\nRequired {nr_extra_sorts} extra sorts due to low memory");
    }
    Ok(())
}

/// The last ref's put: the keys freed, and the journal entries they're read
/// from.
#[pinned_drop]
impl PinnedDrop for JournalKeys {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        JournalKeys::reset(this.keys.get_mut(), &this.overwrites);
    }
}

/// Recovery done with the keys: its ref put, and no more to be had.
pub fn journal_keys_put_initial(fs: &Fs) {
    fs.journal_keys.stop()
}

/// Btree @btree's keys at levels @level_min to @level_max, from @start to
/// @end, dropped: by recovery, rebuilding the btree from scratch.
pub fn shoot_down_journal_keys(fs: &Fs, btree: Btree, level_min: u32, level_max: u32,
                               start: Bpos, end: Bpos) {
    let Some(jk) = fs.journal_keys_get() else { return };
    let jk = jk.value();
    let mut not_rw = fs.not_rw();
    not_rw.get_mut_of(&jk.keys).retain(|i| {
        !(i.btree_id() == btree &&
          (level_min..=level_max).contains(&u32::from(i.level())) &&
          (start..=end).contains(&jk.key_pos(i)))
    });
}
