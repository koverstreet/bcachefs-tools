// SPDX-License-Identifier: GPL-2.0

use core::ptr::NonNull;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};
use crate::btree::bbpos::Bbpos;
use crate::btree::bkey::{BkeyI, BkeySC};
use crate::btree::cache::{btree_ptr_hash_val, cached_node, node_hash_val, BtreeCacheGuard,
    BtreeCacheLists, BtreeNodeCacheState as State, BtreeNodeList, CleanNode, Accesses};
use crate::btree::node::BtreeNode;
use crate::data_structures::cuckoo::{Cuckoo, Entry};
use crate::errcode::{BchError, Errcode};
use crate::fs::Fs;
use crate::locking::{six::{six_lock_counts, six_lock_wakeup_all, SixLockType}, Guard as _, MemallocFlags};
use crate::os::kernel::is_vmalloc_addr;
use crate::os::time::{Coarse, Duration, Instant};
use crate::prt;
use crate::util::{alloc::AllocError, backref::BackRef, projections::VolatileWriter, rcu::read_lock};

pub(crate) type NodeTable = Cuckoo<Entry<BtreeNode>>;

const ACCESS_PERIOD: Duration<Coarse> = Duration::from_millis(100);

// set_hash_val() writes it only while the node isn't in the table
crate::keyed_by_value!(BtreeNode, |b| b.hash_val.get() => u64);

// what's shared is the node lock's, bc->lock's, or atomic
unsafe impl Sync for BtreeNode {}

impl BtreeNode {
    pub fn hash_val(&self) -> u64 {
        self.hash_val.get()
    }

    /// Under the node's write lock: its one writer.
    fn set_hash_val(&self, v: u64) {
        self.hash_val.set(v)
    }

    pub fn cache_state(&self, lists: &BtreeCacheGuard<'_>) -> State {
        *lists.get_of(&self.cache_state)
    }

    fn set_cache_state(&self, lists: &mut BtreeCacheGuard<'_>, s: State) {
        *lists.get_mut_of(&self.cache_state) = s
    }

    pub fn mark_accessed(&self) {
        let (now, last) = (Instant::now(), self.accessed.load(Relaxed));
        if last.is_none_or(|last| now >= last.saturating_add(ACCESS_PERIOD)) {
            self.accessed_prev.store(last, Relaxed);
            self.accessed.store(Some(now), Relaxed);
        }
    }

    pub(super) fn mark_allocated(&self) {
        self.accessed_prev.store(None, Relaxed);
        self.accessed.store(Some(Instant::now()), Relaxed);
    }

    pub(super) fn accesses(&self) -> Accesses {
        Accesses { prev: self.accessed_prev.load(Relaxed), last: self.accessed.load(Relaxed) }
    }

    pub(super) fn pcpu_read_locks(&self) -> bool {
        self.c.lock.six().readers.allocated()
    }
}

/* Pinning */

fn node_pinned(lists: &BtreeCacheLists, b: &BtreeNode) -> bool {
    let pos = Bbpos { btree: b.c.btree(), pos: b.key_peek().k.p.into() };

    let mask = lists.pinned_nodes_mask[(b.c.level.get() != 0) as usize];

    mask.has(b.c.btree()) &&
        lists.pinned_nodes_start < pos &&
        lists.pinned_nodes_end >= pos
}

/*
 * The lists: a node is the cache's, freed only at exit, off them - and on at
 * most one, the one its state and its pinned flag say, all of them here
 * behind bc->lock. So moving one between them keeps every list's promise.
 */
#[cstruct_macros::incoherent]
impl BtreeCacheGuard<'_> {
    pub(super) fn reserve_clean(&mut self, pcpu_read_locks: bool) -> Result<(), AllocError> {
        let nr = self.nr_structs[pcpu_read_locks as usize] + 1;
        for l in &mut self.live {
            let heap = &mut l.clean[pcpu_read_locks as usize];
            heap.reserve(nr - heap.len())?;
        }
        self.nr_structs[pcpu_read_locks as usize] = nr;
        Ok(())
    }

    pub(super) fn clean_first<'f>(&self, fs: &'f Fs, pinned: usize, pcpu: usize) -> Option<&'f BtreeNode> {
        self.live[pinned].clean[pcpu].peek().map(|e| unsafe { cached_node(fs, &*e.node) })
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

    /// The count of @b's btree's nodes in @state: none unhashed.
    fn nr_in_btree(&mut self, b: &BtreeNode, state: State) -> Option<&mut usize> {
        let nr = self.nr_by_btree.get_mut(b.c.btree())?;
        match state {
            State::CLEAN => Some(&mut nr.nr_clean),
            State::DIRTY => Some(&mut nr.nr_dirty),
            _            => None,
        }
    }

    /// @b in @to, pinned or not: off the list its state and pinned flag had
    /// it on, onto that one's - the counts with it.
    pub(crate) fn set_node_state(&mut self, b: &BtreeNode, to: State, pinned: bool) {
        let (from, was_pinned) = (b.cache_state(self), b.flags.pinned(Relaxed));
        b.flags.set_pinned(pinned, Relaxed);
        b.set_cache_state(self, to);

        if let Some(nr) = self.nr(from, was_pinned) {
            nr.set(nr.get() - 1);
        }
        if let Some(nr) = self.nr(to, pinned) {
            nr.set(nr.get() + 1);
        }
        if let Some(nr) = self.nr_in_btree(b, from) {
            *nr -= 1;
        }
        if let Some(nr) = self.nr_in_btree(b, to) {
            *nr += 1;
        }

        let pcpu = b.pcpu_read_locks();
        if from == State::CLEAN {
            let e = self.live[was_pinned as usize].clean[pcpu as usize].remove(b.clean_idx.get())
                .expect("a clean node's index, past its heap");
            assert!(core::ptr::eq(&*e.node, b), "a clean node's index, another node's");
        }
        if to == State::CLEAN {
            let e = CleanNode { accesses: b.accesses(), node: unsafe { BackRef::new(b) } };
            if self.live[pinned as usize].clean[pcpu as usize].push_within_capacity(e).is_err() {
                panic!("no room in a clean heap: reserve_clean() makes it as structs are allocated");
            }
        }

        let (list, front) = match to {
            State::DIRTY    => (Some(&mut self.live[pinned as usize].dirty), false),
            State::FREEABLE => (Some(&mut self.freeable), true),
            State::FREED    => (Some(if pcpu { &mut self.freed_pcpu } else { &mut self.freed_nonpcpu }), true),
            State::CLEAN | State::NONE => (None, false),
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
    fn transition_state_locked(&self, lists: &mut BtreeCacheGuard<'_>, b: &BtreeNode, new: State) {
        let bc = &self.btree.cache;
        let old = b.cache_state(lists);
        let mut pinned = b.flags.pinned(Relaxed);
        let data = b.data_unlocked();

        /*
         * Write lock required for transitions that touch the data buffer or
         * hash table; CLEAN↔DIRTY swap only moves the node between live[]
         * lists and is safe under bc->lock alone.
         */
        ebug_assert!((state_hashed(old) && state_hashed(new)) ||
                     six_lock_counts(b.c.lock.six())[SixLockType::SIX_LOCK_write] != 0,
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
        if crate::warn_once!(!state_hashed(new) && b.flags.dirty(Relaxed), self,
                             "dirty node in unhashed state transition") {
            let mut msg = self.log().msg();
            prt!(msg, "dirty node in unhashed state transition {} -> {}\n", old as u32, new as u32);
            prt!(msg, "btree={} level={} cache_state={} flags=0x{:x} hash_val=0x{:x}\n",
                 b.c.btree_id.get(), b.c.level.get(), old as u32, b.flags.load(Relaxed).into_bits(), b.hash_val());
            self.btree_node_clear_dirty(b);
        }

        if old == new {
            return;
        }

        let hashed_delta = state_hashed(new) as i32 - state_hashed(old) as i32;
        if hashed_delta > 0 {
            assert!(b.hash_val() != 0, "a node hashed in with bc->lock already held");
            pinned = node_pinned(lists, b);

            lists.nr_vmalloc += is_vmalloc_addr(data) as usize;
        }
        if hashed_delta < 0 {
            assert!(bc.table.remove_entry(&b.hash_val(), NonNull::from(b)),
                    "a hashed node, hash_val 0x{:x}, not in the table", b.hash_val());
            b.set_hash_val(0);
            b.flags.set_just_written(false, Relaxed);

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

            lists.nr_vmalloc -= is_vmalloc_addr(data) as usize;
        }

        match new {
            State::FREEABLE => {
                assert!(!b.flags.permanent(Relaxed), "a permanent node made freeable");
                assert!(!data.is_null(), "a node with no buffer made freeable");
            }
            State::FREED => {
                assert!(!b.flags.permanent(Relaxed), "a permanent node freed");
                assert!(data.is_null(), "a node freed with its buffer");
            }
            _ => {}
        }
        lists.set_node_state(b, new, pinned);

        bc.update_throttle();
        bc.nr_in_flight_wait.wake();
    }

    fn hash_insert(&self, b: &BtreeNode) -> Result<(), BchError> {
        ebug_assert!(six_lock_counts(b.c.lock.six())[SixLockType::SIX_LOCK_write] != 0,
                     "a node into the hash table without the node write locked");
        b.set_hash_val(node_hash_val(b));

        let _noio = MemallocFlags::noio();
        let err = match self.btree.cache.table.insert_new(unsafe { Entry::new(NonNull::from(b)) }) {
            Ok(Ok(()))  => return Ok(()),
            Ok(Err(_))  => Errcode::EEXIST_btree_node_cache_insert,
            Err(_)      => Errcode::ENOMEM_btree_node_cache_insert,
        };
        b.set_hash_val(0);
        Err(err.into())
    }

    pub fn btree_node_transition_state(&self, lists: Option<&mut BtreeCacheGuard<'_>>, b: &BtreeNode,
                                       target: State) -> Result<(), BchError> {
        let Some(lists) = lists else {
            let ret = if b.hash_val() == 0 && state_hashed(target) { self.hash_insert(b) } else { Ok(()) };
            let target = if ret.is_ok() { target } else { State::FREEABLE };
            self.transition_state_locked(&mut self.btree.cache.lock.lock(), b, target);
            return ret;
        };
        self.transition_state_locked(lists, b, target);
        Ok(())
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
        if b.flags.swap_dirty(true, SeqCst) {
            return;
        }
        self.btree.cache.nr_unwritten.fetch_add(1, Relaxed);
        if state_hashed(b.cache_state(&lists)) {
            self.transition_state_locked(&mut lists, b, State::DIRTY);
        }
    }

    /// @b's BTREE_NODE_dirty cleared, other than by a write taking its
    /// updates - counted off if it was set.
    pub(crate) fn btree_node_clear_dirty(&self, b: &BtreeNode) {
        if b.flags.swap_dirty(false, SeqCst) {
            self.btree.cache.nr_unwritten.fetch_sub(1, Relaxed);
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
            self.transition_state_locked(&mut lists, b, b.live_state());
        }
    }

    #[inline(always)]
    pub(super) fn btree_cache_find(&self, k: &BkeyI) -> Option<&BtreeNode> {
        let v = btree_ptr_hash_val(BkeySC::from(k));

        self.btree.cache.table.get_entry(&v, &read_lock()).map(|b| unsafe { cached_node(self, b) })
    }
}
