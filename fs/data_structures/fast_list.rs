// SPDX-License-Identifier: GPL-2.0

//! Fast, unordered lists - add, remove and walk, all lockless: a slot each,
//! in a radix tree of item pointers. Slot numbers come from an IDA through a
//! per-CPU cache of free ones, so only refilling or spilling a cache takes
//! the IDA's lock.
//!
//! An item's place on a list is a field of it, a Listed: what goes on the
//! list is what it's in, and it's off by its Listed. A slot can be had before
//! its item - get_slot(), given to Listed::reserved() - to take the
//! allocation failure early, and filled where failing isn't an option:
//! publish(). Slot 0 is never handed out: an index of 0 is no slot, which
//! remove() ignores.
//!
//! A cache is changed with interrupts off - an IrqGuard - as items come off
//! in bio completions. It holds 31: a refill gets up to 16, and a full one
//! spills 16 back. A refill allocates with interrupts on, so the cache may
//! have been refilled meanwhile: what doesn't fit goes back to the IDA, and
//! the cache, full, has a slot to give.
//!
//! A slot is an RcuPtr: set() publishes the item - a build error unless it's
//! freed a grace period on, as its Listed makes it - and remove() takes it
//! out. The walk is items_from(): under RCU, the slots read as they change,
//! the items had for the read lock.

use core::iter;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ops::Deref;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed};
use crate::data_structures::{array_vec::ArrayVec, genradix::{self, SharedGenRadix}, ida::Ida};
use crate::util::errno::Errno;
use crate::locking::Published;
use crate::os::percpu::{IrqGuard, PerCpu};
use crate::util::{alloc::AllocError, maybe_rcu_alloc::RcuFreeing, place::{Contained, Placed},
    rcu::{Detach, DetachMember, FreeAnytime, ReadGuard, RcuPtr, RcuPtrWriter}};
use crate::warn_on;
use cstruct_macros::{MaybeZeroable, NonZeroWord};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit, Zeroable};

#[repr(C)]
#[pin_data(PinnedDrop)]
#[derive(MaybeZeroable)]
pub struct FastList<T> {
    /* the items, by slot: allocated by any CPU at once */
    items: SharedGenRadix<Item<T>>,
    #[pin]
    slots_allocated: Ida,
    buffer: PerCpu<Cache>,
}

/// A listed item, as its slot holds it: made by its Listed alone, of what
/// it's placed in.
#[repr(transparent)]
#[derive(NonZeroWord)]
struct ItemPtr<T>(NonNull<T>);

// a pointer, as an AtomicPtr is: what's reached through it is items_from()'s
// to say - T: Sync - or its unguarded caller's
unsafe impl<T> Send for ItemPtr<T> {}
unsafe impl<T> Sync for ItemPtr<T> {}

impl<T> Deref for ItemPtr<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // what a Listed's in: freed a grace period after it's out of its slot
        unsafe { self.0.as_ref() }
    }
}

/// A slot's item: other CPUs change it as it's read.
#[repr(transparent)]
struct Item<T>(Published<RcuPtr<ItemPtr<T>>>);

// zeroed is None, no item
unsafe impl<T> Zeroable for Item<T> {}

// genradix_entry!()'s, which can't size a generic leaf: every Item is a pointer
impl<T> genradix::Entry for Item<T> {
    type Leaf = [Item<T>; genradix::NODE_SIZE / size_of::<NonNull<()>>()];
}

/// What a refill gets, and a full cache spills: half of it.
const BATCH: usize = 16;

/// A CPU's cache of free slots: with its count, 128 bytes.
struct Cache(ArrayVec<u32, 31>);

// SAFETY: zeroed is empty - an ArrayVec is its length and its elements'
// MaybeUninits
unsafe impl Zeroable for Cache {}

impl<T> FastList<T> {
    /// @f on this CPU's cache, interrupts off.
    fn with_cache<R>(&self, f: impl FnOnce(&mut ArrayVec<u32, 31>) -> R) -> R {
        let irq = IrqGuard::new();
        // SAFETY: only this CPU's own uses touch its copy, which interrupts
        // off keeps to this one
        f(&mut unsafe { self.buffer.this_cpu(&irq).as_mut() }.0)
    }

    fn free_slots(&self, idxs: impl IntoIterator<Item = u32>) {
        for idx in idxs {
            self.slots_allocated.free(idx);
        }
    }

    /// @idx's slot, to write: its index is one Listed's alone, and get_idx()
    /// allocated its node.
    fn slot(&self, idx: u32) -> &RcuPtrWriter<ItemPtr<T>> {
        let slot = &self.items.get(idx as usize).expect("a fast_list slot get_idx() didn't allocate").0;
        unsafe { slot.writer() }
    }

    /// The items from slot @idx on, with their slots. Other CPUs change the
    /// slots as it's read: each is read once.
    pub fn items_from<'g>(&'g self, idx: usize, rcu: &'g ReadGuard) -> impl Iterator<Item = (usize, &'g T)> + 'g
    where
        T: Sync,
    {
        self.items.iter_from(idx).filter_map(move |(i, slot)| slot.0.read(rcu).map(|item| (i, item)))
    }

    /// items_from(), for items kept by something besides RCU, or read by
    /// what T being Sync doesn't say.
    ///
    /// # Safety
    /// What's listed stays valid while it's used - its owner's lifetime,
    /// another grace period's read lock - and isn't written as it's read.
    pub unsafe fn items_from_unguarded(&self, idx: usize) -> impl Iterator<Item = (usize, &T)> {
        self.items.iter_from(idx).filter_map(|(i, slot)| unsafe { slot.0.unguarded() }.map(|item| (i, item)))
    }

    /// A new slot from the IDA, its radix node allocated.
    fn alloc_idx(&self) -> Option<u32> {
        let idx = self.slots_allocated.alloc_range(1, i32::MAX as u32).ok()?;
        if self.items.prealloc(idx as usize).is_err() {
            self.free_slots([idx]);
            return None;
        }
        Some(idx)
    }

    /// A slot for an item to be set later, its allocation failing now if it's
    /// to fail - as the caller's memalloc scope allows.
    pub fn get_slot(&self) -> Result<Slot<'_, T>, AllocError> {
        Ok(Slot { list: self, idx: self.get_idx()? })
    }

    fn get_idx(&self) -> Result<u32, AllocError> {
        if let Some(idx) = self.with_cache(|lp| lp.pop()) {
            return Ok(idx);
        }

        let mut got: ArrayVec<u32, BATCH> = iter::from_fn(|| self.alloc_idx()).take(BATCH).collect();
        let idx = self.with_cache(|lp| {
            let fit = got.len().min(lp.remaining_capacity());
            lp.extend(got.drain(got.len() - fit..));
            lp.pop()
        });
        // what didn't fit - the cache was refilled meanwhile - goes back
        self.free_slots(got);
        idx.ok_or(AllocError)
    }

    /// Gives back a slot get_idx() handed out, never set.
    fn put_idx(&self, idx: u32) {
        if idx == 0 {
            return;
        }

        let spill = self.with_cache(|lp| {
            let spill: ArrayVec<u32, BATCH> =
                if lp.is_full() { lp.drain(lp.len() - BATCH..).collect() } else { ArrayVec::new() };
            lp.push(idx);
            spill
        });
        self.free_slots(spill);
    }

    /// Empties slot @idx, and gives it back.
    fn remove(&self, idx: u32) {
        if idx == 0 {
            return;
        }
        self.slot(idx).take();
        self.put_idx(idx);
    }

    pub fn new() -> impl PinInit<Self, Errno> {
        pin_init!(Self {
            items: SharedGenRadix::new(),
            slots_allocated <- Ida::new(),
            buffer: PerCpu::alloc()?,
        }? Errno)
    }

    /// Made: a static's is zeroed until it's made in place.
    pub fn is_made(&self) -> bool {
        self.buffer.allocated()
    }
}

/// Every item should be off it.
#[pinned_drop]
impl<T> PinnedDrop for FastList<T> {
    fn drop(self: Pin<&mut Self>) {
        // SAFETY: no CPU's using it
        for lp in self.buffer.get().cpus() {
            self.free_slots(unsafe { lp.as_mut() }.0.drain(..));
        }

        // a slot still allocated is an item still on the list
        warn_on!(self.slots_allocated.find_first().is_some());

        unsafe { self.items.free() };
    }
}

/// A slot had before its item, empty: given back if it's dropped so.
#[must_use = "a slot dropped is given back"]
pub struct Slot<'l, T> {
    list: &'l FastList<T>,
    idx:  u32,
}

impl<T> Slot<'_, T> {
    /// Its index, the slot kept, for a Listed to publish() or remove() by.
    fn into_idx(self) -> u32 {
        ManuallyDrop::new(self).idx
    }
}

impl<T> Drop for Slot<'_, T> {
    fn drop(&mut self) {
        self.list.put_idx(self.idx)
    }
}

/// An item's place on a list: a field of it, placed, so what goes on the list
/// is what it's in - which it makes !FreeAnytime. Off by unlist(), or as
/// what it's in is freed: by its Detach, before the grace period, else its
/// drop.
pub struct Listed<T> {
    list:    AtomicPtr<FastList<T>>,
    /* 0: not listed */
    idx:     AtomicU32,
    _detach: DetachMember,
}

impl<T> !FreeAnytime for Listed<T> {}

impl<T> Listed<T> {
    /// On no list.
    pub const fn none() -> Self {
        Listed { list: AtomicPtr::new(null_mut()), idx: AtomicU32::new(0), _detach: DetachMember }
    }

    /// In @slot, had before what it's placed in was made: on its list once
    /// publish()ed.
    ///
    /// # Safety
    /// @slot's list outlives what this is placed in.
    pub unsafe fn reserved(slot: Slot<'_, T>) -> Self {
        let l = Self::none();
        l.reserve(slot);
        l
    }

    fn reserve(&self, slot: Slot<'_, T>) {
        self.list.store(core::ptr::from_ref(slot.list).cast_mut(), Relaxed);
        self.idx.store(slot.into_idx(), Relaxed);
    }

    pub fn is_listed(&self) -> bool {
        self.idx.load(Relaxed) != 0
    }

    /// Off its list, if it's on one - its slot given back, published or not.
    pub fn unlist(&self) {
        let idx = self.idx.swap(0, Relaxed);
        if idx != 0 {
            unsafe { &*self.list.load(Relaxed) }.remove(idx);
        }
    }
}

impl<T, A> Placed<Listed<T>, A> {
    /// What it's placed in, on @list.
    ///
    /// # Safety
    /// @list outlives what it's placed in.
    pub unsafe fn list(&self, list: &FastList<T>) -> Result<(), AllocError>
    where
        Self: Contained<Parent = T>,
        T: RcuFreeing,
    {
        assert!(!self.is_listed(), "listing an item already on a list");
        self.reserve(list.get_slot()?);
        self.publish();
        Ok(())
    }

    /// What it's placed in, in the slot reserved() had for it.
    pub fn publish(&self)
    where
        Self: Contained<Parent = T>,
        T: RcuFreeing,
    {
        let idx = self.idx.load(Relaxed);
        assert!(idx != 0, "publishing a list item with no slot");
        unsafe { &*self.list.load(Relaxed) }.slot(idx).publish(ItemPtr(NonNull::from(self.container())));
    }
}

impl<T> Detach for Listed<T> {
    fn detach(&self) {
        self.unlist();
    }
}

impl<T> Drop for Listed<T> {
    fn drop(&mut self) {
        self.unlist();
    }
}
