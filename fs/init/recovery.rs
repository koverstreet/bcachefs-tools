// SPDX-License-Identifier: GPL-2.0

//! Recovery: a filesystem brought up from its superblock and journal, or a
//! new one initialized.

/* DOC_LATEX(journal-replay)
 * \textbf{We replay keys in btree order when we can, for performance, and
 * switch to journal order to avoid deadlocking.}
 *
 * Replay \emph{releases} a journal entry when it knows all the entry's keys are
 * in the btree; until then, neither the entry nor its journal space can be
 * reclaimed. In
 * btree order, nothing is released until the whole pass is done; in journal
 * order, entries are released as replay passes them. Replayed keys themselves
 * take no journal space: each is committed without a reservation, pinning the
 * entry it came from, where it's already durable.
 *
 * Holding entries strains two resources, and they pull against each other:
 *
 * \begin{description}
 * \item[Journal space] is freed only as \texttt{last\_seq} moves past entries
 *   that are released and flushed. Writing a btree node costs journal space:
 *   each write after a node's first changes the written-sector count in its
 *   pointer, through the journal - and key cache and write buffer flushes are
 *   btree commits. \textbf{So a node write is only worth doing when it frees
 *   more journal space than it costs}: when it lets \texttt{last\_seq} move.
 *   That's why journal reclaim writes nodes in pin order, and why it stops at
 *   the first unreleased entry: writing past it spends journal space and frees
 *   none, and enough of that deadlocks the journal.
 *
 * \item[Memory] fills with dirty btree nodes, since journal reclaim is what
 *   writes them. The answer to memory pressure is not to write them anyway -
 *   that spends the journal - but to release entries, so reclaim can write
 *   their nodes and free the journal space that costs in the same step.
 *   Reclaim writes faster as unwritten nodes pile up, but still only nodes
 *   pinned at released entries: memory pressure moves how fast, never how far.
 * \end{description}
 *
 * \textbf{Accounting keys} are replayed first, since the write buffer can't
 * flush accounting until they're done. This pass holds every entry and has no
 * fallback to journal order. It runs at reclaim priority: its commits wait
 * rather than fail, and its splits start however full the journal is.
 *
 * \textbf{The sorted pass} replays the rest in btree order, split across a
 * thread per CPU, each with a range of the keys. A thread stops, leaving the
 * rest of its range for the journal-order pass, when either resource runs
 * short:
 *
 * \begin{itemize}
 * \item the journal's watermark is raised - journal space, the pin fifo or the
 *   write buffer three quarters full, or under half the open buckets free;
 * \item memory is short: memory usage is high (available memory under a
 *   quarter of RAM, with the node cache over a quarter of what's in use), or
 *   node allocation has lately been slow - typically because it's writing
 *   dirty nodes to get memory back, or stuck in direct reclaim. Journal order
 *   is much slower, so the threads stop only when memory pressure is costing
 *   them.
 * \end{itemize}
 *
 * A commit that would block - on a journal reservation, on starting a split
 * with the journal three quarters full, or on allocating buckets for a split -
 * fails instead, and its thread stops there too.
 *
 * \textbf{The journal-order pass} replays what the threads left, in journal
 * order, releasing every entry older than a key before replaying it, so
 * reclaim can write the nodes those entries pinned and free their space. It
 * replays journal keys at reclaim priority, so they can use the reserves, and
 * may wait for space. It runs only until neither the journal nor memory is
 * short, and two entries past that for a cushion, then hands back to the
 * threads, which carry on from where each stopped. Every key left then is from
 * an entry not yet released. Keys added by repair earlier in recovery, which
 * do take reservations, come last, once every entry is released.
 *
 * \textbf{Splits run on a margin.} A split can't finish until it has journalled
 * the pointers to its new nodes, and until then it holds the journal entries
 * the nodes it replaces were pinned at. So a split of a node replay dirtied
 * holds unreleased entries while it waits for journal space. The sorted pass
 * starts splits only below three quarters full; past that, ordinary journal
 * reservations wait, leaving the last quarter to reclaim-priority work.
 * Nothing bounds what that work spends while splits finish: it's a margin, not
 * a guarantee.
 *
 * \textbf{The node cache's own writes don't follow that rule.} When memory is
 * short, the node cache writes dirty nodes itself: its shrinker does, and so
 * does node allocation when no clean node is left. These writes don't check
 * which entry a node is pinned at, so they write nodes pinned at unreleased
 * entries - the writes journal reclaim refuses. Each one after a node's first
 * journals its pointer change at interior update priority, which no watermark
 * holds back, spending journal space that neither the accounting nor the
 * sorted pass can free. In the sorted pass the journal watermark eventually
 * makes it fall back to journal order - unless a commit is stuck in node
 * allocation, waiting on one of these writes, which is waiting for journal
 * space. The accounting pass has no fallback, so nothing stops these writes
 * running the journal out of space. They also relieve the memory pressure that
 * would have made the sorted pass fall back.
 *
 * The rest of the filesystem runs during replay:
 *
 * \begin{itemize}
 * \item The key cache's limit on dirty keys and the btree write throttle both
 *   wait on writeback that journal reclaim does, so they apply only once replay
 *   is done.
 * \item The write buffer flushes itself once it's a quarter full, skipping
 *   accounting keys until accounting replay is done.
 * \item Copygc runs, since replay can need buckets only copygc frees, but only
 *   once a device is under 10\% free, not 20\%: its moves dirty nodes all over
 *   the btree. It can't take the buckets and open buckets kept for
 *   reclaim-priority allocations, such as the journal-order pass's splits.
 *   Reconcile waits until replay is done.
 * \end{itemize}
 *
 * The thresholds involved:
 *
 * \begin{tabular}{p{0.45\textwidth}p{0.5\textwidth}}
 * \textbf{Threshold} & \textbf{Effect} \\ \hline
 * Journal space three quarters used, of the journal's size or a quarter of
 * RAM, whichever is less; the pin fifo or the write buffer three quarters
 * full; under half of the 4096 open buckets free
 *   & The journal's watermark rises: reservations below it fail, the sorted
 *     pass leaves keys, and its splits don't start. \\
 * The journal's last free bucket
 *   & Kept for a write whose \texttt{last\_seq} frees another bucket. \\
 * Unwritten nodes - dirty, no write started - between half and three quarters
 * of the cached nodes; or the fullest device's journal, or the pin fifo,
 * between half and three quarters full
 *   & Journal reclaim's node write target, 0 to 64 write IOs in flight, climbs
 *     while the fuller of the two is past five eighths and falls while it's
 *     under. \\
 * Available memory under a quarter of RAM, with the node cache over a quarter
 * of memory in use
 *   & Node allocation reclaims from the node cache; the sorted pass's threads
 *     stop, and the journal-order pass runs until it's no longer so. \\
 * Node allocation's recent median time over 1ms
 *   & Likewise. \\
 * The journal-order pass two entries past the journal and memory both being
 * fine
 *   & It hands back to the sorted pass's threads. \\
 * Write buffer a quarter full
 *   & It flushes itself. \\
 * A device under 10\% free (20\% after replay), with fragmented space over
 * copygc's allowance
 *   & Copygc runs. \\
 * Buckets kept from each priority's allocations: normal, $\frac{1}{64}$ of the
 * device plus twice the btree reserve; copygc, twice the btree reserve;
 * reclaim, none
 *   & Copygc can't take the buckets reclaim-priority splits need. \\
 * Open buckets kept from each priority's allocations: normal, half; copygc, a
 * third; btree, a quarter; reclaim, a sixth; interior updates, none
 *   & Likewise for open buckets. \\
 * Pin fifo sized a quarter over the entries to replay (at most 32k over, at
 * least 32k in all), grown 4x once half full, up to 1M
 *   & Room for new entries while every replayed one is held. \\
 * Key cache over 4096 plus three quarters of its keys dirty
 *   & Commits wait for reclaim - only after replay. \\
 * Over 64 node write IOs in flight, or three quarters of cached nodes dirty
 *   & Commits throttle - only after replay. \\
 * \end{tabular}
 *
 * \subsubsection*{Debugging replay}
 *
 * Files are in \texttt{/sys/fs/bcachefs/<fs>/}, \texttt{internal/} under it,
 * and \texttt{/sys/kernel/debug/bcachefs/<fs>/}, where \texttt{<fs>} is the
 * filesystem's uuid if it has more than one device, else its device's name.
 *
 * \begin{tabular}{p{0.25\textwidth}p{0.7\textwidth}}
 * \textbf{What} & \textbf{Where} \\ \hline
 * Replay phase and progress
 *   & \texttt{recovery\_status}: \texttt{Progress}, as \texttt{journal replay:
 *     accounting}, \texttt{journal replay: sorted pass} or \texttt{journal
 *     replay: journal-order pass}, with done/total keys. The two passes
 *     alternate, each starting its count over what's left. The kernel log has
 *     the same lines, unless \texttt{bcachefs mount} is drawing the progress
 *     itself, and at the end, how many keys were replayed in journal order,
 *     in how many rounds. \\
 * Journal watermark
 *   & \texttt{internal/journal\_debug}: \texttt{watermark}. Anything but
 *     \texttt{stripe} and the sorted pass is leaving keys. \texttt{flags} says
 *     which of space, pins or write buffer raised it
 *     (\texttt{low\_on\_space}, \texttt{low\_on\_pin}, \texttt{low\_on\_wb}),
 *     \texttt{watermark\_open\_buckets} whether open buckets did. \\
 * Journal space
 *   & \texttt{internal/journal\_debug}: \texttt{space}, clean against total
 *     for each kind. \\
 * Pin fifo
 *   & \texttt{internal/journal\_debug}: \texttt{dirty journal entries},
 *     used/size. \\
 * Entries released
 *   & \texttt{internal/journal\_debug}: \texttt{last\_seq}, which moves only
 *     past released entries. Debugfs \texttt{journal\_pins}: entries still
 *     marked \texttt{unreplayed}. \\
 * Write buffer
 *   & \texttt{internal/btree\_write\_buffer}: \texttt{inc keys}, used/size,
 *     for each write buffered btree. \\
 * Open buckets
 *   & \texttt{internal/alloc\_debug}: \texttt{open buckets allocated}, of
 *     4096. \\
 * Node cache
 *   & \texttt{internal/btree\_cache}: \texttt{live}, \texttt{dirty},
 *     \texttt{unwritten}, \texttt{writes in flight} and \texttt{write IO in
 *     flight}. \texttt{self reclaim} counts, since mount, node allocations
 *     that took a clean node from the cache because memory usage was high. \\
 * Journal reclaim
 *   & \texttt{internal/journal\_reclaim}: \texttt{node write target}. The
 *     \texttt{journal\_reclaim\_start} tracepoint: each pass's cache and
 *     journal pressure, out of 65536, and the target they set. \\
 * Node allocation time
 *   & \texttt{time\_stats/btree\_node\_mem\_alloc}: duration of events,
 *     \texttt{recent} column - over 1ms, and the sorted pass's threads stop. \\
 * Key cache
 *   & \texttt{internal/btree\_key\_cache}: \texttt{keys} and \texttt{dirty}. \\
 * Splits in flight
 *   & Debugfs \texttt{btree\_updates}. \\
 * Copygc
 *   & \texttt{internal/copy\_gc\_wait}: \texttt{running}, \texttt{run count}
 *     since mount, and each device's calculated wait - at or below zero, it
 *     needs copygc. \\
 * Free buckets and reserves
 *   & \texttt{dev-N/alloc\_debug}: buckets by data type, and the reserve at
 *     each watermark. \\
 * \end{tabular}
 */

use core::cmp::Ordering;
use core::ops::Range;
use core::sync::atomic::Ordering::Relaxed;
use crate::data_structures::dst_room::Cursor;
use crate::alloc::accounting;
use crate::bcachefs_ioctl::ProgressUnit as Units;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BkeyI, BkeySC, POS_MIN, SPOS_MAX};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::interior::roots_journal_u64s;
use crate::btree::iter::{BtreeIterFlags, BtreeNodeIter, BtreeTrans, CommitFlags, CommitOpts, TransAttempt,
    UpdateTriggerFlags, Watermark};
use crate::btree::trigger::key_delete_trigger;
use crate::data_structures::{enum_array::ArrayEnum, indexed::Indexed};
use crate::btree::journal_overlay::{JournalKey, JournalKeys, journal_keys_put_initial, keys_sort,
    shoot_down_journal_keys};
use crate::data::scrub_journal;
use crate::errcode::{BchError, Errcode};
use crate::format::{BTREE_ID_NR_MAX, BTREE_MAX_DEPTH, Bkey, Btree, Btrees, ErrorAction, Level,
    FsUsageType, JsetEntry, JsetEntryRef, MemberInitialized, MetadataVersion, SbCompat, SbCompats,
    SbFeature, SbFeatures, SbFieldClean, ScrubJournalOpt, VersionUpgradeOpt};
use crate::fs::{btree_id_can_reconstruct, btree_id_is_alloc, Fs, FsFlag as Flag};
use crate::init::error::{self, id};
use crate::init::passes::{self, run_explicit_sb, RecoveryPass, RecoveryPassStables, RunRecoveryPassFlags};
use crate::journal::init::JournalStartInfo;
use crate::journal::journal::{JOURNAL_BUF_NR, JOURNAL_UNFLUSHED_MAX};
use crate::journal::read::{journal_read, journal_reread_for_rewind, Seqs};
use crate::journal::sb as journal_sb;
use crate::journal::seq_blacklist::blacklist_entries_gc;
use crate::locking::{Alone, Guard, HoldsRef};
use crate::opts::{opts_hooks_pre_set, FsckErrOpt};
use crate::os::kernel::{cond_resched, num_online_cpus, random_u64, sort_nonatomic, unlikely};
use crate::os::workqueue::Queue;
use crate::posix::dev::dev_t;
use crate::posix::inode::{self, InodeUnpacked};
use crate::posix::inode_format::BCACHEFS_ROOT_INO;
use crate::posix::mode::{umode_t, S_IFDIR};
use crate::posix::namei::{self, CreateFlags};
use crate::posix::{logged_ops, quota};
use crate::sb::io::{check_version_downgrade, sb_upgrade, SbWrite};
use crate::snapshots::format::{BCACHEFS_ROOT_SUBVOL, Subvolume};
use crate::snapshots::snapshot::snapshots_read;
use crate::snapshots::subvolume::{self, SubvolInum};
use crate::sb::errors_format::SbErrorIds;
use crate::util::par::{self, Backend};
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::Validated;
use crate::util::{alloc::Vec, os_str::{OsStr, OsStrExt}, Printbuf};
use crate::{btree_trans, fs_fatal_error, fsck_err_on, message, mustfix_fsck_err,
    mustfix_fsck_err_on, prt};

type Pass = RecoveryPass;

/// The filesystem before it can go rw: the recovery task alone runs, so what
/// this hands out is had exclusively. Not Send: the recovery task's.
pub struct NotRw<'a> {
    pub(crate) fs: &'a Fs,
    _task:         core::marker::PhantomData<*mut ()>,
}

/// What's written only before the filesystem can go rw is a LockedBy of
/// NotRw: had through one, alone - nothing else runs.
impl Guard for NotRw<'_> {
    type Name = NotRw<'static>;
    type Root = Fs;

    fn root(&self) -> &Fs {
        self.fs
    }
}

impl Alone for NotRw<'_> {}

// Recovery's ref on the journal keys - their AtomicRef's first - is put by
// journal_keys_put_initial(): in journal_replay, a pass after set_may_go_rw,
// or at the filesystem's release
impl HoldsRef<crate::at!(Fs.journal_keys)> for NotRw<'_> {}

impl Fs {
    /// The asserts are that nothing else runs: called before the filesystem
    /// can go rw, on the recovery task.
    // XXX: NotRw isn't linear - nothing stops one being held past going rw
    pub(crate) fn not_rw(&self) -> NotRw<'_> {
        assert!(!self.flags.get(Flag::may_go_rw));
        assert!(!self.flags.get(Flag::rw));
        /* the journal keys are frozen for the scrub, whose reads run on workqueues */
        assert!(!self.flags.get(Flag::scrub_journal));
        assert!(self.recovery_task.is_current());

        NotRw { fs: self, _task: core::marker::PhantomData }
    }
}

macro_rules! passes {
    ($($p:ident),* $(,)?) => { &[$(Pass::$p),*] };
}

/// What repairs btree @btree having lost data, besides check_topology and
/// check_allocations, which every btree's loss needs. A content btree's keys
/// are checked against what refers to them, and what they refer to: damage to
/// one leaves dangling references in the others, which otherwise surface later
/// as runtime errors - a dirents btree flagged lost in one boot is a dirent to
/// a missing inode weeks after.
fn lost_data_passes(btree: Btree) -> &'static [Pass] {
    match btree {
        Btree::alloc |
        Btree::need_discard |
        Btree::freespace |
        Btree::bucket_gens |
        Btree::lru                 => passes![check_alloc_info],
        Btree::backpointers        => passes![check_btree_backpointers, check_extents_to_backpointers],
        Btree::accounting          => passes![check_allocations],
        Btree::snapshots           => passes![reconstruct_snapshots, check_topology, scan_for_btree_nodes],
        Btree::snapshot_trees      => passes![check_snapshot_trees, check_snapshots],
        Btree::extents             => passes![check_extents, check_inodes, check_extents_to_backpointers],
        Btree::inodes              => passes![check_inodes, check_extents, check_dirents, check_xattrs,
                                              check_nlinks],
        Btree::dirents             => passes![check_dirents, check_inodes, check_nlinks,
                                              check_directory_structure],
        Btree::xattrs              => passes![check_xattrs],
        Btree::reflink             => passes![check_indirect_extents, check_extents],
        Btree::subvolumes          => passes![check_subvols, check_subvol_children,
                                              check_subvolume_structure, check_root],
        Btree::subvolume_children  => passes![check_subvol_children, check_subvols],
        Btree::deleted_inodes      => passes![check_inodes],
        /* check_allocations re-derives bucket state from the stripes: */
        Btree::stripes |
        Btree::bucket_to_stripe |
        Btree::stripe_backpointers => passes![check_extents_to_backpointers],
        _                          => passes![check_topology, scan_for_btree_nodes],
    }
}

/// Btree @btree lost data: flagged - and in the forensic record, never cleared -
/// with its repairs scheduled and the errors they'll find, which the loss
/// explains, silenced. @msg is the report: unsuppressed if any of this was new,
/// so damage already reported doesn't print on every read of a bad node.
pub fn btree_lost_data(fs: &Fs, msg: &mut Printbuf, btree: Btree) -> Result<(), BchError> {
    let mut w = fs.sb_write();

    w.set_btrees_lost_data_ever(btree);
    if !fs.btree_lost_data(btree) {
        prt!(msg, "flagging btree {btree} lost data\n");
        w.set_btrees_lost_data(btree);
    }

    /* The last error, as C's ?: chain kept it: every pass is scheduled */
    let mut ret = Ok(());
    let mut run = |w: &mut SbWrite<'_>, pass| {
        if let Err(e) = run_explicit_sb(fs, msg, pass, RunRecoveryPassFlags::empty(), Some(w)) {
            ret = Err(e);
        }
    };

    /* Once we have runtime self healing for topology errors we won't need this: */
    run(&mut w, Pass::check_topology);

    /* Btree node accounting will be off: */
    w.set_err_silent(id::accounting_mismatch);
    run(&mut w, Pass::check_allocations);

    /* Minor, and not urgent, but debug wants the next fsck clean: */
    if cfg!(CONFIG_BCACHEFS_DEBUG) {
        run(&mut w, Pass::check_lrus);
    }

    for e in [id::lru_entry_bad, id::alloc_key_to_missing_lru_entry, id::backpointer_to_missing_ptr,
              id::alloc_key_data_type_wrong, id::alloc_key_dirty_sectors_wrong, id::need_discard_key_wrong,
              id::freespace_key_wrong, id::reconcile_work_phys_incorrectly_set,
              id::reconcile_work_incorrectly_set] {
        w.set_err_silent(e);
    }
    if btree == Btree::alloc {
        for e in [id::alloc_key_gen_wrong, id::alloc_key_cached_sectors_wrong, id::alloc_key_stripe_wrong,
                  id::alloc_key_stripe_redundancy_wrong] {
            w.set_err_silent(e);
        }
    }

    for &pass in lost_data_passes(btree) {
        run(&mut w, pass);
    }

    if w.is_dirty() {
        msg.set_suppressed(false);
    }
    ret
}

/// @k, a btree node pointer at @level that repair dropped outside a
/// transaction, overwritten: the triggers an interior update runs on a node it
/// frees - its bucket's sectors and its backpointer go - committed. Not if any
/// alloc info was lost: gc rebuilds it, and the triggers would read it through
/// the damage - or, the accounting btree lost, take a node off counters that
/// never had it.
pub(crate) fn repair_drop_triggers(trans: &BtreeTrans<'_>, btree: Btree, level: u32, k: &BkeyI)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    if (0..fs.btree_id_nr_alive()).any(|b| btree_id_is_alloc(b) && fs.btree_lost_data(Btree(b))) {
        return Ok(());
    }
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| key_delete_trigger(t, btree, level, k))
}

/// The alloc info dropped, to be rebuilt: the passes that rebuild it required,
/// the errors they'll find silenced, and the alloc btrees killed. For
/// -o reconstruct_alloc, or a filesystem with no alloc info going read-write.
fn reconstruct_alloc(fs: &Fs) {
    {
        let mut w = fs.sb_write();

        let rebuild = Pass::check_allocations | Pass::check_alloc_info | Pass::check_lrus |
            Pass::check_extents_to_backpointers | Pass::check_alloc_to_lru_refs;
        let required = &mut w.ext_mut().recovery_passes_required;
        *required |= rebuild.stable();
        let required = *required;

        for e in [id::ptr_to_missing_alloc_key, id::ptr_gen_newer_than_bucket_gen, id::stale_dirty_ptr,
                  id::dev_usage_buckets_wrong, id::dev_usage_sectors_wrong, id::dev_usage_fragmented_wrong,
                  id::fs_usage_btree_wrong, id::fs_usage_cached_wrong, id::fs_usage_persistent_reserved_wrong,
                  id::fs_usage_replicas_wrong, id::alloc_key_to_missing_lru_entry,
                  id::alloc_key_data_type_wrong, id::alloc_key_gen_wrong, id::alloc_key_dirty_sectors_wrong,
                  id::alloc_key_cached_sectors_wrong, id::alloc_key_stripe_wrong,
                  id::alloc_key_stripe_redundancy_wrong, id::need_discard_key_wrong, id::freespace_key_wrong,
                  id::bucket_gens_key_wrong, id::freespace_hole_missing, id::ptr_to_missing_backpointer,
                  id::lru_entry_bad, id::accounting_mismatch] {
            w.set_err_silent(e);
        }

        let compat = &w.published().compat;
        compat.set(compat.get() - SbCompats::alloc_info);

        let opts = fs.opts_writer(&mut w);
        opts.recovery_passes.set(opts.recovery_passes.get().union(required.passes()));

        w.sb_mut().features -= SbFeatures::no_alloc_info;
        w.dirty();
    }

    for btree in (0..fs.btree_id_nr_alive()).filter(|&b| btree_id_is_alloc(b)) {
        fs.btree.cache.roots.lock().get_mut(btree).expect("a btree below btree_id_nr_alive()").alive = 0;
        shoot_down_journal_keys(fs, Btree(btree), 0, BTREE_MAX_DEPTH, POS_MIN, SPOS_MAX);
    }
}

/// After a journal rewind, the alloc info and backpointers are stale for
/// buckets whose state changed between the rewind point and the original
/// journal head: the fsck that repairs them - with check_backpointers_to_extents,
/// which fsck alone doesn't run - and what it finds of that, silenced.
fn journal_rewind_fsck(fs: &Fs) -> Result<(), BchError> {
    // printed once sb_lock is dropped
    let mut msg = fs.log().msg().notice();
    let mut w = fs.sb_write();
    run_explicit_sb(fs, &mut msg, Pass::check_backpointers_to_extents, RunRecoveryPassFlags::empty(),
                    Some(&mut w))?;

    for e in [id::alloc_key_data_type_wrong, id::alloc_key_gen_wrong, id::alloc_key_dirty_sectors_wrong,
              id::alloc_key_cached_sectors_wrong, id::alloc_key_stripe_wrong,
              id::alloc_key_stripe_redundancy_wrong, id::need_discard_key_wrong, id::freespace_key_wrong,
              id::freespace_hole_missing, id::bucket_gens_key_wrong, id::alloc_key_to_missing_lru_entry,
              id::lru_entry_bad, id::accounting_mismatch, id::backpointer_to_missing_ptr,
              id::ptr_to_missing_backpointer, id::need_discard_freespace_key_bad, id::stale_dirty_ptr] {
        w.set_err_silent(e);
    }
    Ok(())
}

/* journal replay: */

fn journal_replay_accounting_key(t: &TransAttempt<'_>, jk: &JournalKeys, k: &JournalKey)
    -> Result<(), BchError>
{
    let bk = jk.key(k);

    let mut iter = BtreeNodeIter::new(t, k.btree_id(), bk.k.p.into(), BTREE_MAX_DEPTH, k.level().into(),
                                      BtreeIterFlags::INTENT);
    iter.iter().traverse(t)?;

    let mut u = Bkey::default();
    let old = iter.iter().path_peek_slot(t, &mut u);

    /* Has this delta already been applied to the btree? */
    if old.k.bversion >= bk.k.bversion {
        return Ok(());
    }

    let mut new = t.bkey_make_mut_noupdate(BkeySC::from(bk))?;
    if old.is::<accounting::Accounting>() {
        accounting::accumulate(new.as_mut(), old);
    }

    if let Some(seq) = jk.key_seq(k) {
        t.set_journal_seq_to_pin(seq);
    }

    t.update(iter.iter(), new, UpdateTriggerFlags::NORUN)
}

fn journal_replay_key(t: &TransAttempt<'_>, jk: &JournalKeys, idx: usize) -> Result<(), BchError> {
    let k = &jk.keys()[idx];
    let mut iter_flags = BtreeIterFlags::INTENT | BtreeIterFlags::NOT_EXTENTS;
    let mut update_flags = UpdateTriggerFlags::NORUN;

    if k.is_overwritten() {
        return Ok(());
    }

    if let Some(seq) = jk.key_seq(k) {
        t.set_journal_seq_to_pin(seq);
    }

    /*
     * BTREE_UPDATE_key_cache_reclaim disables key cache lookup/update to
     * keep the key cache coherent with the underlying btree. Nothing
     * besides the allocator is doing updates yet so we don't need key cache
     * coherency for non-alloc btrees, and key cache fills for snapshots
     * btrees use BTREE_ITER_filter_snapshots, which isn't available until
     * the snapshots recovery pass runs.
     */
    if k.level() == 0 && k.btree_id() == Btree::alloc {
        iter_flags |= BtreeIterFlags::CACHED;
    } else {
        update_flags |= UpdateTriggerFlags::KEY_CACHE_RECLAIM;
    }

    let bk = jk.key(k);
    let mut iter = BtreeNodeIter::new(t, k.btree_id(), bk.k.p.into(), BTREE_MAX_DEPTH, k.level().into(), iter_flags);
    iter.iter().traverse(t)?;

    // A cached path's level is always there: its key cache entry, traversed
    if unlikely(!iter_flags.contains(BtreeIterFlags::CACHED) && iter.iter().node(t).is_none()) {
        drop(iter);
        return journal_replay_key_no_node(t, jk, idx, iter_flags);
    }

    /* Must be checked with btree locked: */
    if k.is_overwritten() {
        return Ok(());
    }

    if bk.is::<accounting::Accounting>() {
        return t.subbuf_push(&t.trans().accounting, bk.as_sc());
    }

    let new = t.bkey_make_mut_noupdate(BkeySC::from(bk))?;
    t.update(iter.iter(), new, update_flags)
}

#[cold]
#[inline(never)]
fn journal_replay_key_no_node(t: &TransAttempt<'_>, jk: &JournalKeys, idx: usize,
                              iter_flags: BtreeIterFlags) -> Result<(), BchError>
{
    let fs = t.fs();
    let k = &jk.keys()[idx];
    let bk = jk.key(k);

    let mut buf = Printbuf::new();
    prt!(&mut buf, "btree={} level={} {}", k.btree_id(), k.level(), BkeySC::from(bk).to_text(fs));

    if !fs.recovery.runner.passes_complete.get().intersects(Pass::scan_for_btree_nodes | Pass::check_topology) {
        fs.log().err(message!(
            "have key in journal replay for btree depth that does not exist, confused\n{}", buf));
        return fs.throw(Errcode::EINVAL_journal_replay_key_bad_btree_depth);
    }

    if !k.allocated() {
        fs.log().notice(message!(
            "dropping key in journal replay for depth that does not exist because we're recovering from scan\n{}",
            buf));
        jk.mark_overwritten(idx);
        return Ok(());
    }

    let mut iter = BtreeNodeIter::new(t, k.btree_id(), bk.k.p.into(), BTREE_MAX_DEPTH, 0, iter_flags);
    iter.iter().traverse(t)?;
    t.btree_increase_depth(iter.iter())?;
    Err(t.restart(Errcode::transaction_restart_nested))
}

fn journal_sort_seq_cmp(l: &JournalKey, r: &JournalKey) -> Ordering {
    match (l.journal_pos(), r.journal_pos()) {
        (Some(l), Some(r)) => l.journal_seq_offset.cmp(&r.journal_seq_offset),
        _                  => l.allocated().cmp(&r.allocated()),
    }
}

const REPLAY_NODE_ALLOC_SLOW_NS: u64 = 1_000_000;

/*
 * Skip the fastpath if we're low on space in the journal, or short of memory
 * - memory usage is high, or btree node allocation has lately been slow: the
 * fastpath holds every journal pin until replay finishes, but memory pressure
 * needs pins to be released so that journal reclaim can write back and free
 * btree nodes - with enough devices the journal can be bigger than RAM, and the
 * btree node cache will eat all of memory before the journal-space watermark
 * ever trips.
 */
fn replay_journal_short(fs: &Fs) -> bool {
    fs.journal.watermark() != Watermark::stripe
}

fn replay_memory_short(fs: &Fs) -> bool {
    fs.system_memory_usage_high() ||
        fs.time(TimeStat::btree_node_mem_alloc).recent_duration_ns() > REPLAY_NODE_ALLOC_SLOW_NS
}

/// A sorted-pass thread: replays @keys, a range of indices, in order, advancing
/// its start past each done.
fn replay_sorted(fs: &Fs, keys: &mut Range<usize>, replay_flags: CommitFlags) {
    let jk = fs.journal_keys_get().expect("journal replay after recovery was done with the journal keys");
    let jk = jk.value();
    let trans = btree_trans!(fs);

    while keys.start < keys.end {
        cond_resched();

        let idx = keys.start;
        let k = &jk.keys()[idx];
        if !k.is_overwritten() {
            if replay_journal_short(fs) ||
               (idx % 64 == 0 && replay_memory_short(fs)) ||
               (cfg!(CONFIG_BCACHEFS_DEBUG) && random_u64() % 8 == 0) {
                break;
            }

            let flags = replay_flags | CommitFlags::JOURNAL_RECLAIM |
                if !k.allocated() { CommitFlags::NO_JOURNAL_RES } else { CommitFlags::empty() };
            if trans.commit_do(None, flags, |t| journal_replay_key(t, jk, idx)).is_err() {
                break;
            }
        }
        fs.recovery.progress.update_count(fs);
        keys.start += 1;
    }
}

fn journal_replay(fs: &Fs) -> Result<(), BchError> {
    let jk = fs.journal_keys_get().expect("journal replay after recovery was done with the journal keys");
    let jk = jk.value();
    let keys = jk.keys();
    let mut immediate_flush = false;

    let replay_flags = CommitFlags::JOURNAL_REPLAY | CommitFlags::NO_ENOSPC | CommitFlags::NO_SKIP_NOOPS |
                       CommitFlags::SKIP_ACCOUNTING_APPLY;

    assert!(keys.is_contiguous(), "journal replay: the {} journal keys not sorted into one run", keys.len());

    if !keys.is_empty() {
        fs.journal_log_msg(message!("Starting journal replay ({} keys in entries {})",
                                    keys.len(), Seqs(&fs.journal_replay_seqs())))?;
    }

    let trans = btree_trans!(fs);

    let replays_accounting = |k: &JournalKey| {
        jk.key(k).is::<accounting::Accounting>() && !k.allocated()
    };
    let accounting_total = keys.iter().filter(|k| replays_accounting(k)).count();

    /*
     * Replay accounting keys first: we can't allow the write buffer to
     * flush accounting keys until we're done
     */
    fs.recovery.progress.init_count(Some(c"journal replay: accounting"), Units::keys,
                                    accounting_total as u64);

    for (idx, k) in keys.iter().enumerate() {
        if !replays_accounting(k) {
            continue;
        }

        cond_resched();

        let flags = CommitOpts::new()
            .flags(replay_flags | CommitFlags::JOURNAL_RECLAIM | CommitFlags::NO_JOURNAL_RES)
            .watermark(Watermark::reclaim);
        if let Err(e) = trans.commit_do(None, flags, |t| journal_replay_accounting_key(t, jk, k)) {
            fs_fatal_error!(fs, "error replaying accounting; {}", e);
            return Err(e);
        }

        jk.mark_overwritten(idx);
        fs.recovery.progress.update_count(fs);
    }

    fs.flags.set(Flag::accounting_replay_done, true);

    /*
     * k->allocated means the key wasn't read in from the journal,
     * rather it was from early repair code
     */
    immediate_flush |= keys.iter().any(|k| k.allocated());

    trans.unlock_long();

    /*
     * Replay keys in sorted order using multiple threads - better locality
     * of btree access. When the journal or memory runs short, replay just
     * enough in journal order to relieve it - unpinning old journal entries -
     * then go back to the threads.
     */
    let per_thread = keys.len().div_ceil(num_online_cpus() as usize).max(1);
    let mut ranges: Vec<_> = Vec::try_from_iter((0..keys.len()).step_by(per_thread)
                                        .map(|i| i..(i + per_thread).min(keys.len())))?;

    /*
     * Journal order only moves forward - every key left after a journal-order
     * round is from an entry it hasn't released - so it's one sort, and a
     * cursor across rounds. A key is done if it's overwritten, or its thread
     * is past it.
     */
    let mut by_seq: Vec<_> = Vec::try_from_iter(0..keys.len())?;
    sort_nonatomic(&mut by_seq, |&l, &r| journal_sort_seq_cmp(&keys[l], &keys[r]));
    let mut by_seq = by_seq.iter().copied();
    let (mut nr_journal_order, mut nr_rounds) = (0, 0);

    loop {
        fs.recovery.progress.init_count(Some(c"journal replay: sorted pass"), Units::keys,
                                        ranges.iter().map(|r| r.len() as u64).sum());

        par::scope::<BchError, _>(Backend::Workqueue(Queue::system_dfl()), fs.tasks(), |sc| {
            for r in ranges.iter_mut() {
                sc.spawn(format_args!("journal replay"), move || {
                    replay_sorted(fs, r, replay_flags);
                    Ok(())
                })?;
            }
            Ok(())
        })?;

        if ranges.iter().all(|r| r.is_empty()) {
            break;
        }

        let why = if replay_journal_short(fs) {
            "journal short"
        } else if replay_memory_short(fs) {
            "memory short"
        } else {
            "a commit blocked"
        };
        fs.log().info(message!("journal replay: to journal order at entry {}, {why}",
                               fs.journal.replay_journal_seq.get()));

        /*
         * Now, replay remaining keys in the order in which they appear in
         * the journal, unpinning those journal entries as we go - until
         * neither the journal nor memory is short, and two entries past that
         * for a cushion:
         */
        fs.recovery.progress.init_count(Some(c"journal replay: journal-order pass"), Units::keys,
                                        by_seq.len() as u64);

        let mut relieved_at = None;
        let nr_before = nr_journal_order;
        nr_rounds += 1;
        for idx in by_seq.by_ref() {
            cond_resched();
            fs.recovery.progress.update_count(fs);

            let k = &keys[idx];
            if k.is_overwritten() || idx < ranges[idx / per_thread].start {
                continue;
            }
            nr_journal_order += 1;

            fs.journal.replay_pins_put(jk.key_seq(k).unwrap_or(fs.journal.lock.replay_journal_seq_end.get()));

            let mut flags = CommitOpts::new().flags(replay_flags);
            if !k.allocated() {
                flags = flags.flags(CommitFlags::NO_JOURNAL_RES).watermark(Watermark::reclaim);
            }
            if let Err(e) = trans.commit_do(None, flags, |t| journal_replay_key(t, jk, idx)) {
                return fs.log().err_msg(Err(e), message!(
                    "while replaying key at btree={} level={}:", k.btree_id(), k.level()));
            }

            /* accounting keys are deltas: the threads mustn't replay one again */
            if k.btree_id() == Btree::accounting {
                jk.mark_overwritten(idx);
            }
            assert!(k.is_overwritten(), "journal key {idx} replayed, but not overwritten");

            if !replay_journal_short(fs) && !replay_memory_short(fs) {
                let seq = fs.journal.replay_journal_seq.get();
                if seq >= *relieved_at.get_or_insert(seq) + 2 {
                    fs.log().info(message!("journal replay: back to sorted order at entry {seq}, after {} keys in journal order",
                                           nr_journal_order - nr_before));
                    break;
                }
            }
        }

        trans.unlock_long();
    }

    if nr_rounds != 0 {
        fs.log().info(message!("journal replay: {nr_journal_order} of {} keys replayed in journal order, in {nr_rounds} rounds",
                               keys.len()));
    }

    if !fs.opts.retain_recovery_info.get() &&
       fs.recovery.runner.pass_done.get() >= Pass::journal_replay {
        journal_keys_put_initial(fs);
    }

    fs.journal.replay_pins_put(fs.journal.lock.replay_journal_seq_end.get());
    fs.journal.replay_journal_seq.set(0);

    fs.journal.set_replay_done();
    fs.copygc_wakeup();

    /* if we did any repair, flush it immediately */
    if immediate_flush {
        fs.journal_flush_outstanding_pins();
        fs.journal_meta()?;
    }

    if !keys.is_empty() {
        let _ = fs.journal_log_msg(message!("journal replay finished"));
    }
    Ok(())
}

crate::recovery_pass!(journal_replay => journal_replay);

/* journal replay early: */

fn journal_replay_entry_early(fs: &Fs, entry: &JsetEntry) -> Result<(), BchError> {
    match entry.typed() {
        Ok(JsetEntryRef::btree_root(e)) => {
            let Some(k) = e.start().iter().next() else { return Ok(()) };
            let id = u32::from(entry.btree_id);

            if fsck_err_on!(fs, id >= BTREE_ID_NR_MAX, invalid_btree_id,
                            "invalid btree id {} (max {})", id, BTREE_ID_NR_MAX)? {
                return Ok(());
            }

            let mut roots = fs.btree.cache.roots.lock();

            roots.grow_to(id)?;

            let r = roots.get_mut(id).expect("grown to it");
            r.level = entry.level;
            let Ok(()) = r.key.set(k);
            r.alive = 1;
            roots.published().roots_error[id as usize].store(None);

            /* every journal entry carries every root, this version's btrees or not: */
            let nr_roots = Btree::NR + roots.roots_extra.len() as u32;
            drop(roots);
            if id >= Btree::NR {
                fs.journal_entry_res_resize(&fs.btree.root_journal_res,
                                            roots_journal_u64s(nr_roots));
            }
        }
        Ok(JsetEntryRef::usage(u)) => {
            if entry.btree_id == FsUsageType::key_version.0 as u8 {
                fs.key_version.store(u.v.get() as i64, Relaxed);
            }
        }
        Ok(JsetEntryRef::blacklist(bl)) => {
            fs.journal_seq_blacklist_add(bl.seq.get(), bl.seq.get().wrapping_add(1))?;
        }
        Ok(JsetEntryRef::blacklist_v2(bl)) => {
            fs.journal_seq_blacklist_add(bl.start.get(), bl.end.get().wrapping_add(1))?;
        }
        Ok(JsetEntryRef::clock(clock)) => {
            fs.io_clock[usize::from(clock.rw)].now.store(clock.time.get() as i64, Relaxed);
        }
        _ => {}
    }
    Ok(())
}

fn journal_replay_early(fs: &Fs, clean: Option<&SbFieldClean<Validated>>)
    -> Result<(), BchError>
{
    if let Some(clean) = clean {
        for entry in clean.start().iter() {
            journal_replay_entry_early(fs, entry)?;
        }
    } else {
        let jk = fs.journal_keys_get().expect("early replay after recovery was done with the journal keys");
        for (_, j) in jk.value().replays() {
            for entry in j.start.iter() {
                journal_replay_entry_early(fs, entry)?;
            }
        }
    }

    Ok(())
}

/* sb clean section: */

fn read_btree_roots(fs: &Fs) -> Result<(), BchError> {
    let mut buf = Printbuf::new();

    for i in 0..fs.btree_id_nr_alive() {
        let Some((key, level)) = fs.btree.cache.roots.lock().get(i)
            .filter(|r| r.alive != 0)
            .map(|r| (BkeyBuf::from_key(&*r.key), r.level))
        else {
            continue;
        };

        buf.reset();
        prt!(&mut buf, "btree={} level={}", Btree(i), level);

        let invalid = fs.btree.cache.roots.error(i).is_some();
        let fixed = if invalid {
            mustfix_fsck_err!(fs, btree_root_bkey_invalid, "invalid btree root {}", buf)?
        } else {
            let level = Level::new(level).expect("a root's level, checked by journal_entry_btree_root_validate()");
            let read = fs.btree_root_read(Btree(i), key.as_ref(), level);
            fs.btree_id_root_set_error(i, read.err());
            match read {
                Ok(())  => false,
                Err(e)  => mustfix_fsck_err!(fs, btree_root_read_error, "error reading btree root {}: {}", buf, e)?,
            }
        };
        if fixed && btree_id_can_reconstruct(i) {
            fs.btree_id_root_set_error(i, None);
            // an invalid key's pointers aren't to be trusted with triggers
            if !invalid {
                fs.recovery.dropped.lock().push((Btree(i), u32::from(level) + 1, key))?;
            }
        }
    }

    for i in 0..Btree::NR {
        if fs.btree_id_root(i).is_none() && fs.btree.cache.roots.error(i).is_none() {
            {
                let mut roots = fs.btree.cache.roots.lock();
                let r = roots.get_mut(i).expect("a known btree's root");
                r.alive = 0;
                r.level = 0;
            }
            fs.btree_root_alloc_fake(Btree(i), Level::LEAF);
        }
    }
    Ok(())
}

fn set_may_go_rw(fs: &Fs) -> Result<(), BchError> {
    /*
     * After we go RW, the journal keys buffer can't be modified (except for
     * setting journal_key->overwritten: it will be accessed by multiple
     * threads
     */
    if let Some(jk) = fs.journal_keys_get() {
        fs.not_rw().get_mut_of(&jk.value().keys).make_contiguous();
    }

    fs.flags.set(Flag::may_go_rw, true);

    /* Before going rw, and anything that could start a logged op: */
    logged_ops::note_unfinished(fs)?;

    if passes::go_rw_in_recovery(fs) ||
       (fs.flags.get(Flag::may_upgrade_downgrade) && inode::has_deleted_inodes(fs)?) {
        if fs.feature(SbFeature::no_alloc_info) {
            fs.log().info(message!(
                "mounting a filesystem with no alloc info read-write; will recreate"));
            reconstruct_alloc(fs);
        }

        return fs.state_lock_write().start_rw();
    }
    Ok(())
}

crate::recovery_pass!(set_may_go_rw => set_may_go_rw);

fn recovery(fs: &Fs) -> Result<(), BchError> {
    let mut journal_start = JournalStartInfo::default();

    let mut clean = if fs.sb.clean.get() {
        let c = fs.read_superblock_clean()?;

        fs.log().info(message!(
            "recovering from clean shutdown, journal seq {}", c.journal_seq.get()));

        journal_sb::sb_journal_sort(fs)?;
        Some(c)
    } else {
        fs.log().info(message!("recovering from unclean shutdown"));
        None
    };

    journal_sb::journal_pos_from_member_info_resume(fs);

    let read_journal = !fs.sb.clean.get() ||
        fs.opts.retain_recovery_info.get() ||
        fs.opts.journal_rewind.get() != 0 ||
        fs.opts.scrub_recent_journal_entries.get() == ScrubJournalOpt::always;
    let mut use_clean = !read_journal;

    if read_journal {
        fs.log().verbose(message!("starting journal read"));
        journal_start = journal_read(fs)?;

        /*
         * If we found persisted rewind ranges from a previous
         * crashed rewind, re-read any journal entries that were
         * dropped because they were older than last_seq:
         */
        journal_reread_for_rewind(fs)?;

        /*
         * note: cmd_list_journal needs the blacklist table fully up to date so
         * it can asterisk ignored journal entries:
         */
        if fs.opts.read_journal_only.get() {
            return Ok(());
        }

        /*
         * bch2_journal_read() leaves clean false if it found no flush
         * entry at all - an empty journal, not a dirty one:
         */
        if mustfix_fsck_err_on!(fs, fs.sb.clean.get() &&
                                    !fs.journal_replay_seqs().is_empty() &&
                                    !journal_start.clean,
                                clean_but_journal_not_empty,
                                "filesystem marked clean but journal not empty")? {
            let mut sb = fs.sb_lock();
            sb.published().compat.set(fs.sb.compat.get() - SbCompats::alloc_info);
            sb.sb_mut().set_clean(false);
            sb.published().clean.set(false);
        }

        let jk = fs.journal_keys_get().expect("recovery after it was done with the journal keys");
        let jk = jk.value();
        let mut last_journal_entry = jk.all_replays_rev().find(|(i, _)| !i.ignored()).map(|(_, j)| j);

        if last_journal_entry.is_none() {
            fsck_err_on!(fs, !fs.sb.clean.get(), dirty_but_no_journal_entries,
                         "no journal entries found")?;
            if clean.is_some() {
                use_clean = true;
            } else if let Some(i) = fs.not_rw().get_mut_of(&jk.entries).slots_rev_mut(..).find_map(Option::as_mut) {
                i.ignore_blacklisted = false;
                i.ignore_not_dirty = false;
                /*
                 * This was probably a NO_FLUSH entry,
                 * so last_seq was garbage - but we know
                 * we're only using a single journal
                 * entry, set it here:
                 */
                i.j.last_seq = i.j.seq;
                last_journal_entry = jk.all_replays_rev().next().map(|(_, j)| j);
            }
        }

        if !use_clean && fs.sb.clean.get() {
            if let (Some(c), Some(j)) = (clean.as_deref(), last_journal_entry) {
                if !fs.verify_superblock_clean(c, j)? {
                    clean = None;
                }
            }
        }
    }

    if use_clean {
        let Some(c) = clean.as_deref() else {
            fs.log().err(message!("no superblock clean section found"));
            return fs.throw(Errcode::fsck_repair_impossible);
        };

        journal_start.cur_seq = c.journal_seq.get().wrapping_add(1);
    }

    journal_replay_early(fs, clean.as_deref())?;

    {
        let state = fs.state_lock_write();
        fs.resize_on_mount(&state)?;
    }

    if fs.feature(SbFeature::small_image) {
        fs.log().info(message!("filesystem is an unresized image file, mounting ro"));
        fs.opts_writer(&mut fs.sb_lock()).read_only.set(true);
    }

    if fs.feature(SbFeature::no_default_sb) {
        fs.log().info(message!("filesystem does not have default superblock layout, mounting ro"));
        fs.opts_writer(&mut fs.sb_lock()).read_only.set(true);
    }

    if !fs.opts.read_only.get() && fs.feature(SbFeature::no_alloc_info) {
        fs.log().info(message!(
            "mounting a filesystem with no alloc info read-write; will recreate"));

        reconstruct_alloc(fs);
    } else if fs.opts.dangerously_reconstruct_alloc.get() {
        let _ = fs.journal_log_msg(message!("dropping alloc info"));
        fs.log().info(message!("dropping and reconstructing all alloc info"));

        reconstruct_alloc(fs);
    }

    if let Some(from) = fs.journal_rewound_from() {
        fs.not_rw().journal_add_rewind_range(from..fs.journal_replay_seq_end.get())?;
        journal_rewind_fsck(fs)?;
        journal_reread_for_rewind(fs)?;
    }

    if fs.feature(SbFeature::no_alloc_info) {
        /* We can't go RW to fix errors without alloc info */
        let mut sb = fs.sb_lock();
        let w = fs.opts_writer(&mut sb);
        let fix = w.fix_errors.get();
        if fix == FsckErrOpt::yes || fix == FsckErrOpt::ask {
            w.fix_errors.set(FsckErrOpt::no);
        }
        if w.errors.get() == ErrorAction::fix_safe {
            w.errors.set(ErrorAction::continue_);
        }
    }

    /*
     * After an unclean shutdown, skip the journal sequence numbers that may
     * be on disk past the newest flush: journal entries that landed unflushed,
     * which we may not have seen, and btree nodes written referencing them
     * (btree writes lead the journal). Those sequences are blacklisted below,
     * so btree writes referencing them are ignored on replay.
     *
     * Past JOURNAL_UNFLUSHED_MAX from the last seq flushed or blacklisted
     * when the journal started, every entry it opened was a flush, so
     * written only after everything before it: at most the pipeline past
     * that. 4096 past the newest we've seen is for a filesystem last written
     * before that bound.
     */
    if !fs.sb.clean.get() {
        let durable = fs.journal_replay_seq_end.get().max(fs.journal_seq_blacklist.last_blacklisted() + 1);
        journal_start.cur_seq = journal_start.cur_seq.wrapping_add(4096)
            .max(durable + JOURNAL_UNFLUSHED_MAX + u64::from(JOURNAL_BUF_NR));
    }

    let unflushed = fs.journal_replay_seq_end.get()..journal_start.cur_seq;
    if !fs.journal_replay_seqs().is_empty() && !unflushed.is_empty() {
        fs.journal_log_msg(message!("blacklisting entries {}", Seqs(&unflushed)))?;
        fs.journal_seq_blacklist_add(unflushed.start, unflushed.end)?;
    }

    /*
     * Skip past versions that might have possibly been used (as nonces),
     * but hadn't had their pointers written:
     */
    if fs.sb.encryption_type.get() != 0 && !fs.sb.clean.get() {
        fs.key_version.fetch_add(1 << 16, Relaxed);
    }

    keys_sort(fs)?;

    read_btree_roots(fs)?;

    fs.flags.set(Flag::btree_running, true);

    /* some mount options can only be checked after the btree is running */
    opts_hooks_pre_set(fs)?;

    fs.sb_set_upgrade_extra();

    if fs.journal_scrub_will_run() {
        fs.flags.set(Flag::scrub_journal, true);
        let rewind_seq = scrub_journal::scrub(fs)?;
        fs.flags.set(Flag::scrub_journal, false);

        /*
         * Done with the keys from before the replay start: re-sort
         * without them, before accounting read and replay - the
         * rewind below re-sorts anyway.
         */
        let resort = fs.journal_scrub_seq.get() != 0;
        fs.journal_scrub_seq.set(0);
        if resort && rewind_seq == 0 {
            keys_sort(fs)?;
        }
        if rewind_seq != 0 {
            note_rewind(fs, rewind_seq);
            {
                let mut sb = fs.sb_lock();
                let w = fs.opts_writer(&mut sb);
                w.journal_rewind.set(rewind_seq);
                w.fsck.set(true);
            }

            fs.not_rw().journal_add_rewind_range(rewind_seq + 1..fs.journal_replay_seq_end.get())?;
            journal_rewind_fsck(fs)?;

            /*
             * Re-read journal buckets to pick up entries that
             * were dropped during the first read because they
             * were older than last_seq:
             */
            journal_reread_for_rewind(fs)?;
            keys_sort(fs)?;
        }
    }

    /*
     * Not until the journal scrub has decided whether to rewind: a rewind
     * re-reads entries from before last_seq (back to the rewind target's
     * last_seq) and replays them, so the pin fifo has to start there -
     * journal_replay_seq_start, which only a re-read lowers. Nothing above
     * needs the journal started; the blacklist, which btree node reads do
     * need, is set up before the roots are read.
     */
    fs.journal_log_msg(message!("starting journal at entry {}, replaying {}",
                                journal_start.cur_seq, Seqs(&fs.journal_replay_seqs())))?;
    fs.journal.start(journal_start)?;

    passes::run_passes_startup(fs, Pass::from_bits(0))?;

    /*
     * Normally set by the appropriate recovery pass: when cleared, this
     * indicates we're in early recovery and btree updates should be done by
     * being applied to the journal replay keys. _Must_ be cleared before
     * multithreaded use:
     */
    fs.flags.set(Flag::may_go_rw, true);
    fs.flags.set(Flag::in_fsck, false);

    /* in case we don't run journal replay, i.e. norecovery mode */
    fs.flags.set(Flag::accounting_replay_done, true);

    fs.btree.async_ops.flush();

    /* fsync if we fixed errors */
    let errors_fixed = fs.flags.get(Flag::errors_fixed) ||
        fs.flags.get(Flag::errors_fixed_silent);

    if errors_fixed {
        fs.journal_flush_outstanding_pins();
        let _ = fs.journal_meta();
    }

    if error::fsck_errs_seen(fs) {
        note_recovery_errors(fs);
    }

    /* If we fixed errors, verify that fs is actually clean now: */
    if cfg!(CONFIG_BCACHEFS_DEBUG) &&
       errors_fixed &&
       !fs.flags.get(Flag::errors_not_fixed) &&
       !fs.flags.get(Flag::error) {
        error::flush_fsck_errs(fs, true);

        fs.log().info(message!("Fixed errors, running fsck a second time to verify fs is clean"));

        let saved_fixed        = fs.flags.swap(Flag::errors_fixed, false);
        let saved_fixed_silent = fs.flags.swap(Flag::errors_fixed_silent, false);

        passes::run_passes_startup(fs, Pass::check_alloc_info)?;

        if fs.flags.get(Flag::errors_fixed) ||
           fs.flags.get(Flag::errors_fixed_silent) ||
           fs.flags.get(Flag::errors_not_fixed) {
            fs.log().err(message!("Second fsck run was not clean"));
            fs.flags.set(Flag::errors_not_fixed, true);
            fs.flags.set(Flag::fsck_unconverged, true);
        }

        fs.flags.set(Flag::errors_fixed, saved_fixed);
        fs.flags.set(Flag::errors_fixed_silent, saved_fixed_silent);
    }

    if !quota::enabled_qtypes(fs).is_empty() {
        fs.log().verbose(message!("reading quotas"));
        quota::fs_quota_read(fs)?;
        fs.log().verbose(message!("quotas done"));
    }

    {
        let mut w = fs.sb_write();
        let error = fs.flags.get(Flag::error);
        let complete = fs.recovery.runner.passes_complete.get();

        let version = w.sb().version.get();
        if w.sb().version_upgrade_complete() != version {
            w.sb_mut().set_version_upgrade_complete(version);
            w.dirty();
        }

        if !error {
            w.set_compat(SbCompat::alloc_info);
        }

        if fs.opts.fsck.get() &&
           !error &&
           fs.recovery.runner.pass_done.get() == passes::LAST &&
           !w.ext_mut().btrees_lost_data.is_empty() {
            w.ext_mut().btrees_lost_data = Btrees::empty();
            w.dirty();
        }

        if fs.opts.fsck.get() &&
           !error &&
           !fs.flags.get(Flag::errors_not_fixed) {
            w.sb_mut().set_has_errors(false);
            w.dirty();
        }

        /*
         * BCH_SB_HAS_TOPOLOGY_ERRORS forces check_topology on every mount,
         * not just fsck mounts (see the "superblock requires" path in
         * bch2_fs_recovery() startup) - so clear it whenever that pass has
         * run clean, not only under fsck. Otherwise a plain mount re-runs
         * the full (potentially very slow) pass every time and never clears
         * the flag.
         */
        if complete.has(Pass::check_topology) &&
           !error &&
           !fs.flags.get(Flag::errors_not_fixed) {
            w.sb_mut().set_has_topology_errors(false);
            w.dirty();
        }

        if blacklist_entries_gc(fs, &mut w) {
            w.dirty();
        }

        if complete.has(Pass::check_extents) &&
           complete.has(Pass::check_indirect_extents) {
            w.set_compat(SbCompat::no_stale_ptrs);
        }

        /*
         * check_allocations recomputes accounting, so it is what makes
         * the stripe fragmentation counters true.
         */
        if complete.has(Pass::check_allocations) {
            w.set_compat(SbCompat::stripe_frag_accounting);
        }

        /*
         * check_inodes runs inode_opts::check_propagated(), so
         * after it every inode's options have reached its ancestor
         * snapshots - and a later violation is a bug, not legacy state.
         */
        if complete.has(Pass::check_inodes) {
            w.set_compat(SbCompat::inode_opts_propagated);
        }
    }

    /*
     * (Hopefully unnecessary) cleanup, once per mount - we should be
     * killing replicas entries when accounting entries go to 0, but - old
     * filesystems, etc.:
     */
    let _ = fs.replicas_gc_accounted();
    Ok(())
}

pub fn fs_recovery(fs: &Fs) -> Result<(), BchError> {
    let ret = recovery(fs);

    error::flush_fsck_errs(fs, true);

    match ret {
        // accounting_read's refusal: it said why, and it runs before set_may_go_rw
        Err(e) if e.matches(Errcode::insufficient_devices_to_start) => {}
        Err(e) => recovery_failed(fs, e),
        Ok(()) => {}
    }
    ret
}

#[cold]
#[inline(never)]
fn note_rewind(fs: &Fs, rewind_seq: u64) {
    let newest = fs.journal_replay_seq_end.get() - 1;
    let mut msg = fs.log().msg();
    prt!(&mut msg, "journal scrub: device not honoring flush/FUA, rewinding from seq {} (", newest);
    fs.journal_seq_datetime_to_text(&mut msg, newest);
    prt!(&mut msg, ") back to seq {} (", rewind_seq);
    fs.journal_seq_datetime_to_text(&mut msg, rewind_seq);
    prt!(&mut msg, ")");

    let _ = fs.journal_log_msg(&*msg);
}

#[cold]
#[inline(never)]
fn note_recovery_errors(fs: &Fs) {
    let mut msg = fs.log().msg();
    prt!(&mut msg, "errors this recovery:\n");
    error::fsck_err_counts_to_text(&mut msg, fs);
    error::fsck_damaged_paths_to_text(&mut msg, fs);
}

#[cold]
#[inline(never)]
fn recovery_failed(fs: &Fs, e: BchError) {
    let mut msg = fs.log().msg();
    prt!(&mut msg, "unexpected error in fs_recovery(): {}\n", e);
    fs.emergency_read_only(&mut msg);
}

pub fn fs_initialize(fs: &Fs) -> Result<(), BchError> {
    fs.log().notice(message!("initializing new filesystem"));
    fs.flags.set(Flag::new_fs, true);

    {
        let mut sb = fs.sb_lock();
        sb.sb_mut().compat |= SbCompats::extents_above_btree_updates_done |
                              SbCompats::bformat_overflow_done |
                              SbCompats::no_stale_ptrs |
                              SbCompats::stripe_frag_accounting |
                              SbCompats::inode_opts_propagated;

        check_version_downgrade(fs, &mut sb);

        if fs.opts.version_upgrade.get() != VersionUpgradeOpt::none {
            let current = MetadataVersion::CURRENT;
            sb_upgrade(fs, &mut sb, current, false);
            sb.sb_mut().set_version_upgrade_complete(current);
            fs.write_super(&mut sb);
        }

        for ca in fs.members() {
            let m = sb.fs_member_mut(ca.dev_idx.into());
            m.set_freespace_initialized(false);
            m.set_initialized(MemberInitialized::pre_dev_usage);
        }

        fs.write_super(&mut sb);
    }

    for &btree in Btree::ALL {
        fs.btree_root_alloc_fake(btree, Level::LEAF);
    }

    fs.flags.set(Flag::btree_running, true);

    /*
     * Write out the superblock and journal buckets, now that we can do
     * btree updates
     */
    fs.log().verbose(message!("marking superblocks"));
    fs.log().err_msg(fs.trans_mark_dev_sbs(UpdateTriggerFlags::TRANSACTIONAL), message!(
        "marking superblocks"))?;

    /*
     * journal_res_get() will crash if called before this has
     * set up the journal.pin FIFO and journal.cur pointer:
     */
    fs.journal.start(JournalStartInfo { cur_seq: 1, ..Default::default() })?;

    set_may_go_rw(fs)?;
    journal_replay(fs)?;
    subvolume::initialize(fs)?;
    snapshots_read(fs)?;
    fs.presplit_shard_boundaries();
    create_root(fs)?;

    passes::set_pass_done(fs, passes::LAST);

    fs.copygc_wakeup();
    fs.reconcile_wakeup();

    if !quota::enabled_qtypes(fs).is_empty() {
        quota::fs_quota_read(fs)?;
    }

    fs.log().err_msg(fs.journal_flush(), message!("writing first journal entry"))?;

    /* Don't allow rewind into initialization entries */
    let init_seq = fs.journal_cur_seq() + 1;
    fs.journal_advance_rewind_seq(init_seq);
    fs.log().info(message!("fs initialized, journal seq {} rewind_seq {}", init_seq - 1, init_seq));

    {
        let mut w = fs.sb_write();
        w.sb_mut().set_initialized(true);
        w.sb_mut().set_clean(false);

        let ext = w.ext_mut();
        ext.errors_silent = SbErrorIds::empty();
        ext.recovery_passes_required = RecoveryPassStables::empty();
        w.dirty();
    }

    Ok(())
}

/// A new filesystem's root directory, and lost+found in it.
// Out of line: its inodes would be in fs_initialize()'s frame, under
// journal_replay() - the deepest of a new filesystem's stacks
#[inline(never)]
fn create_root(fs: &Fs) -> Result<(), BchError> {
    let mut root_inode = inode::init(fs, inode::Owner::ROOT, S_IFDIR | umode_t(0o755), dev_t::NONE, None);
    root_inode.bi_inum = BCACHEFS_ROOT_INO.into();
    root_inode.bi_subvol = BCACHEFS_ROOT_SUBVOL;
    let mut packed_inode = inode::pack(&root_inode);
    packed_inode.k.p.snapshot = u32::MAX;

    fs.log().err_msg(fs.btree_insert(Btree::inodes, &*packed_inode, None,
                                     CommitFlags::empty(), BtreeIterFlags::empty()),
                     message!("creating root directory"))?;

    let mut lostfound_inode = InodeUnpacked::default();
    inode::init_early(fs, &mut lostfound_inode);

    let mut new_subvol = Subvolume::default();
    fs.log().err_msg(fs.trans_commit_do(None, CommitFlags::empty(), |t| {
        namei::create_trans(t, SubvolInum::ROOT, &mut root_inode, &mut lostfound_inode, &mut new_subvol,
                            Some(OsStr::from_bytes(b"lost+found")), inode::Owner::ROOT, S_IFDIR | umode_t(0o700), dev_t::NONE,
                            None, SubvolInum::default(), CreateFlags::empty())?;
        Ok(())
    }), message!("creating lost+found"))?;
    Ok(())
}
