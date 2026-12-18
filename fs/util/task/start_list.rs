// SPDX-License-Identifier: GPL-2.0

//! Tasks made now and started later, together, by the list's owner: a btree
//! transaction's node writes. Linked through the header's run queue node,
//! unused till a task's started; taken off, or with the list dropped, a task
//! is started.

use core::mem::ManuallyDrop;
use core::ptr::NonNull;
use crate::data_structures::llist::LlistOwned;
use crate::llist;
use super::{Header, TaskRef};

/// A task on a StartList, started as it's dropped.
struct Deferred(TaskRef);

// a deferred task is its list's alone, till it's taken off and started
unsafe impl LlistOwned for Deferred {
    type Target = Header;

    fn into_raw(self) -> NonNull<Header> {
        ManuallyDrop::new(self).0.0
    }

    unsafe fn from_raw(p: NonNull<Header>) -> Self {
        Deferred(TaskRef(p))
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        unsafe { self.0.start() }
    }
}

pub struct StartList(llist!(Deferred, runq_next));

impl StartList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Everything on it started, oldest first.
    pub fn start_all(&self) {
        drop(self.0.take())
    }

    /// # Safety
    /// @task isn't started, and TaskRef::start()'s contract holds for it.
    pub(super) unsafe fn push(&self, task: TaskRef) {
        self.0.push(Deferred(task));
    }
}
