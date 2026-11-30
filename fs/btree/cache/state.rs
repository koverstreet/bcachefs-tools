// SPDX-License-Identifier: GPL-2.0

use core::ptr::NonNull;
use core::sync::atomic::{fence, Ordering::SeqCst};
use crate::btree::bbpos::Bbpos;
use crate::btree::bkey::{BkeyI, BkeySC};
use crate::btree::cache::{btree_ptr_hash_val, cached_node, node_key_hash_val, BtreeCacheGuard,
    BtreeCacheLists, BtreeNodeCacheState as State, BtreeNodeList, NodeBufs};
use crate::btree::node::BtreeNode;
use crate::data_structures::cuckoo::{Cuckoo, Entry};
use crate::errcode::{BchError, Errcode};
use crate::format::Btree;
use crate::fs::Fs;
use crate::locking::{six::{six_lock_counts, six_lock_wakeup_all, SixLockType}, Guard as _};
use crate::os::kernel::is_vmalloc_addr;
use crate::prt;
use crate::util::{hash::GoldenRatio, projections::VolatileWriter, rcu::read_lock};

pub(crate) type NodeTable = Cuckoo<Entry<BtreeNode>, GoldenRatio>;

// set_hash_val() writes it only while the node isn't in the table
crate::keyed_by_value!(BtreeNode, |b| b.hash_val.get() => u64);

// what's shared is the node lock's, bc->lock's, or atomic
unsafe impl Sync for BtreeNode {}

impl BtreeNode {
    pub fn hash_val(&self) -> u64 {
        self.hash_val.get()
    }

    /// Under bc->lock: its one writer.
    fn set_hash_val(&self, _lists: &mut BtreeCacheGuard<'_>, v: u64) {
        self.hash_val.set(v)
    }

    pub fn cache_state(&self, lists: &BtreeCacheGuard<'_>) -> State {
        *lists.get_of(&self.cache_state)
    }

    fn set_cache_state(&self, lists: &mut BtreeCacheGuard<'_>, s: State) {
        *lists.get_mut_of(&self.cache_state) = s
    }
}

/* Pinning */

fn node_pinned(lists: &BtreeCacheLists, b: &BtreeNode) -> bool {
    let pos = Bbpos { btree: Btree(b.c.btree_id.get().into()), pos: b.key_peek().k.p };

    let mask = lists.pinned_nodes_mask[(b.c.level.get() != 0) as usize];

    mask & (1 << b.c.btree_id.get()) != 0 &&
        lists.pinned_nodes_start < pos &&
        lists.pinned_nodes_end >= pos
}

/*
 * The lists: a node is the cache's, freed only at exit, off them - and on at
 * most one, the one its state and its pinned flag say, all of them here
 * behind bc->lock. So moving one between them keeps every list's promise.
 */
impl BtreeCacheGuard<'_> {
    /// The live list of nodes dirty or clean, pinned or not.
    pub(crate) fn live_list(&mut self, dirty: bool, pinned: bool) -> &mut BtreeNodeList {
        let l = &mut self.live[pinned as usize];
        if dirty { &mut l.dirty } else { &mut l.clean }
    }

    /// The count of nodes in @state, pinned or not: none for FREED and NONE.
    fn nr(&mut self, state: State, pinned: bool) -> Option<&VolatileWriter<usize>> {
        let p = self.published();
        match state {
            State::CLEAN    => Some(&p.live_nr[pinned as usize].nr_clean),
            State::DIRTY    => Some(&p.live_nr[pinned as usize].nr_dirty),
            State::FREEABLE => Some(&p.nr_freeable),
            State::FREED | State::NONE => None,
        }
    }

    /// @b in @to, pinned or not: off the list its state and pinned flag had
    /// it on, onto that one's - the counts with it.
    pub(crate) fn set_node_state(&mut self, b: &BtreeNode, to: State, pinned: bool) {
        let (from, was_pinned) = (b.cache_state(self), b.flags.pinned());
        b.flags.set_pinned(pinned);
        b.set_cache_state(self, to);

        if let Some(nr) = self.nr(from, was_pinned) {
            nr.set(nr.get() - 1);
        }
        if let Some(nr) = self.nr(to, pinned) {
            nr.set(nr.get() + 1);
        }

        let pcpu = b.c.lock.six().readers.allocated();
        let (list, front) = match to {
            State::CLEAN | State::DIRTY => (Some(self.live_list(to == State::DIRTY, pinned)), false),
            State::FREEABLE => (Some(&mut self.freeable), true),
            State::FREED    => (Some(if pcpu { &mut self.freed_pcpu } else { &mut self.freed_nonpcpu }), true),
            State::NONE     => (None, false),
        };
        unsafe {
            BtreeNodeList::unlink(b);
            match list {
                Some(l) if front => l.push_front(b),
                Some(l)          => l.push_back(b),
                None             => {}
            }
        }
    }
}

/* Cache state transitions — see DOC(btree-node-cache). */

pub(super) fn state_hashed(state: State) -> bool {
    matches!(state, State::CLEAN | State::DIRTY)
}

fn state_has_buffer(state: State) -> bool {
    state_hashed(state) || state == State::FREEABLE
}

impl Fs {
    pub(crate) fn btree_node_transition_state_locked(&self, lists: &mut BtreeCacheGuard<'_>, b: &BtreeNode,
                                                     mut new: State) -> Result<(), BchError> {
        let bc = &self.btree.cache;
        let old = b.cache_state(lists);
        let mut pinned = b.flags.pinned();
        let mut ret = Ok(());
        let data = unsafe { NodeBufs::data_unlocked(&raw const (*b.contents.data_ptr()).bufs) };

        /*
         * Write lock required for transitions that touch the data buffer or
         * hash table; CLEAN↔DIRTY swap only moves the node between live[]
         * lists and is safe under bc->lock alone.
         */
        ebug_assert!((state_hashed(old) && state_hashed(new)) ||
                     six_lock_counts(b.c.lock.six()).n[SixLockType::SIX_LOCK_write as usize] != 0,
                     "cache state {old:?} -> {new:?} without the node write locked");
        assert!(!(state_has_buffer(old) || state_has_buffer(new)) || !data.is_null(),
                "cache state {old:?} -> {new:?} of a node with no buffer");
        /*
         * BTREE_NODE_dirty is meaningful only while a node is hashed (CLEAN /
         * DIRTY); once unhashed (FREEABLE / FREED) it must already be clear.
         * The dirty bit is what makes the cache_state DIRTY, so a FREEABLE
         * node with the bit set is an inconsistent state — and consumers that
         * need to scrub dirty nodes can rely on walking only live[].dirty.
         * Warn with the node dumped — the flags identify which path leaked
         * the dirty bit (write_blocked/never_write/noevict/need_write) — then
         * clear it and carry on: the state bookkeeping below handles the
         * DIRTY exit either way.
         */
        if crate::warn_once!(!state_hashed(new) && b.flags.dirty(), self,
                             "dirty node in unhashed state transition") {
            let mut msg = self.log().msg();
            prt!(msg, "dirty node in unhashed state transition {} -> {}\n", old as u32, new as u32);
            prt!(msg, "btree={} level={} cache_state={} flags=0x{:x} hash_val=0x{:x}\n",
                 b.c.btree_id.get(), b.c.level.get(), old as u32, b.flags.load().into_bits(), b.hash_val());
            b.flags.set_dirty(false);
        }

        if old == new {
            return Ok(());
        }

        let hashed_delta = state_hashed(new) as i32 - state_hashed(old) as i32;
        if hashed_delta > 0 {
            pinned = node_pinned(lists, b);

            b.set_hash_val(lists, node_key_hash_val(&b.key_peek()));
            ret = match bc.table.insert_new(unsafe { Entry::new(NonNull::from(b)) }) {
                Ok(Ok(()))  => Ok(()),
                Ok(Err(_))  => Err(Errcode::EEXIST_btree_node_cache_insert.into()),
                Err(_)      => Err(Errcode::ENOMEM_btree_node_cache_insert.into()),
            };
            if ret.is_err() {
                b.set_hash_val(lists, 0);
                new = State::FREEABLE;
            } else {
                lists.nr_vmalloc += is_vmalloc_addr(data) as usize;
                if let Some(nr) = lists.nr_by_btree.get_mut(b.c.btree_id.get() as usize) {
                    *nr += 1;
                }
            }
        }
        if hashed_delta < 0 {
            assert!(bc.table.remove_entry(&b.hash_val(), NonNull::from(b)),
                    "a hashed node, hash_val 0x{:x}, not in the table", b.hash_val());
            b.set_hash_val(lists, 0);
            b.flags.set_just_written(false);

            /*
             * The node identity is now gone. Any waiters parked on b->c.lock
             * were waiting on the *old* identity and have no business
             * waiting now — wake them all so they re-run the cycle detector
             * (and the upcoming identity check) and bail out of any wedge
             * caused by an invisible off-path intent holder (e.g. via
             * six_trylock_intent from btree_node_reclaim, which doesn't
             * publish itself on any btree_path the detector walks).
             *
             * Memory barrier pairs with the smp_mb() in
             * six_check_for_deadlock — without it, the lockless walker
             * can read a stale hash_val after wake and still think this is
             * the node it was looking for.
             */
            fence(SeqCst);
            six_lock_wakeup_all(b.c.lock.six());

            if let Some(nr) = lists.nr_by_btree.get_mut(b.c.btree_id.get() as usize) {
                *nr -= 1;
            }
            lists.nr_vmalloc -= is_vmalloc_addr(data) as usize;
        }

        match new {
            State::FREEABLE => {
                assert!(!b.flags.permanent(), "a permanent node made freeable");
                assert!(!data.is_null(), "a node with no buffer made freeable");
            }
            State::FREED => {
                assert!(!b.flags.permanent(), "a permanent node freed");
                assert!(data.is_null(), "a node freed with its buffer");
            }
            _ => {}
        }
        lists.set_node_state(b, new, pinned);

        bc.update_throttle();
        bc.nr_in_flight_wait.wake();
        ret
    }

    /*
     * Mark a btree node dirty: set the flag and, if the node is already
     * hashed, transition cache_state CLEAN → DIRTY. For nodes that aren't
     * yet hashed (e.g. fresh alloc out of prealloc_nodes — set_dirty fires
     * before hash insert there), only the flag is set; the eventual
     * hash-insert transition picks DIRTY via btree_node_live_state(b).
     *
     * Caller holds write lock on @b (commit / new-alloc path).
     * Idempotent if @b is already dirty.
     */
    pub fn btree_node_set_dirty(&self, b: &BtreeNode) {
        let mut lists = self.btree.cache.lock.lock();
        if b.flags.swap_dirty(true) {
            return;
        }
        if state_hashed(b.cache_state(&lists)) {
            let _ = self.btree_node_transition_state_locked(&mut lists, b, State::DIRTY);
        }
    }

    /*
     * Settle a hashed node's cache_state from its current flag bits. Called from
     * the !rearm branch of write_done() after the cmpxchg has cleared
     * write_in_flight; if the dirty bit is also clear the node moves to CLEAN,
     * otherwise btree_node_live_state returns DIRTY and the transition is a
     * no-op.
     *
     * Skipped when the node isn't in a hashed state — e.g. a node can sit on the
     * freeable list with a write still in flight, and we don't want to drag it
     * back into the live lists.
     */
    pub fn btree_node_write_done_clean(&self, b: &BtreeNode) {
        let mut lists = self.btree.cache.lock.lock();
        if state_hashed(b.cache_state(&lists)) {
            let _ = self.btree_node_transition_state_locked(&mut lists, b, b.live_state());
        }
    }

    pub fn btree_node_transition_state(&self, b: &BtreeNode, target: State) -> Result<(), BchError> {
        let mut lists = self.btree.cache.lock.lock();
        self.btree_node_transition_state_locked(&mut lists, b, target)
    }

    #[inline(always)]
    pub(super) fn btree_cache_find(&self, k: &BkeyI) -> Option<&BtreeNode> {
        let v = btree_ptr_hash_val(BkeySC::from(k));

        self.btree.cache.table.get_entry(&v, &read_lock()).map(|b| unsafe { cached_node(self, b) })
    }
}
