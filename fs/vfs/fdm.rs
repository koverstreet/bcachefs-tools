// SPDX-License-Identifier: GPL-2.0

//! The faults-disabled-mapping table: the DIO write path's side, which sets a
//! task's mapping while it pins user pages, and the page fault handler's,
//! which reads it.
//!
//! Replaces the per-task faults_disabled_mapping field (removed in 7.0)
//! with a table in bch_fs, keyed by task. Used to prevent deadlock
//! when the page fault handler is invoked for a mapping that is already
//! being written to by the current task (DIO path).
//!
//! A CuckooFixed, its keys UNIQUE - a task inserts and removes only its own -
//! and sized well past the DIO writes in flight, so an insert all but always
//! finds room: when it doesn't, it waits for a remove.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use crate::data_structures::cuckoo::{CuckooFixed, Entry, Registered};
use crate::os::kernel::current_id;
use crate::util::{futex::RareWaitEventCount, rcu::{read_lock, FreeAnytime, ReadGuard}, siphash::SipHash13Key, sleep::Sleep};
use pin_init::Init;

use super::folio::Mapping;

const FDM_SLOTS: usize = 512;

/// A DIO write's mapping, its page faults disabled while its task pins user
/// pages: the DIO's own, set() for each pin. The task is the key, set as it
/// goes in - a DIO's pins may run in its caller and in workers - and read by
/// value, as other tasks' probes may still be comparing it.
pub struct FdmEntry {
    task:          AtomicUsize,
    mapping:       Mapping,
    dropped_locks: AtomicBool,
}

/* other tasks' probes may read it a grace period after it's out */
impl !FreeAnytime for FdmEntry {}

crate::keyed_by_value!(FdmEntry, |e| e.task.load(Relaxed) => usize);

impl FdmEntry {
    pub fn new(mapping: Mapping) -> Self {
        Self { task: AtomicUsize::new(0), mapping, dropped_locks: AtomicBool::new(false) }
    }

    pub fn mapping(&self) -> Mapping {
        self.mapping
    }
}

type Table = CuckooFixed<Entry<FdmEntry>, FDM_SLOTS, SipHash13Key, 2, true>;

pub struct FdmHash {
    table: Table,
    /* waited on only with no room: a remove with no waiter writes nothing */
    wait:  RareWaitEventCount,
}

impl FdmHash {
    /// Empty, its seeds random.
    pub fn init() -> impl Init<Self> {
        pin_init::init!(Self {
            table <- CuckooFixed::new(),
            wait:  RareWaitEventCount::new(),
        })
    }

    fn entry<'g>(&self, g: &'g ReadGuard) -> Option<&'g FdmEntry> {
        self.table.get_entry(&current_id(), g)
    }

    /// The mapping this task has page faults disabled on, if any.
    pub fn get(&self) -> Option<Mapping> {
        self.entry(&read_lock()).map(|e| e.mapping)
    }

    /// This task's DIO told that a fault dropped its locks.
    pub fn set_dropped_locks(&self) {
        if let Some(e) = self.entry(&read_lock()) {
            e.dropped_locks.store(true, Relaxed);
        }
    }

    /// This task's page faults disabled on @e's mapping, till the guard's
    /// dropped.
    pub fn set<'a>(&'a self, e: &'a FdmEntry) -> FaultsDisabled<'a> {
        debug_assert!(self.get().is_none(), "faults disabled on a second mapping");

        e.task.store(current_id(), Relaxed);
        e.dropped_locks.store(false, Relaxed);
        let Ok(reg) = self.wait.wait_until(Sleep::UNINTERRUPTIBLE, || self.table.register(e).ok());
        FaultsDisabled { fdm: self, e, reg: Some(reg) }
    }
}

/// This task's page faults disabled on a mapping, till it's dropped: set()'s.
pub struct FaultsDisabled<'a> {
    fdm: &'a FdmHash,
    e:   &'a FdmEntry,
    reg: Option<Registered<'a, FdmEntry, FDM_SLOTS, SipHash13Key, 2>>,
}

impl FaultsDisabled<'_> {
    /// Whether a fault dropped this task's locks since set().
    pub fn dropped_locks(&self) -> bool {
        self.e.dropped_locks.load(Relaxed)
    }
}

impl Drop for FaultsDisabled<'_> {
    fn drop(&mut self) {
        // out, then a waiting set() woken to the room
        drop(self.reg.take());
        self.fdm.wait.wake();
    }
}
