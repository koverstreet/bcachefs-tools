// SPDX-License-Identifier: GPL-2.0

//! Turns, taken in the order they're handed out: each waits till every one
//! handed out before it has passed - a mover's writes, started in the order
//! their reads were issued. A turn passes when it's dropped: an error path's,
//! before it was served, passes out of turn, and is skipped when it comes.

use crate::data_structures::fifo::FifoRead;
use crate::locking::{Locked, Mutex};
use crate::types::Fifo;
use crate::util::alloc::AllocError;
use crate::util::futex::EventCount;
use crate::util::task::Resume;
use pin_init::{pin_data, pin_init, PinInit};

#[pin_data]
pub struct Turns {
    /* From the first turn not passed: whether each has, out of turn */
    #[pin]
    taken:  Locked<Mutex, Fifo<bool, u64>>,
    events: EventCount,
}

pub struct Turn<'t> {
    turns: &'t Turns,
    n:     u64,
}

impl Turns {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Turns { taken <- crate::new_lock!(Fifo::new()), events: EventCount::new() })
    }

    /// Room for one more take().
    pub fn reserve(&self) -> Result<(), AllocError> {
        self.taken.lock().reserve(1)
    }

    /// The next turn, in room reserve() made.
    pub fn take(&self) -> Turn<'_> {
        let mut f = self.taken.lock();
        let n = f.back_idx();
        f.push_back(false).expect("a turn taken without Turns::reserve()");
        Turn { turns: self, n }
    }

    /// The next turn's number: passed() of it says whether every turn taken
    /// till now has passed.
    pub fn mark(&self) -> u64 {
        self.taken.lock().back_idx()
    }

    /// Whether every turn before @mark has passed.
    pub fn passed(&self, mark: u64) -> bool {
        self.taken.lock().front_idx() >= mark
    }

    /// Whether every turn taken has passed.
    pub fn idle(&self) -> bool {
        self.taken.lock().is_empty()
    }
}

impl Turn<'_> {
    /// Until it's this one's turn, resumed @at.
    pub async fn wait(&self, at: Resume<'_>) {
        let events = &self.turns.events;
        loop {
            let seen = events.snapshot();
            if self.turns.taken.lock().front_idx() == self.n {
                return;
            }
            events.wait_async(seen, at).await;
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let moved = {
            let mut f = self.turns.taken.lock();
            *f.get_mut(self.n).expect("a turn passed twice") = true;
            let front = f.front_idx();
            while f.peek_front() == Some(&true) {
                f.pop_front();
            }
            f.front_idx() != front
        };
        if moved {
            self.turns.events.wake();
        }
    }
}
