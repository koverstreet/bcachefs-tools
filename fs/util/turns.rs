// SPDX-License-Identifier: GPL-2.0

//! Turns, taken in the order they're handed out: each waits till every one
//! handed out before it has passed - a mover's writes, started in the order
//! their reads were issued. A Turn waited for is a TurnInProgress, which
//! passes when it's dropped; a Turn dropped - an error path's, before it was
//! served - passes out of turn, and is skipped when it comes.
//!
//! A turn waiting leaves the completer of its wait in its entry, and the pass
//! that makes it the front completes it.

use crate::data_structures::fifo::{Fifo, FifoRead};
use crate::locking::{Locked, Mutex};
use crate::util::alloc::AllocError;
use crate::util::task::{waiter, Completion, Done, DynDone, Resumable, Resume};
use pin_init::{pin_data, pin_init, PinInit};

enum Entry {
    Live(Option<DynDone<'static>>),
    Dead,
}

#[pin_data]
pub struct Turns {
    /* From the first turn not passed */
    #[pin]
    taken: Locked<Mutex, Fifo<Entry, u64>>,
}

pub struct Turn<'t> {
    turns: &'t Turns,
    n:     u64,
}

pub struct TurnInProgress<'t> {
    _turn: Turn<'t>,
}

impl Turns {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Turns { taken <- crate::new_lock!(Fifo::new()) })
    }

    /// Room for one more take().
    pub fn reserve(&self) -> Result<(), AllocError> {
        self.taken.lock().reserve(1)
    }

    /// The next turn, in room reserve() made.
    pub fn take(&self) -> Turn<'_> {
        let mut f = self.taken.lock();
        let n = f.back_idx();
        if f.push_back(Entry::Live(None)).is_err() {
            panic!("a turn taken without Turns::reserve()");
        }
        Turn { turns: self, n }
    }

    /// Whether every turn taken has passed.
    pub fn idle(&self) -> bool {
        self.taken.lock().is_empty()
    }
}

impl<'t> Turn<'t> {
    /// Until it's this one's turn, resumed @at.
    pub async fn wait(self, at: Resume<'_>) -> TurnInProgress<'t> {
        let waiter = waiter::Async::current().await;
        let mut done = Done::completed();
        let c = {
            let mut f = self.turns.taken.lock();
            (f.front_idx() != self.n).then(|| {
                let (c, d) = Completion::new_dyn(&mut done, waiter);
                *f.get_mut(self.n).expect("a passed turn waited on") = Entry::Live(Some(d));
                c
            })
        };
        if let Some(c) = c {
            c.resume_on(at).await;
        }
        TurnInProgress { _turn: self }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let next = {
            let mut f = self.turns.taken.lock();
            *f.get_mut(self.n).expect("a turn passed twice") = Entry::Dead;
            while matches!(f.peek_front(), Some(Entry::Dead)) {
                f.pop_front();
            }
            let front = f.front_idx();
            match f.get_mut(front) {
                Some(Entry::Live(w)) => w.take(),
                _ => None,
            }
        };
        if let Some(next) = next {
            next.complete();
        }
    }
}
