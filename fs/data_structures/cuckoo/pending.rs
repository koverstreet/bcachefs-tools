// SPDX-License-Identifier: GPL-2.0

//! A set of things pending - to do, or being done - one under each key: what
//! accounting_zeroed has to delete, async btree ops, buckets copygc or a
//! discard has in flight. An item is in the set while its Pending is:
//! insert()ed, it's its caller's to hold; queue()d, the set's, for whoever
//! take()s or drain()s the queue; dropped, its key can go in again.
//!
//! An item is boxed beside its key, which the table points to, and the
//! Registration that takes it out. Other threads read a Shared table under
//! RCU, so its boxes are freed a grace period after they're out
//! (MaybeRcuAlloc); a Private table's go at once.
//!
//! A Pending borrows its set. One that has to go where a borrow can't - a
//! spawned task - is into_unbound(), its caller saying the set outlives it.

use core::cmp::Ordering;
use core::hash::Hash;
use core::marker::PhantomData;
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::NonNull;
use crate::data_structures::array_vec::ArrayVec;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::util::alloc::{AllocError, Vec};
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::rcu::{Detach, NothingToDetach};
use crate::util::siphash::SipHash13Key;
use pin_init::{pin_data, pin_init, PinInit};
use super::{Cuckoo, Entry, Mode, RegisterError, Registration, Shared};

pub trait PendingKey: Copy + Hash + Eq + Sync {}

impl<K: Copy + Hash + Eq + Sync> PendingKey for K {}

#[pin_data]
struct Item<K: PendingKey, T, M: Mode> {
    key:  K,
    reg:  Option<Registration<K, K, SipHash13Key, 2, M>>,
    #[pin]
    item: T,
}

impl<K: PendingKey, T, M: Mode> Detach for Item<K, T, M> {
    fn detach(&self) {
        if let Some(r) = &self.reg {
            r.detach();
        }
    }
}

impl<K, T, M> !NothingToDetach for Item<K, T, M> {}

type ItemBox<K, T, M> = MaybeRcuAlloc<Item<K, T, M>>;

pub struct Pending<'s, K: PendingKey, T = (), M: Mode = Shared> {
    b:    ItemBox<K, T, M>,
    _set: PhantomData<&'s ()>,
}

impl<K: PendingKey, T, M: Mode> Pending<'_, K, T, M> {
    fn new(b: ItemBox<K, T, M>) -> Self {
        Pending { b, _set: PhantomData }
    }

    pub fn key(&self) -> K {
        self.b.key
    }

    /// # Safety
    /// The set outlives it.
    pub unsafe fn into_unbound(self) -> Pending<'static, K, T, M> {
        Pending::new(self.b)
    }
}

impl<K: PendingKey, T, M: Mode> Deref for Pending<'_, K, T, M> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.b.item
    }
}

#[pin_data]
pub struct PendingSet<K: PendingKey, T = (), M: Mode = Shared> {
    // before the table, which its items are in: dropped first
    #[pin]
    queued: Locked<Mutex, Vec<ItemBox<K, T, M>>>,
    table:  Cuckoo<Entry<K>, SipHash13Key, 2, M>,
}

impl<K: PendingKey, T, M: Mode> PendingSet<K, T, M> {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self { queued <- new_lock!(Vec::new()), table: Cuckoo::default() })
    }

    pub fn contains(&self, key: &K) -> bool {
        self.table.contains(key)
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }

    /// See Cuckoo::make_room(): an insert grows the table under whatever
    /// locks its caller holds.
    pub fn make_room(&self) -> Result<(), AllocError> {
        self.table.make_room()
    }

    /// @item, boxed and in under @key - which the box doesn't outlive: a
    /// Pending's borrow of the set says so, or into_unbound()'s caller, or
    /// the queue, which goes before the table.
    fn insert_box<E>(&self, key: K, item: impl PinInit<T, E>) -> Result<ItemBox<K, T, M>, RegisterError>
    where RegisterError: From<E>
    {
        if self.table.contains(&key) {
            return Err(RegisterError::Exists);
        }
        let mut b = MaybeRcuAlloc::new(pin_init!(Item::<K, T, M> { key, reg: None, item <- item }? RegisterError))?;
        // SAFETY: @b's key is its own, unchanged while it's in; the box is
        // freed as Item says - its Registration's RCU member, for a Shared
        // table - so it's valid a grace period after it's out
        let reg = unsafe { Registration::register(&self.table, key, NonNull::from(&b.key)) }?;
        *b.as_pin_mut().project().reg = Some(reg);
        Ok(b)
    }

    /// Exists if @key's in already.
    pub fn insert<E>(&self, key: K, item: impl PinInit<T, E>) -> Result<Pending<'_, K, T, M>, RegisterError>
    where RegisterError: From<E>
    {
        Ok(Pending::new(self.insert_box(key, item)?))
    }

    /// @key queued with @item, unless it's in already.
    pub fn queue(&self, key: K, item: impl PinInit<T>) -> Result<(), AllocError> {
        match self.insert_box(key, item) {
            Ok(b)                      => self.queued.lock().push(b),
            Err(RegisterError::Exists) => Ok(()),
            Err(RegisterError::Alloc)  => Err(AllocError),
        }
    }

    pub fn with_queued<R>(&self, key: &K, f: impl FnOnce(Pin<&mut T>) -> R) -> Option<R> {
        self.queued.lock().iter_mut().find(|b| b.key == *key).map(|b| f(b.as_pin_mut().project().item))
    }

    pub fn sort_queued_by(&self, mut cmp: impl FnMut(&T, &T) -> Ordering) {
        self.queued.lock().sort_unstable_by(|a, b| cmp(&a.item, &b.item))
    }

    pub fn take(&self) -> impl Iterator<Item = Pending<'_, K, T, M>> {
        self.queued.lock().take().into_iter().map(Pending::new)
    }

    /// The queue's keys, @N at a time, each out of the set before @f sees it
    /// - one queued again meanwhile is taken again: stopped by @f's first
    /// error, the rest dropped. Then room's made for what's queued next.
    pub fn drain<const N: usize, E>(&self, mut f: impl FnMut(&[K]) -> Result<(), E>) -> Result<(), E> {
        let mut taken = self.take();
        let ret = loop {
            let batch: ArrayVec<K, N> = taken.by_ref().take(N).map(|p| p.key()).collect();
            if batch.is_empty() {
                break Ok(());
            }
            if let Err(e) = f(&batch) {
                break Err(e);
            }
        };
        drop(taken);
        let _ = self.make_room();
        ret
    }

    pub fn queue_is_empty(&self) -> bool {
        self.queued.lock().is_empty()
    }
}
