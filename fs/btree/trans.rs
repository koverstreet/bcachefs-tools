// SPDX-License-Identifier: GPL-2.0

//! The transaction: btree_trans!() and TransGuard, which own one from get to
//! put; beginning again, its memory, and restarts; the filesystem's list of
//! them, and their names.
//!
//! A transaction's memory is reserved at get: what its function's
//! transactions mostly need - mem_prealloc, doubled while more than 2% of
//! them restart for room, halved while under 1% would at half the size. A
//! high water mark would make every transaction pay for one outlier; this way
//! the outlier pays a restart. Each CPU counts a function's transactions as
//! they're put, by whether their biggest attempt (mem_peak) would have fit in
//! half of mem_prealloc - TransMemCounts.
//!
//! Growing is decided at each restart for room: the transactions since the
//! last one, summed over the CPUs, go into a moving average
//! (mem_restart_avg, in eighths, each new interval weighted 1/8), and under
//! MEM_RESTART_AVG_GROW - more than 2% restarting - mem_prealloc doubles and
//! the average starts over at MEM_RESTART_AVG_START. A single outlier moves
//! it an eighth of the way. Shrinking is checked on a CPU's every
//! MEM_SHRINK_CHECK transactions of the function, against the sums at the
//! last check (mem_shrink_at).
//!
//! TransAlloc allocates from the attempt's memory, a bump allocator: a free
//! is nothing, and a grow is in place if what grows is the last thing
//! allocated, else a new allocation. What it can't allocate is the restart
//! that grows the memory - its Exhausted - so a key growing in it returns
//! that restart, not a NoRoom.

use core::alloc::Layout;
use core::convert::Infallible;
use core::cell::Cell;
use core::mem::{offset_of, MaybeUninit};
use core::ops::ControlFlow;
use core::ptr::{self, NonNull};
use core::pin::pin;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use crate::alloc::buckets::FsUsageBase;
use crate::btree::bkey::{bkey_val_to_text, BkeyI, BkeySC};
use crate::btree::node::NodeKey;
use crate::btree::path::{table_arrays, trans_paths_exit, trans_paths_init, BTREE_ITER_INITIAL,
    BtreePath, BtreeTransPaths, PathIdx, Paths};
use crate::btree::trans_attempt::AttemptKey;
use crate::btree::update::{BtreeInsertEntry, BtreeTransSubbuf, CommitHook};
use crate::btree::FsBtree;
use crate::c::rcu_head;
use crate::data_structures::list::ListLinks;
use crate::data_structures::ref_cell::RefCell;
use bitvec::slice::BitSlice;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{Bpos, Btree, JsetEntry};
use crate::fs::{Fs, FsFlag};
use crate::journal::journal::JournalFlag;
use crate::journal::validate::journal_entry_to_text;
use crate::locking::seqmutex::Seqmutex;
use crate::locking::six::SixLockWaiter;
use crate::locking::{Locked, MemallocFlags, Mutex};
use crate::os::kernel::{cond_resched, prefetch, unlikely, LiveThread, SetOnce};
use crate::os::percpu::{Counters, CpuGuard, PerCpu};
use crate::os::sched;
use crate::os::time::{Coarse, Duration, Instant, Local};
use crate::types::bits_to_longs;
use crate::util::alloc::{charges_itself, flags, init_at, Alloc, AllocError, AllocFor, AllocGfp, Allocator, Box, Global,
    Vec};
#[cfg(CONFIG_BCACHEFS_DEBUG)]
use crate::util::backtrace::prt_backtrace;
use crate::util::backtrace::{prt_symbol, prt_thread_backtrace};
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, StartList, WaitLlist, WaitLlistCompletion};
use crate::util::ffi::Opaque;
use crate::util::log::Log;
use crate::util::mempool::Mempool;
use crate::util::place::{self, Placed};
use crate::util::rcu::{self, Srcu};
use crate::util::refcount::{AtomicRef, RefGuard, TryRefcount, WaitableRef};
use crate::util::time_stats::{TimeStats, TimeStatsArray};
use crate::util::vstructs::Validated;
use crate::util::{Printbuf, ToText};
use crate::{new_lock, prt};
use cstruct_macros::{bitfield, placed, BitfieldMembers, Fields, Init, MaybeZeroable, Publish, TypeInfo};
use pin_init::pin_data;

pub const BTREE_TRANS_MEM_MAX: u32 = 1 << 18;

const MEM_PREALLOC_MIN: u32 = 1 << 10;
const MEM_RESTART_AVG_START: u32 = 256;
const MEM_RESTART_AVG_GROW: u32 = 50;
const MEM_SHRINK_CHECK: u32 = 1 << 16;

pub const BTREE_TRANS_MAX_LOCK_HOLD_TIME: Duration<Local> = Duration::from_millis(1);

#[derive(Clone, Copy, Default, MaybeZeroable)]
pub struct TransKmallocTrace {
    pub bytes: usize,
    pub stack: [usize; 12],
}

/// The transaction's memory: a buffer each attempt bump-allocates from, from
/// its start - what it hands out is in use, by reference - so it's replaced
/// only by begin, when nothing it handed out is used again.
#[derive(Default)]
pub struct TransMem {
    pub(crate) buf:                    Option<Box<[MaybeUninit<u64>]>>,
    /* bytes: what the next begin grows it to, restarted for room */
    pub(crate) realloc_bytes_required: u32,
    /* a mempool element: the pool's to have back */
    pub(crate) used_mempool:           bool,
}

#[bitfield(u64)]
pub struct BtreeTransBits {
    locked:                         bool,
    migrate_disabled:               bool,
    write_locked:                   bool,
    srcu_held:                      bool,
    /*
     * IO was submitted under the srcu read lock (submit_bio() can block for
     * an unbounded time): suppress the next bch2_trans_unlock_long() "held
     * too long" warning. Scoped to one locked attempt — cleared on relock /
     * bch2_trans_begin().
     */
    srcu_io_submitted:              bool,
    btree_cache_cannibalize_locked: bool,
    pf_memalloc_noio:               bool,
    in_traverse_all:                bool,
    paths_sorted:                   bool,
    memory_allocation_failure:      bool,
    journal_transaction_names:      bool,
    journal_replay_not_finished:    bool,
    pub(self) notrace_relock_fail:  bool,
    /*
     * Exempt bch2_trans_begin() from the dropped-updates warning. Set
     * around a nested transaction - one that grabs trans->restart_count,
     * does work whose inner commits discard the outer's queued updates, and
     * returns trans_was_restarted() (e.g. fsck counting i_sectors, which
     * spans too many extents to be a single transaction). The begin can't
     * see the restart that's about to be returned, so the caller vouches
     * for it here. Set it with a TransMayDropUpdates, which restores it
     * when dropped.
     */
    begin_may_drop_updates:         bool,
    has_interior_updates:           bool,
    /* Rust's: the path table is borrowed (btree/path.rs's Paths) */
    paths_borrowed:                 bool,
    /* Rust's: the attempt scopes open, a loop's or a driver's; whether the
     * current attempt is usable - begun, not since ended; and whether it was
     * ended by a scope nested in it closing */
    #[bits(8)] attempt_scopes:      u8,
    attempt_live:                   bool,
    attempt_ended_nested:           bool,
    backoff_pending:                bool,
    #[bits(5)] __pad27:             u8,
    #[bits(16, from = BchError::opt_from_bits, into = BchError::opt_into_bits)]
    pub restarted: Option<BchError>,
    __pad:                          u16,
}

/*
 * Transaction context for btree operations.
 *
 * Holds iterators/paths, pending updates, locks, and a memory arena for a
 * single logical btree operation.  On lock contention or memory pressure,
 * the transaction restarts: releases all locks, resets state, and retries
 * (via lockrestart_do() or similar retry loops).
 *
 *  - mem/mem_top: bump allocator, invalidated on every restart
 *  - Paths kept sorted in lock order to prevent deadlocks
 *  - SRCU read lock protects btree node memory from being freed;
 *    released periodically to avoid stalling reclaim
 */
#[repr(C)]
#[derive(MaybeZeroable, BitfieldMembers, Fields)]
pub struct BtreeTrans<'f> {
    pub c: &'f Fs,

    /* bump allocator, invalidated on transaction restart */
    pub mem: RefCell<TransMem>,

    /* the path table, by its paths: TableLayout has the rest around them */
    pub paths: Cell<*mut BtreePath>,

    pub nr_sorted: Cell<PathIdx>,
    pub nr_paths: Cell<PathIdx>,
    pub nr_paths_max: Cell<PathIdx>,
    pub nr_updates: Cell<PathIdx>,
    pub shard_cpu: Cell<i16>,
    pub fn_idx: Cell<u8>,
    #[members]
    pub bits: Cell<BtreeTransBits>,
    pub restart_count: Cell<u32>,
    /* Rust's: the current attempt's restart_count, as it began - or as
     * restarts_handled() took it */
    pub(in crate::btree) attempt_restart_count: Cell<u32>,
    /* Rust's: the current attempt's memory - mem's buffer, as its begin set
     * it - and how much of it the attempt has handed out; and the most an
     * earlier attempt did, in u64s */
    attempt_mem:     Cell<*mut [MaybeUninit<u64>]>,
    attempt_mem_top: Cell<u32>,
    mem_peak:        Cell<u32>,
    #[cfg(CONFIG_BCACHEFS_INJECT_TRANSACTION_RESTARTS)]
    pub restart_count_this_trans: Cell<u32>,
    /*
     * Incremented on every successful (non-empty) commit; for detecting
     * that cached state derived from btree reads may be stale:
     */
    pub commit_count: Cell<u32>,

    pub last_begin_time: Cell<Instant<Local>>,
    pub locked_since: Cell<Instant<Local>>,
    pub last_begin_ip: Cell<usize>,
    pub last_restarted_ip: Cell<usize>,
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    pub last_restarted_trace: Cell<Vec<usize>>,
    pub last_unlock_ip: Cell<usize>,
    pub srcu_lock_time: Cell<Instant<Coarse>>,
    pub srcu_idx: Cell<i32>,
    pub locking_root_id: Cell<Btree>,

    /*
     * Snapshot of the node's hash_val at lock-attempt time, used by
     * six_check_for_deadlock() to detect that the node identity
     * rotated while we were about to sleep on it. 0 for cached entries.
     */
    pub locking_hash_val: Cell<u64>,
    pub(crate) progress: WaitLlist,
    pub locking_wait: TransWaiter<'f>,

    pub queued_writes: StartList,

    /* update path: */
    pub journal_entries: BtreeTransSubbuf<JsetEntry<Validated>>,
    pub accounting: BtreeTransSubbuf<BkeyI>,
    pub hooks: Cell<Vec<CommitHook>>,

    pub journal_res_seq: Cell<u64>,
    /*
     * Input for BCH_TRANS_COMMIT_no_journal_res: with no reservation to
     * derive a seq from, the caller names the journal entry the btree node
     * write has to pin.
     */
    pub journal_seq_to_pin: Cell<u64>,

    pub fs_usage_delta: Cell<FsUsageBase>,

    pub journal_u64s: Cell<u32>,
    pub extra_journal_u64s: Cell<u32>,

    /*
     * Space a trigger needs on top of @disk_res, charged at commit.
     * Charge sites may disagree on the count, so keep the max: erring
     * high only over-reserves.
     */
    pub extra_disk_res: Cell<u64>,
    pub extra_disk_res_replicas: Cell<u8>,

    pub(crate) btree_path_down: RefCell<NodeKey>,

    #[cfg(CONFIG_DEBUG_LOCK_ALLOC)]
    pub dep_map: crate::locking::LockdepMap,
    /* Entries before this are zeroed out on every bch2_trans_get() call */

    pub list: ListLinks,
    pub ref_: crate::util::refcount::AtomicRef<()>,
    pub(crate) backoff: Cell<Option<Backoff>>,
    pub rcu: rcu_head,

    /* the first path table: Paths borrows into it */
    pub _paths_allocated: Opaque<[usize; bits_to_longs(BTREE_ITER_INITIAL as usize)]>,
    pub trans_paths: Opaque<BtreeTransPaths>,
    pub _paths: Opaque<[BtreePath; BTREE_ITER_INITIAL as usize]>,
    pub _sorted: Opaque<[PathIdx; BTREE_ITER_INITIAL as usize + 4]>,
    pub _updates: Opaque<[BtreeInsertEntry; BTREE_ITER_INITIAL as usize]>,

    /*
     * Kept from one get to the next, and freed as it's retired: the
     * allocations of the attempt begun at kmalloc_trace_begin_time, which
     * begin doesn't have to clear.
     */
    pub trans_kmalloc_trace: Cell<Vec<TransKmallocTrace>>,
    pub kmalloc_trace_begin_time: Cell<Instant<Local>>,
}

/// A transaction's waiter, placed in it: what waits on a node's lock.
pub type TransWaiter<'f> = Placed<SixLockWaiter, TransWaiterAt<'f>>;
pub type TransWaiterAt<'f> = crate::at!(BtreeTrans<'f>.locking_wait);

impl BtreeTrans<'_> {
    pub fn notrace_relock_fail(&self) -> bool {
        self.bits.get().notrace_relock_fail()
    }

    /// Relock failures after IO it submitted are expected, not counted.
    pub fn set_notrace_relock_fail(&self) {
        self.bits.set(self.bits.get().with_notrace_relock_fail(true))
    }

    /// For the next attempt: begin()'s, after a restart.
    pub fn clear_notrace_relock_fail(&self) {
        self.bits.set(self.bits.get().with_notrace_relock_fail(false))
    }
}

#[derive(Clone, Copy, MaybeZeroable)]
pub struct BtreeTransBuf {
    pub trans: *mut BtreeTrans<'static>,
}

/// A transaction function's stats' lock's: what's kept of its biggest - its
/// memory's allocations, and its paths, as text.
#[derive(MaybeZeroable)]
pub struct TransStatsLocked {
    pub trans_kmalloc_trace: Vec<TransKmallocTrace>,
    pub max_paths_text: Printbuf,
    pub mem_shrink_at: TransMemCounts,
    pub mem_restart_at: u32,
    pub mem_restart_avg: u32,
}

/// Set under the lock, read without it - by btree_trans!(), sizing the
/// transaction it gets: its high water marks, and the memory it reserves.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct TransStatsMax {
    pub nr_max_paths: u32,
    pub max_mem: u32,
    pub mem_prealloc: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Counters)]
pub struct TransMemCounts {
    pub fit_half:  u32,
    pub over_half: u32,
}

impl TransMemCounts {
    fn nr(&self) -> u32 {
        self.fit_half.wrapping_add(self.over_half)
    }
}

#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct BtreeTransactionStats {
    #[pin]
    #[init(crate::new_lock!(<- ::pin_init::init_zeroed(), ::pin_init::zeroed(), "BtreeTransactionStats::lock"))]
    pub lock: Locked<Mutex, TransStatsLocked, TransStatsMax>,
    pub mem_restarts: AtomicU32,
}

pub const TRANSACTIONS_NR: u32 = 128;

#[placed(FsBtree.trans)]
#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsBtreeTrans {
    #[pin]
    /* the filesystem's transactions: zeroed, it's empty - List's first push sets it up */
    #[init(new_lock!(::pin_init::zeroed(), "FsBtreeTrans::list"))]
    pub list: Locked<Seqmutex, crate::btree::trans::TransList>,
    #[pin]
    #[init(Mempool::new(1))]
    pub pool: Mempool<BtreeTrans<'static>>,
    #[pin]
    #[init(Mempool::with_size(1, BTREE_TRANS_MEM_MAX as usize))]
    pub malloc_pool: Mempool<TransMem>,
    #[pin]
    #[init(PerCpu::alloc(), ENOMEM_fs_other_alloc)]
    pub bufs: PerCpu<BtreeTransBuf>,
    #[pin]
    #[init(PerCpu::alloc(), ENOMEM_fs_other_alloc)]
    pub mem_counts: PerCpu<[TransMemCounts; TRANSACTIONS_NR as usize]>,

    #[pin]
    #[init(crate::new_srcu!("btree_trans_barrier"))]
    pub barrier: Srcu,

    #[pin]
    #[init(::pin_init::pin_init_array_from_fn(|_| BtreeTransactionStats::init()))]
    pub stats: [BtreeTransactionStats; TRANSACTIONS_NR as usize],
    /* each transaction function's, as stats[] */
    #[pin]
    #[init(TimeStatsArray::new())]
    pub duration: TimeStatsArray<TimeStats, { TRANSACTIONS_NR as usize }>,
    #[pin]
    #[init(TimeStatsArray::new())]
    pub lock_hold_times: TimeStatsArray<TimeStats, { TRANSACTIONS_NR as usize }>,
    #[pin]
    #[init(TimeStatsArray::new())]
    pub lock_wait_times: TimeStatsArray<TimeStats, { TRANSACTIONS_NR as usize }>,

    #[pin]
    #[init(new_lock!(TransStatsJson { buf: Printbuf::new() }, "FsBtreeTrans::stats_json"))]
    pub stats_json: Locked<Mutex, TransStatsJson>,
}

/// The transaction stats as JSON, for sysfs: made at a read's offset 0, read
/// a page at a time after.
#[derive(MaybeZeroable)]
pub struct TransStatsJson {
    pub buf: Printbuf,
}

/// btree_trans!(fs): a transaction named for the function it's created in.
/// Transaction stats and lock contention are reported per function, under that
/// name; without it a transaction is "(unknown)".
///
/// XXX: C registers __func__ - a NUL-terminated string that lives forever - so
/// each call site carries a buffer to copy its name into. Clean this up once
/// enough is converted to key the stats on Rust's own names.
#[macro_export]
macro_rules! btree_trans {
    ($fs:expr) => {
        $crate::btree::trans::TransGuard::new_fn($fs, $crate::trans_fn_idx!())
    };
}

/// The index of the function this is expanded in, in TRANSACTION_FNS: its
/// name, registered by this call site's TransFnName on first use.
#[doc(hidden)]
#[macro_export]
macro_rules! trans_fn_idx {
    () => {{
        static FN: $crate::btree::trans::TransFnName = $crate::btree::trans::TransFnName::new();
        fn f() {}
        FN.idx(core::any::type_name_of_val(&f))
    }};
}

/// One btree_trans!() call site's index in TRANSACTION_FNS, once its name is
/// registered.
#[doc(hidden)]
pub struct TransFnName {
    idx:   AtomicU32,
    claim: AtomicBool,
}

impl Default for TransFnName {
    fn default() -> Self {
        Self::new()
    }
}

impl TransFnName {
    pub const fn new() -> Self {
        TransFnName {
            idx:   AtomicU32::new(0),
            claim: AtomicBool::new(false),
        }
    }

    /// This call site's index in TRANSACTION_FNS, registering the function
    /// @f_path names on first use: the type name of a fn item declared in it.
    /// 0 - "(unknown)" - while another thread is registering it, or if the
    /// table is full.
    pub fn idx(&self, f_path: &'static str) -> u32 {
        let idx = self.idx.load(Ordering::Acquire);
        if idx != 0 || self.claim.swap(true, Ordering::AcqRel) {
            return idx;
        }
        self.register(f_path)
    }

    #[cold]
    #[inline(never)]
    fn register(&self, f_path: &'static str) -> u32 {
        let mut name = f_path.strip_suffix("::f").unwrap_or(f_path);
        while let Some(n) = name.strip_suffix("::{{closure}}") {
            name = n;
        }
        let name = name.rsplit("::").next().unwrap_or(name);

        let idx = trans_get_fn_idx(name);
        self.idx.store(idx, Ordering::Release);
        idx
    }
}

impl<'f> BtreeTrans<'f> {
    /// A transaction C has, for Rust that C calls with one.
    ///
    /// # Safety
    /// @raw is a live transaction, for 'a, on a filesystem that lives for 'f.
    pub unsafe fn borrow_raw<'a>(raw: *mut BtreeTrans<'_>) -> &'a BtreeTrans<'f> {
        unsafe { &*raw.cast() }
    }

    /// How many times this transaction has committed: what's cached from the
    /// btree is stale once it moves on.
    pub fn commit_count(&self) -> u32 {
        self.commit_count.get()
    }

    /// The journal sequence number the commit in progress is going into: for
    /// atomic triggers, which run with the journal reservation held.
    pub fn journal_res_seq(&self) -> u64 {
        self.journal_res_seq.get()
    }

    /// The function that got it, for messages.
    pub fn fn_name(&self) -> &'static str {
        transaction_fn_name(self.fn_idx.get())
    }

    /// Journal space for keys a trigger adds in the commit's atomic phase,
    /// through the write buffer, reserved with the transaction's own.
    pub fn reserve_extra_journal_u64s(&self, u64s: u32) {
        self.extra_journal_u64s.set(self.extra_journal_u64s.get() + u64s)
    }

    /// begin()'s reset, before a restarted transaction's paths are traversed
    /// again: the new restart count. Inlined, so that last_begin_ip is the
    /// caller's address. Beginning is trans_attempt.rs's, which holds the key.
    #[inline(always)]
    pub(in crate::btree) fn begin_raw(&self, paths: &mut Paths<'_>, key: AttemptKey) -> u32 {
        let restart_count = self.begin_from(paths, crate::ret_ip!());
        self.mem_attempt_begin(key);
        restart_count
    }

    /// The key updates queued, without the path table borrowed: Paths::updates()
    /// is the way to them.
    ///
    /// # Safety
    /// Not held across anything that grows the path table or begins the
    /// transaction.
    pub(crate) unsafe fn updates_unguarded(&self) -> &[BtreeInsertEntry] {
        let (_, _, updates) = table_arrays(self.paths.get(), self.nr_paths.get().into());
        unsafe { core::slice::from_raw_parts(updates, self.nr_updates.get() as usize) }
    }

    /// Whether anything is queued for the next commit: key updates, journal
    /// entries or accounting.
    pub fn has_updates(&self) -> bool {
        self.nr_updates.get() != 0 ||
            !self.journal_entries.is_empty() ||
            !self.accounting.is_empty()
    }

    /// Drop everything queued for the next commit, as every commit and
    /// begin does.
    pub(crate) fn reset_updates(&self, paths: &mut Paths<'_>) {
        for i in 0..paths.updates().len() {
            let path = paths.updates()[i].path;
            self.path_put(paths, path, true);
        }

        self.nr_updates.set(0);
        // before begin empties the memory under them
        self.journal_entries.clear();
        self.accounting.clear();
        drop(self.hooks.take());
        self.extra_disk_res.set(0);
        self.extra_disk_res_replicas.set(0);
        self.extra_journal_u64s.set(0);
        self.set_has_interior_updates(false);
    }

    pub fn verify_not_restarted(&self, restart_count: u32) {
        if self.restart_count.get() != restart_count {
            self.restart_error(restart_count);
        }
    }

    pub fn restart_count(&self) -> u32 {
        self.restart_count.get()
    }

    /// For C, which has it by pointer.
    pub fn raw(&self) -> *mut BtreeTrans<'f> {
        ptr::from_ref(self).cast_mut()
    }

    /// The paths in use, by index - from 1: path 0 is never handed out.
    /// trans_for_each_path(): paths_allocated is read as it goes, as C reads
    /// it, so the loop may get and put paths.
    pub(crate) fn path_idxs(&self) -> impl Iterator<Item = PathIdx> + '_ {
        let mut idx = 1;
        core::iter::from_fn(move || {
            let i = self.next_path_idx(idx)?;
            idx = i + 1;
            Some(i)
        })
    }

    pub(crate) fn paths_allocated(&self) -> (&BitSlice, usize) {
        let nr = self.nr_paths.get() as usize;
        let (allocated, _, _) = table_arrays(self.paths.get(), nr);
        let words = unsafe { core::slice::from_raw_parts(allocated.cast::<usize>(), bits_to_longs(nr)) };
        (BitSlice::from_slice(words), nr)
    }

    #[inline]
    fn next_path_idx(&self, idx: PathIdx) -> Option<PathIdx> {
        self.paths_allocated().0.first_one_from(idx as usize).map(|i| i as PathIdx)
    }

    pub(crate) fn path_allocated(&self, idx: PathIdx) -> bool {
        self.paths_allocated().0.test(idx as usize)
    }

    /// How many paths are allocated - path 0, the sentinel, with them.
    pub(crate) fn nr_paths_allocated(&self) -> usize {
        self.paths_allocated().0.count_ones()
    }

    /// TransAttempt::restart(), for what C calls in the middle of an attempt
    /// without one: the lock paths.
    #[track_caller]
    pub(crate) fn restart(&self, error: Errcode) -> BchError {
        self.restart_ip(error, Self::restart as *const () as usize)
    }

    /// A panic, in debug builds, if the transaction's unlocked or in a
    /// restart: for what reads the nodes its paths hold.
    pub(crate) fn verify_not_unlocked_or_in_restart(&self) {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            if self.restarted().is_some() || !self.locked() {
                self.unlocked_or_in_restart_error()
            }
        }
    }

    pub fn fs_usage_delta_add(&self, d: FsUsageBase) {
        let mut v = self.fs_usage_delta.get();
        v.wrapping_add_assign(&d);
        self.fs_usage_delta.set(v);
    }

    pub(crate) fn fs(&self) -> &'f Fs {
        self.c
    }

    /// That a path of this transaction has @pos in @btree locked - as one an
    /// update went through stays, after its commit, until the transaction's
    /// unlocked. A panic if not, with debug_check_iterators on.
    pub fn assert_pos_locked(&self, btree: Btree, pos: Bpos) {
        if cfg!(CONFIG_BCACHEFS_DEBUG) && crate::debug::params::debug_check_iterators() {
            self.assert_pos_locked_now(&mut self.paths(), btree, pos)
        }
    }
}

// ── The filesystem's transactions: c->btree.trans.list ──────────────────────

pub(crate) type TransList = crate::list!(BtreeTrans<'static>, list);

/// Another thread's transaction's flags: its own thread changes them -
/// READ_ONCE().
pub(crate) fn foreign_bits(trans: &BtreeTrans<'_>) -> BtreeTransBits {
    unsafe { (&raw const trans.bits).cast::<BtreeTransBits>().read_volatile() }
}

/// A transaction off the list, kept live - its paths, its task - by the ref.
pub struct ListedTrans {
    trans: *mut BtreeTrans<'static>,
    _ref:  RefGuard<AtomicRef<()>>,
}

impl ListedTrans {
    /// Whether it holds the SRCU lock btree nodes are freed under.
    pub fn srcu_held(&self) -> bool {
        foreign_bits(unsafe { &*self.trans }).srcu_held()
    }

    pub fn backtrace_to_text(&self, out: &mut Printbuf) {
        let thread = unsafe { &(*self.trans).locking_wait }.thread.get_rcu(&rcu::read_lock()).map(LiveThread::get_ref);
        if let Some(thread) = thread {
            let _ = prt_thread_backtrace(out, &thread);
        }
    }

    /// The cycle, if it's in one, written to @out.
    pub fn check_for_deadlock(&self, out: &mut Printbuf) -> bool {
        unsafe { crate::btree::cycle::cycle_to_text(out, self.trans) }
    }

    /// # Safety
    /// @trans is live: reached under RCU, as the cycle detector reaches it.
    pub(crate) unsafe fn tryget(trans: *mut BtreeTrans<'_>) -> Option<Self> {
        let r = RefGuard::tryget(unsafe { &(*trans).ref_ })?;
        Some(ListedTrans { trans: trans.cast(), _ref: r })
    }

    fn progress(&self) -> &WaitLlist {
        unsafe { &(*self.trans).progress }
    }

    fn stopped(&self) -> bool {
        unsafe { &(*self.trans).ref_ }.stopped()
    }

    fn waiting_on(&self) -> usize {
        unsafe { &(*self.trans).locking_wait }.waiting_on().map_or(0, |(l, _)| ptr::from_ref(l).addr())
    }
}

pub struct Backoff {
    pub(crate) target: ListedTrans,
    pub(crate) lock:   usize,
}

impl ToText for ListedTrans {
    fn to_text(&self, out: &mut Printbuf) {
        unsafe { crate::btree::cycle::btree_trans_to_text(out, self.trans) }
    }
}

impl Fs {
    pub(crate) fn with_trans_list<R>(&self, f: impl FnOnce(&mut TransList) -> R) -> R {
        f(&mut self.btree.trans.list.lock())
    }

    /// Whether this thread has a transaction of this filesystem's, locked.
    pub fn current_has_btree_trans(&self) -> bool {
        self.with_trans_list(|list| {
            list.iter().any(|trans| trans.locking_wait.thread.is_current() && foreign_bits(trans).locked())
        })
    }

    /// Each transaction above @cursor (an address) that @pred takes, in
    /// address order, given to @f with the list unlocked - @f's to drop before
    /// anything that might wait. Printing sleeps, so the list is unlocked for
    /// @f, and the next is looked for afresh, from @cursor.
    pub fn for_each_trans_from<E>(
        &self,
        cursor: &mut usize,
        pred:   impl Fn(&ListedTrans) -> bool,
        mut f:  impl FnMut(ListedTrans) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        let addr = |t: &BtreeTrans<'_>| ptr::from_ref(t) as usize;

        while let Some(t) = self.with_trans_list(|list| loop {
            let trans = list.iter().filter(|t| addr(t) > *cursor).min_by_key(|t| addr(t))?;
            *cursor = addr(trans);

            let t = trans.ref_.tryget()
                .map(|r| ListedTrans { trans: ptr::from_ref(trans).cast_mut(), _ref: r })
                .filter(|t| pred(t));
            if t.is_some() {
                return t;
            }
        }) {
            if f(t)?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

// ── Getting and putting ─────────────────────────────────────────────────────

fn trans_alloc(c: &Fs) -> NonNull<BtreeTrans<'_>> {
    let cached = {
        let cpu = CpuGuard::new();
        let slot = crate::percpu_field!(c.btree.trans.bufs.this_cpu(&cpu), trans);
        let trans = slot.get();
        slot.set(ptr::null_mut());
        trans
    };

    if let Some(trans) = NonNull::new(cached) {
        /* not ->c: it stays on the list, where walkers read it; nor ->mem, whose buffer it keeps */
        const { assert!(offset_of!(BtreeTrans<'static>, mem) < offset_of!(BtreeTrans<'static>, paths)) };
        let start = offset_of!(BtreeTrans<'_>, paths);
        unsafe { trans.cast::<u8>().add(start).write_bytes(0, offset_of!(BtreeTrans<'_>, list) - start) };
        return trans.cast();
    }

    let trans = {
        let _noio = MemallocFlags::noio();
        c.btree.trans.pool.alloc_raw()
    }.expect("a transaction outside NORECLAIM").cast::<BtreeTrans<'_>>();
    let p = trans.as_ptr();
    unsafe {
        p.write_bytes(0, 1);
        // made in place, not by #[derive(Init)]: its At is given here
        let Ok(()) = init_at(place::at::<BtreeTrans<'_>, { place::name("locking_wait") }, _, Infallible>(
            |at| Placed::new::<Infallible, Infallible>(at, ::pin_init::zeroed::<SixLockWaiter>())),
            &raw mut (*p).locking_wait);
        (&raw mut (*p).c).write(c);
        (&raw mut (*p).mem).write(RefCell::new(TransMem::default()));
        // stopped, as an exited one's is: on the list from here, it's got
        // from walkers only once it's begun
        (&raw mut (*p).ref_).write(AtomicRef::new(()));
        (*p).ref_.stop();
        (&raw mut (*p).backoff).write(Cell::new(None));
    }

    c.with_trans_list(|list| {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            unsafe { (&(*p).locking_wait).thread.set_current() };

            for pos in list.iter() {
                /*
                 * We'd much prefer to be stricter here and completely
                 * disallow multiple btree_trans in the same thread -
                 * but the data move path calls write() when we
                 * already have a btree_trans initialized.
                 */
                assert!(!(pos.locking_wait.thread.is_current() && foreign_bits(pos).locked()));
            }
        }

        unsafe { list.push_front(trans.cast().as_ref()) };
    });
    trans
}

/// A transaction, owned: got by new_fn(), put when dropped. btree_trans!()'s,
/// used as the
/// &BtreeTrans it derefs to.
pub struct TransGuard<'f> {
    trans: NonNull<BtreeTrans<'f>>,
}

impl<'f> core::ops::Deref for TransGuard<'f> {
    type Target = BtreeTrans<'f>;

    fn deref(&self) -> &BtreeTrans<'f> {
        unsafe { self.trans.as_ref() }
    }
}

impl<'f> TransGuard<'f> {
    /// For C, which holds it until it puts it.
    pub fn into_raw(self) -> *mut BtreeTrans<'f> {
        core::mem::ManuallyDrop::new(self).trans.as_ptr()
    }

    /// # Safety
    /// @trans is into_raw()'s, and given back once.
    pub unsafe fn from_raw(trans: *mut BtreeTrans<'f>) -> Self {
        TransGuard { trans: unsafe { NonNull::new_unchecked(trans) } }
    }

    /// Use btree_trans!(), which names the transaction for its caller.
    #[doc(hidden)]
    pub fn new_fn(c: &'f Fs, fn_idx: u32) -> Self {
        /*
         * No multithreaded btree access until we've gone RW and are no longer
         * modifying the journal keys gap buffer
         */
        ebug_assert!(c.flags.get(FsFlag::may_go_rw) ||
                     c.flags.get(FsFlag::scrub_journal) ||
                     c.recovery_task.is_current());

        let trans = TransGuard { trans: trans_alloc(c) };
        #[cfg(CONFIG_DEBUG_LOCK_ALLOC)]
        let _ = unsafe {
            crate::util::alloc::init_at(crate::new_lockdep_map!("bcachefs_btree"),
                                        &raw mut (*trans.trans.as_ptr()).dep_map)
        };

        /*
         * Warm the known btrees' root pointer cache lines: every btree access in
         * this trans goes through c->btree.cache.roots_b[], and the cold-line miss
         * shows up as ~3-7% of cycles in bch2_btree_path_traverse_one's
         * lock_root path. Issuing the prefetches here lets them complete
         * during the rest of trans_get's setup work.
         */
        let roots_b = &c.btree.cache.roots.roots_b;
        let roots = roots_b.as_ptr().cast::<u8>();
        for i in (0..Btree::NR as usize * size_of_val(&roots_b[0])).step_by(64) {
            prefetch(roots.wrapping_add(i));
        }

        let stats = (fn_idx < TRANSACTIONS_NR).then(|| &c.btree.trans.stats[fn_idx as usize]);

        let t = &*trans;

        t.fn_idx.set(fn_idx as u8);
        if let Some(s) = stats {
            t.nr_paths_max.set(s.lock.nr_max_paths.get() as _);
        }
        t.shard_cpu.set(if c.opts().shard_inode_numbers_bits.get() != 0 {
            c.inode_shard_cpu[c.inode_shard_idx() as usize].load(Ordering::Relaxed) as i16
        } else {
            -1
        });
        t.locking_wait.thread.set_current();
        t.set_journal_replay_not_finished(
            !c.journal.flags.get(JournalFlag::replay_done) &&
            c.journal_keys_get().map(RefGuard::leak).is_some());
        trans_paths_init(t);

        if let Some(s) = stats {
            let prealloc = s.lock.mem_prealloc.get() as usize;
            t.mem_with(|m| if !m.fits(prealloc) {
                let _nowarn = MemallocFlags::nowarn();
                let _ = m.reserve(prealloc);
            });
        }

        t.srcu_lock();
        t.mark_locked(false);

        let now = Instant::now();
        t.locking_wait.start_time.set(now);
        t.last_begin_time.set(now);

        t.ref_.restart();
        trans
    }
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
fn check_btree_paths_leaked(trans: &BtreeTrans<'_>, paths: &Paths<'_>) {
    let leaked = || trans.path_idxs().filter(|&i| paths[i].ref_ != 0);

    if leaked().next().is_some() {
        let c = trans.fs();
        let mut msg = c.log().msg();

        prt!(&mut *msg, "btree paths leaked from {}!\n", trans.fn_name());
        for i in leaked() {
            prt!(&mut *msg, "btree {} ", paths[i].btree_id());
            prt_symbol(&mut msg, paths[i].ip_allocated());
            prt!(&mut *msg, "\n");
        }

        c.emergency_read_only(&mut msg);
    }
}

#[cfg(not(CONFIG_BCACHEFS_DEBUG))]
fn check_btree_paths_leaked(_trans: &BtreeTrans<'_>, _paths: &Paths<'_>) {}

/// A transaction's memory, out of its percpu cache: the pool's again a grace
/// period on.
struct PooledTrans(NonNull<BtreeTrans<'static>>);

// out of the percpu cache, the transaction's memory is the pool's alone
unsafe impl rcu::RcuOwned for PooledTrans {
    fn into_head(self) -> NonNull<rcu::RcuHead> {
        unsafe { NonNull::new_unchecked(&raw mut (*self.0.as_ptr()).rcu).cast() }
    }

    unsafe fn from_head(head: NonNull<rcu::RcuHead>) -> Self {
        PooledTrans(unsafe { head.byte_sub(offset_of!(BtreeTrans<'_>, rcu)).cast() })
    }
}

// memory, which any thread may give back to the pool
unsafe impl Send for PooledTrans {}

impl PooledTrans {
    fn free(self) {
        unsafe {
            let t = self.0.as_ref();
            drop(t.trans_kmalloc_trace.take());
            t.c.btree.trans.pool.free_raw(self.0.cast());
        }
    }
}

impl Drop for TransGuard<'_> {
    fn drop(&mut self) {
        let t = &**self;
        let c = t.fs();

        if let Some(e) = t.restarted() {
            t.in_restart_error(e);
        }

        t.unlock_long();

        {
            let mut paths = t.paths();

            for i in 0..paths.updates().len() {
                let path = paths.updates()[i].path;
                paths.put_ll(path, true);
            }
            t.nr_updates.set(0);

            check_btree_paths_leaked(t, &paths);
        }

        if t.journal_replay_not_finished() {
            drop(unsafe { RefGuard::adopt(&c.journal_keys) });
        }

        /*
         * trans->ref protects trans->locking_wait.thread, btree_paths array; used
         * by the debug dumps, ListedTrans
         */
        drop(t.backoff.take());
        t.ref_.stop();
        t.progress.wake();
        t.ref_.wait();
        t.locking_wait.thread.clear();

        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        drop(t.last_restarted_trace.take());
        drop(t.hooks.take());

        trans_paths_exit(t);

        let fn_idx = t.fn_idx.get() as usize;
        if fn_idx < TRANSACTIONS_NR as usize {
            let half_u64s = c.btree.trans.stats[fn_idx].lock.mem_prealloc.get() / 2 / size_of::<u64>() as u32;
            let peak = t.mem_peak.get().max(t.attempt_mem_top.get());
            let counts = c.btree.trans.mem_counts.at(fn_idx);
            let count = if peak > half_u64s {
                crate::percpu_field!(counts, over_half)
            } else {
                crate::percpu_field!(counts, fit_half)
            };
            let n = count.read();
            count.add(1);
            if unlikely(n % MEM_SHRINK_CHECK == MEM_SHRINK_CHECK - 1) {
                mem_prealloc_shrink_check(c, fn_idx);
            }
        }

        t.mem_with(|m| m.put(&c.btree.trans.malloc_pool));

        let trans = self.trans.as_ptr();

        let trans = {
            let cpu = CpuGuard::new();
            let slot = crate::percpu_field!(c.btree.trans.bufs.this_cpu(&cpu), trans);
            let old = slot.get();
            slot.set(trans.cast());
            old
        };

        if let Some(trans) = NonNull::new(trans) {
            cached_trans_retire(c, trans);
        }
    }
}

/// A transaction out of its percpu slot, done with: off the transaction list,
/// its memory the pool's again a grace period on.
pub(crate) fn cached_trans_retire(c: &Fs, trans: NonNull<BtreeTrans<'static>>) {
    c.with_trans_list(|list| unsafe { list.remove(trans.as_ref()) });
    unsafe { trans.as_ref() }.mem_with(core::mem::take).free(&c.btree.trans.malloc_pool);

    /*
     * RCU-defer the mempool return: the cycle detector walks
     * wait_fifos under RCU without holding closure refs, so other
     * threads may be mid-access of this trans via a pointer they
     * read from a wait_fifo slot. Grace period ensures the memory
     * isn't reused for a different struct before those walks
     * finish; per-CPU cache reuse within a grace period is
     * identity-confusion (acceptable per probabilistic detection).
     */
    rcu::GraceDomain::RCU.call(PooledTrans(trans), PooledTrans::free);
}

// ── Memory, and beginning again ─────────────────────────────────────────────

/// An attempt's memory, as an allocator: zeroed u64s off the top of the
/// transaction's buffer, which it gives back all at once as the transaction
/// next begins - so a free is nothing. It fails when they don't fit;
/// TransAttempt::alloc() makes that the restart that grows it.
#[derive(Clone, Copy)]
pub struct TransAlloc<'a, 't>(pub(super) &'a BtreeTrans<'t>);

/// What an attempt allocates: valid for 'a, the attempt - begin comes after.
pub type TransBox<'a, 't, T> = crate::util::alloc::Box<T, TransAlloc<'a, 't>>;

unsafe impl Allocator for TransAlloc<'_, '_> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.align() > align_of::<u64>() {
            return Err(AllocError);
        }
        let u64s = layout.size().div_ceil(size_of::<u64>());
        if crate::debug::params::trans_kmalloc_trace() {
            self.0.kmalloc_trace_add(u64s);
        }
        let p = self.0.mem_alloc(u64s).ok_or(AllocError)?;
        Ok(NonNull::slice_from_raw_parts(p.cast(), layout.size()))
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate(layout)
    }

    unsafe fn grow(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let (old_u64s, new_u64s) = (old.size().div_ceil(size_of::<u64>()), new.size().div_ceil(size_of::<u64>()));
        if self.0.mem_grow_top(p.cast(), old_u64s, new_u64s) {
            return Ok(NonNull::slice_from_raw_parts(p, new_u64s * size_of::<u64>()));
        }
        let n = self.allocate(new)?;
        unsafe { core::ptr::copy_nonoverlapping(p.as_ptr(), n.cast::<u8>().as_ptr(), old.size()) };
        Ok(n)
    }

    unsafe fn grow_zeroed(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.grow(p, old, new) }
    }

    unsafe fn deallocate(&self, _p: NonNull<u8>, _layout: Layout) {}
}

unsafe impl Alloc for TransAlloc<'_, '_> {
    charges_itself!();

    type Exhausted = BchError;

    fn exhausted(&self, need: usize) -> BchError {
        self.0.kmalloc_grow(need.next_multiple_of(size_of::<u64>()), crate::ret_ip!())
    }
}

unsafe impl AllocFor<TransAlloc<'_, '_>> for TransAlloc<'_, '_> {}

impl TransAlloc<'_, '_> {
    /// XXX: the sub-buffers', its borrow cast away until TransAttempt is
    /// reworked, and what an attempt allocates is the attempt's.
    ///
    /// # Safety
    /// What it allocates is dropped as the attempt ends: reset_updates().
    pub(crate) unsafe fn unbound(self) -> TransAlloc<'static, 'static> {
        unsafe { core::mem::transmute(self) }
    }
}

impl TransMem {
    fn fits(&self, bytes: usize) -> bool {
        self.buf.as_ref().map_or(0, |b| b.len()) >= bytes.div_ceil(size_of::<u64>())
    }

    /// Room for @bytes in all - the first buffer, or begin's: what's there is
    /// kept if it can't be had.
    #[inline(never)]
    fn reserve(&mut self, bytes: usize) -> Result<(), AllocError> {
        if !self.fits(bytes) {
            ebug_assert!(!self.used_mempool);
            self.buf = Some(Box::<[u64]>::try_new_uninit_slice_in(bytes.div_ceil(size_of::<u64>()), Global)?);
        }
        Ok(())
    }

    /// A mempool element, in place of what it had, which is freed.
    fn adopt_pool_buf(&mut self, p: NonNull<u8>) {
        let bytes = BTREE_TRANS_MEM_MAX as usize;
        self.buf = Some(unsafe { Box::from_raw_slice_in(p.cast(), bytes / size_of::<u64>(), bytes, Global) });
        self.used_mempool = true;
    }

    /// For the next transaction: its buffer kept - unless that's a mempool
    /// element, which goes back to the pool.
    fn put(&mut self, pool: &Mempool<TransMem>) {
        if self.used_mempool {
            core::mem::take(self).free(pool);
        }
    }

    /// Its buffer freed: given back to the pool, if it's one of its elements.
    fn free(self, pool: &Mempool<TransMem>) {
        if let Some(buf) = self.buf && self.used_mempool {
            unsafe { pool.free_raw(NonNull::from(Box::leak(buf)).cast()) };
        }
    }
}

/// Transaction function @fn_idx restarted for room: into its average, and
/// mem_prealloc doubled if it's under MEM_RESTART_AVG_GROW - unless another
/// CPU has the lock.
#[cold]
#[inline(never)]
fn mem_prealloc_restarted(c: &Fs, fn_idx: usize) {
    let s = &c.btree.trans.stats[fn_idx];
    let Some(mut l) = s.lock.try_lock() else { return };

    let now = c.btree.trans.mem_counts.at(fn_idx).sum();
    let (n, avg) = match l.mem_restart_avg {
        0   => (MEM_RESTART_AVG_START, MEM_RESTART_AVG_START << 3),
        avg => (now.nr().wrapping_sub(l.mem_restart_at), avg),
    };
    let avg = avg - avg / 8 + n.min(MEM_RESTART_AVG_START << 3);
    l.mem_restart_at = now.nr();

    let prealloc = s.lock.mem_prealloc.get();
    if avg < MEM_RESTART_AVG_GROW << 3 && prealloc < BTREE_TRANS_MEM_MAX {
        l.mem_restart_avg = MEM_RESTART_AVG_START << 3;
        l.mem_shrink_at = now;
        l.published().mem_prealloc.set((prealloc * 2).clamp(MEM_PREALLOC_MIN, BTREE_TRANS_MEM_MAX));
    } else {
        l.mem_restart_avg = avg;
    }
}

/// mem_prealloc halved if under 1% of transaction function @fn_idx's
/// transactions since the last check didn't fit in half of it.
#[cold]
#[inline(never)]
fn mem_prealloc_shrink_check(c: &Fs, fn_idx: usize) {
    let s = &c.btree.trans.stats[fn_idx];
    let Some(mut l) = s.lock.try_lock() else { return };

    let now = c.btree.trans.mem_counts.at(fn_idx).sum();
    let over_half = now.over_half.wrapping_sub(l.mem_shrink_at.over_half);
    let nr = now.nr().wrapping_sub(l.mem_shrink_at.nr());
    l.mem_shrink_at = now;

    let prealloc = s.lock.mem_prealloc.get();
    if over_half < nr / 100 && prealloc > MEM_PREALLOC_MIN {
        l.published().mem_prealloc.set(prealloc / 2);
    }
}

impl BtreeTrans<'_> {
    /// @f on the transaction's memory, borrowed meanwhile.
    pub(crate) fn mem_with<R>(&self, f: impl FnOnce(&mut TransMem) -> R) -> R {
        f(&mut self.mem.borrow_mut())
    }

    /// The new attempt's memory: mem's buffer, none of it handed out.
    fn mem_attempt_begin(&self, _: AttemptKey) {
        let empty = ptr::slice_from_raw_parts_mut(NonNull::dangling().as_ptr(), 0);
        self.attempt_mem.set(self.mem_with(|m| m.buf.as_deref_mut().map_or(empty, ptr::from_mut)));
        self.mem_peak.set(self.mem_peak.get().max(self.attempt_mem_top.get()));
        self.attempt_mem_top.set(0);
    }

    fn mem_base(&self) -> *mut u64 {
        self.attempt_mem.get().cast()
    }

    /// @u64s zeroed, off the top of the attempt's memory - None if they don't
    /// fit: it's never reallocated within an attempt, what it's handed out
    /// being in use.
    pub(crate) fn mem_alloc(&self, u64s: usize) -> Option<NonNull<u64>> {
        let top = self.attempt_mem_top.get() as usize;
        if u64s > self.attempt_mem.get().len().wrapping_sub(top) {
            return None;
        }
        let p = self.mem_base().wrapping_add(top);
        unsafe { p.write_bytes(0, u64s) };
        self.attempt_mem_top.set((top + u64s) as u32);
        Some(NonNull::new(p).unwrap_or(NonNull::dangling()))
    }

    fn mem_grow_top(&self, p: NonNull<u64>, old: usize, new: usize) -> bool {
        let top = self.mem_base().wrapping_add(self.attempt_mem_top.get() as usize);
        p.as_ptr().wrapping_add(old) == top && self.mem_alloc(new - old).is_some()
    }

    pub(crate) fn mem_top_bytes(&self) -> usize {
        self.attempt_mem_top.get() as usize * size_of::<u64>()
    }

    pub(crate) fn mem_bytes(&self) -> usize {
        self.attempt_mem.get().len() * size_of::<u64>()
    }

    /// Whether @p is in what the attempt's handed out.
    pub(crate) fn mem_contains(&self, p: *const u8) -> bool {
        let base = self.mem_base().cast::<u8>().cast_const();
        (base..base.wrapping_add(self.mem_top_bytes())).contains(&p)
    }
}

#[cold]
pub(crate) fn kmalloc_trace_to_text(out: &mut Printbuf, trace: &[TransKmallocTrace]) {
    for e in trace {
        prt!(out, "{}\n", e.bytes);
        let mut frames = out.indent(2);
        for &ip in e.stack.iter().take_while(|&&ip| ip != 0) {
            prt_symbol(&mut frames, ip);
            prt!(&mut frames, "\n");
        }
    }
}

impl BtreeTrans<'_> {
    #[cold]
    #[inline(never)]
    fn kmalloc_trace_add(&self, u64s: usize) {
        let mut e = TransKmallocTrace { bytes: u64s * size_of::<u64>(), ..Default::default() };
        crate::os::stacktrace::save_current_into(&mut e.stack, 1);

        let begin = self.last_begin_time.get();
        let mut trace = self.trans_kmalloc_trace.take();
        if self.kmalloc_trace_begin_time.replace(begin) != begin {
            trace.clear();
        }
        let _ = trace.push_in(e, Global.with_flags(flags::NOWAIT | flags::NOWARN));
        self.trans_kmalloc_trace.set(trace);
    }

    /// @f on this attempt's traced allocations - none, if it's had none
    /// traced.
    fn with_kmalloc_trace<R>(&self, f: impl FnOnce(&[TransKmallocTrace]) -> R) -> R {
        let trace = self.trans_kmalloc_trace.take();
        let this_attempt = self.kmalloc_trace_begin_time.get() == self.last_begin_time.get();
        let ret = f(if this_attempt { &trace } else { &[] });
        self.trans_kmalloc_trace.set(trace);
        ret
    }

    /// @alloc in a NORECLAIM scope, and if it fails, again with the transaction
    /// unlocked - and left unlocked: allocate_dropping_locks_norelock().
    pub(crate) fn allocate_dropping_locks_norelock<T>(&self, paths: &mut Paths<'_>, mut alloc: impl FnMut() -> Option<T>)
        -> Option<T>
    {
        let first = {
            let _noreclaim = MemallocFlags::noreclaim();
            alloc()
        };
        first.or_else(|| {
            self.unlock_from(paths, crate::ret_ip!());
            alloc()
        })
    }

    pub(crate) fn maybe_inject_restart(&self, ip: usize) -> Result<(), BchError> {
        #[cfg(CONFIG_BCACHEFS_INJECT_TRANSACTION_RESTARTS)]
        if Instant::<crate::os::time::Monotonic>::now().ticks() &
           !(!0u64 << (10 + self.restart_count_this_trans.get()).min(63)) == 0 {
            self.fs().event_inc_trace(events::trans_restart_injected, |out| prt!(out, "{}", self.fn_name()));
            return Err(self.restart_ip(Errcode::transaction_restart_fault_inject, ip));
        }
        #[cfg(not(CONFIG_BCACHEFS_INJECT_TRANSACTION_RESTARTS))]
        let _ = ip;
        Ok(())
    }

    /// @size bytes that don't fit: the memory grown by the next begin, the
    /// transaction restarted for it - so the memory never moves within an
    /// attempt.
    pub(crate) fn kmalloc_grow(&self, size: usize, ret_ip: usize) -> BchError {
        let c = self.fs();
        let (top, old_bytes) = (self.mem_top_bytes(), self.mem_bytes());
        let new_top = (top + size) as u32;
        let new_bytes = new_top.next_power_of_two();

        if crate::warn_on_once!(new_bytes > BTREE_TRANS_MEM_MAX) {
            let mut msg = c.log().msg();
            prt!(&mut *msg, "{}: bump allocator exceeded BTREE_TRANS_MEM_MAX ({})\n",
                 self.fn_name(), BTREE_TRANS_MEM_MAX);

            if crate::debug::params::trans_kmalloc_trace() {
                self.with_kmalloc_trace(|trace| kmalloc_trace_to_text(&mut msg, trace));
            } else {
                prt!(&mut *msg, "for its allocations: echo 1 > /sys/module/bcachefs/parameters/trans_kmalloc_trace\n");
            }
        }

        if let Err(err) = self.maybe_inject_restart(ret_ip) {
            return err;
        }

        let s = &c.btree.trans.stats[self.fn_idx.get() as usize];
        if new_bytes > s.lock.max_mem.get() {
            let mut s = s.lock.lock();
            self.with_kmalloc_trace(|trace| {
                let v = &mut s.trans_kmalloc_trace;
                v.clear();
                let _ = v.reserve(trace.len());
                let nr = v.capacity().min(trace.len());
                let _ = v.extend_from_slice(&trace[..nr]);
            });
            s.published().max_mem.set(new_bytes);
        }

        if self.mem_with(|m| m.used_mempool) || new_bytes > BTREE_TRANS_MEM_MAX {
            ebug_assert!(old_bytes < new_bytes as usize);
            return Errcode::ENOMEM_trans_kmalloc.into();
        }

        s.mem_restarts.fetch_add(1, Ordering::Relaxed);
        mem_prealloc_restarted(c, self.fn_idx.get() as usize);

        self.mem_with(|m| m.realloc_bytes_required = new_bytes);
        c.event_inc_trace(events::trans_restart_mem_realloced, |out| {
            prt!(out, "{}\nbytes {}\n", self.fn_name(), new_bytes);
        });
        self.restart_ip(Errcode::transaction_restart_mem_realloced, ret_ip)
    }

    /**
     * bch2_trans_begin() - reset a transaction after a interrupted attempt
     *
     * Returns:	current restart counter, to be used with trans_was_restarted()
     *
     * While iterating over nodes or updating nodes a attempt to lock a btree node
     * may return transaction_restart when the trylock fails. When this
     * occurs bch2_trans_begin() should be called and the transaction retried.
     */
    fn begin_from(&self, paths: &mut Paths<'_>, ret_ip: usize) -> u32 {
        let c = self.fs();

        c.event_inc_trace(events::transaction_begin, |out| {
            let (allocated, nr) = self.paths_allocated();
            prt!(out, "{}\nnr_paths {}/{}\n", self.fn_name(), allocated.count_ones(), nr);
        });

        if self.restarted().is_none() {
            self.wake_progress();
        } else if self.backoff_pending() {
            self.backoff_wait(paths, ret_ip);
        }

        /*
         * Discarding queued updates is correct after a transaction restart
         * (the restart loop re-queues them) and on error unwind — but a new
         * iteration starting with updates queued and no restart in flight
         * means the previous iteration forgot to commit them, and they're
         * about to be lost silently:
         */
        crate::warn_on_once!(cfg!(CONFIG_BCACHEFS_DEBUG) &&
                             self.has_updates() &&
                             self.restarted().is_none() && !self.in_traverse_all() &&
                             !self.begin_may_drop_updates());

        self.reset_updates(paths);

        // a generation, compared for equality: it wraps, as C's u32 did
        self.restart_count.set(self.restart_count.get().wrapping_add(1));

        /*
         * Long-lived trans (e.g. copygc) initialized before journal replay
         * finished hold a journal_keys ref and stay on the journal-overlay
         * iter path forever, reading stale post-replay journal_keys data.
         * Drop the ref + clear the flag once replay completes; subsequent
         * trans_begin calls see the flag already clear and skip cheaply.
         */
        if self.journal_replay_not_finished() &&
           c.journal.flags.get(JournalFlag::replay_done) {
            drop(unsafe { RefGuard::adopt(&c.journal_keys) });
            self.set_journal_replay_not_finished(false);
        }

        if self.restarted() == Some(Errcode::transaction_restart_mem_realloced.into()) {
            self.mem_realloc(paths);
        }

        for i in self.path_idxs() {
            let free = {
                let path = &mut paths[i];

                path.set_should_be_locked(false);

                /*
                 * If the transaction wasn't restarted, we're presuming to be
                 * doing something new: dont keep iterators excpt the ones that
                 * are in use - except for the subvolumes btree:
                 */
                if self.restarted().is_none() && path.btree_id() != Btree::subvolumes {
                    path.set_preserve(false);
                }

                /*
                 * XXX: we probably shouldn't be doing this if the transaction
                 * was restarted, but currently we still overflow transaction
                 * iterators if we do that
                 */
                let free = path.ref_ == 0 && !path.preserve();
                if !free {
                    path.set_preserve(false);
                }
                free
            };
            if free {
                self.path_free(paths, i);
            }
        }

        let now = Instant::now();

        if !cfg!(CONFIG_BCACHEFS_NO_LATENCY_ACCT) &&
           now > self.last_begin_time.get() + Duration::from_nanos(10) {
            c.btree.trans.duration.get(self.fn_idx.get() as usize).update_at(self.last_begin_time.get(), now);
        }

        self.srcu_begin(paths, ret_ip);

        if self.restarted().is_none() {
            self.locking_wait.start_time.set(now);
        }
        self.last_begin_time.set(now);

        self.last_begin_ip.set(ret_ip);

        #[cfg(CONFIG_BCACHEFS_INJECT_TRANSACTION_RESTARTS)]
        if self.restarted().is_some() {
            self.restart_count_this_trans.set(self.restart_count_this_trans.get() + 1);
        } else {
            self.restart_count_this_trans.set(0);
        }

        /* restart is hot - skip the resched check: the begin that makes the
         * attempt traverses every path again */
        if self.restarted().is_none() &&
           (sched::need_resched() ||
            now > self.locked_since.get() + BTREE_TRANS_MAX_LOCK_HOLD_TIME) {
            self.unlock_from(paths, ret_ip);
            cond_resched();
        }

        self.restart_count.get()
    }

    #[inline]
    pub(crate) fn wake_progress(&self) {
        if self.progress.has_waiters() {
            self.wake_progress_waiters();
        }
    }

    #[cold]
    #[inline(never)]
    fn wake_progress_waiters(&self) {
        self.progress.wake()
    }

    #[cold]
    #[inline(never)]
    fn backoff_wait(&self, paths: &mut Paths<'_>, ret_ip: usize) {
        self.set_backoff_pending(false);
        let Some(b) = self.backoff.take() else { return };

        let mut slot = pin!(None);
        let wait = WaitLlistCompletion::waiter(slot.as_mut(), b.target.progress(), waiter::Sync::current(),
                                               || b.target.stopped() || b.target.waiting_on() != b.lock);
        self.unlock_long_from(paths, ret_ip);
        let Ok(()) = wait.sleep_until_done(Sleep::UNINTERRUPTIBLE);
    }

    /// begin_from()'s, after a restart for room: the memory grown to what the
    /// attempt asked for - or, failing that, a mempool element.
    #[cold]
    #[inline(never)]
    fn mem_realloc(&self, paths: &mut Paths<'_>) {
        let new_bytes = self.mem_with(|m| m.realloc_bytes_required);
        ebug_assert!(new_bytes <= BTREE_TRANS_MEM_MAX);

        let reserved = self.allocate_dropping_locks_norelock(paths, || {
            self.mem_with(|m| m.reserve(new_bytes as usize)).ok()
        });
        if reserved.is_none() {
            let p = self.fs().btree.trans.malloc_pool.alloc_raw().expect("transaction memory, its locks dropped");
            self.mem_with(|m| m.adopt_pool_buf(p));
        }
    }

    /// The updates queued, for an error message.
    #[cold]
    #[inline(never)]
    pub fn updates_to_text(&self, out: &mut Printbuf) {
        let c = self.fs();

        prt!(out, "{} transaction updates for {} journal seq {}\n",
             self.nr_updates.get(), self.fn_name(), self.journal_res_seq.get());
        let mut out = out.indent(2);

        /* from wherever an error's found - path table borrowed or not; this reads it and is done */
        for i in unsafe { self.updates_unguarded() } {
            let k = i.key();
            let old = i.old();

            prt!(out, "update: btree={} cached={} ", i.bits.btree_id(), u32::from(i.bits.cached()));
            prt_symbol(&mut out, i.ip_allocated);
            prt!(out, "\n");

            let mut out = out.indent(2);

            prt!(out, "old ");
            bkey_val_to_text(&mut out, Some(c), old);
            prt!(out, "\n");

            prt!(out, "new ");
            bkey_val_to_text(&mut out, Some(c), BkeySC::from(k));
            prt!(out, "\n");
        }

        self.journal_entries.with(|s| {
            for e in s.iter() {
                journal_entry_to_text(&mut out, Some(c), e.as_unvalidated());
                prt!(out, "\n");
            }
        });

        self.accounting.with(|s| {
            for k in s.iter() {
                bkey_val_to_text(&mut out, Some(c), BkeySC::from(k));
                prt!(out, "\n");
            }
        });
    }
}

// ── Restarts ────────────────────────────────────────────────────────────────

impl BtreeTrans<'_> {
    /// restart_ip(), less the backtrace: for a transaction this thread may not
    /// be running, whose restart this thread's backtrace wouldn't explain.
    pub(crate) fn restart_foreign_task(&self, err: Errcode, ip: usize) -> BchError {
        assert!(BchError::from(err).matches(Errcode::transaction_restart));

        self.set_restarted(Some(err.into()));
        self.last_restarted_ip.set(ip);
        err.into()
    }

    #[track_caller]
    pub(crate) fn restart_ip(&self, err: Errcode, ip: usize) -> BchError {
        self.restart_foreign_task(err, ip);
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            let _noreclaim = MemallocFlags::noreclaim();
            let mut trace = self.last_restarted_trace.take();
            let _ = crate::os::stacktrace::save_current(&mut trace, 0);
            self.last_restarted_trace.set(trace);
        }
        err.into()
    }

    #[cold]
    #[inline(never)]
    fn restart_error(&self, restart_count: u32) -> ! {
        let mut ip = Printbuf::new();
        prt_symbol(&mut ip, self.last_begin_ip.get());
        panic!("trans->restart_count {}, should be {}, last restarted by {ip}", self.restart_count.get(), restart_count);
    }

    #[cold]
    #[inline(never)]
    fn in_restart_error(&self, err: BchError) -> ! {
        let mut by = Printbuf::new();
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            prt_backtrace(&mut by, &self.last_restarted_trace.take());
            panic!("in transaction restart: {}, last restarted by\n{by}", err);
        }
        #[cfg(not(CONFIG_BCACHEFS_DEBUG))]
        {
            prt_symbol(&mut by, self.last_restarted_ip.get());
            panic!("in transaction restart: {}, last restarted by {by}", err);
        }
    }

    #[cold]
    #[inline(never)]
    fn unlocked_or_in_restart_error(&self) -> ! {
        if let Some(e) = self.restarted() {
            self.in_restart_error(e);
        }

        if !self.locked() {
            let mut by = Printbuf::new();
            prt_symbol(&mut by, self.last_unlock_ip.get());
            panic!("trans should be locked, unlocked by {by}");
        }

        panic!("BUG");
    }
}

// ── Transaction names ───────────────────────────────────────────────────────

/// Each btree_trans!() call site's name, by fn_idx: the transaction's, and its
/// stats'. Slot 0 is never registered: it's "(unknown)".
static TRANSACTION_FNS: [SetOnce<&'static str>; TRANSACTIONS_NR as usize] =
    [const { SetOnce::new() }; TRANSACTIONS_NR as usize];

/// The name registered at @idx, if one is.
pub fn transaction_fn(idx: usize) -> Option<&'static str> {
    match idx {
        0 => Some("(unknown)"),
        _ => TRANSACTION_FNS.get(idx)?.as_ref().copied(),
    }
}

/// The name registered at @idx, for messages.
pub fn transaction_fn_name(idx: u8) -> &'static str {
    transaction_fn(idx.into()).unwrap_or("?")
}

/// The names registered, by index, up to the first slot that isn't.
pub fn transaction_fns() -> impl Iterator<Item = &'static str> {
    (0..TRANSACTION_FNS.len()).map_while(transaction_fn)
}

/// @name in the first free slot, claimed - so call sites registering at once
/// get one each: its index, or 0 if the table's full.
fn trans_get_fn_idx(name: &'static str) -> u32 {
    if let Some(i) = (1..TRANSACTION_FNS.len()).find(|&i| TRANSACTION_FNS[i].populate(name)) {
        return i as u32;
    }

    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        Log::NO_FS.warn(crate::message!("TRANSACTIONS_NR not big enough!"));
    }
    0
}

// ── C's entry points ────────────────────────────────────────────────────────

pub fn __bch2_trans_get(c: &Fs, fn_idx: u32) -> *mut BtreeTrans<'static> {
    TransGuard::new_fn(c, fn_idx).into_raw().cast()
}

