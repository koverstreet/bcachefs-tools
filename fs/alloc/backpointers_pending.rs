// SPDX-License-Identifier: GPL-2.0
//! Backpointers whose target wasn't found, waiting on the write buffer.
//!
//! A backpointer to an extent or a node that isn't there is a race or a bad
//! backpointer: its deletion may still be in the write buffer. Telling which
//! took a flush of the whole write buffer for each such backpointer - seconds
//! each under load, for a scan that meets thousands.
//!
//! So a lookup in a walk that can go on without the answer - one whose
//! WbMaybeFlush is deferring(): reconcile, the phys walks, invalidate, fsck's
//! pass - notes the backpointer here, itself and the journal's seq, and goes
//! on as if the target's gone. A walk that needs the answer as it goes -
//! device removal, the bucket audit, reconcile's check - flushes as before.
//!
//! A delete of it pending was committed by then, so once the backpointer
//! btree's write buffer is flushed through that seq, looking again says
//! which. The look is at the backpointer noted: gone, or another written at
//! its position since, it was a race; still there, and its target too, it's
//! had one since. Still there without one, its target
//! may have changed since it was noted, its new backpointer in the write
//! buffer: those are looked at once more after a flush - one for all of them
//! - and the bad ones reported and deleted, as before. The look is the work's,
//! kicked when a backpointer btree's write buffer flushes, as it does anyway:
//! it takes the set, looks at each noted early enough, and queues the rest
//! again.
//!
//! The set's bounded: past it, a lookup flushes as before. It's lost on
//! unmount - nothing's wrong till a lookup finds the backpointer again. fsck's
//! check of backpointers to extents resolves what it noted before it ends: a
//! flush, then a look at each.

use crate::alloc::backpointers::{backpointer_target_matches, backpointers_match, get_key};
use crate::btree::bbpos::Bbpos;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::BkeySC;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt};
use crate::btree::trans::TransGuard;
use crate::data_structures::cuckoo::PendingSet;
use crate::errcode::BchError;
use crate::format::Backpointer;
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::os::workqueue::{FreezeInPlace, ReffedWork};
use crate::util::alloc::{flags, Vec};
use crate::util::place::Contained;
use crate::message;
use cstruct_macros::{placed, Init};
use pin_init::pin_data;

const PENDING_MAX: usize = 1 << 16;

#[derive(Clone, Copy)]
pub struct Noted {
    seq: u64,
    bp:  Backpointer,
}

#[placed(Fs.backpointers_pending)]
#[pin_data]
#[derive(Init)]
pub struct BackpointersPending {
    #[pin]
    #[init(PendingSet::new())]
    set:  PendingSet<Bbpos, Noted>,
    #[pin]
    work: ReffedWork<backpointers_pending_work, FreezeInPlace<crate::field!(super.writes)>>,
}

pub(crate) fn backpointers_pending_work(p: &BackpointersPending) {
    let fs = p.container();
    let _ = fs.backpointers_pending_resolve(&crate::btree_trans!(fs), false);
}

fn still_missing(t: &TransAttempt<'_>, pos: Bbpos, noted: &Backpointer) -> Result<bool, BchError> {
    let mut iter = BtreeIter::new(t, pos.btree, pos.pos, BtreeIterFlags::empty());
    let Some(k) = iter.peek_slot(t)? else { return Ok(false) };
    let Some(bp) = k.arm::<Backpointer>().filter(|bp| backpointers_match(bp.v(), noted)) else { return Ok(false) };
    Ok(!backpointer_target_matches(t, bp)?)
}

fn look_again(t: &TransAttempt<'_>, pos: Bbpos, noted: &Backpointer) -> Result<(), BchError> {
    let mut iter = BtreeIter::new(t, pos.btree, pos.pos, BtreeIterFlags::empty());
    let Some(k) = iter.peek_slot(t)? else { return Ok(()) };
    let Some(bp) = k.arm::<Backpointer>().filter(|bp| backpointers_match(bp.v(), noted)) else { return Ok(()) };

    let mut target = BtreeIter::uninit(t.trans());
    get_key(t, bp, &mut target, BtreeIterFlags::empty(), None).map(|_| ())
}

impl Fs {
    /// @bp noted, to be looked at again once the write buffer's flushed past
    /// now: false if it can't be, and the caller has to flush. Under btree
    /// locks: the allocation doesn't wait.
    pub(crate) fn backpointer_pending_note(&self, bp: BkeySC<'_, Backpointer>) -> bool {
        let set = &self.backpointers_pending.set;
        let _nowait = MemallocFlags::for_gfp(flags::NOWAIT | flags::NOWARN);
        set.len() < PENDING_MAX &&
            set.queue(bp.bbpos(), Noted { seq: self.journal_cur_seq(), bp: *bp.v() }).is_ok()
    }

    pub(crate) fn backpointers_pending_kick(&self) {
        if !self.backpointers_pending.set.queue_is_empty() {
            self.backpointers_pending.work.queue(self.write_ref_wq());
        }
    }

    /// Each noted backpointer the write buffer's flushed past looked at
    /// again, the rest queued again - with @flush, all of them, the write
    /// buffer flushed first.
    pub(crate) fn backpointers_pending_resolve(&self, trans: &TransGuard<'_>, flush: bool) -> Result<(), BchError> {
        let set = &self.backpointers_pending.set;
        if set.queue_is_empty() {
            return Ok(());
        }

        if flush {
            trans.write_buffer_flush_sync()?;
        }

        let mut missing = Vec::new();
        for p in set.take() {
            let (bp, n) = (p.key(), *p);
            drop(p);

            if n.seq > self.write_buffer_flushed_through(bp.btree) {
                let _ = set.queue(bp, n);
                continue;
            }

            let r = trans.lockrestart_do(|t| still_missing(t, bp, &n.bp));
            if self.log().err_msg(r, message!("checking backpointer {bp}"))? &&
               missing.push((bp, n.bp)).is_err() {
                let _ = set.queue(bp, n);
            }
        }
        let _ = set.make_room();

        if !missing.is_empty() {
            trans.write_buffer_flush_sync()?;
            for (bp, noted) in missing {
                self.log().err_msg(trans.lockrestart_do(|t| look_again(t, bp, &noted)),
                                   message!("checking backpointer {bp}"))?;
            }
        }
        Ok(())
    }
}
