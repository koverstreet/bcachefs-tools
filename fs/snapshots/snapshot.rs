// SPDX-License-Identifier: GPL-2.0

//! Snapshots: the in-memory table and ancestry queries, snapshot and
//! snapshot_tree keys, creating nodes, lookups. Design: the DOC_LATEX below.
//!
//! The table is indexed by U32_MAX - id, read under RCU, and rewritten in
//! place by mark_snapshot() under its lock: a reader can see an entry half
//! old, half new, and is_ancestor() answers from the bitmap, so a torn
//! bitmap is a wrong answer. That's safe because of when entries change: a
//! new node's is written before anything refers to it, and a state change or
//! leaf deletion changes no ancestry. Topology changes - repair, the
//! rebuild, interior deletion - happen in recovery with check_snapshots
//! pending, when is_ancestor() takes the parent walk (debug builds check the
//! fast path against it). Online check_snapshots is the exception. After a
//! topology repair the whole table is re-marked, ancestors first, as the
//! bitmaps were built from the old parents.
//!
//! Node children are normalized, [0] >= [1], so a single child is [0];
//! skip[] is sorted ascending.
//!
//! mark_snapshot() schedules delete_dead_snapshots ephemerally: it can run as
//! an atomic trigger, where an error would mean emergency read-only.
//!
//! live_descendent(): a dangling child is an error, not None, so a key a live
//! descendant still sees isn't dropped.
//!
//! accounting() is the in-memory counters. Their key count only counts once
//! check_allocations has rebuilt it (per_dev_fragmentation_lru): before,
//! only sectors.
//!
//! Snapshot key validation at commit is stricter than on read, to catch a
//! bad writer: an existing key failing validation would be dropped, and
//! on-disk damage is fsck's. Legacy keys have no state field; their flag
//! bits are the state, and set_state() still writes both.
//!
//! tree_keys_to_text() is an attempt per node: not for a caller mid
//! transaction.

/* DOC_LATEX(snapshots)
 * \subsubsection{Overview}
 *
 * A subvolume is an independent directory tree within the filesystem, similar to
 * btrfs subvolumes. Subvolumes appear as directories and can be created empty or
 * as snapshots of existing subvolumes. Snapshots are writeable by default and can
 * be snapshotted again, forming a tree of snapshots. They can also be created
 * read-only.
 *
 * Snapshots are O(1) to create regardless of filesystem size --- no data or
 * metadata is copied. Writes to either the source or the snapshot only diverge
 * where modifications occur. Many thousands or millions of snapshots can exist,
 * limited only by disk space.
 *
 * Each snapshot tree has a \emph{master subvolume}: the original non-snapshot
 * subvolume from which all snapshots in the tree descend. The master subvolume is
 * significant for quota accounting: quotas are charged based on the uid/gid/project
 * recorded in the master subvolume's inodes. Snapshot subvolumes bypass quota
 * enforcement entirely, because ownership changes within a snapshot would make
 * it ambiguous which quota should be charged. If the master subvolume is deleted,
 * quota accounting for that snapshot tree is skipped.
 *
 * Subvolumes and snapshots can be managed with:
 * \begin{itemize}
 * \item \texttt{bcachefs subvolume create/delete/snapshot} --- create, delete,
 *   and snapshot subvolumes
 * \item \texttt{bcachefs subvolume list} --- list subvolumes in tree view
 * \item \texttt{bcachefs subvolume list-snapshots} --- show snapshot tree with
 *   per-snapshot disk usage
 * \end{itemize}
 *
 * \subsubsection{Architecture}
 *
 * A subvolume holds a root inode number and a snapshot ID. The snapshot ID links
 * the subvolume to a leaf node in the snapshots btree, which records the snapshot
 * tree structure: parent, children (up to two), depth, and a skiplist for fast
 * ancestor queries. Only leaf snapshot nodes are associated with subvolumes;
 * interior nodes exist purely for tree structure. Snapshot trees are grouped
 * under \texttt{snapshot\_tree} entries, each recording the root snapshot and
 * the master subvolume.
 *
 * \subsubsection{Key visibility}
 *
 * Four \hyperref[sec:btrees]{btrees} are snapshot-aware: extents, inodes,
 * dirents, and xattrs. Every key in these btrees includes a snapshot ID in its
 * position
 * (\texttt{bpos.snapshot}), so keys from different snapshots coexist in the same
 * btree ordered by (inode, offset, snapshot). When reading from a snapshot, the
 * iterator walks up the snapshot tree: a key is visible if its snapshot ID is an
 * ancestor of (or equal to) the requested snapshot, and no closer ancestor has
 * overwritten it. Deletion within a snapshot inserts a whiteout key that blocks
 * visibility of the ancestor's version without affecting other snapshots.
 *
 * To avoid a linear parent-pointer walk on every lookup, each snapshot node stores
 * a 128-bit ancestor bitmap for O(1) checks when ancestor and descendant are
 * within 128 snapshot IDs of each other, plus a randomized skiplist of three
 * ancestor IDs for O(log $n$) convergence on deeper trees. During early recovery,
 * before this data is validated, queries fall back to a simple parent walk.
 *
 * \subsubsection{Why snapshot IDs descend}
 *
 * New IDs are allocated below every existing one (\texttt{create\_snapids()}),
 * so a node's ID is always lower than its parent's: going up the tree, IDs
 * increase. Three things follow:
 *
 * \begin{itemize}
 *	\item \emph{Visibility filtering is a forward scan.} Keys sort by
 *		\texttt{(inode, offset, snapshot)}, so the ancestors of $S$ sort
 *		after $S$, nearest first: the first key a forward scan finds in an
 *		ancestor of $S$ is the one $S$ sees.
 *
 *	\item \emph{Btree order is a topological sort.} Iterating snapshot keys
 *		in order visits every node before its parent --- the order snapshot
 *		deletion needs - with no sort or graph walk.
 *
 *	\item \emph{Tree shape is checkable from a single key.}
 *		\texttt{bch2\_snapshot\_validate()} checks that children are below
 *		their parent and skiplist entries at or above it with integer
 *		comparisons, without the snapshot table --- so it runs at journal
 *		write time, and a deletion that would leave a bad skiplist is
 *		refused there, not found by a later fsck.
 * \end{itemize}
 *
 * \subsubsection{Snapshot creation}
 *
 * When a snapshot is created, two new snapshot nodes are allocated as children of
 * the source subvolume's current snapshot node. One child becomes the new
 * snapshot's ID; the other replaces the source subvolume's snapshot ID. No keys
 * are copied: both children inherit visibility of all ancestor keys through the
 * snapshot tree. Subsequent writes to either subvolume create new keys tagged with
 * that subvolume's snapshot ID, diverging only where modifications occur.
 *
 * This is fundamentally different from btrfs, which clones entire COW btrees on
 * snapshot. Because bcachefs snapshots share the actual btree keys (not copies),
 * creation is O(1) regardless of filesystem size. Many thousands or millions of
 * snapshots can be created, limited only by disk space.
 *
 * \subsubsection{Snapshot invariants}
 *
 * Four properties hold on a consistent filesystem. They are stated here
 * because the deletion process below depends on them, and because a violation
 * of any one is repaired by a different fsck pass.
 *
 * \begin{description}
 * \item[Key implies inode]\ A key in snapshot $X$ implies a key in the inodes
 *   btree at $X$, for the same inode number. Not merely an inode: a whiteout
 *   also satisfies it. This is what makes an inode's content locatable from
 *   the inodes btree alone, which is how deletion finds keys (below), so it is
 *   the load-bearing one. Enforced by \texttt{bch2\_check\_key\_has\_inode()}
 *   in every content pass.
 *
 * \item[Writes update the inode]\ Writing a key into a snapshot updates that
 *   inode in the same snapshot, which is what maintains the above.
 *
 * \item[Extents align across snapshots]\ Two extents in different snapshots
 *   either occupy exactly the same range or do not overlap at all. Partial
 *   overlap is invalid; the write path splits ancestors' extents so that a
 *   descendant's write lands exactly aligned. Checked by
 *   \texttt{check\_overlapping\_extents}.
 *
 * \item[Subvolumes point at leaves]\ A subvolume's snapshot field always names
 *   a leaf node, never an interior one, and snapshot deletion never repoints a
 *   subvolume --- only snapshot creation does.
 * \end{description}
 *
 * \subsubsection{Snapshot deletion}
 *
 * Deletion is not a single operation. It marks nodes, then reclaims them over
 * one or more runs of the \texttt{delete\_dead\_snapshots} recovery pass, which
 * also runs online. Cost is proportional to the data in the deleted snapshot:
 * the pass has to find and move or drop every key stamped with its id.
 *
 * A node passes through states (\texttt{bch\_snapshot\_state}):
 *
 * \begin{description}
 * \item[\texttt{live}]\ Normal.
 * \item[\texttt{will\_delete}]\ A leaf no longer referenced by a subvolume,
 *   pending reclaim. The subvolume backref is kept: deletion checks it, and a
 *   \texttt{will\_delete} leaf with no subvolume pointing back is invalid.
 * \item[\texttt{no\_keys}]\ An interior node whose keys have all been moved
 *   down. It stays in the tree because removing an interior node means
 *   rewriting depth and skiplist fields across arbitrarily many children,
 *   which cannot be done atomically at runtime. The splice happens at the next
 *   mount, in the single-threaded recovery context, where
 *   \texttt{check\_snapshots} can run afterwards.
 * \item[\texttt{deleted}]\ Spliced out.
 * \end{description}
 *
 * \texttt{delete\_dead\_snapshots} handles dead leaf nodes and redundant
 * interior nodes:
 *
 * \begin{description}
 * \item[Dead]\ No live descendant: a leaf no subvolume points at, or an
 *   interior node whose children are all dead. Nothing that survives sees its
 *   keys, so they're dropped.
 * \item[Redundant]\ An interior node with exactly one live child. That child
 *   still sees the node's keys through inheritance, so they move down to it
 *   instead of being dropped. Where they move is \texttt{live\_child}. With
 *   two live children there's nowhere to collapse into and the node stays ---
 *   delete one child first.
 * \end{description}
 *
 * One scan of the snapshots btree sorts every node into those two cases, in
 * ascending id order. A node's id is always below its parent's (ids are
 * allocated downward), so children are sorted before parents, and that gives
 * two things.
 *
 * A node whose children are all dead is itself dead, and its children are
 * already on the delete list when it's examined - so a dead subtree
 * accumulates bottom-up. It's torn down in that same order, each node
 * childless by its turn because deleting a child splices the parent's pointer
 * to zero. \texttt{bch2\_snapshot\_node\_delete()} refuses a node that still
 * has a child, which is what enforces it.
 *
 * And a node collapsing into a child that's itself collapsing gets that
 * child's destination, already recorded. So \texttt{live\_child} is the
 * terminal of the whole chain, not the next node down, and keys move there in
 * one hop.
 *
 * A pass collects the dying nodes, then:
 *
 * \begin{enumerate}
 * \item \textbf{Content keys.} For each inode with a key in the inodes btree
 *   at a dying snapshot, move or drop that inum's extents, dirents, xattrs and
 *   damage keys. Note the direction: the scan is driven \emph{from} the inodes
 *   btree, and descends into the other btrees only for inums it finds there.
 *   That is the acceleration --- and it is why the key-implies-inode invariant
 *   is load-bearing. A content key whose snapshot has no inodes-btree key is
 *   invisible to this scan and is silently left behind.
 *
 * \item \textbf{Verify.} Before touching the inodes btree, check per-snapshot
 *   accounting for the content btrees. Deleting the inode keys destroys the
 *   index step 1 just navigated by, so anything still accounted at this point
 *   would become unfindable by this pass and every later one. If anything
 *   remains, stop without deleting.
 *
 * \item \textbf{Inode keys.} Now safe to move or drop.
 *
 * \item \textbf{Nodes.} Delete leaves; mark emptied interiors \texttt{no\_keys}.
 *   Both are gated on per-snapshot accounting reading zero --- a node with data
 *   still accounted to it is refused rather than emptied, to prevent data loss.
 * \end{enumerate}
 *
 * If accounting says step 1 didn't evict every key at a dying snapshot id,
 * then there was a key with no inodes-btree key at its snapshot, and the scan
 * never reached it. If that happens, the pass doesn't delete: it schedules
 * \texttt{check\_extents}, \texttt{check\_dirents} or \texttt{check\_xattrs}
 * for the btree that still accounts data. If that pass finds a key with no
 * inodes-btree key at its snapshot, \texttt{bch2\_check\_key\_has\_inode()}
 * inserts one --- an inode or a whiteout. Then the next
 * \texttt{delete\_dead\_snapshots} run reaches the key through it.
 *
 * Keys move \emph{down}, from a dying node to its live descendant, and the
 * inodes btree is always processed last. So the only skew an interrupted run
 * can leave is a content key already moved while its inode has not been: the
 * reverse cannot occur, and checks may rely on that.
 *
 * Collapsing migrates keys down, so an interrupted run leaves them split
 * between the node and its live child; see equivalence classes, below.
 *
 * Progress: \texttt{/sys/fs/bcachefs/<uuid>/snapshot\_delete\_status}. The
 * \texttt{auto\_snapshot\_deletion} option controls whether it runs
 * automatically.
 *
 * \subsubsection{Equivalence classes}
 *
 * If \texttt{delete\_dead\_snapshots} is interrupted partway through
 * collapsing a redundant interior node, its keys are left split: some moved
 * down to the live child, some still at the node. fsck runs before
 * \texttt{delete\_dead\_snapshots}, so it runs on that. It can't wait for the
 * collapse to finish either: if the pass stops at step 2 or 4, the tree stays
 * that way across mounts, and what unblocks it is a repair fsck makes.
 *
 * If fsck compares raw snapshot ids, a split node looks like two snapshots
 * that disagree. \texttt{check\_extents} counts the inode version at the node
 * and the version at the child over keys divided between them, and gets
 * \texttt{i\_sectors} wrong for both. \texttt{check\_overlapping\_extents}
 * reads the two halves as extents in different snapshots, and reports invalid
 * partial overlap.
 *
 * So fsck compares in the collapsed frame.
 * \texttt{bch2\_snapshot\_redundant\_interior()} walks the collapse chain down
 * and returns its terminal: the node the chain is provably collapsing into.
 * Every node on the chain returns the same terminal, and those nodes are one
 * equivalence class. Converting both sides before comparing makes the node and
 * its child the same snapshot, so a half-migrated key is not a false positive.
 * \texttt{inode\_walker} keeps one entry per class, at the terminal, so an
 * inode a repair writes back lands in the destination snapshot;
 * \texttt{snapshots\_seen} keeps its overwrite list in terminals
 * (\texttt{pos\_equiv}).
 *
 * A comparison belongs in the collapsed frame only if what consumes its answer
 * does. \texttt{bch2\_check\_key\_has\_inode()} does not:
 * \texttt{delete\_dead\_snapshot\_keys\_v2()} descends into an inum's content
 * btrees only where the inodes btree has a key at exactly the dying snapshot
 * id, whiteouts included. If that check compared terminals, then a key at the
 * interior node whose inode key exists only at the child would look fine ---
 * and that is the one case that breaks the scan. Those keys were never
 * reported, never repaired and never migrated, and the node could never be
 * emptied. So it compares raw ids, against
 * \texttt{inode\_walker.inode\_snapshots}, which records every id the inodes
 * btree has for that inum.
 *
 * \subsubsection{Space accounting}
 *
 * Space usage is tracked per snapshot via the accounting subsystem. The
 * \texttt{bcachefs subvolume list-snapshots} command shows per-snapshot disk
 * usage attribution (own data vs.\ cumulative including children). Because
 * snapshots share data through COW, the sum of individual snapshot usage will
 * exceed the actual disk usage --- the difference is shared data.
 *
 * \subsubsection{Consistency and self-healing}
 *
 * Several recovery passes validate snapshot consistency:
 *
 * \begin{description}
 * \item[\texttt{check\_snapshots}] Validates the snapshot tree structure:
 *   parent/child links, depth fields, skiplist entries, and ancestor bitmaps.
 *   Detects and repairs orphaned or malformed snapshot nodes.
 * \item[\texttt{check\_subvols}] Validates subvolume entries: ensures each
 *   points to a valid snapshot leaf, root inode exists, and master subvolume
 *   designation is consistent.
 * \item[\texttt{delete\_dead\_snapshots}] Runs the snapshot deletion cleanup
 *   for any snapshots marked for deletion but not yet fully cleaned up.
 * \end{description}
 *
 * These passes can run online. The snapshot deletion thread itself is
 * self-healing: if it is interrupted (crash, reboot), it resumes cleanup on next
 * mount by re-scanning for snapshots still marked for deletion.
 */

use core::fmt;
use core::num::Wrapping;
use core::ops::ControlFlow;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::data_structures::sort::insertion_sort;
use crate::alloc::accounting::{self, KeyType, SnapshotCounters};
use crate::btree::bkey::{bkey_gt, bkey_lt, pos, spos, BkeyI, BkeyOps, BkeySC,
    BkeyVal, BkeyValidateFrom, BkeyWhole, POS_MAX, POS_MIN};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::trigger::{Trigger, TriggerOp};
use crate::util::errno::Errno;
use crate::util::projections::Volatile;
use bitvec::array::BitArray;
use crate::errcode::{BchError, Errcode, Found};
use crate::format::{Bpos, Btree, MetadataVersion};
use crate::fs::{Fs, FsFlag};
use crate::init::{error::BkeyValidate, passes::{self, RecoveryPass, RunRecoveryPassFlags}};
use crate::locking::{ExclusiveGuard, Mutex};
use crate::os::kernel::{cold_path, likely, random_u64, random_u64_below, unlikely};
use crate::posix::namei::inum_to_path;
use crate::snapshots::format::{Snapshot, SnapshotState, SnapshotTree};
use crate::snapshots::subvolume::{self, SubvolInum};
use crate::snapshots::{check_snapshots, delete, FsSnapshots};
use crate::types::bits_to_longs;
use crate::util::alloc::{AllocError, Vec};
use crate::util::place::Contained;
use crate::util::rcu::RcuArray;
use crate::util::vstructs::{InPlace, Unvalidated, Validated, Whole};
use crate::util::{HumanReadable, Printbuf};
use crate::{bkey_fsck_err_on, fs_inconsistent, message, prt};
use cstruct_macros::{stable_enum, MaybeZeroable};

pub const IS_ANCESTOR_BITMAP: u32 = 128;

#[stable_enum(closed)]
#[repr(u32)]
pub enum SnapshotIdState {
    SNAPSHOT_ID_empty,
    SNAPSHOT_ID_live,
    SNAPSHOT_ID_deleted,
}

#[repr(C)]
#[derive(MaybeZeroable, zerocopy_derive::FromBytes)]
pub struct SnapshotEntry {
    pub state: AtomicU32,
    pub parent: AtomicU32,
    pub skip: [AtomicU32; 3],
    pub depth: AtomicU32,
    pub children: [AtomicU32; 2],
    pub subvol: AtomicU32,
    pub tree: AtomicU32,
    pub is_ancestor: Volatile<BitArray<[usize; bits_to_longs(IS_ANCESTOR_BITMAP as usize)]>>,
}

pub type SnapshotTable = RcuArray<SnapshotEntry>;

struct Table<'g>(&'g [SnapshotEntry]);

impl<'g> Table<'g> {
    fn entry(&self, id: u32) -> Option<&'g SnapshotEntry> {
        let e = self.0.get(table_idx(id));
        if e.is_none() {
            cold_path();
        }
        e
    }

    fn parent(&self, id: u32) -> u32 {
        self.entry(id).map_or(0, |s| s.parent())
    }

    fn children(&self, id: u32) -> [u32; 2] {
        self.entry(id).map_or([0, 0], |s| s.children())
    }

    fn walked(&self, id: u32) -> &'g SnapshotEntry {
        self.entry(id).unwrap_or_else(|| panic!("snapshot tree walk: {id} not in the table"))
    }

    fn id_state(&self, id: u32) -> SnapshotIdState {
        self.entry(id).map_or(SnapshotIdState::SNAPSHOT_ID_empty, |s| s.state())
    }

    fn tree(&self, id: u32) -> u32 {
        self.entry(id).map_or(0, |s| s.tree())
    }

    fn root(&self, mut id: u32) -> u32 {
        loop {
            match self.parent(id) {
                0      => return id,
                parent => id = parent,
            }
        }
    }

    fn live_descendent(&self, mut id: u32) -> Result<Option<u32>, Errcode> {
        loop {
            let s = self.entry(id).ok_or(Errcode::invalid_snapshot_node)?;
            if s.state() == SnapshotIdState::SNAPSHOT_ID_live {
                return Ok(Some(id));
            }
            match s.children() {
                [_, c1] if c1 != 0 => return Err(Errcode::snapshot_multiple_descendents),
                [0, _]             => return Ok(None),
                [c0, _]            => id = c0,
            }
        }
    }

    fn nth_parent(&self, mut id: u32, n: u32) -> u32 {
        for _ in 0..n {
            if id == 0 {
                break;
            }
            id = self.parent(id);
        }
        id
    }

    fn is_ancestor_by_parents(&self, mut id: u32, ancestor: u32) -> bool {
        while id != 0 && id < ancestor {
            id = self.parent(id);
        }
        id == ancestor
    }

    fn ancestor_below(&self, id: u32, ancestor: u32) -> u32 {
        let Some(s) = self.entry(id) else { return 0 };
        s.skip().into_iter().rev().find(|&a| a <= ancestor).unwrap_or_else(|| s.parent())
    }

    fn ancestor_bit(&self, id: u32, ancestor: u32) -> bool {
        self.entry(id).is_some_and(|s| s.is_ancestor.get()[(ancestor - id - 1) as usize])
    }

    fn tree_next(&self, id: u32, depth: &mut i32) -> u32 {
        let n = self.walked(id).children()[0];
        if n != 0 {
            *depth += 1;
            return n;
        }

        let mut id = id;
        loop {
            let parent = self.parent(id);
            if parent == 0 {
                return 0;
            }
            *depth -= 1;
            let n = self.walked(parent).children()[1];
            if n != 0 && n != id {
                *depth += 1;
                return n;
            }
            id = parent;
        }
    }

    fn subtree(&self, root: u32) -> impl Iterator<Item = (u32, i32)> + '_ {
        core::iter::successors((root != 0).then_some((root, 0)), move |&(id, mut depth)| {
            let n = self.tree_next(id, &mut depth);
            (n != 0 && n <= root).then_some((n, depth))
        })
    }

    fn redundant_interior(&self, orig: u32) -> Option<u32> {
        let mut id = orig;
        let mut s = self.entry(id)?;

        loop {
            let mut live = s.children().into_iter()
                .filter(|&c| c != 0)
                .filter_map(|c| self.live_descendent(c).unwrap_or(Some(c)));

            let child = match (live.next(), live.next()) {
                (Some(c), None) => c,
                _ => return (s.state() == SnapshotIdState::SNAPSHOT_ID_live && id != orig)
                    .then_some(id),
            };

            id = child;
            s = self.entry(id)?;
        }
    }
}

fn table_idx(id: u32) -> usize {
    (u32::MAX - id) as usize
}

impl SnapshotEntry {
    fn state(&self) -> SnapshotIdState {
        SnapshotIdState::from_bits(self.state.load(Ordering::Relaxed))
    }
    fn parent(&self) -> u32        { self.parent.load(Ordering::Relaxed) }
    fn children(&self) -> [u32; 2] { self.children.each_ref().map(|c| c.load(Ordering::Relaxed)) }
    fn depth(&self) -> u32         { self.depth.load(Ordering::Relaxed) }
    fn tree(&self) -> u32          { self.tree.load(Ordering::Relaxed) }
    fn subvol(&self) -> u32        { self.subvol.load(Ordering::Relaxed) }
    fn skip(&self) -> [u32; 3]     { self.skip.each_ref().map(|s| s.load(Ordering::Relaxed)) }
}

pub(crate) struct TableWrite<'a>(ExclusiveGuard<'a, Mutex, (), SnapshotTable>);

impl TableWrite<'_> {
    fn table(&mut self) -> Table<'_> {
        Table(unsafe { self.0.published().get_locked() })
    }

    fn make_room(&mut self, id: u32) -> Result<(), AllocError> {
        self.0.published().grow_to(table_idx(id) + 1)
    }
}

fn mark_snapshot(fs: &Fs, k: BkeySC<'_>) -> Result<(), BchError> {
    let id = k.k.p.offset as u32;
    let mut w = fs.snapshots.table_write();

    if w.make_room(id).is_err() {
        return fs.throw(Errcode::ENOMEM_mark_snapshot);
    }

    let table = w.table();
    let e = table.entry(id).expect("just made room for it");
    let store = |a: &AtomicU32, v: u32| a.store(v, Ordering::Relaxed);

    let Some(v) = val(k) else {
        for a in [&e.state, &e.parent, &e.depth, &e.subvol, &e.tree].into_iter()
            .chain(&e.skip).chain(&e.children) {
            store(a, 0);
        }
        e.is_ancestor.set(BitArray::ZERO);
        return Ok(());
    };

    let state = v.state_compat();
    let id_state = if state != SnapshotState::no_keys &&
                      state != SnapshotState::deleted {
        SnapshotIdState::SNAPSHOT_ID_live
    } else {
        SnapshotIdState::SNAPSHOT_ID_deleted
    };

    store(&e.state, id_state.into_bits());
    store(&e.parent, v.parent.get());
    for (a, c) in e.children.iter().zip(v.children) {
        store(a, c.get());
    }
    store(&e.subvol, v.subvol.get());
    store(&e.tree, v.tree.get());
    store(&e.depth, v.depth.get());
    for (a, s) in e.skip.iter().zip(v.skip) {
        store(a, s.get());
    }

    let mut is_ancestor = BitArray::default();
    let mut parent = id;
    loop {
        parent = table.parent(parent);
        let bit = parent.wrapping_sub(id).wrapping_sub(1) as usize;
        if parent == 0 || bit >= IS_ANCESTOR_BITMAP as usize {
            break;
        }
        is_ancestor.set(bit, true);
    }
    e.is_ancestor.set(is_ancestor);

    if state == SnapshotState::will_delete {
        let mut buf = Printbuf::new();
        let _ = passes::run_explicit(fs, &mut buf, RecoveryPass::delete_dead_snapshots,
                                     RunRecoveryPassFlags::ephemeral);
    }
    Ok(())
}

impl FsSnapshots {
    fn fs(&self) -> &Fs {
        self.container()
    }

    fn with_table<R>(&self, f: impl FnOnce(&Table<'_>) -> R) -> R {
        self.table.with(|s| f(&Table(s)))
    }

    pub fn parent(&self, id: u32) -> Option<u32> {
        match self.with_table(|t| t.parent(id)) {
            0      => None,
            parent => Some(parent),
        }
    }

    pub fn redundant_interior(&self, id: u32) -> Option<u32> {
        self.with_table(|t| t.redundant_interior(id))
    }

    pub fn is_ancestor_by_parents(&self, id: u32, ancestor: u32) -> bool {
        self.with_table(|t| t.is_ancestor_by_parents(id, ancestor))
    }

    pub fn has_children(&self, id: u32) -> bool {
        self.with_table(|t| t.children(id) != [0, 0])
    }

    pub fn first_child(&self, id: u32) -> u32 {
        self.with_table(|t| t.children(id)[0])
    }

    pub fn is_leaf(&self, id: u32) -> Result<bool, BchError> {
        let child = self.fs().require(self.with_table(|t| t.entry(id).map(|s| s.children()[0])),
                                      Errcode::invalid_snapshot_node)?;
        Ok(child == 0)
    }

    pub fn tree(&self, id: u32) -> u32 {
        self.with_table(|t| t.tree(id))
    }

    pub fn same_tree(&self, id1: u32, id2: u32) -> bool {
        id1 == id2 || self.with_table(|t| match (t.entry(id1), t.entry(id2)) {
            (Some(s1), Some(s2)) => s1.tree() == s2.tree(),
            _                    => false,
        })
    }

    pub fn root(&self, id: u32) -> u32 {
        self.with_table(|t| t.root(id))
    }

    pub fn id_state(&self, id: u32) -> SnapshotIdState {
        self.with_table(|t| t.id_state(id))
    }

    pub fn exists(&self, id: u32) -> bool {
        self.id_state(id) == SnapshotIdState::SNAPSHOT_ID_live
    }

    pub fn child_depth(&self, parent: u32) -> u32 {
        if parent == 0 {
            return 0;
        }
        let depth = self.with_table(|t| t.entry(parent)
            .unwrap_or_else(|| panic!("snapshot depth: parent {parent} not in the table"))
            .depth());
        depth.saturating_add(1)
    }

    pub fn skiplist_get(&self, id: u32) -> u32 {
        if id == 0 {
            return 0;
        }
        self.with_table(|t| {
            let s = t.entry(id)
                .unwrap_or_else(|| panic!("snapshot skiplist: {id} not in the table"));

            if s.parent() == 0 {
                return id;
            }
            let n = match s.depth() {
                0     => random_u64() as u32,
                depth => random_u64_below(depth as u64) as u32,
            };
            t.nth_parent(id, n)
        })
    }

    pub fn oldest_subvol(&self, root: u32) -> Option<u32> {
        self.with_table(|t| t.subtree(root)
            .map(|(id, _)| t.walked(id).subvol())
            .filter(|&s| s != 0)
            .min())
    }

    pub fn table_make_room(&self, id: u32) -> Result<(), BchError> {
        self.table_write().make_room(id)
            .map_err(|_| self.fs().err(Errcode::ENOMEM_mark_snapshot))
    }

    pub(crate) fn table_write(&self) -> TableWrite<'_> {
        TableWrite(self.table.lock())
    }

    pub fn set_need_table_rebuild(&self) {
        self.need_table_rebuild.store(true, Ordering::Relaxed);
    }

    pub fn live_descendent(&self, id: u32) -> Result<Option<u32>, BchError> {
        self.with_table(|t| t.live_descendent(id)).or_else(|e| self.fs().throw(e))
    }

    pub fn accounting(&self, id: u32) -> SnapshotAccounting {
        let fs = self.fs();
        let trust_keys = fs.version_upgrade_complete() >=
            MetadataVersion::per_dev_fragmentation_lru;

        let mut btrees = accounting::snapshot_btrees(fs, id);
        SnapshotAccounting(core::array::from_fn(|_| {
            let (btree, v) = btrees.next().expect("NR_SNAPSHOT_BTREES is the mask's popcount");
            let v = if trust_keys { v } else { SnapshotCounters { sectors: v.sectors, ..Default::default() } };

            BtreeAccounting { btree, v }
        }))
    }
}

const NR_SNAPSHOT_BTREES: usize = crate::BTREE_HAS_SNAPSHOTS_MASK.len();

#[derive(Clone, Copy)]
struct BtreeAccounting {
    btree: Btree,
    v:     <accounting::Snapshot as KeyType>::Read,
}

impl BtreeAccounting {
    fn is_empty(&self) -> bool {
        self.v.keys == Wrapping(0) && self.v.sectors == Wrapping(0)
    }
}

pub struct SnapshotAccounting([BtreeAccounting; NR_SNAPSHOT_BTREES]);

impl SnapshotAccounting {
    pub fn keys(&self) -> Wrapping<i64>    { self.0.iter().map(|b| b.v.keys).sum() }
    pub fn sectors(&self) -> Wrapping<i64> { self.0.iter().map(|b| b.v.sectors).sum() }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(BtreeAccounting::is_empty)
    }

    pub fn btrees(&self) -> crate::Btrees {
        self.0.iter().filter(|b| !b.is_empty()).map(|b| b.btree).collect()
    }
}

impl fmt::Display for SnapshotAccounting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0.iter().filter(|b| !b.is_empty()) {
            write!(f, "\n  {}: {} keys ({} bytes), {} sectors", b.btree, b.v.keys, b.v.key_bytes, b.v.sectors)?;
        }
        Ok(())
    }
}

pub fn is_ancestor(t: &TransAttempt<'_, '_>, id: u32, ancestor: u32) -> bool {
    debug_assert!(id != 0 && ancestor != 0);
    id == ancestor || is_ancestor_table(t, id, ancestor)
}

fn is_ancestor_table(t: &TransAttempt<'_, '_>, orig_id: u32, ancestor: u32) -> bool {
    let fs = t.fs();
    let bitmap = IS_ANCESTOR_BITMAP;

    if unlikely(passes::will_run(fs, RecoveryPass::check_snapshots)) {
        return fs.snapshots.is_ancestor_by_parents(orig_id, ancestor);
    }

    let ret = fs.snapshots.with_table(|table| {
        let mut id = orig_id;
        if likely(ancestor >= bitmap) {
            while id != 0 && id < ancestor - bitmap {
                id = table.ancestor_below(id, ancestor);
            }
        }

        if id != 0 && id < ancestor {
            table.ancestor_bit(id, ancestor)
        } else {
            id == ancestor
        }
    });

    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    is_ancestor_debug(t, orig_id, ancestor, ret);

    ret
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
#[cold]
fn is_ancestor_debug(t: &TransAttempt<'_, '_>, id: u32, ancestor: u32, fastpath: bool) {
    let fs = t.fs();
    let slowpath = fs.snapshots.is_ancestor_by_parents(id, ancestor);
    if fastpath == slowpath {
        return;
    }

    let mut buf = Printbuf::new();
    let _ = writeln!(buf, "is_ancestor({id}, {ancestor}): fastpath={} slowpath={}",
                     fastpath as u32, slowpath as u32);
    fs.snapshots.with_table(|table| {
        let _ = write!(buf, "  fastpath: {id}");
        let mut i = id;
        while i != 0 && i < ancestor.wrapping_sub(IS_ANCESTOR_BITMAP) {
            i = table.ancestor_below(i, ancestor);
            let _ = write!(buf, " -> {i}");
        }
        if i != 0 && i < ancestor {
            let _ = write!(buf, " bitmap[{}]={}", ancestor - i - 1, table.ancestor_bit(i, ancestor) as u32);
        }
        let _ = writeln!(buf);

        let _ = write!(buf, "  slowpath: {id}");
        let mut i = id;
        while i != 0 && i < ancestor {
            i = table.parent(i);
            let _ = write!(buf, " -> {i}");
        }
        let _ = writeln!(buf);
    });

    let _ = write!(buf, "  btree:    {id}");
    let mut i = id;
    while i != 0 && i < ancestor {
        match lookup_key(t, i) {
            Ok(s) => {
                i = s.v().parent.get();
                let _ = write!(buf, " -> {i}");
            }
            Err(e) => {
                let _ = write!(buf, " (lookup error {})", -e.raw());
                break;
            }
        }
    }
    let _ = writeln!(buf);

    panic!("{}", buf.as_str());
}

pub fn val<V: ?Sized + BkeyVal<State = Validated>>(k: BkeySC<'_, V>) -> Option<Snapshot> {
    Snapshot::val_copy_pad(k)
}

impl<S: InPlace> Snapshot<S> {
    pub fn parent(&self) -> u32       { self.parent.get() }
    pub fn children(&self) -> [u32; 2] { self.children.map(|c| c.get()) }
    pub fn subvol(&self) -> u32       { self.subvol.get() }
    pub fn tree(&self) -> u32         { self.tree.get() }

    pub fn state_field(&self) -> Option<SnapshotState> {
        SnapshotState::decode(self.state().get())
    }

    pub fn state_compat(&self) -> SnapshotState {
        match self.state().get() {
            0 => self.state_from_flags(),
            s => SnapshotState(s),
        }
    }

    pub fn state_from_flags(&self) -> SnapshotState {
        if self.deleted_obsolete() {
            SnapshotState::deleted
        } else if self.no_keys_obsolete() {
            SnapshotState::no_keys
        } else if self.will_delete_obsolete() {
            SnapshotState::will_delete
        } else {
            SnapshotState::live
        }
    }

    pub fn state_decoded(&self) -> Option<SnapshotState> {
        if self.state() == 0 {
            Some(self.state_from_flags())
        } else {
            self.state_field()
        }
    }
}

impl Snapshot<Whole> {
    pub fn normalize_children(&mut self) {
        if self.children()[0] < self.children()[1] {
            self.children.swap(0, 1);
        }
    }

    pub fn set_state(&mut self, state: SnapshotState) {
        if let Some((will_delete, subvol, deleted, no_keys)) = obsolete_flags(state, self.subvol.get()) {
            self.set_will_delete_obsolete(will_delete);
            self.set_subvol_obsolete(subvol);
            self.set_deleted_obsolete(deleted);
            self.set_no_keys_obsolete(no_keys);
        }
        self.state = state.0.into();
    }
}

fn obsolete_flags(state: SnapshotState, subvol: u32) -> Option<(bool, bool, bool, bool)> {
    use SnapshotState as S;

    match state {
        S::live        => Some((false, subvol != 0, false, false)),
        S::will_delete => Some((true,  false, false, false)),
        S::no_keys     => Some((false, false, false, true)),
        S::deleted     => Some((false, false, true,  false)),
        _                             => None,
    }
}

impl fmt::Display for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v: &Snapshot<Validated> = self;
        v.fmt(f)
    }
}

impl<S: InPlace> fmt::Display for Snapshot<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let skip = self.skip();
        write!(f, "parent {:>10} children {:>10} {:>10} subvol {} tree {}",
               self.parent.get(), self.children[0].get(), self.children[1].get(),
               self.subvol.get(), self.tree.get())?;
        write!(f, " depth {} skiplist {} {} {}",
               self.depth().get(), skip[0].get(), skip[1].get(), skip[2].get())?;

        let flags = self.flags.into_bits().get();
        let obsolete = ObsoleteFlags(flags);
        let state = self.state().get();

        if state == 0 {
            write!(f, " {} (not upgraded, flags {flags:#x}:{obsolete})", self.state_from_flags())
        } else if SnapshotState::decode(state).is_none() {
            write!(f, " state {state:#x} invalid (flags {flags:#x}:{obsolete})")
        } else {
            let state = SnapshotState(state);
            write!(f, " {state}")?;

            let is = (self.will_delete_obsolete(), self.subvol_obsolete(),
                      self.deleted_obsolete(), self.no_keys_obsolete());
            let should = obsolete_flags(state, self.subvol.get()).unwrap_or(is);

            for (name, is, should) in [
                ("will_delete_obsolete", is.0, should.0),
                ("subvol_obsolete",      is.1, should.1),
                ("deleted_obsolete",     is.2, should.2),
                ("no_keys_obsolete",     is.3, should.3),
            ] {
                if is != should {
                    write!(f, " {name}={}", is as u32)?;
                }
            }
            Ok(())
        }
    }
}

struct ObsoleteFlags(u32);

impl fmt::Display for ObsoleteFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [&str; 4] = ["will_delete", "subvol", "deleted", "no_keys"];

        let mut flags = self.0;
        let mut first = true;
        while flags != 0 {
            let bit = flags.trailing_zeros() as usize;
            let Some(name) = NAMES.get(bit) else { break };
            if !first {
                f.write_str(",")?;
            }
            first = false;
            f.write_str(name)?;
            flags ^= 1 << bit;
        }
        Ok(())
    }
}

macro_rules! has_field {
    ($k:expr, $field:ident) => {
        $k.val_bytes().len() >=
            core::mem::offset_of!(Snapshot, repr.$field) +
            core::mem::size_of_val(&Snapshot::default().$field)
    };
}

impl BkeyOps for Snapshot {
    fn validate(v: &BkeyValidate<'_, '_, Snapshot<Unvalidated>>) -> Result<(), BchError> {
        let k = v.k;
        let s = k.v();
        let id = k.k.p.offset;

        bkey_fsck_err_on!(v, bkey_gt(k.k.p, pos(0, u32::MAX as u64)) || bkey_lt(k.k.p, pos(0, 1)),
                          snapshot_pos_bad, "bad pos")?;

        let parent = s.parent.get();
        bkey_fsck_err_on!(v, parent != 0 && parent as u64 <= id,
                          snapshot_parent_bad, "bad parent node ({parent} <= {id})")?;

        let children = s.children.map(|c| c.get());
        bkey_fsck_err_on!(v, children[0] < children[1],
                          snapshot_children_not_normalized, "children not normalized")?;
        bkey_fsck_err_on!(v, children[0] != 0 && children[0] == children[1],
                          snapshot_child_duplicate, "duplicate child nodes")?;
        for c in children {
            bkey_fsck_err_on!(v, c as u64 >= id,
                              snapshot_child_bad, "bad child node ({c} >= {id})")?;
        }

        if has_field!(k, skip) {
            let skip = s.skip().map(|s| s.get());
            bkey_fsck_err_on!(v, skip[0] > skip[1] || skip[1] > skip[2],
                              snapshot_skiplist_not_normalized, "skiplist not normalized")?;
            for i in skip {
                bkey_fsck_err_on!(v, i != 0 && i < parent,
                                  snapshot_skiplist_bad, "bad skiplist node {i}")?;
            }
        }

        if has_field!(k, pad) {
            bkey_fsck_err_on!(v, s.pad().get() != 0, snapshot_pad_nonzero, "reserved pad field nonzero")?;
        }

        if v.from.from() == BkeyValidateFrom::commit &&
           !v.fs.opts().no_commit_validate.get() {
            let state = if has_field!(k, state) { s.state().get() } else { 0 };

            bkey_fsck_err_on!(v, state != 0 && SnapshotState::decode(state).is_none(),
                              snapshot_state_bad, "invalid state {state:#x}")?;

            let st = SnapshotState(state);
            bkey_fsck_err_on!(v, s.subvol.get() != 0 &&
                              (children[0] != 0 ||
                               (state != 0 &&
                                st != SnapshotState::live &&
                                st != SnapshotState::will_delete)),
                              snapshot_should_not_have_subvol,
                              "snapshot with subvol must be a live or will_delete leaf")?;
        }
        Ok(())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Snapshot<Unvalidated>>) {
        write!(out, "{}", k.v());
    }

    const TRIGGER: Option<&'static Trigger> = Some(&SNAPSHOT);
}

fn trigger(t: &TransAttempt<'_, '_>, op: &TriggerOp<'_, '_>) -> Result<(), BchError> {
    if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        passes::clear_btree_clean(t.fs(), Btree::snapshots);
    }
    if op.flags.contains(UpdateTriggerFlags::ATOMIC) {
        mark_snapshot(t.fs(), BkeySC::from(&op.new))?;
    }
    Ok(())
}

static SNAPSHOT: Trigger = Trigger(|t, op| trigger(t, op));

impl BkeyOps for SnapshotTree {
    fn validate(v: &BkeyValidate<'_, '_, SnapshotTree<Unvalidated>>) -> Result<(), BchError> {
        let p = v.k.k.p;
        bkey_fsck_err_on!(v, bkey_gt(p, pos(0, u32::MAX as u64)) || bkey_lt(p, pos(0, 1)),
                          snapshot_tree_pos_bad, "bad pos")?;
        Ok(())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, SnapshotTree<Unvalidated>>) {
        let t = k.v();
        write!(out, "subvol {} root snapshot {}", t.master_subvol.get(), t.root_snapshot.get());
    }
}

pub fn tree_lookup(t: &TransAttempt<'_, '_>, id: u32) -> Result<SnapshotTree, BchError> {
    t.bkey_get_val::<SnapshotTree>(Btree::snapshot_trees, pos(0, id as u64),
                                   BtreeIterFlags::empty())
        .map_err(|e| if e.matches(Errno::ENOENT) {
            t.fs().err(Errcode::ENOENT_snapshot_tree)
        } else {
            e
        })
}

pub fn tree_create<'a, 't, R>(t: &TransAttempt<'a, 't>,
                              fill: impl FnOnce(&mut TransBkey<'a, 't, SnapshotTree>) -> Result<R, BchError>)
    -> Result<R, BchError>
{
    let mut iter = BtreeIter::uninit(t.trans());
    match t.bkey_get_empty_slot(&mut iter, Btree::snapshot_trees, POS_MIN,
                                pos(0, u32::MAX as u64)) {
        Err(e) if e.matches(Errcode::ENOSPC_btree_slot) =>
            return t.fs().throw(Errcode::ENOSPC_snapshot_tree),
        r => r?,
    }

    let mut k = t.bkey_alloc_typed::<SnapshotTree>()?;
    k.k_mut().p = iter.pos();
    t.edit_update(&iter, k, UpdateTriggerFlags::empty(), fill)
}

fn create_snapids(
    t:           &TransAttempt<'_, '_>,
    parent:      u32,
    tree:        u32,
    new_snapids: &mut [u32],
    subvols:     &[u32],
) -> Result<(), BchError> {
    let fs = t.fs();
    let depth = fs.snapshots.child_depth(parent);

    let mut iter = BtreeIter::new(t, Btree::snapshots, POS_MIN, BtreeIterFlags::INTENT);
    iter.peek(t)?;

    for (new_id, &subvol) in new_snapids.iter_mut().zip(subvols) {
        let p = match iter.prev_slot(t)? {
            Some(k) if k.k.p.offset != 0 => k.k.p,
            _ => return fs.throw(Errcode::ENOSPC_snapshot_create),
        };

        let mut n = t.bkey_alloc_typed::<Snapshot>()?;
        n.k_mut().p = p;

        let v = n.v_mut();
        v.flags    = Default::default();
        v.parent   = parent.into();
        v.subvol   = subvol.into();
        v.tree     = tree.into();
        v.depth    = depth.into();
        v.btime.lo = fs.current_time().into();
        v.btime.hi = 0u64.into();

        let mut skip: [u32; 3] = core::array::from_fn(|_| fs.snapshots.skiplist_get(parent));
        insertion_sort(&mut skip);
        v.skip = skip.map(Into::into);

        v.set_state(SnapshotState::live);

        mark_snapshot(fs, BkeySC::from(n.as_ref()))?;
        t.update(&iter, n, UpdateTriggerFlags::empty())?;

        *new_id = p.offset as u32;
    }
    Ok(())
}

fn node_create_children(
    t:           &TransAttempt<'_, '_>,
    parent:      u32,
    new_snapids: &mut [u32],
    subvols:     &[u32],
) -> Result<(), BchError> {
    let fs = t.fs();

    let mut iter = BtreeIter::new(t, Btree::snapshots, pos(0, parent as u64), BtreeIterFlags::INTENT);
    let n_parent = match iter.peek_slot_typed::<Snapshot>(t) {
        Err(e) if e.matches(Errno::ENOENT) => {
            fs.log().err(message!("snapshot {parent} not found"));
            return Err(e);
        }
        k => t.bkey_make_mut_noupdate(k?)?,
    };

    t.edit_update(&iter, n_parent, UpdateTriggerFlags::empty(), |n_parent| {
        if n_parent.v().children() != [0, 0] {
            fs.log().err(message!(
                "Trying to add child snapshot nodes to parent that already has children"));
            return fs.throw(Errcode::EINVAL_snapshot_parent_already_has_children);
        }

        create_snapids(t, parent, n_parent.v().tree(), new_snapids, subvols)?;

        let v = n_parent.v_mut();
        v.children = [new_snapids[0].into(), new_snapids[1].into()];
        v.subvol   = 0u32.into();
        v.set_state(SnapshotState::live);
        Ok(())
    })
}

fn node_create_tree(t: &TransAttempt<'_, '_>, new_snapids: &mut [u32], subvols: &[u32])
    -> Result<(), BchError>
{
    tree_create(t, |n_tree| {
        create_snapids(t, 0, n_tree.k().p.offset as u32, new_snapids, subvols)?;

        let v = n_tree.v_mut();
        v.master_subvol = subvols[0].into();
        v.root_snapshot = new_snapids[0].into();
        Ok(())
    })
}

pub fn node_create(t: &TransAttempt<'_, '_>, parent: u32, new_snapids: &mut [u32], subvols: &[u32])
    -> Result<(), BchError>
{
    if new_snapids.len() != subvols.len() {
        return t.fs().throw(Errcode::invalid_snapshot_node);
    }
    assert_eq!(parent == 0, new_snapids.len() == 1);
    assert_eq!(parent != 0, new_snapids.len() == 2);

    if parent != 0 {
        node_create_children(t, parent, new_snapids, subvols)
    } else {
        node_create_tree(t, new_snapids, subvols)
    }
}

pub fn table_rebuild_if_needed(trans: &TransGuard<'_>) -> Result<(), BchError> {
    if !trans.fs().snapshots.need_table_rebuild.load(Ordering::Relaxed) {
        return Ok(());
    }
    table_rebuild(trans)
}

fn table_rebuild(trans: &TransGuard<'_>) -> Result<(), BchError> {
    let fs = trans.fs();
    let mut iter = BtreeIter::new(trans, Btree::snapshots, POS_MAX, BtreeIterFlags::empty());
    iter.for_each_reverse(trans, POS_MIN, |_, _, k| mark_snapshot(fs, k))?;

    fs.snapshots.need_table_rebuild.store(false, Ordering::Relaxed);
    Ok(())
}

pub(crate) fn snapshots_read(fs: &Fs) -> Result<(), BchError> {
    assert!(fs.flags.get(FsFlag::new_fs) || !fs.flags.get(FsFlag::may_go_rw),
            "snapshots_read after going rw");

    let trans = crate::btree_trans!(fs);
    let mut nr_empty_interior = 0;
    let mut iter = BtreeIter::new(&trans, Btree::snapshots, POS_MAX, BtreeIterFlags::empty());
    iter.for_each_reverse(&trans, POS_MIN, |t, _, k| {
        mark_snapshot(fs, k)?;
        delete::check_snapshot_needs_deletion(t, k, &mut nr_empty_interior);
        Ok(())
    })?;

    if nr_empty_interior != 0 {
        let mut msg = fs.log().msg().notice();

        let _ = writeln!(msg, "Found {nr_empty_interior} empty interior snapshot nodes");
        passes::run_explicit(fs, &mut msg, RecoveryPass::delete_dead_interior_snapshots,
                             RunRecoveryPassFlags::empty())?;
    }
    Ok(())
}

crate::recovery_pass!(snapshots_read => snapshots_read);

pub fn lookup(t: &TransAttempt<'_, '_>, id: u32) -> Result<Snapshot, BchError> {
    t.bkey_get_val::<Snapshot>(Btree::snapshots, pos(0, id as u64),
                               BtreeIterFlags::empty())
}

pub fn lookup_key(t: &TransAttempt<'_, '_>, id: u32) -> Result<BkeyI<Snapshot>, BchError> {
    t.bkey_get_key::<Snapshot>(Btree::snapshots, pos(0, id as u64),
                               BtreeIterFlags::empty())
}

pub(crate) fn lookup_node(t: &TransAttempt<'_, '_>, id: u32) -> Result<Option<BkeyI<Snapshot>>, BchError> {
    lookup_key(t, id).found()
}

fn missing_node(t: &TransAttempt<'_, '_>, id: u32) -> BchError {
    fs_inconsistent!(t.fs(), "missing snapshot {id}");
    t.fs().err(Errcode::ENOENT_snapshot)
}

pub(crate) fn get_node(t: &TransAttempt<'_, '_>, id: u32) -> Result<BkeyI<Snapshot>, BchError> {
    lookup_node(t, id)?.ok_or_else(|| missing_node(t, id))
}

pub(crate) fn edit_node_opt<'a, 't, R>(t: &TransAttempt<'a, 't>, id: u32,
                                       edit: impl FnOnce(&mut TransBkey<'a, 't, Snapshot>) -> Result<R, BchError>)
    -> Result<Option<R>, BchError>
{
    let mut iter = BtreeIter::new(t, Btree::snapshots, pos(0, id as u64), BtreeIterFlags::INTENT);
    let Some(k) = iter.peek_slot_typed::<Snapshot>(t).found()? else { return Ok(None) };
    let k = t.bkey_make_mut_noupdate(k)?;
    t.edit_update(&iter, k, UpdateTriggerFlags::empty(), edit).map(Some)
}

pub(crate) fn edit_node<'a, 't, R>(t: &TransAttempt<'a, 't>, id: u32,
                                   edit: impl FnOnce(&mut TransBkey<'a, 't, Snapshot>) -> Result<R, BchError>)
    -> Result<R, BchError>
{
    edit_node_opt(t, id, edit)?.ok_or_else(|| missing_node(t, id))
}

pub(crate) fn add_nodup(ids: &mut Vec<u32>, id: u32) -> Result<(), BchError> {
    if !ids.contains(&id) {
        ids.push(id)?;
    }
    Ok(())
}

pub fn check_key_has_snapshot<'a>(
    t:    &TransAttempt<'a, '_>,
    iter: &BtreeIter<'a>,
    k:    BkeySC<'_>,
) -> Result<bool, BchError> {
    if t.fs().snapshots.id_state(k.k.p.snapshot) == SnapshotIdState::SNAPSHOT_ID_live {
        return Ok(false);
    }
    check_snapshots::check_key_has_snapshot(t, Some(iter), k)
}

pub fn overwrites(t: &TransAttempt<'_, '_>, btree: Btree, pos: Bpos)
    -> Result<Vec<u32>, BchError>
{
    let mut ids = Vec::new();

    if !t.fs().snapshots.has_children(pos.snapshot) {
        return Ok(ids);
    }

    let mut iter = BtreeIter::new(t, btree, spos(pos.inode, pos.offset, pos.snapshot - 1),
                                  BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_reverse_norestart(t, spos(pos.inode, pos.offset, 0), |_, k| {
        let id = k.k.p.snapshot;
        if is_ancestor(t, id, pos.snapshot) &&
           !ids.iter().any(|&i| is_ancestor(t, id, i)) {
            ids.push(id)?;
        }
        Ok(())
    })?;
    Ok(ids)
}

pub fn has_overwrites(t: &TransAttempt<'_, '_>, btree: Btree, pos: Bpos)
    -> Result<bool, BchError>
{
    let Some(below) = pos.snapshot.checked_sub(1) else { return Ok(false) };

    let mut iter = BtreeIter::new(t, btree, spos(pos.inode, pos.offset, below),
                                  BtreeIterFlags::NOT_EXTENTS | BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_reverse_norestart(t, spos(pos.inode, pos.offset, 0), |_, k| {
        Ok(if is_ancestor(t, k.k.p.snapshot, pos.snapshot) {
            ControlFlow::Break(true)
        } else {
            ControlFlow::Continue(())
        })
    })
}

#[cold]
fn node_to_text(out: &mut Printbuf, t: &TransAttempt<'_, '_>, id: u32) -> Result<(), BchError> {
    let _ = write!(out, "{id} \t");

    match lookup(t, id) {
        Err(e) if e.is_restart() => return Err(e),
        Err(e) => { let _ = write!(out, "{}", e); }
        Ok(s) => {
            let _ = write!(out, "{} ", SnapshotState(s.state.get()));
            let subvol = s.subvol.get();
            if subvol != 0 {
                let _ = write!(out, "subvol {subvol}");
            }
            out.tab();

            if subvol != 0 {
                match subvolume::get(t, subvol, false) {
                    Err(e) if e.is_restart() => return Err(e),
                    Err(e) => { let _ = write!(out, "{}", e); }
                    Ok(sv) => inum_to_path(
                        t, SubvolInum { subvol: subvol, inum: sv.inode.get() }, out)?,
                }
            }
            out.tab();

            let v = accounting::read(t.fs(), accounting::Snapshot { id, btree: Btree::extents });
            prt!(out, "{}\r", HumanReadable(v.sectors << 9));
        }
    }
    out.newline();

    match t.allocate_dropping_locks(|| out.make_room(1024).then_some(()).ok_or(Errcode::ENOMEM_snapshot_node_to_text.into())) {
        Err(e) if e.is_restart() => Err(e),
        _ => Ok(()),
    }
}

#[cold]
pub fn tree_keys_to_text(out: &mut Printbuf, trans: &TransGuard<'_>, start: u32)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    let max_depth = fs.snapshots.with_table(|t| t.subtree(start).map(|(_, d)| d).max().unwrap_or(0));

    out.tabstops_reset();
    out.tabstop_push(out.indent_level() + 12 + 2 * max_depth as u32);
    out.tabstop_push(20);
    out.tabstop_push(40);
    out.tabstop_push(12);

    let (mut depth, mut prev_depth) = (0i32, 0i32);
    let mut id = start;
    while id != 0 && id <= start {
        let d = depth - prev_depth;
        if d > 0 {
            out.indent_add(d as u32 * 2);
        } else {
            out.indent_sub((-d) as u32 * 2);
        }
        prev_depth = depth;

        trans.lockrestart_do(|t| {
            let restore = out.state_save();
            node_to_text(out, t, id).inspect_err(|e| if e.is_restart() {
                out.state_restore(restore);
            })
        })?;

        id = fs.snapshots.with_table(|t| t.tree_next(id, &mut depth));
    }

    out.indent_sub(prev_depth as u32 * 2);
    Ok(())
}
