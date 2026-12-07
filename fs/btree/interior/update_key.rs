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
use crate::btree::path::Paths;
use crate::btree::trigger::{key_trigger, TriggerOp};
use crate::data::{ptrs::BtreePtrs, reconcile::needs_reconcile::strip_reconcile};
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, JsetEntryType, Level};
use crate::util::vstructs::Validated;

impl<'a, 't> TransAttempt<'a, 't> {
    /// The pointer to the node at @level of @btree, at @key's position, made
    /// @key, committed.
    pub fn btree_node_update_key_at_pos<V: ?Sized + BkeyVal<State = Validated>>(
        &self, btree: Btree, level: u32, key: TransBkey<'a, 't, V>,
    ) -> Result<(), BchError> {
        self.node_update_key_at_pos(btree, level, key.untyped())
    }

    fn node_update_key_at_pos(&self, btree: Btree, level: u32, key: TransBkey<'a, 't>) -> Result<(), BchError> {
        assert!(key.is::<BtreePtrs>(), "a node's key made one that isn't a btree pointer");

        let mut iter = BtreeNodeIter::new(self, btree, key.k().p, 0, level - 1, BtreeIterFlags::empty());
        let b = iter.peek_ref(self)?.expect("the node a btree node pointer points to");
        self.node_update_key(iter.iter(), b, key, CommitFlags::NO_ENOSPC.into(), false)
    }

    /// @node's key made @key - in its parent, or as the root, and in the node:
    /// @node is what @iter is at.
    pub(crate) fn btree_node_update_key<V: ?Sized + BkeyVal<State = Validated>>(
        &self,
        iter:          &mut BtreeIter<'a>,
        node:          BtreeNodeRef,
        key:           TransBkey<'a, 't, V>,
        flags:         impl Into<CommitOpts>,
        skip_triggers: bool,
    ) -> Result<(), BchError> {
        self.node_update_key(iter, node, key.untyped(), flags.into(), skip_triggers)
    }

    fn node_update_key(&self, iter: &mut BtreeIter<'a>, node: BtreeNodeRef, key: TransBkey<'a, 't>,
                       flags: CommitOpts, skip_triggers: bool) -> Result<(), BchError> {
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

    fn node_update_key_in(&self, iter: &mut BtreeIter<'a>, node: BtreeNodeRef, mut key: TransBkey<'a, 't>,
                          flags: CommitOpts, skip_triggers: bool) -> Result<(), BchError> {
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

            (level, Btree(b.c.btree_id.get().into()), b.will_make_reachable(), b.key_peek())
        };

        if new_node {
            return self.new_node_update_key(iter, node, key);
        }

        let pos = key.k().p;
        let mut root_key = None;
        if !fs.btree_id_root(btree.into()).is_some_and(|r| ptr::eq(r, node.as_ptr())) {
            let mut parent = BtreeNodeIter::new(self, btree, old.k.p, 0, u32::from(level) + 1,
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

            if !skip_triggers {
                let mut op = TriggerOp::new(btree, u32::from(level) + 1, BkeySC::from(&*old), key.reborrow(),
                                            UpdateTriggerFlags::INSERT |
                                            UpdateTriggerFlags::OVERWRITE |
                                            UpdateTriggerFlags::TRANSACTIONAL);
                key_trigger(self, &mut op)?;
            }

            self.journal_entry_add(JsetEntryType::overwrite, btree.0 as u8, level.get() + 1, &*old)?;
            self.journal_entry_add(JsetEntryType::btree_root, btree.0 as u8, level.get(), key.as_ref())?;

            /*
             * propagated back to c->btree.roots[].key by
             * bch2_journal_entry_to_btree_root() incorrect for
             */
            root_key = Some(key);
        }

        // The key as committed: the parent update's triggers edit it - the
        // reconcile trigger adds its reconcile_bp
        let res = DiskReservation::new(fs);
        let key = self.commit_then(Some(&res), flags, |paths| {
            let mut k = NodeKey::default();
            match &root_key {
                Some(key) => k.set_key(key.as_sc()),
                None => k.set_key(paths.update_keys()
                    .find(|(e, u)| e.bits.btree_id() == btree &&
                                   Some(e.bits.level()) == level.parent() &&
                                   u.k.p == pos)
                    .expect("the update of the node's pointer, just committed").1),
            }
            k
        })?;

        let mut paths = trans.paths();
        let new_b = paths[iter.path].locked_btree_node(level).expect("a node held across the commit");
        if !ptr::eq(new_b.node(), node.as_ptr()) {
            /*
             * We were asked to update the key for a node that was
             * also modified during the commit (due to triggers),
             * and that node was freed:
             */
            assert!(new_b.will_make_reachable(), "a node replaced in its key's commit, by one not yet reachable");
            return Ok(());
        }

        self.node_key_set(&mut paths, iter, level, BkeySC::from(&*key));
        Ok(())
    }

    /// A new node's key: the update that will make it reachable has it, and
    /// gives it to the parent as it commits - the parent's until then is the
    /// split's, never journaled.
    fn new_node_update_key(&self, iter: &BtreeIter<'a>, node: BtreeNodeRef, mut key: TransBkey<'_, 't>)
        -> Result<(), BchError>
    {
        let trans = self.trans();
        let fs = self.fs();
        let mut paths = trans.paths();
        let level = paths[iter.path].level().expect("a node's key update, its path at the node");

        let mut commit_lock = trans.mutex_lock(&mut paths, &fs.btree.interior_updates.commit_lock)?;

        let Some(update) = paths[iter.path].locked_btree_node(level)
            .expect("a new node, held by its path").will_make_reachable.update() else {
            return Err(trans.restart(Errcode::transaction_restart_nested));
        };

        /*
         * Reconcile state on a new node's key is computed, with
         * triggers, by btree_update_nodes_written_trans() - which
         * strips it again if the node is freed before it becomes
         * reachable. The update that frees it runs trigger_old on
         * b->key, so b->key mustn't carry reconcile state that
         * trigger_new never saw:
         */
        strip_reconcile(fs, key.reborrow());

        self.node_key_set(&mut paths, iter, level, key.as_sc());

        unsafe { update.as_ref() }.new_node_key_set(&mut commit_lock, node, key.as_sc());
        Ok(())
    }

    /// The node at @level's own copy of its key made @key, under its write lock.
    fn node_key_set(&self, paths: &mut Paths<'_>, iter: &BtreeIter<'a>, level: Level, key: BkeySC<'_>) {
        let trans = self.trans();

        trans.node_lock_write_nofail(paths, iter.path, level);
        paths[iter.path].locked_btree_node_mut(level).expect("a node write locked for its key").set_key(key);
        trans.node_unlock_write(paths, iter.path, level);
    }
}
