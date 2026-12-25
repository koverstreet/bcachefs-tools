// SPDX-License-Identifier: GPL-2.0

//! Deleting accounting keys that have gone to zero.
//!
//! A write buffer flush that sums an accounting key to zero still writes the
//! key. Its version tells journal replay which deltas it already holds, and
//! the deltas the flush just added are still in the journal: delete the key
//! now, crash, and replay applies them again. But if nothing deletes it later,
//! a key that will never change again - a deleted inode's, a deleted
//! snapshot's - stays forever.
//!
//! So the flush notes the key, and it's deleted once last_seq_ondisk is past
//! its version. Then nothing it holds can be replayed, and a later delta
//! applied to no key gives the same count as one applied to zero. Deleting a
//! replicas key doesn't change when replicas.rs kills its superblock entry.
//!
//! The delete isn't journaled. Replay applies accounting deltas before other
//! keys, so a replayed delete would also remove deltas journaled before it that
//! were still in the write buffer when it ran. Unjournaled, either the delete
//! reached the btree or the zero key is still there.
//!
//! The table keeps each position noted once, so a key that keeps going to zero
//! and back can't grow the list. A position leaves the table before its key is
//! read; if a flush zeroes the key again meanwhile, it's noted again. Deletion
//! runs when a journal write moves last_seq_ondisk, and in stop_rw(). Keys
//! zeroed while going read-only would wait for a journal write that never
//! comes, so stop_rw() makes one when nothing else is left to flush.
//!
//! The list is lost in a crash, and keys that went to zero before this existed
//! were never noted. The delete_zeroed_accounting recovery pass walks the btree
//! for them: it deletes the ones past last_seq_ondisk and notes the rest. It
//! runs in fsck.

use core::ptr::NonNull;
use crate::alloc::accounting::{self, Accounting};
use crate::alloc::accounting_mem::bversion_journal_seq;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BkeySC, POS_MIN};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::data_structures::cuckoo::{Cuckoo, Entry, Registration};
use crate::errcode::BchError;
use crate::format::{Bpos, Btree};
use crate::fs::Fs;
use crate::init::progress::Progress;
use crate::locking::{Locked, MemallocFlags, Mutex};
use crate::os::workqueue::{FreezeInPlace, ReffedWork};
use crate::util::alloc::{flags, AllocError, Vec};
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::place::Contained;
use crate::util::rcu::{Detach, NothingToDetach};
use crate::{message, new_lock};
use cstruct_macros::{placed, Init};
use pin_init::pin_data;

#[placed(Fs.accounting_zeroed)]
#[pin_data]
#[derive(Init)]
pub struct AccountingZeroed {
    table:   Cuckoo<Entry<Bpos>>,
    #[pin]
    #[init(new_lock!(Vec::new()))]
    pending: Locked<Mutex, Vec<ZeroedBox>>,
    #[pin]
    work:    ReffedWork<accounting_zeroed_work, FreezeInPlace<crate::field!(super.writes)>>,
}

pub struct Zeroed {
    pos: Bpos,
    reg: Option<Registration<Bpos, Bpos>>,
}

type ZeroedBox = MaybeRcuAlloc<Zeroed>;

impl Detach for Zeroed {
    fn detach(&self) {
        if let Some(r) = &self.reg {
            r.detach();
        }
    }
}

impl !NothingToDetach for Zeroed {}

const DELETE_BATCH: usize = 16;

pub(crate) fn accounting_zeroed_work(z: &AccountingZeroed) {
    z.container().accounting_zeroed_delete();
}

fn zeroed_since(k: BkeySC<'_>) -> Option<u64> {
    (k.is::<Accounting>() && accounting::is_zero(k))
        .then(|| bversion_journal_seq(k.k.bversion))
}

fn delete_or_note(t: &TransAttempt<'_>, iter: &BtreeIter<'_>, since: Option<u64>, last_seq: u64)
    -> Result<(), BchError>
{
    match since {
        Some(seq) if seq < last_seq => t.delete_at(iter, UpdateTriggerFlags::NOJOURNAL),
        Some(_)                     => {
            t.fs().accounting_zeroed_note(iter.pos());
            Ok(())
        }
        None                        => Ok(()),
    }
}

fn delete_zeroed(t: &TransAttempt<'_>, batch: &[ZeroedBox], last_seq: u64) -> Result<(), BchError> {
    for z in batch {
        let mut iter = BtreeIter::new(t, Btree::accounting, z.pos, BtreeIterFlags::INTENT);
        let Some(k) = iter.peek_slot(t)? else { continue };
        let since = zeroed_since(k);
        delete_or_note(t, &iter, since, last_seq)?;
    }
    Ok(())
}

fn delete_zeroed_accounting(fs: &Fs) -> Result<(), BchError> {
    let progress = Progress::recovery(fs, c"delete_zeroed_accounting", &[Btree::accounting], &[]);
    let last_seq = fs.journal.lock.last_seq_ondisk.get();
    let trans = crate::btree_trans!(fs);

    let mut iter = BtreeIter::new(&trans, Btree::accounting, POS_MIN, BtreeIterFlags::PREFETCH);
    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
        progress.update(t, iter)?;
        delete_or_note(t, iter, zeroed_since(k), last_seq)
    })
}

crate::recovery_pass!(delete_zeroed_accounting => delete_zeroed_accounting);

impl Fs {
    pub(crate) fn accounting_zeroed_note(&self, pos: Bpos) {
        let z = &self.accounting_zeroed;
        if z.table.contains(&pos) {
            return;
        }

        let _nowait = MemallocFlags::for_gfp(flags::NOWAIT | flags::NOWARN);
        let Ok(mut b) = ZeroedBox::new(::pin_init::init!(Zeroed { pos, reg: None }? AllocError)) else { return };
        let Ok(reg) = (unsafe { Registration::register(&z.table, pos, NonNull::from(&b.pos)) }) else { return };
        b.as_pin_mut().get_mut().reg = Some(reg);
        let _ = z.pending.lock().push(b);
    }

    pub(crate) fn accounting_zeroed_kick(&self) {
        if !self.accounting_zeroed.pending.lock().is_empty() {
            self.accounting_zeroed.work.queue(self.write_ref_wq());
        }
    }

    pub(crate) fn accounting_zeroed_delete(&self) -> bool {
        let z = &self.accounting_zeroed;
        let last_seq = self.journal.lock.last_seq_ondisk.get();
        let mut all = z.pending.lock().take();
        if all.is_empty() {
            return false;
        }

        let trans = crate::btree_trans!(self);
        for batch in all.chunks_mut(DELETE_BATCH) {
            batch.iter_mut().for_each(|b| b.as_pin_mut().get_mut().reg = None);
            if let Err(e) = trans.commit_do(None, CommitFlags::NO_ENOSPC | CommitFlags::NO_CHECK_RW,
                                            |t| delete_zeroed(t, batch, last_seq)) {
                crate::ratelimit!(self.log()).err(message!("error deleting zeroed accounting keys: {e}"));
            }
        }
        let _ = z.table.make_room();
        !z.pending.lock().is_empty()
    }
}
