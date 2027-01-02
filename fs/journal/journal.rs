// SPDX-License-Identifier: GPL-2.0
/*
 * bcachefs journalling code, for btree insertions
 *
 * Copyright 2012 Google, Inc.
 */

/* DOC_LATEX(journal)
 * The journal is a write-ahead log for metadata. Instead of writing every
 * \hyperref[sec:btrees]{btree} update directly to its btree node on disk,
 * bcachefs records updates in the journal first. This allows metadata writes to be batched and sequential,
 * dramatically improving performance.
 *
 * \subsubsection{How the journal works}
 *
 * Each journal entry (\texttt{struct jset}) contains a list of typed sub-entries:
 * btree key updates, btree root pointers, timestamps, IO clock values, and
 * diagnostic messages. Entries are assigned monotonically increasing sequence
 * numbers that survive crashes and are never reused.
 *
 * The journal is stored as a ring buffer of buckets on each device. As new
 * entries are written, they advance through the ring. Old entries are reclaimed
 * once all the btree nodes they refer to have been flushed to disk.
 *
 * \subsubsection{Journal pins and reclaim}
 *
 * A \emph{journal pin} holds a reference from a dirty btree node (or key cache
 * entry) to the journal sequence that contains its latest update. Journal space
 * for a sequence cannot be reclaimed until all pins referencing that sequence
 * are released---which happens when the corresponding btree node is written to
 * disk.
 *
 * The journal reclaim thread runs in the background, identifying which btree
 * nodes are pinning the oldest journal sequences and flushing them. Under normal
 * operation this is invisible; under heavy write load, reclaim may need to work
 * harder to keep up.
 *
 * \subsubsection{Space pressure}
 *
 * When free journal space drops below 25\%, or the pin list fills to 75\%
 * capacity, the journal enters a reclaim watermark state. In this state:
 *
 * \begin{itemize}
 * \item New metadata writes may be throttled
 * \item The reclaim thread is woken to aggressively flush btree nodes
 * \item Space is typically freed within milliseconds as nodes flush
 * \end{itemize}
 *
 * If the journal fills completely, metadata operations block until space is
 * freed. This is rare under normal workloads and resolves automatically. A
 * sustained ``journal full'' condition typically indicates that btree node
 * writes are bottlenecked---often by a slow device or high IO contention.
 *
 * \subsubsection{Flush and ordering}
 *
 * Journal writes come in two flavors:
 *
 * \begin{description}
 * \item[Flush writes] Ordered to stable storage with disk cache flushes. These
 *   provide durability guarantees---data acknowledged to applications via
 *   \texttt{fsync()} is protected by flush writes. A configurable delay
 *   (\texttt{journal\_flush\_delay}, default 1000\,ms) batches updates before
 *   flushing.
 * \item[No-flush writes] Written without ordering guarantees. These can be lost
 *   on power failure but are much cheaper. Used between flush points to reduce
 *   IO overhead.
 * \end{description}
 *
 * On multi-device filesystems, flush writes issue a preflush to all devices
 * first, ensuring all pending data writes are ordered before the journal entry.
 *
 * \subsubsection{Mount and recovery}
 *
 * On mount, the journal is read from all devices. The recovery window is
 * determined by two sequence numbers: \texttt{last\_seq} (the oldest entry still
 * needed) and the sequence of the last valid flush entry. All entries in this
 * window are replayed in order, re-inserting their btree keys into the btree.
 * Journal replay is idempotent---replaying the same entry twice is safe.
 *
 * On clean shutdown, a special \texttt{clean} field is written to the
 * \hyperref[sec:superblock]{superblock} containing the btree roots and usage
 * counters, allowing the next mount to skip journal replay entirely.
 *
 * \textbf{Sequence blacklisting}: After an unclean shutdown, some btree nodes on
 * disk may reference journal sequences that were never durably committed. These
 * sequences are added to a blacklist stored in the superblock; any btree node
 * data referencing a blacklisted sequence is ignored during recovery. Once the
 * affected nodes are rewritten with new sequences, the blacklist entries are
 * garbage collected.
 *
 * \subsubsection{User-facing options}
 *
 * \begin{description}
 * \item[\texttt{journal\_flush\_delay}] Milliseconds before auto-committing the
 *   journal (default 1000). Lower values reduce the window of data loss on
 *   crash; higher values improve throughput.
 * \item[\texttt{journal\_flush\_disabled}] Disable journal flushes entirely.
 *   \textbf{Dangerous}---data loss is expected on any unclean shutdown.
 * \item[\texttt{journal\_reclaim\_delay}] Milliseconds before triggering
 *   background reclaim (default 100).
 * \item[\texttt{journal\_transaction\_names}] Log function names in journal
 *   entries for debugging (default enabled).
 * \end{description}
 *
 * Journal size is configured per device and can be resized online with
 * \texttt{bcachefs device resize-journal}.
 *
 * \subsubsection{Consistency and self-healing}
 *
 * Every journal entry is checksummed. Entries that fail checksum validation are
 * skipped during replay, with the filesystem falling back to the last known good
 * entry. The sequence blacklist mechanism ensures that partially-written state
 * from crashes cannot corrupt the btree. Journal entries are replicated across
 * devices according to the \texttt{metadata\_replicas} setting; if one device's
 * journal is unreadable, recovery proceeds from the other copies.
 */


use core::cell::Cell;
use core::ffi::c_void;
use core::mem;
use core::ops::Range;
use core::ptr::{self, NonNull};
use core::sync::atomic::{fence, AtomicI64, AtomicPtr, AtomicUsize,
    Ordering::{Acquire, Relaxed, SeqCst}};
use crate::alloc::foreground::Watermark;
use crate::btree::iter::TransAttempt;
use crate::data_structures::{array_vec::ArrayVec, dst_room::DstInit, enum_array::EnumArray, enum_set::EnumSet, fifo::FifoRead};
use crate::debug::trace::events;
use crate::errcode::{AtomicError, BchError, Errcode};
use crate::format::{jset_entry_btree_keys, DataType, Jset, JsetEntry, JsetEntryRewind, JsetEntryWriter, SbFeature};
use crate::fs::{Fs, StateLock};
use crate::init::recovery::NotRw;
use crate::journal::buckets::drop_retired;
use crate::journal::flush_wait::{BufWait, ChainedFlushWait, FlushEntry, FlushWait, JOURNAL_BUF_FLUSH,
    JOURNAL_BUF_FLUSH_NO_WAIT, JOURNAL_BUF_NOFLUSH, JOURNAL_BUF_NOT_IN_FLIGHT, Waiters};
use crate::journal::pins::{flush_degraded, pin_resize, JournalEntryPin, PinBuf, PinRange, PinsRead};
use crate::journal::reclaim::{JournalSpace, JournalSpaceFrom, ReclaimLocked, ReclaimPublished};
use crate::journal::write::{jset_buf_alloc, BufJset, BufLockGuard, BufLocked, FreeBuf, JournalBufBits,
    JournalWrite, JournalWriteRef, JsetExtent, WriteAlloc};
use crate::locking::{Exclusive, ExclusiveGuard, Guard as _, Locked, LockedBy, MemallocFlags,
    Mutex, MutexNoio, PercpuRwSem, SpinLockIrq};
use crate::os::kernel::{unlikely, WRITE};
use crate::os::time::{Coarse, Deadline, Duration, Instant, Local, Slack};
use crate::os::kthread::Daemon;
use crate::os::workqueue::{DelayedWork, FreezeInPlace, OnQueue, Own, ReffedWork, Workqueue, WqFlags};
use crate::types::CacheAligned;
use crate::util::alloc::{flags, Vec};
use crate::util::backtrace::prt_current_backtrace;
use crate::util::futex::EventCount;
use crate::util::late::Late;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::place::{Contained, Placed};
use crate::util::projections::Volatile;
use crate::util::rcu::read_lock;
use crate::util::refcount::{AtomicRef, TryRefcount};
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, RunqLease, Select, WaitSync};
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::{Head, List, ListBuf, Validated};
use crate::util::{HumanReadable, Printbuf, ToText};
use crate::{at, field, new_lock, prt, warn_once};
use cstruct_macros::{stable_enum, bitfield, placed, Init, Late, MaybeZeroable, Publish};
use nestify::nest;
use pin_init::{init_zeroed, pin_data, zeroed};
use self::JournalCycleFlags as Cycle;
use crate::init::dev::DevsMask;

/* btree write buffer steals 8 bits for its own purposes: */
pub const JOURNAL_SEQ_MAX: u64 = (1 << 56) - 1;

pub const JOURNAL_STATE_BUF_BITS: u32 = 2;
pub const JOURNAL_STATE_BUF_NR: u32 = 1 << JOURNAL_STATE_BUF_BITS;
pub const JOURNAL_STATE_BUF_MASK: u32 = JOURNAL_STATE_BUF_NR - 1;

/* journal bufs: entries open or in flight, at most */
pub const JOURNAL_BUF_NR: u32 = 256;

/*
 * Entries opened this far past flushed_seq_ondisk are flush_only.
 * Noflush writes land in any order, so this and the pipeline - not the
 * pipeline alone - bound what a crash can leave on disk past the newest
 * flush, which recovery skips and blacklists
 */
pub const JOURNAL_UNFLUSHED_MAX: u64 = 32 * 1024;

/*
 * One journal buffer: staging area for a journal entry. A slot of
 * j->in_flight, made with the journal: an entry from the moment it's
 * opened until its write completes and seq_ondisk advances past it.
 *
 * Reservation concurrency is bounded by JOURNAL_STATE_BUF_NR via the
 * reservation state encoded in j->reservations; in-flight depth is
 * bounded by JOURNAL_BUF_NR, and natural memory/device backpressure.
 */
#[placed(InFlightLocked.bufs[], index = idx: u8)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, Init)]
pub struct JournalBuf {
    /* the entry's jset, till its write starts */
    #[init(BufJset::new())]
    pub data: BufJset,
    /* and the write, made with it */
    #[init(LockedBy::new(None, ()))]
    pub write: BufLocked<Option<MaybeRcuAlloc<JournalWrite>>>,
    /* its write's ref on the journal's writes_in_flight */
    #[init(LockedBy::new(None, ()))]
    pub in_flight: BufLocked<Option<JournalWriteRef>>,
    /* a flush waiter's CallerQueue, lent for its write to run in, till it starts */
    #[init(LockedBy::new(None, ()))]
    pub caller: BufLocked<Option<RunqLease>>,

    /* its write's, published as it's allocated */
    #[init(LockedBy::new(Default::default(), ()))]
    pub key: BufLocked<JsetExtent>,

    pub last_seq: BufLocked<u64>, /* copy of data->last_seq */
    pub rewind_limit: BufLocked<u64>, /* the rewind limit its write carries */

    pub sectors: BufLocked<u32>, /* maximum size for current entry */
    pub disk_sectors: BufLocked<u32>, /* maximum size entry could have been, if
                                            buf_size was bigger */
    pub u64s_reserved: BufLocked<u32>,

    pub bits: BufLocked<JournalBufBits>,

    /* must not be memset, only manipulated by xchg/cmpxchg */
    #[init(AtomicPtr::new(JOURNAL_BUF_NOT_IN_FLIGHT))]
    pub wait: AtomicPtr<FlushEntry>,
}

impl JournalBuf {
    /// Its journal, as 'static: a buf is retired before its journal goes, and
    /// what it hands out of it goes no further than the buf's write.
    pub fn journal(&self) -> &'static Journal {
        self.container().journal()
    }
}

/*
 * The bufs of the entries open or in flight, a fifo by seq - locked(), with
 * j->lock held - whose front and back are the journal's: (seq_ondisk, seq],
 * which j->lock moves both ends of - an entry's opened at seq's increment,
 * and leaves as seq_ondisk passes it.
 */
#[placed(Journal.in_flight)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct InFlight {
    #[pin]
    locked: InFlightLocked,
}

const _: () = assert!(JOURNAL_BUF_NR.is_power_of_two(), "a seq's buf is its low bits");

impl InFlight {
    pub fn journal(&self) -> &'static Journal {
        unsafe { &*core::ptr::from_ref(self.container()) }
    }

    /// The buf @seq's entry has, if it's open or in flight - or another seq's:
    /// for what reads its wait word without j->lock.
    pub fn buf(&self, seq: u64) -> &JournalBuf {
        &self.locked.bufs[seq as usize & (JOURNAL_BUF_NR as usize - 1)]
    }

    /// Its fifo, under the j->lock that moves its ends. Of the journal, not
    /// the guard: the bufs it hands out have fields the guard then writes.
    pub fn locked(&self, _: &JournalGuard<'_>) -> &InFlightLocked {
        &self.locked
    }
}

/// InFlight's bufs, as the fifo they are with j->lock held.
#[placed(InFlight.locked)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct InFlightLocked {
    #[pin]
    bufs: [JournalBuf; JOURNAL_BUF_NR as usize],
}

impl InFlightLocked {
    fn journal(&self) -> &'static Journal {
        self.container().journal()
    }
}

// every slot a journal_buf, made with the journal
unsafe impl FifoRead for InFlightLocked {
    type Elem = JournalBuf;
    type Idx = u64;

    fn front_idx(&self) -> u64 {
        self.journal().lock.seq_ondisk.get() + 1
    }

    fn back_idx(&self) -> u64 {
        self.journal().fs().journal_cur_seq() + 1
    }

    fn capacity(&self) -> usize {
        JOURNAL_BUF_NR as usize
    }

    fn slot(&self, seq: u64) -> *const JournalBuf {
        &self.bufs[seq as usize & (JOURNAL_BUF_NR as usize - 1)]
    }
}

#[derive(Clone, Copy, Default, MaybeZeroable)]
pub struct JournalRes {
    pub ref_: bool,
    pub has_overwrites: bool,
    pub u64s: u16,
    pub offset: u32,
    pub seq: u64,
}

/// The journal's reservation state, one word. The four counts are laid out
/// in order, so count() and inc() index one with a shift, not a switch.
#[bitfield(u64, atomic)]
pub struct JournalResState {
    #[bits(22)]
    pub cur_entry:  CurEntry,
    #[bits(2)]
    pub idx:        u32,
    buf0_count:     u10,
    buf1_count:     u10,
    buf2_count:     u10,
    buf3_count:     u10,
}

/// The current journal entry, as reservations see it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurEntry {
    /// Open: where its next reservation goes, in u64s
    Open(u32),
    /// Open, taking no reservations: its offset's in cur_entry_if_blocked
    Blocked,
    Closed,
    /// The journal's halted
    Error,
}

/* bytes: */
pub const JOURNAL_ENTRY_SIZE_MIN: u32 = 64 << 10; /* 64k */

/*
 * The block layer is fragile with large bios - it should be able to process any
 * IO incrementally, but...
 *
 * 4MB corresponds to bio_kmalloc() -> UIO_MAXIOV
 */
pub const JOURNAL_ENTRY_SIZE_MAX: u32 = 4 << 20; /* 4M */

const ACTIVITY_TICK: Duration<Coarse> = Duration::from_millis(10);


#[stable_enum(closed)]
#[repr(u32)]
pub enum JournalFlag {
    degraded,
    replay_done,
    running,
    may_skip_flush,
    need_flush_write,
    med_on_space,
    low_on_space,
    low_on_pin,
    low_on_wb,
    stuck_reported,
}

/* j->lock's: reached only with it held */
#[placed(Journal.lock.*)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct JournalLocked {
    pub cur_entry_sectors: u32,
    pub cur_entry_sectors_noflush: u32,
    #[init(CurEntry::Closed)]
    pub cur_entry_if_blocked: CurEntry,
    pub flushes_outstanding: u32,

    pub seq_write_started: u64,
    pub last_empty_seq: u64,

    pub free:        ArrayVec<FreeBuf, { JOURNAL_BUF_NR as usize }>,
    pub activity:    u64,
    pub activity_at: Instant<Coarse>,

    pub dirty_entry_bytes: usize,
    pub space: EnumArray<JournalSpaceFrom, JournalSpace>,
    pub last_flush_write: Instant<Coarse>,
    pub nr_flush_writes: u64,
    pub nr_noflush_writes: u64,
    pub entry_bytes_written: u64,

    /*
     * We may queue up some things to be journalled (log messages) before
     * the journal has actually started - stash them here:
     */
    #[init(ListBuf::default())]
    pub early_journal_entries: ListBuf<JsetEntry<Validated>, Vec<u64>>,
}

/// Everything a reservation reads, in one cacheline, beside the counter
/// its cmpxchg takes the line exclusive for.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct JournalHot {
    pub __align: CacheAligned,
    pub reservations: AtomicJournalResState,
    /*
     * seq, as reservations read it: a copy, set with it, so seq's own
     * readers don't share this line with every reservation's cmpxchg
     */
    pub res_seq: AtomicI64,
    /* Max size of current journal entry */
    pub cur_entry_u64s: u32,
    pub watermark: Watermark,
    /*
     * Each open reservation's ring slot, indexed by seq &
     * JOURNAL_STATE_BUF_MASK: its journal_buf's data, and whether the
     * entry has overwrites - copies, so a reservation doesn't touch the
     * journal_buf. Set in journal_entry_open().
     */
    pub ring_data: [AtomicPtr<Head<Jset>>; JOURNAL_STATE_BUF_NR as usize],
    pub ring_has_overwrites: [bool; JOURNAL_STATE_BUF_NR as usize],
}

/// j->lock's, written under it and read without it.
#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct JournalPublished {
    pub hot: JournalHot,

    /* Sequence number of most recent journal entry (last entry in @pin) */
    pub seq: AtomicI64,

    /*
     * -ENOSPC if waiting on journal reclaim, or -EROFS if insufficient
     * devices:
     */
    pub cur_entry_error: AtomicError,
    /* if nonzero, we may not open a new journal entry: */
    pub blocked: u32,
    pub can_discard: bool,

    /*
     * We have to ratelimit at the journal for the allocator because the
     * btree write buffer allocates btree nodes after the journal -
     * otherwise we'd get HOL blocking and priority inversion:
     */
    pub watermark_open_buckets: Watermark,

    /* Reserved space in journal entry to be used just prior to write */
    pub entry_u64s_reserved: u32,

    /* seq, last_seq from the most recent journal entry successfully written */
    pub seq_ondisk: u64,
    pub last_seq_ondisk: u64,
    pub err_seq: u64,
    pub last_seq: u64,
    pub replay_journal_seq_end: u64,

    pub flushed_seq_ondisk: u64,
    /* Oldest journal seq that is safe to rewind to — discards of buckets
     * freed at >= this seq have not yet been issued */
    pub rewind_seq: u64,
    pub rewind_seq_ondisk: u64,
    pub buf_size_want: u32,
}

impl JournalPublished {
    /* No entry open */
    fn closed() -> Self {
        let p: Self = zeroed();
        p.hot.reservations.store(JournalResState::new().with_cur_entry(CurEntry::Closed), Relaxed);
        p
    }
}

pub type JournalGuard<'a> =
    ExclusiveGuard<'a, SpinLockIrq, JournalLocked, JournalPublished, Exclusive, JournalLockAt>;

/// The journal lock's place, for what it covers to name.
pub type JournalLockAt = at!(Journal.lock);

pub(super) type WritesInFlightAt = at!(Journal.writes_in_flight);

/* The filesystem's write refs, from the journal: nest!() takes no macro in a type */
type FsWrites = field!(super.writes);
/* And its ro refs, for what doesn't need it rw */
type FsRoRef = field!(super.ro_ref);
/* And its own queue */
type JournalWq = OnQueue<field!(wq)>;
pub type ReclaimThread = Daemon;
pub type RewindRanges = LockedBy<Vec<Range<u64>>, (), NotRw<'static>>;

/* Embedded in struct bch_fs */
nest! {
    #[placed(Fs.journal)]
    #[pin_data]
    #[derive(MaybeZeroable)]*
    #[derive(Init, Late)]
    #[repr(C)]*
    pub struct Journal {
        pub __align: CacheAligned,

        #[pin]
        #[init_locked(JournalPublished::closed(), "Journal::lock")]
        pub lock: Placed<Locked<SpinLockIrq, JournalLocked, JournalPublished>, JournalLockAt>,

        #[pin]
        pub in_flight: InFlight,

        pub flags: EnumSet<JournalFlag, AtomicUsize>,
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        #[init(crate::os::kernel::AtomicThreadId::none())]
        pub stop_thread: crate::os::kernel::AtomicThreadId,

        /*
         * Protects journal_buf->data, when accessing without a jorunal
         * reservation: for synchronization between the btree write buffer code
         * and the journal write path:
         */
        #[pin]
        #[init(new_lock!((), "Journal::buf_lock"))]
        pub buf_lock: MutexNoio,

        /*
         * When we need a flush but no open journal entry was flushable, wait
         * here - transferred to journal_buf.wait on entry open
         */
        pub flush_wait: AtomicPtr<FlushEntry>,

        /* Used when waiting because the journal was full */
        pub async_wait: EventCount,
        pub reclaim_flush_wait: EventCount,

        #[pin]
        pub(crate) write_work: DelayedWork<journal_write_work, JournalWq>,
        #[late(Workqueue::new(c"bcachefs_journal",
                              WqFlags::HIGHPRI | WqFlags::FREEZABLE | WqFlags::MEM_RECLAIM | WqFlags::PERCPU, 512),
               ENOMEM_fs_other_alloc)]
        pub wq: Late<Workqueue, StateLock>,
        #[late(Workqueue::new(c"bcachefs_journal_discard",
                              WqFlags::HIGHPRI | WqFlags::FREEZABLE | WqFlags::UNBOUND | WqFlags::MEM_RECLAIM, 512),
               ENOMEM_fs_other_alloc)]
        pub discard_wq: Late<Workqueue, StateLock>,

        pub flushing_seq: AtomicI64,
        /* each write's ref, held to the end of write_done() - past waking its
         * flushers: the filesystem's exit waits them out */
        #[pin]
        #[init(AtomicRef::new(()))]
        pub writes_in_flight: Placed<AtomicRef<()>, WritesInFlightAt>,
        pub oldest_seq_found_ondisk: Volatile<u64>,

        /*
         * Rewind ranges: keys from journal entries with seq
         * in (to, from] use overwrite entries instead of
         * btree_keys entries.
         */
        pub rewind_ranges: RewindRanges,

        /*
         * FIFO of journal entries whose btree updates have not yet been
         * written out.
         *
         * Each entry is a reference count. The position in the FIFO is the
         * entry's sequence number relative to @seq.
         *
         * The journal entry itself holds a reference count, put when the
         * journal entry is written out. Each btree node modified by the journal
         * entry also holds a reference count, put when the btree node is
         * written.
         *
         * When a reference count reaches zero, the journal entry is no longer
         * needed. When all journal entries in the oldest journal bucket are no
         * longer needed, the bucket can be discarded and reused.
         */
        #[pin]
        #[init(new_lock!(PinBuf { entries: Vec::new() }, zeroed(),
                         "Journal::pin_resize_lock"))]
        pub pin_resize_lock: Locked<PercpuRwSem, PinBuf, PinRange>,
        #[pin]
        pub(crate) pin_resize_work: ReffedWork<pin_resize, FsRoRef>,

        /* Flushes under-replicated pins when a device comes back: */
        #[pin]
        pub(crate) flush_degraded_work: ReffedWork<flush_degraded, FsRoRef>,

        /* Drops retired journal buckets reclaim is done with: buckets.rs */
        #[pin]
        pub(crate) drop_retired_work: ReffedWork<drop_retired, FreezeInPlace<FsWrites>>,

        pub replay_journal_seq: Volatile<u64>,

        /* the allocating write's: journal writes allocate one at a time, in order */
        #[pin]
        #[init(new_lock!(<- init_zeroed(), (), "Journal::write_alloc"))]
        pub write_alloc: Locked<Mutex, WriteAlloc>,

        #[pin]
        #[init(new_lock!(ReclaimLocked::new(), zeroed(), "Journal::reclaim_lock"))]
        pub reclaim_lock: Locked<Mutex, ReclaimLocked, ReclaimPublished>,
        /*
         * Used for waiting until journal reclaim has freed up space in the
         * journal:
         */
        pub reclaim_wait: EventCount,
        /* from reclaim_start() to reclaim_stop(): journal/reclaim.rs */
        #[pin]
        #[init(Daemon::new())]
        pub reclaim_thread: ReclaimThread,
        /* Its wakes that aren't kicks: it's started again, or an entry's open */
        pub reclaim_events: EventCount,
        pub next_reclaim: Volatile<Instant<Coarse>>,

        pub flush_in_progress: AtomicPtr<JournalEntryPin>,
        pub flush_in_progress_dropped: Volatile<bool>,
        /* its flush function, for messages: the pin can be freed under them */
        pub flush_in_progress_fn: AtomicPtr<c_void>,
        /* Woken as a pin's flush ends: journal/reclaim.rs */
        pub pin_flush_wait: EventCount,

        pub write_start_time: Volatile<Instant<Local>>,

        #[cfg(CONFIG_DEBUG_LOCK_ALLOC)]
        #[pin]
        #[init(crate::new_lockdep_map!("journal res"))]
        pub res_map: crate::locking::LockdepMap,
    }
}
const _: () = assert!(size_of::<JournalHot>() == align_of::<JournalHot>(),
                      "JournalHot is more than a cacheline");

impl Journal {
    pub fn fs(&self) -> &Fs {
        self.container()
    }
}

/*
 * journal_entry_res - reserve space in every journal entry:
 */
#[derive(MaybeZeroable)]
pub struct JournalEntryRes {
    /* written by entry_res_resize(), under j->lock */
    pub u64s: Volatile<u32>,
}

#[stable_enum(closed)]
#[mask(JournalCycleFlags: u32)]
#[repr(u32)]
pub enum JournalCycleFlag {
    must_close = 0,
    must_open = 1,
    force_close = 2,
}

/// How a journal reservation is got, beside its watermark.
#[stable_enum(closed)]
#[mask(JournalResFlags: u32)]
#[repr(u32)]
pub enum JournalResFlag {
    /// don't wait for room
    NONBLOCK,
    /// only check there's room: take no reservation
    CHECK,
}

impl Journal {
    /// For C, which writes what it changes through it as its locks allow.
    pub fn as_ptr(&self) -> *mut Journal {
        core::ptr::from_ref(self).cast_mut()
    }

    pub fn halted(&self) -> bool {
        self.reservations().cur_entry() == CurEntry::Error
    }

    /// journal_shutdown if it's halted.
    pub fn error(&self) -> Result<(), BchError> {
        if self.halted() {
            Err(Errcode::journal_shutdown.into())
        } else {
            Ok(())
        }
    }
}

impl CurEntry {
    /* The states but Open, past any offset an entry has room for: */
    const BLOCKED: u32 = (1 << 22) - 3;
    const CLOSED:  u32 = (1 << 22) - 2;
    const ERROR:   u32 = (1 << 22) - 1;

    /// The furthest an open entry's offset goes
    pub const OFFSET_MAX: u32 = Self::BLOCKED - 1;

    pub const fn from_bits(v: u32) -> Self {
        match v {
            Self::BLOCKED => CurEntry::Blocked,
            Self::CLOSED  => CurEntry::Closed,
            Self::ERROR   => CurEntry::Error,
            offset        => CurEntry::Open(offset),
        }
    }

    pub const fn into_bits(self) -> u32 {
        match self {
            CurEntry::Open(offset) => {
                ebug_assert!(offset <= Self::OFFSET_MAX, "an open journal entry's offset past OFFSET_MAX");
                offset
            }
            CurEntry::Blocked      => Self::BLOCKED,
            CurEntry::Closed       => Self::CLOSED,
            CurEntry::Error        => Self::ERROR,
        }
    }

    /// Open, or open and blocked
    pub fn is_open(self) -> bool {
        matches!(self, CurEntry::Open(_) | CurEntry::Blocked)
    }

    /// Its offset, if it's open with room for @u64s more of the @max it
    /// holds: one compare, as the other states encode past any @max
    #[inline(always)]
    pub fn room(self, u64s: u32, max: u32) -> Option<u32> {
        let offset = self.into_bits();
        (offset + u64s <= max).then_some(offset)
    }
}

impl ToText for CurEntry {
    fn to_text(&self, out: &mut Printbuf) {
        match self {
            CurEntry::Open(offset) => prt!(out, "{offset}"),
            CurEntry::Blocked      => prt!(out, "blocked"),
            CurEntry::Closed       => prt!(out, "closed"),
            CurEntry::Error        => prt!(out, "error"),
        }
    }
}

impl JournalResState {
    const COUNT_MAX: u32 = (1 << Self::BUF0_COUNT_BITS) - 1;

    const fn count_offset(idx: u32) -> u32 {
        Self::BUF0_COUNT_OFFSET as u32 + idx * Self::BUF0_COUNT_BITS as u32
    }

    /// Ring slot @idx's buf's refs
    pub fn count(self, idx: u32) -> u32 {
        (self.into_bits() >> Self::count_offset(idx)) as u32 & Self::COUNT_MAX
    }

    /// A ref on idx()'s buf - false, and none, if its count is full.
    pub fn inc(&mut self) -> bool {
        let idx = self.idx();
        if self.count(idx) == Self::COUNT_MAX {
            return false;
        }
        *self = Self::from_bits(self.into_bits() + (1 << Self::count_offset(idx)));
        true
    }
}

const _: () = assert!(JournalResState::IDX_BITS == JOURNAL_STATE_BUF_BITS as usize,
                      "journal_res_state: idx, a ring slot");
const _: () = assert!(JournalResState::BUF1_COUNT_OFFSET == JournalResState::count_offset(1) as usize &&
                      JournalResState::BUF2_COUNT_OFFSET == JournalResState::count_offset(2) as usize &&
                      JournalResState::BUF3_COUNT_OFFSET == JournalResState::count_offset(3) as usize,
                      "journal_res_state: the buf counts in order");

impl AtomicJournalResState {
    /// A ref put on ring slot @idx's buf: the state after.
    #[inline]
    fn buf_put(&self, idx: u32) -> JournalResState {
        let d = 1u64 << JournalResState::count_offset(idx);
        JournalResState::from_bits(self.0.fetch_sub(d, SeqCst) - d)
    }

    #[inline]
    fn load_acquire(&self) -> JournalResState {
        JournalResState::from_bits(self.0.load(Acquire))
    }
}

impl Journal {
    /// j->reservations, as it is now.
    #[inline]
    pub fn reservations(&self) -> JournalResState {
        self.lock.hot.reservations.load(Relaxed)
    }

    /// @f of the state swapped in, retried until it sticks: Ok(the state before
    /// it), or Err(the state @f gave None for).
    #[inline]
    pub fn reservations_update(&self, f: impl FnMut(JournalResState) -> Option<JournalResState>)
        -> Result<JournalResState, JournalResState>
    {
        self.lock.hot.reservations.fetch_update(SeqCst, Relaxed, f)
    }

    /// A ref put on ring slot @idx's buf: the state after.
    #[inline]
    pub fn state_buf_put(&self, idx: u32) -> JournalResState {
        self.lock.hot.reservations.buf_put(idx)
    }

    /// @seq's buf's reservation count in @s, 0 for a seq too old to have one.
    pub fn state_seq_count(&self, s: JournalResState, seq: u64) -> u32 {
        if self.fs().journal_cur_seq().wrapping_sub(seq) < u64::from(JOURNAL_STATE_BUF_NR) {
            s.count((seq & u64::from(JOURNAL_STATE_BUF_MASK)) as u32)
        } else {
            0
        }
    }
}

impl ToText for Journal {
    fn to_text(&self, out: &mut Printbuf) {
        self.debug_to_text(out)
    }
}

impl Fs {
    /// Write a journal entry with nothing in it but metadata, and wait for
    /// it to be flushed.
    pub fn journal_meta(&self) -> Result<(), BchError> {
        self.journal.meta()
    }

    /// Ask the journal not to flush seqs [@start, @end), whose entries hold
    /// nothing that needs it - false if it can't: one's been flushed.
    pub fn journal_noflush_seq(&self, start: u64, end: u64) -> bool {
        self.journal.noflush_seq(start, end)
    }

    /// What every journal entry reserves for @res, made @u64s.
    pub fn journal_entry_res_resize(&self, res: &JournalEntryRes, u64s: u32) {
        self.journal.entry_res_resize(res, u64s)
    }

    /// Advance the rewind limit to @seq: buckets emptied before it may be
    /// discarded, once a journal flush has the limit on disk.
    pub fn journal_advance_rewind_seq(&self, seq: u64) {
        self.journal.advance_rewind_seq(seq)
    }

    /// Start writes of whatever's ready to be written.
    pub fn journal_do_writes(&self) {
        self.journal.do_writes()
    }

    pub fn journal_reclaim_to_text(&self, out: &mut Printbuf) {
        self.journal.reclaim_to_text(out)
    }

    /* journal_replicas, or metadata_replicas when it isn't set: */
    pub fn journal_replicas(&self) -> u32 {
        let opts = self.opts();
        match opts.journal_replicas.get() {
            0 => opts.metadata_replicas.get().into(),
            r => r.into(),
        }
    }
}

fn state_idx(seq: u64) -> u32 {
    (seq & u64::from(JOURNAL_STATE_BUF_MASK)) as u32
}

/// How the open entry is closed: to be written, putting its ref with the pins
/// held - or by a halt, which needn't hold them.
#[derive(Clone, Copy)]
enum Close<'a> {
    Closed(&'a PinsRead<'a>),
    Error,
}

/// The journal blocked, as long as it lives: no reservations, the open entry
/// closed and its writes quiesced. Blocks nest.
pub struct JournalBlocked<'a>(&'a Journal);

impl Drop for JournalBlocked<'_> {
    fn drop(&mut self) {
        self.0.unblock()
    }
}

impl Journal {
    fn cur_buf(&self, g: &JournalGuard<'_>) -> &JournalBuf {
        self.in_flight.locked(g).get(self.fs().journal_cur_seq()).expect("the open journal entry is in flight")
    }

    fn entry_overhead(&self) -> i64 {
        (size_of::<Head<Jset>>() / size_of::<u64>()) as i64 + i64::from(self.lock.entry_u64s_reserved.get())
    }

    #[cold]
    fn buf_to_text(&self, out: &mut Printbuf, g: &JournalGuard<'_>, buf: &JournalBuf, seq: u64) {
        let s = self.reservations();
        let b = g.get_of(&buf.bits);

        prt!(out, "seq:\t{seq}\n");
        let mut indent = out.indent(2);
        let out = &mut *indent;

        if !b.write_started() {
            prt!(out, "refcount:\t{}\n", s.count(state_idx(seq)));
        }

        prt!(out, "write:\t");
        match g.get_of(&buf.write) {
            Some(w) => w.to_text(out),
            None    => prt!(out, "none\n"),
        }
        buf.data.to_text(g, out);

        let w = buf.wait_word().load(Relaxed);
        prt!(out, "waiters:\t{}\n", if w.is_null() {
            "none"
        } else if w == JOURNAL_BUF_NOT_IN_FLIGHT {
            "not in flight"
        } else if w == JOURNAL_BUF_NOFLUSH {
            "noflush"
        } else if w == JOURNAL_BUF_FLUSH_NO_WAIT {
            "flush no wait"
        } else if w == JOURNAL_BUF_FLUSH {
            "flush"
        } else {
            "(waiters)"
        });

        prt!(out, "flags:\t");
        for (set, name) in [(b.separate_flush(),             "separate_flush "),
                            (b.need_flush_to_write_buffer(), "need_flush_to_write_buffer "),
                            (b.flush_only(),                 "flush_only "),
                            (b.write_started(),              "write_started "),
                            (b.write_allocated(),            "write_allocated "),
                            (b.write_done(),                 "write_done")] {
            if set {
                prt!(out, "{name}");
            }
        }
        out.newline();
    }

    #[cold]
    fn bufs_to_text(&self, out: &mut Printbuf, g: &JournalGuard<'_>) {
        let _f = MemallocFlags::noreclaim();

        if out.nr_tabstops() == 0 {
            out.tabstop_push(24);
        }

        for (seq, buf) in self.in_flight.locked(g).iter_indexed() {
            self.buf_to_text(out, g, buf, seq);
        }
        prt!(out, "last buf {}\n", if self.reservations().cur_entry().is_open() { "open" } else { "closed" });
    }

    /*
     * Detect stuck journal conditions and trigger shutdown. Technically the journal
     * can end up stuck for a variety of reasons, such as a blocked I/O, journal
     * reservation lockup, etc. Since this is a fatal error with potentially
     * unpredictable characteristics, we want to be fairly conservative before we
     * decide to shut things down.
     *
     * Consider the journal stuck when it appears full with no ability to commit
     * btree transactions, to discard journal buckets, nor acquire priority
     * (reserved watermark) reservation.
     */
    fn error_check_stuck(&self, error: BchError, watermark: Watermark) -> bool {
        let fs = self.fs();
        let ret = !self.lock.can_discard.get() &&
            self.lock.seq_ondisk.get() == fs.journal_cur_seq() &&
            self.lock.cur_entry_error.load().is_some() &&
            watermark >= Watermark::reclaim;

        if ret {
            let mut msg = fs.log().msg();
            msg.set_suppressed(true); /* only print once, when we go ERO */

            prt!(&mut *msg, "Journal stuck! Have a pre-reservation but journal full (error {})", error);

            self.to_text(&mut msg);

            fs.emergency_read_only(&mut msg);
        }

        ret
    }

    /*
     * Final processing when the last reference of a journal buffer has been
     * dropped. Drop the pin list reference acquired at journal entry open and write
     * the buffer, if requested.
     */
    fn buf_put_final(&self, pins: &PinsRead<'_>, g: &mut JournalGuard<'_>, seq: u64) {
        if pins.seq_put(seq) {
            self.update_last_seq(pins, g);
        }
        self.do_writes_locked(g);

        /*
         * Waiters include __bch2_next_write_buffer_flush_journal_buf(),
         * when quiescing an open journal entry journal_res_get_slowpath()
         * waiters blocked on journal_max_open — the refcount drop may have
         * enabled do_writes_locked() to advance seq_write_started above).
         */
        self.wake_async_wait();
    }

    fn buf_put_locked(&self, pins: &PinsRead<'_>, g: &mut JournalGuard<'_>, seq: u64) {
        let idx = state_idx(seq);
        if self.state_buf_put(idx).count(idx) == 0 {
            self.buf_put_final(pins, g, seq);
        }
    }

    #[inline]
    fn buf_put(&self, seq: u64) {
        let idx = state_idx(seq);
        let s = self.state_buf_put(idx);
        if s.count(idx) == 0 {
            self.buf_put_last(seq);
        } else if unlikely(s.cur_entry() == CurEntry::Blocked) {
            self.wake_async_wait();
        }
    }

    #[inline(never)]
    fn buf_put_last(&self, seq: u64) {
        let pins = self.pins();
        self.buf_put_final(&pins, &mut self.lock.lock(), seq);
    }

    /// Entries written into @res, from where it's at, using all of it: what @f
    /// doesn't write is empty entries.
    pub fn res_append_entries<R>(&self, res: &mut JournalRes, f: impl FnOnce(&mut JsetEntryWriter<'_>) -> R) -> R {
        ebug_assert!(res.ref_, "entries into a journal reservation not held");

        /*
         * Fastpath access to the staging buffer (jset) for a held reservation. No
         * lock required: the reservation holds a count on the ring slot's state
         * index, so the slot still points at the data for res->seq until the
         * reservation is released.
         */
        let data = self.lock.hot.ring_data[state_idx(res.seq) as usize].load(Relaxed);
        // SAFETY: the jset's body follows its header, and @res's range of it
        // is @res's alone while it's held
        let buf = unsafe { core::slice::from_raw_parts_mut(data.add(1).cast::<u64>().add(res.offset as usize),
                                                           res.u64s.into()) };
        let mut w = JsetEntryWriter::new(buf);
        let ret = f(&mut w);
        while w.push(JsetEntry::new(0, 0, jset_entry_btree_keys::keys(List::empty()))).is_ok() {}

        res.offset += u32::from(res.u64s);
        res.u64s = 0;
        ret
    }

    /*
     * This function releases the journal write structure so other threads can
     * then proceed to add their keys as well.
     */
    #[inline]
    pub fn res_put(&self, res: &mut JournalRes) {
        if !res.ref_ {
            return;
        }

        #[cfg(CONFIG_DEBUG_LOCK_ALLOC)]
        self.res_map.release(0);

        if unlikely(res.u64s != 0) {
            self.res_pad(res);
        }

        self.buf_put(res.seq);

        res.ref_ = false;
    }

    /// A reservation put with room it didn't write: filled with empty entries.
    #[cold]
    #[inline(never)]
    fn res_pad(&self, res: &mut JournalRes) {
        self.res_append_entries(res, |_| ());
    }

    #[inline(always)]
    fn res_get_fast(&self, res: &mut JournalRes, watermark: Watermark, flags: JournalResFlags) -> bool {
        let u64s = u32::from(res.u64s);
        let mut check_ok = false;
        let mut offset = 0;
        let Ok(old) = self.reservations_update(|old| {
            let mut new = old;

            /*
             * Check if there is still room in the current journal
             * entry, smp_rmb() guarantees that reads from reservations.counter
             * occur before accessing cur_entry_u64s:
             */
            fence(Acquire);
            offset = new.cur_entry().room(u64s, self.lock.hot.cur_entry_u64s.get())?;

            ebug_assert!(new.count(new.idx()) != 0, "journal entry open with no ref on its buf");

            if watermark < self.watermark() {
                return None;
            }

            new.set_cur_entry(CurEntry::Open(offset + u64s));

            /*
             * If the refcount would overflow, we have to wait:
             * XXX - tracepoint this:
             */
            if !new.inc() {
                return None;
            }

            if flags.contains(JournalResFlags::CHECK) {
                check_ok = true;
                return None;
            }

            Some(new)
        }) else {
            return check_ok;
        };

        res.ref_ = true;
        res.offset = offset;
        let seq = self.lock.hot.res_seq.load(Relaxed) as u64;
        res.seq = seq - (seq.wrapping_sub(u64::from(old.idx())) & u64::from(JOURNAL_STATE_BUF_MASK));
        res.has_overwrites = self.lock.hot.ring_has_overwrites[state_idx(res.seq) as usize].get();
        true
    }

    #[inline(always)]
    pub fn res_get(&self, res: &mut JournalRes, u64s: u32, watermark: Watermark, flags: JournalResFlags,
                   trans: Option<&TransAttempt<'_>>)
        -> Result<(), BchError>
    {
        self.res_get_waiting(res, u64s, watermark, flags, |ev, cond, deadline| match trans {
            Some(trans) => trans.wait_until_deadline(ev, || cond().then_some(()), deadline).is_some(),
            None => ev.wait_until(Sleep::UNINTERRUPTIBLE.until(deadline), || cond().then_some(())).is_ok(),
        })
    }

    /// res_get(), blocking with @wait: wait_until_deadline() as the caller's
    /// transaction does it.
    #[inline(always)]
    pub fn res_get_waiting(&self, res: &mut JournalRes, u64s: u32, watermark: Watermark, flags: JournalResFlags,
                           mut wait: impl FnMut(&EventCount, &mut dyn FnMut() -> bool, Option<Deadline<Coarse>>) -> bool)
        -> Result<(), BchError>
    {
        ebug_assert!(!res.ref_, "journal reservation taken while holding one");
        ebug_assert!(self.flags.get(JournalFlag::running), "journal reservation before the journal is running");
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        {
            let t = self.stop_thread.get();
            assert!(t.is_none() || t == Some(crate::os::kernel::ThreadId::current()) || self.halted(),
                    "journal reservation after the journal stopped");
        }

        res.u64s = u64s as u16;

        if !self.res_get_fast(res, watermark, flags) {
            self.res_get_slowpath(res, watermark, flags, &mut wait)?;
        }

        if !flags.contains(JournalResFlags::CHECK) {
            #[cfg(CONFIG_DEBUG_LOCK_ALLOC)]
            self.res_map.acquire(flags.contains(JournalResFlags::NONBLOCK), true, 0);
            ebug_assert!(res.ref_, "journal reservation got, with no ref");
            assert!(res.seq != 0, "journal reservation got, with no seq");
        }
        Ok(())
    }

    /*
     * Close the currently-open journal entry. No recursion — callers that want
     * the close-then-maybe-open behavior of the prior __journal_entry_close go
     * through cycle_locked() instead.
     */
    fn entry_close(&self, g: &mut JournalGuard<'_>, how: Close<'_>) {
        let fs = self.fs();
        let closed = match how {
            Close::Closed(_) => CurEntry::Closed,
            Close::Error => CurEntry::Error,
        };

        let Ok(old) = self.reservations_update(|old| {
            (old.cur_entry() != CurEntry::Error && old.cur_entry() != closed)
                .then_some(old.with_cur_entry(closed))
        }) else {
            return;
        };

        let offset = match (old.cur_entry(), g.cur_entry_if_blocked) {
            (CurEntry::Open(offset), _) |
            (CurEntry::Blocked, CurEntry::Open(offset)) => offset,
            (CurEntry::Blocked, was) => panic!("journal entry blocked from {was:?}, not open"),
            (CurEntry::Closed | CurEntry::Error, _) => return,
        };

        let seq = fs.journal_cur_seq();

        let buf = self.in_flight.locked(g).get(seq).expect("the open journal entry is in flight");
        /* Close out old buffer: */
        let h = buf.data.header(g);
        h.set_u64s(offset as usize);
        let entry_bytes = size_of::<Head<Jset>>() + h.u64s() * size_of::<u64>();

        if let Close::Closed(pins) = how {
            let bytes = entry_bytes.next_power_of_two();

            pins.seq_set_bytes(seq, bytes as u32);
            g.dirty_entry_bytes += bytes;
        }

        fs.event_trace(events::journal_entry_close, |out| {
            let _f = MemallocFlags::noreclaim();

            prt!(out, "entry size: {}\n", HumanReadable(entry_bytes as u64));
            let _g = MemallocFlags::for_gfp(flags::NOWAIT);
            let _ = prt_current_backtrace(out, 0);
        });

        let u64s_reserved = *g.get_of(&buf.u64s_reserved);
        let sectors = ((entry_bytes + u64s_reserved as usize * size_of::<u64>())
            .next_multiple_of(512 << fs.block_bits()) >> 9) as u32;
        if unlikely(sectors > *g.get_of(&buf.sectors)) {
            let _f = MemallocFlags::noreclaim();
            let mut msg = fs.log().msg();
            prt!(&mut *msg, "journal entry overran reserved space: {sectors} > {}\n", g.get_of(&buf.sectors));
            prt!(&mut *msg, "buf u64s {offset} u64s reserved {u64s_reserved} cur_entry_u64s {} block_bits {}\n",
                 self.lock.hot.cur_entry_u64s.get(),
                 fs.block_bits());
            fs.emergency_read_only_locked(&mut msg, g);
            return;
        }

        *g.get_mut_of(&buf.sectors) = sectors;

        /*
         * We have to set last_seq here, _before_ opening a new journal entry:
         *
         * A threads may replace an old pin with a new pin on their current
         * journal reservation - the expectation being that the journal will
         * contain either what the old pin protected or what the new pin
         * protects.
         *
         * After the old pin is dropped j->last_seq won't include the old
         * pin, so we can only write the updated last_seq on the entry that
         * contains whatever the new pin protects.
         *
         * Restated, we can _not_ update last_seq for a given entry if there
         * could be a newer entry open with reservations/pins that have been
         * taken against it.
         *
         * Hence, we want update/set last_seq on the current journal entry right
         * before we open a new one:
         */
        let last_seq = self.lock.last_seq.get();
        *g.get_mut_of(&buf.last_seq) = last_seq;
        let h = buf.data.header(g);
        h.last_seq.set(last_seq);
        assert!(last_seq <= h.seq.get(), "journal entry {seq} closed with last_seq {last_seq}, past it");

        /*
         * bch2_journal_halt may or may not be called with pin_resize_lock held,
         * and we don't have a recursive version of this lock.
         *
         * So, on emergency ERO skip the journal_buf_put - this leaks a ref, but
         * it's for updating last_seq, so it's ok:
         */
        match how {
            Close::Closed(pins) => {
                self.buf_put_locked(pins, g, seq);
                self.space_available(g);
            }
            Close::Error => {
                let idx = state_idx(seq);
                if self.state_buf_put(idx).count(idx) == 0 {
                    self.do_writes_locked(g);
                }
            }
        }
    }

    /*
     * Open a new journal entry. No recursion — the post-open "must close
     * immediately" check lives in cycle_locked() now.
     */
    fn entry_open(&self, pins: &PinsRead<'_>, g: &mut JournalGuard<'_>) -> Result<(), BchError> {
        let fs = self.fs();

        if self.reservations().cur_entry().is_open() {
            return Ok(());
        }

        if self.lock.blocked.get() != 0 {
            return fs.throw(Errcode::journal_blocked);
        }

        if let Some(e) = self.lock.cur_entry_error.load() {
            return Err(e);
        }

        self.error()?;

        if self.pin_range().used() >= self.pin_range().pin_size.get() {
            return fs.throw(Errcode::journal_pin_full);
        }

        /*
         * Grow the fifo when it's more than half full, before the low_on_pin
         * watermark (3/4 full) throttles - up to JOURNAL_PIN_MAX, past which
         * low_on_pin is all there is; or shrink an over-size one, from a mount
         * that found more than that dirty, once reclaim has caught up.
         * queue_work is idempotent — subsequent triggers while a resize is
         * pending coalesce. Off the open path because some callers hit it with
         * btree locks held (JournalResFlags::NONBLOCK) and can't tolerate the
         * alloc/sleep.
         */
        if self.pin_fifo_want_resize() {
            self.pin_resize_work.queue(&self.wq);
        }

        /*
         * Need room in in_flight and a pre-allocated data buffer;
         * the data buffer is topped up by journal_buf_prealloc() outside of
         * j->lock.
         *
         * Require two free slots, not one: the entry opened below takes one,
         * and we must keep >= 1 free so a JOURNAL_BUF_NOT_IN_FLIGHT slot always
         * exists past the open entry. __bch2_journal_flush_seq_async()'s forward
         * walk relies on that sentinel to terminate — a full in_flight would wrap
         * back onto a live entry.
         */
        if self.in_flight.locked(g).free() < 2 {
            return fs.throw(Errcode::journal_max_in_flight);
        }

        let cur_seq = fs.journal_cur_seq();

        if self.reservations().count(state_idx(cur_seq + 1)) != 0 {
            return fs.throw(Errcode::journal_max_open);
        }

        if unlikely(cur_seq >= JOURNAL_SEQ_MAX) {
            let _f = MemallocFlags::noreclaim();
            let mut msg = fs.log().msg();
            prt!(&mut *msg, "cannot start: journal seq overflow\n");
            fs.emergency_read_only_locked(&mut msg, g);
            return fs.throw(Errcode::journal_shutdown);
        }

        if unlikely(fs.journal_seq_is_blacklisted(cur_seq + 1, false)) {
            let _f = MemallocFlags::noreclaim();
            let mut msg = fs.log().msg();
            prt!(&mut *msg, "attempting to open blacklisted journal seq {}\n", cur_seq + 1);
            fs.emergency_read_only_locked(&mut msg, g);
            return fs.throw(Errcode::journal_shutdown);
        }

        let Some((free_idx, free_size)) = g.free.iter().map(|(b, _)| b.size()).enumerate().max_by_key(|&(_, s)| s) else {
            return fs.throw(Errcode::journal_buf_enomem);
        };

        assert!(g.cur_entry_sectors != 0, "opening a journal entry with no room for one on disk");

        let sectors = g.cur_entry_sectors.min(free_size >> 9);

        let u64s = (i64::from(sectors << 9) / size_of::<u64>() as i64 - self.entry_overhead())
            .clamp(0, i64::from(CurEntry::OFFSET_MAX));

        if u64s <= g.early_journal_entries.u64s() as i64 {
            return fs.throw(Errcode::journal_full);
        }

        let was_empty = self.pin_range().used() == 0;

        /*
         * The fifo_push() needs to happen at the same time as j->seq is
         * incremented for j->last_seq to be calculated correctly
         */
        let seq = (self.lock.seq.fetch_add(1, SeqCst) + 1) as u64;
        Self::activity_tick(g, self.entries_in_flight());
        self.lock.hot.res_seq.store(seq as i64, Relaxed);
        pins.push(seq);

        let has_overwrites = fs.opts().journal_transaction_names.get();

        /* Claim the pre-allocated data buffer */
        let (mut data, write) = g.free.swap_remove(free_idx);
        if data.head().seq.get() == 0 {
            fs.event_inc(events::journal_buf_alloc);
        } else {
            fs.event_inc(events::journal_buf_spare);
        }

        data.bytes_mut()[..size_of::<Head<Jset>>()].fill(0);
        data.head_mut().seq.set(seq);
        data.head_mut().set_u64s(0);

        /*
         * What was journalled before the journal started, as the body's first
         * reservation: no other is taken till the entry's opened below.
         */
        let early = mem::take(&mut g.early_journal_entries);
        data.append_entries(|w| w.push_list(&early).expect("the early entries, in an entry with room for them"));
        let data_ptr = data.as_ptr();

        /*
         * The new seq's slot, reset in place: all of it but the wait word,
         * which flushers read without j->lock.
         */
        let disk_sectors = g.cur_entry_sectors;
        let buf = self.in_flight.locked(g).get(seq).expect("the entry being opened, in flight");
        buf.data.put(g, data);
        *g.get_mut_of(&buf.write) = Some(write);
        *g.get_mut_of(&buf.last_seq) = 0;
        *g.get_mut_of(&buf.sectors) = sectors;
        *g.get_mut_of(&buf.disk_sectors) = disk_sectors;
        *g.get_mut_of(&buf.u64s_reserved) = self.lock.entry_u64s_reserved.get();
        *g.get_mut_of(&buf.bits) = JournalBufBits::new()
            .with_need_flush_to_write_buffer(true)
            .with_has_overwrites(has_overwrites)
            .with_flush_only(sectors > g.cur_entry_sectors_noflush ||
                             seq >= self.lock.flushed_seq_ondisk.get() + JOURNAL_UNFLUSHED_MAX);

        *g.get_mut_of(&buf.key) = JsetExtent::empty();

        /* if filesystem is clean, the first journal write must be a flush */
        if fs.sb.clean.get() {
            self.flags.set(JournalFlag::need_flush_write, true);
        }

        /*
         * last_seq_ondisk == seq means the journal was clean before this entry
         * (the on-disk last_seq has caught up to seq - nothing older is pinned):
         * this is the clean->dirty transition. Stamp it FLUSH_NO_WAIT so it's
         * forced to a flush write (its completion marks the fs dirty), but
         * flushers don't wait on it - they'd be signalled before that mark lands.
         * Leave flush_wait alone; its waiters migrate onto the next entry, which
         * completes only after this entry's superblock write.
         *
         * This doesn't re-arm on an empty forced flush the way a "journal was
         * empty" test would: the entry pins itself while in flight, so its
         * recorded last_seq is its own seq, and last_seq_ondisk only catches back
         * up to a new seq once the journal is genuinely clean again.
         */
        let new_first = if self.lock.last_seq_ondisk.get() == seq {
            JOURNAL_BUF_FLUSH_NO_WAIT
        } else {
            self.flush_wait.swap(ptr::null_mut(), SeqCst)
        };

        let was = buf.wait_word().swap(new_first, SeqCst);
        assert!(was == JOURNAL_BUF_NOT_IN_FLIGHT, "journal seq {seq} opened on a slot still in flight");

        /*
         * Publish to the reservation fastpath ring slot. Must happen before
         * the atomic reservation-state cmpxchg below so that reservations on
         * the new state idx see the ring slot populated.
         */
        let idx = state_idx(seq);
        self.lock.hot.ring_data[idx as usize].store(data_ptr, Relaxed);
        g.published().hot.ring_has_overwrites[idx as usize].set(has_overwrites);

        /*
         * Must be set before marking the journal entry as open:
         */
        g.published().hot.cur_entry_u64s.set(u64s as u32);

        let _ = self.reservations_update(|old| {
            assert!(old.cur_entry() != CurEntry::Error, "journal entry opened on a halted journal");

            let mut new = old.with_idx((old.idx() + 1) & JOURNAL_STATE_BUF_MASK);
            assert!(new.count(new.idx()) == 0, "journal seq {seq} opened on a ring slot with refs");
            assert!(new.idx() == idx, "journal seq {seq} opened on ring slot {}", new.idx());

            new.inc();

            /* Handle any already added entries */
            Some(new.with_cur_entry(CurEntry::Open(early.u64s() as u32)))
        });

        self.wake_async_wait();

        if was_empty {
            self.reclaim_wake();
        }

        drop(early);

        self.write_work.queue(Own, Deadline::after(Duration::from_millis(fs.opts().journal_flush_delay.get().into()),
                                                   Slack::Quarter));

        Ok(())
    }

    /// Whether anything's on flush_wait - a hint, racing its adds and wakes.
    fn flush_waiting(&self) -> bool {
        !self.flush_wait.load(Relaxed).is_null()
    }

    fn has_flush_waiters(&self, g: &JournalGuard<'_>) -> bool {
        self.flush_waiting() ||
            (self.reservations().cur_entry().is_open() && self.cur_buf(g).must_flush())
    }

    fn should_cycle_for_flush_waiters(&self, g: &JournalGuard<'_>) -> bool {
        if self.reservations().cur_entry().is_open() {
            self.has_flush_waiters(g) && self.in_flight.locked(g).len() <= 1
        } else {
            self.flush_waiting()
        }
    }

    fn should_close(&self, g: &JournalGuard<'_>, flags: JournalCycleFlags) -> bool {
        if !self.reservations().cur_entry().is_open() {
            return false;
        }

        if flags.contains(Cycle::must_open) {
            return true;
        }

        if !flags.contains(Cycle::must_close) && !self.cur_buf(g).must_flush() {
            return false;
        }

        flags.contains(Cycle::force_close) || self.in_flight.locked(g).len() <= 1
    }

    fn should_open(&self, flags: JournalCycleFlags) -> bool {
        !self.reservations().cur_entry().is_open() &&
            (flags.contains(Cycle::must_open) || self.flush_waiting())
    }

    /*
     * Cycle the journal entry state between closed and open as needed.
     *
     * This replaces the prior mutually-recursive __journal_entry_close ↔
     * journal_entry_open. The two transitions have natural "and now maybe
     * do the other" tails:
     *   - close: a flush_wait waiter wants the new entry to absorb it
     *   - open:  the just-opened entry must flush immediately (must_flush)
     * Folding both tails into a loop here makes the state machine explicit.
     *
     * @flags: must_close closes the current entry, once older writes
     *         have drained, even if no flush waiter currently requires it;
     *         force_close skips the older-write throttle for callers
     *         that must close immediately; must_open opens a fresh
     *         entry for a following reservation.
     *
     * Returns: error from open if open was attempted and failed, else 0.
     */
    pub(crate) fn cycle_locked(&self, pins: &PinsRead<'_>, g: &mut JournalGuard<'_>,
                               mut flags: JournalCycleFlags) -> Result<(), BchError> {
        loop {
            if flags.is_empty() && !self.should_cycle_for_flush_waiters(g) {
                return Ok(());
            }

            if self.should_close(g, flags) {
                self.entry_close(g, Close::Closed(pins));
            }

            flags -= Cycle::must_close | Cycle::force_close;

            if !self.should_open(flags) {
                return Ok(());
            }

            self.entry_open(pins, g)?;

            flags -= Cycle::must_open;
        }
    }

    pub fn cycle(&self, flags: JournalCycleFlags) {
        let pins = self.pins();
        let _ = self.cycle_locked(&pins, &mut self.lock.lock(), flags);
    }

    pub(crate) fn halt_locked(&self, g: &mut JournalGuard<'_>) {
        self.entry_close(g, Close::Error);
        self.callers_return(g);
        if self.lock.err_seq.get() == 0 {
            g.published().err_seq.set(self.fs().journal_cur_seq());
        }
        self.wake_async_wait();

        /*
         * Wake flush waiters who'd otherwise be parked indefinitely once
         * we enter error state: no future write_done will fire, so the
         * usual per-write wake-ups (and reclaim-side wake-ups) won't reach
         * them. They re-check on wake, see the journal is shutting down,
         * and return the appropriate error.
         */
        if let Some(waiters) = Waiters::take(&self.flush_wait, ptr::null_mut()) {
            waiters.wake();
        }
        self.reclaim_flush_wait.wake();
        // commits throttled on node writes, which won't come now
        self.fs().btree.cache.nr_in_flight_wait.wake();
    }

    pub fn halt(&self) {
        self.halt_locked(&mut self.lock.lock())
    }

    fn quiesced(&self) -> bool {
        let pins = self.pins();
        let mut g = self.lock.lock();
        let ret = self.lock.seq.load(Relaxed) as u64 == self.lock.seq_ondisk.get();

        if !ret {
            let _ = self.cycle_locked(&pins, &mut g, Cycle::must_close);
        }
        ret
    }

    fn quiesce(&self) {
        let Ok(()) = self.async_wait.wait_until(Sleep::UNINTERRUPTIBLE, || self.quiesced().then_some(()));
    }

    /*
     * Shutdown-only quiesce: bch2_journal_quiesce() waits for writes to have
     * landed on disk, but journal_write_done() still has bookkeeping to do after
     * the write completes - notably bch2_journal_update_last_seq_ondisk() and
     * replicas_refs_put(), which is what triggers the final mark_clean via
     * __replicas_entry_kill() + bch2_write_super(). Wait for all of that to
     * drain so the fs ends up marked clean.
     *
     * On journal error, flushed_seq_ondisk stops advancing (the update path in
     * journal_write_done is gated on !j->err_seq), so fall back to the regular
     * quiesce condition (seq == seq_ondisk), which always terminates since
     * seq_ondisk is updated unconditionally for every completed write. Handles
     * the race where the journal transitions to error state mid-wait.
     */
    fn shutdown_quiesced(&self) -> bool {
        let pins = self.pins();
        let mut g = self.lock.lock();
        let seq = self.lock.seq.load(Relaxed) as u64;
        let ret = (if self.error().is_err() {
            seq == self.lock.seq_ondisk.get()
        } else {
            seq == self.lock.flushed_seq_ondisk.get()
        }) && !self.flush_waiting();

        if !ret {
            let _ = self.cycle_locked(&pins, &mut g, Cycle::must_close);
        }
        ret
    }

    pub fn shutdown_quiesce(&self) {
        let Ok(()) = self.async_wait.wait_until(Sleep::UNINTERRUPTIBLE, || self.shutdown_quiesced().then_some(()));
    }

    pub(crate) fn entries_in_flight(&self) -> u64 {
        (self.lock.seq.load(Relaxed) as u64).saturating_sub(self.lock.seq_ondisk.get())
    }

    pub(crate) fn activity_tick(g: &mut JournalGuard<'_>, in_flight: u64) {
        let ticks = g.activity_at.elapsed().ticks() / ACTIVITY_TICK.ticks();
        g.activity_at = g.activity_at + Duration::from_ticks(ticks * ACTIVITY_TICK.ticks());
        g.activity = g.activity.saturating_sub(ticks).max(in_flight);
    }

    pub(crate) fn spares_want(g: &JournalGuard<'_>, in_flight: u64) -> usize {
        (g.activity + 1).saturating_sub(in_flight) as usize
    }

    pub(crate) fn spares_trim_at(&self, g: &JournalGuard<'_>) -> Option<Deadline<Coarse>> {
        let spares = g.free.len() as u64;
        if spares < 2 {
            return None;
        }
        let ticks = g.activity.saturating_sub(spares - 2 + self.entries_in_flight()) as u32;
        Some(Deadline::at(g.activity_at + ACTIVITY_TICK * ticks, ACTIVITY_TICK))
    }

    pub(crate) fn spares_trim(&self) {
        loop {
            let extra = {
                let mut g = self.lock.lock();
                if g.free.len() <= Self::spares_want(&g, self.entries_in_flight()) {
                    return;
                }
                let smallest = g.free.iter().enumerate().min_by_key(|(_, (b, _))| b.size()).map_or(0, |(i, _)| i);
                g.free.swap_remove(smallest)
            };
            /* kvfree can sleep */
            drop(extra);
        }
    }

    fn buf_prealloc<'a>(&'a self, mut g: JournalGuard<'a>) -> JournalGuard<'a> {
        let buf_size = self.lock.buf_size_want.get();

        if g.free.iter().any(|(b, _)| b.size() >= buf_size) {
            return g;
        }

        drop(g);
        let new = jset_buf_alloc(buf_size);
        g = self.lock.lock();

        let Ok(new) = new else {
            return g;
        };

        if let Err(full) = g.free.try_push(new) {
            drop(g);
            /* kvfree can sleep */
            drop(full);
            g = self.lock.lock();
        }
        g
    }

    /*
     * Close any blocked-state stats that the slowpath wait may have opened. Called
     * on every __journal_res_get() success so durations reflect "for how long was
     * a writer blocked on this condition". Cheap when nothing was open
     * (track_event_change is a single compare-against-prior-state).
     *
     * blocked_journal_blocked and blocked_journal_max_in_flight are *not* closed
     * here: those track the actual system condition (j->blocked / journal write
     * in-flight count) and have their own close sites tied to the condition
     * clearing.
     */
    fn res_unblocked(&self) {
        let fs = self.fs();
        for t in [TimeStat::blocked_journal_max_open,
                  TimeStat::blocked_journal_full,
                  TimeStat::blocked_journal_pin_full,
                  TimeStat::blocked_journal_buf_enomem,
                  TimeStat::blocked_journal_stuck] {
            fs.time(t).track_event_change(false);
        }
    }

    fn __res_get(&self, res: &mut JournalRes, watermark: Watermark, flags: JournalResFlags) -> Result<(), BchError> {
        let fs = self.fs();

        let ret = loop {
            if self.res_get_fast(res, watermark, flags) {
                break Ok(());
            }

            self.error()?;

            if self.lock.blocked.get() != 0 {
                return fs.throw(Errcode::journal_blocked);
            }

            if watermark < self.watermark() {
                break fs.throw(Errcode::journal_full);
            }

            let pins = self.pins();
            let mut g = self.buf_prealloc(self.lock.lock());

            /*
             * Recheck after taking the lock, so we don't race with another thread
             * that just opened a new entry and cycle the journal unnecessarily
             */
            if self.res_get_fast(res, watermark, flags) {
                break Ok(());
            }

            /*
             * If we couldn't get a reservation because the current buf filled up,
             * and we had room for a bigger entry on disk, signal that we want to
             * realloc the journal bufs:
             */
            if self.reservations().cur_entry().is_open() {
                let buf = self.cur_buf(&g);
                let size = buf.data.size(&g);
                if size >> 9 < *g.get_of(&buf.disk_sectors) && size < JOURNAL_ENTRY_SIZE_MAX {
                    let want = self.lock.buf_size_want.get().max(size << 1);
                    g.published().buf_size_want.set(want);
                }
            }

            if let Err(e) = self.cycle_locked(&pins, &mut g, Cycle::must_open) {
                break Err(e);
            }
        };

        let mut err = match ret {
            Ok(()) => {
                self.res_unblocked();
                return Ok(());
            }
            Err(e) => e,
        };

        if self.error_check_stuck(err, watermark) {
            err = fs.err(Errcode::journal_stuck);
        }

        let blocked = [(Errcode::journal_blocked,       TimeStat::blocked_journal_blocked),
                       (Errcode::journal_max_in_flight, TimeStat::blocked_journal_max_in_flight),
                       (Errcode::journal_max_open,      TimeStat::blocked_journal_max_open),
                       (Errcode::journal_full,          TimeStat::blocked_journal_full),
                       (Errcode::journal_pin_full,      TimeStat::blocked_journal_pin_full),
                       (Errcode::journal_buf_enomem,    TimeStat::blocked_journal_buf_enomem),
                       (Errcode::journal_stuck,         TimeStat::blocked_journal_stuck)]
            .into_iter().find(|&(e, _)| err == e.into());
        if let Some((_, t)) = blocked {
            fs.time(t).track_event_change(true);
        }

        if err.matches(Errcode::operation_blocked) {
            fs.event_inc_trace(events::journal_res_get_blocked, |out| {
                prt!(out, "{}\n", err);
                out.make_room(4096);

                let g = self.lock.lock();
                prt!(out, "seq {}\n", fs.journal_cur_seq());
                self.bufs_to_text(out, &g);
            });
        }

        /*
         * Not reclaimed here: we're in a commit, and reclaim flushing the key
         * cache is another whole commit, on top of this one's stack
         */
        if (err == Errcode::journal_full.into() || err == Errcode::journal_pin_full.into()) &&
            !flags.contains(JournalResFlags::NONBLOCK) &&
            (self.flags.get(JournalFlag::low_on_space) || self.flags.get(JournalFlag::low_on_pin)) {
            self.reclaim_kick();
        }

        Err(err)
    }

    /*
     * Essentially the entry function to the journaling code. When bcachefs is doing
     * a btree insert, it calls this function to get the current journal write.
     * Journal write is the structure used set up journal writes. The calling
     * function will then add its keys to the structure, queuing them for the next
     * write.
     *
     * To ensure forward progress, the current task must not be holding any
     * btree node write locks.
     */
    #[inline(never)]
    fn res_get_slowpath(&self, res: &mut JournalRes, watermark: Watermark, flags: JournalResFlags,
                        wait_on: &mut dyn FnMut(&EventCount, &mut dyn FnMut() -> bool, Option<Deadline<Coarse>>) -> bool)
        -> Result<(), BchError>
    {
        let _noio = MemallocFlags::noio();

        if flags.contains(JournalResFlags::NONBLOCK) {
            return self.__res_get(res, watermark, flags);
        }

        let fs = self.fs();
        /*
         * Over every online device, not just the journal's: a flushing commit
         * preflushes every rw member (journal_write_preflush()), so a member
         * that carries no journal at all still paces the wait. Sizing this from
         * the journal devices alone reports "stuck" routinely on an array whose
         * slowest member is not a journal member.
         */
        let online: DevsMask = fs.devs_online.load_values();
        let total_wait = (fs.dev_latency_max(&online, WRITE as i32) * 2).max(Duration::from_secs(10));

        let ret = Cell::new(Ok(()));
        let mut got = || {
            ret.set(self.__res_get(res, watermark, flags));
            !ret.get().is_err_and(|e| e.matches(Errcode::operation_blocked))
        };
        let mut wait = |deadline| wait_on(&self.async_wait, &mut got, deadline);

        if wait(Some(Deadline::after(total_wait, Slack::Quarter))) {
            return ret.get();
        }

        /* every waiter times out together: one report per time we're stuck */
        if !self.flags.swap(JournalFlag::stuck_reported, true) {
            let mut msg = fs.log().msg();
            prt!(&mut *msg, "Journal stuck? Waited for {}s, err {}\n",
                 total_wait.as_secs(), crate::errcode::display_or(ret.get().err(), ""));
            self.to_text(&mut msg);
        }

        wait(None);
        self.flags.set(JournalFlag::stuck_reported, false);
        ret.get()
    }

    /* journal_entry_res: */

    pub fn entry_res_resize(&self, res: &JournalEntryRes, new_u64s: u32) {
        let pins = self.pins();
        let mut g = self.lock.lock();
        let d = new_u64s as i32 - res.u64s.get() as i32;

        let reserved = self.lock.entry_u64s_reserved.get();
        g.published().entry_u64s_reserved.set(reserved.wrapping_add_signed(d));
        res.u64s.set(new_u64s);

        if d <= 0 {
            return;
        }

        let cur_entry_u64s = (self.lock.hot.cur_entry_u64s.get() as i32 - d).max(0) as u32;
        g.published().hot.cur_entry_u64s.set(cur_entry_u64s);
        match self.reservations().cur_entry() {
            CurEntry::Closed | CurEntry::Error => {}
            CurEntry::Open(offset) if offset <= cur_entry_u64s => {
                let buf = self.cur_buf(&g);
                *g.get_mut_of(&buf.u64s_reserved) += d as u32;
            }
            /* as C has it, a blocked entry too: */
            CurEntry::Open(_) | CurEntry::Blocked => {
                g.published().hot.cur_entry_u64s.set(cur_entry_u64s + d as u32);
                /*
                 * Not enough room in current journal entry, have to flush it:
                 */
                let _ = self.cycle_locked(&pins, &mut g, Cycle::must_close | Cycle::force_close);
            }
        }
    }

    /* journal flushing: */

    /// @e, waiting for @seq's flush - which it asks for - till it's
    /// completed: on a buf's word or flush_wait, the one returned. @caller,
    /// its waiter's queue, lent to the buf's write if it cycles the journal -
    /// which takes the lock the write's started under.
    pub fn __flush_seq_async(&self, mut seq: u64, e: &FlushEntry, caller: Option<RunqLease>)
        -> &AtomicPtr<FlushEntry>
    {
        let mut wait = None;

        /*
         * Walk forward to the first live entry (open or in flight) and attach e
         * to it; its write completion (or halt) wakes us.
         *
         * A slot reads as JOURNAL_BUF_NOT_IN_FLIGHT when no entry occupies it: the
         * journal is empty from here on, so there is nothing in flight to ride to
         * disk. Skipping past a non-waitable buf is only for NOFLUSH — a
         * written-but-not-flushed entry — where we want a newer flushable seq.
         */
        loop {
            let buf = self.in_flight.buf(seq);
            match buf.wait(e) {
                BufWait::NotWaitable => seq += 1,
                BufWait::NotInFlight => break,
                BufWait::Waiting { first } => {
                    let w = buf.wait_word();
                    /* If the waitlist already had waiters we can skip the
                     * barrier and close check */
                    if !first {
                        return w;
                    }
                    wait = Some(w);
                    break;
                }
            }
        }

        /*
         * Nothing live to attach to: park on flush_wait. Its non-emptiness is the
         * trigger that makes bch2_journal_entry_close()/journal_entry_open() open a
         * fresh entry and flush it, with the __journal_entry_open() xchg migrating
         * us onto that buf. This is the only path that flushes an idle or
         * noflush-tailed journal; without it fsync of such a seq returns before the
         * data is durable.
         */
        let attached = wait.is_some();
        let wait = wait.unwrap_or_else(|| {
            e.push(&self.flush_wait);
            &self.flush_wait
        });

        fence(SeqCst);

        let cycle = if self.reservations().cur_entry().is_open() {
            self.lock.seq_ondisk.get() + 1 == self.fs().journal_cur_seq()
        } else {
            self.flush_waiting()
        };
        if cycle {
            let pins = self.pins();
            let mut g = self.lock.lock();
            if let Some(lease) = caller.filter(|_| attached) {
                self.lend_caller(&mut g, seq, lease);
            }
            let _ = self.cycle_locked(&pins, &mut g, Cycle::empty());
        }

        self.fs().event_inc_trace(events::journal_flush, |out| prt!(out, "seq {seq}"));

        wait
    }

    /*
     * Wait for a journal entry to be written: Ok(true) if @seq has already been
     * flushed, Ok(false) if it's being flushed, journal_flush_err if @seq will
     * never be flushed.
     *
     * Like bch2_journal_wait_on_seq, except that it triggers a write immediately if
     * necessary
     */
    /// @attach puts the waiter on the flush of the seq it's to wait for -
    /// dropped uncalled, if it's not to wait: Ok(true), or an error.
    fn flush_seq_async(&self, mut seq: u64,
                       attach: impl for<'j> FnOnce(&'j Self, u64) -> &'j AtomicPtr<FlushEntry>)
        -> Result<bool, BchError>
    {
        let fs = self.fs();
        let flushed_seq_ondisk = self.lock.flushed_seq_ondisk.get();
        let cur_seq = fs.journal_cur_seq();

        if seq <= flushed_seq_ondisk {
            return Ok(true);
        }

        if warn_once!(seq > cur_seq, fs, "requested to flush journal seq {seq}, but currently at {cur_seq}") {
            return Ok(false);
        }

        /*
         * In error state, any seq that wasn't already durable before the
         * error fired won't ever flush — write_done's flushed_seq_ondisk
         * update is gated on !err_seq, so seqs in flight at the moment of
         * error are stranded with seq_ondisk advanced but
         * flushed_seq_ondisk not. Return -EIO for those instead of
         * waiting forever; fsync gets the error and unblocks.
         */
        if self.lock.err_seq.get() != 0 && seq > self.lock.flushed_seq_ondisk.get() {
            return fs.throw(Errcode::journal_flush_err);
        }

        /* if seq was written, but not flushed - flush a newer one instead */
        seq = seq.max(self.lock.seq_ondisk.get() + 1);

        self.flushing_seq.fetch_max(seq as i64, SeqCst);

        let wait = attach(self, seq);

        /*
         * Memory barrier between wait and checking for journal error is in
         * __bch2_journal_flush_seq_async(); bch2_journal_res_flush() doesn't
         * require this check because it has a journal res
         */
        if let Err(e) = self.error() {
            flush_seq_err_wake(wait);
            return Err(e);
        }
        Ok(false)
    }

    #[cold]
    #[inline(never)]
    fn flush_seq_stuck(&self, seq: u64, waited: Duration<Coarse>) {
        let mut msg = self.fs().log().msg();
        prt!(&mut *msg, "journal flush_seq() stuck? Waited {}s for seq {seq}\n", waited.as_secs());
        self.to_text(&mut msg);
    }

    pub fn flush_seq(&self, seq: u64) -> Result<(), BchError> {
        let fs = self.fs();
        let start_time = Instant::now();

        // the write we wait on may run here, lent with the flush: its done function too
        //
        // XXX: not in userspace, where a Sync waiter's Done wakes its word and
        // a CallerQueue's owner sleeps on its task: wait_running() misses the
        // flush
        #[cfg(kernel)]
        pin_init::stack_pin_init!(let runq = crate::util::task::CallerQueue::init());
        let mut sel = core::pin::pin!(None);
        let (mut wait, [flushed]) = Select::new(sel.as_mut(), waiter::Sync::current());
        let mut slot = core::pin::pin!(None);
        let flush = ChainedFlushWait::new(slot.as_mut(), waiter::Sync::current(), flushed);
        #[cfg(kernel)]
        let caller = Some(runq.lend());
        #[cfg(not(kernel))]
        let caller = None;
        let ret = self.flush_seq_async(seq, |j, seq| flush.attach(j, seq, caller));

        /*
         * Don't report stuck until we've waited longer than a flush could
         * legitimately take: five times the longest write latency we've seen,
         * or 10s, whichever is greater.
         *
         * Deliberately a larger multiplier than res_get_slowpath()'s
         * 2x, because this waits on more than one IO: a flushing commit issues a
         * preflush to every rw member, then the journal write, then waits for
         * that to complete. Those serialize, so one device's worst-case latency
         * is a floor on the total, not the total.
         *
         * Over every online device, for the same reason: the slowest member
         * bounds this even when it holds no journal.
         */
        let online: DevsMask = fs.devs_online.load_values();
        let total_wait = (fs.dev_latency_max(&online, WRITE as i32) * 5).max(Duration::from_secs(10));

        if slot.as_ref().as_pin_ref().expect("just made").armed() {
            let how = Sleep::UNINTERRUPTIBLE.timeout(total_wait, Slack::Quarter);
            #[cfg(kernel)]
            let done = wait.wait_running(&runq, how);
            #[cfg(not(kernel))]
            let done = wait.wait(how);
            if done.is_err() {
                self.flush_seq_stuck(seq, total_wait);
            }
        }
        // the flush's own wait - completed after the Select's: so all of it's done
        slot.as_mut().as_pin_mut().expect("just made").completion().wait_sync(Sleep::UNINTERRUPTIBLE);

        /* Don't update time_stats when @seq is already flushed: */
        if ret == Ok(false) {
            fs.time(TimeStat::journal_flush_seq).update(start_time);
        }

        if self.lock.err_seq.get() != 0 && seq > self.lock.flushed_seq_ondisk.get() {
            fs.throw(Errcode::journal_flush_err)
        } else {
            Ok(())
        }
    }

    /*
     * If there is an open journal entry, or a journal still being written, write
     * it - waited for by no one
     */
    pub fn flush_async(&self) {
        let _ = self.flush_seq_async(self.lock.seq.load(Relaxed) as u64,
                                     |j, seq| j.__flush_seq_async(seq, FlushEntry::detached(), None));
    }

    /// Everything committed before the call is on disk when it returns
    pub fn flush(&self) -> Result<(), BchError> {
        self.flush_seq(self.lock.seq.load(Relaxed) as u64)
    }

    /*
     * Ask the journal not to issue any flushes in the range [start, end) - false
     * if it can't: one's been flushed, or must be (flush_only)
     */
    pub fn noflush_seq(&self, start: u64, end: u64) -> bool {
        let fs = self.fs();

        if !fs.feature(SbFeature::journal_no_flush) {
            return false;
        }

        /*
         * Under j->lock, so in_flight can't move - an entry popped, its slot
         * given to a newer seq - between finding a seq's buf and claiming it.
         * Waiters still attach without it: hence the cmpxchg.
         */
        let g = self.lock.lock();

        /* the first write since the filesystem was clean flushes regardless: */
        if self.flags.get(JournalFlag::need_flush_write) {
            return false;
        }

        if self.lock.flushed_seq_ondisk.get() >= start {
            return false;
        }

        /*
         * What's at or below seq_ondisk is written - and was noflush, or
         * flushed_seq_ondisk would be past it:
         */
        let in_flight = self.in_flight.locked(&g);
        (start.max(in_flight.front_idx())..end).all(|seq| {
            let buf = in_flight.get(seq).expect("noflush of a seq not in flight");
            !g.get_of(&buf.bits).flush_only() && buf.try_noflush()
        })
    }

    /*
     * Advance the rewind limit so that discards up to @seq become safe.
     * Must be called before bch2_journal_flush() to persist the new limit.
     */
    pub fn advance_rewind_seq(&self, seq: u64) {
        let mut g = self.lock.lock();
        let rewind_seq = self.lock.rewind_seq.get().max(seq);
        g.published().rewind_seq.set(rewind_seq);
    }

    /// The rewind limit advanced to @seq, and on disk: a flush, or if that
    /// writes nothing - an idle journal - an entry of nothing but metadata.
    /// The caller holds a write ref, or is going read-only.
    pub fn rewind_to(&self, seq: u64) -> Result<(), BchError> {
        self.advance_rewind_seq(seq);
        if self.lock.rewind_seq_ondisk.get() < seq {
            self.flush()?;
        }
        if self.lock.rewind_seq_ondisk.get() < seq {
            self.__meta()?;
        }
        Ok(())
    }

    /// Write a journal entry with nothing in it but metadata, and wait for it
    /// to be flushed - without a write ref: meta()'s, for callers that hold one.
    pub fn __meta(&self) -> Result<(), BchError> {
        let mut slot = core::pin::pin!(None);

        /*
         * An empty entry is the journal's own forward progress: it can't wait
         * behind the allocator's free space watermark, which may never drop.
         */
        let mut res = JournalRes::default();
        let u64s = (size_of::<Head<JsetEntry>>() / size_of::<u64>()) as u32;
        self.res_get(&mut res, u64s, Watermark::reclaim, JournalResFlags::empty(), None)?;
        FlushWait::new(slot.as_mut(), waiter::Sync::current()).attach(self, res.seq, None);
        self.res_put(&mut res);

        slot.as_mut().as_pin_mut().expect("just made").completion().wait_sync(Sleep::UNINTERRUPTIBLE);

        self.error()
    }

    pub fn meta(&self) -> Result<(), BchError> {
        let fs = self.fs();

        let Some(_write) = fs.writes.tryget() else {
            return fs.throw(Errcode::erofs_no_writes_journal_meta);
        };

        self.__meta()
    }

    /// The entry @e makes, journalled before the journal runs, into its first
    /// entry.
    pub fn early_entry_add(&self, e: impl DstInit<JsetEntry<Validated>>) -> Result<(), BchError> {
        let u64s = e.size().div_ceil(size_of::<u64>());

        /* j->lock is a spinlock: the entries grow into a new buffer, swapped in under it */
        loop {
            let mut g = self.lock.lock();
            let v = &mut g.early_journal_entries;
            if v.u64s() + u64s <= v.capacity() {
                v.push(e);
                return Ok(());
            }
            let want = (v.u64s() + u64s) * 2;
            drop(g);

            let mut new = ListBuf::with_storage(Vec::with_capacity(want)?);

            let mut g = self.lock.lock();
            let v = &mut g.early_journal_entries;
            if v.u64s() + u64s <= new.capacity() {
                new.append(v);
                new.push(e);
                let old = mem::replace(v, new);
                drop(g);
                drop(old);
                return Ok(());
            }
        }
    }

    /* block/unlock the journal: */

    fn unblock(&self) {
        {
            let mut g = self.lock.lock();
            let blocked = self.lock.blocked.get() - 1;
            g.published().blocked.set(blocked);
            if blocked == 0 &&
                g.cur_entry_if_blocked.is_open() &&
                self.reservations().cur_entry() == CurEntry::Blocked {
                let was = g.cur_entry_if_blocked;
                let _ = self.reservations_update(|old| Some(old.with_cur_entry(was)));

                self.fs().time(TimeStat::blocked_journal_blocked)
                    .track_event_change(false);
            }
        }

        self.wake_async_wait();
    }

    fn __block(&self, g: &mut JournalGuard<'_>) {
        let blocked = self.lock.blocked.get() + 1;
        g.published().blocked.set(blocked);
        if blocked != 1 {
            return;
        }

        let (Ok(old) | Err(old)) = self.reservations_update(|old| {
            g.cur_entry_if_blocked = old.cur_entry();
            old.cur_entry().is_open().then_some(old.with_cur_entry(CurEntry::Blocked))
        });

        if let CurEntry::Open(offset) = old.cur_entry() {
            self.cur_buf(g).data.header(g).set_u64s(offset as usize);
        }
    }

    pub fn block(&self) -> JournalBlocked<'_> {
        self.__block(&mut self.lock.lock());
        self.quiesce();
        JournalBlocked(self)
    }

    /* None while the buf still has reservations to wait for */
    fn __next_write_buffer_flush_journal_buf<'a>(&'a self, max_seq: u64, blocked: &mut Option<JournalBlocked<'a>>)
        -> Option<Option<(u64, &'a JournalBuf, NonNull<[u8]>)>>
    {
        let mut g = self.lock.lock();
        let cur_seq = self.fs().journal_cur_seq();
        let max_seq = max_seq.min(cur_seq);

        for (seq, buf) in self.in_flight.locked(&g).iter_indexed() {
            if seq > max_seq {
                break;
            }

            if g.get_of(&buf.bits).need_flush_to_write_buffer() {
                let mut s = self.lock.hot.reservations.load_acquire();

                let open = u32::from(seq == cur_seq && s.cur_entry().is_open());

                if open != 0 && blocked.is_none() {
                    self.__block(&mut g);
                    s = self.lock.hot.reservations.load_acquire();
                    *blocked = Some(JournalBlocked(self));
                }

                if self.state_seq_count(s, seq) > open {
                    return None;
                }
                return Some(Some((seq, buf, buf.wb_entries(&mut g))));
            }
        }

        Some(None)
    }

    /// The next buf flushing to the write buffer, and its entries, had for as
    /// long as @buf_lock - this journal's - is held. If it's the open entry,
    /// the journal's blocked till the JournalBlocked is dropped: the entries
    /// are what was reserved before.
    pub fn next_write_buffer_flush_journal_buf<'a, 'b>(&'a self, buf_lock: &'b mut BufLockGuard<'a>, max_seq: u64)
        -> Option<(u64, &'a JournalBuf, &'b mut [u8], Option<JournalBlocked<'a>>)>
    {
        assert!(ptr::eq(buf_lock.lock(), &self.buf_lock), "the write buffer's flush with another journal's buf_lock");
        let mut blocked = None;

        let Ok(ret) = self.async_wait.wait_until(Sleep::UNINTERRUPTIBLE,
            || self.__next_write_buffer_flush_journal_buf(max_seq, &mut blocked));

        /*
         * Closed, or blocked, with its reservations put: the body's buf_lock's.
         * need_flush_to_write_buffer still set, its write's task hasn't taken
         * the buffer, nor prepped it - and can't till buf_lock, ours, is
         * dropped.
         */
        let (seq, buf, entries) = ret?;
        Some((seq, buf, unsafe { &mut *entries.as_ptr() }, blocked))
    }

    /* debug: */

    #[cold]
    fn __debug_to_text(&self, out: &mut Printbuf, g: &JournalGuard<'_>) {
        use JournalSpaceFrom::*;

        let fs = self.fs();
        let nr_writes = g.nr_flush_writes + g.nr_noflush_writes;

        out.tabstops_reset();
        out.tabstop_push(28);

        let _f = MemallocFlags::noreclaim();
        let rcu = read_lock();

        let s = self.reservations();

        prt!(out, "flags:\t");
        self.flags.to_text(out);
        out.newline();
        prt!(out, "dirty journal entries:\t{}/{}\n", self.pin_range().used(), self.pin_range().pin_size.get());
        prt!(out, "seq:\t{}\n",                         fs.journal_cur_seq());
        prt!(out, "seq_ondisk:\t{}\n",                  self.lock.seq_ondisk.get());
        prt!(out, "last_seq:\t{}\n",                    self.lock.last_seq.get());
        prt!(out, "last_seq_ondisk:\t{}\n",             self.lock.last_seq_ondisk.get());
        prt!(out, "flushed_seq_ondisk:\t{}\n",          self.lock.flushed_seq_ondisk.get());
        prt!(out, "last_empty_seq:\t{}\n",              g.last_empty_seq);
        prt!(out, "rewind_seq:\t{}\n",                  self.lock.rewind_seq.get());
        prt!(out, "rewind_seq_ondisk:\t{}\n",           self.lock.rewind_seq_ondisk.get());
        prt!(out, "watermark:\t");
        self.watermark().to_text(out);
        out.newline();
        prt!(out, "watermark_open_buckets:\t");
        self.lock.watermark_open_buckets.get().to_text(out);
        out.newline();
        prt!(out, "each entry reserved:\t{}\n",         self.lock.entry_u64s_reserved.get());
        prt!(out, "nr flush writes:\t{}\n",             g.nr_flush_writes);
        prt!(out, "nr noflush writes:\t{}\n",           g.nr_noflush_writes);
        prt!(out, "average write size:\t{}\n",
             HumanReadable(if nr_writes != 0 { g.entry_bytes_written / nr_writes } else { 0 }));
        prt!(out, "free bufs:\t{}, {}\n",              g.free.len(), HumanReadable(g.free.iter().map(|(b, _)| b.size() as u64).sum::<u64>()));
        prt!(out, "nr direct reclaim:\t{}\n",           self.reclaim_lock.nr_direct_reclaim.get());
        prt!(out, "nr background reclaim:\t{}\n",       self.reclaim_lock.nr_background_reclaim.get());
        prt!(out, "reclaim runs in:\t{} ms\n", (self.next_reclaim.get() - Instant::now()).as_millis());
        prt!(out, "blocked:\t{}\n",                     self.lock.blocked.get());
        prt!(out, "flush_wait:\t{}\n",                  u32::from(self.flush_waiting()));
        prt!(out, "current entry sectors:\t{}\n",       g.cur_entry_sectors);
        prt!(out, "noflush entry sectors:\t{}\n",       g.cur_entry_sectors_noflush);
        prt!(out, "current entry error:\t{}\n",         crate::errcode::display_or(self.lock.cur_entry_error.load(), "(No error)"));
        prt!(out, "current entry:\t");

        s.cur_entry().to_text(out);
        if let CurEntry::Open(_) = s.cur_entry() {
            prt!(out, "/{}", self.lock.hot.cur_entry_u64s.get());
        }
        out.newline();

        prt!(out, "unwritten entries:\n");
        self.bufs_to_text(out, g);

        prt!(out, "space:\n");
        {
            let mut indent = out.indent(2);
            let out = &mut *indent;
            for (name, from) in [("discarded",    journal_space_discarded),
                                 ("clean ondisk", journal_space_clean_ondisk),
                                 ("clean",        journal_space_clean),
                                 ("total",        journal_space_total)] {
                let space = &g.space[from];
                prt!(out, "{name}\t{}:{}\n", space.next_entry, space.total);
            }
        }

        for ca in fs.rw_devs_for_rcu(DataType::journal, &rcu) {
            let ja = &ca.journal;
            let ring = ca.journal_ring(g);
            if ring.nr() == 0 {
                continue;
            }

            prt!(out, "dev {}:\n",                      ca.dev_idx);
            prt!(out, "durability {}:\n",               ca.mi.durability());
            let mut indent = out.indent(2);
            let out = &mut *indent;
            prt!(out, "nr\t{}\n",                       ring.nr());
            prt!(out, "bucket size\t{}\n",              ca.mi.bucket_size());
            prt!(out, "available\t{}:{}\n",             ring.available(journal_space_discarded, self.lock.last_seq.get()), ja.sectors_free.get());
            ring.to_text(out);
        }

        prt!(out, "replicas {}\n", fs.journal_replicas());
    }

    #[cold]
    pub fn debug_to_text(&self, out: &mut Printbuf) {
        self.__debug_to_text(out, &self.lock.lock());

        prt!(out, "Oldest journal pins:\n");
        self.pins_to_text(out, 2);

        if self.flags.get(JournalFlag::low_on_wb) {
            self.fs().btree_write_buffer_to_text(out);
        }
    }
}

/*
 * The journal auto-commit timer: re-armed for journal_flush_delay whenever a
 * flush write is submitted (in do_writes_locked()), so it only
 * actually fires once that long has passed with no commit - at which point we
 * close the open entry to get it written out.
 */
pub(crate) fn journal_write_work(j: &Journal) {
    j.flush_async();
}

impl NotRw<'_> {
    pub(crate) fn journal_add_rewind_range(&mut self, rewound: Range<u64>) -> Result<(), BchError> {
        let fs = self.fs;
        let (from, to) = (rewound.end.saturating_sub(1), rewound.start.saturating_sub(1));
        self.get_mut_of(&fs.journal.rewind_ranges).push(rewound)?;

        let mut r = JsetEntryRewind::default();
        r.from.set(from);
        r.to.set(to);
        fs.journal.early_entry_add(JsetEntry::new(0, 0, r))
    }
}

/*
 * Slowpath: wake a journal flush waitlist after the journal errored.
 *
 * Sentinel-safe: buf->wait multiplexes journal sentinels
 * (NOT_IN_FLIGHT/NOFLUSH/FLUSH_NO_WAIT) with waiter chains, so grab into a
 * local and wake only real waiters. xchg to NULL races cleanly with the
 * journal_write_done{,_flush}() grabbers - they just get NULL, so no sentinel
 * is ever walked.
 */
#[cold]
fn flush_seq_err_wake(wait: &AtomicPtr<FlushEntry>) {
    if let Some(waiters) = Waiters::take(wait, ptr::null_mut()) {
        waiters.wake();
    }
}
