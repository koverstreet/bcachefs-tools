// SPDX-License-Identifier: GPL-2.0

/* DOC(btree-node-cache)
 *
 * In-memory btree nodes are kept in a hash table indexed by their physical
 * on-disk pointer (not their logical position). This is because btree node
 * split and compact operations are copy-on-write: new nodes are allocated, the
 * parent is updated to point to them, and the old nodes are freed. Indexing by
 * physical pointer avoids the need to atomically update the hash table during
 * these operations.
 *
 * The `struct btree` objects themselves are never freed during normal operation
 * (only at shutdown), which means locks can be dropped and retaken without
 * reference counting. This enables the aggressive lock-dropping discipline
 * that keeps btree lock hold times bounded to in-memory operations: after
 * dropping a lock, a sequence number check determines whether the node has
 * changed and needs to be re-traversed.
 *
 * Btree roots are pinned in memory and accessed directly. All other nodes may
 * be evicted from the cache and reused for different on-disk nodes at any time
 * when unlocked, so after locking a node the caller must verify it is still
 * the expected node.
 *
 * Membership state machine
 * ------------------------
 *
 * A struct btree is in exactly one of five states at any time, recorded in
 * b->cache_state and maintained by bch2_btree_node_transition_state():
 *
 *     NONE      — off all lists, NOT hashed. Either kzalloc'd and not yet
 *                 placed, transiently held by one thread mid-state-change,
 *                 or claimed out of the cache by a caller for private use.
 *     FREED     — bc->freed_pcpu (level-0 pcpu-readers locks) or
 *                 bc->freed_nonpcpu (interior nodes), NOT hashed, b->data NULL.
 *                 struct btree shell pool: lock state preserved, data buffer
 *                 released. Not counted (freed lists are unbounded scratch).
 *     FREEABLE  — bc->freeable, NOT hashed, b->data set. Buffer cache for hot
 *                 alloc/free churn. Counted in bc->nr_freeable.
 *     CLEAN     — bc->live[btree_node_pinned(b)].clean[pcpu], a heap, hashed,
 *                 b->data set, BTREE_NODE_dirty clear. Findable by lookup;
 *                 reclaim takes from the heaps. Counted in
 *                 bc->live_nr[pinned].nr_clean and bc->nr_by_btree[].
 *     DIRTY     — bc->live[btree_node_pinned(b)].dirty, hashed, b->data set,
 *                 BTREE_NODE_dirty set. Counted in bc->live_nr[pinned].nr_dirty
 *                 and bc->nr_by_btree[]. Not shrinker-eligible until written
 *                 out and transitioned to CLEAN.
 *
 * Roots are CLEAN or DIRTY with BTREE_NODE_permanent set; the flag tells
 * the reclaim path to skip them. Roots are also tracked via
 * bc->roots_known[]/roots_extra (under bc->root_lock).
 *
 * All transitions go through one primitive:
 *
 *     btree_node_transition_state(lists, b, target)
 *        Under bc->lock - the caller's, @lists, or taken - detaches from b's
 *        current state (undoing hash/list/counter bookkeeping) then attaches
 *        to @target. Idempotent for current==target. The un-hashed→hashed
 *        transition inserts b into the hash table first, with b write locked
 *        and bc->lock not yet taken - the insert may have to grow the table,
 *        which can't be done under bc->lock - so a caller holding bc->lock
 *        can't make it. Lookups that find b meanwhile block on its lock. The
 *        insert can fail (collision, or no memory); on failure b->hash_val is
 *        reset and b ends up in FREEABLE.
 *
 * The clean heaps are LRU-2: by a node's second most recent access, then its
 * most recent. A scan uses each node once, so its nodes go before any the
 * working set has used twice.
 *
 * One use of a node is many lookups: a scan's, one for each key or read that
 * lands in a leaf, for as long as it takes to get through the leaf - every
 * read of a file is a lookup from the root. So lookups within ACCESS_PERIOD
 * of a node's last access are the same access: a lookup stores the time in
 * b->accessed, the one before moving to b->accessed_prev, only once the
 * period has passed - and stores nothing otherwise. Allocating a node is its
 * first access, so the lookup that read it in doesn't count again, and a
 * prefetched node goes with the other nodes used once, by when it came in.
 *
 * The heaps are lazy, keyed by the accesses a node had when it went in.
 * Reclaim looks at the top: one accessed since is keyed again by its accesses
 * and resifted, one reclaim can't take is keyed as if accessed twice now, and
 * anything else is taken. A heap is the clean nodes of one kind of read lock,
 * pcpu or not, so its top is always one an allocation can use. Its entries
 * point back to their nodes, and each node holds its index, b->clean_idx, so
 * it leaves its heap as it leaves CLEAN. The heaps have room for every struct
 * the cache has, bc->nr_structs[pcpu], reserved as each is allocated, so going
 * CLEAN never allocates.
 *
 * Freeing a node's buffers splits the transition: OwnedNode::take() goes to
 * NONE, undoing the old state's bookkeeping while data is still attached, then
 * OwnedNode::free() frees data and lists the node FREED.
 *
 * One non-state-machine transition: any live state → same state +
 * BTREE_NODE_permanent (bch2_btree_set_root_inmem just sets the flag; the
 * node stays put). Eviction (node_evict()) BUG_ONs on permanent
 * nodes — there's no legitimate caller path.
 *
 * Lock discipline:
 *
 *     bc->lock         — list membership, hash table removal, counters
 *     bc->root_lock    — roots_known[]/roots_extra slot
 *     b->c.lock        — per-node SixLock (read/intent/write)
 *     bc->alloc_lock   — cmpxchg'd owning thread; serialises cannibalize so
 *                        only one thread reclaims under memory pressure
 *
 * Hash table lookups are RCU-safe; lookups can race any LIVE↔NONE
 * transition and may briefly miss a node that's hash-removed mid-flight.
 * After locking a node returned by lookup, callers must recheck b->hash_val
 * against the expected key to detect reuse.
 */

/* DOC_LATEX(btree-node-cache-memory)
 * \textbf{Most of bcachefs's memory is usually btree nodes. A clean node can be
 * freed at any time; a dirty one only once it's been written, and journal
 * reclaim is what writes them.} So when memory runs short, there are two
 * questions: are dirty nodes being written fast enough, and are clean ones
 * being freed?
 *
 * The cache has no fixed size. It grows as nodes are read, and only memory
 * pressure gives its memory back. Each cached node is a buffer of the btree
 * node size - 256k by default - and a smaller lookup table.
 *
 * \paragraph{Why journal reclaim writes dirty nodes.} An update goes into the
 * journal first, and the node it changed holds that journal entry - a journal
 * pin, section~\ref{sec:journal} - until the node is written. Journal space is
 * freed from the oldest entry forward, so writing a node only frees space when
 * it holds the oldest entry. Writing any other node frees nothing, and costs
 * journal space: each write after a node's first records the node's new size
 * through the journal. So journal reclaim writes nodes in journal order, oldest
 * first, and nothing else writes dirty nodes to get memory back, except node
 * allocation, as a last resort (below).
 *
 * \paragraph{How fast reclaim writes.} Reclaim flushes what holds the journal,
 * or its list of entries, more than half full, oldest first; and when the
 * cache is too dirty, nodes past that. How fast is a number of node write IOs
 * it keeps in flight, at least one, found by a regulator (util/regulator.rs)
 * from two pressures, whichever's higher: nodes with updates no write has
 * taken - a node being written counts again once updated - between half the
 * cache and the three quarters that throttles updates; and the journal's
 * fullness - its fullest device's ring, or its list of entries, as what's due
 * is measured - between half and three quarters. The further into its band,
 * the more writes, up to 64 - found over seconds, so it writes no more than
 * holds both in their
 * bands, and a burst doesn't start a rush of writes of nodes about to be
 * dirtied again. At its limit, it sleeps till a node write completes. The oldest
 * entry isn't always held by a node: when it's the write buffer's, reclaim
 * flushes the write buffer, which dirties more nodes.
 *
 * Nodes are also written when a split or merge makes them, when an interior
 * node's update completes, when a node is full and needs compacting, to evict
 * a node, when allocation takes a dirty node, and when the filesystem goes
 * read-only. A node is dirty until its write completes.
 *
 * \paragraph{What slows updates down.} While more than three quarters of the
 * cached nodes are dirty, or more than 64 node writes have their IO in
 * flight, ordinary updates wait, so they can't get too far ahead of the writes
 * - and reclaim is kicked as they start to, since only its writes end the
 * wait. Work that frees
 * what everything else is waiting on doesn't wait: write buffer and key cache
 * flushes, which free journal space (section~\ref{sec:journal}); copygc, which
 * frees disk space; and btree splits and merges - the nodes a split changes
 * can't be written until it finishes, so it would be waiting on itself.
 *
 * A write buffer flush dirties nodes faster than anything else, and is the only
 * thing that updates its btree's leaves. When memory is tight or more than half
 * the cache is dirty, it writes each leaf when it's done with it. It never
 * waits: it can hold the journal's oldest pin, and journal reclaim, which writes
 * everything else, can need the journal space that pin holds.
 *
 * \paragraph{How clean nodes are freed.} The kernel's shrinker asks the cache
 * to free memory, and it frees clean nodes, the least recently used first -
 * by their second most recent use, so the nodes a scan read go first. It
 * doesn't write dirty nodes to free them: that would be writing them out of
 * journal order. It leaves a reserve of clean nodes - 16, plus 8 for each
 * btree more than one level deep - so that allocating a node, and so every
 * btree update, can always make progress.
 * There's a second shrinker for nodes fsck holds in memory; the kernel counts
 * those as four times as costly to free, and frees them later.
 *
 * The kernel's shrinkers alone haven't freed enough to keep bcachefs from
 * running out of memory under heavy load, so allocating a node also takes a
 * clean node instead of new memory when memory is short: under a quarter of
 * RAM available, with the node cache over a quarter of the memory in use.
 *
 * \paragraph{How memory runs out.} Since the cache has no fixed size, the
 * limits on dirty nodes - reclaim's half, and the three quarters that slows
 * updates - are fractions of whatever it holds, not of memory; and the cache
 * grows whenever a node is read and no clean node is there to reuse. The write
 * buffer is what dirties nodes fastest. Its keys - backpointers, for instance
 * - land at random places in their btree, so one flush can dirty thousands of
 * leaves at once, and nothing slows it down. If dirty nodes come faster than
 * reclaim writes them, clean nodes run out, the shrinker has nothing it can
 * free, and every read takes new memory, until there's none.
 *
 * Journal replay is different: reclaim can't write nodes holding entries that
 * haven't been replayed yet, so the shrinker writes the dirty nodes it can't
 * free. Section~\ref{sec:journal-replay} covers memory during replay.
 *
 * \paragraph{Getting a node with no memory.} Nothing waits for memory holding
 * btree locks: every thread that needs those nodes would wait as long as
 * memory reclaim takes. So allocating a node tries, in order: one from a short
 * list of nodes just freed; a clean node, if memory is short; new memory
 * without waiting; then new memory again, with the transaction's locks
 * dropped. If that fails too, a node read restarts its transaction, which
 * comes back holding the cannibalize lock. With it, allocation takes a clean
 * node from the cache - or, if none is clean, writes a dirty one, waits for
 * the write, and takes it. That way an update always gets its node in the end,
 * and can finish, and the nodes it held can be written and freed.
 *
 * One thread at a time holds the cannibalize lock. A split reserves every node
 * it needs before it starts, and two splits taking nodes at once could each end
 * up with part of what the other needs. Node writes take their buffers from
 * small reserves, so a write can always start, if only one at a time.
 *
 * The thresholds:
 *
 * \begin{tabular}{p{0.45\textwidth}p{0.5\textwidth}}
 * \textbf{Threshold} & \textbf{Effect} \\ \hline
 * Journal, or its list of entries, over half full
 *   & Reclaim flushes its pins, oldest entry first, as fast as the node
 *     write IOs it keeps in flight allow - more of them the fuller the
 *     journal is, up to 64 at three quarters. \\
 * More than half the cached nodes dirty
 *   & Counting nodes with updates no write has taken: reclaim keeps node
 *     write IOs in flight, up to 64, as many as holds the cache below three
 *     quarters, woken by each one completing. Write buffer flushes write
 *     each leaf they're done with. \\
 * 64 node write IOs in flight
 *   & Reclaim waits for fewer before writing more. \\
 * More than three quarters of the cached nodes dirty, or more than 64 node
 * write IOs in flight
 *   & Ordinary updates wait, until it's no longer so and fewer than 48 write
 *     IOs are in flight, or the journal's halted, and reclaim is kicked. Not
 *     during journal replay. \\
 * Write buffer a quarter full
 *   & It flushes. \\
 * Under a quarter of RAM available, with the node cache over a quarter of the
 * memory in use
 *   & Node allocation takes clean nodes instead of new memory. Write buffer
 *     flushes write each leaf they're done with. \\
 * 16 nodes, plus 8 for each btree more than one level deep
 *   & The reserve: the shrinker leaves that many clean nodes. \\
 * \end{tabular}
 *
 * \subsubsection*{Debugging out of memory}
 *
 * Files are in \texttt{/sys/fs/bcachefs/<fs>/}, where \texttt{<fs>} is the
 * filesystem's uuid if it has more than one device, else its device's name.
 *
 * \begin{enumerate}
 * \item \textbf{Is it the node cache?} \texttt{btree\_cache\_size} is the
 *   memory in cached nodes. \texttt{internal/btree\_cache} breaks it down:
 *   \texttt{live} nodes, \texttt{dirty} ones, \texttt{pinned} (held by fsck),
 *   and each btree's. If it isn't the node cache, look at
 *   \texttt{internal/btree\_key\_cache} and
 *   \texttt{internal/btree\_write\_buffer}. With
 *   \texttt{CONFIG\_MEM\_ALLOC\_PROFILING}, \texttt{/proc/allocinfo} shows
 *   memory by the code that allocated it.
 *
 * \item \textbf{Mostly dirty: writes aren't keeping up.}
 *   \begin{itemize}
 *   \item \texttt{write IO in flight} in \texttt{internal/btree\_cache},
 *     steady around 64: the disks are the limit. \texttt{writes in flight}
 *     far above it: writes done with their IO, or not yet at it, are waiting
 *     on something else - their key updates on the journal, say.
 *   \item \texttt{btree\_write\_stats}: writes by why. If
 *     \texttt{journal\_reclaim} isn't climbing, reclaim isn't writing.
 *   \item \texttt{internal/journal\_debug}: journal space and entries.
 *   \item \texttt{internal/btree\_write\_buffer}: keys waiting to be flushed,
 *     for each btree.
 *   \end{itemize}
 *
 * \item \textbf{Mostly clean but not freed: the shrinker.}
 *   \texttt{internal/btree\_cache}: \texttt{requested} against \texttt{freed},
 *   and \texttt{not freed}, by reason: \texttt{cache\_reserve}, \texttt{dirty},
 *   \texttt{lock\_intent} and \texttt{lock\_write} (in use).
 *
 * \item \textbf{Allocation.} \texttt{internal/btree\_cache}:
 *   \texttt{self reclaim}, the allocations that took a clean node because
 *   memory was short, and \texttt{cannibalize lock}. \texttt{counters/}:
 *   \texttt{trans\_restart\_memory\_allocation\_failure}, node reads that
 *   couldn't get memory and restarted to cannibalize, and
 *   \texttt{btree\_cache\_cannibalize\_lock}.
 *   \texttt{time\_stats/btree\_node\_mem\_alloc}: how long allocations take.
 *
 * \item \textbf{During journal replay}, see section~\ref{sec:journal-replay}.
 * \end{enumerate}
 */


mod alloc;
mod bufs;
mod get;
mod init;
mod pins;
mod reclaim;
mod state;

pub(crate) use bufs::node_mem_alloc;
pub(crate) use bufs::cached_node;
pub(crate) use alloc::OwnedNode;
pub(crate) use get::{btree_bad_header, btree_check_header, ChildPtr};
pub use bufs::{bounce_bufs, node_mem_free, Bounce, BounceBufs, NodeBuf};
pub use pins::BtreeCachePins;
pub(crate) use state::NodeTable;

use core::fmt::Display;
use core::mem::offset_of;
use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64};
use crate::btree::bbpos::Bbpos;
use crate::btree::bkey::{bkey_val_to_text, val_to_text, BkeySC, BkeyVal};
use crate::btree::interior::{BTREE_ROOT_LEVEL_BITS, BtreeRoots, BtreeRootsLive};
use crate::btree::iter::BtreeTrans;
use crate::btree::node::bset::BsetStats;
use crate::btree::node::{BtreeNode, BtreeNodeFlags, NodeContentsView};
use crate::btree::FsBtree;
use crate::data::extents_format::BtreePtrV2;
use crate::data_structures::{enum_array::EnumArray, fast_list::FastList, heap::{Heap, Order}};
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{BtreeNodeFirstEntry, BkeyType, Btree};
use crate::fs::Fs;
use crate::locking::{Exclusive, ExclusiveGuard, Locked, Memalloc, Mutex, PF_MEMALLOC_NOIO,
    PF_MEMALLOC_NORECLAIM, PF_MEMALLOC_NOWARN};
use crate::os::{kernel::{AtomicThreadId, SetOnce}, shrinker::{Shrink, Shrinker}};
use crate::prt;
use crate::types::CacheAligned;
use crate::os::time::{Coarse, Instant};
use crate::util::alloc::{Box, Global, Vec};
use crate::util::backref::BackRef;
use crate::util::futex::EventCount;
use crate::util::place::{Contained, Placed, PlacedDrop};
use crate::util::sleep::Sleep;
use crate::util::vstructs::Head;
use crate::util::{HumanReadable, Printbuf, ToText};
use cstruct_macros::{stable_enum, placed, Init, MaybeZeroable, Publish, TypeInfo};
use pin_init::pin_data;

/*
 * Membership state of a struct btree in the btree node cache.
 *
 * Stored in b->cache_state and maintained by btree_node_transition_state().
 * See DOC(btree-node-cache), in btree/cache/mod.rs, for the state machine and
 * the bookkeeping each state implies.
 */
#[stable_enum(closed)]
#[repr(u32)]
pub enum BtreeNodeCacheState {
    NONE,           /* off all lists; not in cache (kzalloc default) */
    FREED,          /* on bc->freed_{pcpu,nonpcpu}; no data buffer */
    FREEABLE,       /* on bc->freeable; has data; not hashed */
    CLEAN,          /* on bc->live[pinned].clean; hashed; has data */
    DIRTY,          /* on bc->live[pinned].dirty; hashed; has data */
}

#[stable_enum(closed)]
#[nr]
#[repr(u32)]
pub enum BtreeCacheNotFreedReason {
    cache_reserve,
    lock_intent,
    lock_write,
    dirty,
    read_in_flight,
    write_in_flight,
    permanent,
    noevict,
    write_blocked,
    will_make_reachable,
}

/// The node cache's lists: intrusive, one of list.rs's exceptions - a node
/// moves between them on every state change, in place, and is never freed
/// while the fs runs.
pub type BtreeNodeList = crate::list!(BtreeNode, list);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Accesses {
    pub prev: Option<Instant<Coarse>>,
    pub last: Option<Instant<Coarse>>,
}

impl Accesses {
    fn twice_now() -> Self {
        let now = Some(Instant::now());
        Accesses { prev: now, last: now }
    }
}

pub struct CleanNode {
    pub accesses: Accesses,
    pub node:     BackRef<BtreeNode>,
}

#[derive(Default, MaybeZeroable)]
pub struct ByAccesses;

impl Order<CleanNode> for ByAccesses {
    fn before(&mut self, a: &CleanNode, b: &CleanNode) -> bool {
        a.accesses < b.accesses
    }

    fn placed(&mut self, e: &CleanNode, i: usize) {
        e.node.clean_idx.set(i)
    }
}

pub type CleanHeap = Heap<Vec<CleanNode>, ByAccesses>;

#[derive(MaybeZeroable)]
pub struct BtreeCacheList {
    pub clean: [CleanHeap; 2],
    pub dirty: BtreeNodeList,
}

/// live[idx]'s shrinker: not bc->lock's, as the lists are - the shrinker
/// runs without it.
#[placed(FsBtreeCache.shrinkers[], index = idx: u32)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct BtreeCacheShrinker {
    pub(crate) shrink: Shrinker<Self>,
}

/// bc->lock's: the live lists - unpinned and pinned - the freeable and freed
/// lists, the counts, and the window of nodes pinned.
#[derive(MaybeZeroable)]
pub struct BtreeCacheLists {
    pub live: [BtreeCacheList; 2],
    pub freeable: BtreeNodeList,
    pub freed_pcpu: BtreeNodeList,
    pub freed_nonpcpu: BtreeNodeList,

    pub nr_structs: [usize; 2],

    pub nr_vmalloc: usize,
    pub nr_by_btree: EnumArray<Btree, BtreeCacheLiveNr>,

    pub pinned_nodes_start: Bbpos,
    pub pinned_nodes_end: Bbpos,
    /* the btrees pinned: [0] to their leaves, [1] to their interior nodes */
    pub pinned_nodes_mask: [crate::Btrees; 2],

    /* shrinker stats */
    pub nr_freed: usize,
    pub nr_requested: usize,
    pub not_freed: EnumArray<BtreeCacheNotFreedReason, u64>,
}

/// bc->lock: its holder never enters reclaim, which would take it again
/// through the node cache's shrinker. NOIO too, for the kernel's own
/// allocations, which don't know NORECLAIM.
pub(crate) type BtreeCacheMutex = Memalloc<Mutex, { PF_MEMALLOC_NOIO | PF_MEMALLOC_NORECLAIM | PF_MEMALLOC_NOWARN }>;

/// bc->lock, held.
pub type BtreeCacheGuard<'a> =
    ExclusiveGuard<'a, BtreeCacheMutex, BtreeCacheLists, BtreeCacheLive, Exclusive, BtreeCacheLockAt>;

/// bc->lock's place, for what it covers to name.
pub type BtreeCacheLockAt = crate::at!(FsBtreeCache.lock);

/// A live list's nodes, clean and dirty: changed with its list, read
/// without bc->lock - the shrinker's count, the write throttle.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct BtreeCacheLiveNr {
    pub nr_clean: usize,
    pub nr_dirty: usize,
}

#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct BtreeCacheLive {
    pub live_nr: [BtreeCacheLiveNr; 2],
    /* read by the shrinker's count and the allocator, without bc->lock */
    pub nr_freeable: usize,
    pub nr_reserve: usize,
}

impl BtreeCacheLivePeek {
    pub fn nr_live(&self) -> usize {
        self.live_nr.iter().map(|l| l.nr_clean.get() + l.nr_dirty.get()).sum()
    }

    pub fn nr_dirty(&self) -> usize {
        self.live_nr.iter().map(|l| l.nr_dirty.get()).sum()
    }
}

#[placed(FsBtree.cache)]
#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsBtreeCache {
    #[pin]
    #[init(crate::new_lock!(<- BtreeRoots::init(), ::pin_init::zeroed(), "FsBtreeCache::roots"))]
    pub roots: Locked<Mutex, BtreeRoots, BtreeRootsLive>,

    #[pin]
    #[init(::pin_init::init_zeroed())]
    pub(crate) table: NodeTable,
    /*
     * We never free a struct btree, except on shutdown - we just put it on
     * the btree_cache_freed list and reuse it later. This simplifies the
     * code, and it doesn't cost us much memory as the memory usage is
     * dominated by buffers that hold the actual btree node data and those
     * can be freed - and the number of struct btrees allocated is
     * effectively bounded.
     *
     * btree_cache_freeable effectively is a small cache - we use it because
     * high order page allocations can be rather expensive, and it's quite
     * common to delete and allocate btree nodes in quick succession. It
     * should never grow past ~2-3 nodes in practice.
     */
    #[pin]
    #[init(crate::new_lock!(<- ::pin_init::init_zeroed(), ::pin_init::zeroed(), "FsBtreeCache::lock"))]
    pub lock: Placed<Locked<BtreeCacheMutex, BtreeCacheLists, BtreeCacheLive>, BtreeCacheLockAt>,
    #[pin]
    pub shrinkers: [BtreeCacheShrinker; 2],

    /*
     * Every struct btree the cache has, whatever its state: to walk them all
     * without bc->lock. A node keeps its slot until it's freed, at exit, so a
     * walk can drop RCU and pick up from where it was. Node scan's buffers
     * aren't the cache's, and are freed while we run: they're not on it.
     */
    #[pin]
    #[init(crate::errcode::init_or(FastList::new(), Errcode::ENOMEM_fs_btree_cache_init))]
    pub nodes: FastList<BtreeNode>,

    /*
     * Node writes from node_write() till done - key updated, the node clean
     * - and of them, those with their IO in flight: BTREE_WRITE_IO_LIMIT's
     */
    #[pin]
    #[init(AtomicIsize::new(0))]
    pub writes_in_flight: AtomicIsize,
    pub write_ios_in_flight: AtomicIsize,
    /*
     * Nodes BTREE_NODE_dirty: with updates no write has taken - a write in
     * flight or not, as an update in a node being written dirties it again
     */
    pub nr_unwritten: AtomicIsize,
    pub nr_in_flight_wait: EventCount,
    pub __should_throttle_align: CacheAligned,
    pub should_throttle: AtomicBool,

    /*
     * Times the allocator hit the memory-pressure self reclaim path:
     * journal replay watches for this going nonzero to switch off the
     * sorted-order fastpath, which holds every journal pin until replay
     * finishes - pins must be released for reclaim to clean btree nodes.
     */
    #[pin]
    #[init(AtomicIsize::new(0))]
    pub nr_self_reclaim: AtomicIsize,

    /*
     * If we need to allocate memory for a new btree node and that
     * allocation fails, we can cannibalize another node in the btree cache
     * to satisfy the allocation - lock to guarantee only one thread does
     * this at a time:
     */
    #[pin]
    #[init(AtomicThreadId::none())]
    pub alloc_lock: AtomicThreadId,
    #[pin]
    #[init(EventCount::new())]
    pub alloc_wait: EventCount,
}

/*
 * Sidecar cache: when a btree node is evicted (transitioned out of the in-cache
 * hash table) we stash its live_u64s here, keyed by btree_ptr_hash_val. The
 * merge gate uses this as a cheap "what would be the combined size?" estimate
 * for siblings that aren't currently in cache, before paying for a real read.
 *
 * Fixed-size, no chaining: insert overwrites whatever's in the slot. Lookup
 * verifies the stored hash matches the request; collisions naturally degrade
 * to "no info" and the caller falls back to reading the sibling. Sized at
 * ~capacity/1000/btree_node_size entries, which keeps memory tiny.
 */
pub struct BtreeEvictedSize {
    /* a power of 2 of them; none until btree_init_rw() */
    pub entries: SetOnce<Box<[AtomicU64]>>,
}

pub const BTREE_EVICTED_SIZE_HASH_BITS: u32 = 48;
pub const BTREE_EVICTED_SIZE_HASH_MASK: u64 = (1 << BTREE_EVICTED_SIZE_HASH_BITS) - 1;


impl BtreeEvictedSize {
    fn pack(hash: u64, live_u64s: u16) -> u64 {
        ((hash & BTREE_EVICTED_SIZE_HASH_MASK) << 16) | u64::from(live_u64s)
    }

    fn slot(&self, hash: u64) -> Option<&AtomicU64> {
        let t = self.entries.as_ref()?;
        Some(&t[hash as usize & (t.len() - 1)])
    }

    /// An evicted node's live u64s, by its pointer's hash.
    pub fn record(&self, hash: u64, live_u64s: u16) {
        if let Some(e) = self.slot(hash) {
            e.store(Self::pack(hash, live_u64s), Relaxed);
        }
    }

    /// The live u64s recorded for @hash, if its slot still has them.
    pub fn lookup(&self, hash: u64) -> Option<u16> {
        let entry = self.slot(hash)?.load(Relaxed);
        ((entry >> 16) == (hash & BTREE_EVICTED_SIZE_HASH_MASK)).then_some(entry as u16)
    }

    /// The table for @fs, sized by its capacity: for btree_init_rw(). Made
    /// once - read meanwhile, by evictions, as none.
    pub fn alloc(&self, fs: &Fs) -> Result<(), BchError> {
        /*
         * 128K-entry floor (1 MiB), then add one bit (double the table) for
         * each four doublings of the maximum possible btree node count above
         * 4M nodes (~1 TiB at 256K nodes). Keeps the table modest on huge
         * filesystems: 1 TiB → 1 MiB, 1 PiB → 4 MiB, 256 PiB → 16 MiB.
         */
        let max_nodes = fs.capacity.capacity.get() / u64::from(fs.opts.btree_node_size.get() >> 9).max(1);
        let mut bits = 17;
        if max_nodes > 1 << 22 {
            bits += (max_nodes.ilog2() - 22) / 4;
        }
        let nr = 1usize << bits;

        let Ok(entries) = Box::try_new_zeroed_slice_in(nr, Global) else {
            return fs.throw(Errcode::ENOMEM_fs_other_alloc);
        };
        // an AtomicU64 may be zero
        self.entries.populate(unsafe { entries.assume_init() });
        Ok(())
    }
}

/// A node pointer's identity in the node cache - a v2's seq, a v1's first
/// pointer - read as C reads it, the bytes as they are: btree_ptr_hash_val().
/// 0 for a v1 with no pointer - only a fake root's key, whose node's identity
/// is its btree's: node_hash_val().
pub fn btree_ptr_hash_val<V: ?Sized + BkeyVal>(k: BkeySC<'_, V>) -> u64 {
    let offset = match k.k.key_type() {
        BkeyType::btree_ptr    => 0,
        BkeyType::btree_ptr_v2 => offset_of!(BtreePtrV2, repr.seq),
        _ => return 0,
    };
    k.val_bytes().get(offset..offset + 8)
        .map_or(0, |b| u64::from_ne_bytes(b.try_into().expect("8 bytes")))
}

/// A node's identity in the node cache: its key's - or for a fake root,
/// whose key points nowhere, its btree's, past any a real pointer's could be.
pub fn node_hash_val(b: &BtreeNode) -> u64 {
    if b.flags.fake(Relaxed) {
        u64::MAX - u64::from(b.c.btree_id.get())
    } else {
        btree_ptr_hash_val(BkeySC::from(&*b.key_peek()))
    }
}

pub const BTREE_WRITE_IO_LIMIT: u32 = 64;

impl FsBtreeCache {
    pub fn update_throttle(&self) {
        let (live, dirty) = (self.lock.nr_live(), self.lock.nr_dirty());
        let throttle = self.write_ios_in_flight.load(Relaxed) > BTREE_WRITE_IO_LIMIT as isize ||
            (live != 0 && dirty > live * 3 / 4);

        if throttle != self.should_throttle.load(Relaxed) {
            self.should_throttle.store(throttle, Relaxed);
            /* what's throttled waits on node writes, and reclaim starts them */
            if throttle {
                self.container().container().journal.reclaim_kick();
            }
        }
    }

    pub fn mostly_dirty(&self) -> bool {
        self.lock.nr_dirty() * 2 > self.lock.nr_live()
    }

    /// Node writes caught up with, after should_throttle: what a throttled
    /// update waits on nr_in_flight_wait for.
    pub fn writes_caught_up(&self) -> bool {
        self.write_ios_in_flight.load(Relaxed) < (BTREE_WRITE_IO_LIMIT * 3 / 4) as isize &&
            !self.should_throttle.load(Relaxed)
    }

    /// Ask the shrinker to free @nr nodes, as memory pressure would. Not
    /// under bc->lock: the scan takes it.
    pub fn shrink(&self, nr: usize) {
        let _ = self.shrinkers[0].scan(nr);
    }
}

impl BtreeNode {
    /// The hashed (live) cache state derived from b's flag bits. A node
    /// belongs on live[].dirty whenever there's pending work - either
    /// BTREE_NODE_dirty (needs a write) or BTREE_NODE_write_in_flight (one is
    /// outstanding); otherwise it belongs on live[].clean.
    ///
    /// Use this anywhere you need to compute the right cache_state from the
    /// current bits - passing it to transition_state_locked() is a no-op when
    /// the node is already in the right state, so callers don't need "do we
    /// need to transition?" conditionals.
    pub fn live_state(&self) -> BtreeNodeCacheState {
        let f = self.flags.load(Relaxed);
        if f.dirty() || f.write_in_flight() {
            BtreeNodeCacheState::DIRTY
        } else {
            BtreeNodeCacheState::CLEAN
        }
    }
}

impl BtreeNode {
    pub fn wait_on_flag(&self, flag: fn(&BtreeNodeFlags) -> bool) {
        let Ok(()) = self.flags.wait_until(Sleep::UNINTERRUPTIBLE.io(), |f| !flag(&f));
    }
}

impl Fs {
    /// Bytes of btree nodes cached.
    pub fn btree_cache_size(&self) -> u64 {
        let bc = &self.btree.cache;
        (bc.lock.nr_live() * self.opts.btree_node_size.get() as usize) as u64
    }
}

// ── The cannibalize lock ─────────────────────────────────────────────────

/*
 * We can only have one thread cannibalizing other cached btree nodes at a time,
 * or we'll deadlock. We use an open coded mutex to ensure that, which a
 * cannibalize_bucket() will take. This means every time we unlock the root of
 * the btree, we need to release this lock if we have it held.
 */
impl BtreeTrans<'_> {
    /// The cannibalize lock, this thread's - or, held by another,
    /// btree_cache_cannibalize_lock_blocked if @blocking: the caller drops its
    /// btree locks, then waits on alloc_wait from a snapshot taken before
    /// this. Not @blocking, ENOMEM_btree_cache_cannibalize_lock.
    pub fn btree_cache_cannibalize_trylock(&self, blocking: bool) -> Result<(), BchError> {
        let fs = self.fs();

        if fs.btree.cache.alloc_lock.try_take() {
            self.set_btree_cache_cannibalize_locked(true);
            fs.event_inc_trace(events::btree_cache_cannibalize_lock, |out| prt!(out, "{}", self.fn_name()));
            Ok(())
        } else {
            fs.event_inc_trace(events::btree_cache_cannibalize_lock_fail, |out| prt!(out, "{}", self.fn_name()));
            fs.throw(if blocking {
                Errcode::btree_cache_cannibalize_lock_blocked
            } else {
                Errcode::ENOMEM_btree_cache_cannibalize_lock
            })
        }
    }

    /// The cannibalize lock, waited for: with no btree locks held.
    pub fn btree_cache_cannibalize_lock(&self) {
        let wait = &self.fs().btree.cache.alloc_wait;
        loop {
            let seen = wait.snapshot();
            if self.btree_cache_cannibalize_trylock(true).is_ok() {
                return;
            }
            let Ok(()) = wait.wait(seen, Sleep::UNINTERRUPTIBLE);
        }
    }

    pub fn btree_cache_cannibalize_unlock(&self) {
        let fs = self.fs();
        let bc = &fs.btree.cache;

        if bc.alloc_lock.is_current() {
            fs.event_inc_trace(events::btree_cache_cannibalize_unlock, |out| prt!(out, "{}", self.fn_name()));
            // before the wake: a waiter whose snapshot sees it sees the lock free
            bc.alloc_lock.clear();
            bc.alloc_wait.wake();
        }
        self.set_btree_cache_cannibalize_locked(false);
    }
}

// ── The shrinkers ────────────────────────────────────────────────────────

/// What a node costs to recreate, by live list: a pinned one, 4x.
const SEEKS_MULT: [i32; 2] = [1, 4];

/// Nodes a scan is asked for at once: one, so kswapd's lightest pass - priority
/// 12, a node cache of a few thousand nodes getting a scan of under two - still
/// scans it.
const SCAN_BATCH: usize = 1;

impl Shrink for BtreeCacheShrinker {
    fn shrinker(&self) -> &Shrinker<Self> {
        &self.shrink
    }

    fn count(&self) -> usize {
        self.container().container().container().btree_cache_count(self.idx.get() as usize)
    }

    fn scan(&self, nr: usize) -> Option<usize> {
        self.container().container().container().btree_cache_scan(self.idx.get() as usize, nr)
    }

    fn object_bytes(&self) -> usize {
        self.container().container().container().opts.btree_node_size.get() as usize
    }
}

impl PlacedDrop for BtreeCacheShrinker {
    unsafe fn placed_drop(&self) {
        unsafe { self.shrink.unregister() }
    }
}

impl FsBtreeCache {
    pub fn shrinkers_register(&self, fs: &Fs) -> Result<(), BchError> {
        let seeks = i32::from(fs.opts.btree_cache_shrinker_seeks.get());
        let lists = ["btree_cache", "btree_cache-pinned"].into_iter().zip(SEEKS_MULT);
        for (s, (list, mult)) in self.shrinkers.iter().zip(lists) {
            let mut name = Printbuf::new();
            prt!(&mut name, "{}-{list}", fs.name().to_str().unwrap_or("?"));
            Shrinker::register(s, name.as_c_str(), seeks * mult, SCAN_BATCH)
                .map_err(|_| fs.err(Errcode::ENOMEM_fs_btree_cache_init))?;
        }
        Ok(())
    }

    pub fn set_shrinker_seeks(&self, seeks: i32) {
        for (s, mult) in self.shrinkers.iter().zip(SEEKS_MULT) {
            s.shrink.set_seeks(seeks * mult);
        }
    }
}

impl Fs {
    pub fn recalc_btree_reserve(&self) {
        let mut reserve = 16;

        if self.btree_id_root(0).is_none() {
            reserve += 8;
        }

        for i in 0..self.btree_id_nr_alive() {
            if let Some(b) = self.btree_id_root(i) {
                reserve += usize::from(b.c.level.get()).min(1) * 8;
            }
        }

        self.btree.cache.lock.lock().published().nr_reserve.set(reserve);
    }
}

// ── Text ─────────────────────────────────────────────────────────────────

pub fn btree_id_level_to_text(out: &mut Printbuf, btree: Btree, level: u32) {
    prt!(out, "btree={btree} level={level}");
}

pub fn btree_pos_to_text(out: &mut Printbuf, fs: &Fs, btree: Btree, level: u32, k: BkeySC<'_>) {
    prt!(out, "{btree} level {level}/");
    let root = fs.btree.cache.roots.roots_b.get(btree.0 as usize).map_or(0, |r| r.get());
    if root != 0 {
        prt!(out, "{}", root & ((1 << BTREE_ROOT_LEVEL_BITS) - 1));
    } else {
        prt!(out, "(unknown)");
    }
    out.newline();

    bkey_val_to_text(out, Some(fs), k);
}

pub fn btree_node_pos_to_text(out: &mut Printbuf, fs: &Fs, b: &BtreeNode) {
    let k = b.key_peek();
    btree_pos_to_text(out, fs, b.c.btree(), b.c.level.get().into(), BkeySC::from(&*k))
}

#[cold]
pub fn btree_node_to_text(out: &mut Printbuf, fs: &Fs, keys: &NodeContentsView<'_>) {
    let (b, contents) = (keys.node(), keys.contents());
    let mut stats = BsetStats::default();
    keys.btree_keys_stats(&mut stats);

    let data = keys.header();
    prt!(out, "l {} {} - {}:\n", b.c.level.get(), data.min_key, data.max_key);
    prt!(out, "    ptrs: ");
    val_to_text(out, Some(fs), BkeySC::from(b.key(contents)));
    out.newline();

    prt!(out, "    format: ");
    contents.format.to_text(out);

    let nr = &contents.nr;
    prt!(out, "    unpack fn len: {}\n", contents.unpack_fn_len);
    prt!(out, "    bytes used {}/{} ({}% full)\n",
         usize::from(nr.live_u64s) * size_of::<u64>(),
         b.buf_bytes() - size_of::<Head<BtreeNodeFirstEntry>>(),
         usize::from(nr.live_u64s) * 100 / fs.btree_max_u64s());
    prt!(out, "    sib u64s: {}, {} (merge threshold {})\n",
         contents.sib_u64s[0].get(), contents.sib_u64s[1].get(), fs.btree.foreground_merge_threshold);
    prt!(out, "    nr packed keys {}\n", nr.packed_keys);
    prt!(out, "    nr unpacked keys {}\n", nr.unpacked_keys);
    prt!(out, "    floats {}\n", stats.floats);
    prt!(out, "    failed unpacked {}\n", stats.failed);
}

fn nodes_size(fs: &Fs, nr: usize) -> HumanReadable {
    HumanReadable(nr as u64 * u64::from(fs.opts.btree_node_size.get()))
}

fn prt_btree_cache_line(out: &mut Printbuf, fs: &Fs, label: impl Display, nr: usize) {
    prt!(out, "{label}\t{} ({nr})\n", nodes_size(fs, nr));
}

impl ToText for FsBtreeCache {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        let fs = self.container().container();
        // racy: read without bc->lock
        let l = unsafe { &*self.lock.data_ptr() };
        let live = &self.lock.live_nr;

        if out.nr_tabstops() == 0 {
            out.tabstop_push(32);
            out.tabstop_push(20);
            out.tabstop_push(20);
        }

        prt_btree_cache_line(out, fs, "live:",      live[0].nr_clean.get() + live[0].nr_dirty.get());
        prt_btree_cache_line(out, fs, "pinned:",    live[1].nr_clean.get() + live[1].nr_dirty.get());
        prt_btree_cache_line(out, fs, "vmalloc:",   l.nr_vmalloc);
        prt_btree_cache_line(out, fs, "reserve:",   self.lock.nr_reserve.get());
        prt_btree_cache_line(out, fs, "freeable:",  self.lock.nr_freeable.get());
        prt_btree_cache_line(out, fs, "dirty:",     live[0].nr_dirty.get() + live[1].nr_dirty.get());
        prt_btree_cache_line(out, fs, "writes in flight:", self.writes_in_flight.load(Relaxed) as usize);
        prt_btree_cache_line(out, fs, "write IO in flight:", self.write_ios_in_flight.load(Relaxed) as usize);
        prt_btree_cache_line(out, fs, "unwritten:", self.nr_unwritten.load(Relaxed) as usize);
        prt!(out, "cannibalize lock:\t{}\n", if self.alloc_lock.get().is_none() { "not held" } else { "held" });
        out.newline();

        prt!(out, "btree\tcached\rdirty\r\n");
        for (id, nr) in l.nr_by_btree.iter() {
            let live = nr.nr_clean + nr.nr_dirty;
            prt!(out, "{id}\t{} ({live})\r{} ({})\r\n",
                 nodes_size(fs, live), nodes_size(fs, nr.nr_dirty), nr.nr_dirty);
        }

        out.newline();
        prt!(out, "counters since mount:\n");
        prt!(out, "requested:\t{}\n", l.nr_requested);
        prt!(out, "freed:\t{}\n", l.nr_freed);
        prt!(out, "self reclaim:\t{}\n", self.nr_self_reclaim.load(Relaxed));
        prt!(out, "not freed:\n");
        l.not_freed.to_text(&mut out.indent(2));
    }
}

// ── For init.c ───────────────────────────────────────────────────────────

