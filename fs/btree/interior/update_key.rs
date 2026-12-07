// SPDX-License-Identifier: GPL-2.0

//! A btree node's key - its pointer, in its parent or as the root - changed
//! in place, the node not rewritten.

use core::ptr;
use crate::alloc::capacity::DiskReservation;
use crate::btree::bkey::{BkeySC, BkeyV, BkeyVal};
use sum_refinements::Form;
use crate::btree::node::NodeKey;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeNodeIter, BtreeNodeRef, CommitFlags,
    CommitOpts, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::path::{PathIdx, Paths};
use crate::btree::trigger::{key_trigger, TriggerOp};
use crate::data::{extents_format::{BKEY_BTREE_PTR_U64s_MAX, BtreePtrV2}, ptrs::BtreePtrs,
    reconcile::needs_reconcile::strip_reconcile};
use crate::errcode::{BchError, Errcode};
use crate::format::{jset_entry_btree_root, jset_entry_overwrite, Bpos, Btree, JsetEntry, Level};
use crate::util::vstructs::Validated;

impl<'a, 't> TransAttempt<'t> {
    /// The pointer to the node at @level of @btree, at @key's position, made
    /// @key, committed.
    pub fn btree_node_update_key_at_pos<V: ?Sized + BkeyVal<State = Validated>>(
        &'a self, btree: Btree, level: u32, key: TransBkey<'a, 't, V>,
    ) -> Result<(), BchError> {
        self.node_update_key_at_pos(btree, level, key.untyped())
    }

    fn node_update_key_at_pos(&'a self, btree: Btree, level: u32, key: TransBkey<'a, 't>) -> Result<(), BchError> {
        assert!(key.is::<BtreePtrs>(), "a node's key made one that isn't a btree pointer");

        let mut iter = BtreeNodeIter::new(self, btree, key.k().p.into(), 0, level - 1, BtreeIterFlags::empty());
        let b = iter.peek_ref(self)?.expect("the node a btree node pointer points to");
        self.node_update_key(iter.iter(), b, key, CommitFlags::NO_ENOSPC.into(), false).map(drop)
    }

    /// The pointer at @level of @btree, at @key's position, made @key and
    /// committed, its triggers not run: for a repair or an injection that does
    /// the accounting itself, or none.
    pub fn btree_node_update_key_at_pos_raw(&'a self, btree: Btree, level: u32, key: TransBkey<'a, 't>)
        -> Result<(), BchError>
    {
        let mut node_iter = BtreeNodeIter::new(self, btree, key.k().p.into(), 0, level - 1, BtreeIterFlags::INTENT);
        let b = node_iter.peek_ref(self)?.expect("the node a btree node pointer points to");
        self.btree_node_update_key(node_iter.iter(), b, key, CommitFlags::NO_ENOSPC, true)
    }

    /// The pointer at @level of @btree, at @pos, edited by @f - handed a copy
    /// of the node's key, with room for any pointer - and committed: the node's
    /// key updated in place. Whether it changed: a node not yet reachable keeps
    /// no reconcile state - completion computes it - so an edit of only that
    /// changes nothing.
    pub fn btree_node_edit_key(&'a self, btree: Btree, level: u32, pos: Bpos,
                               f: impl FnOnce(&mut TransBkey<'a, 't>) -> Result<(), BchError>)
        -> Result<bool, BchError>
    {
        let mut node_iter = BtreeNodeIter::new(self, btree, pos, 0, level - 1, BtreeIterFlags::empty());
        let (b, mut n) = {
            let l = node_iter.peek(self)?.expect("the node a btree node pointer points to");
            (BtreeNodeRef::from(l.node()),
             self.bkey_reassemble_room(l.key(), BKEY_BTREE_PTR_U64s_MAX * size_of::<u64>())?.into())
        };
        f(&mut n)?;
        self.node_update_key(node_iter.iter(), b, n, CommitFlags::NO_ENOSPC.into(), false)
    }

    /// @node's key made @key - in its parent, or as the root, and in the node:
    /// @node is what @iter is at.
    pub(crate) fn btree_node_update_key<V: ?Sized + BkeyVal<State = Validated>>(
        &'a self,
        iter:          &mut BtreeIter<'a>,
        node:          BtreeNodeRef,
        key:           TransBkey<'a, 't, V>,
        flags:         impl Into<CommitOpts>,
        skip_triggers: bool,
    ) -> Result<(), BchError> {
        self.node_update_key(iter, node, key.untyped(), flags.into(), skip_triggers).map(drop)
    }

    /// Whether the node's key changed.
    fn node_update_key(&'a self, iter: &mut BtreeIter<'a>, node: BtreeNodeRef, key: TransBkey<'a, 't>,
                       flags: CommitOpts, skip_triggers: bool) -> Result<bool, BchError> {
        let trans = self.trans();
        {
            let mut paths = trans.paths();
            let level = paths[iter.path].level().expect("a node's key update, its path at the node");

            /*
             * Awkward - we can't rely on caller specifying BTREE_ITER_intent, and
             * the commit will downgrade locks
             */
            trans.path_upgrade(&mut paths, iter.path, usize::from(level) + 1, crate::ret_ip!())?;

            paths[iter.path].intent_ref += 1;
        }
        let ret = self.node_update_key_in(iter, node, key, flags, skip_triggers);
        trans.paths()[iter.path].intent_ref -= 1;
        ret
    }

    fn node_update_key_in(&'a self, iter: &mut BtreeIter<'a>, node: BtreeNodeRef, mut key: TransBkey<'a, 't>,
                          flags: CommitOpts, skip_triggers: bool) -> Result<bool, BchError> {
        let trans = self.trans();
        let fs = self.fs();
        let (level, btree, new_node, old) = {
            let paths = trans.paths();
            let level = paths[iter.path].level().expect("a node's key update, its path at the node");
            let b = paths[iter.path].locked_btree_node(level)
                .filter(|b| ptr::eq(b.node(), node.as_ptr()))
                .expect("updating the key of a node its iterator doesn't hold");
            assert!(!b.is_fake(), "updating a fake node's key");
            assert!(paths[iter.path].intent_locked(level), "updating the key of a node not intent locked");

            (level, b.c.btree(), b.will_make_reachable(), b.key_peek())
        };

        if new_node {
            // A new node's key is b->key, under commit_lock: the update that
            // will make it reachable gives it to the parent as it commits - the
            // parent's until then is the split's, never journaled
            let mut paths = trans.paths();
            let _commit_lock = trans.mutex_lock(&mut paths, &fs.btree.interior_updates.commit_lock)?;

            if !paths[iter.path].locked_btree_node(level).expect("a new node, held by its path").will_make_reachable() {
                return Err(trans.restart(Errcode::transaction_restart_nested));
            }

            /*
             * Reconcile state on a new node's key is computed, with
             * triggers, by btree_update_nodes_written_trans() - which
             * strips it again if the node is freed before it becomes
             * reachable. The update that frees it runs trigger_old on
             * b->key, so b->key mustn't carry reconcile state that
             * trigger_new never saw:
             */
            strip_reconcile(fs, key.reborrow());
            if node_key_eq(key.as_sc(), BkeySC::from(&*old)) {
                return Ok(false);
            }

            self.node_key_set(&mut paths, iter.path, level, key.as_sc());
            return Ok(true);
        }

        let pos = key.k().p;
        let mut root_key = None;
        if !fs.btree_id_root(btree.into()).is_some_and(|r| ptr::eq(r, node.as_ptr())) {
            let mut parent = BtreeNodeIter::new(self, btree, old.k.p.into(), 0, u32::from(level) + 1,
                                                BtreeIterFlags::INTENT);
            parent.iter().traverse(self)?;
            let flags = if skip_triggers { UpdateTriggerFlags::NORUN } else { UpdateTriggerFlags::empty() };
            self.update(parent.iter(), key, flags)?;
        } else {
            /*
             * has_interior_updates has exactly one setter,
             * btree_trans_update_by_path():
             *
             *	trans->has_interior_updates |= path->level != 0;
             *
             * so it is automatic for anything expressed as a
             * bch2_trans_update() - which is how the non-root case
             * above gets it, from the parent update at level + 1.
             * Updating the root is just as much an interior update,
             * but it goes out as journal entries and never touches
             * that path, so it has to say so itself.
             *
             * It matters because we hold b across the commit below
             * and write new_key into b->key afterwards. Without the
             * flag, a leaf that fills up during the commit is split
             * and the commit retried in place rather than restarted
             * (bch2_trans_commit_error()). The trigger below
             * inserts into the same btree b lives in, so it is our
             * own commit that can then grow the root - freeing b
             * with this key change still in flight, and stranding
             * the old key in the interior update's old_nodes[],
             * where trigger_old will later delete a backpointer
             * this commit already deleted.
             */
            trans.set_has_interior_updates(true);

            let mut key = key.leak();
            if !skip_triggers {
                let mut op = TriggerOp::new(btree, u32::from(level) + 1, BkeySC::from(&*old), key.reborrow(),
                                            UpdateTriggerFlags::INSERT |
                                            UpdateTriggerFlags::OVERWRITE |
                                            UpdateTriggerFlags::TRANSACTIONAL);
                key_trigger(self, &mut op)?;
            }

            self.journal_entry_add(JsetEntry::new(btree.0 as u8, level.get() + 1, jset_entry_overwrite::of(BkeySC::from(&*old))))?;
            self.journal_entry_add(JsetEntry::new(btree.0 as u8, level.get(), jset_entry_btree_root::of(BkeySC::from(key.as_ref()))))?;

            /*
             * propagated back to c->btree.roots[].key by
             * bch2_journal_entry_to_btree_root() incorrect for
             */
            root_key = Some(key);
        }

        // The key as committed: the parent update's triggers edit it - the
        // reconcile trigger adds its reconcile_bp. None if the parent had it:
        // the commit dropped the update as a noop
        let res = DiskReservation::new(fs);
        let key = self.commit_then(Some(&res), flags, |paths| {
            let k = match &root_key {
                Some(key) => NodeKey::init(key.as_sc()),
                None => NodeKey::init(paths.update_keys()
                    .find(|(e, u)| e.bits.btree_id() == btree &&
                                   Some(e.bits.level()) == level.parent() &&
                                   u.k.p == pos)?.1.as_sc()),
            };
            Some(k.unwrap_or_else(|e| panic!("a node's key, in a node key's room: {e}")))
        })?;
        let Some(key) = key else { return Ok(false) };

        let mut paths = trans.paths();
        let new_b = paths[iter.path].locked_btree_node(level).expect("a node held across the commit");
        if !ptr::eq(new_b.node(), node.as_ptr()) {
            /*
             * We were asked to update the key for a node that was
             * also modified during the commit (due to triggers),
             * and that node was freed:
             */
            assert!(new_b.will_make_reachable(), "a node replaced in its key's commit, by one not yet reachable");
            return Ok(true);
        }

        self.node_key_set(&mut paths, iter.path, level, BkeySC::from(&*key));
        Ok(true)
    }

    /// The node @path holds at @level, its own copy of its key made @key,
    /// under its write lock: nofail.
    pub(super) fn node_key_set(&'a self, paths: &mut Paths<'_>, path: PathIdx, level: Level, key: BkeySC<'_>) {
        let trans = self.trans();

        trans.node_lock_write_nofail(paths, path, level);
        paths[path].locked_btree_node_mut(level).expect("a node write locked for its key").set_key(key);
        trans.node_unlock_write(paths, path, level);
    }
}

/// Whether btree node pointers @l and @r are the same, a btree_ptr_v2's
/// mem_ptr aside: btree_bkey_and_val_eq().
pub(crate) fn node_key_eq(l: BkeySC<'_>, r: BkeySC<'_>) -> bool {
    let (a, b) = (l.k, r.k);
    let skip = if l.is::<BtreePtrV2>() {
        core::mem::offset_of!(BtreePtrV2, repr.seq)
    } else {
        0
    };
    a.u64s == b.u64s && a.key_type() == b.key_type() && a.p == b.p && a.bversion == b.bversion &&
        a.size == b.size && l.val_bytes().get(skip..) == r.val_bytes().get(skip..)
}
