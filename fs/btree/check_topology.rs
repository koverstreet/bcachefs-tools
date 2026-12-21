// SPDX-License-Identifier: GPL-2.0

//! check_topology: every interior node's children checked against each other
//! and against it - gaps, overlaps, a last child that doesn't end where its
//! parent does - and repaired through journal keys, before the filesystem
//! goes read-write.
//!
//! Between steps the walk keeps only positions: each step's nodes are had by
//! node iterators at their keys, so a restart runs the step again.

use core::sync::atomic::Ordering::Relaxed;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BkeyI, BkeySC, POS_MIN, SPOS_MAX};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::cache::BtreeNodeCacheState;
use crate::btree::interior::{check_topology as node_check_topology, root_alloc_fake_trans};
use crate::btree::iter::{BtreeIterFlags, BtreeNodeIter, CommitFlags, TransAttempt};
use crate::btree::journal_overlay::{self, shoot_down_journal_keys, BtreeAndJournalIter};
use crate::btree::node::iter::KeyIter;
use crate::btree::node::{BtreeNode, NodeKey};
use crate::btree::node_scan::{btree_has_scanned_nodes, btree_node_is_stale, get_scanned_nodes, scan_found_nodes};
use crate::btree::path::{LockedNode, NodePtr, PathIdx, Paths};
use crate::btree::read::drop_keys_outside_node;
use crate::btree::trans::BtreeTrans;
use crate::util::errno::Errno;
use crate::data::extents_format::BtreePtrV2;
use crate::errcode::{BchError, Errcode};
use crate::format::{BTREE_MAX_DEPTH, Bkey, BkeyType, Bpos, Btree, Level};
use crate::fs::{btree_id_can_reconstruct, btree_id_recovers_from_scan, Fs};
use crate::init::recovery::{btree_lost_data, repair_drop_triggers};
use crate::sb::errors::FsckFlags;
use crate::util::{vstructs::{plain_bytes, plain_bytes_mut}, Printbuf};
use crate::{btree_trans, fsck_err_flags, message, mustfix_fsck_err, mustfix_fsck_err_on, prt};

type Node<'n> = LockedNode<'n, BtreeNode>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repair {
    None,
    /// Nodes found by scanning filled a gap: the children are walked again.
    FilledFromScan,
    DropThis,
    DropPrev,
}

/// @b's key as a btree_ptr_v2 - a v1's converted - with its header and
/// value's head as @f leaves them.
fn btree_ptr_to_v2(b: Node<'_>, f: impl FnOnce(&mut Bkey, &mut BtreePtrV2)) -> NodeKey {
    let contents = b.contents();
    let src = BkeySC::from(b.key());
    let val = src.val_bytes();
    let mut v = BtreePtrV2::default();

    let ptrs = match src.k.key_type() {
        BkeyType::btree_ptr => {
            v.seq     = contents.data().keys.seq;
            v.min_key = contents.data().min_key;
            val
        }
        BkeyType::btree_ptr_v2 => {
            v = src.arm::<BtreePtrV2>().expect("a btree_ptr_v2").v().to_whole();
            &val[size_of::<BtreePtrV2>()..]
        }
        _ => unreachable!("a btree node's key is a btree pointer"),
    };

    let mut k = Bkey::new();
    k.set_key_type(BkeyType::btree_ptr_v2);
    k.p = src.k.p;
    k.set_val_bytes(size_of::<BtreePtrV2>() + ptrs.len());

    f(&mut k, &mut v);

    let mut dst = NodeKey::default();
    let (hdr, val) = plain_bytes_mut(dst.elems_mut()).split_at_mut(size_of::<Bkey>());
    let (head, rest) = val.split_at_mut(size_of::<BtreePtrV2>());
    hdr.copy_from_slice(plain_bytes(&k));
    head.copy_from_slice(plain_bytes(&v));
    rest[..ptrs.len()].copy_from_slice(ptrs);
    dst
}

/// The level of an interior node's children.
fn child_level(level: Level) -> Level {
    level.child().expect("a leaf's children")
}

fn set_node_min(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                new_min: Bpos) -> Result<(), BchError> {
    let fs = trans.fs();
    let b = paths[idx].locked_btree_node(level).expect("a node to repair, held by its path");

    if fs.opts.verbose.get() {
        fs.log().info(message!(
            "set_node_min(): {} -> {new_min}", BkeySC::from(b.key()).to_text(fs)));
    }

    let new = btree_ptr_to_v2(b, |_, v| {
        v.min_key = new_min.into();
        v.set_range_updated(true);
    });

    trans.node_lock_write(paths, idx, level)?;
    let mut b = paths[idx].locked_btree_node_mut(level).expect("a node to repair, write locked");
    b.contents_mut().data_mut().min_key = new_min.into();

    let ret = journal_overlay::insert(&mut fs.not_rw(), b.c.btree(), u32::from(level) + 1, &*new);
    if ret.is_ok() {
        drop_keys_outside_node(b.node(), b.contents_mut());
        b.set_key(&*new);
    }

    trans.node_unlock_write(paths, idx, level);
    ret
}

fn set_node_max(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                new_max: Bpos) -> Result<(), BchError> {
    let fs = trans.fs();
    let b = paths[idx].locked_btree_node(level).expect("a node to repair, held by its path");
    let btree = b.c.btree();

    if fs.opts.verbose.get() {
        fs.log().info(message!(
            "set_node_max(): {} -> {new_max}", BkeySC::from(b.key()).to_text(fs)));
    }

    let new = btree_ptr_to_v2(b, |k, v| {
        k.p = new_max.into();
        v.set_range_updated(true);
    });

    trans.node_lock_write(paths, idx, level)?;
    let mut b = paths[idx].locked_btree_node_mut(level).expect("a node to repair, write locked");

    let mut not_rw = fs.not_rw();
    let ret = journal_overlay::delete(&mut not_rw, btree, u32::from(level) + 1, b.key().k.p.into()).and_then(|()| {
        b.contents_mut().data_mut().max_key = new_max.into();
        journal_overlay::insert(&mut not_rw, btree, u32::from(level) + 1, &*new)
    });
    if ret.is_ok() {
        drop_keys_outside_node(b.node(), b.contents_mut());

        let bc = &fs.btree.cache;

        /*
         * max_key is b->key.k.p, which is the cache's hash key - so unlike
         * set_node_min() this has to leave the hash table and come back.
         * Roots can't be unhashed while flagged.
         */
        let permanent = b.flags.load(Relaxed).permanent();
        if permanent {
            let _lists = bc.lock.lock();
            b.flags.set_permanent(false, Relaxed);
        }

        /* unhash, rehash */
        fs.btree_node_transition_state(None, b.node(), BtreeNodeCacheState::FREEABLE)
            .expect("a node leaving the hash table, write locked");
        b.set_key(&*new);
        fs.btree_node_transition_state(None, b.node(), b.live_state()).expect("a node back into the hash table, write locked");

        /*
         * Still the root - but it was on bc->freeable with roots_b[] pointing at
         * it, which only single-threaded recovery makes safe.
         */
        if permanent {
            let _lists = bc.lock.lock();
            b.flags.set_permanent(true, Relaxed);
        }
    }

    trans.node_unlock_write(paths, idx, level);
    ret
}

/*
 * Commit the fsck "repaired" log entry queued by mustfix_fsck_err().
 *
 * Topology repair runs before we go rw and applies its fixes through journal
 * keys (not transactional updates), so nothing else here commits - but the log
 * is a transaction update, and the next bch2_trans_begin() would silently drop
 * it. Commit it here, at the check, *before* the mutation: a commit can return
 * a transaction restart (fault injection, journal, ...), and doing it first
 * means the restart re-runs only the check - which re-queues the log - never
 * the non-transactional mutation, which must run exactly once.
 */
fn commit_topology_repair_log(t: &TransAttempt<'_>) -> Result<(), BchError> {
    if t.has_updates() {
        t.commit(None, CommitFlags::NO_ENOSPC)?;
    }
    Ok(())
}

/// A node topology repair checks, as read under a borrow of its path: no
/// path table is held across an fsck error.
struct Bounds {
    idx:     PathIdx,
    key:     BkeyBuf,
    min_key: Bpos,
    max_key: Bpos,
    seq:     u32,
}

fn bounds(paths: &Paths<'_>, iter: &BtreeNodeIter<'_>) -> Bounds {
    let idx = iter.raw.path;
    let b = paths[idx].locked_btree_node(paths[idx].level()).expect("a node, peeked");
    let data = b.contents().data();
    Bounds {
        idx,
        key:     BkeyBuf::from_key(BkeySC::from(b.key())),
        min_key: data.min_key.into(),
        max_key: data.max_key.into(),
        seq:     data.seq(),
    }
}

/// The children @prev and @cur of @b, a node at @level, against each other:
/// repaired by their paths, after the fsck error - its message is allocated in
/// the transaction, which may borrow the path table to drop locks.
// not inlined: keeps the repair path off check_children()'s frame, which node reads run under
#[inline(never)]
fn check_node_boundaries(t: &TransAttempt<'_>, btree: Btree, level: Level, b: &Bounds,
                         prev: Option<&Bounds>, cur: &Bounds) -> Result<Repair, BchError> {
    let fs = t.fs();
    let trans = t.trans();
    let expected_start = match prev {
        None    => b.min_key,
        Some(p) => Bpos::from(p.key.k.p).successor(),
    };
    let mut buf = Printbuf::new();

    assert!(BkeySC::from(&*b.key).arm::<BtreePtrV2>()
            .is_none_or(|p| p.v().min_key == b.min_key),
            "a btree_ptr_v2's min_key not its node's");

    if expected_start == cur.min_key {
        return Ok(Repair::None);
    }

    prt!(&mut buf, " at btree={btree} level={level}:\nparent: {}", BkeySC::from(&*b.key).to_text(fs));

    if let Some(p) = prev {
        prt!(&mut buf, "\nprev: {}", BkeySC::from(&*p.key).to_text(fs));
    }

    prt!(&mut buf, "\nnext: {}\n", BkeySC::from(&*cur.key).to_text(fs));

    if expected_start < cur.min_key {								/* gap */
        let mut nodes_found = 0;

        if level.get() == 1 && btree_id_recovers_from_scan(btree) {
            get_scanned_nodes(fs, btree, 0, expected_start, cur.min_key.predecessor(), &mut buf, &mut nodes_found)?;
            if nodes_found == 0 {
                prt!(&mut buf, "btree node scan found no nodes this range\n");
            }
        }

        if mustfix_fsck_err!(t, btree_node_topology_gap_between_nodes,
                             "gap between btree nodes{}", buf.as_str())? {
            commit_topology_repair_log(t)?;
            if nodes_found != 0 {
                return Ok(Repair::FilledFromScan);
            }
            set_node_min(trans, &mut trans.paths(), cur.idx, child_level(level), expected_start)?;
        }
    } else if let Some(p) = prev.filter(|p| cur.seq > p.seq) {				/* cur overwrites prev */
        if p.min_key >= cur.min_key {								/* fully? */
            if mustfix_fsck_err!(t, btree_node_topology_overwritten_by_next_node,
                                 "btree node overwritten by next node{}", buf.as_str())? {
                commit_topology_repair_log(t)?;
                return Ok(Repair::DropPrev);
            }
        } else if mustfix_fsck_err!(t, btree_node_topology_bad_max_key,
                                    "btree node with incorrect max_key{}", buf.as_str())? {
            commit_topology_repair_log(t)?;
            set_node_max(trans, &mut trans.paths(), p.idx, child_level(level), cur.min_key.predecessor())?;
        }
    } else if expected_start >= cur.max_key {						/* fully? */
        if mustfix_fsck_err!(t, btree_node_topology_overwritten_by_prev_node,
                             "btree node overwritten by prev node{}", buf.as_str())? {
            commit_topology_repair_log(t)?;
            return Ok(Repair::DropThis);
        }
    } else if mustfix_fsck_err!(t, btree_node_topology_bad_min_key,
                                "btree node with incorrect min_key{}", buf.as_str())? {
        commit_topology_repair_log(t)?;
        set_node_min(trans, &mut trans.paths(), cur.idx, child_level(level), expected_start)?;
    }
    Ok(Repair::None)
}

/// A node at @level, by its key @k: had by a node iterator at the key's
/// position, which lands in it whatever its range says.
fn node_at<'t>(t: &'t TransAttempt<'t>, btree: Btree, level: Level, k: &BkeyI,
               flags: BtreeIterFlags) -> Result<BtreeNodeIter<'t>, BchError> {
    let locks_want = if flags.contains(BtreeIterFlags::INTENT) { u32::from(level) + 1 } else { 0 };
    let mut iter = BtreeNodeIter::new(t, btree, k.k.p.into(), locks_want, u32::from(level), flags);
    iter.peek(t)?.expect("a node, at its key");
    Ok(iter)
}

/// The child key of @parent's node at or after @pos: from its keys and the
/// journal's.
fn child_key(t: &TransAttempt<'_>, paths: &mut Paths<'_>, parent: &BtreeNodeIter<'_>, pos: Bpos)
    -> Result<Option<BkeyBuf>, BchError>
{
    let fs = t.fs();
    let trans = t.trans();
    let idx = parent.raw.path;
    let level = paths[idx].level();

    let mut iter = {
        let b = paths[idx].locked_btree_node(level).expect("a node, peeked");
        let pos = pos.max(b.contents().data().min_key.into());
        let mut node_iter = KeyIter::default();
        node_iter.init(fs, &b.keys(b.contents()), &pos);
        BtreeAndJournalIter::new(t, b, node_iter, pos)
    };
    iter.prefetch(paths, idx);
    trans.relock_from(paths)?;

    let b = paths[idx].locked_btree_node(level).expect("a node, peeked");
    let Some(k) = iter.peek(b) else { return Ok(None) };
    let data = b.contents().data();
    assert!(k.k.p >= data.min_key && k.k.p <= data.max_key,
            "a child key at {}, outside its parent's {} - {}", k.k.p, data.min_key, data.max_key);

    let mut buf = BkeyBuf::new();
    buf.set_key(k);
    Ok(Some(buf))
}

/// The child of @node at or after @pos, checked against the one before it:
/// None if there's none.
fn check_child(t: &TransAttempt<'_>, btree: Btree, level: Level, node: &BkeyI, pos: Bpos,
               prev: Option<&BkeyI>) -> Result<Option<(BkeyBuf, Repair)>, BchError> {
    let fs = t.fs();
    let parent = node_at(t, btree, level, node, BtreeIterFlags::empty())?;

    let (cur_k, b) = {
        let mut paths = t.trans().paths();
        let Some(cur_k) = child_key(t, &mut paths, &parent, pos)? else { return Ok(None) };
        (cur_k, bounds(&paths, &parent))
    };

    let cur = fs.log().err_msg(node_at(t, btree, child_level(level), &cur_k,
                                       BtreeIterFlags::INTENT | BtreeIterFlags::READ_ERRORS),
                               message!("getting btree node"))?;
    let prev = prev.map(|k| node_at(t, btree, child_level(level), k, BtreeIterFlags::INTENT)).transpose()?;

    let (cur, prev) = {
        let paths = t.trans().paths();
        let cur_b = paths[cur.raw.path].locked_btree_node(child_level(level)).expect("a node, peeked");

        if cur_b.flags.read_error(Relaxed) {
            return Ok(Some((cur_k, Repair::DropThis)));
        }

        if btree_node_is_stale(fs, cur_b) {
            fs.log().info(message!(
                "btree node older than nodes found by scanning\n  btree={btree} level={} {}",
                child_level(level), BkeySC::from(&*cur_k).to_text(fs)));
            return Ok(Some((cur_k, Repair::DropThis)));
        }

        (bounds(&paths, &cur), prev.as_ref().map(|p| bounds(&paths, p)))
    };

    let repair = check_node_boundaries(t, btree, level, &b, prev.as_ref(), &cur)?;
    Ok(Some((cur_k, repair)))
}

// not inlined: keeps the repair path off check_children()'s frame, which node reads run under
#[inline(never)]
fn repair_node_end(t: &TransAttempt<'_>, btree: Btree, level: Level, node: &BkeyI,
                   last: &BkeyI) -> Result<Repair, BchError> {
    let fs = t.fs();
    let parent = node_at(t, btree, level, node, BtreeIterFlags::empty())?;
    let child = node_at(t, btree, child_level(level), last, BtreeIterFlags::INTENT)?;

    let (b, child) = {
        let paths = t.trans().paths();
        (bounds(&paths, &parent), bounds(&paths, &child))
    };
    let end = Bpos::from(b.key.k.p);
    let child_end = Bpos::from(child.key.k.p);

    if child_end == end {
        return Ok(Repair::None);
    }

    let mut buf = Printbuf::new();
    prt!(&mut buf, "\nat: btree={btree} level={level}\nparent: {}\nchild: {}",
         BkeySC::from(&*b.key).to_text(fs), BkeySC::from(&*child.key).to_text(fs));

    let mut nodes_found = 0;
    if level.get() == 1 {
        get_scanned_nodes(fs, btree, 0, child_end.successor(), end, &mut buf, &mut nodes_found)?;
    }

    if mustfix_fsck_err!(t, btree_node_topology_bad_max_key,
                         "btree node with incorrect max_key{}", buf.as_str())? {
        commit_topology_repair_log(t)?;

        if nodes_found != 0 {
            return Ok(Repair::FilledFromScan);
        }
        set_node_max(t.trans(), &mut t.trans().paths(), child.idx, child_level(level), end)?;
    }
    Ok(Repair::None)
}

/// The node at @k, a child of a node at @level, out of the cache and its key
/// out of its parent - onto recovery's dropped nodes.
fn drop_node(trans: &BtreeTrans<'_>, btree: Btree, level: Level, k: &BkeyI) -> Result<(), BchError> {
    let fs = trans.fs();

    trans.lockrestart_do(|t| {
        let iter = node_at(t, btree, child_level(level), k, BtreeIterFlags::INTENT | BtreeIterFlags::READ_ERRORS)?;
        t.trans().node_evict(&mut t.trans().paths(), iter.raw.path, child_level(level))
    })?;

    journal_overlay::delete(&mut fs.not_rw(), btree, u32::from(level), k.k.p.into())?;
    fs.recovery.dropped.lock().push((btree, u32::from(level), BkeyBuf::from_key(k.into())))?;
    Ok(())
}

/// Each of @node's children against the one before it, and the last against
/// @node's end: true if the children changed, to be walked again.
fn check_children(trans: &BtreeTrans<'_>, btree: Btree, level: Level, node: &BkeyI) -> Result<bool, BchError> {
    let fs = trans.fs();
    let mut pos = POS_MIN;
    let mut prev: Option<BkeyBuf> = None;
    let mut again = false;

    while let Some((k, repair)) =
        trans.lockrestart_do(|t| check_child(t, btree, level, node, pos, prev.as_deref()))?
    {
        let end = Bpos::from(k.k.p);

        match repair {
            Repair::None | Repair::FilledFromScan => {
                again |= repair == Repair::FilledFromScan;
                prev = Some(k);
            }
            Repair::DropThis => drop_node(trans, btree, level, &k)?,
            Repair::DropPrev => {
                fs.log().info(message!("dropped prev node"));
                drop_node(trans, btree, level, prev.as_deref().expect("a prev node, to drop"))?;
                return Ok(true);
            }
        }

        if end == node.k.p {
            break;
        }
        pos = end.successor();
    }

    if let Some(prev) = &prev {
        again |= trans.lockrestart_do(|t| repair_node_end(t, btree, level, node, prev))? == Repair::FilledFromScan;
    }
    Ok(again)
}

/// The child key of the node at @node at or after @pos, and the child read.
fn next_child(t: &TransAttempt<'_>, btree: Btree, level: Level, node: &BkeyI,
              pos: Bpos) -> Result<Option<BkeyBuf>, BchError> {
    let parent = node_at(t, btree, level, node, BtreeIterFlags::empty())?;

    let Some(k) = child_key(t, &mut t.trans().paths(), &parent, pos)? else { return Ok(None) };

    t.fs().log().err_msg(node_at(t, btree, child_level(level), &k, BtreeIterFlags::empty()), message!(
        "getting btree node"))?;
    Ok(Some(k))
}

/// @node's children checked, then each repaired below, over again until a
/// pass changes nothing: DropThis if it's left with none.
fn repair_children(trans: &BtreeTrans<'_>, btree: Btree, level: Level, node: &BkeyI) -> Result<Repair, BchError> {
    let fs = trans.fs();

    loop {
        if check_children(trans, btree, level, node)? {
            continue;
        }

        let mut pos = POS_MIN;
        let mut have_child = false;
        let mut again = false;

        loop {
            // as_ref(): ? would copy the key onto the stack, at every level of the recursion
            let next = trans.lockrestart_do(|t| next_child(t, btree, level, node, pos));
            let Some(k) = next.as_ref()? else { break };

            if repair_topology_recurse(trans, btree, child_level(level), k)? == Repair::DropThis {
                drop_node(trans, btree, level, k)?;
                again = true;
            }
            have_child = true;

            if k.k.p == node.k.p {
                break;
            }
            pos = Bpos::from(k.k.p).successor();
        }

        /*
         * XXX: we're not passing the trans object here because we're not set up
         * to handle a transaction restart - this code needs to be rewritten
         * when we start doing online topology repair
         */
        trans.unlock_long();
        if mustfix_fsck_err_on!(fs, !have_child, btree_node_topology_interior_node_empty,
                                "empty interior btree node at btree={btree} level={level}\n{}",
                                BkeySC::from(node).to_text(fs))? {
            return Ok(Repair::DropThis);
        }

        if !again {
            return Ok(Repair::None);
        }
    }
}

fn repair_topology_recurse(trans: &BtreeTrans<'_>, btree: Btree, level: Level,
                           node: &BkeyI) -> Result<Repair, BchError> {
    if level == Level::LEAF {
        return Ok(Repair::None);
    }

    let ret = repair_children(trans, btree, level, node);

    if ret == Ok(Repair::None) {
        trans.lockrestart_do(|t| {
            let iter = node_at(t, btree, level, node, BtreeIterFlags::empty())?;
            let paths = t.trans().paths();
            let b = paths[iter.raw.path].locked_btree_node(level).expect("a node, peeked");
            assert!(node_check_topology(t, b).is_ok(), "a node's topology bad after its repair");
            Ok(())
        })?;
    }

    trans.fs().log().err_fn(ret)
}

fn topology_check_root(t: &TransAttempt<'_>, btree: Btree,
                       reconstructed_root: &mut bool) -> Result<(), BchError> {
    let fs = t.fs();
    let trans = t.trans();
    let roots = &fs.btree.cache.roots;
    let Some(err) = roots.error(btree.0) else {
        return Ok(());
    };

    let mut msg = fs.log().msg();
    prt!(&mut *msg, "btree root {btree} unreadable: {}\n", err);

    let mut fake_root = |level| {
        roots.lock().get_mut(btree.0).expect("a btree below btree_id_nr_alive()").alive = 0;
        fs.btree_id_root_set_error(btree.0, None);
        let _ = root_alloc_fake_trans(trans, btree, level);
        *reconstructed_root = true;
    };

    if !btree_id_recovers_from_scan(btree) {
        fake_root(Level::LEAF);
        btree_lost_data(fs, &mut msg, btree)?;
    } else if !btree_has_scanned_nodes(fs, btree, &mut msg)? {
        msg.set_suppressed(true);

        let autofix = if btree_id_can_reconstruct(btree.0) { FsckFlags::AUTOFIX } else { FsckFlags::empty() };
        fsck_err_flags!(t, POS_MIN, FsckFlags::CAN_FIX | autofix,
                        btree_root_unreadable_and_scan_found_nothing,
                        "{}btree node scan found no nodes, continue?", msg.as_str())?;

        fake_root(Level::LEAF);
    } else {
        fake_root(const { Level::new(1).unwrap() });
        shoot_down_journal_keys(fs, btree, 1, BTREE_MAX_DEPTH, POS_MIN, SPOS_MAX);

        let mut nodes_found = 0;
        get_scanned_nodes(fs, btree, 0, POS_MIN, SPOS_MAX, &mut msg, &mut nodes_found)?;
    }

    /*
     * Commit any fsck_err log entry queued above before returning: this
     * runs pre-RW (so the commit is queued for journal replay), and the
     * caller's per-btree loop starts each iteration with a bch2_trans_begin
     * that would otherwise discard it.
     */
    t.commit(None, CommitFlags::NO_ENOSPC)
}

fn check_root_boundaries(t: &TransAttempt<'_>, btree: Btree) -> Result<(Level, BkeyBuf), BchError> {
    let fs = t.fs();
    let (level, root_k) = {
        let b = fs.btree_id_root(btree.0).expect("a root, after topology_check_root()");
        /* unlocked: recovery runs alone, and the root stays put */
        (b.c.level(), BkeyBuf::from_key(BkeySC::from(&*b.key_peek())))
    };

    let iter = node_at(t, btree, level, &root_k, BtreeIterFlags::INTENT)?;

    let mut buf = Printbuf::new();
    let b = {
        let paths = t.trans().paths();
        prt!(&mut buf, "  at {}", paths[iter.raw.path].locked_btree_node(level).expect("a node, peeked").pos_to_text(fs));
        bounds(&paths, &iter)
    };

    assert!(BkeySC::from(&*b.key).arm::<BtreePtrV2>()
            .is_none_or(|p| p.v().min_key == b.min_key),
            "a btree_ptr_v2's min_key not its node's");

    if mustfix_fsck_err_on!(t, b.min_key != POS_MIN, btree_node_topology_bad_root_min_key,
                            "btree root with incorrect min_key{}", buf.as_str())? {
        set_node_min(t.trans(), &mut t.trans().paths(), b.idx, level, POS_MIN)?;
    }

    /* set_node_min() leaves max_key */
    if mustfix_fsck_err_on!(t, b.max_key != SPOS_MAX, btree_node_topology_bad_root_max_key,
                            "btree root with incorrect max_key{}", buf.as_str())? {
        set_node_max(t.trans(), &mut t.trans().paths(), b.idx, level, SPOS_MAX)?;
    }

    let paths = t.trans().paths();
    let root = paths[b.idx].locked_btree_node(level).expect("a root, held by its path");
    Ok((level, BkeyBuf::from_key(BkeySC::from(root.key()))))
}

/// The root at @k, at @level, emptied by repair: out of the cache, and out of
/// roots_b[].
fn drop_root(t: &TransAttempt<'_>, btree: Btree, level: Level, k: &BkeyI) -> Result<(), BchError> {
    let fs = t.fs();
    let trans = t.trans();
    let bc = &fs.btree.cache;

    let iter = node_at(t, btree, level, k, BtreeIterFlags::INTENT)?;

    let mut paths = trans.paths();
    let idx = iter.raw.path;

    /*
     * Unhashing asserts SIX_LOCK_write even here, where
     * recovery is the only thing running:
     */
    trans.node_lock_write(&mut paths, idx, level)?;

    /*
     * Undo bch2_btree_set_root_inmem() before dropping the
     * node: the cache state machine BUG_ONs on reclaiming a
     * node that still says it's a root.
     */
    bc.roots.lock().published().roots_b[btree.0 as usize].set(0);

    let b = paths[idx].locked_btree_node_mut(level).expect("a root to drop, write locked");
    {
        let _lists = bc.lock.lock();
        b.flags.set_permanent(false, Relaxed);
    }

    let _ = fs.btree_node_transition_state(None, b.node(), BtreeNodeCacheState::FREEABLE);
    let b: *const BtreeNode = b.node();

    trans.node_unlock_write(&mut paths, idx, level);
    trans.node_unlock(&mut paths, idx, level);
    paths[idx].set_node(level, NodePtr::err(Errcode::no_btree_node_drop.into()));
    trans.node_forget(&mut paths, b);
    Ok(())
}

fn check_topology(fs: &Fs) -> Result<(), BchError> {
    let trans = btree_trans!(fs);

    trans.unlock_long();

    for i in 0..fs.btree_id_nr_alive() {
        let btree = Btree(i);
        let mut reconstructed_root = false;
        /* a root that couldn't be read, which topology_check_root() drops */
        let mut unreadable = fs.btree.cache.roots.error(i).and_then(|_| {
            fs.btree.cache.roots.lock().get(i)
                .filter(|r| r.alive != 0)
                .map(|r| (r.level, BkeyBuf::from_key((&*r.key).into())))
        });

        loop {
            trans.lockrestart_do(|t| topology_check_root(t, btree, &mut reconstructed_root))?;

            if let Some((level, k)) = unreadable.take() {
                fs.recovery.dropped.lock().push((btree, u32::from(level) + 1, k))?;
            }

            let (level, root_k) = trans.lockrestart_do(|t| check_root_boundaries(t, btree))?;

            let missing = !reconstructed_root &&
                fs.btree.cache.roots.lock().get(i).is_some_and(|r| r.alive == 0) &&
                btree_id_recovers_from_scan(btree) && scan_found_nodes(fs, btree);
            if missing {
                fs.log().info(message!("btree {btree} has no root, and a node scan found nodes of it"));
            }

            if missing || repair_topology_recurse(&trans, btree, level, &root_k)? == Repair::DropThis {
                trans.lockrestart_do(|t| drop_root(t, btree, level, &root_k))?;
                fs.recovery.dropped.lock().push((btree, u32::from(level) + 1, root_k))?;

                if !reconstructed_root {
                    fs.btree_id_root_set_error(i, Some(Errno::EIO.into()));
                    continue;
                }

                fs.log().err(message!("empty btree root {btree}"));
                let _ = root_alloc_fake_trans(&trans, btree, Level::LEAF);
                fs.btree.cache.roots.lock().get_mut(i).expect("a btree below btree_id_nr_alive()").alive = 0;
            }
            break;
        }
    }

    let dropped = core::mem::take(&mut *fs.recovery.dropped.lock());
    for (btree, level, k) in &dropped {
        repair_drop_triggers(&trans, *btree, *level, k)?;
    }

    /*
     * post topology repair there should be no errored nodes; reset
     * ratelimiters so we see new unexpected errors
     */
    fs.btree.read_errors_soft.reset();
    fs.btree.read_errors_hard.reset();

    Ok(())
}

crate::recovery_pass!(check_topology => check_topology);
