// SPDX-License-Identifier: GPL-2.0

use core::mem::offset_of;
use core::ops::Range;
use core::ptr::NonNull;
use crate::data_structures::sort::heapsort_by;
use crate::alloc::accounting_format::DataTypes;
use crate::btree::{bkey::{BkeyI, ValidateFlags}, journal_overlay::{JournalPtr, JournalReplay}};
use crate::c;
use crate::data::checksum::{csum_vstruct, NONCE_JOURNAL};
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, Csum, Jset, JsetEntry, JsetEntryRef, JsetHead, MemberState, Nonce,
    REPLICAS_MAX, ScrubJournalOpt};
use crate::fs::{Dev, Fs, SbLockGuard};
use crate::init::{dev::DevsList, error::{id, sb_error_count}};
use crate::journal::buckets::{JournalBucketStage, JournalRing};
use crate::journal::init::JournalStartInfo;
use crate::journal::journal::{JournalFlag, JournalRewindRange};
use crate::journal::validate::{self, JsetCheck};
use crate::locking::{Guard as _, Locked, Mut, Mutex, Ref};
use crate::os::bio::{io_buf, Bio, BioBox, BioOwner, BioSubmit, Buffer, IoBuf};
use crate::os::kernel::local_clock;
use crate::os::workqueue::Queue;
use crate::sb::{members::{sb_member, DevIoRef, DevReadRefKind}, members_format::MemberErrorType};
use crate::types::{GenRadix, Le32};
use crate::util::alloc::{kvzalloc, AllocError, Flags, Vec};
use crate::util::par::{self, Backend};
use crate::util::thin::{ThinBox, ThinRef};
use crate::util::vstructs::{cast_plain, cast_plain_mut, UnvalidatedWalk, Head, SelfSized, Unvalidated};
use crate::util::{DateTime, Printbuf, ToText};
use crate::{field, fs_fatal_error, fsck_err, fsck_err_on, message, new_lock, prt,
    ratelimit, warn_on};
use pin_init::{stack_pin_init, zeroed, Zeroable};

pub use crate::format::JsetEntryType;

// ---- jset helpers ----

impl JsetHead {
    /// The nonce of this journal entry: its seq, in the journal domain.
    pub fn nonce(&self) -> Nonce {
        let seq = self.seq.get();
        Nonce {
            d: [
                Le32::new(0),
                Le32::new(seq as u32),
                Le32::new((seq >> 32) as u32),
                Le32::new(NONCE_JOURNAL),
            ],
        }
    }
}

/// A journal entry's checksum covers all of it past its csum, and its
/// encryption all of it from encrypted_start.
impl Jset<Unvalidated> {
    pub fn checksum(&self, fs: &Fs) -> Csum {
        csum_vstruct(Some(fs), self.csum_type(), self.nonce(), self)
    }

    /// Or decrypted: ChaCha20 is its own inverse.
    pub fn encrypt(&mut self, fs: &Fs) -> Result<(), BchError> {
        let (ty, nonce) = (self.csum_type(), self.nonce());
        let start = offset_of!(Head<Jset>, encrypted_start);
        fs.encrypt(ty, nonce, &mut self.as_bytes_mut()[start..])
    }

    pub fn datetime(&self) -> u64 {
        self.start.iter()
            .find_map(|e| match e.typed() {
                Ok(JsetEntryRef::datetime(d)) => Some(d.seconds.get()),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub(crate) fn empty(&self) -> bool {
        self.seq == self.last_seq &&
            !self.start.iter().any(|e| {
                entry_type(e) == JsetEntryType::btree_keys && e.u64s() != 0
            })
    }
}

impl JournalReplay {
    /// A replay of jset @j, read with checksum @csum_good: no ptrs yet - its
    /// fields zeroed are that.
    fn alloc(fs: &Fs, j: &[u8], csum_good: bool) -> Result<Replay, BchError> {
        let p = kvzalloc::<Self>(Self::J_AT + j.len()).map_err(|_| fs.err(Errcode::ENOMEM_journal_entry_add))?;
        let mut r: Replay = unsafe {
            core::ptr::copy_nonoverlapping(j.as_ptr(), p.as_ptr().cast::<u8>().add(Self::J_AT), j.len());
            ThinBox::from_raw(p.cast())
        };
        r.csum_good = csum_good;
        Ok(r)
    }

    /// Its jset, for the readers after the read's final pass.
    ///
    /// XXX: known soundness issue w.r.t. value type: the jset is validated in
    /// place by that pass, validate_kept(), and nothing in its type says it
    /// has run - a replay should be Unvalidated until validate_kept() makes it
    /// Validated.
    pub fn jset(&self) -> &Jset {
        unsafe { self.j.assume_validated() }
    }

    pub(crate) fn jset_unvalidated(&self) -> &Jset<Unvalidated> {
        &self.j
    }

    /// The key @offset u64s into its jset's entries: where a journal key read
    /// from it is.
    pub(crate) fn key_at(&self, offset: u32) -> &BkeyI {
        let k = &self.j.start.as_u64s()[offset as usize..];
        unsafe { ThinRef::<BkeyI>::from_raw(NonNull::from(k).cast()) }.get()
    }

    /// Its jset's datetime entry's, in seconds: 0 if it has none.
    pub fn datetime(&self) -> u64 {
        self.jset_unvalidated().datetime()
    }

    pub(crate) fn seq(&self) -> u64 {
        self.j.seq.get()
    }

    pub fn ignored(&self) -> bool {
        self.ignore_blacklisted || self.ignore_not_dirty
    }

    pub fn ptrs(&self) -> &[JournalPtr] {
        &self.ptrs
    }
}

/// The devices replay @i's copies are on, each once - or, said, none, for more
/// than REPLICAS_MAX: no one write puts an entry on more, so they aren't
/// its replicas, and a crafted image can claim any number.
pub fn replay_devs(fs: &Fs, i: &JournalReplay) -> DevsList {
    let mut devs = DevsList::default();
    for p in i.ptrs() {
        if devs.contains(&p.dev) {
            continue;
        }
        if devs.len() >= REPLICAS_MAX as usize {
            let mut buf = Printbuf::new();
            journal_ptrs_to_text(&mut buf, fs, i);
            fs.log().err(message!(
                "journal seq {} found on more than {} devices, not tracking its replicas:\n{}",
                i.j.seq.get(), REPLICAS_MAX, buf));
            return DevsList::default();
        }
        devs.push(p.dev);
    }
    devs
}

/// kvmalloc()'d, its jset in it: C's journal_replay *, null for an empty slot.
pub type Replay = ThinBox<JournalReplay>;

/// By seq, from journal_entries_base_seq - the fs's, not ours.
#[repr(transparent)]
#[derive(Zeroable)]
pub struct JournalEntries(GenRadix<Option<Replay>>);

impl JournalEntries {
    fn idx(fs: &Fs, seq: u64) -> usize {
        seq.wrapping_sub(fs.journal_entries_base_seq.get()) as u32 as usize
    }

    /* seq may be 0, below the base: not a valid index */
    fn idx_from(fs: &Fs, seq: u64) -> usize {
        Self::idx(fs, seq.max(fs.journal_entries_base_seq.get()))
    }

    pub fn get(&self, fs: &Fs, seq: u64) -> Option<&Replay> {
        self.0.get(Self::idx(fs, seq)).and_then(Option::as_ref)
    }

    pub(crate) fn at_offset(&self, offset: u32) -> Option<&Replay> {
        self.0.get(offset as usize).and_then(Option::as_ref)
    }

    fn slot(&mut self, fs: &Fs, seq: u64) -> Result<&mut Option<Replay>, BchError> {
        self.0.get_or_alloc(Self::idx(fs, seq))
            .map_err(|_| fs.err(Errcode::ENOMEM_journal_entry_add))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Replay> {
        self.0.iter_from(0).filter_map(|(_, i)| i.as_ref())
    }

    pub fn iter_rev(&self) -> impl Iterator<Item = &Replay> {
        self.0.iter_rev().filter_map(|(_, i)| i.as_ref())
    }

    fn read_from(&self, fs: &Fs, seq: u64) -> impl Iterator<Item = &Replay> {
        self.0.iter_from(Self::idx_from(fs, seq)).filter_map(|(_, i)| i.as_ref())
    }

    fn kept_from(&self, fs: &Fs, seq: u64) -> impl Iterator<Item = &Replay> {
        self.read_from(fs, seq).filter(|i| !i.ignored())
    }

    fn slots_mut(&mut self) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.iter_mut_from(0).map(|(_, i)| i)
    }

    fn slots_mut_from(&mut self, fs: &Fs, seq: u64) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.iter_mut_from(Self::idx_from(fs, seq)).map(|(_, i)| i)
    }

    pub(crate) fn slots_rev_mut(&mut self) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.iter_rev_mut().map(|(_, i)| i)
    }
}

impl Drop for JournalEntries {
    fn drop(&mut self) {
        self.slots_mut().for_each(|i| drop(i.take()));
        self.0.free();
    }
}

pub fn journal_pos_from_member_info_set(fs: &Fs, sb: &mut SbLockGuard<'_>) {
    for ca in fs.members() {
        let ja = &ca.journal;
        let m = sb.fs_member_mut(ca.dev_idx.into());

        let cur = ca.with_journal_ring(|r| r.idx(JournalBucketStage::JOURNAL_BUCKET_cur));
        m.last_journal_bucket = Le32::new(cur);
        m.last_journal_bucket_offset = Le32::new(u32::from(ca.mi.get().bucket_size) - ja.sectors_free.get());
    }
}

pub fn journal_pos_from_member_info_resume(fs: &Fs) {
    let sb = fs.sb_lock();
    let _not_rw = fs.not_rw();

    for ca in fs.members() {
        let m = sb_member(sb.sb(), ca.dev_idx.into()).unwrap_or_else(zeroed);

        let idx = m.last_journal_bucket.get();
        if idx < ca.journal.nr() {
            ca.with_journal_ring(|r| r.set_cur(idx));
        }
        let offset = m.last_journal_bucket_offset.get();
        let bucket_size = u32::from(ca.mi.get().bucket_size);
        if offset <= bucket_size {
            ca.journal.sectors_free.set(bucket_size - offset);
        }
    }
}

fn journal_ptr_to_text(out: &mut Printbuf, fs: &Fs, p: &JournalPtr) {
    match fs.dev_get(p.dev.into()) {
        Some(ca) => ca.to_text(out),
        None     => prt!(out, "(invalid dev)"),
    }
    prt!(out, " {}:{}:{} (sector {})", p.dev, p.bucket, p.bucket_offset, p.sector);
}

pub fn journal_ptrs_to_text(out: &mut Printbuf, fs: &Fs, j: &JournalReplay) {
    out.join(" ", j.ptrs(), |out, p| journal_ptr_to_text(out, fs, p));
}

fn journal_datetime_to_text(out: &mut Printbuf, j: &Jset<Unvalidated>) {
    let t = j.datetime();
    if t != 0 {
        DateTime(t as i64).to_text(out);
    }
}

impl Fs {
    pub fn journal_seq_datetime_to_text(&self, out: &mut Printbuf, seq: u64) {
        let Some(jk) = self.journal_keys_get() else { return };
        if let Some(i) = jk.value().entries().get(self, seq) {
            journal_datetime_to_text(out, i.jset_unvalidated());
        }
    }
}

fn journal_replay_to_text(out: &mut Printbuf, fs: &Fs, j: &Replay) {
    prt!(out, "seq {} ", j.seq());
    journal_datetime_to_text(out, j.jset_unvalidated());
    prt!(out, " ");
    journal_ptrs_to_text(out, fs, j);
}

fn jset_csum_good(fs: &Fs, j: &Jset<Unvalidated>) -> (bool, Csum) {
    if !j.csum_type().valid(fs) {
        return (false, Csum::default());
    }

    let csum = j.checksum(fs);
    (csum == j.csum, csum)
}

struct ReadState<'a> {
    entries:   &'a mut JournalEntries,
    last_seq:  u64,
    /*
     * If the journal scrub will run: the newest flush entry before
     * last_seq. It can only rewind to a flush, so its first range starts
     * there, and we keep entries from there instead of from last_seq.
     * Neither ever goes backwards, so dropping below it is always safe.
     */
    scrub:     bool,
    scrub_seq: u64,
}

type ReadLock<'a> = Locked<Mutex, ReadState<'a>>;

fn journal_replay_free(fs: &Fs, slot: &mut Option<Replay>, blacklisted: bool) {
    let Some(i) = slot.as_mut() else { return };

    if blacklisted {
        i.ignore_blacklisted = true;
    } else {
        i.ignore_not_dirty = true;
    }

    if !fs.opts.read_entire_journal.get() {
        *slot = None;
    }
}

fn journal_replay_maybe_drop_overwrites<'j>(fs: &Fs, j: &'j mut Jset<Unvalidated>) -> &'j Jset<Unvalidated> {
    /* Drop overwrites, log entries if we don't need them: */
    let drop = !fs.opts.retain_recovery_info.get() &&
        fs.opts.journal_rewind.get() == 0 &&
        !fs.journal_scrub_will_run() &&
        j.start.iter().checked().all(|e| e.is_ok());

    let j = j.as_bytes_mut();
    if drop {
        const JSET_HEAD: usize = size_of::<Head<Jset>>();
        let (mut src, mut dst) = (JSET_HEAD, JSET_HEAD);
        while src < j.len() {
            let e = JsetEntry::<Unvalidated>::from_bytes(&j[src..]).expect("an entry that fits");
            let (len, ty) = (size_of_val(e), entry_type(e));
            if ty != JsetEntryType::log &&
               ty != JsetEntryType::overwrite {
                j.copy_within(src..src + len, dst);
                dst += len;
            }
            src += len;
        }

        cast_plain_mut::<Head<Jset>>(j).expect("a jset's header").set_u64s((dst - JSET_HEAD) / 8);
    }
    Jset::<Unvalidated>::from_bytes(j).expect("a jset, as long as its u64s says")
}

impl ReadState<'_> {
    /* Entries before this aren't needed (0: none found yet, keep everything) */
    fn keep_from(&self) -> u64 {
        if self.scrub { self.scrub_seq } else { self.last_seq }
    }

    /*
     * last_seq went up: the newest flush entry before it may be one we already
     * have. Everything from the old scrub_seq on is still here.
     */
    fn scrub_seq_update(&mut self, fs: &Fs) {
        let last_seq = self.last_seq;
        self.scrub_seq = self.entries.kept_from(fs, self.scrub_seq)
            .take_while(|i| i.seq() < last_seq)
            .filter(|i| !i.j.no_flush())
            .fold(self.scrub_seq, |s, i| s.max(i.seq()));
    }

    /*
     * Given a journal entry we just read, add it to the list of journal entries to
     * be replayed:
     */
    fn entry_add(&mut self, fs: &Fs, ca: &Dev, entry_ptr: JournalPtr, j: &mut Jset<Unvalidated>)
        -> Result<(), BchError>
    {
        let mut last_seq = if !j.no_flush() { j.last_seq.get() } else { 0 };
        let seq = j.seq.get();
        let read_entire_journal = fs.opts.read_entire_journal.get();

        if last_seq != 0 && fs.opts.journal_rewind.get() != 0 {
            last_seq = last_seq.min(fs.opts.journal_rewind.get());
        }

        let oldest = fs.journal.oldest_seq_found_ondisk.get();
        if oldest == 0 || seq < oldest {
            fs.journal.oldest_seq_found_ondisk.set(seq);
        }

        /* Is this entry older than the range we need? */
        if !read_entire_journal && seq < self.keep_from() {
            return Ok(());
        }

        /*
         * genradixes are indexed by a ulong, not a u64, so we can't index them
         * by sequence number directly: Assume instead that they will all fall
         * within the range of +-2billion of the filrst one we find.
         */
        if fs.journal_entries_base_seq.get() == 0 {
            fs.journal_entries_base_seq.set(seq.saturating_sub(i32::MAX as u64).max(1));
        }

        if seq.wrapping_sub(fs.journal_entries_base_seq.get()) > u64::from(u32::MAX) {
            fs.log().err(message!(
                "journal entry sequence numbers span too large a range: cannot replay, contact developers\n\
                 base {} last_seq currently {}, but have seq {}",
                fs.journal_entries_base_seq.get(), self.last_seq, seq));
            return fs.throw(Errcode::ENOMEM_journal_entry_add);
        }

        let keep_from = self.keep_from();

        if last_seq > self.last_seq {
            self.last_seq = last_seq;
            if self.scrub {
                self.scrub_seq_update(fs);
            }
        }

        /* A flush entry before last_seq, newer than the one we had */
        if self.scrub && !j.no_flush() && seq < self.last_seq {
            self.scrub_seq = self.scrub_seq.max(seq);
        }

        /* Drop entries we don't need anymore */
        if self.keep_from() > keep_from && !read_entire_journal {
            let new_keep_from = self.keep_from();
            for slot in self.entries.slots_mut_from(fs, keep_from) {
                let Some(seq) = slot.as_ref().filter(|i| !i.ignored()).map(|i| i.seq()) else { continue };
                if seq >= new_keep_from {
                    break;
                }
                journal_replay_free(fs, slot, false);
            }
        }

        let j = journal_replay_maybe_drop_overwrites(fs, j);
        let bytes = j.as_bytes();

        let slot = self.entries.slot(fs, seq)?;

        /*
         * Duplicate journal entries? If so we want the one that didn't have a
         * checksum error:
         */
        if let Some(dup) = slot.as_mut() {
            if seq != dup.seq() {
                fs.log().err(message!(
                    "seq {} != dup {} base {}", seq, dup.seq(), fs.journal_entries_base_seq.get()));
                warn_on!(true);
            }

            let identical = dup.j.as_bytes() == bytes;
            let not_identical = !identical && entry_ptr.csum_good && dup.csum_good;

            let mut same_device = false;
            for ptr in dup.ptrs() {
                if ptr.dev == ca.dev_idx {
                    if ptr.sector == entry_ptr.sector {
                        return Ok(()); /* same physical location, re-read */
                    }
                    same_device = true;
                }
            }

            let mut buf = Printbuf::new();
            journal_replay_to_text(&mut buf, fs, dup);
            buf.newline();
            prt!(&mut buf, "seq {} ", seq);
            journal_datetime_to_text(&mut buf, j);
            prt!(&mut buf, " ");
            journal_ptr_to_text(&mut buf, fs, &entry_ptr);

            dup.ptrs.push(entry_ptr).map_err(|_| fs.err(Errcode::ENOMEM_journal_entry_add))?;

            fsck_err_on!(fs, same_device, journal_entry_dup_same_device,
                         "duplicate journal entry on same device\n{}", buf)?;

            fsck_err_on!(fs, not_identical, journal_entry_replicas_data_mismatch,
                         "found duplicate but non identical journal entries\n{}", buf)?;

            if identical || !entry_ptr.csum_good {
                return Ok(());
            }
        }

        let mut i = JournalReplay::alloc(fs, bytes, entry_ptr.csum_good)?;

        match slot.take() {
            /* The first ptr should represent the jset we kept: */
            Some(dup) => i.ptrs.extend_from_slice(dup.ptrs()),
            None      => i.ptrs.push(entry_ptr),
        }.map_err(|_| fs.err(Errcode::ENOMEM_journal_entry_add))?;

        *slot = Some(i);
        Ok(())
    }
}

fn ring_back(head: usize, nr: usize) -> impl Iterator<Item = usize> {
    (1..nr).map(move |k| (head + nr - k) % nr)
}

/*
 * Bisect-stride descent to find any non-empty bucket: peek bucket[0],
 * then unpeeked positions at stride = largest power of 2 <= nr-1,
 * halving each level. Each level peeks {step, 3*step, 5*step, ...} —
 * the odd multiples of step not covered by prior larger-step levels.
 * When step reaches 0, every position has been peeked, so an "empty"
 * return guarantees the journal is genuinely empty.
 *
 * Returns the position of a non-empty bucket, or None if every bucket
 * was peeked and none contained a journal entry.
 */
fn anchor_bucket(nr: usize, seq: &mut impl FnMut(usize) -> u64) -> Option<usize> {
    if seq(0) != 0 {
        return Some(0);
    }

    if nr <= 1 {
        return None;
    }

    core::iter::successors(Some(1 << (nr - 1).ilog2()), |&step| (step > 1).then_some(step >> 1))
        .find_map(|step| (step..nr).step_by(step * 2).find(|&pos| seq(pos) != 0))
}

/*
 * Binary search forward (mod nr) from a non-empty anchor for the
 * write head — the bucket with the maximum seq. In healthy state the
 * in-use buckets form a contiguous range with monotonically increasing
 * seqs from tail to head, with the discarded region as a contiguous run
 * of empties just past the head.
 *
 * Returns the head's bucket index.
 */
fn bsearch_head(nr: usize, anchor: usize, seq: &mut impl FnMut(usize) -> u64) -> usize {
    let (mut lo, mut hi) = (anchor, anchor + nr - 1);

    while lo < hi {
        let mid = (lo + hi).div_ceil(2); /* bias high */
        let s_mid = seq(mid % nr);
        let s_lo = seq(lo % nr);

        if s_mid == 0 {
            /* mid is empty (discarded); head is in [lo, mid) */
            hi = mid - 1;
        } else if s_mid > s_lo {
            /* same in-use range, head is at or after mid */
            lo = mid;
        } else {
            /* wrapped past head; head < mid */
            hi = mid - 1;
        }
    }

    lo % nr
}

/*
 * Walk backwards (mod nr) from the write head, pushing each
 * non-empty bucket onto `order`. Stops at the first empty bucket
 * (discarded boundary). Returns false if the seqs aren't strictly
 * decreasing going backwards from head — that's the fallback signal
 * to redo with the full Pass 1 scan.
 *
 * Strictly decreasing (not just non-increasing): on a single device
 * with replicas=1 the seqs descend by 1 between adjacent buckets; on
 * multi-device with replication, a given device only sees the seqs
 * that landed on it, so gaps are normal — but a given seq still maps
 * to a single bucket per device, so two adjacent buckets with the
 * same seq is impossible and signals corruption.
 */
fn walk_inuse(nr: usize, head: usize, seq: &mut impl FnMut(usize) -> u64, order: &mut Vec<(usize, u64)>)
    -> Result<bool, AllocError>
{
    let mut prev_seq = seq(head);

    if prev_seq == 0 {
        return Ok(false);
    }

    order.push((head, prev_seq))?;

    for idx in ring_back(head, nr) {
        let s = seq(idx);
        if s == 0 {
            break;          /* hit discarded region */
        }
        if s >= prev_seq {
            return Ok(false);       /* non-decreasing — fallback */
        }

        order.push((idx, s))?;
        prev_seq = s;
    }
    Ok(true)
}

/*
 * Locate the in-use journal bucket range, populating `order` with all
 * live buckets:
 *
 *   - Fast path: binary search forward from an anchor to the head,
 *     then backwards walk while seqs are monotonic and bucket-contiguous.
 *
 *   - Slow fallback: if bsearch / walk / monotonicity / contiguity fails,
 *     ensure every bucket has been peeked, then rebuild order from every
 *     non-empty peeked bucket. Anchor descent already covers the whole
 *     ring when no anchor is found early, so the additional peeks here
 *     are bounded by nr.
 *
 *   - Anchor-not-found: every bucket peeked and empty -> journal is
 *     empty. `order` stays empty; caller falls through to the slow
 *     full-bucket-read path (which handles the empty-journal case too).
 */
fn bsearch_collect(nr: usize, mut seq: impl FnMut(usize) -> u64) -> Result<Vec<(usize, u64)>, AllocError> {
    let mut order = Vec::new();

    let Some(anchor) = anchor_bucket(nr, &mut seq) else {
        /* journal is empty — every bucket peeked, none had a jset */
        return Ok(order);
    };

    let head = bsearch_head(nr, anchor, &mut seq);

    /*
     * No post-walk seq-contiguity check: walk_inuse already enforces
     * strictly-decreasing seqs, which is the correct invariant for both
     * single-device (descend by 1) and multi-device with replication
     * (gaps where a seq went to other devices, no two adjacent buckets
     * with the same seq on this device).
     */
    if walk_inuse(nr, head, &mut seq, &mut order)? {
        return Ok(order);
    }

    /*
     * Bsearch / walk / validation failed. Peek any remaining unpeeked
     * buckets so we have a complete view, then rebuild order from every
     * non-empty bucket (same as the old Pass 1 loop did).
     */
    order.clear();
    for i in 0..nr {
        let s = seq(i);
        if s != 0 {
            order.push((i, s))?;
        }
    }
    Ok(order)
}

/*
 * Check monotonicity: walk all journal buckets backwards
 * from the write head (wrapping around). Seq should be
 * non-increasing, and once we hit an empty (discarded)
 * bucket, everything after it should also be empty.
 * Groundwork for a future binary search.
 */
fn bucket_seqs_monotonic(bucket_seq: &[u64], head: usize, out: &mut Printbuf) -> bool {
    let nr = bucket_seq.len();
    let mut prev_seq = bucket_seq[head];
    let mut monotonic = true;
    let mut saw_empty = false;

    for idx in ring_back(head, nr) {
        let seq = bucket_seq[idx];

        if seq == 0 {
            saw_empty = true;
        } else if saw_empty || seq > prev_seq {
            monotonic = false;
        }
        if seq > prev_seq {
            prt!(out, "  [{}]={} > [{}]={}\n", idx, seq, (idx + 1) % nr, prev_seq);
        }
        prev_seq = seq;
    }
    monotonic
}

/// @bytes of @ca from @sector into @bio's buffer: what it read.
fn read_at<'b>(ca: &DevIoRef<DevReadRefKind>, bio: &'b mut BioBox<Bio<Buffer<IoBuf>>>, sector: u64, bytes: usize)
    -> Result<&'b mut [u8], BchError>
{
    bio.reset(c::req_op_REQ_OP_READ);
    bio.bio_mut().shrink(bytes.try_into().expect("a journal read of 4G or more"));
    bio.submit_wait(ca.bdev(), sector)?;
    Ok(&mut bio.as_mut().get_mut().buf_mut()[..bytes])
}

/// A device's ring, as a read has it: its buckets, and the newest seq each
/// bucket had when it was copied - from the reads before.
struct RingCopy {
    buckets: Vec<u64>,
    seqs:    Vec<u64>,
}

impl RingCopy {
    /// @ca's, copied out from under j->lock into room made outside it.
    fn of(ca: &Dev) -> Result<Self, BchError> {
        let nr = ca.journal.nr() as usize;
        let (mut buckets, mut seqs) = (Vec::with_capacity(nr)?, Vec::with_capacity(nr)?);
        ca.with_journal_ring(|r| {
            assert_eq!(r.nr() as usize, nr, "{ca}: the journal ring's nr out of step with its published nr");
            buckets.extend_from_slice(r.buckets()).expect("room made for the ring's buckets");
            seqs.extend_from_slice(r.seqs()).expect("room made for the ring's seqs");
        });
        Ok(RingCopy { buckets, seqs })
    }
}

/// The newest entry a read found, and where: the write head.
struct WriteHead {
    seq:          u64,
    bucket:       u32,
    sectors_free: u32,
}

/// What a device's read found: the newest seq it saw in each bucket, and the
/// newest entry.
struct Found {
    seqs: Vec<u64>,
    head: Option<WriteHead>,
    /* A gap past replay_end may hide a newer flush if any scan was partial. */
    partial: bool,
}

impl Found {
    /// Merged into @ca's ring: each bucket's seq the newest any read saw, and
    /// cur the newest entry's bucket if it's newer than any before.
    fn merge(self, ca: &Dev) {
        let Found { seqs, head, .. } = self;
        ca.with_journal_ring(|r| {
            for (s, &n) in r.seqs_mut().iter_mut().zip(seqs.iter()) {
                *s = (*s).max(n);
            }
            if let Some(h) = head {
                if r.set_cur_if_newest(h.bucket, h.seq) {
                    ca.journal.sectors_free.set(h.sectors_free);
                }
            }
        });
    }
}

struct DevReader<'a> {
    fs:      &'a Fs,
    ca:      &'a DevIoRef<DevReadRefKind>,
    buckets: Vec<u64>,
    found:   Found,
    bio:     BioBox<Bio<Buffer<IoBuf>>>,
}

impl<'a> DevReader<'a> {
    fn new(fs: &'a Fs, ca: &'a DevIoRef<DevReadRefKind>, buckets: Vec<u64>) -> Result<Self, BchError> {
        let bytes = (ca.bucket_bytes() as usize).next_power_of_two();
        let buf = io_buf(bytes, Flags::empty()).map_err(|_| fs.err(Errcode::ENOMEM_journal_read_buf_realloc))?;
        let bio = BioBox::<Bio<Buffer<_>>>::new::<BchError, _>(
            Buffer::nr_vecs(&buf), c::req_op_REQ_OP_READ, |b| b.init_from(|bio| Ok(Buffer::fill(bio, buf))))?;
        let found = Found { seqs: Vec::from_elem(0, buckets.len())?, head: None, partial: false };
        Ok(DevReader { fs, ca, buckets, found, bio })
    }

    fn nr(&self) -> usize {
        self.buckets.len()
    }

    fn seqs(&self) -> &[u64] {
        &self.found.seqs
    }

    fn bucket_to_sector(&mut self, bucket: usize) -> u64 {
        self.ca.bucket_to_sector(self.buckets[bucket])
    }

    fn read_bucket(&mut self, read: &ReadLock<'_>, bucket: usize) -> Result<(), BchError> {
        let (fs, ca) = (self.fs, self.ca);
        let bucket_size = u64::from(ca.mi.get().bucket_size);
        let start = self.bucket_to_sector(bucket);
        let (mut offset, end) = (start, start + bucket_size);
        let mut saw_bad = false;

        let submit_time = local_clock();
        let ret = read_at(ca, &mut self.bio, offset, ca.bucket_bytes() as usize);

        ca.account_io_completion(MemberErrorType::read, submit_time, ret.is_ok());

        let Ok(buf) = ret else {
            self.found.partial = true;
            ratelimit!(ca.log()).err(message!(
                "journal read error: sector {}", offset));
            /*
             * We don't error out of the recovery process
             * here, since the relevant journal entry may be
             * found on a different device, and missing or
             * no journal entries will be handled later
             */
            return Ok(());
        };

        while offset < end {
            let j = &mut buf[((offset - start) << 9) as usize..];
            let h = cast_plain_mut::<Head<Jset>>(j).expect("a jset's header");

            let j = match validate::jset_validate_early(fs, Some(ca), h, offset, (end - offset) as u32)? {
                JsetCheck::Ok => Jset::<Unvalidated>::from_bytes_mut(j).expect("a jset, cut to fit its bucket"),
                JsetCheck::None | JsetCheck::Bad => {
                    if !saw_bad {
                        return Ok(());
                    }
                    /*
                     * On checksum error we don't really trust the size
                     * field of the journal entry we read, so try reading
                     * again at next block boundary:
                     */
                    offset += 1 << fs.block_bits();
                    continue;
                }
            };

            let sectors = j.sectors(fs.block_bits()) as u64;
            let seq = j.seq.get();
            if self.found.head.as_ref().is_none_or(|h| seq > h.seq) {
                self.found.head = Some(WriteHead {
                    seq,
                    bucket:       bucket as u32,
                    sectors_free: (end - offset - sectors) as u32,
                });
            }

            /*
             * This happens sometimes if we don't have discards on -
             * when we've partially overwritten a bucket with new
             * journal entries. We don't need the rest of the
             * bucket:
             */
            if seq < self.found.seqs[bucket] {
                return Ok(());
            }

            self.found.seqs[bucket] = seq;

            let (csum_good, csum) = jset_csum_good(fs, j);

            ca.account_io_completion(MemberErrorType::checksum, 0, csum_good);

            if !csum_good {
                /*
                 * Don't print an error here, we'll print the error
                 * later if we need this journal entry
                 */
                saw_bad = true;
            }

            if let Err(e) = j.encrypt(fs) {
                fs_fatal_error!(fs, "decrypting journal entry: {}", e);
            }

            let ptr = JournalPtr {
                csum_good,
                csum,
                dev:           ca.dev_idx,
                bucket:        bucket as u32,
                bucket_offset: (offset - start) as u32,
                sector:        offset,
            };
            read.lock().entry_add(fs, ca, ptr, j)?;

            offset += sectors;
        }

        Ok(())
    }

    /*
     * Read just the first block of a journal bucket to extract the sequence
     * number from the jset header: its seq stored in bucket_seq[bucket], or
     * left at 0 if the bucket doesn't contain a valid journal entry.
     */
    fn peek_bucket(&mut self, bucket: usize) {
        let sector = self.bucket_to_sector(bucket);
        let Ok(buf) = read_at(self.ca, &mut self.bio, sector, 512 << self.fs.block_bits()) else {
            self.found.partial = true;
            return; /* not fatal - bucket may be readable on another device */
        };

        let j = cast_plain::<Head<Jset>>(buf).expect("a jset's header");
        if j.magic.get() != self.fs.jset_magic() {
            return;
        }

        self.found.seqs[bucket] = j.seq.get();
    }

    /*
     * Peek a bucket if we haven't already: the bucket's seq, 0 if empty /
     * unreadable / not a journal entry.
     */
    fn peek_once(&mut self, peeked: &mut [bool], bucket: usize) -> u64 {
        if !peeked[bucket] {
            self.peek_bucket(bucket);
            peeked[bucket] = true;
        }
        self.seqs()[bucket]
    }

    /*
     * Read the buckets in @order - (bucket, the seq of its first entry) - and
     * return the oldest one we keep, if what we read reaches back to last_seq:
     * a bucket whose first entry is at or before it. None if it doesn't.
     */
    fn read_live(&mut self, read: &ReadLock<'_>, order: &mut [(usize, u64)]) -> Result<Option<usize>, BchError> {
        /*
         * Sort by seq descending, then read in that order. Once
         * we've read past what we keep (last_seq, or the journal
         * scrub's start), all remaining buckets are dead — stop.
         */
        heapsort_by(order, |a, b| b.1.cmp(&a.1));

        let mut last_seq_idx = 0;
        let mut oldest_first_seq = u64::MAX;
        let mut nr_read = 0;
        for &(bucket, first_seq) in order.iter() {
            self.read_bucket(read, bucket)?;
            nr_read += 1;
            oldest_first_seq = first_seq;

            let keep_from = read.lock().keep_from();

            /*
             * Once we've established where to keep from and this
             * bucket's max seq (now in bucket_seq from the full
             * read) is below it, we're done:
             */
            if keep_from != 0 && self.seqs()[bucket] < keep_from {
                break;
            }

            last_seq_idx = bucket;
        }

        if self.fs.opts.verbose.get() {
            self.ca.log().info(message!("journal read: {}/{} buckets read", nr_read, self.nr()));
        }

        let last_seq = read.lock().last_seq;
        Ok((last_seq != 0 && oldest_first_seq <= last_seq).then_some(last_seq_idx))
    }

    fn check_monotonic(&self, last_seq_idx: usize) {
        let nr = self.nr();
        let bucket_seq = self.seqs();

        /* Find write head — bucket with max seq among all buckets */
        let max_bucket = (0..nr).fold(0, |m, i| if bucket_seq[i] > bucket_seq[m] { i } else { m });

        let mut violations = Printbuf::new();
        if !bucket_seqs_monotonic(bucket_seq, max_bucket, &mut violations) {
            let mut msg = self.fs.log().msg();
            prt!(&mut msg, "{}: journal bucket seqs not monotonic\n  \
                            last_seq bucket {} write head bucket {} seq {}:\n",
                 &**self.ca, last_seq_idx, max_bucket, bucket_seq[max_bucket]);
            violations.to_text(&mut msg);
            sb_error_count(self.fs, id::journal_bucket_seq_not_monotonic);
        }
    }

    fn read_device(mut self, read: &ReadLock<'_>, full_read: bool) -> Result<Found, BchError> {
        let nr = self.nr();

        /*
         * Optimization for large journals on slow devices (e.g. SD cards):
         * first read just the header of each bucket to find sequence numbers,
         * then only fully read buckets that contain live journal entries.
         *
         * Skip when reading the entire journal is requested (fsck, debugging).
         */
        if self.fs.opts.read_entire_journal.get() || nr <= 32 || full_read {
            return self.read_all(read);
        }

        /*
         * Fast path: O(log nr + dirty_size) peeks via binary search +
         * monotonic backwards walk. bsearch_collect handles its own
         * fallback internally (rebuilds order from all peeked buckets if
         * bsearch / walk fails). An empty order on return means the
         * journal itself is empty -> slow full-bucket-read.
         */
        let mut peeked = Vec::from_elem(false, nr)?;
        let mut order = bsearch_collect(nr, |i| self.peek_once(&mut peeked, i))?;
        if order.is_empty() {
            return self.read_all(read);
        }

        if let Some(last_seq_idx) = self.read_live(read, &mut order)? {
            self.found.partial = true;
            self.check_monotonic(last_seq_idx);
            return Ok(self.found);
        }

        /*
         * The walk back from the write head stops at the first empty bucket,
         * and a crash can leave one among the live buckets: a journal write
         * in flight that never landed, its bucket discarded, with newer
         * writes completed past it. Then what we read doesn't reach back to
         * last_seq - it may not have found a flush entry at all. Peek every
         * bucket, and read the ones that aren't empty that we haven't.
         *
         * Not checked for monotonic: the empty bucket that sent us here isn't.
         */
        let mut done = Vec::from_elem(false, nr)?;
        for &(bucket, _) in order.iter() {
            done[bucket] = true;
        }
        let mut rest = Vec::new();
        for i in (0..nr).filter(|&i| !done[i]) {
            let seq = self.peek_once(&mut peeked, i);
            if seq != 0 {
                rest.push((i, seq))?;
            }
        }
        self.read_live(read, &mut rest)?;
        Ok(self.found)
    }

    fn read_all(mut self, read: &ReadLock<'_>) -> Result<Found, BchError> {
        for i in 0..self.nr() {
            self.read_bucket(read, i)?;
        }
        Ok(self.found)
    }
}

/// Each of @devs read, in parallel, each one's finds put in its slot, then
/// merged into its ring.
fn read_devices(fs: &Fs, read: &ReadLock<'_>, devs: Vec<DevIoRef<DevReadRefKind>>,
                full_read: bool) -> Result<bool, BchError> {
    let mut found: Vec<Option<Found>> = Vec::try_from_iter(devs.iter().map(|_| None))?;

    let ret = par::scope(Backend::Workqueue(Queue::system_dfl()), fs.tasks(), |s| {
        for (io, found) in devs.iter().zip(found.iter_mut()) {
            let ca: &Dev = io;
            s.spawn(format_args!("journal read {}", ca), move || {
                let ret = if ca.journal.nr() == 0 {
                    Ok(())
                } else {
                    RingCopy::of(ca)
                        .and_then(|ring| DevReader::new(fs, io, ring.buckets))
                        .and_then(|r| r.read_device(read, full_read))
                        .map(|f| *found = Some(f))
                };

                match &ret {
                    Ok(())  => if fs.opts.verbose.get() { ca.log().info(message!("journal read done")) },
                    Err(e)  => ca.log().err(message!("journal read error {}", e)),
                }
                ret
            })?;
        }
        Ok(())
    });

    let mut partial = fs.journal.flags.get(JournalFlag::degraded);
    for (ca, found) in devs.iter().zip(found) {
        if let Some(found) = found {
            partial |= found.partial;
            found.merge(ca);
            /*
             * Set dirty_idx to indicate the entire journal is full and needs to be
             * reclaimed - journal reclaim will immediately reclaim whatever isn't
             * pinned when it first runs:
             */
            ca.with_journal_ring(JournalRing::start);
        }
    }
    ret.map(|()| partial)
}

fn journal_devs(fs: &Fs, want: impl Fn(&Dev) -> bool, degraded: bool)
    -> Result<Vec<DevIoRef<DevReadRefKind>>, BchError>
{
    let mut devs = Vec::new();
    for ca in fs.members() {
        if !want(&ca) {
            continue;
        }

        let state = ca.mi.get().state;
        let ioref = (state == MemberState::rw ||
                     state == MemberState::ro)
            .then(|| fs.dev_get_ioref::<DevReadRefKind>(ca.dev_idx.into()))
            .flatten();
        match ioref {
            Some(ca) => devs.push(ca)?,
            None if degraded => fs.journal.flags.set(JournalFlag::degraded, true),
            None => {}
        }
    }
    Ok(devs)
}

pub fn journal_entry_missing_range(fs: &Fs, start: u64, end: u64) -> Option<Range<u64>> {
    assert!(start <= end);

    if start == end {
        return None;
    }

    let start = fs.journal_seq_blacklist.next_nonblacklisted(start);
    if start >= end {
        return None;
    }

    let missing = start..end.min(fs.journal_seq_blacklist.next_blacklisted(start));
    (!missing.is_empty()).then_some(missing)
}

/*
 * Returns true if any seq in [start_seq, end_seq] is missing from
 * the entries (excluding blacklisted ranges). Used to decide whether
 * to fall back to a full per-device journal read after the bsearch fast
 * path; the bsearch on any single device may legitimately have gaps on
 * multi-device + replication setups, but the union across devices must
 * cover the live range.
 *
 * An entry we read but won't replay - a noflush entry after the newest flush -
 * is not missing: this asks what the read found, not what replay will use.
 */
fn journal_has_any_missing(fs: &Fs, entries: &JournalEntries, start_seq: u64, end_seq: u64) -> bool {
    let mut seq = start_seq;

    /* From start_seq: entries before it are only kept for the journal scrub */
    for i in entries.read_from(fs, start_seq).take_while(|i| i.seq() <= end_seq) {
        if journal_entry_missing_range(fs, seq, i.seq()).is_some() {
            return true;
        }
        seq = i.seq() + 1;
    }
    journal_entry_missing_range(fs, seq, end_seq + 1).is_some()
}

fn journal_check_for_missing(fs: &Fs, entries: &JournalEntries, start_seq: u64, end_seq: u64)
    -> Result<(), BchError>
{
    let mut prev: Option<&Replay> = None;
    /* Sequence number we expect to find next, to check for missing entries */
    let mut seq = start_seq;

    /* From start_seq: entries before it are only kept for the journal scrub */
    for i in entries.kept_from(fs, start_seq) {
        assert!(seq <= i.seq());

        while let Some(missing) = journal_entry_missing_range(fs, seq, i.seq()) {
            let mut buf = Printbuf::new();
            prt!(&mut buf, "journal entries {}-{} missing! (replaying {}-{})",
                 missing.start, missing.end - 1, start_seq, end_seq);

            if let Some(prev) = prev {
                prt!(&mut buf, "\n{} at ", prev.seq());
                journal_ptrs_to_text(&mut buf, fs, prev);
                prt!(&mut buf, " size {}", prev.jset_unvalidated().sectors(fs.block_bits()));
            }

            prt!(&mut buf, "\n{} at ", i.seq());
            journal_ptrs_to_text(&mut buf, fs, i);
            prt!(&mut buf, ", continue?");

            fsck_err!(fs, journal_entries_missing, "{}", buf)?;

            seq = missing.end;
        }

        prev = Some(i);
        seq = i.seq() + 1;
    }
    Ok(())
}

fn journal_print_checksum_error(fs: &Fs, j: &Replay) {
    let mut msg = fs.log().msg();

    let csum_type = j.j.csum_type();
    let mut have_good = false;

    prt!(&mut msg, "invalid journal checksum(s) at seq {} ", j.seq());
    journal_datetime_to_text(&mut msg, j.jset_unvalidated());
    msg.newline();

    for ptr in j.ptrs() {
        if !ptr.csum_good {
            journal_ptr_to_text(&mut msg, fs, ptr);
            prt!(&mut msg, " ");
            ptr.csum.to_text(&mut msg, csum_type);
            msg.newline();
        } else {
            have_good = true;
        }
    }

    prt!(&mut msg, "should be ");
    j.j.csum.to_text(&mut msg, csum_type);

    if have_good {
        prt!(&mut msg, "\n(had good copy on another device)");
    }
}

/*
 * Re-read journal buckets needed for rewind.
 *
 * The first journal read drops entries older than the most recent flush
 * entry's last_seq.  When rewinding, we need entries back to the rewind
 * target's last_seq.  Check all rewind ranges in journal.rewind_ranges
 * and re-read any buckets containing entries we need.
 */
pub fn journal_reread_for_rewind(fs: &Fs) -> Result<(), BchError> {
    let mut not_rw = fs.not_rw();
    let (entries, rewind_ranges) = not_rw.split::<(Mut<field!(journal_keys.*.entries)>,
                                                   Ref<field!(journal.rewind_ranges)>)>();
    let mut need_from = u64::MAX;

    for range in rewind_ranges.iter() {
        let Some(p) = entries.get(fs, range.to) else {
            fs.log().err(message!("journal rewind: flush entry at seq {} not found", range.to));
            return fs.throw(Errcode::EINVAL_journal_rewind_before_discard);
        };
        // a bucket emptied in noflush entries is discarded without waiting
        // on a flush: a rewind into them would reach freed data
        if p.j.no_flush() {
            fs.log().err(message!(
                "journal rewind: entry at seq {} isn't a flush entry, and a rewind can only go to one",
                range.to));
            return fs.throw(Errcode::EINVAL_journal_rewind_not_flush);
        }

        need_from = need_from.min(p.j.last_seq.get());
    }

    if need_from == u64::MAX {
        return Ok(());
    }

    fs.log().info(message!(
        "journal rewind: re-reading entries {}-{}", need_from, fs.journal_replay_seq_start.get()));

    if need_from >= fs.journal_replay_seq_start.get() {
        return Ok(()); /* nothing extra needed */
    }

    {
        stack_pin_init!(let read: ReadLock<'_> = new_lock!(ReadState {
            entries:   &mut *entries,
            last_seq:  need_from,
            scrub:     false,
            scrub_seq: 0,
        }));

        for ca in journal_devs(fs, |ca| ca.journal.nr() != 0, false)?.iter() {
            let RingCopy { buckets, seqs } = RingCopy::of(ca)?;
            let mut r = DevReader::new(fs, ca, buckets)?;

            for (i, &seq) in seqs.iter().enumerate() {
                /* Only re-read buckets that might have entries we need */
                if seq < need_from {
                    continue;
                }

                r.read_bucket(&read, i)?;
            }
            r.found.merge(ca);
        }
    }

    /*
     * Un-ignore entries that were marked ignore_not_dirty by the first
     * read's drop_before pass — they're needed for replay now:
     */
    for i in entries.slots_mut() {
        if let Some(i) = i.as_mut().filter(|i| i.seq() >= need_from) {
            i.ignore_not_dirty = false;
        }
    }

    fs.journal_replay_seq_start.set(need_from);
    Ok(())
}

enum Newest {
    Nothing,
    NoFlush { cur_seq: u64 },
    Flush(JournalStartInfo),
}

/*
 * Iterating in reverse, find the most recent flush entry and compute
 * the three sequence number zones:
 *
 * - cur_seq: set from the highest entry of any kind (first iteration);
 *   new journal writes will start here. Must be strictly greater than
 *   every on-disk entry, including noflush entries that will be
 *   blacklisted — we must never reuse an on-disk sequence number.
 *
 * - replay_end: the most recent flush entry's seq — replay up to here.
 *
 * - last_seq: the most recent flush entry's last_seq — replay from here.
 *
 * Everything between replay_end+1 and cur_seq-1 (noflush entries and
 * torn flush writes) will be blacklisted by the caller.
 */
fn newest_flush(fs: &Fs, entries: &mut JournalEntries) -> Result<Newest, BchError> {
    let mut cur_seq = 0;
    let mut last_write_torn = false;

    for i in entries.slots_rev_mut() {
        let Some(i) = i.as_mut().filter(|i| !i.ignored()) else { continue };

        if cur_seq == 0 {
            cur_seq = i.seq() + 1;
        }

        if i.j.no_flush() {
            i.ignore_blacklisted = true;
            continue;
        }

        if !last_write_torn && !i.csum_good {
            last_write_torn = true;
            i.ignore_blacklisted = true;
            continue;
        }

        validate::jset_last_seq_check(fs, validate::jset_head_mut(i.j.as_bytes_mut()), ValidateFlags::empty())?;

        return Ok(Newest::Flush(JournalStartInfo {
            cur_seq,
            last_seq:   i.j.last_seq.get(),
            replay_end: i.seq(),
            clean:      i.jset_unvalidated().empty(),
        }));
    }

    Ok(if cur_seq == 0 { Newest::Nothing } else { Newest::NoFlush { cur_seq } })
}

pub fn journal_read(fs: &Fs) -> Result<JournalStartInfo, BchError> {
    let mut bsearch_used = !fs.opts.read_entire_journal.get();

    let mut not_rw = fs.not_rw();
    let (entries, rewind_ranges) = not_rw.split::<(Mut<field!(journal_keys.*.entries)>,
                                                   Mut<field!(journal.rewind_ranges)>)>();
    stack_pin_init!(let read: ReadLock<'_> = new_lock!(ReadState {
        entries,
        last_seq:  0,
        scrub:     fs.journal_scrub_will_run(),
        scrub_seq: 0,
    }));

    /*
     * A device the journal no longer writes to still has its journal buckets,
     * and old entries in them: only read those when asked for everything.
     */
    let wanted = |ca: &Dev| {
        fs.opts.read_entire_journal.get() ||
            fs.opts.fsck.get() ||
            ca.has_data().contains(DataTypes::journal)
    };
    let partial = read_devices(fs, &read, journal_devs(fs, &wanted, true)?, false)?;

    let mut state = read.lock();

    let newest = loop {
        let newest = newest_flush(fs, state.entries)?;

        /*
         * The fast path walks back from the write head and takes the first
         * empty bucket for the end of the journal. A journal write that was
         * in flight when we crashed, and never landed, leaves an empty bucket
         * of its own among the unflushed entries - newer writes can complete
         * first - and the walk stops there, short of the newest flush.
         *
         * What it found is only the journal if it's all there, from last_seq
         * to the newest entry. If not, read everything and start over: the
         * newest flush entry may be one we haven't seen yet, and the one we
         * picked may be a stale one, from a device the journal has since left.
         */
        let complete = match &newest {
            Newest::Nothing         => true,
            Newest::NoFlush { .. }  => false,
            Newest::Flush(info)     => {
                let need_from = match fs.opts.journal_rewind.get() {
                    0       => info.last_seq,
                    rewind  => info.last_seq.min(rewind),
                };
                let end = if partial { info.cur_seq - 1 } else { info.replay_end };
                !journal_has_any_missing(fs, state.entries, need_from, end)
            }
        };
        if !bsearch_used || complete {
            break newest;
        }

        /*
         * Re-read every journal bucket on every member device that could
         * have used the bsearch fast path (nr > 32), in parallel, each
         * device's reader skipping bsearch for the peek-every-bucket
         * path. entry_add() dedupes by genradix slot so re-adding seqs
         * the initial round already found is a no-op.
         */
        drop(state);
        read_devices(fs, &read, journal_devs(fs, |ca| ca.journal.nr() > 32 && wanted(ca), false)?, true)?;
        state = read.lock();
        bsearch_used = false;

        /* Undo newest_flush(): */
        for i in state.entries.slots_mut().flatten() {
            i.ignore_blacklisted = false;
        }
    };

    let mut info = match newest {
        Newest::Nothing => {
            fs.log().info(message!("journal read done, but no entries found"));
            return Ok(JournalStartInfo::default());
        }
        Newest::NoFlush { cur_seq } => {
            fsck_err_on!(fs, !fs.sb.clean.get(), dirty_but_no_journal_entries_post_drop_nonflushes,
                         "journal read done, but no entries found after dropping non-flushes")?;
            return Ok(JournalStartInfo { cur_seq, ..Default::default() });
        }
        Newest::Flush(info) => info,
    };

    let mut drop_before = info.last_seq;
    {
        let mut buf = Printbuf::new();
        prt!(&mut buf, "journal read done, replaying entries {}-{}", info.last_seq, info.replay_end);

        /*
         * Drop blacklisted entries and entries older than last_seq (or start of
         * journal rewind:
         */
        let rewind = fs.opts.journal_rewind.get();
        if rewind != 0 {
            let rewind_seq = fs.journal.lock.rewind_seq.get();
            if rewind_seq != 0 && rewind < rewind_seq {
                fs.log().err(message!(
                    "cannot rewind to {}: discards have invalidated journal entries before {}",
                    rewind, rewind_seq));
                return fs.throw(Errcode::EINVAL_journal_rewind_before_discard);
            }
            drop_before = drop_before.min(rewind);
            prt!(&mut buf, " (rewinding from {})", rewind);
        }

        info.last_seq = drop_before;
        if info.replay_end + 1 != info.cur_seq {
            prt!(&mut buf, " (unflushed {}-{})", info.replay_end + 1, info.cur_seq - 1);
        }

        /*
         * Not replayed - just for the journal scrub, whose first
         * flush range starts here:
         */
        fs.journal_scrub_seq.set(if state.scrub && state.scrub_seq < drop_before { state.scrub_seq } else { 0 });
        if fs.journal_scrub_seq.get() != 0 {
            prt!(&mut buf, " (scrubbing from {})", fs.journal_scrub_seq.get());
        }
        fs.log().info(message!("{}", buf));
    }

    let keep_from = match fs.journal_scrub_seq.get() { 0 => drop_before, s => s };

    for slot in state.entries.slots_mut() {
        let Some(i) = slot.as_mut().filter(|i| !i.ignored()) else { continue };
        let seq = i.seq();
        if seq < keep_from {
            journal_replay_free(fs, slot, false);
            continue;
        }

        if fs.journal_seq_is_blacklisted(seq, true) {
            fsck_err_on!(fs, !i.j.no_flush(), jset_seq_blacklisted,
                         "found blacklisted journal entry {}", seq)?;
            i.ignore_blacklisted = true;
        }
    }

    journal_check_for_missing(fs, state.entries, drop_before, info.replay_end)?;
    validate_kept(fs, rewind_ranges, state.entries, drop_before)?;
    Ok(info)
}

fn validate_kept(fs: &Fs, rewind_ranges: &mut Vec<JournalRewindRange>, entries: &mut JournalEntries, drop_before: u64)
    -> Result<(), BchError>
{
    for i in entries.slots_mut() {
        let Some(i) = i.as_mut().filter(|i| !i.ignored()) else { continue };

        /*
         * Don't print checksum errors until we know we're going to use
         * a given journal entry:
         */
        if i.ptrs().iter().any(|p| !p.csum_good) {
            journal_print_checksum_error(fs, i);
        }

        let p = i.ptrs()[0];
        let ca = fs.dev_get(p.dev.into());
        match validate::jset_validate(fs, ca.as_deref(), i.j.as_bytes_mut(), p.sector, ValidateFlags::empty())? {
            JsetCheck::Ok => {}
            /* its last_seq was past its seq, and repaired: its entries still need validating */
            JsetCheck::Bad => validate::jset_validate_entries(fs, i.j.as_bytes_mut(), ValidateFlags::empty())?,
            JsetCheck::None => unreachable!("a kept entry's magic was checked when it was read"),
        }

        /*
         * Rewind state only from the entries we replay: one kept for the
         * journal scrub could hold a rewind range that's long done.
         */
        if i.seq() < drop_before {
            continue;
        }

        for entry in i.jset().start.iter() {
            match entry.typed() {
                Ok(JsetEntryRef::rewind_limit(r)) => {
                    let mut g = fs.journal.lock.lock();
                    let p = g.published();
                    p.rewind_seq.set(r.seq.get());
                    p.rewind_seq_ondisk.set(r.seq.get());
                }
                Ok(JsetEntryRef::rewind(r)) => {
                    let range = JournalRewindRange { from: r.from.get(), to: r.to.get() };
                    let _ = rewind_ranges.push(range);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

impl Fs {
    /*
     * The journal scrub runs when asked to always. unclean - scrub whenever
     * recovery runs - is the default, and held off until the scrub has had some
     * time in CI.
     */
    pub fn journal_scrub_will_run(&self) -> bool {
        self.opts.scrub_recent_journal_entries.get() == ScrubJournalOpt::always
    }
}

// ---- entry type conversion ----

/// Convert entry type byte to the raw journal entry type.
pub fn entry_type(entry: &Head<JsetEntry>) -> JsetEntryType {
    JsetEntryType(entry.type_ as u32)
}

/// Convert entry btree_id byte to the enum, if it's a known btree.
pub fn entry_btree_id(entry: &Head<JsetEntry>) -> Option<Btree> {
    Btree::from_raw(entry.btree_id as u32)
}

// ---- JsetEntryLog helpers ----

/// A log entry's message, its NUL padding trimmed - empty for any other entry.
pub fn entry_log_msg(entry: &JsetEntry) -> &[u8] {
    let Ok(JsetEntryRef::log(l)) = entry.typed() else { return &[] };
    let data = &l.d;
    // Trim trailing nulls
    let len = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &data[..len]
}

pub fn entry_log_str_eq(entry: &JsetEntry, s: &str) -> bool {
    let msg = entry_log_msg(entry);
    msg.len() >= s.len() && &msg[..s.len()] == s.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn ring(nr: usize, tail: usize, live: usize, first: u64, step: u64) -> Vec<u64> {
        let mut r = vec![0; nr];
        for k in 0..live {
            r[(tail + k) % nr] = first + k as u64 * step;
        }
        r
    }

    fn newest_first(mut v: Vec<(usize, u64)>) -> Vec<(usize, u64)> {
        v.sort_by_key(|&(i, s)| (core::cmp::Reverse(s), i));
        v
    }

    fn in_use(r: &[u64]) -> Vec<(usize, u64)> {
        newest_first(r.iter().copied().enumerate().filter(|&(_, s)| s != 0).collect())
    }

    fn collect(r: &[u64]) -> (Vec<(usize, u64)>, usize) {
        let mut peeked = vec![false; r.len()];
        let order = bsearch_collect(r.len(), |i| { peeked[i] = true; r[i] }).unwrap();
        (newest_first(order.iter().copied().collect()), peeked.iter().filter(|&&p| p).count())
    }

    #[test]
    fn finds_the_live_buckets_wherever_they_wrap() {
        for nr in [1, 2, 3, 33, 64, 100] {
            for live in 1..=nr {
                for tail in 0..nr {
                    let r = ring(nr, tail, live, 1000, 1);
                    assert_eq!(collect(&r).0, in_use(&r), "nr {nr} tail {tail} live {live}");

                    /* found by the bisection, not the fallback's full peek */
                    let mut seq = |i: usize| r[i];
                    let anchor = anchor_bucket(nr, &mut seq).expect("a bucket in use");
                    assert_eq!(bsearch_head(nr, anchor, &mut seq), (tail + live - 1) % nr,
                               "nr {nr} tail {tail} live {live}");
                }
            }
        }
    }

    /// Replication: a device sees only the seqs written to it.
    #[test]
    fn gaps_in_the_seqs_are_still_one_range() {
        let r = ring(64, 50, 20, 1000, 3);
        let (order, peeked) = collect(&r);
        assert_eq!(order, in_use(&r));
        assert!(peeked < r.len(), "{peeked} peeks");
    }

    #[test]
    fn an_empty_journal_is_every_bucket_peeked() {
        let r = vec![0; 64];
        assert_eq!(collect(&r), (vec![], 64));
    }

    #[test]
    fn a_big_journal_is_mostly_not_peeked() {
        let r = ring(1024, 700, 10, 5000, 1);
        let (order, peeked) = collect(&r);
        assert_eq!(order, in_use(&r));
        assert!(peeked < r.len() / 2, "{peeked} peeks");
    }

    #[test]
    fn a_corrupt_ring_falls_back_to_every_bucket() {
        let mut r = ring(64, 10, 30, 1000, 1);
        r[20] = r[19];
        assert_eq!(collect(&r), (in_use(&r), 64));
    }

    #[test]
    fn monotonic_is_decreasing_back_from_the_head_then_empty() {
        let mut r = ring(16, 12, 8, 100, 1);
        let head = 3;
        assert!(bucket_seqs_monotonic(&r, head, &mut Printbuf::new()));

        r[8] = 50;      /* in use past the empty run */
        assert!(!bucket_seqs_monotonic(&r, head, &mut Printbuf::new()));

        let mut r = ring(16, 12, 8, 100, 1);
        r.swap(14, 15);
        assert!(!bucket_seqs_monotonic(&r, head, &mut Printbuf::new()));
    }
}
