// SPDX-License-Identifier: GPL-2.0

//! A cuckoo map that owns its entries, boxed in a vector beside the table,
//! and can be walked: the walk is the vector's, as an insert moves items
//! between slots, so a walk of the slots alongside one can miss an item.
//!
//! Entries are only added, and freed with the map: a lookup borrows one for
//! as long as the map, and a walk misses nothing that was in when it began.
//! The vector's lock is held only inside these methods - for an insert, and
//! a walk's step - so it nests inside anything.

use core::hash::Hash;
use core::pin::Pin;
use core::ptr::NonNull;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::util::alloc::{kbox_pin_init, AllocError, KBox, Vec};
use crate::util::rcu::FreeAnytime;
use pin_init::{pin_data, pin_init, PinInit};
use super::{Cuckoo, Entry, Equivalent};

#[pin_data]
pub struct IterableCuckoo<E: Hash + Eq + Sync> {
    #[pin]
    entries: Locked<Mutex, Vec<Pin<KBox<E>>>>,
    index:   Cuckoo<Entry<E>>,
}

impl<E: Hash + Eq + Sync + FreeAnytime> IterableCuckoo<E> {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self { entries <- new_lock!(Vec::new()), index: Cuckoo::default() })
    }

    pub fn get<Q: ?Sized + Hash + Equivalent<E>>(&self, key: &Q) -> Option<&E> {
        self.index.get(key).map(|e| self.entry(e.as_ptr()))
    }

    /// @key's entry, or @init's, put in: an entry with @key.
    pub fn get_or_insert<Q, Er>(&self, key: &Q, init: impl PinInit<E, Er>) -> Result<&E, Er>
    where Q: ?Sized + Hash + Equivalent<E>, Er: From<AllocError>
    {
        if let Some(e) = self.get(key) {
            return Ok(e);
        }
        let mut entries = self.entries.lock();
        if let Some(e) = self.get(key) {
            return Ok(e);
        }

        let e = kbox_pin_init(init)?;
        assert!(key.equivalent(&e), "an iterable cuckoo's new entry, with another key than its lookup's");
        let p = NonNull::from(&*e);
        entries.push(e)?;

        match self.index.insert_new(unsafe { Entry::new(p) }) {
            Ok(Ok(())) => Ok(self.entry(p)),
            Ok(Err(_)) => panic!("an iterable cuckoo's key, put in twice under its lock"),
            Err(err) => {
                entries.pop();
                Err(err.into())
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &E> {
        (0..).map_while(|i| self.entries.lock().get(i).map(|e| self.entry(NonNull::from(&**e))))
    }

    /// One of its entries, by a pointer to it.
    fn entry(&self, e: NonNull<E>) -> &E {
        unsafe { e.as_ref() }
    }
}
