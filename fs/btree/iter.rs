// SPDX-License-Identifier: GPL-2.0

//! The btree iterator: BtreeIter, a position in one btree of a transaction,
//! and the peeks that find keys from it.
//!
//! An iterator holds paths by their index in the transaction's path table:
//! path, at its search key; update_path, filtering snapshots with intent, not
//! extents, at the found key's position in the iterator's own snapshot, for an
//! update there; key_cache_path, while the key it returned is the key cache's.
//! Methods ending in _in take the path table, borrowed by their caller.
//!
//! A peek returns a KeyVal: the key's value, in a node a path holds or in
//! transaction memory, with its header in the iterator's k. A key borrows the
//! iterator and the attempt it was peeked in, and is good until either moves
//! on. Not in the types: a commit changes the leaves it writes in place, so a
//! key is stale after one too.
//!
//! The search key is pos, or for extents its successor: an extent is indexed
//! by its end, so the first one covering pos ends past it, and pos may be
//! inside the extent returned.
//!
//! - peek_max: the next key, up to @end.
//! - peek_slot: the key at pos, or a hole there - a deleted key; for extents
//!   sized to the next key, or @end. One of four, by the iterator: _cached, a
//!   key cache iterator's; _keys, a btree of keys without snapshot filtering;
//!   _filtered, keys with; _extents. The last two take the leaf's next key when
//!   it's ours, not a whiteout, and nothing's overlaid on the btree, as the
//!   path is at the search key already; otherwise peek_max on a copy of the
//!   iterator finds it, past whiteouts.
//! - peek_prev_min: the greatest key at or below pos - for extents, starting
//!   before it - down to @end; trimmed, pos is left at the end of what's
//!   returned.
//! - peek_node: the node at the iterator's level.
//!
//! Snapshot filtering: a key is visible in the iterator's snapshot if its
//! snapshot is an ancestor. At each position the nearest ancestor's version
//! wins, and if that's a whiteout nothing is visible. Snapshot IDs decrease
//! from the root down, so a backwards search meets a position's versions
//! furthest ancestor first: peek_prev_min resolves each position it stops at
//! forwards instead, with peek_visible_at.
//!
//! TRIM: an extent straddling the window - [pos, end), backwards [end, pos) -
//! comes back cut to it, k with it, so a walk stops at the window's edge, and
//! an update of what's returned replaces only the window. A key with no value
//! is cut in k alone; one with a value - pointers, a reflink_p's idx, inline
//! data, which move with a cut - in a copy in transaction memory.
//!
//! READ_ERRORS: a node that failed to read is returned held like any other,
//! with no keys, for topology repair to evict through the path that holds it.
//!
//! Trigger flags: TRANSACTIONAL, ATOMIC and GC are the phase a trigger runs
//! in, and every caller passes exactly one - the reflink_p trigger's
//! transactional and gc passes share a walk position. TRANSACTIONAL runs in
//! the commit and may queue updates; ATOMIC under the journal reservation and
//! node write locks, the commit certain, so an error goes emergency
//! read-only; GC is gc/fsck recalculating. INSERT is the new key entering the
//! btree, OVERWRITE the old one leaving; NORUN runs none.
//!
//! Commit flags: NO_JOURNAL_RES pins the journal entry at the transaction's
//! journal_res.seq instead of reserving; JOURNAL_RECLAIM is a commit journal
//! reclaim needs, which fails rather than deadlock without the reclaim
//! watermark; SKIP_ACCOUNTING_APPLY is replay's, its accounting applied.
//!
//! btree_iter_params_valid() checks a combination of btree, level, range and
//! flags from userspace against what the iterator asserts.
//!
//! peek_parallel() walks btrees in step: each iterator peeked, its position as
//! @to_walk has it - for a btree keyed apart from the others - and the walk at
//! the least of them, with each iterator's key there, None for one ahead.
//!
//! polonius_key(): a loop that returns the key it stops at, and advances
//! otherwise - or a function that returns a key found on one path, and uses
//! the iterator on another - is sound, the key's borrow dead where the
//! iterator's used, but NLL rejects it (problem case #3) and Polonius
//! doesn't. This gives the key the caller's borrow of the iterator, which
//! mustn't be touched again before the key is returned. It goes once Polonius
//! is stable, each use a plain k.
//!
//! with_key_cache_write_lock(): cycling the key cache entry's write lock
//! advances its sequence, so the relock of anything that decided on the key
//! fails. The iterator holds its leaf intent locked, so no entry is created
//! meanwhile: a fill write locks the leaf.
//!
//! BtreeNodeRef: a node of the cache, held or not - its memory lives as long
//! as the filesystem, but once let go it may be reused as another node.

/* DOC_LATEX(btree-programmer-interface)
 *
 * This section describes the btree interface from a programmer's perspective:
 * how to look up keys, iterate, and perform updates.
 *
 * \paragraph{Btrees and keys}
 *
 * Keys are indexed in a small number of btrees: one for extents, another for
 * inodes, another for directory entries, and so on. New btree types can be
 * added for new features without on-disk format changes---many features were
 * added this way (e.g.\ erasure coding stripes, backpointers, accounting).
 *
 * The btree interface is iteration-oriented rather than lookup-oriented.
 * Lookup is not exposed as a primitive because most usage involves iterating
 * from a given position. The fundamental operation is: position an iterator,
 * then peek at or advance through keys.
 *
 * \paragraph{Transactions}
 *
 * All btree operations go through a transaction (\texttt{struct btree\_trans}).
 * A transaction provides:
 *
 * \begin{itemize}
 * \item Atomic multi-key updates across any combination of btrees
 * \item Automatic lock management and deadlock avoidance
 * \item Restart handling when locks are contended
 * \end{itemize}
 *
 * Transactions are allocated with \texttt{bch2\_trans\_get()} and released with
 * \texttt{bch2\_trans\_put()}. Within a transaction, iterators are created with
 * \texttt{bch2\_trans\_iter\_init()} specifying the btree ID and starting
 * position.
 *
 * \paragraph{Basic iteration}
 *
 * The core iteration pattern:
 *
 * \begin{verbatim}
 *     struct btree_iter iter;
 *     struct bkey_s_c k;
 *
 *     bch2_trans_iter_init(trans, &iter, BTREE_ID_extents,
 *                          POS(inode, offset), 0);
 *
 *     while ((k = bch2_btree_iter_peek(&iter)).k) {
 *         // process key
 *         bch2_btree_iter_advance(&iter);
 *     }
 *
 *     bch2_trans_iter_exit(trans, &iter);
 * \end{verbatim}
 *
 * The convenience macro \texttt{for\_each\_btree\_key()} wraps this pattern:
 *
 * \begin{verbatim}
 *     for_each_btree_key(trans, iter, BTREE_ID_extents,
 *                        POS(inode, 0), 0, k, ret)
 *         printk("extent at %llu:%llu\n",
 *                k.k->p.inode, k.k->p.offset);
 * \end{verbatim}
 *
 * \paragraph{Lookup}
 *
 * Lookup can be implemented via iteration: position an iterator, peek, and
 * check if the returned key matches:
 *
 * \begin{verbatim}
 *     bch2_trans_iter_init(trans, &iter, BTREE_ID_inodes,
 *                          POS(inum, 0), 0);
 *     k = bch2_btree_iter_peek_slot(&iter);
 *     if (k.k && k.k->type == KEY_TYPE_inode)
 *         // found it
 * \end{verbatim}
 *
 * The \texttt{peek\_slot()} variant returns a key at exactly the requested
 * position, synthesizing a deleted key if no key exists there. This is useful
 * for checking whether a specific slot is occupied.
 *
 * \paragraph{Updates}
 *
 * Updates are staged in the transaction and committed atomically:
 *
 * \begin{verbatim}
 *     struct bkey_i_inode *inode = ...;
 *
 *     ret = bch2_trans_update(trans, &iter, &inode->k_i, 0);
 *     if (ret)
 *         return ret;
 *
 *     ret = bch2_trans_commit(trans, NULL, NULL, 0);
 * \end{verbatim}
 *
 * Multiple updates can be staged before a single commit, and they will all
 * be applied atomically. Updates to different btrees within the same
 * transaction are also atomic.
 *
 * \paragraph{Restarts}
 *
 * Transactions may need to restart due to lock contention or other conflicts.
 * The standard pattern uses \texttt{lockrestart\_do()}:
 *
 * \begin{verbatim}
 *     ret = lockrestart_do(trans,
 *         do_something(trans) ?:
 *         bch2_trans_commit(trans, NULL, NULL, 0));
 * \end{verbatim}
 *
 * This automatically retries the operation if a restart is needed. All code
 * within the retry block must be idempotent---it may execute multiple times.
 */

/* DOC(btree-iterators)
 *
 * A btree iterator (`struct btree_iter`) maintains a full path from the root
 * of a btree down to a specific key in a leaf node. At each level, the
 * iterator holds a pointer to the btree node, a node-level iterator (which
 * merges across the multiple sorted bsets within that node), and a lock
 * sequence number for efficient relock-after-restart.
 *
 * The fundamental invariant is that `iter.pos` must always be consistent with
 * the node iterators: at every level, the node iterator points to the first
 * key >= `iter.pos`, and the previous key compares strictly less. This is the
 * correct position for inserting a new key at `iter.pos`.
 *
 * Iterators support several modes: `peek()` returns the next key and advances
 * `iter.pos` to match; `peek_slot()` returns the key at exactly `iter.pos`
 * (synthesizing a deleted key for empty slots); `peek_prev()` iterates
 * backwards. Extent iterators have special semantics: extents are indexed by
 * their end position, so the first extent covering a range starting at
 * `iter.pos` is found by searching for the first key strictly greater than
 * `iter.pos`. When iterating over extents by slots, holes between extents are
 * synthesized, guaranteeing that the returned keys exactly cover the keyspace
 * with monotonically increasing positions.
 *
 * Multiple iterators within a transaction coexist without invalidating each
 * other. On transaction restart, each iterator's saved position allows it to
 * resume from where it left off.
 */

pub use super::trans::BtreeTrans;
pub use super::for_each::*;
pub use super::trans_attempt::*;

use core::cell::Cell;
use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering::Relaxed;
use crate::btree::bbpos::Blbpos;
use crate::btree::bkey::*;
use sum_refinements::SumRefinement;
use crate::btree::cache::cached_node;
use crate::btree::journal_overlay;
use crate::btree::node::BtreeNode;
use crate::btree::path::{level_into_bits, KeyVal, LockedNode, PathIdx, Paths};
use crate::data::{extents::{cut_back_s, cut_front_s}, ptrs::BtreePtrs};
use crate::debug::{params::debug_check_iterators, trace::events};
use crate::errcode::{BchError, Errcode};
use crate::format::{BTREE_MAX_DEPTH, Bkey, BkeyType, Bpos, Btree, Level};
use crate::fs::Fs;
use crate::prt;
use crate::snapshots::snapshot::is_ancestor;
use crate::util::{max_of, vstructs::Validated, Printbuf};
use cstruct_macros::{stable_enum, bitfield, BitfieldMembers};
use nestify::nest;

nest! {
    #[derive(BitfieldMembers)]
    pub struct BtreeIter<'t> {
        pub(in crate::btree) trans: &'t BtreeTrans<'t>,
        pub(in crate::btree) path: PathIdx,
        pub(in crate::btree) update_path: PathIdx,
        pub(in crate::btree) key_cache_path: core::cell::Cell<PathIdx>,

        #[members]
        #>[bitfield(u8)]
        pub(in crate::btree) bits: pub struct BtreeIterBits {
            #[bits(8)] pub(self) btree_id: Btree,
        },
        pub(in crate::btree) min_depth: u8,
        pub(in crate::btree) flags: BtreeIterFlags,
        pub(in crate::btree) snapshot: u32,
        pub(in crate::btree) pos: Bpos,
        pub(in crate::btree) k: Bkey,
        pub(in crate::btree) journal_idx: usize,
        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        pub(in crate::btree) ip_allocated: usize,
    }
}

impl BtreeIter<'_> {
    pub fn btree(&self) -> Btree {
        self.bits.btree_id()
    }

    pub(in crate::btree) fn set_btree(&mut self, btree: Btree) {
        self.bits.set_btree_id(btree);
    }
}

#[stable_enum(closed)]
#[mask(BtreeIterFlags: u32)]
#[repr(u32)]
pub enum BtreeIterFlag {
    SLOTS,
    PREV,
    INTENT,
    PREFETCH,
    IS_EXTENTS,
    NOT_EXTENTS,
    CACHED,
    KEY_CACHED,
    WITH_JOURNAL,
    SNAPSHOT_FIELD,
    ALL_SNAPSHOTS,
    FILTER_SNAPSHOTS,
    NOFILTER_WHITEOUTS,
    NOPRESERVE,
    NOFILL,
    CACHED_NOFILL,
    KEY_CACHE_FILL,
    COMMITTED,
    TRIM,
    READ_ERRORS,
}

#[stable_enum(closed)]
#[mask(UpdateTriggerFlags: u32)]
#[repr(u32)]
pub enum UpdateTriggerFlag {
    INTERNAL_SNAPSHOT_NODE,
    NOJOURNAL,
    KEY_CACHE_RECLAIM,
    OVERWRITE_TRIGGERED,

    NORUN,
    TRANSACTIONAL,
    ATOMIC,
    GC,
    INSERT,
    OVERWRITE,
    IS_DISCARD,
    SET_NEEDS_RECONCILE_DONE,
    INSERT_NOFAIL,
}

#[stable_enum(closed)]
#[mask(CommitFlags: u32)]
#[repr(u32)]
pub enum CommitFlag {
    NO_ENOSPC,
    NO_CHECK_RW,
    NO_JOURNAL_RES,
    NO_SKIP_NOOPS,
    JOURNAL_RECLAIM,
    JOURNAL_REPLAY,
    SKIP_ACCOUNTING_APPLY,
}

fn bkey_arm<'k, K: ?Sized + SumRefinement<AnyVal>>(fs: &Fs, k: BkeySC<'k>) -> Result<BkeySC<'k, In<K, Validated>>, BchError> {
    fs.require(k.arm::<K>(), Errcode::ENOENT_bkey_type_mismatch)
}

impl BtreeIter<'_> {
    pub(crate) fn iter_flags(&self) -> BtreeIterFlags {
        self.flags
    }

    pub fn set_dontneed(&mut self) {
        let trans = self.trans;
        self.set_dontneed_in(&mut trans.paths());
    }

    pub fn set_pos(&mut self, pos: Bpos) {
        if self.update_path != 0 {
            let trans = self.trans;
            self.put_update_path(&mut trans.paths());
        }
        self.set_pos_noput(pos);
    }

    pub(super) fn set_pos_in(&mut self, paths: &mut Paths<'_>, pos: Bpos) {
        self.put_update_path(paths);
        self.set_pos_noput(pos);
    }

    fn put_update_path(&mut self, paths: &mut Paths<'_>) {
        if self.update_path != 0 {
            self.trans.path_put(paths, self.update_path, self.intent());
        }
        self.update_path = 0;
    }

    fn set_pos_noput(&mut self, mut pos: Bpos) {
        if !self.iter_flags().contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            pos = pos.with_snapshot(self.snapshot);
        }

        self.k.set_key_type(BkeyType::deleted);
        self.k.p     = pos.into();
        self.k.size  = 0;
        self.pos     = pos;
    }

    fn intent(&self) -> bool {
        self.iter_flags().contains(BtreeIterFlags::INTENT)
    }

    pub(super) fn peek_max_type_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos,
                                   flags: BtreeIterFlags) -> Peeked {
        let slots = flags.contains(BtreeIterFlags::SLOTS);
        let prev  = flags.contains(BtreeIterFlags::PREV);

        match (prev, slots) {
            (false, false) => self.peek_max_in(t, paths, end),
            (true,  false) => self.peek_prev_min_in(t, paths, end),
            (true,  true)  =>
                if bkey_lt(self.pos, end) { Ok(None) }
                else { self.peek_prev_type_in(t, paths, flags) },
            (false, true) if self.trims() =>
                if bkey_ge(self.pos, end) { Ok(None) }
                else { self.peek_slot_max_in(t, paths, end) },
            (false, true) =>
                if bkey_gt(self.pos, end) { Ok(None) }
                else { self.peek_slot_in(t, paths) },
        }
    }

    fn peek_prev_type_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, flags: BtreeIterFlags) -> Peeked {
        if flags.contains(BtreeIterFlags::SLOTS) {
            assert!(!self.is_extents(), "reverse slots on an extents iterator");
            self.peek_slot_in(t, paths)
        } else {
            self.peek_prev_min_in(t, paths, POS_MIN)
        }
    }
}

pub(super) type Peeked = Result<Option<KeyVal>, BchError>;

#[cold]
#[inline(never)]
fn peek_trace(out: &mut Printbuf, fs: &Fs, k: Result<Option<BkeySC<'_>>, BchError>) {
    match k {
        Err(e)      => prt!(out, "{}", e),
        Ok(Some(k)) => bkey_val_to_text(out, Some(fs), k),
        Ok(None)    => prt!(out, "(null)"),
    }
}

enum FilterSnapshots {
    Ok,
    Continue,
    End,
}

pub(crate) fn btree_id_cached(btree: Btree) -> bool {
    matches!(btree, Btree::alloc | Btree::inodes | Btree::logged_ops | Btree::stripes | Btree::subvolumes)
}

fn alive_btree(trans: &BtreeTrans<'_>, id: u32) -> Btree {
    let nr = trans.fs().btree_id_nr_alive();
    assert!(id < nr, "an iterator on btree {id}, of a filesystem with {nr}");
    Btree(id)
}

fn btree_iter_flags(trans: &BtreeTrans<'_>, btree: Btree, level: u32, mut flags: BtreeIterFlags) -> BtreeIterFlags {
    let bf = btree.flags();

    if level != 0 || !btree_id_cached(btree) {
        flags -= BtreeIterFlags::CACHED | BtreeIterFlags::KEY_CACHED;
    } else if !flags.contains(BtreeIterFlags::CACHED) {
        flags |= BtreeIterFlags::KEY_CACHED;
    }

    if !flags.intersects(BtreeIterFlags::ALL_SNAPSHOTS | BtreeIterFlags::NOT_EXTENTS) && bf.is_extents() {
        flags |= BtreeIterFlags::IS_EXTENTS;
    }

    if !flags.contains(BtreeIterFlags::SNAPSHOT_FIELD) && !bf.has_snapshot_field() {
        flags -= BtreeIterFlags::ALL_SNAPSHOTS;
    }

    // Without snapshots a snapshot field is just part of the key: advancing
    // past (inode, offset, snapshot) mustn't skip the others at (inode, offset)
    if bf.has_snapshot_field() && !bf.has_snapshots() {
        flags |= BtreeIterFlags::ALL_SNAPSHOTS;
    }

    if !flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) && bf.has_snapshots() {
        flags |= BtreeIterFlags::FILTER_SNAPSHOTS;
    }

    if trans.journal_replay_not_finished() {
        flags |= BtreeIterFlags::WITH_JOURNAL;
    }

    flags
}

impl<'t> BtreeIter<'t> {
    fn trims(&self) -> bool {
        self.iter_flags().contains(BtreeIterFlags::TRIM | BtreeIterFlags::IS_EXTENTS)
    }

    fn ip_allocated(&self) -> usize {
        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        return self.ip_allocated;
        #[cfg(not(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG)))]
        0
    }

    fn successor(&self, p: Bpos) -> Bpos {
        if self.iter_flags().contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            p.successor()
        } else {
            p.nosnap_successor().with_snapshot(self.snapshot)
        }
    }

    fn predecessor(&self, p: Bpos) -> Bpos {
        if self.iter_flags().contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            p.predecessor()
        } else {
            p.nosnap_predecessor().with_snapshot(self.snapshot)
        }
    }

    fn search_key(&self) -> Bpos {
        if self.is_extents() && !bkey_eq(self.pos, POS_MAX) {
            self.successor(self.pos)
        } else {
            self.pos
        }
    }

    pub(super) fn key_of(&self, k: Option<KeyVal>) -> Option<BkeySC<'_>> {
        k.map(|KeyVal(v)| unsafe { BkeySC::from_parts(&self.k, v) })
    }

    fn found_i(&mut self, k: &BkeyI) -> KeyVal {
        self.k = k.k;
        KeyVal(NonNull::from(&k.v).cast())
    }

    fn verify_now(&self, paths: &mut Paths<'_>) {
        let trans = self.trans;
        let flags = self.iter_flags();

        assert_eq!(flags.contains(BtreeIterFlags::CACHED), paths[self.path].cached(),
                   "iterator and its path disagree on cached");

        assert!(!flags.contains(BtreeIterFlags::IS_EXTENTS | BtreeIterFlags::ALL_SNAPSHOTS),
                "an extents iterator over all snapshots");

        assert!(flags.contains(BtreeIterFlags::SNAPSHOT_FIELD) ||
                !flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) ||
                self.btree().has_snapshot_field(),
                "all_snapshots on {}, which has no snapshot field", self.btree());

        if self.update_path != 0 {
            trans.path_verify_now(paths, self.update_path);
        }
        trans.path_verify_now(paths, self.path);
    }

    fn verify_entry_exit_now(&self) {
        let flags = self.iter_flags();

        assert!(!flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) || self.pos.snapshot() != 0,
                "filtering snapshots at {}, in snapshot 0", self.pos);

        assert!(flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) || self.pos.snapshot() == self.snapshot,
                "iterator at {}, outside its snapshot {}", self.pos, self.snapshot);

        assert!(if flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            self.pos == self.k.p
        } else if !flags.contains(BtreeIterFlags::IS_EXTENTS) {
            bkey_eq(self.pos, self.k.p)
        } else {
            !bkey_lt(self.pos, self.k.start_pos()) && !bkey_gt(self.pos, self.k.p)
        }, "iterator at {}, its key {}", self.pos, self.k);
    }

    fn verify_ret_now(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, k: Peeked) -> Result<(), BchError> {
        let trans = self.trans;

        if !self.iter_flags().contains(BtreeIterFlags::FILTER_SNAPSHOTS) {
            return Ok(());
        }

        let Ok(Some(_)) = k else {
            return Ok(());
        };
        let k = self.k;

        assert!(is_ancestor(t, self.snapshot, k.p.snapshot),
                "iter snap {} returned {}, not visible in it", self.snapshot, k);

        let mut copy = BtreeIter::init_in(trans, paths, self.btree(), self.pos,
                                          BtreeIterFlags::NOPRESERVE | BtreeIterFlags::ALL_SNAPSHOTS,
                                          crate::ret_ip!());
        let ret = copy.prev_in(t, paths).map(|prev| {
            if prev.is_none() {
                return;
            }
            let prev = copy.k;

            if bkey_eq(prev.p, k.p) && is_ancestor(t, self.snapshot, prev.p.snapshot) {
                panic!("iter snap {}\nk    {}\nprev {}\n", self.snapshot, k, prev);
            }
        });
        copy.exit_in(paths);
        ret
    }

    fn checks() -> bool {
        cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_iterators()
    }

    fn verify(&self, paths: &mut Paths<'_>) {
        if Self::checks() {
            self.verify_now(paths);
        }
    }

    fn verify_entry_exit(&self) {
        if Self::checks() {
            self.verify_entry_exit_now();
        }
    }

    fn verify_ret(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, k: Peeked) -> Result<(), BchError> {
        if Self::checks() {
            self.verify_ret_now(t, paths, k)
        } else {
            Ok(())
        }
    }

    pub(super) fn set_dontneed_in(&mut self, paths: &mut Paths<'_>) {
        let trans = self.trans;

        if self.path == 0 || trans.restarted().is_some() {
            return;
        }

        let path = &mut paths[self.path];
        path.set_preserve(false);
        if path.ref_ == 1 {
            path.set_should_be_locked(false);
        }
    }

    pub(super) fn traverse_at_pos_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Result<(), BchError> {
        self.trans.path_traverse(t, paths, self.path, self.iter_flags())
    }

    pub(super) fn traverse_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Result<(), BchError> {
        let trans = self.trans;
        let search_key = self.search_key();

        trans.verify_not_unlocked_or_in_restart();

        self.path = trans.path_set_pos(paths, self.path, search_key, self.intent(), self.ip_allocated());

        trans.path_traverse(t, paths, self.path, self.iter_flags())?;

        let level = paths[self.path].level();
        if !paths[self.path].node(level).is_null() {
            trans.path_set_should_be_locked(paths, self.path);
        }
        Ok(())
    }

    pub(super) fn peek_node_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Result<bool, BchError> {
        let trans = self.trans;

        ebug_assert!(!paths[self.path].cached());
        self.verify(paths);

        let b = self.traverse_in(t, paths).and_then(|()| {
            let path = &paths[self.path];
            let level = path.level();
            Ok(path.node(level).get()?.map(|_| {
                let n = path.locked_btree_node(level).expect("a node peeked, held by its path");
                (Bpos::from(n.key().k.p), (!n.flags.read_error(Relaxed)).then(|| n.contents().data().min_key.into()))
            }))
        });

        if let Ok(Some((max_key, min_key))) = b {
            assert!(max_key >= self.pos, "node ending at {}, before the iterator's position {}", max_key, self.pos);

            let min_key = min_key.unwrap_or(self.pos);
            self.k = Bkey::new();
            self.k.p = min_key.into();
            self.pos = min_key;

            self.path = trans.path_set_pos(paths, self.path, max_key, self.intent(), self.ip_allocated());
            trans.path_set_should_be_locked(paths, self.path);
        }

        self.verify_entry_exit();
        self.verify(paths);
        b.map(|b| b.is_some())
    }

    #[inline(never)]
    fn peek_node_held<'a>(&mut self, t: &TransAttempt<'_>, mut paths: Paths<'a>)
        -> Result<Option<IterNode<'a>>, BchError>
    {
        if !self.peek_node_in(t, &mut paths)? {
            return Ok(None);
        }
        let level = paths[self.path].level().expect("a node peeked, its path at it");
        Ok(Some(IterNode { paths, path: self.path, level }))
    }

    pub(super) fn advance_in(&mut self, paths: &mut Paths<'_>) -> bool {
        let mut pos = Bpos::from(self.k.p);
        let ret = !if self.iter_flags().contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            pos == SPOS_MAX
        } else {
            bkey_eq(pos, SPOS_MAX)
        };

        if ret && !self.is_extents() {
            pos = self.successor(pos);
        }
        self.set_pos_in(paths, pos);
        ret
    }

    pub(super) fn rewind_in(&mut self, paths: &mut Paths<'_>) -> bool {
        let mut pos = if self.is_extents() { self.k.start_pos() } else { self.k.p.into() };
        let ret = !if self.iter_flags().contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            pos == POS_MIN
        } else {
            bkey_eq(pos, POS_MIN)
        };

        if ret && !self.is_extents() {
            pos = self.predecessor(pos);
        }
        self.set_pos_in(paths, pos);
        ret
    }

    #[inline(never)]
    fn trans_peek_prev_updates(&mut self, paths: &Paths<'_>, search_key: Bpos, k: &mut Option<KeyVal>) {
        let path = &paths[self.path];
        let b = path.locked_btree_node(path.level()).expect("a path peeked is locked");
        let end = b.contents().data().min_key;
        let btree = self.btree();

        for (i, u) in paths.update_keys() {

            if !i.bits.key_cache_already_flushed() && i.bits.btree_id() == btree &&
               u.k.p <= search_key && u.k.p >= if k.is_some() { self.k.p } else { end } {
                *k = Some(self.found_i(u));
            }
        }
    }

    #[inline(never)]
    fn trans_peek_updates(&mut self, paths: &Paths<'_>, search_key: Bpos, k: &mut Option<KeyVal>) {
        let path = &paths[self.path];
        let b = path.locked_btree_node(path.level()).expect("a path peeked is locked");
        let end = b.key().k.p;
        let btree = self.btree();
        let level = u32::from(self.min_depth);

        for (i, u) in paths.update_keys() {

            if !i.bits.key_cache_already_flushed() && i.bits.btree_id() == btree &&
               u32::from(i.bits.level()) == level &&
               u.k.p >= search_key && u.k.p <= if k.is_some() { self.k.p } else { end } {
                *k = Some(self.found_i(u));
            }
        }
    }

    #[inline(never)]
    fn trans_peek_slot_updates(&mut self, paths: &Paths<'_>, k: &mut Option<KeyVal>) {
        let btree = self.btree();
        let level = u32::from(self.min_depth);

        for (i, u) in paths.update_keys() {

            if !i.bits.key_cache_already_flushed() && i.bits.btree_id() == btree &&
               u32::from(i.bits.level()) == level &&
               u.k.p == self.pos {
                *k = Some(self.found_i(u));
            }
        }
    }

    fn journal_peek<'k>(&mut self, t: &'k TransAttempt<'_>, paths: &Paths<'_>, search_pos: Bpos, end_pos: Bpos)
        -> Option<&'k BkeyI>
    {
        // WITH_JOURNAL is the iterator's from its init, and begin() drops the
        // transaction's ref on the journal keys once replay's done, without
        // clearing it on iterators it can't see: the ref says the keys are there
        let jk = t.journal_keys()?;
        let level = u32::from(level_into_bits(paths[self.path].level()));

        journal_overlay::peek_max(jk, Blbpos { btree: self.btree(), level, pos: search_pos }, end_pos,
                                  &mut self.journal_idx)
    }

    #[inline(never)]
    fn trans_peek_slot_journal(&mut self, t: &TransAttempt<'_>, paths: &Paths<'_>) -> Option<KeyVal> {
        let pos = paths[self.path].pos;

        self.journal_peek(t, paths, pos, pos).map(|k| self.found_i(k))
    }

    #[inline(never)]
    fn trans_peek_journal(&mut self, t: &TransAttempt<'_>, paths: &Paths<'_>, search_key: Bpos,
                          k: &mut Option<KeyVal>) {
        let end = Bpos::from(if k.is_some() {
            self.k.p
        } else {
            let path = &paths[self.path];
            path.locked_btree_node(path.level()).expect("a path peeked is locked").key().k.p
        });
        if let Some(next_journal) = self.journal_peek(t, paths, search_key, end) {
            *k = Some(self.found_i(next_journal));
        }
    }

    fn journal_peek_prev<'k>(&mut self, t: &'k TransAttempt<'_>, paths: &Paths<'_>, search_key: Bpos,
                             end_pos: Bpos) -> Option<&'k BkeyI>
    {
        let jk = t.journal_keys()?;
        let level = u32::from(level_into_bits(paths[self.path].level()));

        journal_overlay::peek_prev_min(jk, Blbpos { btree: self.btree(), level, pos: search_key }, end_pos,
                                       &mut self.journal_idx)
    }

    #[inline(never)]
    fn trans_peek_prev_journal(&mut self, t: &TransAttempt<'_>, paths: &Paths<'_>, search_key: Bpos,
                               k: &mut Option<KeyVal>) {
        let end = Bpos::from(if k.is_some() {
            self.k.p
        } else {
            let path = &paths[self.path];
            path.locked_btree_node(path.level()).expect("a path peeked is locked")
                .contents().data().min_key
        });
        if let Some(next_journal) = self.journal_peek_prev(t, paths, search_key, end) {
            *k = Some(self.found_i(next_journal));
        }
    }

    #[inline(never)]
    fn trans_peek_key_cache(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, k: &mut Option<KeyVal>)
        -> Result<(), BchError>
    {
        if k.is_none() || self.k.key_type().is_deleted() {
            return Ok(());
        }
        let kp = Bpos::from(self.k.p);

        let trans = self.trans;
        let flags = self.iter_flags();

        trans.verify_not_unlocked_or_in_restart();

        if flags.contains(BtreeIterFlags::KEY_CACHE_FILL) && self.pos == kp {
            return Ok(());
        }

        if trans.btree_key_cache_find(self.btree(), kp).is_none() {
            return Ok(());
        }

        if self.key_cache_path.get() == 0 {
            self.key_cache_path.set(trans.path_get(paths, self.btree(), kp, self.intent().into(), Some(Level::LEAF),
                                                   flags | BtreeIterFlags::CACHED | BtreeIterFlags::CACHED_NOFILL,
                                                   crate::ret_ip!()));
        }

        self.key_cache_path.set(trans.path_set_pos(paths, self.key_cache_path.get(), kp, self.intent(),
                                                   self.ip_allocated()));

        let ret = trans.path_traverse(t, paths, self.key_cache_path.get(), flags | BtreeIterFlags::CACHED)
            .and_then(|()| trans.path_relock(paths, self.path));
        if let Err(e) = ret {
            self.set_pos_in(paths, self.pos);
            return Err(e);
        }

        let mut u = Bkey::new();
        let Some(k2) = paths[self.key_cache_path.get()].peek_slot(&mut u) else {
            return Ok(());
        };

        if flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) && kp != u.p {
            return Ok(());
        }

        self.k = u;
        *k = Some(k2);
        trans.path_set_should_be_locked(paths, self.key_cache_path.get());
        Ok(())
    }

    fn __peek(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, search_key: &mut Bpos, end: Bpos) -> Peeked {
        let trans = self.trans;
        let flags = self.iter_flags();

        ebug_assert!(!paths[self.path].cached());
        self.verify(paths);

        // an extent starting before @end can end anywhere in @end's inode
        let last_leaf = if flags.contains(BtreeIterFlags::IS_EXTENTS) {
            Bpos::new(end.inode, u64::MAX, 0)
        } else {
            end
        };

        let k = loop {
            self.path = trans.path_set_pos(paths, self.path, *search_key, self.intent(), self.ip_allocated());

            if let Err(e) = trans.path_traverse(t, paths, self.path, flags) {
                // k made consistent with pos again
                self.set_pos_in(paths, self.pos);
                break Err(e);
            }

            let level = paths[self.path].level();
            if paths[self.path].node(level).is_null() {
                self.set_pos_in(paths, SPOS_MAX);
                break Ok(None);
            }

            trans.path_set_should_be_locked(paths, self.path);

            let mut k = paths[self.path].level_peek_all(&mut self.k);

            if flags.contains(BtreeIterFlags::KEY_CACHED) {
                if let Err(e) = self.trans_peek_key_cache(t, paths, &mut k) {
                    break Err(e);
                }
            }

            if flags.contains(BtreeIterFlags::WITH_JOURNAL) {
                self.trans_peek_journal(t, paths, *search_key, &mut k);
            }

            if trans.nr_updates.get() != 0 && !flags.contains(BtreeIterFlags::COMMITTED) {
                self.trans_peek_updates(paths, *search_key, &mut k);
            }

            if k.is_some() {
                if !self.k.key_type().is_deleted() {
                    break Ok(k);
                }

                // A whiteout past the search key: search from it, not past it -
                // a btree whiteout can have a real key at the same position, as
                // deleted keys sort first
                let p = Bpos::from(self.k.p);
                *search_key = if *search_key != p { p } else { p.successor() };
            } else {
                let path = &paths[self.path];
                let node_max = Bpos::from(path.locked_btree_node(level).expect("a path peeked is locked").key().k.p);

                if bkey_le(node_max, last_leaf) && node_max < SPOS_MAX {
                    *search_key = node_max.successor();
                } else {
                    self.set_pos_in(paths, SPOS_MAX);
                    break Ok(None);
                }
            }
        };

        self.verify(paths);

        let fs = trans.fs();
        fs.event_trace(events::__btree_iter_peek, |out| peek_trace(out, fs, k.map(|k| self.key_of(k))));

        k
    }

    #[inline(never)]
    fn filter_snapshots(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, search_key: &mut Bpos, end: Bpos)
        -> Result<FilterSnapshots, BchError>
    {
        let trans = self.trans;
        let flags = self.iter_flags();
        let kk = self.k;

        // @end before filtering: past @end's inode the keys may be another
        // snapshot tree's, all to be filtered out. Only the inode, for extents:
        // start positions aren't monotonic until they're filtered
        if if !flags.contains(BtreeIterFlags::IS_EXTENTS) {
            bkey_gt(kk.p, end)
        } else {
            kk.p.inode > end.inode
        } {
            return Ok(FilterSnapshots::End);
        }

        // Before the update path is set up, and cheaper than is_ancestor()
        // skipping them one by one
        if kk.p.snapshot < self.snapshot {
            *search_key = Bpos::from(kk.p).with_snapshot(self.snapshot);
            return Ok(FilterSnapshots::Continue);
        }

        if self.update_path != 0 && !bkey_eq(paths[self.update_path].pos, kk.p) {
            trans.path_put(paths, self.update_path, self.intent());
            self.update_path = 0;
        }

        if flags.contains(BtreeIterFlags::INTENT) &&
           !flags.contains(BtreeIterFlags::IS_EXTENTS) &&
           self.update_path == 0 {
            // The update position for our snapshot is here: the key returned may
            // be an ancestor's, found after keys in unrelated branches
            paths.get_ll(self.path, self.intent());
            self.update_path = self.path;

            let with_snapshot = Bpos::from(kk.p).with_snapshot(self.snapshot);
            self.update_path = trans.path_set_pos(paths, self.update_path, with_snapshot, self.intent(),
                                                  crate::ret_ip!());
            trans.path_traverse(t, paths, self.update_path, flags)?;
        }

        // No leaf has a key at POS_MAX: the successors below can't overflow
        if !is_ancestor(t, self.snapshot, kk.p.snapshot) {
            *search_key = Bpos::from(kk.p).successor();
            return Ok(FilterSnapshots::Continue);
        }

        if !flags.contains(BtreeIterFlags::NOFILTER_WHITEOUTS) && kk.key_type().is_extent_whiteout() {
            // No extent overlaps an extent_whiteout, so start positions are
            // monotonic with them included: @end can end the search, rather
            // than scanning on through every whiteout
            if kk.key_type() == BkeyType::extent_whiteout && bkey_ge(kk.p, end) {
                return Ok(FilterSnapshots::End);
            }

            // pos moves on past whiteouts as they're skipped, so a restart
            // doesn't scan them again - for extents only past extent_whiteouts,
            // as their callers take pos as where what's left to do starts
            if !flags.contains(BtreeIterFlags::IS_EXTENTS) || kk.key_type() == BkeyType::extent_whiteout {
                self.pos = Bpos::from(kk.p).with_snapshot(self.snapshot);
            }

            *search_key = self.successor(kk.p.into());
            return Ok(FilterSnapshots::Continue);
        }

        Ok(FilterSnapshots::Ok)
    }

    #[inline(always)]
    fn trim(&mut self, t: &TransAttempt<'_>, v: KeyVal, start: Bpos, end: Bpos) -> Result<KeyVal, BchError> {
        let u = &mut self.k;

        if bkey_le(start, u.start_pos()) && bkey_le(u.p, end) {
            return Ok(v);
        }

        if u.val_bytes() == 0 {
            if bkey_lt(u.start_pos(), start) {
                u.size = (u.p.offset - start.offset) as u32;
            }
            if bkey_gt(u.p, end) {
                u.resize((end.offset - u.start_pos().offset) as u32);
            }
            return Ok(v);
        }

        self.trim_copy(t, v, start, end)
    }

    #[inline(never)]
    fn trim_copy(&mut self, t: &TransAttempt<'_>, v: KeyVal, start: Bpos, end: Bpos) -> Result<KeyVal, BchError> {
        let mut k = t.bkey_reassemble(self.key_of(Some(v)).expect("a key, peeked"))?;
        cut_front_s(t.fs(), start, k.reborrow());
        cut_back_s(end, k.reborrow());
        Ok(self.found_i(k.as_mut()))
    }

    #[inline(always)]
    fn maybe_trim(&mut self, t: &TransAttempt<'_>, k: Peeked, start: Bpos, end: Bpos) -> Peeked {
        if self.trims() { self.trimmed(t, k, start, end) } else { k }
    }

    #[inline(always)]
    fn trimmed(&mut self, t: &TransAttempt<'_>, k: Peeked, start: Bpos, end: Bpos) -> Peeked {
        let Ok(Some(v)) = k else {
            return k;
        };

        let v = self.trim(t, v, start, end)?;
        ebug_assert!(self.k.size != 0 && !bkey_lt(self.k.start_pos(), start) && !bkey_gt(self.k.p, end),
                     "trimmed to {}, outside the window {}-{}", self.k, start, end);
        Ok(Some(v))
    }

    fn peek_max_search(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let trans = self.trans;
        let flags = self.iter_flags();
        let mut search_key = self.search_key();

        if self.update_path != 0 {
            trans.path_put(paths, self.update_path, self.intent());
            self.update_path = 0;
        }

        let v = loop {
            let Some(v) = self.__peek(t, paths, &mut search_key, end)? else {
                return Ok(None);
            };

            if flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) &&
               (self.k.p.snapshot != self.snapshot || self.k.key_type().is_extent_whiteout() ||
                self.update_path != 0) {
                match self.filter_snapshots(t, paths, &mut search_key, end)? {
                    FilterSnapshots::Ok       => {}
                    FilterSnapshots::Continue => continue,
                    FilterSnapshots::End      => return Ok(None),
                }
            }

            break v;
        };

        let kk = self.k;

        // pos only increases, and is the key returned's - but an extent can
        // straddle it
        if !flags.contains(BtreeIterFlags::IS_EXTENTS) {
            self.pos = kk.p.into();
        } else if !bkey_gt(self.pos, kk.start_pos()) {
            self.pos = kk.start_pos();
        }

        if !flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            self.pos = self.pos.with_snapshot(self.snapshot);
        }

        if if flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
            self.pos > end
        } else if flags.contains(BtreeIterFlags::IS_EXTENTS) {
            bkey_ge(self.pos, end)
        } else {
            bkey_gt(self.pos, end)
        } {
            return Ok(None);
        }

        self.path = trans.path_set_pos(paths, self.path, kk.p.into(), self.intent(), self.ip_allocated());

        trans.path_set_should_be_locked(paths, self.path);
        Ok(Some(v))
    }

    pub(super) fn peek_max_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let trans = self.trans;
        let flags = self.iter_flags();

        trans.verify_not_unlocked_or_in_restart();
        self.verify_entry_exit();
        ebug_assert!(!flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) ||
                     flags.contains(BtreeIterFlags::NOFILTER_WHITEOUTS) ||
                     !bkey_eq(end, POS_MAX),
                     "filtering whiteouts to POS_MAX: the filter peeks past @end");

        let mut k = trans.maybe_inject_restart(crate::ret_ip!())
            .and_then(|()| self.peek_max_search(t, paths, end));
        if let Ok(None) = k {
            self.set_pos_in(paths, end);
        }

        if self.update_path != 0 {
            match trans.path_relock(paths, self.update_path) {
                Err(e) => k = Err(e),
                Ok(()) => trans.path_set_should_be_locked(paths, self.update_path),
            }
        }

        if let Err(e) = self.verify_ret(t, paths, k) {
            self.set_pos_in(paths, self.pos);
            k = Err(e);
        }

        self.verify_entry_exit();

        let k = self.maybe_trim(t, k, self.pos, end);

        let fs = trans.fs();
        fs.event_trace(events::btree_iter_peek_max, |out| peek_trace(out, fs, k.map(|k| self.key_of(k))));

        k
    }

    fn __peek_prev(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, mut search_key: Bpos) -> Peeked {
        let trans = self.trans;
        let flags = self.iter_flags();

        self.verify(paths);

        let k = loop {
            self.path = trans.path_set_pos(paths, self.path, search_key, self.intent(), self.ip_allocated());

            if let Err(e) = trans.path_traverse(t, paths, self.path, flags) {
                self.set_pos_in(paths, self.pos);
                break Err(e);
            }

            let level = paths[self.path].level();
            if paths[self.path].node(level).is_null() {
                self.set_pos_in(paths, SPOS_MAX);
                break Ok(None);
            }
            self.path = trans.path_make_mut(paths, self.path, self.intent(), self.ip_allocated());

            trans.path_set_should_be_locked(paths, self.path);

            let mut k = paths[self.path].level_peek_all(&mut self.k);

            if k.is_none() || self.k.p > search_key {
                k = trans.path_level_prev(paths, self.path, &mut self.k);

                ebug_assert!(k.is_none() || self.k.p <= search_key,
                             "stepped back to {}, past the search key {}", self.k.p, search_key);
            }

            if flags.contains(BtreeIterFlags::KEY_CACHED) {
                if let Err(e) = self.trans_peek_key_cache(t, paths, &mut k) {
                    break Err(e);
                }
            }

            if flags.contains(BtreeIterFlags::WITH_JOURNAL) {
                self.trans_peek_prev_journal(t, paths, search_key, &mut k);
            }

            if trans.nr_updates.get() != 0 && !flags.contains(BtreeIterFlags::COMMITTED) {
                self.trans_peek_prev_updates(paths, search_key, &mut k);
            }

            if k.is_some() && !self.k.key_type().is_deleted() {
                break Ok(k);
            } else if k.is_some() {
                search_key = Bpos::from(self.k.p).predecessor();
            } else {
                let path = &paths[self.path];
                let min_key = Bpos::from(path.locked_btree_node(level).expect("a path peeked is locked")
                    .contents().data().min_key);

                if min_key != POS_MIN {
                    search_key = min_key.predecessor();
                } else {
                    self.set_pos_in(paths, POS_MIN);
                    break Ok(None);
                }
            }
        };

        // XXX: peek_max ends with path_set_pos() to the key, which walks up to
        // a node covering it; this moves the path's pos (path_level_prev())
        // without that, so above the leaf the path can be at nodes that don't
        // cover its pos. verify() catches it only when it runs; otherwise a
        // later split hits trans_node_verify_not_in_iters() (seen:
        // copygc_torture_no_checksum, inject_transaction_restarts=1). The fix
        // is likely peek_max's set_pos, once what pos means backwards is settled.
        self.verify(paths);
        k
    }

    fn peek_visible_at(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, pos: Bpos) -> Peeked {
        // Not as extents, so it's the slot exactly at @pos: an extents
        // peek_slot() scans on to the next visible extent, and the backwards
        // search calls this at each position of a run of whiteouts
        let mut iter2 = self.copy_in(paths);
        iter2.clear_flags(BtreeIterFlags::IS_EXTENTS | BtreeIterFlags::NOFILTER_WHITEOUTS);

        iter2.set_pos_in(paths, pos.with_snapshot(self.snapshot));

        let k = match iter2.peek_slot_in(t, paths) {
            Ok(Some(_)) if iter2.k.key_type().is_deleted() => Ok(None),
            Ok(Some(v)) => {
                core::mem::swap(&mut self.path, &mut iter2.path);
                self.key_cache_path.swap(&iter2.key_cache_path);
                self.k = iter2.k;
                Ok(Some(v))
            }
            k => k,
        };
        iter2.exit_in(paths);
        k
    }

    fn peek_prev_min_search(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let flags = self.iter_flags();
        let mut search_key = self.pos;

        // From every snapshot's key at pos: an ancestor's sorts after ours, so
        // searching back from pos would skip it - for extents, the one ending
        // here
        if flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) {
            search_key = search_key.with_snapshot(u32::MAX);
        }

        let v = loop {
            let Some(mut v) = self.__peek_prev(t, paths, search_key)? else {
                return Ok(None);
            };

            if flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) {
                let pos = Bpos::from(self.k.p);

                // @end before filtering, as peek_max checks it
                if bkey_lt(pos, end) {
                    return Ok(None);
                }

                if !is_ancestor(t, self.snapshot, pos.snapshot()) {
                    search_key = pos.predecessor();
                    continue;
                }

                v = match self.peek_visible_at(t, paths, pos) {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        if !bkey_gt(pos, end) {
                            return Ok(None);
                        }

                        search_key = self.predecessor(pos).with_snapshot(u32::MAX);
                        continue;
                    }
                    Err(e) => {
                        // k is still the version __peek_prev() found
                        self.set_pos_in(paths, self.pos);
                        return Err(e);
                    }
                };
            }

            let kk = self.k;

            ebug_assert!(if flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
                kk.p <= self.pos
            } else if flags.contains(BtreeIterFlags::IS_EXTENTS) {
                bkey_lt(kk.start_pos(), self.pos)
            } else {
                bkey_le(kk.p, self.pos)
            }, "peeking back from {}, found {}", self.pos, kk);

            if if flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
                kk.p < end
            } else if flags.contains(BtreeIterFlags::IS_EXTENTS) {
                bkey_le(kk.p, end)
            } else {
                bkey_lt(kk.p, end)
            } {
                return Ok(None);
            }

            break v;
        };

        self.pos = core::cmp::min(self.pos, self.k.p.into());

        if flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) {
            self.pos = self.pos.with_snapshot(self.snapshot);
        }

        self.maybe_trim(t, Ok(Some(v)), end, self.pos)
    }

    pub(super) fn peek_prev_min_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let flags = self.iter_flags();

        if self.trims() && bkey_le(self.pos, end) {
            self.set_pos_in(paths, end);
            return Ok(None);
        }

        if flags.intersects(BtreeIterFlags::IS_EXTENTS | BtreeIterFlags::FILTER_SNAPSHOTS) &&
           !bkey_eq(self.pos, POS_MAX) &&
           !(flags.contains(BtreeIterFlags::IS_EXTENTS) && self.pos.offset == u64::MAX) {
            // Extents' start positions aren't monotonic until they're
            // filtered: the extent at pos, if one is visible, is found
            // forwards, by peek_slot - untrimmed, which would cut it to the
            // wrong side of pos
            self.clear_flags(BtreeIterFlags::TRIM);
            let k = if flags.contains(BtreeIterFlags::CACHED) {
                self.peek_slot_cached(t, paths)
            } else if flags.contains(BtreeIterFlags::IS_EXTENTS) {
                self.peek_slot_extents(t, paths, SPOS_MAX)
            } else {
                self.peek_slot_filtered(t, paths)
            };
            self.flags = flags;
            let k = k?;

            if k.is_some() && !self.k.key_type().is_deleted() &&
               (!flags.contains(BtreeIterFlags::IS_EXTENTS) || bkey_lt(self.k.start_pos(), self.pos)) {
                return self.maybe_trim(t, Ok(k), end, self.pos);
            }
        }

        let trans = self.trans;

        trans.verify_not_unlocked_or_in_restart();
        self.verify_entry_exit();
        ebug_assert!(!flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) || self.pos.inode == end.inode,
                     "filtered iteration back from {} to {}: one inode only", self.pos, end);

        let k = trans.maybe_inject_restart(crate::ret_ip!())
            .and_then(|()| self.peek_prev_min_search(t, paths, end));
        if let Ok(None) = k {
            self.set_pos_in(paths, end);
        }

        self.verify_entry_exit();
        self.verify(paths);

        let fs = trans.fs();
        fs.event_trace(events::btree_iter_peek_prev_min, |out| peek_trace(out, fs, k.map(|k| self.key_of(k))));

        k
    }

    pub(super) fn prev_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        if !self.rewind_in(paths) {
            return Ok(None);
        }

        self.peek_prev_min_in(t, paths, POS_MIN)
    }

    // not inlined: the copy would be in every slot peek's frame, the key cache fill's too
    #[inline(never)]
    fn peek_slot_past_whiteouts(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, search_end: Bpos) -> Peeked {
        let mut iter2 = self.copy_in(paths);
        iter2.set_flags(BtreeIterFlags::NOFILTER_WHITEOUTS);
        // untrimmed: the value returned is iter2's, under our copy of iter2's k
        iter2.clear_flags(BtreeIterFlags::TRIM);

        let k = loop {
            let k = iter2.peek_max_in(t, paths, search_end);
            if iter2.is_extents() && matches!(k, Ok(Some(_))) &&
               iter2.k.key_type() == BkeyType::whiteout {
                iter2.set_pos_in(paths, iter2.k.p.into());
                continue;
            }

            break k;
        };

        if let Ok(Some(_)) = k {
            self.key_cache_path.swap(&iter2.key_cache_path);
            self.k = iter2.k;
        }
        iter2.exit_in(paths);
        k
    }

    #[inline(always)]
    fn slot_entry(&self, paths: &mut Paths<'_>) {
        self.trans.verify_not_unlocked_or_in_restart();
        self.verify(paths);
        self.verify_entry_exit();
    }

    // false: no node at the path's level
    #[inline(always)]
    fn slot_traverse(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, search_key: Bpos)
        -> Result<bool, BchError>
    {
        let trans = self.trans;

        trans.maybe_inject_restart(crate::ret_ip!())?;

        self.path = trans.path_set_pos(paths, self.path, search_key, self.intent(), self.ip_allocated());
        trans.path_traverse(t, paths, self.path, self.iter_flags())?;

        let level = paths[self.path].level();
        if paths[self.path].node(level).is_null() {
            return Ok(false);
        }

        trans.path_set_should_be_locked(paths, self.path);
        Ok(true)
    }

    #[inline(always)]
    fn slot_done(&self, k: Peeked) -> Peeked {
        let fs = self.trans.fs();
        fs.event_trace(events::btree_iter_peek_slot, |out| peek_trace(out, fs, k.map(|k| self.key_of(k))));
        k
    }

    #[inline(always)]
    fn slot_verified(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, mut k: Peeked) -> Peeked {
        self.verify_entry_exit();
        self.verify(paths);
        if let Err(e) = self.verify_ret(t, paths, k) {
            k = Err(e);
        }
        self.slot_done(k)
    }

    #[inline(always)]
    fn slot_overlaid(&mut self, t: &TransAttempt<'_>, paths: &Paths<'_>, mut v: Option<KeyVal>) -> Option<KeyVal> {
        let flags = self.iter_flags();

        if flags.contains(BtreeIterFlags::WITH_JOURNAL) {
            if let Some(j) = self.trans_peek_slot_journal(t, paths) {
                v = Some(j);
            }
        }

        if self.trans.nr_updates.get() != 0 && !flags.contains(BtreeIterFlags::COMMITTED) {
            self.trans_peek_slot_updates(paths, &mut v);
        }
        v
    }

    #[inline(always)]
    fn whiteout_as_hole(&mut self, v: Option<KeyVal>, filtering: bool) {
        if v.is_some() &&
           filtering &&
           self.k.key_type().is_extent_whiteout() &&
           !self.iter_flags().contains(BtreeIterFlags::NOFILTER_WHITEOUTS) {
            self.k.set_key_type(BkeyType::deleted);
        }
    }

    #[inline(never)]
    fn peek_slot_cached(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        ebug_assert!(!self.iter_flags().contains(BtreeIterFlags::KEY_CACHED));
        self.slot_entry(paths);

        let k = match self.slot_traverse(t, paths, self.pos) {
            Ok(false) => return self.slot_done(Ok(None)),
            r => r.map(|_| {
                let v = paths[self.path].peek_slot(&mut self.k);
                let v = self.slot_overlaid(t, paths, v);
                self.whiteout_as_hole(v, self.iter_flags().contains(BtreeIterFlags::FILTER_SNAPSHOTS));
                v
            }),
        };
        self.slot_verified(t, paths, k)
    }

    #[inline(never)]
    fn peek_slot_keys(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        let key_cached = self.iter_flags().contains(BtreeIterFlags::KEY_CACHED);
        ebug_assert!(paths[self.path].level() == Some(Level::LEAF) || !key_cached,
                     "a key cache iterator above the leaves");
        self.slot_entry(paths);

        let k = match self.slot_traverse(t, paths, self.pos) {
            Ok(false) => return self.slot_done(Ok(None)),
            r => r.and_then(|_| {
                let mut v = paths[self.path].peek_slot(&mut self.k);

                // The key cache before the transaction's updates sets up
                // key_cache_path even with an update queued here: without it a
                // second update to the same cached key skips the cache, and
                // livelocks against the dirty entry in trans_update_get_key_cache()
                if key_cached {
                    self.trans_peek_key_cache(t, paths, &mut v)?;
                }

                Ok(self.slot_overlaid(t, paths, v))
            }),
        };
        self.slot_verified(t, paths, k)
    }

    #[inline(always)]
    fn peek_slot_in_leaf(&mut self, paths: &Paths<'_>, search_end: Bpos, filtering: bool) -> Option<KeyVal> {
        let flags = self.iter_flags();

        if flags.intersects(BtreeIterFlags::WITH_JOURNAL | BtreeIterFlags::KEY_CACHED) ||
           (self.trans.nr_updates.get() != 0 && !flags.contains(BtreeIterFlags::COMMITTED)) {
            return None;
        }

        let v = paths[self.path].level_peek_all(&mut self.k);
        let k = &self.k;

        if v.is_some() &&
           (!filtering || k.p.snapshot == self.snapshot) &&
           !k.key_type().is_extent_whiteout() &&
           bkey_le(k.p, search_end) {
            return v;
        }

        // a miss leaves k as a hole at pos, consistent with it
        self.k = Bkey { p: self.pos.into(), ..Bkey::new() };
        None
    }

    #[inline(never)]
    fn peek_slot_filtered(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        self.slot_entry(paths);

        let k = match self.slot_traverse(t, paths, self.pos) {
            Ok(false) => return self.slot_done(Ok(None)),
            r => r.and_then(|_| {
                ebug_assert!(paths[self.path].level() == Some(Level::LEAF));

                let v = match self.peek_slot_in_leaf(paths, self.pos, true) {
                    Some(v) => Some(v),
                    None    => {
                        let v = self.peek_slot_past_whiteouts(t, paths, self.pos)?;
                        self.whiteout_as_hole(v, true);
                        v
                    }
                };

                let next = if v.is_some() { self.k.start_pos() } else { POS_MAX };
                if !bkey_lt(self.pos, next) {
                    return Ok(v);
                }

                self.k = Bkey::new();
                self.k.p = self.pos.into();
                Ok(Some(KeyVal::HOLE))
            }),
        };
        self.slot_verified(t, paths, k)
    }

    #[inline(never)]
    fn peek_slot_extents(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let filtering = self.iter_flags().contains(BtreeIterFlags::FILTER_SNAPSHOTS);
        self.slot_entry(paths);

        // extents can't span inode numbers
        if self.pos.offset == u64::MAX {
            if self.pos.inode == u64::MAX {
                return self.slot_done(Ok(None));
            }

            self.set_pos_in(paths, self.pos.nosnap_successor());
        }

        let mut search_key = self.pos;
        search_key.offset += 1;

        let k = match self.slot_traverse(t, paths, search_key) {
            Ok(false) => return self.slot_done(Ok(None)),
            r => r.and_then(|_| {
                // To the inode's end, not @end: an extent starting before @end
                // can end past the leaf a peek to @end stops in
                let mut search_end = self.pos;
                search_end.offset = u64::MAX;

                ebug_assert!(paths[self.path].level() == Some(Level::LEAF));

                let v = match self.peek_slot_in_leaf(paths, search_end, filtering) {
                    Some(v) => Some(v),
                    None    => {
                        let v = self.peek_slot_past_whiteouts(t, paths, search_end)?;
                        self.whiteout_as_hole(v, filtering);
                        v
                    }
                };

                let mut next = if v.is_some() { self.k.start_pos() } else { end };
                if bkey_lt(end, next) {
                    next = end;
                }
                if !bkey_lt(self.pos, next) {
                    return Ok(v);
                }

                let to = if next.inode == self.pos.inode { next.offset } else { u64::MAX };
                self.k = Bkey::new();
                self.k.p = self.pos.into();
                self.k.resize((to - self.pos.offset).min(u64::from(max_of(&self.k.size))) as u32);
                ebug_assert!(self.k.size != 0);
                Ok(Some(KeyVal::HOLE))
            }),
        };
        let k = self.slot_verified(t, paths, k);
        if self.iter_flags().contains(BtreeIterFlags::TRIM) { self.trimmed(t, k, self.pos, end) } else { k }
    }

    #[inline(always)]
    fn peek_slot_to(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        let flags = self.iter_flags();

        if flags.contains(BtreeIterFlags::CACHED) {
            self.peek_slot_cached(t, paths)
        } else if flags.contains(BtreeIterFlags::IS_EXTENTS) {
            self.peek_slot_extents(t, paths, end)
        } else if flags.contains(BtreeIterFlags::FILTER_SNAPSHOTS) {
            self.peek_slot_filtered(t, paths)
        } else {
            self.peek_slot_keys(t, paths)
        }
    }

    pub(super) fn peek_slot_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        self.peek_slot_to(t, paths, SPOS_MAX)
    }

    pub(super) fn peek_slot_max_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, end: Bpos) -> Peeked {
        ebug_assert!(!self.is_extents() || bkey_lt(self.pos, end),
                     "an extents slot at {}, not before its end {}", self.pos, end);

        self.peek_slot_to(t, paths, end)
    }

    pub(super) fn prev_slot_in(&mut self, t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Peeked {
        assert!(!self.is_extents(), "reverse slots on an extents iterator");

        if !self.rewind_in(paths) {
            return Ok(None);
        }

        self.peek_slot_in(t, paths)
    }

    pub(super) fn peek_root_in(&mut self, t: &'t TransAttempt<'_>, paths: &mut Paths<'_>, btree: Btree,
                               level: u32) -> Result<bool, BchError> {
        let trans = t.trans();
        let fs = trans.fs();

        while fs.btree.cache.roots.node(btree.0).is_some_and(|root| level == u32::from(root.c.level.get()) + 1) {
            self.exit_in(paths);
            *self = BtreeIter::node_iter_init_in(trans, paths, btree, POS_MIN, 0, level - 1,
                                                 BtreeIterFlags::NOT_EXTENTS | BtreeIterFlags::ALL_SNAPSHOTS,
                                                 crate::ret_ip!());
            assert!(self.peek_node_in(t, paths)?, "a root's level has a node");
            let path = &paths[self.path];
            let b = path.locked_btree_node(path.level()).expect("a node peeked, held by its path");

            if fs.btree.cache.roots.node(btree.0).is_none_or(|r| !ptr::eq(r, b.node())) {
                continue;
            }

            if b.is_fake() {
                break;
            }

            return Ok(true);
        }

        Ok(false)
    }

    fn holds_paths(&self) -> bool {
        self.path != 0 || self.update_path != 0 || self.key_cache_path.get() != 0
    }

    pub(super) fn exit_in(&mut self, paths: &mut Paths<'_>) {
        if self.holds_paths() {
            let trans = self.trans;
            let intent = self.intent();

            if self.update_path != 0 {
                trans.path_put(paths, self.update_path, intent);
            }
            if self.path != 0 {
                trans.path_put(paths, self.path, intent);
            }
            if self.key_cache_path.get() != 0 {
                trans.path_put(paths, self.key_cache_path.get(), intent);
            }
        }
        self.path = 0;
        self.update_path = 0;
        self.key_cache_path.set(0);
    }

    #[allow(clippy::too_many_arguments)]
    fn init_common(trans: &'t BtreeTrans<'t>, paths: &mut Paths<'_>, btree: Btree, pos: Bpos,
                   locks_want: u32, depth: u32, flags: BtreeIterFlags, ip: usize) -> Self {
        let mut iter = BtreeIter::uninit(trans);

        iter.set_btree(btree);
        iter.flags = flags;
        iter.snapshot = pos.snapshot();
        iter.pos = pos;
        iter.k = Bkey { p: pos.into(), ..Bkey::new() };
        #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
        {
            iter.ip_allocated = ip;
        }
        let level = u8::try_from(depth).ok().and_then(Level::new);
        iter.path = trans.path_get(paths, btree, pos, locks_want, level, flags, ip);
        iter
    }

    pub(super) fn init_in(trans: &'t BtreeTrans<'t>, paths: &mut Paths<'_>, btree: Btree, pos: Bpos,
                          flags: BtreeIterFlags, ip: usize) -> Self {
        Self::init_common(trans, paths, btree, pos, 0, 0, btree_iter_flags(trans, btree, 0, flags), ip)
    }

    #[allow(clippy::too_many_arguments)]
    fn init_ll_in(trans: &'t BtreeTrans<'t>, paths: &mut Paths<'_>, btree: Btree, pos: Bpos,
                  locks_want: u32, depth: u32, flags: BtreeIterFlags, ip: usize) -> Self {
        let mut iter = Self::init_common(trans, paths, btree, pos, locks_want, depth,
                                         btree_iter_flags(trans, btree, depth, flags), ip);

        iter.min_depth = depth as u8;
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            let path = &paths[iter.path];
            assert!(u32::from(path.locks_want()) >= locks_want.min(BTREE_MAX_DEPTH));
            assert!(u32::from(level_into_bits(path.level())) == depth.min(BTREE_MAX_DEPTH));
            assert!(u32::from(iter.min_depth) == depth);
        }
        iter
    }

    #[allow(clippy::too_many_arguments)]
    fn node_iter_init_in(trans: &'t BtreeTrans<'t>, paths: &mut Paths<'_>, btree: Btree, pos: Bpos,
                         locks_want: u32, depth: u32, mut flags: BtreeIterFlags, ip: usize) -> Self {
        flags |= BtreeIterFlags::NOT_EXTENTS;
        flags |= BtreeIterFlags::SNAPSHOT_FIELD;
        flags |= BtreeIterFlags::ALL_SNAPSHOTS;

        if depth == 0 && btree_id_cached(btree) {
            flags |= BtreeIterFlags::KEY_CACHED;
        }

        Self::init_ll_in(trans, paths, btree, pos, locks_want, depth, flags, ip)
    }

    pub(super) fn copy_in(&self, paths: &mut Paths<'_>) -> Self {
        if self.path != 0 {
            paths.get_ll(self.path, self.intent());
        }
        if self.update_path != 0 {
            paths.get_ll(self.update_path, self.intent());
        }
        BtreeIter {
            trans:          self.trans,
            path:           self.path,
            update_path:    self.update_path,
            key_cache_path: Cell::new(0),
            bits:           self.bits,
            min_depth:      self.min_depth,
            flags:          self.flags,
            snapshot:       self.snapshot,
            pos:            self.pos,
            k:              self.k,
            journal_idx:    self.journal_idx,
            #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
            ip_allocated:   crate::ret_ip!(),
        }
    }
}

pub fn btree_iter_params_valid(btree: Btree, level: u32, start: Bpos, end: Bpos, flags: BtreeIterFlags)
    -> bool
{
    if btree.known().is_none() {
        return false;
    }

    if level >= BTREE_MAX_DEPTH {
        return false;
    }

    // interior nodes span snapshots: filtering is only for leaves
    if level != 0 && !flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
        return false;
    }

    if btree.has_snapshots() && !flags.contains(BtreeIterFlags::ALL_SNAPSHOTS) {
        if start.snapshot() == 0 {
            return false;
        }

        // filtering whiteouts peeks past @end
        if end == POS_MAX {
            return false;
        }

        if flags.contains(BtreeIterFlags::PREV) && start.inode != end.inode {
            return false;
        }
    }

    if flags.contains(BtreeIterFlags::PREV | BtreeIterFlags::SLOTS) &&
       !flags.intersects(BtreeIterFlags::ALL_SNAPSHOTS | BtreeIterFlags::NOT_EXTENTS) &&
       btree.is_extents() {
        return false;
    }

    true
}

pub(crate) unsafe fn polonius_key<'i, V: ?Sized + BkeyVal>(k: BkeySC<'_, V>) -> BkeySC<'i, V> {
    unsafe { core::mem::transmute::<BkeySC<'_, V>, BkeySC<'i, V>>(k) }
}

pub fn peek_parallel<'k, 't, const N: usize>(
    t:       &'k TransAttempt<'t>,
    mut iters: [&'k mut BtreeIter<'t>; N],
    to_walk:   impl Fn(usize, &BtreeIter<'t>) -> Bpos,
) -> Result<(Bpos, [(&'k BtreeIter<'t>, Option<BkeySC<'k>>); N]), BchError>
{
    // Stop at the first error: it may be a restart, and nothing may peek in a
    // transaction that's restarting
    let mut found = [None; N];
    {
        let mut paths = t.trans().paths();
        for (iter, k) in iters.iter_mut().zip(&mut found) {
            *k = iter.peek_max_in(t, &mut paths, SPOS_MAX)?;
        }
    }
    let iters = iters.map(|iter| -> &'k BtreeIter<'t> { iter });

    let pos: [Bpos; N] = core::array::from_fn(|i| to_walk(i, iters[i]));
    let at = pos.iter().copied().min().expect("an iterator to walk");

    Ok((at, core::array::from_fn(|i| (iters[i], if at < pos[i] { None } else { iters[i].key_of(found[i]) }))))
}

impl<'t> BtreeIter<'t> {
    pub fn uninit(trans: &'t BtreeTrans<'t>) -> BtreeIter<'t> {
        BtreeIter {
            trans,
            path:           0,
            update_path:    0,
            key_cache_path: Default::default(),
            bits:           ::pin_init::zeroed(),
            min_depth:      0,
            flags:          BtreeIterFlags::empty(),
            snapshot:       0,
            pos:            Default::default(),
            k:              Bkey::new(),
            journal_idx:    0,
            #[cfg(any(CONFIG_BCACHEFS_LOCK_TIME_STATS, CONFIG_BCACHEFS_DEBUG))]
            ip_allocated:   0,
        }
    }

    pub(super) fn peek_root<'i>(&'i mut self, t: &'t TransAttempt<'_>, btree: Btree, level: u32)
        -> Result<Option<(&'i BtreeIter<'t>, BkeySC<'i>)>, BchError>
    {
        if !self.peek_root_in(t, &mut t.trans().paths(), btree, level)? {
            return Ok(None);
        }
        let v = self.found_node_key(t).expect("a root, held by its iterator's path");
        let this = &*self;
        Ok(this.key_of(Some(v)).map(|k| (this, k)))
    }

    pub(crate) fn node_key_at_iter_level(&mut self, t: &TransAttempt<'t>) -> Option<BkeySC<'_>> {
        let v = self.found_node_key(t)?;
        self.key_of(Some(v))
    }

    fn found_node_key(&mut self, t: &TransAttempt<'t>) -> Option<KeyVal> {
        let paths = t.trans().paths();
        let path = &paths[self.path];
        let b = path.locked_btree_node(path.level())?;
        Some(self.found_i(b.key()))
    }

    // the btree's key alone, not the journal keys over it that a peek sees
    pub(crate) fn path_peek_slot<'k>(&'k self, t: &TransAttempt<'t>, u: &'k mut Bkey) -> BkeySC<'k> {
        let paths = t.trans().paths();
        let KeyVal(v) = paths[self.path].peek_slot(u).expect("a slot always has a key");
        unsafe { BkeySC::from_parts(u, v) }
    }

    pub fn node<'a>(&self, t: &'a TransAttempt<'t>) -> Option<IterNode<'a>> {
        let paths = t.trans().paths();
        let level = paths[self.path].level()?;
        paths[self.path].locked_btree_node(level)?;
        Some(IterNode { paths, path: self.path, level })
    }

    pub fn pos(&self) -> Bpos {
        self.pos
    }

    pub fn prefetch_child(&self, t: &TransAttempt<'t>, k: &BkeyI) -> Result<(), BchError> {
        let trans = t.trans();
        let mut paths = trans.paths();
        let path = &paths[self.path];
        let child = path.level().and_then(Level::child).expect("prefetching below the leaves");
        let btree = path.btree_id();
        trans.btree_node_prefetch(&mut paths, Some(self.path), k, btree, child)
    }

    pub fn set_pos_to_extent_start(&mut self) {
        debug_assert!(self.is_extents());
        self.pos = self.k.start_pos();
    }

    pub fn set_snapshot(&mut self, snapshot: u32) {
        self.snapshot = snapshot;
        self.set_pos(self.pos.with_snapshot(snapshot));
    }

    pub(super) fn set_snapshot_in(&mut self, paths: &mut Paths<'_>, snapshot: u32) {
        self.snapshot = snapshot;
        self.set_pos_in(paths, self.pos.with_snapshot(snapshot));
    }

    pub fn snapshot(&self) -> u32 {
        self.snapshot
    }

    pub fn is_extents(&self) -> bool {
        self.iter_flags().contains(BtreeIterFlags::IS_EXTENTS)
    }

    pub fn set_flags(&mut self, flags: BtreeIterFlags) {
        self.flags |= flags;
    }

    pub fn clear_flags(&mut self, flags: BtreeIterFlags) {
        self.flags -= flags;
    }

    pub fn copy(&self) -> BtreeIter<'t> {
        let trans = self.trans;
        self.copy_in(&mut trans.paths())
    }

    pub fn new(
        trans: impl TransRef<'t>,
        btree: impl Into<u32>,
        pos: Bpos,
        flags: BtreeIterFlags,
    ) -> BtreeIter<'t> {
        let trans = trans.trans();

        BtreeIter::init_in(trans, &mut trans.paths(), alive_btree(trans, btree.into()), pos, flags, 0)
    }

    pub fn new_level(
        trans: impl TransRef<'t>,
        btree: impl Into<u32>,
        pos: Bpos,
        level: u32,
        flags: BtreeIterFlags,
    ) -> BtreeIter<'t> {
        let trans = trans.trans();

        BtreeIter::node_iter_init_in(trans, &mut trans.paths(), alive_btree(trans, btree.into()),
                                     pos, 0, level, flags, crate::ret_ip!())
    }

    fn peek_in<'k>(&'k mut self, t: &'k TransAttempt<'t>,
                   peek: impl FnOnce(&mut Self, &TransAttempt<'_>, &mut Paths<'_>) -> Peeked)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        let k = peek(self, t, &mut t.trans().paths())?;
        Ok(self.key_of(k))
    }

    pub fn peek_max<'k>(&'k mut self, t: &'k TransAttempt<'t>, end: Bpos)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.peek_max_in(t, paths, end))
    }

    pub fn peek_node<'k>(&'k mut self, t: &'k TransAttempt<'t>) -> Result<Option<IterNode<'k>>, BchError> {
        self.peek_node_held(t, t.trans().paths())
    }

    pub fn peek_slot<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.peek_slot_in(t, paths))
    }

    pub fn peek_slot_max<'k>(&'k mut self, t: &'k TransAttempt<'t>, end: Bpos)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.peek_slot_max_in(t, paths, end))
    }

    pub fn prev_slot<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.prev_slot_in(t, paths))
    }

    pub fn peek_slot_typed<'k, K: ?Sized + SumRefinement<AnyVal>>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<BkeySC<'k, In<K, Validated>>, BchError>
    {
        let k = self.peek_slot(t)?.expect("a slot always has a key");
        bkey_arm::<K>(t.fs(), k)
    }

    pub fn peek_slot_shared<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<(&'k Self, BkeySC<'k>), BchError>
    {
        let (this, k) = self.peek_slot_with(t)?.expect("a slot always has a key");
        Ok((this, k))
    }

    pub fn peek_slot_typed_shared<'k, K: ?Sized + SumRefinement<AnyVal>>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<(&'k Self, BkeySC<'k, In<K, Validated>>), BchError>
    {
        let (this, k) = self.peek_slot_shared(t)?;
        Ok((this, bkey_arm::<K>(t.fs(), k)?))
    }

    pub fn peek_max_type<'k>(&'k mut self, t: &'k TransAttempt<'t>, end: Bpos,
                                     flags: BtreeIterFlags)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.peek_max_type_in(t, paths, end, flags))
    }

    pub(super) fn peek_with<'k>(&'k mut self, t: &'k TransAttempt<'t>, paths: &mut Paths<'_>,
                                peek: impl FnOnce(&mut Self, &TransAttempt<'_>, &mut Paths<'_>) -> Peeked)
        -> Result<Option<(&'k BtreeIter<'t>, BkeySC<'k>)>, BchError>
    {
        let k = peek(self, t, paths)?;
        let this = &*self;
        Ok(this.key_of(k).map(|k| (this, k)))
    }

    pub fn peek_slot_with<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<Option<(&'k BtreeIter<'t>, BkeySC<'k>)>, BchError>
    {
        self.peek_with(t, &mut t.trans().paths(), |iter, t, paths| iter.peek_slot_in(t, paths))
    }

    pub fn peek<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_max(t, SPOS_MAX)
    }

    pub fn peek_prev_min<'k>(&'k mut self, t: &'k TransAttempt<'t>, min: Bpos)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_in(t, |iter, t, paths| iter.peek_prev_min_in(t, paths, min))
    }

    pub fn peek_prev<'k>(&'k mut self, t: &'k TransAttempt<'t>)
        -> Result<Option<BkeySC<'k>>, BchError>
    {
        self.peek_prev_min(t, POS_MIN)
    }

    pub fn traverse(&mut self, t: &TransAttempt<'t>) -> Result<(), BchError> {
        self.traverse_in(t, &mut t.trans().paths())
    }

    pub fn traverse_at_pos(&mut self, t: &TransAttempt<'t>) -> Result<(), BchError> {
        self.traverse_at_pos_in(t, &mut t.trans().paths())
    }

    pub fn advance(&mut self) -> bool {
        let trans = self.trans;
        self.advance_in(&mut trans.paths())
    }

    pub fn rewind(&mut self) -> bool {
        let trans = self.trans;
        self.rewind_in(&mut trans.paths())
    }

    pub fn with_key_cache_write_lock<R>(&self, t: &TransAttempt<'_>, f: impl FnOnce() -> R)
        -> Result<R, BchError>
    {
        let trans = t.trans();
        ebug_assert!(ptr::eq(self.trans, trans), "an iterator of another transaction");
        assert!(trans.paths()[self.path].intent_locked(Level::LEAF),
                "cycling the key cache lock at {} without its leaf intent locked", self.pos);

        let mut ck_iter = BtreeIter::new(t, self.btree(), self.pos,
                                         BtreeIterFlags::INTENT | BtreeIterFlags::CACHED |
                                         BtreeIterFlags::CACHED_NOFILL);
        ck_iter.traverse(t)?;

        let mut paths = trans.paths();
        if paths[ck_iter.path].unlocked_node(Level::LEAF).is_none() {
            return Ok(f());
        }

        trans.node_lock_write(&mut paths, ck_iter.path, Level::LEAF)?;
        let ret = f();
        trans.node_unlock_write(&mut paths, ck_iter.path, Level::LEAF);
        Ok(ret)
    }
}

impl<'t> Drop for BtreeIter<'t> {
    fn drop(&mut self) {
        if self.holds_paths() {
            let trans = self.trans;
            self.exit_in(&mut trans.paths());
        }
    }
}

pub struct BtreeNodeIter<'t> {
    pub(super) raw: BtreeIter<'t>,
}

impl<'t> BtreeNodeIter<'t> {
    pub fn new(
        trans: impl TransRef<'t>,
        btree: impl Into<u32>,
        pos: Bpos,
        locks_want: u32,
        depth: u32,
        flags: BtreeIterFlags,
    ) -> BtreeNodeIter<'t> {
        let trans = trans.trans();
        let raw = BtreeIter::node_iter_init_in(trans, &mut trans.paths(), alive_btree(trans, btree.into()),
                                               pos, locks_want, depth, flags, crate::ret_ip!());
        BtreeNodeIter { raw }
    }

    pub fn peek<'k>(&'k mut self, t: &'k TransAttempt<'t>) -> Result<Option<IterNode<'k>>, BchError> {
        self.raw.peek_node_held(t, t.trans().paths())
    }

    #[inline(never)]
    pub(crate) fn peek_ref(&mut self, t: &TransAttempt<'t>) -> Result<Option<BtreeNodeRef>, BchError> {
        Ok(self.peek(t)?.map(|n| BtreeNodeRef::from(n.node())))
    }

    // @b's key must be stable - @b held, or being written by the caller - or
    // the node found may be another
    pub(crate) fn at_node(t: &'t TransAttempt<'t>, b: &BtreeNode) -> Result<Self, BchError> {
        let level = b.c.level();
        let pos = Bpos::from(b.key_peek().k.p);
        // intent on its parent too, not every node to the root: every node
        // write's completion would queue on that
        let mut iter = BtreeNodeIter::new(t, b.c.btree_id.get(), pos, u32::from(b.c.level.get()) + 2,
                                          b.c.level.get().into(), BtreeIterFlags::INTENT);
        iter.raw.traverse(t)?;

        let at = t.trans().paths()[iter.raw.path].l[level].b.as_ptr();
        if !ptr::eq(at.cast_const().cast(), b) {
            assert!(b.flags.dying(Relaxed), "a node no longer where its key is, and not dying");
            return Err(t.fs().err(Errcode::btree_node_dying));
        }

        assert!(b.hash_val() != 0, "a node in the btree, not hashed");
        Ok(iter)
    }

    pub(crate) fn iter(&mut self) -> &mut BtreeIter<'t> {
        &mut self.raw
    }

    pub fn peek_max_type<'i>(
        &'i mut self,
        t: &TransAttempt<'t>,
        end: Bpos,
        flags: BtreeIterFlags,
    ) -> Result<Option<BkeySC<'i>>, BchError> {
        let trans = self.raw.trans;
        let k = self.raw.peek_max_type_in(t, &mut trans.paths(), end, flags)?;
        Ok(self.raw.key_of(k))
    }

}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BtreeNodeRef {
    raw: NonNull<BtreeNode>,
}

impl BtreeNodeRef {
    pub(crate) fn addr(&self) -> usize {
        self.raw.as_ptr() as usize
    }

    pub(crate) fn as_ptr(&self) -> *mut BtreeNode {
        self.raw.as_ptr()
    }

    pub(crate) fn node<'f>(&self, fs: &'f Fs) -> &'f BtreeNode {
        unsafe { cached_node(fs, self.raw.as_ptr()) }
    }
}

impl From<LockedNode<'_, BtreeNode>> for BtreeNodeRef {
    fn from(b: LockedNode<'_, BtreeNode>) -> Self {
        Self { raw: NonNull::from(b.node()) }
    }
}

pub struct IterNode<'a> {
    paths: Paths<'a>,
    path:  PathIdx,
    level: Level,
}

impl IterNode<'_> {
    pub fn node(&self) -> LockedNode<'_, BtreeNode> {
        self.paths[self.path].locked_btree_node(self.level).expect("a node, held by its iterator's path")
    }

    pub fn key(&self) -> BkeySC<'_, BtreePtrs> {
        BkeySC::from(self.node().key()).arm::<BtreePtrs>().expect("a btree node's key, its pointer")
    }

    // moves the node iterator past deleted keys
    pub fn bfloat_to_text(&mut self, out: &mut Printbuf) {
        let (b, iter) = self.paths[self.path].locked_level_mut(self.level).expect("a node, held by its iterator's path");
        b.btree_node_iter_bfloat_to_text(b.contents(), out, iter);
    }
}
