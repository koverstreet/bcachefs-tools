// SPDX-License-Identifier: GPL-2.0

//! Btree node writes. node_write(), under the caller's lock on the node, sorts
//! its unwritten bsets into a bounce, seals it, and queues the write's task on
//! the caller's transaction - started inline as the transaction drops its
//! locks or waits on a node's IO: no block layer work under node locks, and no
//! workqueue round trip per write. But a queued task holds its bounce, box and
//! bvecs till then, and a split writes two or three nodes: with a pool's
//! reserve drawn, the next write would wait on what its own transaction holds,
//! so the task's started at once.
//!
//! A write's completion goes first for the locks it waits on: six locks wake
//! the oldest transaction first, and it gives itself the earliest start time -
//! the node's memory, and the interior updates behind its write, wait on it.

use core::mem::offset_of;
use core::pin::Pin;
use core::sync::atomic::{AtomicI64, Ordering::{Relaxed, Release, SeqCst}};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_validate, BkeyS, BkeySC, BkeyValidateContext, BkeyValidateFrom,
    ValidateFlags};
use crate::btree::cache::Bounce;
use crate::btree::iter::{BtreeNodeIter, BtreeNodeRef, CommitFlags, CommitOpts, TransAttempt,
    Watermark};
use crate::btree::locking::BtreeNodeLockedType::BTREE_NODE_READ_LOCKED;
use crate::btree::node::bset::MAX_BSETS;
use crate::btree::node::sort::{btree_node_compact, btree_node_set_needs_whiteout, btree_node_sort,
    build_aux_trees, drop_whiteouts, sort_whiteouts, CompactMode, WriteSortRuns};
use crate::btree::node::{BtreeNode, BtreeNodeFlags, BtreeWriteType, NR_WRITES, NodeContents, NodeContentsView,
    NodeKey};
use crate::btree::path::{LockedNode, PathIdx, Paths, Write};
use crate::btree::read::BsetHolder;
use crate::btree::trans::BtreeTrans;
use crate::btree::validate::{validate_bset, validate_bset_keys, NodeIo, NodeValidate};
use crate::c;
use crate::util::errno::Errno;
use crate::data::extents_format::{BKEY_BTREE_PTR_U64s_MAX, BtreePtrV2};
use crate::data::ptrs::{Ptrs, PtrsMut};
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::data::write_replicas::{write_replicas, ReplicaErrs};
use crate::data_structures::list::Walk;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{BtreeNodeFirstEntry, Bset, BtreeNodeEntry, DataType, Level, MetadataVersion};
use crate::fs::Fs;
use crate::init::error::BkeyValidate;
use crate::locking::{six::{six_lock_counts, six_lock_write_held, SixLockType}, MemallocFlags};
use crate::os::bio::{Bio, BioInPlace, BioOwner, BvecMempool};
use crate::os::kernel::{dump_stack, unlikely};
use crate::os::time::{Instant, Local};
use crate::os::module::{Quiesced, ThisModule};
use crate::os::workqueue::Queue;
use crate::posix::inode_opts::get_io_opts;
use crate::types::{Le16, Le64};
use crate::util::backref::BackRef;
use crate::util::late::{Late, ModuleInit};
use crate::util::rcu_pending::RcuPool;
use crate::util::task::{requeue, requeue_on_cpu, Resume, Spawn, TaskPool, TaskSlot};
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::{cast_plain_mut, cast_plain_slice_mut, Head, Unvalidated};
use crate::util::{HumanReadable, Printbuf};
use crate::{btree_trans, fs_fatal_error, fs_inconsistent, prt};
use cstruct_macros::{stable_enum, in_place, MaybeZeroable};

#[repr(C)]
#[derive(MaybeZeroable)]
pub struct BtreeWriteStats {
    pub nr: AtomicI64,
    pub bytes: AtomicI64,
}

/*
 * blk-wbt.c throttles all writes except those that have both REQ_SYNC
 * and REQ_IDLE set...
 */
const WRITE_OPF: u32 = c::req_op_REQ_OP_WRITE | c::REQ_META | c::REQ_SYNC | c::REQ_IDLE;

/// The module's, not the filesystem's: a write's box is freed a grace period
/// after its write, when the filesystem may be gone. A mempool: node writes
/// must make progress under memory pressure.
static NODE_WRITES: Late<TaskPool<Bio, NodeWriteFut<'static>>, ModuleInit> = ::pin_init::zeroed();
static NODE_WRITE_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    NODE_WRITES.init(m, || RcuPool::rcu(1))?;
    Ok(NODE_WRITE_BVECS.init(m, || BvecMempool::new(1))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    NODE_WRITE_BVECS.exit(q);
    NODE_WRITES.exit(q)
}

#[stable_enum(closed)]
#[mask(BtreeWriteFlags: u32)]
#[repr(u32)]
pub enum BtreeWriteFlagBit {
    only_if_need = crate::btree::node::BTREE_WRITE_TYPE_BITS,
}

const HEADER: &str = "a btree node or node entry header, in its write's buffer";

fn bset_at(buf: &mut [u8], keys_at: usize) -> &mut Head<Bset> {
    cast_plain_mut(&mut buf[keys_at..]).expect("a bset header, in its write's buffer")
}

/*
 * We may only have a read lock on the btree node - the cmpxchg of this is our
 * "lock" against racing with other threads that may be trying to start a
 * write: we do a write iff it sets write_in_flight. Since dirtying the node
 * requires a write lock, we can't race with other threads redirtying it.
 */
fn start_next_write(f: BtreeNodeFlags, only_if_need: bool, written: bool) -> Option<BtreeNodeFlags> {
    /* a pending write is always wanted: the journal flushed it */
    let pending = f.prev_write_pending();
    let blocked = if pending { f.prev_write_blocked() } else { f.write_blocked() };

    if !f.dirty() ||
       (only_if_need && !pending && !f.need_write()) ||
       f.never_write() ||
       blocked ||
       (written && f.will_make_reachable()) ||
       f.write_in_flight() {
        return None;
    }

    let f = f.with_write_in_flight(true)
        .with_write_in_flight_inner(true)
        .with_just_written(true);

    /* the pending write leaves the node dirty, with the one accumulating */
    Some(if pending {
        f.with_prev_write_pending(false)
    } else {
        f.with_dirty(false)
            .with_need_write(false)
            .with_pin_flushed(false)
            .with_write_idx((f.write_idx() + 1) % NR_WRITES)
            .with_write_type(BtreeWriteType::initial)
    })
}

fn write_done(trans: &BtreeTrans<'_>, b: LockedNode<'_, BtreeNode>) {
    let fs = trans.fs();
    let w = b.in_flight_write();

    /* If this was the first write to a btree node, signal to the interior
     * update that the write is complete:
     */
    b.will_make_reachable.first_write_done();

    fs.journal.pin_drop(w);

    let done = |f: BtreeNodeFlags| f.with_write_in_flight(false).with_write_in_flight_inner(false);
    let (Ok(old) | Err(old)) = b.flags.fetch_update(SeqCst, Relaxed, |f| {
        Some(start_next_write(done(f), true, true).unwrap_or(done(f)))
    });

    if start_next_write(done(old), true, true).is_some() {
        /* Re-arm: bit stays set across the new write, still one write in flight. */
        took_updates(fs, old);
        submit_write(trans, b, old, old.write_type(), Instant::now());
    } else {
        fs.btree.cache.writes_in_flight.fetch_sub(1, Relaxed);
        fs.btree_node_write_done_clean(&b);
        b.flags.wake();
    }
}

fn write_update_key(t: &TransAttempt<'_>, key: &NodeKey, failed: &ReplicaErrs, b: &BtreeNode)
    -> Result<(), BchError>
{
    let fs = t.fs();

    let mut iter = match BtreeNodeIter::at_node(t, b) {
        Err(e) if e == BchError::from(Errcode::btree_node_dying) => return Ok(()),
        r => r?,
    };
    let (node, mut n) = {
        let l = iter.iter().node(t).expect("the node the iterator was got for, at its level");
        (BtreeNodeRef::from(l.node()),
         t.bkey_reassemble_room(l.key().untyped(), BKEY_BTREE_PTR_U64s_MAX * size_of::<u64>())?)
    };

    const V2: &str = "a written node's key a btree_ptr_v2: v1 nodes are need_rewrite from their read, never dirtied";
    let w = BkeySC::from(&**key).arm::<BtreePtrV2>().expect(V2);
    n.reborrow().arm::<BtreePtrV2>().expect(V2).v_mut().sectors_written = w.v().sectors_written;

    n.reborrow().arm::<PtrsMut>().expect("a btree node pointer, with pointers")
        .drop_ptrs_noerror(fs, |p| failed.contains(p.p.ptr.dev()));

    if n.as_sc().durability_safe(fs).nr_ptrs == 0 {
        return Err(fs.err(Errcode::btree_node_write_all_failed));
    }

    if !failed.is_empty() {
        let opts = get_io_opts(t, None, n.as_sc())?;
        n.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change, 0)?;
    }

    t.btree_node_update_key(iter.iter(), node, n,
                            CommitOpts::new()
                                .watermark(Watermark::interior_updates)
                                .flags(CommitFlags::JOURNAL_RECLAIM | CommitFlags::NO_ENOSPC | CommitFlags::NO_CHECK_RW),
                            failed.is_empty())
}

/// A node's write, sorted and sealed by node_write(), on write_complete_wq:
/// written to each device of the node's key, the key updated - on the node's
/// shard cpu where it has one - and the write done.
#[in_place(NodeWriteFut, Start)]
async fn write_task<'h>(wbio: Pin<&'h mut Bio>, fs: &'h BackRef<Fs>, b: BackRef<BtreeNode>, w: BsetWrite,
                        key: NodeKey, sector_offset: u16, shard_cpu: Option<u16>, start_time: Instant<Local>) {
    let fs = &**fs;

    let mut at = key;
    for ptr in BkeyS::from(&mut *at).arm::<PtrsMut>().expect("a btree node pointer, with pointers").ptrs_mut(fs) {
        ptr.set_offset(ptr.offset() + u64::from(sector_offset));
    }

    // its task's home's, which owns no buffers: remapped to the write's
    // bounce for the replicas' IO
    let mut io = wbio;
    let bio = io.remap_write(&w.bounce[..w.len()]).expect("a node, into a bio with room for BIO_MAX_VECS bvecs");
    let bc = &fs.btree.cache;
    bc.write_ios_in_flight.fetch_add(1, Relaxed);
    bc.update_throttle();
    let errs = write_replicas(fs, bio, DataType::btree, &*at, Resume::INLINE).await;

    /* in the last replica's endio */
    let first = w.first;
    drop(w);

    bc.write_ios_in_flight.fetch_sub(1, Relaxed);
    bc.update_throttle();
    bc.nr_in_flight_wait.wake();

    b.flags.set_write_in_flight_inner(false, Release);
    b.flags.wake();

    let q: &Queue = &fs.btree.write_complete_wq;
    match shard_cpu {
        Some(cpu) => requeue_on_cpu(q, cpu.into()).await,
        None      => requeue(q).await,
    }

    let trans = btree_trans!(fs);
    if let Some(cpu) = shard_cpu {
        trans.shard_cpu.set(cpu as i16);
    }

    /*
     * write_update_key() commits through the journal; on a dead
     * journal that commit fails with journal_shutdown and there's no
     * point burning lockrestart_do cycles trying. Skip the update — the
     * read lock + write_done() step below still runs so
     * write_in_flight clears and flushers/cancellers drain.
     */
    if fs.journal.error().is_ok() &&
        (!first || !errs.is_empty())
    {
        let ret = trans.lockrestart_do(|t| {
            trans.locking_wait.start_time.set(Instant::MIN);
            write_update_key(t, &key, &errs, &b)
        });
        if ret.is_err() {
            b.flags.set_noevict(true, Relaxed);
        }

        if ret.is_err_and(|e| !e.matches(Errno::EROFS)) || !errs.is_empty() {
            report_write_error(fs, &b, &key, ret, &errs);
        }
    }

    fs.time(TimeStat::btree_node_write).update(start_time);

    trans.lockrestart_do(|_| {
        trans.locking_wait.start_time.set(Instant::MIN);
        /* identity pinned: write_in_flight (cleared below) blocks reclaim */
        let mut paths = trans.paths();
        let idx = trans.node_lock_with_path(&mut paths, &b.c, SixLockType::SIX_LOCK_read, 0)?;
        let level = b.c.level();
        write_done(&trans, paths[idx].locked_btree_node(level).expect("the node, locked by node_lock_with_path()"));
        trans.node_unlock(&mut paths, idx, level);
        trans.path_put(&mut paths, idx, true);
        Ok(())
    }).expect("the write completion's node lock fails only with restarts");
}

/// A write's key update that failed, or replicas it lost, reported - the
/// filesystem going read-only for the first.
fn report_write_error(fs: &Fs, b: &BtreeNode, key: &NodeKey, ret: Result<(), BchError>, failed: &ReplicaErrs) {
    /*
     * Writing degraded because a device was removed is not
     * news: the removal was reported when it happened, and
     * reconcile restores the replicas. Decided before
     * bch2_ratelimit(), which spends this call site's burst
     * budget - the noise must not crowd out a real error
     * arriving in the same window.
     */
    let mut msg = if ret.is_ok() && failed.all_dev_removed() {
        let mut msg = fs.log().msg();
        msg.set_suppressed(true);
        msg
    } else {
        /* Separate ratelimit_states for hard and soft errors */
        static RATELIMIT: [crate::util::ratelimit::Ratelimit; 2] =
            [const { crate::util::ratelimit::Ratelimit::new() }; 2];
        fs.log().ratelimited(&RATELIMIT[ret.is_err() as usize]).msg()
    };

    prt!(&mut *msg, "error writing btree node at {}", b.pos_to_text(fs));
    msg.newline();

    failed.to_text(&mut msg, fs);

    match ret {
        Ok(()) => {
            prt!(&mut *msg, "wrote degraded to ");
            let mut d = BkeySC::from(&**key).arm::<Ptrs>().expect("a btree node pointer, with pointers").devs(fs);
            d.retain(|dev| !failed.contains(*dev));
            fs.devs_list_to_text(&mut msg, &d);
            msg.newline();
        }
        Err(e) => {
            prt!(&mut *msg, "error {}\n", e);
            fs.emergency_read_only(&mut msg);
        }
    }
}

/// Encrypted, then checksummed, at byte @offset of the node.
fn seal_bset<H: BsetHolder + ?Sized>(fs: &Fs, n: &mut H, offset: u32) -> Result<(), BchError> {
    n.crypt(fs, offset)?;
    n.set_csum(n.checksum(fs, offset));
    Ok(())
}

fn validate_bset_for_write<H: BsetHolder + ?Sized>(fs: &Fs, b: &BtreeNode, contents: &NodeContents, n: &mut H) -> Result<(), BchError> {
    let mut from = BkeyValidateContext {
        level: b.c.level.get() + 1,
        btree: b.c.btree(),
        ..Default::default()
    };
    from.bits.set_from(BkeyValidateFrom::btree_node);
    from.bits.set_flags(ValidateFlags::write);

    let k = BkeySC::from(b.key(contents));
    if let Err(e) = bkey_validate(&BkeyValidate::new(fs, k, &from)) {
        fs_inconsistent!(fs, "invalid btree node key before write");
        return Err(e);
    }

    let mut v = NodeValidate { fs, b, io: NodeIo::Write };
    let d = contents.data();
    let ret = validate_bset_keys(&mut v, contents, d.min_key.into()..=d.max_key.into(), n.bset_mut(), H::KEYS)
        .and_then(|()| validate_bset(&mut v, contents, n, b.written.get().into()));
    if ret.is_err() {
        fs.inconsistent();
        dump_stack();
    }

    ret
}

/// @b's next write, if it's to be written: queued on @trans, or started.
pub(crate) fn node_write(trans: &BtreeTrans<'_>, b: LockedNode<'_, BtreeNode>, mut ty: BtreeWriteType,
                         flags: BtreeWriteFlags) {
    let fs = trans.fs();
    let start_time = Instant::now();
    let only_if_need = flags.contains(BtreeWriteFlags::only_if_need);
    let written = b.written.get() != 0;

    let Ok(old) = b.flags.fetch_update(SeqCst, Relaxed, |f| start_next_write(f, only_if_need, written)) else { return };

    if only_if_need {
        ty = old.write_type();
    }

    took_updates(fs, old);
    fs.btree.cache.writes_in_flight.fetch_add(1, Relaxed);
    submit_write(trans, b, old, ty, start_time);
}

/// A write start_next_write() started, from @old, took the node's updates and
/// left it not dirty - unless it's the pending one, which leaves it dirty with
/// the updates since.
fn took_updates(fs: &Fs, old: BtreeNodeFlags) {
    if !old.prev_write_pending() {
        fs.btree.cache.nr_unwritten.fetch_sub(1, Relaxed);
    }
}

/// What a write start_next_write() claimed has of its node, beyond the
/// caller's lock: submit_write()'s, whose callers made the claim - or
/// seal_pending_write()'s, under the write lock.
struct WriteClaim<'b>(&'b BtreeNode);

impl WriteClaim<'_> {
    /// The node's keys, and the unwritten whiteouts readers' keys end before.
    fn keys<'a>(&'a self, contents: &'a NodeContents) -> NodeContentsView<'a> {
        self.0.keys_to(contents, self.0.buf_bytes() / size_of::<u64>())
    }

    /// The node's unwritten whiteouts: the write's alone, the rest of its
    /// contents shared with the read lock's holders.
    fn unwritten_whiteouts<'a>(&'a mut self, contents: &'a NodeContents) -> &'a mut [u64] {
        assert!(core::ptr::eq(contents, self.0.contents.data_ptr()), "a write's whiteouts of another node's contents");
        let r = self.0.unwritten_whiteouts();
        unsafe { core::slice::from_raw_parts_mut(contents.bufs.data_raw().cast::<u64>().add(r.start), r.len()) }
    }
}

/// The write started from flags @old: sorted into a bounce and sealed under the
/// caller's lock, then the rest its task's.
fn submit_write(trans: &BtreeTrans<'_>, b: LockedNode<'_, BtreeNode>, old: BtreeNodeFlags, ty: BtreeWriteType,
                start_time: Instant<Local>) {
    let fs = trans.fs();
    assert!((ty == BtreeWriteType::initial) == (b.written.get() == 0));
    assert!(!b.is_fake());

    if unlikely(b.will_make_reachable.update().is_some() != (b.written.get() == 0)) {
        lifecycle_violated(fs, &b, ty, old);
    }

    let contents = b.contents();
    assert!(b.written.get() < fs.btree_sectors() as u16);
    assert!(b.written.get() & (fs.block_sectors() as u16 - 1) == 0);
    assert!(!b.last_bset_written(contents));
    assert!(contents.data().magic.get() == fs.bset_magic());
    assert!(contents.data().format == contents.format);

    let fs_ref = unsafe { BackRef::new(fs) };
    /* the bounce is the task's */
    let w = if old.prev_write_pending() {
        Some(fs.btree.interior_updates.take_pending_write(&b).expect("a pending write, built when it was made"))
    } else {
        let w = BsetWrite::build(unsafe { fs_ref.get() }, &mut WriteClaim(&b), contents,
                                 |fs, bytes| Some(Bounce::new(fs, bytes)));
        /* written - or with nothing to put on disk, all their keys overwritten */
        b.flags.set_nr_written_bsets(contents.sets().len() as u8, Relaxed);
        w
    };

    let Some(mut w) = w else {
        write_done(trans, b);
        return;
    };

    let sealed = w.seal(fs, &b, contents);

    /*
     * We handle btree write errors by immediately halting the journal -
     * after we've done that, we can't issue any subsequent btree writes
     * because they might have pointers to new nodes that failed to write.
     *
     * Furthermore, there's no point in doing any more btree writes because
     * with the journal stopped, we're never going to update the journal to
     * reflect that those writes were done and the data flushed from the
     * journal:
     *
     * Also on journal error, the pending write may have updates that were
     * never journalled (interior nodes, see btree_update_nodes_written()) -
     * it's critical that we don't do the write in that case otherwise we
     * will have updates visible that weren't in the journal:
     *
     * Make sure to update b.written so init_next() doesn't
     * break:
     */
    if sealed.is_err() || fs.journal.error().is_err() || fs.opts().nochanges.get() {
        b.flags.set_noevict(true, Relaxed);
        b.written.set(b.written.get() + w.sectors);
        drop(w);
        write_done(trans, b);
        return;
    }

    fs.event_inc_trace(events::btree_node_write, |out| {
        prt!(out, "offset {} sectors {} bytes {}\n{}", b.written.get(), w.sectors, w.bytes, b.pos_to_text(fs));
    });

    start_write(trans, fs_ref, b, w, ty, start_time);
}

/// @w, sealed, given to a write task. Not inlined: the node's key and the
/// task's closure would sit in submit_write()'s frame, under the sort and the
/// seal's validate - deep in a commit that split a node.
#[inline(never)]
fn start_write(trans: &BtreeTrans<'_>, fs_ref: BackRef<Fs>, b: LockedNode<'_, BtreeNode>, w: BsetWrite,
               ty: BtreeWriteType, start_time: Instant<Local>) {
    let fs = trans.fs();
    let contents = b.contents();
    let mut key = NodeKey::from_key(b.key().as_sc());

    let sector_offset = b.written.get();
    b.written.set(b.written.get() + w.sectors);

    if let Some(mut v2) = BkeyS::from(&mut *key).arm::<BtreePtrV2>() {
        v2.v_mut().sectors_written = Le16::new(b.written.get());
    }

    let stats = &fs.btree.write_stats[ty];
    stats.nr.fetch_add(1, Relaxed);
    stats.bytes.fetch_add(w.bytes as i64, Relaxed);

    let shard_cpu = b.shard(contents, fs).map(|shard| fs.inode_shard_cpu[shard].load(Relaxed));

    let slot = {
        let _noio = MemallocFlags::noio();
        TaskSlot::exclusive_bio_in(&*NODE_WRITES, &NODE_WRITE_BVECS, c::BIO_MAX_VECS as u16, WRITE_OPF,
                                   BioInPlace::init::<BchError, _>)
    }.expect("a node write's box: its pool waits for an element");

    /* write_in_flight pins the node's identity: reclaim leaves it */
    let b = unsafe { BackRef::new(b.node()) };
    let start = Start(b, w, key, sector_offset, shard_cpu, start_time);
    if fs.btree.bounce_pool.reserve_drawn() || NODE_WRITES.reserve_drawn() || NODE_WRITE_BVECS.reserve_drawn() {
        slot.start_held(fs_ref, |_| Spawn::Inline, fs.tasks(), start);
    } else {
        slot.start_held_later(fs_ref, |_| Spawn::Inline, fs.tasks(), start, &trans.queued_writes);
    }
}

impl BtreeTrans<'_> {
    pub(crate) fn start_queued_writes(&self) {
        if !self.queued_writes.is_empty() {
            self.set_srcu_io_submitted(true);
            self.queued_writes.start_all();
        }
    }
}

#[cold]
fn lifecycle_violated(fs: &Fs, b: &BtreeNode, ty: BtreeWriteType, old: BtreeNodeFlags) -> ! {
    panic!("btree node write lifecycle invariant violated at {}\n  written: {}\n  will_make_reachable: {:x}\n  \
            flags: {}\n  started from: {:?}\n  write_type: {}",
           b.pos_to_text(fs), b.written.get(), b.will_make_reachable.raw(), b.flags, old, ty as u32);
}

/// A node's unwritten bsets and whiteouts, sorted into one bset in a bounce
/// buffer: in a BtreeNodeFirstEntry if it's the node's first, else a
/// BtreeNodeEntry.
pub struct BsetWrite {
    bounce:  Bounce<'static>,
    first:   bool,
    keys_at: usize,
    bytes:   usize,
    sectors: u16,
}

impl BsetWrite {
    /// In @bounce's buffer: None if there's nothing to write, or no buffer.
    fn build(fs: &'static Fs, claim: &mut WriteClaim<'_>, contents: &NodeContents,
             bounce: fn(&'static Fs, usize) -> Option<Bounce<'static>>) -> Option<Self> {
        if let Some(mut sorted) = sort_whiteouts(fs, &claim.keys(contents)) {
            let w = claim.unwritten_whiteouts(contents);
            w.copy_from_slice(&sorted.u64s()[..w.len()]);
        }

        let b = claim.0;
        let keys = claim.keys(contents);
        let written = usize::from(b.flags.nr_written_bsets(Relaxed));
        let whiteouts = b.unwritten_whiteouts();
        let mut runs = WriteSortRuns::default();

        let first = b.written.get() == 0;
        let (mut bytes, keys_at) = if first {
            (size_of::<Head<BtreeNodeFirstEntry>>(), offset_of!(Head<BtreeNodeFirstEntry>, keys))
        } else {
            (size_of::<Head<BtreeNodeEntry>>(), offset_of!(Head<BtreeNodeEntry>, keys))
        };

        bytes += whiteouts.len() * size_of::<u64>();

        let mut seq = 0;
        for t in keys.sets().skip(written) {
            let i = t.bset();
            bytes += i.u64s() * size_of::<u64>();
            runs.add(t.first_offset() as usize..t.end_offset as usize);
            seq = seq.max(i.journal_seq.get());
        }

        assert!(first || seq != 0);

        /* Slack for varint::decode_fast(), which reads up to 7 bytes past the end: */
        bytes += 8;

        /* buffer must be a multiple of the block size */
        bytes = bytes.next_multiple_of(fs.block_bytes() as usize);

        let mut bounce = bounce(fs, bytes)?;
        let buf = bounce.as_bytes_mut();

        if first {
            *cast_plain_mut::<Head<BtreeNodeFirstEntry>>(buf).expect(HEADER) = **contents.data();
        } else {
            cast_plain_mut::<Head<BtreeNodeEntry>>(buf).expect(HEADER).keys = *contents.data().keys;
        }
        let i = bset_at(buf, keys_at);

        i.journal_seq = Le64::new(seq);
        i.set_u64s(0);

        runs.add(whiteouts.clone());
        i.set_separate_whiteouts(false);

        let dst = cast_plain_slice_mut(&mut buf[keys_at + size_of::<Head<Bset>>()..])
            .expect("a bset's keys, in its write's buffer");
        let u64s = runs.sort_keys_keep_unwritten_whiteouts(&keys, dst);
        let i = bset_at(buf, keys_at);
        i.set_u64s(i.u64s() + u64s);

        b.whiteout_u64s.set(b.whiteout_u64s.get() - whiteouts.len() as u16);

        assert!(!first || i.u64s() == contents.data().keys.u64s());

        /* do we have data to write? */
        if !first && i.u64s() == 0 {
            return None;
        }

        let bytes_to_write = keys_at + size_of::<Head<Bset>>() + i.u64s() * size_of::<u64>();
        let sectors_to_write = (bytes_to_write.next_multiple_of(fs.block_bytes() as usize) >> 9) as u16;

        if let Some(v2) = BkeySC::from(b.key(contents)).arm::<BtreePtrV2>().filter(|_| first) {
            assert!(v2.v().sectors_written.get() == sectors_to_write);
        }

        buf[bytes_to_write..(sectors_to_write as usize) << 9].fill(0);

        let i = bset_at(buf, keys_at);
        assert!(b.written.get() + sectors_to_write <= fs.btree_sectors() as u16);
        assert!(i.big_endian() == cfg!(target_endian = "big"));
        assert!(i.seq == contents.data().keys.seq);

        i.version.set(fs.sb.version.get());
        i.set_offset(b.written.get());
        i.set_csum_type(fs.meta_checksum_type());

        Some(Self { bounce, first, keys_at, bytes: bytes_to_write, sectors: sectors_to_write })
    }

    fn bset(&mut self) -> &mut Head<Bset> {
        bset_at(&mut self.bounce, self.keys_at)
    }

    /// Its keys include ones journalled at @seq.
    pub(crate) fn add_journal_seq(&mut self, seq: u64) {
        if self.first {
            BtreeNodeFirstEntry::<Unvalidated>::of_mut(&mut self.bounce).bset_mut().add_journal_seq(seq)
        } else {
            BtreeNodeEntry::<Unvalidated>::of_mut(&mut self.bounce).bset_mut().add_journal_seq(seq)
        }
    }

    fn validate(&mut self, fs: &Fs, b: &BtreeNode, contents: &NodeContents) -> Result<(), BchError> {
        if self.first {
            validate_bset_for_write(fs, b, contents, BtreeNodeFirstEntry::<Unvalidated>::of_mut(&mut self.bounce))
        } else {
            validate_bset_for_write(fs, b, contents, BtreeNodeEntry::<Unvalidated>::of_mut(&mut self.bounce))
        }
    }

    fn seal(&mut self, fs: &Fs, b: &BtreeNode, contents: &NodeContents) -> Result<(), BchError> {
        let i = self.bset();

        /* validate_bset() will be modifying: */
        let validate_before_checksum = i.csum_type().is_encryption() ||
            i.version.get() < MetadataVersion::CURRENT;

        /* if we're going to be encrypting, check metadata validity first: */
        if validate_before_checksum {
            self.validate(fs, b, contents)?;
        }

        let offset = (b.written.get() as u32) << 9;
        let ret = if self.first {
            seal_bset(fs, BtreeNodeFirstEntry::<Unvalidated>::of_mut(&mut self.bounce), offset)
        } else {
            seal_bset(fs, BtreeNodeEntry::<Unvalidated>::of_mut(&mut self.bounce), offset)
        };
        if let Err(e) = ret {
            fs_fatal_error!(fs, "encrypting btree node: {}", e);
            return Err(e);
        }

        /* if we're not encrypting, check metadata after checksumming: */
        if !validate_before_checksum {
            self.validate(fs, b, contents)?;
        }
        Ok(())
    }

    fn len(&self) -> usize {
        (self.sectors as usize) << 9
    }
}

pub fn post_write_cleanup(fs: &Fs, b: &mut LockedNode<'_, BtreeNode, Write>) -> bool {
    if !b.flags.just_written(Relaxed) {
        return false;
    }

    b.flags.set_just_written(false, Relaxed);

    /*
     * XXX: decide if we really want to unconditionally sort down to a
     * single bset:
     */
    let written = b.flags.nr_written_bsets(Relaxed);
    let invalidated_iter = if written > 1 {
        btree_node_sort(fs, b.node(), b.contents_mut(), 0, written.into());
        true
    } else {
        drop_whiteouts(b.node(), b.contents_mut(), CompactMode::COMPACT_ALL)
    };

    let (b, contents) = (b.node(), b.contents_mut());
    btree_node_set_needs_whiteout(b, contents, 0..contents.sets().len());

    /*
     * If later we don't unconditionally sort down to a single bset, we have
     * to ensure this is still true:
     */
    assert!(contents.sets()[0].end_offset as usize <= b.written_end());

    maybe_new_bset(fs, b, contents);
    build_aux_trees(b, contents);

    invalidated_iter
}

/// btree_node_write_if_need()
pub(crate) fn node_write_if_need(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, idx: PathIdx, level: Level) {
    node_write_trans(trans, paths, idx, level, BtreeWriteType::initial, BtreeWriteFlags::only_if_need)
}

/// Path @idx's node at @level written. Held for read, the path's level is
/// upgraded to intent for it, if it can be, and downgraded after: the path
/// says what's held throughout.
pub(crate) fn node_write_trans(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                               ty: BtreeWriteType, flags: BtreeWriteFlags) {
    let fs = trans.fs();
    let read = paths[idx].locked_type(level) == BTREE_NODE_READ_LOCKED;

    if read && !paths[idx].try_upgrade_level(level) {
        node_write(trans, paths[idx].locked_btree_node(level).expect("a node to write, held by its path"), ty, flags);
        return;
    }

    let just_written = {
        let b = paths[idx].locked_btree_node(level).expect("a node to write, held by its path");
        assert!(!six_lock_write_held(b.c.lock.six()), "node_write_trans() of a node held for write: node_write_locked()");
        node_write(trans, b, ty, flags);
        b.flags.just_written(Relaxed)
    };

    /* don't cycle lock unnecessarily: */
    if just_written {
        if let Some(mut b) = paths[idx].trylock_write::<BtreeNode>(level, crate::ret_ip!()) {
            post_write_cleanup(fs, &mut b);
            trans.node_unlock_write(paths, idx, level);
        }
    }

    if read {
        paths[idx].downgrade_level(level);
    }
}

/// node_write_trans(), of a node held for write.
pub(crate) fn node_write_locked(trans: &BtreeTrans<'_>, b: &mut LockedNode<'_, BtreeNode, Write>,
                                ty: BtreeWriteType, flags: BtreeWriteFlags) {
    let fs = trans.fs();
    node_write(trans, b.held(), ty, flags);
    if b.flags.just_written(Relaxed) {
        post_write_cleanup(fs, b);
    }
}

/*
 * Initialize a new (unwritten) bset that can then be inserted into.
 *
 * Safe to call if there already is an unwritten bset - will only add a new bset
 * if @b doesn't already have one. If it sorted, the paths' iterators at @b have
 * to be reinitialized: whether it did.
 */
pub(in crate::btree) fn init_next(trans: &BtreeTrans<'_>, b: &mut LockedNode<'_, BtreeNode, Write>) -> bool {
    let fs = trans.fs();
    let mut reinit_iter = false;

    ebug_assert!(six_lock_counts(b.c.lock.six())[SixLockType::SIX_LOCK_write] != 0);
    let contents = b.contents();
    assert!(!b.bset_written(1));
    assert!(!b.flags.just_written(Relaxed));

    if contents.sets().len() == MAX_BSETS as usize &&
        !b.flags.write_in_flight(Relaxed) &&
        contents.should_compact_all(fs)
    {
        node_write_locked(trans, b, BtreeWriteType::init_next_bset, BtreeWriteFlags::empty());
        reinit_iter = true;
    }

    if b.contents().sets().len() == MAX_BSETS as usize &&
        btree_node_compact(fs, b)
    {
        reinit_iter = true;
    }

    let (n, contents) = (b.node(), b.contents_mut());
    assert!(contents.sets().len() < MAX_BSETS as usize);

    maybe_new_bset(fs, n, contents);
    build_aux_trees(n, contents);
    reinit_iter
}

/* A new bset - and if it's for the journal, the bsets before it a pending write */
fn maybe_new_bset(fs: &Fs, b: &BtreeNode, contents: &mut NodeContents) {
    let Some((bne, pending)) = b.want_new_bset(contents, fs) else { return };

    if pending && !seal_pending_write(fs, b, contents) {
        return;
    }

    b.bset_init_next(contents, bne);

    if pending {
        let _ = b.flags.fetch_update(SeqCst, Relaxed, |f| Some(f
            .with_prev_write_pending(true)
            .with_prev_write_blocked(f.write_blocked())
            .with_need_write(false)
            .with_write_blocked(false)
            .with_pin_flushed(false)
            .with_write_idx((f.write_idx() + 1) % NR_WRITES)));
    }
}

/*
 * The bsets before the new one and the whiteouts, a write of their own, built
 * now: their keys are written keys from here, as the whiteout optimizations
 * assume all that's unwritten goes out in one write. Without a bounce, no
 * pending write.
 */
fn seal_pending_write(fs: &Fs, b: &BtreeNode, contents: &mut NodeContents) -> bool {
    let sets = usize::from(b.flags.nr_written_bsets(Relaxed))..contents.sets().len();
    let fs_ref = unsafe { BackRef::new(fs) };
    let Some(w) = BsetWrite::build(unsafe { fs_ref.get() }, &mut WriteClaim(b), contents, Bounce::try_new) else {
        return false;
    };
    fs.btree.interior_updates.set_pending_write(b, w);

    b.flags.set_nr_written_bsets(sets.end as u8, Relaxed);
    btree_node_set_needs_whiteout(b, contents, sets);
    true
}

impl Fs {
    /*
     * Force-complete in-flight btree writes when a clean shutdown can't finish
     * (journal in error / emergency RO).
     *
     * The clean-shutdown loop in stop_rw() relies on dirty nodes being
     * written out through the normal journal-flush path; when the journal is dead
     * those writes can't make progress and dirty nodes are stuck. Walk live[].dirty
     * (the only place dirty nodes can live — see the invariant assertion in
     * btree_node_transition_state()) and:
     *
     *   - clear dirty so write_done()'s cmpxchg, when an
     *     in-flight write of one of these nodes finishes, won't re-arm the write
     *   - settle cache_state from the bits via live_state(): nodes
     *     with write_in_flight still set stay DIRTY (the transition is a no-op),
     *     nodes with neither bit set move to CLEAN
     *
     * Then wait for any actual in-flight writes to drain. write_task()
     * fast-paths on fs.journal.error() so even on a dead journal write_in_flight
     * gets cleared (synchronously via the !rearm branch of write_done()),
     * which then calls btree_node_write_done_clean() to complete the
     * DIRTY → CLEAN transition.
     *
     * Caller must guarantee fs.journal.error() is set so the completion fast-paths
     * and so no new writes are submitted concurrently.
     */
    pub fn btree_cancel_all_writes(&self) {
        {
            let mut lists = self.btree.cache.lock.lock();
            for i in 0..lists.live.len() {
                let mut walk = unsafe { Walk::new(&mut lists, |l| &mut l.live[i].dirty) };
                while let Some((lists, b)) = walk.next() {
                    self.btree_node_clear_dirty(b);
                    let _ = self.btree_node_transition_state(Some(lists), b, b.live_state());
                }
            }
        }

        self.btree_flush_all_writes();
    }

    /// Every node's @flag - a read or a write in flight - waited out: whether
    /// there were any.
    fn btree_flush_all(&self, flag: fn(&BtreeNodeFlags) -> bool) -> bool {
        let mut ret = false;

        /*
         * Every node, whatever its state: FREEABLE nodes too, as the cache
         * state machine permits them to have a write in flight -
         * btree_node_write_done_clean() only transitions DIRTY → CLEAN when
         * the node is currently DIRTY, so when reclaim moves a node to
         * FREEABLE while its write is still in flight the node legitimately
         * stays on bc->freeable until the write finishes. Going-RO needs
         * drained writes for the asserts in the cache's placed_drop()'s
         * freeable walk.
         *
         * One pass, each flagged node waited on in turn.
         */
        // off bc->nodes only by node_mem_free(), at the cache's exit
        for (_, b) in unsafe { self.btree.cache.nodes.items_from_unguarded(0) } {
            if flag(&b.flags.load(Relaxed)) {
                b.wait_on_flag(flag);
                ret = true;
            }
        }
        ret
    }

    pub fn btree_flush_all_reads(&self) -> bool {
        self.btree_flush_all(BtreeNodeFlags::read_in_flight)
    }

    pub fn btree_flush_all_writes(&self) -> bool {
        self.btree_flush_all(BtreeNodeFlags::write_in_flight)
    }

    #[cold]
    pub fn btree_write_stats_to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(20);
        out.tabstop_push(10);

        prt!(out, "\tnr\tsize\n");

        for (ty, s) in self.btree.write_stats.iter() {
            let nr = s.nr.load(Relaxed) as u64;
            let bytes = s.bytes.load(Relaxed) as u64;

            prt!(out, "{ty}:\t{nr}\t{}\n", HumanReadable(if nr != 0 { bytes / nr } else { 0 }));
        }
    }
}
