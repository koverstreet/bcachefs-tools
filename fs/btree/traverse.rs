// SPDX-License-Identifier: GPL-2.0

//! Btree path traversal: walking a path down from its root to its level, the
//! nodes on the way locked, and back up to where it's still good.
//!
//! Going down, the child pointer is read out of the parent while it's locked,
//! into a ChildPtr: mem_ptr, hash_val, min_key and max_key, what getting the
//! child's node and checking its header need. The parent's read lock can go
//! before the child's is taken, so the fast path never reads the pointer
//! again. The whole key is down_key()'s, copied out of the parent - relocked
//! first, if it went - only where it's needed: the node get's slowpath, and the
//! gap and bad header errors. Replaying the journal, the pointer can be the
//! journal's overlay, and btree_path_down holds it from the start.

use core::cmp::Ordering;
use core::ptr::NonNull;
use core::sync::atomic::Ordering::Relaxed;
use crate::data_structures::dst_room::Cursor;
use crate::data_structures::ref_cell::RefMut;
use crate::btree::bkey::{bkey_val_to_text, BkeyI, BkeySC, BkeyV, BkeyVMut, POS_MIN, SPOS_MAX};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::cache::{btree_bad_header, btree_check_header, btree_id_level_to_text, ChildPtr};
use crate::btree::interior::{check_topology_msg, BTREE_ROOT_LEVEL_BITS};
use crate::btree::iter::{BtreeIterFlags, BtreeTrans, TransAttempt};
use crate::btree::journal_overlay::BtreeAndJournalIter;
use crate::btree::node::iter::KeyIter;
use crate::btree::node::{BtreeNode, NodeContentsView, NodeKey};
use crate::btree::path::{BtreePath, KeyVal, LockedNode, NodePtr, PathIdx, Paths};
use crate::btree::read::drop_keys_outside_node;
use crate::util::errno::Errno;
use crate::data::extents_format::BtreePtrV2;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{levels, Bkey, BkeyType, Bpos, Btree, Level};
use crate::fs::{Fs, FsFlag};
use crate::locking::Publish;
use crate::os::kernel::race_fault;
use crate::prt;
use crate::util::backtrace::prt_current_backtrace;

// ── A level: its node, and its node iterator ────────────────────────────────

pub(crate) fn advance_to_pos(iter: &mut KeyIter, keys: &NodeContentsView<'_>, pos: &Bpos, max_advance: i32) -> bool {
    let mut nr_advanced = 0;

    while let Some(k) = iter.peek_all() {
        if keys.bkey_iter_pos_cmp(k, pos).is_ge() {
            break;
        }

        if max_advance > 0 && nr_advanced >= max_advance {
            return false;
        }

        iter.advance(keys);
        nr_advanced += 1;
    }

    true
}

fn level_unpack(keys: &NodeContentsView<'_>, k: Option<u16>, u: &mut Bkey) -> Option<KeyVal> {
    match k {
        Some(k) => Some(KeyVal(keys.disassemble(k, u).val_ptr())),
        None => {
            /*
             * signal to bch2_btree_iter_peek_slot() that we're currently at
             * a hole
             */
            u.set_key_type(BkeyType::deleted);
            None
        }
    }
}

/// @iter, a path's at @pos in @keys' node at @level, initialized.
#[inline]
pub(crate) fn level_init_iter(iter: &mut KeyIter, fs: &Fs, keys: &NodeContentsView<'_>, pos: &Bpos, level: Level) {
    iter.init(fs, keys, pos);

    /*
     * Iterators to interior nodes should always be pointed at the first non
     * whiteout:
     */
    if level != Level::LEAF {
        iter.peek(keys);
    }
}

impl BtreePath {
    #[inline(always)]
    pub(crate) fn level_peek_all(&self, u: &mut Bkey) -> Option<KeyVal> {
        let level = self.level().expect("a path peeked is at a node");
        let b = self.locked_btree_node(level).expect("a path peeked is locked");
        let keys = b.keys(b.contents());
        level_unpack(&keys, self.l[level].iter.peek_all(), u)
    }

    #[inline(always)]
    fn check_pos_in_node(&self, l: Level, check_pos: Ordering) -> bool {
        let b = || self.locked_btree_node(l).expect("a level checked is locked");
        match check_pos {
            Ordering::Less    => !self.pos_before_node(b()),
            Ordering::Greater => !self.pos_after_node(b()),
            Ordering::Equal   => true,
        }
    }
}

impl BtreeTrans<'_> {
    #[inline]
    pub(crate) fn path_level_init(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                                  b: LockedNode<'_, BtreeNode>) {
        let path = &mut paths[idx];
        let unread = b.flags.read_error(Relaxed);
        ebug_assert!(!path.cached());
        ebug_assert!(unread || path.pos_in_node(b));

        path.l[level].lock_seq = b.c.lock.six().seq.get();
        /* deadlock detector reads unlocked */
        path.set_node(level, NodePtr::node(NonNull::from(&b.c)));
        if unread {
            path.l[level].iter = KeyIter::default();
        } else {
            level_init_iter(&mut path.l[level].iter, self.fs(), &b.keys(b.contents()), &path.pos, level);
        }
    }

    pub(crate) fn path_level_prev(&self, paths: &mut Paths<'_>, idx: PathIdx, u: &mut Bkey) -> Option<KeyVal> {
        let path = &mut paths[idx];
        ebug_assert!(path.ref_ == 1);

        let (k, pos) = {
            let level = path.level().expect("a path stepped back is at a node");
            let (b, iter) = path.locked_level_mut(level).expect("a path stepped back is locked");
            let keys = b.keys(b.contents());
            match iter.prev(&keys) {
                Some(k) => {
                    let k = keys.disassemble(k, u);
                    (Some(KeyVal(k.val_ptr())), Bpos::from(k.k.p))
                }
                None => (level_unpack(&keys, None, u), b.contents().data().min_key.into()),
            }
        };

        path.writer_mut().pos.set(pos);
        self.set_paths_sorted(false);
        k
    }

    pub(crate) fn path_traverse(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                                flags: BtreeIterFlags) -> Result<(), BchError>
    {
        self.verify_not_unlocked_or_in_restart();

        if paths[idx].nodes_locked == 0 {
            self.path_traverse_one(t, paths, idx, flags)
        } else {
            Ok(())
        }
    }

    fn path_set_level_up(&self, paths: &mut Paths<'_>, idx: PathIdx, l: Level) {
        self.node_unlock(paths, idx, l);
        paths[idx].set_node(l, NodePtr::err(Errcode::no_btree_node_up.into()));
    }
}

// ── Traversal ───────────────────────────────────────────────────────────────

fn root_unpack(packed: usize) -> (Option<NonNull<BtreeNode>>, Level) {
    let mask = (1 << BTREE_ROOT_LEVEL_BITS) - 1;
    let level = Level::new((packed & mask) as u8).expect("a root's level");
    (NonNull::new((packed & !mask) as *mut BtreeNode), level)
}

fn root_packed(fs: &Fs, btree: Btree) -> usize {
    fs.btree.cache.roots.roots_b.get(btree.0 as usize).map_or(0, |r| r.get())
}

/// Whether topology repair or a node scan updated a node key's range.
#[inline(always)]
fn range_updated(k: &BkeyI) -> bool {
    BkeySC::from(k).arm::<BtreePtrV2>().is_some_and(|p| p.v().range_updated())
}

/// @k: the key @dst was copied from.
fn down_key_mem_ptr_reload(dst: &mut NodeKey, k: BkeySC<'_>) {
    if let Some(p) = k.arm::<BtreePtrV2>() {
        (&mut **dst).as_s().arm::<BtreePtrV2>().expect("a copy of a btree_ptr_v2")
            .v_mut().mem_ptr.set(p.v().mem_ptr.get());
    }
}

fn set_down_key(dst: &mut NodeKey, k: BkeySC<'_>) {
    let Ok(()) = dst.set(k);
    down_key_mem_ptr_reload(dst, k);
}

impl BtreeTrans<'_> {
    #[cold]
    #[inline(never)]
    fn node_root_err(&self, b: &BtreeNode) -> BchError {
        let fs = self.fs();
        let mut msg = fs.log().msg();

        prt!(&mut *msg, "btree root doesn't cover expected range:\n{}\n", b.pos_to_text(fs));

        fs.topology_error(&mut msg)
    }

    fn path_lock_root(&self, paths: &mut Paths<'_>, idx: PathIdx, depth_want: Level) -> Result<(), BchError> {
        let fs = self.fs();

        ebug_assert!(paths[idx].nodes_locked == 0);

        loop {
            let btree = paths[idx].btree_id();
            let packed = root_packed(fs, btree);
            let (b, level) = root_unpack(packed);
            let Some(b) = b else {
                if btree.0 >= fs.btree_id_nr_alive() || !fs.flags.get(FsFlag::btree_running) {
                    return Err(fs.err(Errcode::btree_not_started));
                }

                let err = fs.btree.cache.roots.error(btree.0);
                ebug_assert!(err.is_some());
                /*
                 * Returning 0 here would spin: our caller loops until
                 * the root is locked or we return an error
                 */
                return Err(err.unwrap_or_else(|| fs.err(Errcode::btree_root_error_unset)));
            };
            let b = unsafe { b.as_ref() };

            paths[idx].set_level(Some(level));

            if level < depth_want {
                /*
                 * the root is at a lower depth than the depth we want:
                 * got to the end of the btree, or we're walking nodes
                 * greater than some depth and there are no nodes >=
                 * that depth
                 */
                let path = &mut paths[idx];
                path.set_level(Some(depth_want));
                for l in levels().filter(|&l| l >= depth_want) {
                    path.set_node(l, NodePtr::null());
                }
                return Err(Errcode::no_btree_node_shallow.into());
            }

            let lock_type = paths[idx].lock_want_six(level);
            self.locking_hash_val.set(0);
            self.locking_root_id.set(btree);

            match self.node_lock(paths, idx, &b.c, level, lock_type) {
                Ok(hold) if packed == root_packed(fs, btree) && !race_fault() => {
                    let locked = LockedNode::of_hold(b, &hold);
                    if locked.contents().data().min_key != POS_MIN || locked.key().k.p != SPOS_MAX {
                        let err = self.node_root_err(&locked);
                        drop(hold);
                        return Err(err);
                    }

                    let path = &mut paths[idx];
                    for l in levels() {
                        if l < level {
                            path.set_node(l, NodePtr::err(Errcode::no_btree_node_lock_root.into()));
                        } else if l > level {
                            path.set_node(l, NodePtr::null());
                        }
                    }

                    self.path_level_init(paths, idx, level, locked);
                    let path = &mut paths[idx];
                    path.put_level(level, &b.c, hold);
                    path.lock_taken(level);
                    return Ok(());
                }
                Ok(hold) => drop(hold),
                Err(e) if e == Errcode::no_btree_node_reused.into() => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn prefetch_nr(&self, level: Level) -> u32 {
        if self.fs().flags.get(FsFlag::started) {
            if level.get() > 1 { 0 } else { 2 }
        } else if level.get() > 1 {
            1
        } else {
            16
        }
    }

    #[cold]
    #[inline(never)]
    fn path_prefetch(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level) -> Result<(), BchError> {
        let mut node_iter = paths[idx].l[level].iter;
        let mut tmp = BkeyBuf::new();

        for _ in 0..self.prefetch_nr(level) {
            {
                let b = paths[idx].locked_btree_node(level).expect("a path prefetching from its node holds it");
                let keys = b.keys(b.contents());

                node_iter.advance(&keys);
                let Some(k) = node_iter.peek(&keys) else { break };

                let mut u = Bkey::new();
                let Ok(()) = tmp.set(keys.disassemble(k, &mut u));
            }
            self.node_prefetch(paths, idx, &tmp, level)?;
        }

        Ok(())
    }

    fn node_prefetch(&self, paths: &mut Paths<'_>, idx: PathIdx, k: &BkeyBuf, level: Level) -> Result<(), BchError> {
        let btree = paths[idx].btree_id();
        let child = level.child().expect("prefetching from an interior node");
        self.btree_node_prefetch(paths, Some(idx), k.as_ref(), btree, child)
    }

    fn path_prefetch_j(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                       jiter: &mut BtreeAndJournalIter<'_, '_>) -> Result<(), BchError>
    {
        let was_locked = paths[idx].locked(level);
        let mut tmp = BkeyBuf::new();
        let mut ret = Ok(());

        jiter.fail_if_too_many_whiteouts = true;

        for _ in 0..self.prefetch_nr(level) {
            if !self.node_relock(paths, idx, level) {
                break;
            }

            jiter.advance();
            let b = paths[idx].locked_btree_node(level).expect("a node prefetched from, relocked");
            let Some(k) = jiter.peek(b) else { break };

            let Ok(()) = tmp.set(k);
            ret = self.node_prefetch(paths, idx, &tmp, level);
            if ret.is_err() {
                break;
            }
        }

        if !was_locked {
            self.node_unlock(paths, idx, level);
        }

        ret
    }

    #[cold]
    #[inline(never)]
    fn node_missing_err(&self, paths: &Paths<'_>, idx: PathIdx) -> BchError {
        let fs = self.fs();
        let path = &paths[idx];
        let mut msg = fs.log().msg();

        prt!(&mut *msg, "node not found at pos: {}", path.pos);
        prt!(&mut *msg, "\n  within parent node ");
        let b = path.locked_btree_node(path.level()).expect("a path goes down from a locked node");
        bkey_val_to_text(&mut msg, Some(fs), BkeySC::from(b.key()));
        prt!(&mut *msg, "\n");

        fs.topology_error(&mut msg)
    }

    pub(crate) fn down_key(&self, paths: &Paths<'_>, idx: PathIdx, parent: Level) -> RefMut<'_, NodeKey> {
        let mut down = self.btree_path_down.borrow_mut();
        if !self.journal_replay_not_finished() {
            let path = &paths[idx];
            let b = path.locked_btree_node(parent).expect("a child pointer's parent, locked");
            let keys = b.keys(b.contents());
            let k = path.l[parent].iter.peek_all().expect("the child pointer path_down() read");
            set_down_key(&mut down, keys.disassemble(k, &mut Bkey::new()));
        }
        down
    }

    #[cold]
    #[inline(never)]
    fn node_gap_err(&self, t: &TransAttempt<'_>, paths: &Paths<'_>, idx: PathIdx, level: Level) -> BchError {
        let fs = self.fs();
        let down = self.down_key(paths, idx, level);
        let k: &BkeyI = &down;
        let path = &paths[idx];
        let mut msg = fs.log().msg();

        let b = path.locked_btree_node(level).expect("a path goes down from a locked node");
        let contents = b.contents();
        let keys = b.keys(contents);
        let v2 = BkeySC::from(k).arm::<BtreePtrV2>();
        let have_min = v2.is_some();
        let child_min = v2.map_or(POS_MIN, |p| p.v().min_key.into());
        let child_max = k.k.p;
        let mut prev_iter = path.l[level].iter;
        let mut next_iter = path.l[level].iter;
        let prev = prev_iter.prev(&keys);
        let cur = next_iter.peek(&keys);
        let next = cur.and_then(|_| {
            next_iter.advance(&keys);
            next_iter.peek(&keys)
        });

        prt!(&mut *msg, "lookup found topology error:\n");
        btree_id_level_to_text(&mut msg, path.btree_id(), level.into());
        prt!(&mut *msg, " lookup at {}\n", path.pos);

        {
            let mut msg = msg.indent(2);
            prt!(&mut *msg, "parent:     ");
            btree_id_level_to_text(&mut msg, b.c.btree(), b.c.level.get().into());
            prt!(&mut *msg, " {} - {}\n", contents.data().min_key, contents.data().max_key);

            prt!(&mut *msg, "parent key:  ");
            bkey_val_to_text(&mut msg, Some(fs), BkeySC::from(b.key()));
            prt!(&mut *msg, "\nselected:   ");
            bkey_val_to_text(&mut msg, Some(fs), BkeySC::from(k));
            prt!(&mut *msg, "\n");

            prt!(&mut *msg, "parent iter:\n");
            {
                let mut msg = msg.indent(2);
                let mut key = |label: &str, k: Option<u16>| {
                    prt!(&mut *msg, "{}", label);
                    match k {
                        Some(k) => {
                            let mut u = Bkey::new();
                            let tmp = BkeyBuf::from_key(keys.disassemble(k, &mut u));
                            bkey_val_to_text(&mut msg, Some(fs), BkeySC::from(tmp.as_ref()));
                        }
                        None => prt!(&mut *msg, "(none)"),
                    }
                    prt!(&mut *msg, "\n");
                };
                key("prev:    ", prev);
                key("current: ", cur);
                key("next:    ", next);
            }

            prt!(&mut *msg, "reason:      ");
            if have_min && path.pos < child_min {
                prt!(&mut *msg, "lookup position is before child min_key {}", child_min);
            } else if path.pos > child_max {
                prt!(&mut *msg, "lookup position is after child max_key {}", child_max);
            } else {
                prt!(&mut *msg, "child pointer does not cover lookup position");
            }
            prt!(&mut *msg, "\n");
        }

        let _ = prt_current_backtrace(&mut msg, 1);

        let mut msg = msg.indent(2);
        match check_topology_msg(t, b, &mut msg) {
            Err(e) => e,
            Ok(()) => fs.topology_error(&mut msg),
        }
    }

    #[cold]
    #[inline(never)]
    fn node_iter_and_journal_peek(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                                  level: Level, down: &mut NodeKey, flags: BtreeIterFlags) -> Result<(), BchError>
    {
        let fs = self.fs();
        let pos = paths[idx].pos;

        let (mut jiter, found) = {
            let (b, iter) = paths[idx].locked_level_mut(level)
                .expect("a path goes down from a locked node");
            let mut jiter = BtreeAndJournalIter::new(t, b, *iter, pos);
            let found = jiter.peek(b).map(|k| set_down_key(down, k)).is_some();
            (jiter, found)
        };
        if !found {
            return Err(self.node_missing_err(paths, idx));
        }

        if flags.contains(BtreeIterFlags::PREFETCH) && fs.opts.btree_node_prefetch.get() {
            return self.path_prefetch_j(paths, idx, level, &mut jiter);
        }

        Ok(())
    }

    #[inline(always)]
    fn path_down(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                 flags: BtreeIterFlags) -> Result<(), BchError>
    {
        let fs = self.fs();

        ebug_assert!(paths[idx].locked(level));

        /* an unread node, had under READ_ERRORS, has no keys to go down through */
        if flags.contains(BtreeIterFlags::READ_ERRORS) &&
           paths[idx].locked_btree_node(level).is_some_and(|b| b.flags.read_error(Relaxed)) {
            return Err(fs.err(Errcode::btree_node_read_err_cached));
        }

        let child = if self.journal_replay_not_finished() {
            let mut down = self.btree_path_down.borrow_mut();
            self.node_iter_and_journal_peek(t, paths, idx, level, &mut down, flags)?;
            ChildPtr::of(fs, BkeySC::from(&**down))
        } else {
            let child = {
                let (b, iter) = paths[idx].locked_level_mut(level)
                    .expect("a path goes down from a locked node");
                let keys = b.keys(b.contents());
                iter.peek(&keys).map(|k| ChildPtr::of(fs, keys.disassemble(k, &mut Bkey::new())))
            };
            let Some(child) = child else {
                return Err(self.node_missing_err(paths, idx));
            };

            if flags.contains(BtreeIterFlags::PREFETCH) && fs.opts.btree_node_prefetch.get() {
                self.path_prefetch(paths, idx, level)?;
            }
            child
        };

        if !child.covers(paths[idx].pos) {
            return Err(self.node_gap_err(t, paths, idx, level));
        }

        let level = level.child().expect("going down from an interior node");
        let lock_type = paths[idx].lock_want_six(level);
        let (b, hold) = self.btree_node_get(paths, idx, &child, level, lock_type, flags)?;
        let locked = LockedNode::of_hold(b, &hold);
        let header_ok = (flags.contains(BtreeIterFlags::READ_ERRORS) && b.flags.read_error(Relaxed)) ||
            btree_check_header(locked, &child);
        self.path_level_init(paths, idx, level, locked);

        let path = &mut paths[idx];
        path.put_level(level, &b.c, hold);
        path.lock_taken(level);
        path.set_level(Some(level));

        if !header_ok {
            self.node_bad_header(t, paths, idx, level)?;
        }

        self.verify_path_locks(paths, idx);
        Ok(())
    }

    /// The node path @idx holds at @level, whose header isn't what @k, the key
    /// it was reached by, says: given @k's range, as a read of it is, if it was
    /// cached under a key whose range topology repair or a node scan has since
    /// changed - else a bad header. @k is read from the parent again, relocked.
    #[cold]
    #[inline(never)]
    fn node_bad_header(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                       level: Level) -> Result<(), BchError> {
        let parent = level.parent().expect("a node got through its parent");
        if !self.node_relock(paths, idx, parent) {
            return Err(self.btree_node_reused(paths, idx));
        }
        let down = self.down_key(paths, idx, parent);
        let k: &BkeyI = &down;

        let (min, max): (Bpos, Bpos) = {
            let b = paths[idx].locked_btree_node(level).expect("a level just locked");
            let data = b.contents().data();
            let Some(p) = BkeySC::from(k).arm::<BtreePtrV2>()
                .filter(|_| b.c.btree() == data.btree_id() && b.c.level.get() == data.level())
                .filter(|_| range_updated(k) || range_updated(b.key())) else {
                btree_bad_header(self.fs(), b);
                return Ok(());
            };
            (p.v().min_key.into(), k.k.p.into())
        };

        self.path_upgrade(paths, idx, usize::from(level) + 1, crate::ret_ip!())?;
        self.node_lock_write(paths, idx, level)?;
        {
            let mut b = paths[idx].locked_btree_node_mut(level).expect("a level just write locked");
            let mut data = b.contents_mut().data_mut();
            data.min_key = min.into();
            data.max_key = max.into();
            drop_keys_outside_node(b.node(), b.contents_mut());
            b.set_key(k);
        }
        self.node_reinit_iter(t, &mut paths.paths_and_updates(), idx, level);
        self.node_unlock_write(paths, idx, level);
        Ok(())
    }

    /// A restarted transaction's paths traversed again, in lock order, in @t -
    /// the attempt begin() is making, which a restart here ends: begin()
    /// begins another.
    pub(crate) fn path_traverse_all(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Result<(), BchError> {
        if self.in_traverse_all() {
            return Err(self.restart(Errcode::transaction_restart_in_traverse_all));
        }

        /*
         * XXX: when restart reason is transaction_restart_lock_waitlist_alloc,
         * we should wait for lock contention to drop (FIFO to drain) before
         * retrying, otherwise we'll just keep hammering the same full waitlist.
         * Currently there's no mechanism to hook back-off on a specific lock;
         * adding one is nontrivial. For now we just retry and rely on timing /
         * other waiters completing to give us room.
         */
        self.set_in_traverse_all(true);
        self.set_restarted(None);
        self.last_restarted_ip.set(0);

        for i in self.path_idxs() {
            paths[i].set_should_be_locked(false);
        }

        paths.sort();

        self.unlock_from(paths, crate::ret_ip!());
        self.mark_locked(false);

        if self.memory_allocation_failure() {
            self.btree_cache_cannibalize_lock();
        }

        /*
         * Now, redo traversals in correct order:
         */
        let mut ret = Ok(());
        let mut i = 0;
        while i < paths.sorted().len() {
            let idx = paths.sorted()[i];
            let path = &paths[idx];

            /*
             * Traversing a path can cause another path to be added at about
             * the same position:
             */
            if path.nodes_locked == 0 && !path.node(path.level()).is_null() {
                paths.get_ll(idx, false);
                ret = self.path_traverse_one(t, paths, idx, BtreeIterFlags::empty());
                paths.put_ll(idx, false);

                match ret {
                    // a fill's allocation, which a node fill's restart says too
                    Err(e) if e.matches(Errno::ENOMEM) && !e.matches(Errcode::transaction_restart) => {
                        ret = Err(self.restart(Errcode::transaction_restart_fill_mem_alloc_fail));
                        break;
                    }
                    Err(_) => break,
                    Ok(()) => {}
                }
            } else {
                i += 1;
            }
        }

        /*
         * We used to assert that all paths had been traversed here
         * (all paths uptodate); however, since
         * path->should_be_locked is not set yet, we might have unlocked and
         * then failed to relock a path - that's fine.
         */
        self.set_in_traverse_all(false);
        ret
    }

    fn path_good_node(&self, paths: &mut Paths<'_>, idx: PathIdx, l: Level, check_pos: Ordering) -> bool {
        paths[idx].is_btree_node(l) &&
            self.node_relock(paths, idx, l) &&
            paths[idx].check_pos_in_node(l, check_pos)
    }

    #[inline(never)]
    fn path_up_until_good_node_slowpath(&self, paths: &mut Paths<'_>, idx: PathIdx, check_pos: Ordering)
        -> Option<Level>
    {
        let mut l = paths[idx].level();

        'again: loop {
            while let Some(level) = l && !paths[idx].node(level).is_null() &&
                  !self.path_good_node(paths, idx, level, check_pos) {
                self.path_set_level_up(paths, idx, level);
                l = level.parent();
            }

            /* If we need intent locks, take them too: */
            let mut i = l.and_then(|l| l.parent());
            while let Some(il) = i && il.get() < paths[idx].locks_want() && !paths[idx].node(il).is_null() {
                if !self.node_relock(paths, idx, il) {
                    while let Some(level) = l && level <= il {
                        self.path_set_level_up(paths, idx, level);
                        l = level.parent();
                    }
                    continue 'again;
                }
                i = il.parent();
            }

            return l;
        }
    }

    #[inline(always)]
    pub(crate) fn path_up_until_good_node(&self, paths: &mut Paths<'_>, idx: PathIdx, check_pos: Ordering)
        -> Option<Level>
    {
        let path = &paths[idx];
        if let Some(level) = path.level() && path.locked(level) && path.check_pos_in_node(level, check_pos) {
            Some(level)
        } else {
            self.path_up_until_good_node_slowpath(paths, idx, check_pos)
        }
    }

    /// This is the main state machine for walking down the btree - walks down
    /// to a specified depth
    ///
    /// On error, caller (peek_node()/peek_key()) must return NULL; the error is
    /// stashed in the iterator and returned from the transaction's drop.
    ///
    /// Cached and btree paths each get a function of their own: a key cache
    /// fill traverses a btree path from inside the cached traverse, and that
    /// shouldn't be under the btree walk's frame.
    #[inline]
    pub(crate) fn path_traverse_one(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                                    flags: BtreeIterFlags) -> Result<(), BchError>
    {
        if paths[idx].cached() {
            self.path_traverse_cached(t, paths, idx, flags)
        } else {
            self.path_traverse_btree(t, paths, idx, flags)
        }
    }

    #[inline(never)]
    fn path_traverse_cached(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                            flags: BtreeIterFlags) -> Result<(), BchError>
    {
        let ret = self.path_traverse_start(paths, idx)
            .unwrap_or_else(|| self.btree_path_traverse_cached(t, paths, idx, flags));
        self.path_traverse_done(paths, idx, &ret);
        ret
    }

    #[inline(never)]
    fn path_traverse_btree(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                           flags: BtreeIterFlags) -> Result<(), BchError>
    {
        let ret = self.path_traverse_start(paths, idx)
            .unwrap_or_else(|| self.path_walk_down(t, paths, idx, flags));
        self.path_traverse_done(paths, idx, &ret);
        ret
    }

    fn path_traverse_done(&self, paths: &mut Paths<'_>, idx: PathIdx, ret: &Result<(), BchError>) {
        ebug_assert!(ret.as_ref().is_err_and(|e| e.matches(Errcode::transaction_restart)) ==
                     (self.restarted().is_some()));
        self.path_verify(paths, idx);
    }

    /// What every traverse checks first: the traverse's result, if that's
    /// the end of it.
    #[inline(always)]
    fn path_traverse_start(&self, paths: &mut Paths<'_>, idx: PathIdx) -> Option<Result<(), BchError>> {
        if let Some(e) = self.restarted() {
            return Some(Err(e));
        }

        if !self.srcu_held() {
            self.srcu_lock();
        }

        self.fs().event_trace(events::btree_path_traverse_start, |out| {
            prt!(out, "{}\n", self.fn_name());
            self.path_to_text(out, paths, idx);
        });

        if self.path_relock_norestart(paths, idx) {
            return Some(Ok(()));
        }

        /*
         * Ensure we obey path->should_be_locked: if it's set, we can't unlock
         * and re-traverse the path without a transaction restart:
         */
        if paths[idx].should_be_locked() {
            return Some(Err(self.restart(Errcode::transaction_restart_relock_path)));
        }

        None
    }

    fn path_walk_down(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx, flags: BtreeIterFlags)
        -> Result<(), BchError>
    {
        let Some(depth_want) = paths[idx].level() else {
            self.path_traverse_end_trace(paths, idx);
            return Ok(());
        };

        let level = self.path_up_until_good_node(paths, idx, Ordering::Equal);
        paths[idx].set_level(level);
        let max_level = level;

        ebug_assert!(paths[idx].node(level).is_null() || paths[idx].locked(level));

        /*
         * Note: path->nodes[path->level] may be temporarily NULL here - that
         * would indicate to other code that we got to the end of the btree,
         * here it indicates that relocking the root failed - it's critical that
         * btree_path_lock_root() comes next and that it can't fail
         */
        let level = loop {
            let level = paths[idx].level();
            if let Some(l) = level && l <= depth_want {
                break l;
            }

            let ret = match level {
                Some(l) if !paths[idx].node(l).is_null() => self.path_down(t, paths, idx, l, flags),
                _ => self.path_lock_root(paths, idx, depth_want),
            };

            if let Err(e) = ret {
                if e == Errcode::no_btree_node_shallow.into() {
                    /*
                     * No nodes at this level - got to the end of
                     * the btree:
                     */
                    return Ok(());
                }

                self.path_unlock(paths, idx);
                let path = &mut paths[idx];
                path.set_level(Some(depth_want));
                path.set_node(depth_want, NodePtr::err(e));
                return Err(e);
            }
        };

        if max_level.is_none_or(|m| m > level) {
            for linked in self.path_idxs() {
                let at_node = linked != idx && {
                    let b = paths[idx].locked_btree_node(level).expect("a traversed path's level is locked");
                    paths[linked].has_node(level, &b.c, b.c.lock.six().seq.get()) && paths[linked].pos_in_node(b)
                };
                if !at_node {
                    continue;
                }

                for j in levels().filter(|&j| j > level && max_level.is_none_or(|m| j < m)) {
                    let l = paths[idx].l[j];
                    paths[linked].copy_level(j, l);
                }
            }
        }

        self.path_traverse_end_trace(paths, idx);
        Ok(())
    }

    fn path_traverse_end_trace(&self, paths: &Paths<'_>, idx: PathIdx) {
        self.fs().event_trace(events::btree_path_traverse_end, |out| {
            prt!(out, "{}\n", self.fn_name());
            self.path_to_text(out, paths, idx);
        });
    }
}

// ── For C ───────────────────────────────────────────────────────────────────

