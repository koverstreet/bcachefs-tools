// SPDX-License-Identifier: GPL-2.0

//! A Cuckoo: tables (fixed.rs, for one table's slots, chains and settling)
//! that it rehashes from one into the next as it grows.
//!
//! # Terms
//!
//! - **Buffer**: one RcuArray - a header, then 2^bits slots. The header is the
//!   table's Core - its seeds, and its moves - and the next newer table's
//!   buffer.
//! - **Tables**: the oldest buffer, published, and the newer ones linked from
//!   it; more than one while a rehash drains the older into the newest. A
//!   drained one is unlinked, and freed a grace period on.
//! - **Load limit**: a buffer holds items in at most 45% of its slots with two
//!   ways, 75% with three, short of where inserts start to fail.
//! - **Settle**: one table's (fixed.rs), against each table: withdrawn if a
//!   newer table has been linked, or its key's in an older table or another of
//!   its slots in this one. A marked key in an older table is waited out, and
//!   in this one by the key's slot 0, which wins.
//! - **Drain**: each of the oldest table's slots retired: an empty one by a
//!   cmpxchg; one with an item by placing it, marked, in the newest by a
//!   claimed chain, taking it from the old slot by a cmpxchg to retired, and
//!   unmarking it - or emptying the placement, if the old slot had changed.
//! - **Mirror**: the newest table's seeds and bits, kept outside it so that a
//!   lookup hashes while it loads the buffer pointer. A rehash racing a
//!   lookup can leave it naming another buffer's slots, wrong ones or ones
//!   past the end: a lookup's slot reads are bounds-checked.
//! - **Linked**: a view of one buffer's table, and its link to the next newer,
//!   held in a read-side section, so that the items it reads are live.
//!
//! # Lookups
//!
//! A lookup is one table's (fixed.rs), in each table. The first probe is the
//! oldest table's, by the mirror: with one table, the newest, that's a hit,
//! and it reads nothing but the slots - not even the table's header. A wrong
//! slot holding the key is a hit too.
//!
//! On a miss a lookup takes each table, oldest to newest, by its own seeds -
//! the mirror's slots, if they're its - until one's lookup finds it. A drain
//! places an item in the newer table before it retires the old slot, so a
//! lookup that found the old slot retired finds the item in a later table:
//! drains count nothing.
//!
//! A lookup waits on a writer only while the writer holds a claim or a mark,
//! with preemption off. Not IRQ safe: an interrupt on that writer's CPU that
//! looks the table up and meets one spins on a writer that can't run until
//! it returns. Making it safe would be a type parameter, as Mode is, that
//! turns interrupts off, not just preemption, wherever a writer holds one.
//!
//! # Writers
//!
//! Inserts and removes take no lock; the table's lock is rehashes', and
//! clear()'s. An insert looks for its key in every table, waiting out
//! anything unstable, then claims a chain in the newest table, moves along
//! it, and settles. One that would take the newest over the load limit, or
//! finds no chain, rehashes. A remove or a replace is a cmpxchg of an
//! unmarked item.
//!
//! Two inserts of one key, or an insert and a rehash, each store, fence and
//! load, so one always sees the other: two in one table each other's mark;
//! an insert and a rehash the newer table's link, or the insert's mark.
//! Across a rehash, an insert into the newer table seeing one committed in
//! the older relies on full fences being cumulative, as they are on every
//! architecture Linux runs on. A settle checks for a newer table after its
//! scan, not before: a drain that links one partway places the older
//! table's items there, past the table the scan stopped at - and a slot the
//! scan read as retired was retired after the link, so the check sees it.
//!
//! A rehash links a newer table, the smallest that fits, and drains the
//! older: a newest that can't place an item gets a bigger one linked after
//! it, and an allocation failure partway leaves the rest to the next rehash.
//! clear() retires every slot, dropping the items, and unlinks every table,
//! so an insert still on one meets a retired slot or no table and goes on.
//! shrink() is a rehash too, into a smaller table: one a quarter full of what
//! make_room() keeps it to, into one half full - far enough from both that a
//! table holding steady does neither.
//!
//! A wait is from a newer table on an older, from a key's slot 0 on its
//! others, or by a writer holding nothing: none is part of a cycle.
//!
//! A view under the rehash lock, locked(), is a borrow the types don't end:
//! drain() and empty() free buffers a grace period on. So drain() reads a
//! table only until it unlinks it.

use core::hash::Hash;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release, SeqCst}};
use crate::data_structures::cuckoo::{Contents, Cuckoo, CuckooHasher, CuckooItem, Equivalent,
    Faults, Held, Mode};
use crate::data_structures::cuckoo::fixed::{key_of, key_slots, settle, Core, NotIn, Probe, Seeds, Slot, Table};
use crate::os::kernel::random_u64;
use crate::prt;
use crate::util::alloc::AllocError;
use crate::util::rcu::{read_lock, RcuArray, RcuArrayBox, RcuArrayBuf, RcuArrayHead,
    RcuArrayWriter, ReadGuard};
use crate::util::thin::{ThinBox, ThinRef};
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;

const MIN_BITS: u32 = 2;

pub(super) struct Head {
    core: Core,
    next: AtomicPtr<RcuArrayHead<Head>>,
}

/// A table's buffer, owned - by the RcuArray, or once linked by the Cuckoo,
/// through the link's word.
type TableBox<I> = RcuArrayBox<Slot<I>, Head>;

#[derive(MaybeZeroable)]
pub(super) struct Mirror {
    seeds: [AtomicU64; 3],
    bits:  AtomicU32,
}

impl Mirror {
    fn load(&self) -> (Seeds, u32) {
        (self.seeds.each_ref().map(|s| s.load(Relaxed)), self.bits.load(Relaxed))
    }

    fn store(&self, seeds: &Seeds, bits: u32) {
        self.seeds.iter().zip(seeds).for_each(|(m, &s)| m.store(s, Relaxed));
        self.bits.store(bits, Relaxed);
    }
}

fn fits<const W: usize>(bits: u32, nr: usize, faults: &Faults) -> bool {
    let slots = 1usize << bits;
    if faults.dense() {
        nr <= slots
    } else if W == 2 {
        nr * 20 <= slots * 9
    } else {
        nr * 4 <= slots * 3
    }
}

struct Linked<'a, I: CuckooItem, S, const W: usize> {
    head:  &'a Head,
    table: Table<'a, I, S, W>,
}

impl<I: CuckooItem, S, const W: usize> Clone for Linked<'_, I, S, W> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I: CuckooItem, S, const W: usize> Copy for Linked<'_, I, S, W> {}

impl<'a, I: CuckooItem, S, const W: usize> Deref for Linked<'a, I, S, W> {
    type Target = Table<'a, I, S, W>;

    fn deref(&self) -> &Table<'a, I, S, W> {
        &self.table
    }
}

impl<'a, I: CuckooItem, S: CuckooHasher, const W: usize> Linked<'a, I, S, W> {
    fn new(head: &'a Head, slots: &'a [Slot<I>], faults: &'a Faults) -> Self {
        Self { head, table: Table::new(&head.core, slots, faults) }
    }

    fn linked(&self, p: *mut RcuArrayHead<Head>) -> Option<Self> {
        // SAFETY: a table's newer ones outlive it - for a reader, its section;
        // under the rehash lock, until it unlinks them, oldest first
        NonNull::new(p).map(|p| unsafe { ThinRef::<RcuArrayBuf<Slot<I>, Head>>::from_raw(p.cast()) }.get())
            .map(|b| {
                let (head, slots) = RcuArray::parts(b);
                Self::new(head, slots, self.faults)
            })
    }

    fn next(&self) -> Option<Self> {
        self.linked(self.head.next.load(Acquire))
    }

    fn is_newest(&self) -> bool {
        self.head.next.load(Acquire).is_null()
    }

    /// The mirror's slots, if it's this table's.
    fn slots_for<K: ?Sized + Hash>(&self, key: &K, mirror: (Seeds, u32), mirrored: [usize; W]) -> [usize; W] {
        if mirror == (self.head.core.seeds, self.bits()) {
            return mirrored;
        }
        saw!(self.faults, raced);
        self.index(key)
    }
}

/// Why an item isn't in yet: the newest table it found - its head, or null -
/// was full, or had no chain for it.
struct Full {
    newest:   *const Head,
    no_chain: bool,
}

/// Its count, and each table's slots used - counted, not taken from the
/// count: a table mid-rehash has items in more than one, and a count that's
/// drifted shows against them.
impl<I: CuckooItem, S: CuckooHasher, const W: usize, M: Mode> ToText for Cuckoo<I, S, W, M> {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(12);
        prt!(out, "items:\t{}\r\n", self.len());

        let g = read_lock();
        for t in self.tables(&g) {
            let used = t.slots.iter().filter(|s| !s.is_empty()).count();
            prt!(out, "table:\t2^{} slots, {} used ({}%), {} moves\r\n",
                 t.bits(), used, used * 100 / t.slots.len(), t.core.moves());
        }
    }
}

impl<I: CuckooItem, S: CuckooHasher, const W: usize, M: Mode> Cuckoo<I, S, W, M> {
    /// The slots of its newest table: what it has room for as it is.
    pub fn capacity(&self) -> usize {
        self.tables(&read_lock()).last().map_or(0, |t| t.slots.len())
    }

    fn tables<'g>(&'g self, g: &'g ReadGuard) -> impl Iterator<Item = Linked<'g, I, S, W>> + use<'g, I, S, W, M> {
        let mut oldest = self.tables.read_head(g).map(|(head, slots)| Linked::new(head, slots, &self.faults));
        let mut prev: Option<Linked<'g, I, S, W>> = None;
        // Not successors(), which loads a table's next as it hands the table
        // out: next is loaded only once the caller's done with the table, so
        // a slot it found retired was drained into one it's yet to see
        core::iter::from_fn(move || {
            let t = match prev.take() {
                Some(p) => p.next()?,
                None => oldest.take()?,
            };
            prev = Some(t);
            Some(t)
        })
    }

    pub(super) fn lookup<Q: ?Sized + Hash + Equivalent<I::Target>>(&self, key: &Q, g: &ReadGuard) -> Option<I> {
        let mirror = self.mirror.load();
        let mirrored = key_slots::<W, S, Q>(mirror, key);

        let (head, slots) = self.tables.read_head(g)?;
        if let Probe::Hit(_, i) = Table::<I, S, W>::new(&head.core, slots, &self.faults).probe(key, mirrored) {
            return Some(i);
        }
        self.tables(g).find_map(|t| t.find(key, t.slots_for(key, mirror, mirrored))).map(|(_, i)| i)
    }

    /// The items in @key's slots in the newest table: one taken out makes
    /// room for it.
    pub(super) fn in_slots_of<Q: ?Sized + Hash>(&self, key: &Q, g: &ReadGuard) -> [Option<I>; W] {
        let Some(t) = self.tables(g).last() else { return [None; W] };
        t.index(key).map(|i| match t.slots[i].load() {
            Contents::Item(it) => Some(it),
            _                  => None,
        })
    }

    fn find_all<'g, Q: ?Sized + Hash + Equivalent<I::Target>>(&'g self, key: &Q, g: &'g ReadGuard) -> Option<(&'g Slot<I>, I)> {
        self.tables(g).find_map(|t| t.find(key, t.index(key)))
    }

    /// With @nofail, growing the table can't fail: __GFP_NOFAIL.
    // not inlined: inserts are deep in stacks - the key cache's, under a node's write lock
    #[inline(never)]
    pub(super) fn put(&self, item: I, replace: bool, nofail: bool) -> Result<Option<I>, AllocError> {
        assert!(item.storable(), "cuckoo: an item that can't be in a table");

        loop {
            let full = match self.try_put(item, replace, &read_lock()) {
                Ok(old) => return Ok(old),
                Err(full) => full,
            };
            self.grow(full, nofail)?;
        }
    }

    /// Insert without allocating: true if inserted, false if the key was
    /// present. On failure, call the returned function where allocation is
    /// allowed, then retry. Even after make_room() a key can have no chain.
    pub(crate) fn try_insert_new(&self, item: I) -> Result<bool, impl FnOnce() -> Result<(), AllocError> + '_> {
        assert!(item.storable(), "cuckoo: an item that can't be in a table");
        self.try_put(item, false, &read_lock())
            .map(|old| old.is_none())
            .map_err(|full| move || self.grow(full, false))
    }

    fn try_put(&self, item: I, replace: bool, g: &ReadGuard) -> Result<Option<I>, Full> {
        let key = key_of(&item);

        loop {
            if let Some((s, old)) = self.find_all(key, g) {
                if !replace || s.cas(Contents::Item(old), Contents::Item(item)) {
                    return Ok(Some(old));
                }
                continue;
            }

            let Some(t) = self.tables(g).last() else {
                return Err(Full { newest: core::ptr::null(), no_chain: false });
            };
            if !fits::<W>(t.bits(), self.nr.load(Relaxed) + 1, &self.faults) {
                return Err(Full { newest: t.head, no_chain: false });
            }
            let (s, _cpu) = match t.claim_path(key) {
                Ok(claimed) => claimed,
                Err(NotIn::NoChain) => return Err(Full { newest: t.head, no_chain: true }),
                Err(NotIn::Retired) if t.is_newest() => return Err(Full { newest: t.head, no_chain: false }),
                Err(_) => {
                    core::hint::spin_loop();
                    continue;
                }
            };
            // counted before it's in, so a remove never takes the count past it
            self.nr.fetch_add(1, Relaxed);
            s.store(Contents::Unstable(item));
            self.faults.move_window();
            fence(SeqCst);
            // stale if a newer table's been linked
            if settle(&t, || self.tables(g).map(|u| u.table), || !t.is_newest(), s, item) {
                return Ok(None);
            }
            self.nr.fetch_sub(1, Relaxed);
        }
    }

    pub(super) fn take_if<Q: ?Sized + Hash + Equivalent<I::Target>>(&self, key: &Q, pred: impl Fn(&I) -> bool) -> Option<I> {
        let g = read_lock();
        loop {
            let (s, i) = self.find_all(key, &g).filter(|(_, i)| pred(i))?;
            if s.cas(Contents::Item(i), Contents::Empty) {
                self.nr.fetch_sub(1, Relaxed);
                return Some(i);
            }
        }
    }

    pub(super) fn replace_if<Q: ?Sized + Hash + Equivalent<I::Target>>(&self, key: &Q, pred: impl Fn(&I) -> bool, new: I) -> bool {
        let g = read_lock();
        loop {
            let Some((s, i)) = self.find_all(key, &g).filter(|(_, i)| pred(i)) else { return false };
            if s.cas(Contents::Item(i), Contents::Item(new)) {
                return true;
            }
        }
    }

    /// The tables' writer: the rehash lock's, which @g shows we hold.
    fn writer(&self, g: &Held<'_>) -> &RcuArrayWriter<Slot<I>, Head> {
        debug_assert!(core::ptr::eq(g.lock(), &self.lock));
        // SAFETY: the rehash lock, held, publishes them
        unsafe { self.tables.writer() }
    }

    /// The oldest table. Not to be kept across a drain() or empty().
    fn locked<'a>(&'a self, g: &Held<'_>) -> Option<Linked<'a, I, S, W>> {
        // SAFETY: no replace() comes while the view is in use
        unsafe { self.writer(g).get_head_locked() }
            .map(|(head, slots)| Linked::new(head, slots, &self.faults))
    }

    fn tables_locked<'a>(&'a self, g: &Held<'_>) -> impl Iterator<Item = Linked<'a, I, S, W>> + use<'a, I, S, W, M> {
        core::iter::successors(self.locked(g), Linked::next)
    }

    /// What @full asked for, unless another rehash beat us to it: a newer
    /// table, and the older drained.
    fn grow(&self, full: Full, nofail: bool) -> Result<(), AllocError> {
        let g = self.lock.lock();
        let newest = self.tables_locked(&g).last();

        if newest.as_ref().map_or(core::ptr::null(), |t| t.head as *const Head) == full.newest {
            let nr = self.nr.load(Relaxed) + 1;
            let mut bits = newest.map_or(MIN_BITS, |t| t.bits() + full.no_chain as u32);
            while !fits::<W>(bits, nr, &self.faults) {
                bits += 1;
            }
            self.link(&g, bits, nofail)?;
            saw!(self.faults, rehash);
        }
        // an allocation failure leaves the rest to the next
        let _ = self.drain(&g);
        Ok(())
    }

    /// What make_room() keeps 2^@bits slots to: three quarters of what
    /// fits() - or for two ways, whose fits() is near what they can hold at
    /// all, 40% full.
    fn roomy(&self, bits: u32) -> bool {
        let nr = self.nr.load(Relaxed);
        let spare = if W == 2 { nr / 8 } else { nr / 3 };
        fits::<W>(bits, nr + spare, &self.faults)
    }

    /// Past what roomy() allows, a rehash now.
    pub(super) fn grow_early(&self) -> Result<(), AllocError> {
        // most often there's room: seen without the lock, which every caller
        // would otherwise take
        if self.tables(&read_lock()).last().is_none_or(|t| self.roomy(t.bits())) {
            return Ok(());
        }

        let g = self.lock.lock();
        let Some(newest) = self.tables_locked(&g).last() else { return Ok(()) };
        if self.roomy(newest.bits()) {
            return Ok(());
        }

        let mut bits = newest.bits() + 1;
        while !self.roomy(bits) {
            bits += 1;
        }
        self.link(&g, bits, false)?;
        saw!(self.faults, rehash);
        let _ = self.drain(&g);
        Ok(())
    }

    /// What 2^@bits slots shrink to: twice the smallest roomy() table, if
    /// it's under half of @bits'.
    fn shrunk(&self, bits: u32) -> Option<u32> {
        let mut to = MIN_BITS;
        while !self.roomy(to) {
            to += 1;
        }
        (bits > to + 1).then_some(to + 1)
    }

    /// A quarter as full as roomy() allows, or less: a rehash into the table
    /// twice the smallest it allows.
    pub(super) fn shrink_sparse(&self) -> Result<(), AllocError> {
        // most often it's not: seen without the lock, as grow_early()
        if self.tables(&read_lock()).last().is_none_or(|t| self.shrunk(t.bits()).is_none()) {
            return Ok(());
        }

        let g = self.lock.lock();
        let Some(newest) = self.tables_locked(&g).last() else { return Ok(()) };
        let Some(bits) = self.shrunk(newest.bits()) else { return Ok(()) };

        self.link(&g, bits, false)?;
        saw!(self.faults, shrunk);
        let _ = self.drain(&g);
        Ok(())
    }

    fn link(&self, g: &Held<'_>, bits: u32, nofail: bool) -> Result<(), AllocError> {
        let seeds: Seeds = core::array::from_fn(|_| random_u64());
        let head = Head { core: Core::new(seeds), next: AtomicPtr::default() };
        let new = if nofail {
            RcuArray::<Slot<I>, Head>::alloc_nofail(1 << bits, head)
        } else {
            if self.faults.alloc_fail() {
                return Err(AllocError);
            }
            RcuArray::<Slot<I>, Head>::alloc(1 << bits, head)?
        };

        match self.tables_locked(g).last() {
            // the table's, linked: drain() or empty() makes it a ThinBox again
            Some(t) => t.head.next.store(ThinBox::into_raw(new).as_ptr().cast(), Release),
            None => self.writer(g).replace(new),
        }
        fence(SeqCst);
        self.mirror.store(&seeds, bits);
        Ok(())
    }

    fn drain(&self, g: &Held<'_>) -> Result<(), AllocError> {
        while let Some(old) = self.locked(g) {
            let Some(next) = NonNull::new(old.head.next.load(Relaxed)) else { break };
            for s in old.slots {
                self.retire(g, s, true)?;
            }
            // @old isn't used past this, and keeps its link to @next for the
            // readers still walking from it
            let next = unsafe { TableBox::<I>::from_raw(next.cast()) };
            self.writer(g).replace(next);
        }
        Ok(())
    }

    /// @s, in a table with a newer one, retired: its item moved to the newest
    /// - or, unless @keep, dropped.
    fn retire(&self, g: &Held<'_>, s: &Slot<I>, keep: bool) -> Result<(), AllocError> {
        loop {
            // what's read of an entry is under RCU: a remove needs no lock
            let rcu = read_lock();
            let i = match s.load() {
                Contents::Retired => return Ok(()),
                Contents::Empty if s.cas(Contents::Empty, Contents::Retired) => return Ok(()),
                Contents::Item(i) if !keep => {
                    if s.cas(Contents::Item(i), Contents::Retired) {
                        self.nr.fetch_sub(1, Relaxed);
                        return Ok(());
                    }
                    continue;
                }
                Contents::Item(i) => i,
                _ => {
                    core::hint::spin_loop();
                    continue;
                }
            };

            let t = self.tables_locked(g).last().expect("cuckoo: draining with no newer table");
            let (d, _cpu) = match t.claim_path(key_of(&i)) {
                Ok(claimed) => claimed,
                Err(NotIn::NoChain) => {
                    saw!(self.faults, grown);
                    drop(rcu);
                    self.link(g, t.bits() + 1, false)?;
                    continue;
                }
                Err(_) => {
                    core::hint::spin_loop();
                    continue;
                }
            };
            d.store(Contents::Unstable(i));
            self.faults.move_window();
            if s.cas(Contents::Item(i), Contents::Retired) {
                d.store(Contents::Item(i));
                return Ok(());
            }
            d.store(Contents::Empty);
        }
    }

    /// Every item dropped: each table's slots retired, so an insert still on
    /// one goes on to a newer one, then every table unlinked.
    pub(super) fn empty(&self, g: &Held<'_>) {
        for t in self.tables_locked(g) {
            for s in t.slots {
                let _ = self.retire(g, s, false);
            }
        }

        let next = self.locked(g).map_or(core::ptr::null_mut(), |t| t.head.next.load(Relaxed));
        self.writer(g).clear();
        // SAFETY: links of the oldest's, and nothing has them after this
        unsafe { drop_linked::<I>(next) }
    }

    /// With no writer running.
    pub(super) fn check_invariant(&self, g: &Held<'_>) -> Result<usize, &'static str> {
        let _rcu = read_lock();
        let mut nr = 0;

        for t in self.tables_locked(g) {
            let newest = t.is_newest();
            for s in t.slots {
                let i = match s.load() {
                    Contents::Item(i) => i,
                    Contents::Empty => continue,
                    Contents::Retired if !newest => continue,
                    Contents::Retired => return Err("cuckoo: a retired slot in the newest table"),
                    _ => return Err("cuckoo: a claim or mark with no writer"),
                };
                let key = key_of(&i);
                match t.probe(key, t.index(key)) {
                    Probe::Hit(f, _) if core::ptr::eq(f, s) => nr += 1,
                    Probe::Hit(..) => return Err("cuckoo: an item in two slots"),
                    Probe::Unstable => return Err("cuckoo: a claim or mark with no writer"),
                    Probe::Miss => return Err("cuckoo: an item in a slot it doesn't hash to"),
                }
                if self.tables_locked(g).any(|u| !core::ptr::eq(u.head, t.head) &&
                                                 matches!(u.probe(key, u.index(key)), Probe::Hit(..))) {
                    return Err("cuckoo: an item in two tables");
                }
            }
        }
        if nr != self.nr.load(Relaxed) {
            return Err("cuckoo: an item count that isn't the items");
        }
        Ok(nr)
    }
}

impl<I: CuckooItem, S, const W: usize, M: Mode> Drop for Cuckoo<I, S, W, M> {
    /// The oldest table is the RcuArray's to free; the newer ones linked from
    /// it are ours.
    fn drop(&mut self) {
        // SAFETY: &mut: no writer, and no reader
        let next = unsafe { self.tables.writer().get_head_locked() }
            .map_or(core::ptr::null_mut(), |(head, _)| head.next.load(Relaxed));
        // SAFETY: links of the oldest's, and nothing has them after this
        unsafe { drop_linked::<I>(next) }
    }
}

/// The tables linked from one, and each from the next, made ThinBoxes again
/// and dropped: freed a grace period on.
///
/// # Safety
/// @next is a link()'s, and nothing makes it, or what's linked from it, a
/// ThinBox again.
unsafe fn drop_linked<I: CuckooItem>(mut next: *mut RcuArrayHead<Head>) {
    while let Some(p) = NonNull::new(next) {
        let b = unsafe { TableBox::<I>::from_raw(p.cast()) };
        next = RcuArray::parts(&b).0.next.load(Relaxed);
    }
}
