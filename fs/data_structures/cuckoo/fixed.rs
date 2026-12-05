// SPDX-License-Identifier: GPL-2.0

//! One table: 2^bits slots, and the seeds its keys' slots are hashed by - the
//! cuckoo itself. A Cuckoo is a chain of them, each rehashed into the next as
//! it grows (table.rs); a CuckooFixed is one, its slots inline, that never
//! grows.
//!
//! # Terms
//!
//! - **Slot**: one atomic word, read as Contents: empty; claimed - empty, and a
//!   writer's to store into; retired - drained, and nothing goes in it again;
//!   an item (CuckooItem); or an item marked unstable, a writer's. The mark is
//!   the word's low bit.
//! - **A key's slots**: one per way. The hash is keyed by the table's seeds.
//!   Slot 0 is the hash's top bits, slot 1 its bottom bits - or, past 2^32
//!   slots, where one hash hasn't the bits for two, a second hash's, keyed by
//!   the first seed's complement. Slot 2, for three ways, comes from its own
//!   hash, keyed by the third seed. Two of a key's slots can be the
//!   same slot: it has one fewer. The slots are as independent as the hash's
//!   bits: S must spread every key bit into all 64 of them, as SipHash and
//!   GoldenRatio do - a multiply alone doesn't, and two ways then fail inserts
//!   at a fraction of the load limit, the rehash each failure brings a bigger
//!   table that fails sooner. An item is always in one of its key's slots.
//! - **Chain**: for an insert whose item's slots are all full, a path of slots
//!   from one of them to an empty one. Each next slot is another of the
//!   previous slot's occupant's slots: an empty one if it has one, else the
//!   last not already on the chain. At most MAX_KICKS moves.
//! - **Claimed chain**: one a writer holds - its empty end claimed, then each
//!   item on it marked, from the end back, each by a cmpxchg against what the
//!   chain found there - so no other writer changes it - and checked, marked,
//!   to hash to where they move. Its items are moved from the empty end by
//!   plain stores, each move counted (the table's moves) between filling its
//!   new slot and overwriting its old.
//! - **Settle**: an insert's last step, its item stored marked in the slot its
//!   claimed chain freed, and a SeqCst fence past: withdrawn if its key's in
//!   another of its slots - found by a scan no move ran during, as a lookup's
//!   probe is; else unmarked. A marked key is waited out by the key's slot 0,
//!   which wins. A Cuckoo settles against each of its tables; a CuckooFixed
//!   whose keys are UNIQUE doesn't settle.
//!
//! # Lookups
//!
//! A lookup loads each of the key's slots once and compares its key - the
//! item's, or its entry's, which doesn't change while the entry is in a table
//! and stays valid a grace period after it's out (Entry::new()). An unmarked
//! item is one that's in: a hit returns it. A miss is the answer if the probe
//! met nothing unstable, a claim or a mark being waited out, and no move ran
//! during it: one that missed an item moved under it, its new slot read before
//! the fill and its old one after the overwrite, sees the move count change.

use core::hash::Hash;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst}};
use crate::data_structures::array_vec::ArrayVec;
use crate::data_structures::cuckoo::{Contents, CuckooHasher, CuckooItem, Entry, Equivalent, Faults};
use crate::os::kernel::random_u64;
use crate::os::percpu::CpuGuard;
use crate::util::rcu::{read_lock, ReadGuard};
use crate::util::siphash::SipHash13Key;
use pin_init::{init, init_array_from_fn, Init};

const MAX_KICKS: usize = 16;

pub(super) type Seeds = [u64; 3];

pub(super) fn key_slots<const W: usize, S: CuckooHasher, K: ?Sized + Hash>((seeds, bits): (Seeds, u32), key: &K) -> [usize; W] {
    const { assert!(W == 2 || W == 3, "cuckoo: two ways or three") };
    let hash = |k0| S::from([k0, seeds[1]]).hash_one(key);
    // the trailing zeros of a table's size, never 0
    invariant!(bits < usize::BITS);
    let mask = (1usize << bits) - 1;
    let top = |h: u64| h.wrapping_shr(64 - bits) as usize & mask;
    let h = hash(seeds[0]);
    core::array::from_fn(|w| match w {
        0 => top(h),
        1 if bits <= 32 => h as usize & mask,
        1 => top(hash(!seeds[0])),
        _ => top(hash(seeds[2])),
    })
}

pub(super) fn key_of<I: CuckooItem>(item: &I) -> &I::Target {
    // SAFETY: an item's one a writer is putting in, or one read from a slot
    // in a read-side section: live
    unsafe { item.target() }
}

#[repr(transparent)]
#[derive(zerocopy_derive::FromZeros)]
pub(super) struct Slot<I: CuckooItem>(I::Atomic);

impl<I: CuckooItem> Slot<I> {
    fn empty() -> Self {
        zerocopy::FromZeros::new_zeroed()
    }

    pub(super) fn load(&self) -> Contents<I> {
        I::load(&self.0, Acquire)
    }

    pub(super) fn store(&self, v: Contents<I>) {
        I::store(&self.0, v, Release)
    }

    pub(super) fn cas(&self, current: Contents<I>, new: Contents<I>) -> bool {
        I::compare_exchange(&self.0, current, new, AcqRel, Acquire).is_ok()
    }

    pub(super) fn is_empty(&self) -> bool {
        matches!(self.load(), Contents::Empty)
    }
}

/// Why an item didn't go in a table.
pub(super) enum NotIn {
    NoChain,
    /// Another writer's claim or mark on the chain, or a change since it was
    /// found: let go of, waited out, and tried again.
    Busy,
    /// A drain has been through it: the item goes in a newer table.
    Retired,
}

/// What a probe of a key's slots found.
pub(super) enum Probe<'a, I: CuckooItem> {
    Hit(&'a Slot<I>, I),
    /// A claim or a mark among them: what it settles to may be the key.
    Unstable,
    Miss,
}

/// From an item's slot to an empty one: the occupied slots, with the item seen
/// in each, and the empty one at the end.
struct Chain<I> {
    steps: ArrayVec<(usize, I), MAX_KICKS>,
    end:   usize,
}

/// Another of an item's key found, by an insert of it.
enum Rival {
    In,
    Marked,
}

/// A table's own, but for its slots: the seeds its keys' slots are hashed by,
/// and the items moved along its claimed chains, ever - read only by a lookup
/// that misses.
pub(super) struct Core {
    pub(super) seeds: Seeds,
    moves:            AtomicU64,
}

impl Core {
    pub(super) fn new(seeds: Seeds) -> Self {
        Self { seeds, moves: AtomicU64::new(0) }
    }

    pub(super) fn moves(&self) -> u64 {
        self.moves.load(Relaxed)
    }
}

/// A view of one table, held in a read-side section, so that the items it
/// reads are live.
pub(super) struct Table<'a, I: CuckooItem, S, const W: usize> {
    pub(super) core:   &'a Core,
    pub(super) slots:  &'a [Slot<I>],
    pub(super) faults: &'a Faults,
    hash:              PhantomData<fn() -> S>,
}

impl<I: CuckooItem, S, const W: usize> Clone for Table<'_, I, S, W> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I: CuckooItem, S, const W: usize> Copy for Table<'_, I, S, W> {}

impl<'a, I: CuckooItem, S: CuckooHasher, const W: usize> Table<'a, I, S, W> {
    pub(super) fn new(core: &'a Core, slots: &'a [Slot<I>], faults: &'a Faults) -> Self {
        Self { core, slots, faults, hash: PhantomData }
    }

    pub(super) fn bits(&self) -> u32 {
        self.slots.len().trailing_zeros()
    }

    pub(super) fn index<K: ?Sized + Hash>(&self, key: &K) -> [usize; W] {
        key_slots::<W, S, K>((self.core.seeds, self.bits()), key)
    }

    /// Slot @i: an index() of some key, masked to the table's size.
    fn slot(&self, i: usize) -> &'a Slot<I> {
        invariant!(i < self.slots.len());
        &self.slots[i]
    }

    pub(super) fn probe<Q: ?Sized + Equivalent<I::Target>>(&self, key: &Q, slots: [usize; W]) -> Probe<'a, I> {
        let mut unstable = false;
        for i in slots {
            self.faults.read_window();
            let Some(s) = self.slots.get(i) else { continue };
            match s.load() {
                Contents::Item(it) if key.equivalent(key_of(&it)) => return Probe::Hit(s, it),
                Contents::Claimed | Contents::Unstable(_) => unstable = true,
                _ => {}
            }
        }
        if unstable { Probe::Unstable } else { Probe::Miss }
    }

    /// What @scan finds, by a scan no move ran during: one that missed what it
    /// looked for moved under it - its new slot read before the fill, its old
    /// after the overwrite - sees the move count change, and scans again.
    fn unmoved<R>(&self, mut scan: impl FnMut() -> Option<R>) -> Option<R> {
        loop {
            let moves = self.core.moves.load(Acquire);
            if let Some(r) = scan() {
                return Some(r);
            }
            fence(Acquire);
            if self.core.moves.load(Relaxed) == moves {
                return None;
            }
            saw!(self.faults, retry);
        }
    }

    /// @key's slot and item, by a probe of @slots that met nothing unstable,
    /// and no move ran during.
    pub(super) fn find<Q: ?Sized + Equivalent<I::Target>>(&self, key: &Q, slots: [usize; W]) -> Option<(&'a Slot<I>, I)> {
        self.unmoved(|| loop {
            match self.probe(key, slots) {
                Probe::Hit(s, i) => break Some((s, i)),
                Probe::Unstable => {
                    saw!(self.faults, unstable);
                    core::hint::spin_loop();
                }
                Probe::Miss => break None,
            }
        })
    }

    /// A chain for @key, into @chain: made where it's used, not returned - one
    /// returned is a copy of it in the caller's frame.
    fn find_path(&self, key: &I::Target, chain: &mut Chain<I>) -> Result<(), NotIn> {
        let own = self.index(key);
        if let Some(i) = own.into_iter().find(|&i| self.slot(i).is_empty()) {
            chain.steps.clear();
            chain.end = i;
            return Ok(());
        }
        own.into_iter().map(|start| self.walk(start, chain))
            .find(|r| !matches!(r, Err(NotIn::NoChain)))
            .unwrap_or(Err(NotIn::NoChain))
    }

    fn walk(&self, mut s: usize, chain: &mut Chain<I>) -> Result<(), NotIn> {
        let steps = &mut chain.steps;
        steps.clear();

        loop {
            let item = match self.slot(s).load() {
                Contents::Empty => {
                    chain.end = s;
                    return Ok(());
                }
                Contents::Retired => return Err(NotIn::Retired),
                Contents::Claimed | Contents::Unstable(_) => return Err(NotIn::Busy),
                Contents::Item(i) => i,
            };
            steps.try_push((s, item)).map_err(|_| NotIn::NoChain)?;

            let on_chain = |o: usize| steps.iter().any(|&(c, _)| c == o);
            let others = self.index(key_of(&item)).into_iter().filter(|&o| !on_chain(o));
            let empty = others.clone().find(|&o| self.slot(o).is_empty());
            s = empty.or_else(|| others.last()).ok_or(NotIn::NoChain)?;
        }
    }

    /// A slot for @key, freed to store into, and the CPU held for the store:
    /// find_path(), then claim_room(). Out of line, as a chain is a few hundred
    /// bytes, and an insert may be deep in a stack - under a btree lock wait,
    /// say.
    #[inline(never)]
    pub(super) fn claim_path(&self, key: &I::Target) -> Result<(&'a Slot<I>, CpuGuard), NotIn> {
        let mut chain = Chain { steps: ArrayVec::new(), end: 0 };
        self.find_path(key, &mut chain)?;
        self.faults.move_window();
        let cpu = CpuGuard::new();
        Ok((self.claim_room(&chain)?, cpu))
    }

    /// @chain's first slot, freed to store into: the empty end claimed, then
    /// each item marked, from the end back, and the items moved along - each
    /// store to a slot @chain claimed, so plain. The caller's preemption is
    /// off from here to its store. Busy, with every claim let go, if anything
    /// on @chain changed since it was found.
    fn claim_room(&self, chain: &Chain<I>) -> Result<&'a Slot<I>, NotIn> {
        let end = self.slot(chain.end);
        if !end.cas(Contents::Empty, Contents::Claimed) {
            saw!(self.faults, busy);
            return Err(NotIn::Busy);
        }
        for (n, &(c, x)) in chain.steps.iter().enumerate().rev() {
            self.faults.move_window();
            if !self.slot(c).cas(Contents::Item(x), Contents::Unstable(x)) {
                for &(c, x) in &chain.steps[n + 1..] {
                    self.slot(c).store(Contents::Item(x));
                }
                end.store(Contents::Empty);
                saw!(self.faults, busy);
                return Err(NotIn::Busy);
            }
        }

        // marked, an item can't be removed, so its key is what it moves by:
        // one that left and came back between the walk and its mark, its
        // memory reused under another key, may not hash to where the walk
        // would move it
        let to_of = |n: usize| chain.steps.get(n + 1).map_or(chain.end, |&(c, _)| c);
        if chain.steps.iter().enumerate().any(|(n, (_, x))| !self.index(key_of(x)).contains(&to_of(n))) {
            for &(c, x) in &chain.steps {
                self.slot(c).store(Contents::Item(x));
            }
            end.store(Contents::Empty);
            saw!(self.faults, busy);
            return Err(NotIn::Busy);
        }

        let mut to = end;
        for &(c, x) in chain.steps.iter().rev() {
            to.store(Contents::Item(x));
            self.faults.move_window();
            self.core.moves.fetch_add(1, Release);
            saw!(self.faults, moved);
            self.faults.move_window();
            to = self.slot(c);
        }
        Ok(to)
    }

    /// @key in one of its slots here other than @but, by a scan no move ran
    /// during.
    fn rival(&self, key: &I::Target, but: *const Slot<I>) -> Option<Rival> {
        self.unmoved(|| {
            let mut marked = false;
            for o in self.index(key).into_iter().map(|i| self.slot(i)).filter(|&o| !core::ptr::eq(o, but)) {
                match o.load() {
                    Contents::Item(x) if key_of(&x) == key => return Some(Rival::In),
                    Contents::Unstable(x) if key_of(&x) == key => marked = true,
                    _ => {}
                }
            }
            marked.then_some(Rival::Marked)
        })
    }
}

/// @s, one of @item's slots in @t, holds it marked, and a SeqCst fence is
/// past: the mark cleared, and true - or @s emptied, and false, if @stale(),
/// or @item's key is in one of @tables() - oldest to @t - or another of its
/// slots in @t. A marked one in an older table is waited out, as is one in @t
/// if @s is the key's slot 0, which wins.
pub(super) fn settle<'a, I: CuckooItem, S: CuckooHasher, const W: usize, T>(t: &Table<'a, I, S, W>,
        tables: impl Fn() -> T, stale: impl Fn() -> bool, s: &Slot<I>, item: I) -> bool
where
    T: Iterator<Item = Table<'a, I, S, W>>,
{
    let key = key_of(&item);
    let first = core::ptr::eq(s, t.slot(t.index(key)[0]));

    let withdraw = || {
        s.store(Contents::Empty);
        false
    };

    loop {
        if stale() {
            saw!(t.faults, stale);
            return withdraw();
        }
        // oldest to @t, and no further: waits go from newer to older, never
        // back
        let mut wait = false;
        for u in tables() {
            let own = core::ptr::eq(u.core, t.core);
            let lost = match u.rival(key, s) {
                Some(Rival::In) => true,
                Some(Rival::Marked) if own && !first => true,
                Some(Rival::Marked) => {
                    wait = true;
                    false
                }
                None => false,
            };
            if lost {
                saw!(t.faults, withdrawn);
                return withdraw();
            }
            if own {
                break;
            }
        }
        if !wait {
            s.store(Contents::Item(item));
            return true;
        }
        core::hint::spin_loop();
    }
}

/// No slot for an insert: its key's slots, and every chain from them, full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRoom;

/// A cuckoo table of @N slots, a power of two, that's never rehashed: no
/// count, no rehash lock, and no buffer to load - its slots are inline. An
/// insert finds room or says there's none: sized well past what it holds, it
/// always finds room, and rarely moves anything.
///
/// @UNIQUE: each key has one inserter - a task's own id, say - so inserts of
/// a key never race. An insert then doesn't look for its key first, and
/// stores its item unmarked, with no settle: two of one key would both go in.
pub struct CuckooFixed<I: CuckooItem, const N: usize, S = SipHash13Key, const W: usize = 2, const UNIQUE: bool = false> {
    core:   Core,
    slots:  [Slot<I>; N],
    faults: Faults,
    hash:   PhantomData<fn() -> S>,
}

impl<I: CuckooItem, const N: usize, S: CuckooHasher, const W: usize, const UNIQUE: bool> CuckooFixed<I, N, S, W, UNIQUE> {
    /// Empty, its seeds random.
    pub fn new() -> impl Init<Self> {
        const { assert!(N.is_power_of_two() && N >= 4, "cuckoo: a fixed table's slots, a power of two") };
        init!(Self {
            core:   Core::new(core::array::from_fn(|_| random_u64())),
            slots   <- init_array_from_fn(|_| Slot::empty()),
            faults: Faults::default(),
            hash:   PhantomData,
        })
    }

    fn table(&self) -> Table<'_, I, S, W> {
        Table::new(&self.core, &self.slots, &self.faults)
    }

    /// @item, if nothing has its key: else what does, as the error, and @item
    /// isn't in. NoRoom if it can't be placed.
    // not inlined: the DIO path registers its mapping in the frame it pins user
    // pages under, and pinning can fault into the filesystem
    #[inline(never)]
    pub fn insert_new(&self, item: I) -> Result<Result<(), I>, NoRoom> {
        assert!(item.storable(), "cuckoo: an item that can't be in a table");
        let key = key_of(&item);
        let _rcu = read_lock();
        let t = self.table();

        loop {
            if !UNIQUE && let Some((_, old)) = t.find(key, t.index(key)) {
                return Ok(Err(old));
            }
            let (s, _cpu) = match t.claim_path(key) {
                Ok(claimed) => claimed,
                Err(NotIn::NoChain) => return Err(NoRoom),
                Err(NotIn::Busy) => {
                    core::hint::spin_loop();
                    continue;
                }
                Err(NotIn::Retired) => unreachable!("cuckoo: a fixed table's slot retired"),
            };
            if UNIQUE {
                s.store(Contents::Item(item));
                return Ok(Ok(()));
            }
            s.store(Contents::Unstable(item));
            self.faults.move_window();
            fence(SeqCst);
            if settle(&t, || core::iter::once(t), || false, s, item) {
                return Ok(Ok(()));
            }
        }
    }
}

impl<E: Hash + Eq + Sync, const N: usize, S: CuckooHasher, const W: usize, const UNIQUE: bool>
    CuckooFixed<Entry<E>, N, S, W, UNIQUE>
{
    /// @key's entry, for as long as @g's read-side section.
    pub fn get_entry<'g, Q: ?Sized + Hash + Equivalent<E>>(&self, key: &Q, g: &'g ReadGuard) -> Option<&'g E> {
        let t = self.table();
        t.find(key, t.index(key)).map(|(_, e)| e.read(g))
    }
}

#[cfg(kernel)]
impl<E: Hash + Eq + Sync, const N: usize, S: CuckooHasher, const W: usize> CuckooFixed<Entry<E>, N, S, W, true> {
    /// @e in, under its key, till the Registered is dropped: NoRoom if it
    /// can't be placed. @e is RCU-freed - !FreeAnytime, a build error if not,
    /// as RcuPtr::publish() checks - so a reader that met it in a slot can
    /// still read it a grace period after it's out.
    pub fn register<'a>(&'a self, e: &'a E) -> Result<Registered<'a, E, N, S, W>, NoRoom>
    where
        E: crate::util::maybe_rcu_alloc::RcuFreeing,
    {
        E::assert_rcu_freed();
        // RCU-freed, and out before the borrow ends: the Registered's drop
        let item = unsafe { Entry::new(NonNull::from(e)) };
        // UNIQUE: never in already
        let _ = self.insert_new(item)?;
        Ok(Registered { table: self, e })
    }
}

/// An entry in a CuckooFixed whose keys are UNIQUE, from register() till
/// this is dropped.
pub struct Registered<'a, E: Hash + Eq + Sync, const N: usize, S: CuckooHasher, const W: usize> {
    table: &'a CuckooFixed<Entry<E>, N, S, W, true>,
    e:     &'a E,
}

impl<E: Hash + Eq + Sync, const N: usize, S: CuckooHasher, const W: usize> Drop for Registered<'_, E, N, S, W> {
    fn drop(&mut self) {
        let p = NonNull::from(self.e);
        let _rcu = read_lock();
        let t = self.table.table();
        loop {
            let (s, i) = t.find(self.e, t.index(self.e)).filter(|(_, i)| i.as_ptr() == p)
                .expect("cuckoo: a registered entry not under its key - its key changed while it was in");
            if s.cas(Contents::Item(i), Contents::Empty) {
                return;
            }
        }
    }
}
