// SPDX-License-Identifier: GPL-2.0

//! The tasks there are: every task is on a list from when it's made until it
//! finishes, for debugfs to walk. A task's memory is freed a grace period
//! after it's done, so the walk, under RCU, can read what it finds.

use core::ptr::NonNull;
use crate::data_structures::fast_list::{FastList, Listed};
use crate::errcode::BchError;
use crate::locking::MemallocFlags;
use crate::os::kernel::msleep;
use crate::prt;
use crate::util::late::{Late, LateInit, ModuleInit};
use crate::util::log::Log;
use crate::util::rcu::{self, ReadGuard};
use crate::util::task::{Header, TaskRef};
use crate::util::{place::Placed, Msg, Printbuf};
use pin_init::{pin_data, pin_init, zeroed, PinInit, Zeroable};

#[pin_data]
#[derive(Zeroable)]
pub struct TaskList {
    #[pin]
    list: FastList<Header>,
}

/// Tasks of no filesystem's.
pub static TASKS: Late<TaskList, ModuleInit> = zeroed();

impl LateInit for TaskList {
    fn is_made(&self) -> bool {
        self.list.is_made()
    }
}

impl TaskList {
    pub fn new() -> impl PinInit<Self, BchError> {
        pin_init!(Self { list <- FastList::new() }? BchError)
    }

    /// The list's a debugging aid: no room isn't an error, the task just
    /// isn't listed.
    pub(super) fn add(&self, listed: &Placed<Listed<Header>, crate::at!(Header.listed)>) {
        // a Task<'q> is had only for 'q, its list's borrow
        let _ = unsafe { listed.list(&self.list) };
    }

    pub fn items_from<'g>(&'g self, idx: usize, rcu: &'g ReadGuard) -> impl Iterator<Item = (usize, TaskRef)> + 'g {
        self.list.items_from(idx, rcu).map(|(idx, task)| (idx, TaskRef(NonNull::from(task))))
    }

    /// Before the list goes: a task comes off it as it finishes, after its
    /// last act - which may be what told its waiter, and so the list's owner,
    /// that it was done. One that hasn't after ten seconds is stuck, and said.
    pub fn drain(&self) {
        let mut waited = 0;
        while self.items_from(0, &rcu::read_lock()).next().is_some() {
            msleep(1);
            waited += 1;
            if waited == 10_000 {
                Log::NO_FS.warn(&Msg(|out: &mut Printbuf| {
                    prt!(out, "tasks still running at teardown, waiting on them:\n");
                    let (_noreclaim, rcu) = (MemallocFlags::noreclaim(), rcu::read_lock());
                    for (_, task) in self.items_from(0, &rcu) {
                        task.to_text(out);
                    }
                }));
            }
        }
    }
}

impl Header {
    pub(super) fn unlist(&self) {
        self.listed.unlist();
    }
}
