// SPDX-License-Identifier: GPL-2.0

//! What keeps each dirty journal entry dirty: pins, each in its holder - a
//! btree node with updates in the entry, a key cache entry, the write buffer -
//! on its entry's list for its type until flushed; and the fifo of the live
//! entries, [front, back) by seq.
//!
//! The fifo's buffer is pin_resize_lock's: read for any entry, write to
//! replace it. front and back, and an entry's bytes, are j->lock's; an
//! entry's lists are its own lock's, two taken the older first; its devs are
//! the write path's.

use core::cell::Cell;
use core::ffi::c_void;
use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicI32, Ordering::{Relaxed, Release, SeqCst}};
use crate::data_structures::enum_array::EnumArray;
use crate::data_structures::sort::insertion_sort;
use crate::alloc::replicas::SbEntry;
use crate::data_structures::list::{List, ListLinks};
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{DataType, REPLICAS_MAX};
use crate::fs::Fs;
use crate::init::dev::DevsList;
use crate::journal::journal::{Journal, JournalFlag};
use crate::locking::{ExclusiveGuard, Locked, LockedBy, MemallocFlags, PercpuRwSem, SharedGuard,
    SpinLockIrq};
use crate::os::kernel::unlikely;
use crate::util::alloc::{init_at, AllocError, Vec};
use crate::util::backtrace::prt_fn_name;
use crate::util::place::{up, FieldPath};
use crate::util::projections::Volatile;
use crate::util::Printbuf;
use crate::{message, new_lock, prt, warn_once};
use cstruct_macros::{stable_enum, MaybeZeroable, NoUninit};
use pin_init::{pin_data, pin_init, PinInit, Zeroable};
use self::JournalPinType as PinType;

/*
 * Something that makes a journal entry dirty - i.e. a btree node that has to be
 * flushed:
 */
#[stable_enum(closed)]
#[mask(JournalPinTypes: u8)]
#[nr]
#[repr(u32)]
pub enum JournalPinType {
    JOURNAL_PIN_TYPE_btree3,
    JOURNAL_PIN_TYPE_btree2,
    JOURNAL_PIN_TYPE_btree1,
    JOURNAL_PIN_TYPE_btree0,
    JOURNAL_PIN_TYPE_key_cache,
    JOURNAL_PIN_TYPE_other,
}

pub type PinFlushFn = fn(&Fs, &JournalEntryPin, u64) -> Result<(), BchError>;

/* A pin's, its seq's pin list lock's: the list it's on, and what it's on it as */
#[derive(MaybeZeroable)]
pub struct PinLocked {
    pub list:     ListLinks,
    pub pin_type: Cell<JournalPinType>,
}

pub type PinLockedBy = LockedBy<PinLocked>;

pub struct JournalEntryPin {
    pub locked: PinLockedBy,
    /* the entry it holds, 0 for none */
    pub seq:    Volatile<u64>,
    /* its holder's, set when it's made: it names the pin, in messages */
    pub(crate) flush: PinFlushFn,
}

/* pin_resize_lock's: the journal pin fifo's entries, a power of two of them */
#[derive(MaybeZeroable)]
pub struct PinBuf {
    pub entries: Vec<PinList>,
}

/*
 * The fifo's live entries, [pin_front, pin_back), and how many there may be:
 * j->lock's, and pin_resize_lock's writer's while it replaces the buffer
 */
#[derive(MaybeZeroable)]
pub struct PinRange {
    pub pin_front: Volatile<u64>,
    pub pin_back:  Volatile<u64>,
    pub pin_size:  Volatile<u64>,
}

// written under j->lock as well as by its lock's holder: Volatile words,
// itself to both
crate::publish_itself!(PinRange);

const JOURNAL_PIN: u64 = 32 * 1024;

/*
 * Ceiling on dirty journal entries. The pin fifo grows on demand up to this,
 * and never past it: what it bounds is how far the journal can run ahead of
 * reclaim, and so how many entries the next mount has to replay - small
 * fsync-heavy entries can otherwise pile up by the million, bounded only by
 * journal space.
 *
 * A filesystem from before the ceiling can come up with more than this dirty;
 * the fifo is allocated to fit, reclaim works it back down, and the fifo
 * shrinks to the ceiling once it can (resize()).
 */
const JOURNAL_PIN_MAX: u64 = 1024 * 1024;

pub type Pin = JournalEntryPin;

/* Where a pin's links are: in its locked half */
const PIN_LIST: usize = offset_of!(Pin, locked) +
    LockedBy::<PinLocked>::PROTECTED_OFFSET + offset_of!(PinLocked, list);

type PinListHead = List<Pin, PIN_LIST>;

/// What holds a journal pin, at P: what flushing it does.
pub(crate) trait PinHolder<P: FieldPath<Self, To = Pin>>: Sized {
    fn journal_flush(&self, fs: &Fs, seq: u64) -> Result<(), BchError>;
}

fn flush<H: PinHolder<P>, P: FieldPath<H, To = Pin>>(fs: &Fs, pin: &Pin, seq: u64) -> Result<(), BchError> {
    unsafe { up::<H, P>(pin) }.journal_flush(fs, seq)
}

fn noflush(_: &Fs, _: &Pin, _: u64) -> Result<(), BchError> {
    Ok(())
}

impl Pin {
    fn with_flush(flush: PinFlushFn) -> Self {
        Self { locked: LockedBy::new(Zeroable::zeroed(), ()), seq: Volatile::new(0), flush }
    }

    /// A pin on nothing, flushed by its H's journal_flush(). Only H's
    /// #[derive(Init)] calls it, for each pin field.
    ///
    /// # Safety
    /// It's made in its place in an H: at P.
    #[doc(hidden)]
    pub(crate) unsafe fn new<H: PinHolder<P>, P: FieldPath<H, To = Pin>>() -> Self {
        Self::with_flush(flush::<H, P>)
    }

    /// A pin on nothing whose flush does nothing: its holder drops it when
    /// what it pins is done.
    pub fn noflush() -> Self {
        Self::with_flush(noflush)
    }

    pub fn seq(&self) -> u64 {
        self.seq.get()
    }

    pub fn as_ptr(&self) -> *mut Pin {
        ptr::from_ref(self).cast_mut()
    }

    /* Its flush function, which names it */
    fn name(&self) -> Symbol {
        Symbol(self.flush as *const c_void)
    }
}

/* A function, by its name */
struct Symbol(*const c_void);

impl core::fmt::Display for Symbol {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut out = Printbuf::new();
        prt_fn_name(&mut out, self.0 as usize);
        f.write_str(out.as_str())
    }
}

/* The devices an entry was written to: a word, so never seen torn */
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, Zeroable, NoUninit)]
pub struct PinDevs {
    nr:   u8,
    devs: [u8; REPLICAS_MAX as usize],
    _pad: [u8; 7 - REPLICAS_MAX as usize],
}

crate::volatile_word!(PinDevs);

impl PinDevs {
    /*
     * @d is bounded by metadata_replicas <= REPLICAS_MAX (journal write),
     * and by replay_devs() (journal start)
     */
    fn new(d: &DevsList) -> Self {
        debug_assert!(d.len() <= REPLICAS_MAX as usize,
                      "journal entry on {} devices, past REPLICAS_MAX", d.len());
        let devs = d.as_slice();
        let devs = &devs[..devs.len().min(REPLICAS_MAX as usize)];
        let mut r = Self { nr: devs.len() as u8, ..Self::default() };
        r.devs[..devs.len()].copy_from_slice(devs);
        r
    }

    fn as_slice(&self) -> &[u8] {
        &self.devs[..self.nr as usize]
    }

    fn list(self) -> DevsList {
        self.as_slice().iter().copied().collect()
    }

    fn has(self, dev: u8) -> bool {
        self.as_slice().contains(&dev)
    }
}

#[derive(Zeroable)]
struct PinLists {
    unflushed: EnumArray<JournalPinType, PinListHead>,
    flushed:   PinListHead,
}

impl PinLists {
    fn all(&self) -> impl Iterator<Item = &PinListHead> {
        self.unflushed.values().chain(core::iter::once(&self.flushed))
    }

    fn all_mut(&mut self) -> impl Iterator<Item = &mut PinListHead> {
        self.unflushed.values_mut().chain(core::iter::once(&mut self.flushed))
    }
}

type ListsGuard<'a> = ExclusiveGuard<'a, SpinLockIrq, PinLists>;

/* One entry's: its pins, and what it takes to retire it */
#[pin_data]
pub struct PinList {
    #[pin]
    lists:      Locked<SpinLockIrq, PinLists>,
    /* the entry's own ref while it's open, one while it's unreplayed, one a pin */
    count:      AtomicI32,
    unreplayed: Volatile<bool>,
    devs:       Volatile<PinDevs>,
    bytes:      Volatile<u32>,
}

impl PinList {
    fn new() -> impl PinInit<Self> {
        pin_init!(PinList {
            lists <- new_lock!(Zeroable::zeroed(), (), "PinList::lists"),
            count: AtomicI32::new(0),
            unreplayed: Zeroable::zeroed(),
            devs: Zeroable::zeroed(),
            bytes: Zeroable::zeroed(),
        })
    }

    /* An entry being opened: its lists emptied as it retired, by retire() */
    fn reset(&self, count: i32) {
        self.count.store(count, Relaxed);
        self.unreplayed.set(false);
        self.devs.set(PinDevs::default());
        self.bytes.set(0);
    }
}

/* Two entries' lists, held */
struct ListsPair<'b> {
    /*
     * Dropped in declaration order, the one taken second first: each guard
     * restores the irq flags it saved, so out of order leaves irqs off
     */
    second:    Option<ListsGuard<'b>>,
    first:     ListsGuard<'b>,
    new_first: bool,
}

impl ListsPair<'_> {
    fn new_lists(&mut self) -> &mut PinLists {
        match &mut self.second {
            Some(g) if !self.new_first => g,
            _ => &mut self.first,
        }
    }
}

/* @new's lists, and @old's if they're another's: the older taken first */
fn lock_pair<'b>(new: &'b PinList, new_seq: u64, old: Option<&'b PinList>, old_seq: u64)
    -> ListsPair<'b>
{
    match old {
        Some(old) if !ptr::eq(old, new) => {
            let new_first = new_seq < old_seq;
            let (a, b) = if new_first { (new, old) } else { (old, new) };
            let first = a.lists.lock();
            ListsPair { second: Some(b.lists.lock_nested(1)), first, new_first }
        }
        _ => ListsPair { second: None, first: new.lists.lock(), new_first: true },
    }
}

/*
 * All of them, not just the live window: slot() masks without a range check,
 * so a stray pin for an out of window seq still lands on a valid, empty entry
 */
fn new_entries(nr: usize) -> Result<Vec<PinList>, AllocError> {
    let mut v = Vec::with_capacity(nr)?;
    for slot in &mut v.spare_capacity_mut()[..nr] {
        let Ok(()) = unsafe { init_at(PinList::new(), slot.as_mut_ptr()) };
    }
    unsafe { v.inc_len(nr) };
    Ok(v)
}

impl PinRange {
    pub(crate) fn used(&self) -> u64 {
        self.pin_back.get() - self.pin_front.get()
    }
}

/* The live entries, with pin_resize_lock held for read */
pub struct PinsRead<'a> {
    j: &'a Journal,
    g: SharedGuard<'a, PercpuRwSem, PinBuf, PinRange>,
}

impl Journal {
    pub fn pins(&self) -> PinsRead<'_> {
        PinsRead { j: self, g: self.pin_resize_lock.read() }
    }

    pub(crate) fn pin_range(&self) -> &PinRange {
        &self.pin_resize_lock
    }

    pub(crate) fn pin_fifo_want_resize(&self) -> bool {
        want_size(self.pin_range()) != self.pin_range().pin_size.get()
    }

    /* The most dirty journal entries we let accumulate before reclaim must act */
    pub fn pin_limit(&self) -> u64 {
        self.pin_range().pin_size.get().min(JOURNAL_PIN_MAX)
    }

    pub fn flush_in_progress_to_text(&self, out: &mut Printbuf) {
        let f = self.flush_in_progress_fn.load(Relaxed);
        if !f.is_null() {
            prt!(out, "flush in progress:\t{}\n", Symbol(f));
        }
    }

    /// @seq's pins to @out, @seq first moved up to last_seq: true once it's
    /// past the last entry.
    pub fn seq_pins_to_text(&self, out: &mut Printbuf, seq: &mut u64, nr: Option<&mut u32>) -> bool {
        if !self.flags.get(JournalFlag::running) {
            return true;
        }

        *seq = (*seq).max(self.lock.last_seq.get());

        let pins = self.pins();
        if *seq >= pins.back() {
            return true;
        }

        /* nothing holds it - only reclaim hasn't got to it yet */
        if pins.slot(*seq).count.load(Relaxed) == 0 {
            return false;
        }

        pins.to_text(out, *seq, nr);
        false
    }

    #[inline(never)]
    pub fn pin_set(&self, seq: u64, pin: &Pin, ty: PinType) {
        self.pins().set(seq, pin, ty)
    }

    pub fn pin_add(&self, seq: u64, pin: &Pin, ty: PinType) {
        let held = pin.seq();
        if unlikely(held == 0 || held > seq) {
            self.pin_set(seq, pin, ty)
        }
    }

    pub fn pin_update(&self, seq: u64, pin: &Pin, ty: PinType) {
        let held = pin.seq();
        if unlikely(held == 0 || held < seq) {
            self.pin_set(seq, pin, ty)
        }
    }

    pub fn pin_copy(&self, dst: &Pin, src: &Pin, ty: PinType) {
        self.pins().copy(dst, src, ty)
    }

    pub fn pin_drop(&self, pin: &Pin) {
        self.pins().drop_pin(pin)
    }
}

impl<'a> PinsRead<'a> {
    fn fs(&self) -> &'a Fs {
        self.j.fs()
    }

    pub fn front(&self) -> u64 {
        self.j.pin_range().pin_front.get()
    }

    pub fn back(&self) -> u64 {
        self.j.pin_range().pin_back.get()
    }

    fn last_seq(&self) -> u64 {
        self.j.lock.last_seq.get()
    }

    fn slot(&self, seq: u64) -> &PinList {
        let e = &self.g.entries;
        &e[seq as usize & (e.len() - 1)]
    }

    /* An entry in [front, back) */
    fn get(&self, seq: u64) -> &PinList {
        debug_assert!(seq >= self.front() && seq < self.back(),
                      "journal seq {seq} outside live range [{}, {})", self.front(), self.back());
        self.slot(seq)
    }

    /*
     * The entry for @pin's @seq. A pin's seq is live by construction: say so
     * where it isn't - pinning, unpinning or flushing at a stale seq corrupts
     * whatever live entry shares its slot, silently, until some later pin
     * trips over the result.
     */
    fn pin_slot(&self, pin: &Pin, seq: u64) -> &PinList {
        warn_once!(seq < self.front() || seq >= self.back(), self.fs(),
                   "journal pin {} at seq {} outside live range [{}, {})",
                   pin.name(), seq, self.front(), self.back());
        self.slot(seq)
    }

    /* @pin's locked half, through @lists - which must be its seq's, held */
    fn locked<'l>(&self, pin: &'l Pin, lists: &'l PinLists) -> &'l PinLocked {
        assert!(ptr::eq(lists, self.slot(pin.seq()).lists.data_ptr()),
                "journal pin at seq {} reached without its seq's lists", pin.seq());
        unsafe { pin.locked.protected() }
    }

    /* Opening and retiring entries, and their counts: under j->lock where they change */

    pub fn push(&self, seq: u64) {
        let back = self.back();
        assert_eq!(back, seq, "journal entry opened out of order");
        self.slot(back).reset(1);
        self.j.pin_range().pin_back.set(back + 1);
    }

    pub fn advance_front(&self, last_seq_ondisk: u64) {
        let new_front = self.back().min(last_seq_ondisk);
        for seq in self.front()..new_front {
            self.retire(self.slot(seq), seq);
        }
        self.j.pin_range().pin_front.set(new_front);
    }

    /* The entry's own ref, from when it was opened: whether that was its last */
    pub fn seq_put(&self, seq: u64) -> bool {
        self.get(seq).count.fetch_sub(1, SeqCst) == 1
    }

    pub fn seq_unpinned(&self, seq: u64) -> bool {
        self.get(seq).count.load(SeqCst) == 0
    }

    pub fn seq_replayed(&self, seq: u64) -> bool {
        let l = self.get(seq);
        assert!(l.unreplayed.get(), "journal seq {seq} replayed twice");
        l.unreplayed.set(false);
        l.count.fetch_sub(1, SeqCst) == 1
    }

    pub fn seq_set_bytes(&self, seq: u64, bytes: u32) {
        self.get(seq).bytes.set(bytes)
    }

    pub fn seq_take_bytes(&self, seq: u64) -> u32 {
        let l = self.get(seq);
        let bytes = l.bytes.get();
        l.bytes.set(0);
        bytes
    }

    pub fn seq_devs(&self, seq: u64) -> DevsList {
        self.get(seq).devs.get().list()
    }

    pub fn seq_set_devs(&self, seq: u64, devs: &DevsList) {
        self.get(seq).devs.set(PinDevs::new(devs))
    }

    fn wake_flushers(&self) {
        self.j.reclaim_flush_wait.wake();
    }

    fn maybe_update_last_seq(&self) {
        if self.slot(self.last_seq()).count.load(Relaxed) == 0 {
            self.j.update_last_seq(self, &mut self.j.lock.lock());
        }
    }

    /* @pin off its list, on @l: whether that left the oldest entry unpinned */
    fn drop_locked(&self, l: &PinList, pin: &Pin) -> bool {
        if pin.seq() == 0 {
            return false;
        }

        /* active <=> on a list: */
        if !unsafe { PinListHead::unlink(pin) } {
            let _f = MemallocFlags::noreclaim();
            warn_once!(true, self.fs(), "journal pin {} active at seq {} but on no list",
                       pin.name(), pin.seq());
        }

        if self.j.flush_in_progress.load(Relaxed) == pin.as_ptr() {
            self.j.flush_in_progress_dropped.set(true);
        }
        /*
         * Don't clear pin->seq here; caller may be updating the pin, and we
         * don't want other threads to see pin->seq in an intermediate state
         */

        self.wake_flushers();

        /*
         * Unpinning a journal entry may make journal_next_bucket() succeed, if
         * writing a new last_seq will now make another bucket available:
         */
        l.count.fetch_sub(1, SeqCst) == 1 && ptr::eq(l, self.slot(self.last_seq()))
    }

    fn set_locked(&self, old: Option<&PinList>, new: &PinList, new_lists: &mut PinLists,
                  pin: &Pin, seq: u64, ty: PinType) -> bool {
        /*
         * New count before the old one drops: update_last_seq() reads counts
         * without the lists' locks, and between the two would walk past both
         */
        new.count.fetch_add(1, Relaxed);
        let reclaim = old.is_some_and(|old| self.drop_locked(old, pin));

        /* inactive <=> on no list - or the push below corrupts the old one */
        if PinListHead::linked(pin) {
            let _f = MemallocFlags::noreclaim();
            warn_once!(true, self.fs(), "journal pin {} inactive but still on a list",
                       pin.name());
        }

        pin.seq.set(seq);
        self.locked(pin, new_lists).pin_type.set(ty);

        let list = &mut new_lists.unflushed[ty];
        if list.is_empty() {
            self.wake_flushers();
        }
        unsafe { list.push_front(pin) };
        reclaim
    }

    pub fn set(&self, seq: u64, pin: &Pin, ty: PinType) {
        /*
         * A pin outside the live window lands on an out-of-[front,back) slot:
         * that pin is never reclaimed (reclaim only walks the window) and is
         * left dangling in the old buffer when the fifo is resized. Catch the
         * offending caller here rather than debugging the eventual
         * use-after-free.
         */
        warn_once!(seq < self.front() || seq >= self.back(), self.fs(),
                   "journal pin set for seq {} outside live range [{}, {})", seq, self.front(), self.back());
        /*
         * Stronger than the above: front trails last_seq (it's last_seq_ondisk),
         * so a seq already retired - count reached zero - still passes it, and
         * the front then moves past a live pin. A legitimate caller holds
         * something that keeps its seq from retiring (the pin it's copying, a
         * key cache entry's own pin, a journal reservation): pinning below
         * last_seq means it didn't.
         */
        warn_once!(seq < self.last_seq(), self.fs(),
                   "journal pin {} set for seq {}, already retired (last_seq {})",
                   pin.name(), seq, self.last_seq());

        loop {
            let old_seq = pin.seq();
            let new = self.slot(seq);
            let old = (old_seq != 0).then(|| self.pin_slot(pin, old_seq));

            let mut locked = lock_pair(new, seq, old, old_seq);
            if old_seq != pin.seq() {
                continue;
            }
            let reclaim = self.set_locked(old, new, locked.new_lists(), pin, seq, ty);
            drop(locked);
            return self.set_done(seq, reclaim);
        }
    }

    /* After set_locked(), with its locks dropped */
    fn set_done(&self, seq: u64, reclaim: bool) {
        /* If the journal is currently full, we might want to call flush_fn immediately: */
        if seq == self.last_seq() {
            self.j.wake_async_wait();
        }
        if reclaim {
            self.maybe_update_last_seq();
        }
    }

    pub fn copy(&self, dst: &Pin, src: &Pin, ty: PinType) {
        loop {
            let (src_seq, dst_seq) = (src.seq(), dst.seq());
            if src_seq == 0 {
                return;
            }
            let src_l = self.pin_slot(src, src_seq);
            let dst_l = (dst_seq != 0).then(|| self.pin_slot(dst, dst_seq));

            let mut locked = lock_pair(src_l, src_seq, dst_l, dst_seq);
            if src_seq != src.seq() || dst_seq != dst.seq() {
                continue;
            }

            /*
             * Keep-oldest, like pin_add(): a dst already pinning an older seq
             * must not be moved forward, or we release an obligation - the
             * callers (interior update pin transfers: reparent,
             * will_free_node) copy several pins into one and need the min. A
             * pin at an older seq covers src_seq.
             */
            if dst_seq != 0 && dst_seq <= src_seq {
                return;
            }

            let reclaim = self.set_locked(dst_l, src_l, locked.new_lists(), dst, src_seq, ty);
            drop(locked);
            return self.set_done(src_seq, reclaim);
        }
    }

    pub fn drop_pin(&self, pin: &Pin) {
        let reclaim = loop {
            let seq = pin.seq();
            if seq == 0 {
                break false;
            }
            let l = self.pin_slot(pin, seq);
            let _g = l.lists.lock();
            if pin.seq() != seq {
                continue;
            }
            let reclaim = self.drop_locked(l, pin);
            pin.seq.set(0);
            break reclaim;
        };

        if reclaim {
            self.maybe_update_last_seq();
        }
    }

    /*
     * An entry dropped off the front of the pin fifo, which the journal is
     * done with: it must hold no pins. count is the pins on its lists plus
     * refs that are gone by then, so a pin still listed means count was
     * decremented for a pin that never left, or a pin was added to an entry
     * already retired. Either way the pin now sits on a seq nothing will
     * flush, and slot() will hand its slot to a new seq: its lists are
     * emptied here, for that one, and what was on them is forgotten.
     */
    fn retire(&self, l: &PinList, seq: u64) {
        let mut g = l.lists.lock();
        let first = g.all().find_map(|l| l.first());
        let count = l.count.load(Relaxed);

        if first.is_some() || count != 0 {
            let _f = MemallocFlags::noreclaim();
            warn_once!(true, self.fs(), "journal seq {} retired with count {}{}{}", seq, count,
                       if first.is_some() { ", pins still listed, first " } else { "" },
                       first.map_or(Symbol(ptr::null()), Pin::name));
        }
        *g = Zeroable::zeroed();
    }

    /* Reclaim: picking pins to flush, and whether they're done */

    /*
     * The next pin to flush - an unflushed one of the oldest entry with one of
     * a type allowed: up to @seq_to_flush, of those in @below; any, of those in
     * @above - now the flush in progress, until the Flushing is dropped
     */
    pub(crate) fn next_to_flush(&self, seq_to_flush: u64, below: JournalPinTypes, above: JournalPinTypes) -> Option<Flushing<'a>> {
        for seq in self.front()..self.back() {
            let l = self.slot(seq);
            let g = l.lists.lock();

            /*
             * Flushing journal pins (writing btree nodes) requires
             * consuming journal space: don't get ahead of journal replay to
             * avoid deadlocking
             */
            if l.unreplayed.get() || (seq > seq_to_flush && above.is_empty()) {
                break;
            }

            /*
             * Within an entry, as flush_done() orders a whole flush: the
             * write buffer and key cache, then btree nodes leaf to root -
             * flushing a pin dirties the nodes it inserts into at its own
             * seq, and those go after it, or each one is written once per
             * update
             */
            let types = if seq <= seq_to_flush { below.union(above) } else { above };
            let pin = g.unflushed.iter().rev()
                .filter(|&(t, _)| types.has(t))
                .find_map(|(_, list)| list.first());

            if let Some(pin) = pin {
                assert!(self.j.flush_in_progress.load(Relaxed).is_null(),
                        "journal pin flush started with one in progress");
                self.j.flush_in_progress.store(pin.as_ptr(), Relaxed);
                self.j.flush_in_progress_fn.store(pin.flush as *mut c_void, Relaxed);
                self.j.flush_in_progress_dropped.set(false);
                return Some(Flushing {
                    j:     self.j,
                    /* past the lock: its owner waits in pin_flush() until our drop */
                    pin:   unsafe { &*pin.as_ptr() },
                    seq,
                    ty:    self.locked(pin, &g).pin_type.get(),
                    ok:    false,
                });
            }
        }
        None
    }

    /*
     * @pin, flushed for @seq, onto its entry's flushed list - unless the flush
     * failed, or the pin was dropped or rearmed meanwhile: no longer the flush
     * in progress
     */
    fn flushed(&self, pin: &Pin, seq: u64, ok: bool) {
        /*
         * Unchecked: if flush_fn dropped the pin, @seq may have retired since.
         * If it didn't, the pin still holds @seq, and the move below checks it:
         */
        let mut g = self.slot(seq).lists.lock();

        if ok && !self.j.flush_in_progress_dropped.get() {
            self.pin_slot(pin, seq);
            unsafe {
                PinListHead::unlink(pin);
                g.flushed.push_front(pin);
            }
        }
        self.j.flush_in_progress_fn.store(ptr::null_mut(), Relaxed);
        self.j.flush_in_progress_dropped.set(false);
        /*
         * Last, and Release: pin_flush() frees the pin once it sees this, and
         * the flush's writes to the pin's owner must be done by then
         */
        self.j.flush_in_progress.store(ptr::null_mut(), Release);
    }

    pub(crate) fn still_flushing(&self, seq_to_flush: u64, types: JournalPinTypes) -> bool {
        let end = self.back().min(seq_to_flush.saturating_add(1));

        (self.front()..end).any(|seq| {
            let g = self.slot(seq).lists.lock();

            g.unflushed.iter().any(|(t, l)| types.has(t) && !l.is_empty()) ||
                g.flushed.iter().any(|p| types.has(self.locked(p, &g).pin_type.get()))
        })
    }

    /* The last entry written to @dev - or, @dev < 0, written to fewer than @replicas */
    pub(crate) fn last_dev_seq(&self, dev: i32, replicas: u32) -> u64 {
        (self.front()..self.back()).rev()
            .find(|&seq| {
                let devs = self.slot(seq).devs.get();
                if dev >= 0 { devs.has(dev as u8) } else { u32::from(devs.nr) < replicas }
            })
            .unwrap_or(0)
    }

    fn to_text(&self, out: &mut Printbuf, seq: u64, mut nr: Option<&mut u32>) {
        let l = self.slot(seq);
        let g = l.lists.lock();
        let _f = MemallocFlags::noreclaim();

        prt!(out, "{}: count {}", seq, l.count.load(Relaxed));
        if l.unreplayed.get() {
            prt!(out, " unreplayed");
        }
        out.newline();
        let out = &mut *out.indent(2);

        let mut devs = l.devs.get();
        insertion_sort(&mut devs.devs[..devs.nr as usize]);
        SbEntry { data_type: DataType::journal, nr_required: Some(1), devs: devs.as_slice() }.to_text(out);
        out.newline();

        for (name, lists) in [("unflushed", g.unflushed.values().as_slice()), ("flushed", core::slice::from_ref(&g.flushed))] {
            prt!(out, "{}:\n", name);
            for pin in lists.iter().flat_map(|l| l.iter()) {
                prt!(out, "\t{:p} {}\n", pin.as_ptr(), pin.name());
                if let Some(nr) = nr.as_deref_mut() {
                    *nr += 1;
                }
            }
        }
    }
}

/*
 * The flush in progress, from next_to_flush() to its drop - which is the only
 * way it ends: flushed(), then pin_flush()'s waiters woken
 */
pub(crate) struct Flushing<'a> {
    j:      &'a Journal,
    pin:    &'a Pin,
    seq:    u64,
    pub ty: PinType,
    ok:     bool,
}

impl Flushing<'_> {
    /* The pin's flush function: whether it succeeded */
    pub(crate) fn run(&mut self) -> bool {
        self.ok = (self.pin.flush)(self.j.fs(), self.pin, self.seq).is_ok();
        self.ok
    }
}

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        self.j.pins().flushed(self.pin, self.seq, self.ok);
        self.j.pin_flush_wait.wake();
    }
}

/* Sizing the fifo's buffer to the dirty entries */

/*
 * The size the fifo should be: grown 4x while it's filling, up to
 * JOURNAL_PIN_MAX; and over JOURNAL_PIN_MAX - a mount that found more dirty
 * entries than that - back down to it, once the live entries fit.
 *
 * Returns the current size when there's nothing to do.
 */
fn want_size(r: &PinRange) -> u64 {
    let (size, used) = (r.pin_size.get(), r.used());
    let max = JOURNAL_PIN_MAX;

    if size > max {
        if used < max / 2 { max } else { size }
    } else if size < max && size - used < size / 2 {
        (size * 4).min(max)
    } else {
        size
    }
}

/*
 * The fifo resized, to want_size(): a fresh buffer, every entry initialized,
 * then each live entry's lists moved to their new place - the pins on them
 * point at their old heads.
 *
 * Must NOT be called with j->lock held - alloc + percpu_down_write may sleep.
 * Called only from pin_resize(), the work, so resizes don't race each other.
 */
fn resize(j: &Journal) -> Result<(), BchError> {
    let fs = j.fs();
    let r = j.pin_range();

    /*
     * Resizing the journal pin fifo is particularly expensive, thanks to
     * the percpu rwsem - so it grows 4x at a time
     */
    let new_size = want_size(r);
    if new_size == r.pin_size.get() {
        return Ok(());
    }

    let entries = new_entries(new_size.next_power_of_two() as usize);
    fs.event_inc_trace(events::journal_pin_resize, |out| prt!(out, "new size: {}", new_size));
    let mut entries = entries.map_err(|_| fs.err(Errcode::ENOMEM_journal_pin_fifo))?;

    let mut g = j.pin_resize_lock.write();

    /*
     * Shrinking: entries opened since we decided may no longer fit - and
     * the fifo must never have more live than its size
     */
    if r.used() > new_size {
        return Ok(());
    }

    let old = &mut g.entries;
    let (mask, old_mask) = (entries.len() - 1, old.len() - 1);
    for seq in r.pin_front.get()..r.pin_back.get() {
        let (o, n) = (&mut old[seq as usize & old_mask], &mut entries[seq as usize & mask]);

        *n.count.get_mut() = *o.count.get_mut();
        n.unreplayed.set(o.unreplayed.get());
        n.devs.set(o.devs.get());
        n.bytes.set(o.bytes.get());

        for (o, n) in o.lists.get_mut().all_mut().zip(n.lists.get_mut().all_mut()) {
            unsafe { o.move_to(n) };
        }
    }

    let old = core::mem::replace(old, entries);
    r.pin_size.set(new_size);
    drop(g);
    drop(old);
    Ok(())
}

/*
 * Worker for the pin fifo resize trigger — journal_entry_open queues this when
 * pin_fifo_want_resize(). Off the open path because the open is
 * sometimes called from NONBLOCK contexts holding btree locks, where we can't
 * sleep on percpu_down_write / kvmalloc.
 */
pub(crate) fn pin_resize(j: &Journal) {
    let _ = resize(j);
}

/*
 * Queued by dev_bring_online(): journal written while a device was offline is
 * under-replicated, and those replicas entries go on refusing to take the
 * devices that stayed online offline until the pins are flushed.
 *
 * Errors are journal errors, reported at the source - nothing to do here.
 */
pub(crate) fn flush_degraded(j: &Journal) {
    let _ = j.flush_device_pins(-1);
}

/*
 * The fifo for [last_seq, cur_seq), each entry unreplayed with a ref replay
 * puts. However many dirty entries there are, we have to replay them: no cap
 * here. Filesystems from before JOURNAL_PIN_MAX can have millions; reclaim
 * works them back down and the fifo shrinks to the ceiling.
 */
pub(crate) fn start(j: &Journal, last_seq: u64, cur_seq: u64) -> Result<(), BchError> {
    let fs = j.fs();
    let mut nr = cur_seq - last_seq;

    /*
     * Extra fudge factor, in case we crashed when the journal pin fifo was
     * nearly or completely full. We'll need to be able to open additional
     * journal entries (at least a few) in order for journal replay to get
     * going. Capped: rounded up to a power of two, 25% of millions of
     * entries can double an allocation that's already gigabytes.
     */
    nr += (nr / 4).min(JOURNAL_PIN);
    let size = nr.max(JOURNAL_PIN).next_power_of_two();

    let entries = {
        let _f = MemallocFlags::nowarn();
        new_entries(size as usize)
    };
    let entries = entries.map_err(|_| {
        fs.log().err(message!(
            "error allocating journal pin fifo: {} dirty journal entries ({}-{}), {} bytes",
            cur_seq - last_seq, last_seq, cur_seq, (size as usize).saturating_mul(size_of::<PinList>())));
        fs.err(Errcode::ENOMEM_journal_pin_fifo)
    })?;

    for seq in last_seq..cur_seq {
        let l = &entries[(seq & (size - 1)) as usize];
        l.count.store(1, Relaxed);
        l.unreplayed.set(true);
    }

    let mut g = j.pin_resize_lock.write();
    let old = core::mem::replace(&mut g.entries, entries);
    let r = j.pin_range();
    r.pin_front.set(last_seq);
    r.pin_back.set(cur_seq);
    r.pin_size.set(size);
    drop(g);
    drop(old);
    Ok(())
}

