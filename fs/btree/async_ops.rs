// SPDX-License-Identifier: GPL-2.0

//! Async btree ops: a node rewritten, on a read error, or merged, when it's
//! nearly empty - run from a workqueue, not where the need was noticed.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering::{AcqRel, Acquire}};
use crate::btree::bbpos::Blbpos;
use crate::btree::interior::foreground_maybe_merge;
use crate::btree::iter::{BtreeIterFlags, BtreeNodeIter, BtreeNodeRef, CommitOpts, TransAttempt};
use crate::btree::node::{BtreeNode, NodeContents};
use crate::util::errno::Errno;
use crate::data::write::WriteFlags;
use crate::debug::trace::events;
use crate::prt;
use crate::data_structures::cuckoo::{Cuckoo, Entry, Registration};
use crate::errcode::{BchError, Errcode};
use crate::format::BTREE_MAX_DEPTH;
use crate::fs::{Fs, FsFlag as Flag, StateLock, WriteRef};
use crate::init::passes::RecoveryPass;
use crate::locking::{Locked, MemallocFlags, Mutex};
use crate::new_lock;
use crate::os::workqueue::{Workqueue, WqFlags};
use crate::util::alloc::{AllocError, Vec};
use crate::util::futex::EventCount;
use crate::util::late::Late;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::rcu::{Detach, NothingToDetach};
use crate::util::refcount::TryRefcount;
use crate::util::sleep::Sleep;
use crate::util::task::Spawn;
use cstruct_macros::{Init, Late};
use pin_init::pin_data;

/*
 * Ops are small and deduped, but a large fsck can touch millions of nodes -
 * don't let deferred housekeeping pile up without bound. The triggers
 * re-fire until the work actually happens, so a dropped op is re-noticed
 * later; for the same reason allocation failure is fine to eat - dropping
 * the op IS the memory-pressure response.
 */
const ASYNC_BTREE_OPS_MAX: usize = 8192;

/*
 * Most important first: an op queued for a node that has a less important one
 * pending takes its place, and pending ops are started in this order.
 */
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AsyncBtreeOp {
    /* the journal scrub's repair of a bad replica: counted as the scrub's */
    ScrubRewrite,
    Rewrite,
    Merge,
    MergeNoRead,
}

type OpTable = Cuckoo<Entry<Blbpos>>;
type OpBox = MaybeRcuAlloc<Op>;

/*
 * Async btree ops (rewrite on read error, merge of an underfull node)
 * identify their node by position plus the node's random cookie
 * (bch_btree_ptr_v2.seq) instead of holding the node key: a fresh cookie is
 * generated for every node allocation, so if the node has been rewritten or
 * freed since the op was queued the seq won't match and the op is a no-op.
 */
pub struct Op {
    /* its key in the table, while it's in */
    pos: Blbpos,
    op:  AsyncBtreeOp,
    seq: u64,
    reg: Option<Registration<Blbpos, Blbpos>>,
}

impl Detach for Op {
    fn detach(&self) {
        if let Some(r) = &self.reg {
            r.detach();
        }
    }
}

impl !NothingToDetach for Op {}

impl Op {
    fn run(&self, t: &TransAttempt<'_>) -> Result<(), BchError> {
        let Blbpos { btree, level, pos } = self.pos;
        /*
         * merge_no_read: only merge if the node is still cached - a very
         * empty node seen at read time isn't worth reading back in for,
         * and ops parked during recovery may not run until long after.
         */
        let flags = if self.op == AsyncBtreeOp::MergeNoRead { BtreeIterFlags::NOFILL } else { BtreeIterFlags::empty() };
        let mut iter = BtreeNodeIter::new(t, btree, pos, BTREE_MAX_DEPTH, level, flags);
        let Some(b) = iter.peek(t)?.and_then(|n| {
            let b = n.node();
            (b.contents().data().keys.seq.get() == self.seq).then(|| BtreeNodeRef::from(b))
        }) else {
            return t.fs().throw(Errcode::ENOENT_async_op_node_gone);
        };

        if matches!(self.op, AsyncBtreeOp::ScrubRewrite | AsyncBtreeOp::Rewrite) {
            t.btree_node_rewrite(iter.iter(), b, crate::alloc::disk_groups_format::TargetEncoded::NONE,
                                 CommitOpts::new(), WriteFlags::empty())
        } else {
            let mut paths = t.trans().paths();
            let path = iter.iter().path;
            let level = paths[path].level().expect("a node peeked, its path at it");
            foreground_maybe_merge(t, &mut paths, path, level, CommitOpts::new(), None)
        }
    }
}

#[pin_data]
#[derive(Init, Late)]
pub struct AsyncOps {
    /* Every op, queued, running or pending: one per node */
    table: OpTable,
    /* Queued before the filesystem may go read-write: run_pending_async_btree_ops() runs them */
    #[pin]
    #[init(new_lock!(Vec::new()))]
    pending: Locked<Mutex, Vec<OpBox>>,
    running: AtomicU32,
    running_done: EventCount,
    #[late(Workqueue::new(c"btree_node_rewrite", WqFlags::PERCPU, 0), ENOMEM_btree_interior_update_worker_init)]
    worker: Late<Workqueue, StateLock>,
}

impl AsyncOps {
    fn op_done(&self) {
        self.running.fetch_sub(1, AcqRel);
        self.running_done.wake();
    }

    /// The ops queued before the filesystem could go read-write, dropped.
    pub(crate) fn free_pending(&self) {
        self.pending.lock().clear();
    }

    /// Until no op is running.
    pub fn flush(&self) {
        let Ok(()) = self.running_done.wait_until(Sleep::UNINTERRUPTIBLE, || {
            (self.running.load(Acquire) == 0).then_some(())
        });
    }
}

async fn task(fs: &Fs, a: OpBox) {
    let trans = crate::btree_trans!(fs);
    let ret = trans.lockrestart_do(|t| a.run(t));
    if ret.is_ok() && a.op == AsyncBtreeOp::ScrubRewrite {
        let Blbpos { btree, level, pos } = a.pos;
        fs.event_inc_trace(events::journal_scrub_repaired, |out| prt!(out, "{btree} level {level} {pos}"));
    }
    if let Err(e) = ret {
        if !e.matches(Errno::ENOENT) && !e.matches(Errno::EROFS) &&
           !e.matches(Errcode::no_btree_node_nofill) {
            crate::ratelimit!(fs.log()).err(crate::message!(
                "{}: error {}", crate::here_str!(), e));
        }
    }
    drop(trans);
    drop(a);

    /* async_btree_op() registers under btree locks, where it can't grow the table: */
    let _ = fs.btree.async_ops.table.make_room();

    fs.btree.async_ops.op_done();
}

impl Fs {
    /// @a run, counted in running already: under the lock that took it, for
    /// flush to see it.
    fn async_btree_op_start(&self, write: WriteRef, a: OpBox) {
        if write.spawn(|fs| Spawn::Queue(&fs.btree.async_ops.worker), async move |w: &WriteRef| task(w, a).await).is_err() {
            self.btree.async_ops.op_done();
        }
    }

    /// @op on @b, from a workqueue - or once the filesystem goes read-write,
    /// if it isn't yet: see async_btree_op_at().
    pub(crate) fn async_btree_op(&self, b: &BtreeNode, contents: &NodeContents, op: AsyncBtreeOp) {
        self.async_btree_op_at(b.c.at(b.key(contents).k.p.into()), contents.data().keys.seq.get(), op);
    }

    /// @op on the node at @pos whose seq is @seq. If the node has one queued
    /// already, @op replaces it if that one's pending and less important, and
    /// is dropped if not. False if it couldn't be queued.
    pub(crate) fn async_btree_op_at(&self, pos: Blbpos, seq: u64, op: AsyncBtreeOp) -> bool {
        let r = &self.btree.async_ops;

        /*
         * Dedup: the triggers fire repeatedly (e.g. every write buffer key
         * flushed into a node that needs merging) until the op actually runs
         * - only one op per node may be queued.
         */
        if r.table.contains(&pos) {
            /* pending takes ops, and changes, only until may_go_rw - as below */
            if !self.flags.get(Flag::may_go_rw) &&
               let Some(a) = r.pending.lock().iter_mut().find(|a| a.pos == pos) {
                let a = a.as_pin_mut().get_mut();
                a.op = a.op.min(op);
            }
            return true;
        }

        /* a dropped scrub repair isn't re-noticed, as the triggers' ops are */
        if r.table.len() >= ASYNC_BTREE_OPS_MAX && op != AsyncBtreeOp::ScrubRewrite {
            return false;
        }

        let _noio = MemallocFlags::noio();
        let Ok(mut a) = OpBox::new(::pin_init::init!(Op { pos, op, seq, reg: None }? AllocError)) else { return false };
        let reg = {
            let _noreclaim = MemallocFlags::noreclaim();
            unsafe { Registration::register(&r.table, pos, NonNull::from(&a.pos)) }
        };
        let Ok(reg) = reg else { return false };
        a.as_pin_mut().get_mut().reg = Some(reg);

        let mut pending = r.pending.lock();
        let replay_done = self.recovery.runner.passes_complete.get().has(RecoveryPass::journal_replay);
        if let Some(write) = replay_done.then(|| self.writes.tryget()).flatten() {
            r.running.fetch_add(1, AcqRel);
            drop(pending);
            self.async_btree_op_start(write, a);
            true
        } else if !self.flags.get(Flag::may_go_rw) {
            /* run_pending_async_btree_ops() will run it - or, if it can't be held, it's dropped */
            pending.push(a).is_ok()
        } else {
            false
        }
    }

    /// The ops queued before the filesystem could go read-write, run.
    pub(crate) fn run_pending_async_btree_ops(&self) {
        let r = &self.btree.async_ops;
        /* the most important last, for pop() */
        r.pending.lock().sort_unstable_by(|a, b| b.op.cmp(&a.op));
        loop {
            let a = {
                let mut pending = r.pending.lock();
                let Some(a) = pending.pop() else { return };
                r.running.fetch_add(1, AcqRel);
                a
            };
            let Some(write) = self.writes.tryget() else {
                drop(a);
                r.op_done();
                return;
            };
            self.async_btree_op_start(write, a);
        }
    }
}
