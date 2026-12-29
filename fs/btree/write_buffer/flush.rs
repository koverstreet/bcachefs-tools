// SPDX-License-Identifier: GPL-2.0

//! A btree's write buffer flushed: its keys sorted by position, deduplicated,
//! and inserted a leaf at a time - the fast path, the leaf write locked across
//! its keys - or, those that can't be, a commit each in journal order.
//!
//! A flush's keys are sparse across the btree, and reading the leaf a key goes
//! to waits. So when a key's traverse reaches a leaf other than the last key's,
//! the leaf of the first key past its end is read ahead, from their parent,
//! while this one is filled. Not a next key past the parent, nor in journal
//! replay, when a parent's keys aren't all there is of its children.

use core::sync::atomic::fence;
use crate::alloc::{accounting, accounting_mem};
use crate::btree::async_ops::AsyncBtreeOp;
use crate::btree::bkey::{BKEY_U64S, BkeySC, POS_MIN};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::node::iter::KeyIter;
use crate::btree::traverse::level_init_iter;
use sum_refinements::Form;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts,
    TransAttempt, UpdateTriggerFlags, Watermark};
use crate::btree::node::BtreeWriteType;
use crate::btree::locking::BtreeBkeyCachedCommon;
use crate::btree::path::{NodePtr, PathIdx, Paths};
use crate::btree::write::{node_write_trans, BtreeWriteFlags};
use crate::btree::write_buffer::keys::Shard;
use crate::btree::write_buffer::{insert_checks, resize_gfp, wb_btree_to_btree,
    BtreeWriteBufferedKey, Buf, Flushing, FlushingGuard, FsBtreeWriteBuffer, IncGuard,
    WB_RESIZE_GFP, WbFlushCaller, WbKeyRef};
use crate::data_structures::dst_room::Cursor;
use crate::data_structures::sort::heapsort_by_lt;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{Bkey, Btree, Level};
use crate::fs::FsFlag as Flag;
use crate::journal::journal::JournalFlag;
use crate::locking::MemallocFlags;
use crate::os::kernel::{num_online_cpus, race_fault};
use crate::os::time::Instant;
use crate::util::alloc::Vec;
use crate::util::par::{self, Backend};
use crate::util::projections::VolatileWriter;
use crate::util::time_stats::TimeStat;
use crate::{btree_trans, fs_fatal_error, prt};

#[derive(Clone, Copy, Default)]
struct FlushCounters {
    fast:     usize,
    noop:     usize,
    slowpath: usize,
}

pub(super) fn move_keys_from_inc_to_flushing(wb: &FsBtreeWriteBuffer, inc: &mut IncGuard<'_>,
                                             flushing: &mut FlushingGuard<'_>) {
    let fs = wb.fs();
    let j = &fs.journal;
    let (inc, inc_live) = inc.parts();
    let (Flushing { keys: flushing, sorted }, live) = flushing.parts();

    if inc.keys.is_empty() {
        return;
    }
    let inc = &mut inc.keys;

    wb.pin_add(Buf::Flushing, inc.seq(0));

    /* Best-effort resizes; may fail under memory pressure - see WB_RESIZE_GFP */
    let _ = flushing.resize(&live.keys, (1 << 20).min(flushing.len() + inc.len()), WB_RESIZE_GFP);
    let _ = resize_gfp(sorted, flushing.capacity(), WB_RESIZE_GFP);
    live.sorted.set(sorted.len(), sorted.capacity());

    /*
     * Each sorted entry references one key, and each key is at least
     * BKEY_U64s u64s, so this is a conservative bound on the number
     * of u64s we can put in flushing while still being able to sort them.
     */
    let sorted_can_address = sorted.capacity() * BKEY_U64S;
    let room = flushing.capacity().min(sorted_can_address);

    if flushing.is_empty() && sorted_can_address >= inc.len() {
        /* Fast path: flushing is empty, just swap the buffers */
        flushing.swap(&live.keys, inc, inc_live);
    } else if flushing.len() + inc.len() <= room {
        /* All of inc fits: bulk copy */
        flushing.append(&live.keys, inc, inc_live);
    } else {
        /* Partial copy: move as many keys as will fit */
        flushing.move_from(&live.keys, inc, inc_live, room);
    }

    /*
     * wb_pin_le() reads inc before flushing without taking locks; make sure
     * clearing inc cannot become visible before the flushing pin is visible.
     */
    fence(core::sync::atomic::Ordering::Release);

    if inc.is_empty() {
        wb.pin_drop(Buf::Inc);
    } else {
        wb.pin_update(Buf::Inc, inc.seq(0));
    }

    if j.flags.get(JournalFlag::low_on_wb) && !fs.btree_write_buffer_must_wait() {
        j.set_watermark(&mut j.lock.lock());
    }

    assert!(sorted.capacity() * BKEY_U64S >= flushing.len());
}

#[inline(never)]
fn flush_one_slowpath<'a>(t: &'a TransAttempt<'a>, iter: &BtreeIter<'a>, wb: &mut BtreeWriteBufferedKey)
    -> Result<(), BchError>
{
    let trans = t.trans();

    trans.node_unlock_write(&mut trans.paths(), iter.path, Level::LEAF);

    t.set_journal_seq_to_pin(wb.journal_seq);

    t.update(iter, t.bkey_copy(&wb.k)?, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    t.commit(None, CommitOpts::new()
             .watermark(Watermark::reclaim)
             .flags(CommitFlags::NO_ENOSPC |
                    CommitFlags::NO_CHECK_RW |
                    CommitFlags::NO_JOURNAL_RES |
                    CommitFlags::NO_SKIP_NOOPS |
                    CommitFlags::JOURNAL_RECLAIM))
}

fn traverse_prefetching_next<'a>(t: &'a TransAttempt<'a>, iter: &mut BtreeIter<'a>, refs: &[WbKeyRef],
                                 prev_leaf: &mut NodePtr<BtreeBkeyCachedCommon>) -> Result<(), BchError>
{
    iter.traverse(t)?;

    let leaf = t.trans().paths()[iter.path].node(Level::LEAF);
    if leaf == *prev_leaf {
        return Ok(());
    }
    *prev_leaf = leaf;
    prefetch_next_leaf(t, iter, refs)
}

#[inline(never)]
fn prefetch_next_leaf<'a>(t: &'a TransAttempt<'a>, iter: &BtreeIter<'a>, refs: &[WbKeyRef]) -> Result<(), BchError> {
    let trans = t.trans();
    if trans.journal_replay_not_finished() {
        return Ok(());
    }
    let fs = trans.fs();
    let mut paths = trans.paths();
    let parent_level = Level::LEAF.parent().expect("a leaf has a parent level");
    let mut child = BkeyBuf::new();
    let btree = {
        let path = &paths[iter.path];
        let Some(leaf) = path.locked_btree_node(Level::LEAF) else { return Ok(()) };
        let leaf_end = leaf.key().k.p;

        let Some(next) = refs.get(refs.partition_point(|r| r.pos <= leaf_end)) else { return Ok(()) };
        let Some(parent) = path.locked_btree_node(parent_level) else { return Ok(()) };
        if next.pos > parent.key().k.p {
            return Ok(());
        }

        let keys = parent.keys(parent.contents());
        let mut node_iter = KeyIter::default();
        level_init_iter(&mut node_iter, fs, &keys, &next.pos.into(), parent_level);
        let Some(k) = node_iter.peek(&keys) else { return Ok(()) };
        let Ok(()) = child.set(keys.disassemble(k, &mut Bkey::new()));
        path.btree_id()
    };

    trans.btree_node_prefetch(&mut paths, None, child.as_ref(), btree, Level::LEAF)?;
    trans.relock_from(&mut paths)
}

#[inline(always)]
fn flush_one<'a>(
    t:                      &'a TransAttempt<'a>,
    wbb:                    &FsBtreeWriteBuffer,
    iter:                   &mut BtreeIter<'a>,
    wb:                     &mut BtreeWriteBufferedKey,
    write_locked:           &mut bool,
    accounting_accumulated: &mut bool,
    cnt:                    &mut FlushCounters,
) -> Result<(), BchError> {
    let trans = t.trans();
    let fs = trans.fs();

    ebug_assert!(wb.journal_seq != 0);
    ebug_assert!(wbb.pin(Buf::Flushing).seq() != 0);
    ebug_assert!(wbb.pin(Buf::Flushing).seq() <= wb.journal_seq);

    if !*accounting_accumulated && wb.k.is::<accounting::Accounting>() {
        let mut u = Bkey::new();
        let k = iter.path_peek_slot(t, &mut u);

        if k.is::<accounting::Accounting>() {
            accounting::accumulate(&mut wb.k, k);
        }
        if accounting::is_zero(BkeySC::from(&wb.k)) {
            accounting_mem::flushed_zero(fs, &wb.k);
        }
    }
    *accounting_accumulated = true;

    let mut paths = trans.paths();

    /*
     * We can't clone a path that has write locks: unshare it now, before
     * set_pos and traverse():
     */
    if paths[iter.path].ref_ > 1 {
        iter.path = trans.path_make_mut_clone(&mut paths, iter.path, true, crate::ret_ip!());
    }

    let path = &paths[iter.path];
    let level = path.level().expect("a traversed path, at a node");
    let l = path.locked_btree_node(level).expect("a traversed path has its node");
    let mut old_u = Bkey::new();
    let old = path.l[level].iter.peek_all()
        .map(|p| l.keys(l.contents()).disassemble(p, &mut old_u))
        .filter(|old| old.k.p == wb.k.k.p);

    if old.is_some_and(|old| old.and_val_eq(BkeySC::from(&wb.k))) {
        cnt.noop += 1;
        return Ok(());
    }

    if !*write_locked {
        trans.node_lock_write_prep(t, &mut paths.paths_and_updates(), iter.path, Level::LEAF)?;
        *write_locked = true;
    }

    let b = paths[iter.path].locked_btree_node(Level::LEAF).expect("a traversed path has its leaf");
    if !b.insert_fits(b.contents(), fs, usize::from(wb.k.k.u64s)) {
        *write_locked = false;
        drop(paths);
        return flush_one_slowpath(t, iter, wb);
    }

    ebug_assert!(wb.k.k.p == paths[iter.path].pos);

    let seq = wb.journal_seq;
    trans.insert_key_leaf(t, &mut paths.paths_and_updates(), iter.path, iter.path, &mut wb.k, seq, |b| {
        if b.needs_merge(b.contents(), fs, 0) {
            fs.async_btree_op(b.node(), b.contents(), AsyncBtreeOp::Merge);
        }
    });
    cnt.fast += 1;

    Ok(())
}

/*
 * Update a btree with a write buffered key using the journal seq of the
 * original write buffer insert.
 *
 * It is not safe to rejournal the key once it has been inserted into the write
 * buffer because that may break recovery ordering. For example, the key may
 * have already been modified in the active write buffer in a seq that comes
 * before the current transaction. If we were to journal this key again and
 * crash, recovery would process updates in the wrong order.
 */
fn btree_write_buffered_insert(t: &TransAttempt<'_>, btree: Btree, wb: &mut BtreeWriteBufferedKey)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::new(t, btree, wb.k.k.start_pos(), BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);

    t.set_journal_seq_to_pin(wb.journal_seq);

    iter.traverse(t)?;
    t.update(&iter, t.bkey_copy(&wb.k)?, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

/// The flush's leave to begin attempts, which is trans_attempt.rs's alone
/// otherwise: its attempt spans keys while it holds a leaf write locked.
pub(in crate::btree) struct FlushKey(());

/*
 * Flush a contiguous slice of wb->sorted ([start, end)) via the fastpath.
 *
 * The slice is keyspace-disjoint by construction (sorted by btree, pos), so
 * multiple calls with non-overlapping ranges and independent btree_trans's
 * may safely run in parallel: the only shared writes are to
 * wb->flushing.keys.data[i->idx] for i in [start, end), which is per-slice.
 *
 * Same-pos coalesce-and-accumulate is done by the caller before this runs
 * (and only for accounting), so each slice is duplicate-free and sharding is
 * straightforward.
 */
fn flush_sorted_range(
    trans:                  &BtreeTrans<'_>,
    wb:                     &FsBtreeWriteBuffer,
    mut shard:              Shard<'_>,
    accounting_replay_done: bool,
    cnt:                    &mut FlushCounters,
) -> Result<(), BchError> {
    let fs = trans.fs();
    let btree = wb_btree_to_btree(wb.wb_btree());
    let memory_tight = fs.system_memory_usage_high();
    let mut write_locked = false;
    let mut ret = Ok(());

    let (_scope, t) = trans.begin_flush(FlushKey(()));

    let mut iter = BtreeIter::new(t, btree, POS_MIN, BtreeIterFlags::INTENT | BtreeIterFlags::ALL_SNAPSHOTS);
    let refs = shard.refs();
    let mut prev_leaf = NodePtr::null();

    for i in 0..shard.len() {
        for n in i + 1..(i + 4).min(shard.len()) {
            shard.prefetch(n);
        }

        let k = shard.key(i);

        ret = insert_checks(fs, btree, &k.k);
        if ret.is_err() {
            break;
        }

        assert!(k.journal_seq != 0);

        if !accounting_replay_done &&
            k.k.is::<accounting::Accounting>() {
            cnt.slowpath += 1;
            continue;
        }

        {
            let mut paths = trans.paths();

            if write_locked {
                let leaf_end = paths[iter.path].locked_btree_node(Level::LEAF).expect("write locked").key().k.p;

                if k.k.k.p > leaf_end {
                    trans.node_unlock_write(&mut paths, iter.path, Level::LEAF);
                    write_locked = false;
                    write_leaf_under_pressure(trans, &mut paths, iter.path, memory_tight);
                }
            }

            iter.set_pos_in(&mut paths, k.k.k.p.into());
            paths[iter.path].set_preserve(false);
        }

        let mut accounting_accumulated = false;
        let r = loop {
            if race_fault() {
                break fs.throw(Errcode::journal_reclaim_would_deadlock);
            }

            let r = traverse_prefetching_next(t, &mut iter, refs, &mut prev_leaf)
                .and_then(|()| flush_one(t, wb, &mut iter, k, &mut write_locked,
                                         &mut accounting_accumulated, cnt));
            if !write_locked {
                t.next();
            }
            match r {
                Err(e) if e.is_restart() => continue,
                r => break r,
            }
        };

        match r {
            Ok(()) => k.journal_seq = 0,
            Err(e) if e == Errcode::journal_reclaim_would_deadlock.into() => cnt.slowpath += 1,
            Err(e) => {
                ret = Err(e);
                break;
            }
        }
    }

    if write_locked {
        let mut paths = trans.paths();
        trans.node_unlock_write(&mut paths, iter.path, Level::LEAF);
        write_leaf_under_pressure(trans, &mut paths, iter.path, memory_tight);
    }

    ret
}

/// Not a new leaf's first write: that's its interior update's.
fn write_leaf_under_pressure(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, path: PathIdx, memory_tight: bool) {
    let written = paths[path].locked_btree_node(Level::LEAF).expect("a leaf the flush holds").written.get() != 0;

    if written && (memory_tight || trans.fs().btree.cache.mostly_dirty()) {
        node_write_trans(trans, paths, path, Level::LEAF, BtreeWriteType::write_buffer, BtreeWriteFlags::empty());
    }
}

/*
 * Sharded fastpath. Threshold and shard cap are deliberately conservative:
 * fork/join + per-shard btree_trans setup isn't free, and we need each
 * shard to do enough work to amortize that. Tune empirically.
 */
const WB_FLUSH_SHARD_MIN_KEYS: usize = 1 << 11;

fn flush_n_shards(n_keys: usize) -> usize {
    (n_keys / WB_FLUSH_SHARD_MIN_KEYS).clamp(1, num_online_cpus() as usize)
}

fn flush_sorted_sharded(
    trans:                  &BtreeTrans<'_>,
    wb:                     &FsBtreeWriteBuffer,
    mut sorted:             Shard<'_>,
    shards_total:           &VolatileWriter<u64>,
    accounting_replay_done: bool,
    cnt:                    &mut FlushCounters,
) -> Result<(), BchError> {
    let fs = trans.fs();
    let n_shards = flush_n_shards(sorted.len());

    *shards_total.place() += n_shards as u64;

    let cnts = if n_shards > 1 { Vec::from_elem(FlushCounters::default(), n_shards).ok() } else { None };

    if let Some(mut cnts) = cnts {
        let wb_idx = wb.idx.get() as usize;
        let mut spawn_failed = false;
        let ret = par::scope_freezable(Backend::FreezeInPlace(&fs.btree.write_buffer_shard_wq), fs.tasks(), |sc| {
            for (shard, cnt) in sorted.split(n_shards).zip(cnts.iter_mut()) {
                let queued_time = Instant::now();

                sc.spawn(format_args!("btree_write_buffer_flush_shard"), move || {
                    // The flush's NOIO scope is its own thread's, and a shard
                    // runs on another: it takes its own. Without it, a node
                    // fill's allocation here reclaims by writing to swap; with
                    // swap on bcachefs that write waits on key cache room,
                    // journal reclaim, and the node locks this shard holds
                    // while it waits.
                    let _noio = MemallocFlags::noio();
                    let trans = btree_trans!(fs);
                    let wb = &fs.btree.write_buffer[wb_idx];

                    fs.time(TimeStat::btree_write_buffer_flush_shard_sched_delay)
                        .update(queued_time);

                    fs.time(TimeStat::btree_write_buffer_flush_shard_work)
                        .time(|| flush_sorted_range(&trans, wb, shard, accounting_replay_done, cnt))
                }).inspect_err(|_| spawn_failed = true)?;
            }
            Ok(())
        });

        if !spawn_failed {
            for s in cnts.iter() {
                cnt.fast     += s.fast;
                cnt.noop     += s.noop;
                cnt.slowpath += s.slowpath;
            }
            return ret;
        }
    }

    /* One shard, or OOM: the single-shard inline path. */
    flush_sorted_range(trans, wb, sorted, accounting_replay_done, cnt)
}

pub(super) fn flush_locked(trans: &BtreeTrans<'_>, wb: &FsBtreeWriteBuffer, g: &mut FlushingGuard<'_>,
                           caller: WbFlushCaller) -> Result<(), BchError> {
    let fs = trans.fs();
    let j = &fs.journal;
    let btree = wb_btree_to_btree(wb.wb_btree());
    let mut cnt = FlushCounters::default();
    let mut could_not_insert = 0;
    let accounting_replay_done = fs.flags.get(Flag::accounting_replay_done);

    /*
     * The flush allocates under the write buffer locks (flush shards, key
     * array resizes), and with swap on bcachefs those locks are on the
     * reclaim path - all of flush runs NOIO so allocations can't recurse
     * into the IO this flush is needed to complete:
     */
    let _noio = MemallocFlags::noio();

    j.error()?;

    if g.keys.is_empty() {
        move_keys_from_inc_to_flushing(wb, &mut wb.inc.lock(), g);
    } else if let Some(mut inc) = wb.inc.try_lock() {
        move_keys_from_inc_to_flushing(wb, &mut inc, g);
    }

    if g.keys.is_empty() {
        return Ok(());
    }

    let start_time = Instant::now();
    let nr_flushing = g.keys.len();

    let (Flushing { keys, sorted }, live) = g.parts();

    let cur_seq = fs.journal_cur_seq();
    sorted.clear();
    for (i, k) in keys.with_idxs() {
        assert!(k.journal_seq <= cur_seq);
        let r = WbKeyRef::new(i, k.k.k.p);
        if sorted.push_within_capacity(r).is_err() {
            panic!("Overflowed wb->sorted at {}, flushing size {}", sorted.len(), keys.len());
        }
    }

    /*
     * We first sort so that we can detect and skip redundant updates, and
     * then we attempt to flush in sorted btree order, as this is most
     * efficient.
     *
     * However, since we're not flushing in the order they appear in the
     * journal we won't be able to drop our journal pin until everything is
     * flushed - which means this could deadlock the journal if we weren't
     * passing BCH_TRANS_COMMIT_journal_reclaim. This causes the update to fail
     * if it would block taking a journal reservation.
     *
     * If that happens, simply skip the key so we can optimistically insert
     * as many keys as possible in the fast path.
     */
    heapsort_by_lt(sorted, |l, r| l < r);

    /*
     * Pre-flush dedup: collapse adjacent same-pos entries.
     *
     * After wb_sort, same-pos keys sit adjacent in wb->sorted, ordered
     * by idx (which is journal-insertion order: lower idx = earlier
     * write). For all btrees we drop the older entry in each same-pos
     * run and keep the newest. For accounting, where each entry is a
     * delta, we first accumulate the older value into the newer one,
     * yielding a single combined delta per pos.
     *
     * The dropped entry's journal_seq must be zeroed: the slowpath and
     * could_not_insert compaction iterate wb->flushing.keys directly
     * (not wb->sorted), and retain anything with non-zero journal_seq.
     * If we leave the dropped accounting entry alive in flushing, the
     * next flush's dedup would re-accumulate the already-accumulated
     * value into the survivor, multiplying the delta.
     *
     * This must run single-threaded before the sharded fastpath: the
     * partitioner splits wb->sorted by index, so a same-pos run
     * straddling a shard seam would otherwise be flushed in
     * non-deterministic order — an older write could clobber a newer
     * one. Collapsing same-pos runs here removes the constraint
     * entirely; shards see a slice with at most one entry per pos and
     * don't need to depend on sort-order semantics.
     */
    sorted.dedup_by(|newer, older| {
        if !newer.same_pos(older) {
            return false;
        }
        let (k, n) = unsafe { keys.pair_mut(older.idx(), newer.idx()) };

        /* Accounting: accumulate older delta into newer entry. */
        if k.k.is::<accounting::Accounting>() && n.k.is::<accounting::Accounting>() {
            accounting::accumulate(&mut n.k, BkeySC::from(&k.k));
            n.journal_seq = n.journal_seq.min(k.journal_seq);
        }
        /* Drop older entry; newer wins. */
        k.journal_seq = 0;
        *older = *newer;
        true
    });
    live.sorted.set(sorted.len(), sorted.capacity());

    let ret = 'err: {
        let s = unsafe { Shard::new(keys, sorted) };
        if let Err(e) = flush_sorted_sharded(trans, wb, s, &live.nr_shards_total, accounting_replay_done, &mut cnt) {
            break 'err Err(e);
        }

        if cnt.slowpath != 0 {
            assert!(keys.iter().all(|k| k.journal_seq <= fs.journal_cur_seq()));

            /*
             * Flush in the order they were present in the journal, so that
             * we can release journal pins:
             * The fastpath zapped the seq of keys that were successfully flushed so
             * we can skip those here.
             */
            fs.event_inc_trace(events::write_buffer_flush_slowpath, |out| {
                prt!(out, "{}/{}", cnt.slowpath, keys.len())
            });

            heapsort_by_lt(sorted, |l, r| keys.seq(l.idx()) < keys.seq(r.idx()));

            for r in sorted.iter() {
                let k = unsafe { keys.get_mut(r.idx()) };
                if k.journal_seq == 0 {
                    continue;
                }

                assert!(k.journal_seq <= fs.journal_cur_seq());

                if !accounting_replay_done &&
                    k.k.is::<accounting::Accounting>() {
                    could_not_insert += 1;
                    continue;
                }

                if could_not_insert == 0 {
                    wb.pin_update(Buf::Flushing, k.journal_seq);
                }

                let ret = trans.commit_do(None,
                                          CommitOpts::new()
                                          .watermark(Watermark::reclaim)
                                          .flags(CommitFlags::JOURNAL_RECLAIM |
                                                 CommitFlags::NO_CHECK_RW |
                                                 CommitFlags::NO_ENOSPC |
                                                 CommitFlags::NO_JOURNAL_RES),
                                          |t| btree_write_buffered_insert(t, btree, k));
                if ret.is_err() {
                    break 'err ret;
                }

                k.journal_seq = 0;
            }

            /*
             * If journal replay hasn't finished with accounting keys we
             * can't flush accounting keys at all - condense them and leave
             * them for next time.
             *
             * Q: Can the write buffer overflow?
             * A Shouldn't be any actual risk. It's just new accounting
             * updates that the write buffer can't flush, and those are only
             * going to be generated by interior btree node updates as
             * journal replay has to split/rewrite nodes to make room for
             * its updates.
             *
             * And for those new acounting updates, updates to the same
             * counters get accumulated as they're flushed from the journal
             * to the write buffer - see the patch for eytzingcer tree
             * accumulated. So we could only overflow if the number of
             * distinct counters touched somehow was very large.
             */
            if could_not_insert != 0 {
                keys.retain_unflushed(&live.keys);
            }
        }
        Ok(())
    };

    if ret.is_err() || could_not_insert == 0 {
        wb.pin_drop(Buf::Flushing);
        keys.clear(&live.keys);
    }

    if let Err(e) = ret {
        fs_fatal_error!(fs, "{}", e);
    }

    fs.time(TimeStat::btree_write_buffer_flush).update(start_time);

    *live.nr_flushes.place()                     += 1;
    *live.nr_flushes_caller[caller].place() += 1;
    *live.nr_keys_flushed.place()                += nr_flushing as u64;
    *live.nr_keys_fast.place()                   += cnt.fast as u64;
    *live.nr_keys_slowpath.place()               += cnt.slowpath as u64;

    fs.event_inc_trace(events::write_buffer_flush, |out| {
        prt!(out, "flushed {} fast {} noop {}", nr_flushing, cnt.fast, cnt.noop)
    });

    if j.flags.get(JournalFlag::low_on_wb) &&
        !fs.btree_write_buffer_must_wait() {
        j.set_watermark(&mut j.lock.lock());
    }

    ret
}
