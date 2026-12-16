// SPDX-License-Identifier: GPL-2.0

//! Journal read: every journal device's entries, by seq, into
//! journal_keys.entries.
//!
//! Seq ranges are half-open: a window ends at the first seq not in it.
//!
//! The read keeps entries from keep_from: last_seq, the newest last_seq of
//! the flush entries found so far before last_seq_before - with a rewind,
//! where the rewound seqs start, so last_seq is the target's. If the journal
//! scrub will run, keep_from is instead scrub_seq, the newest flush entry
//! before last_seq: the scrub can only rewind to a flush. Neither goes
//! backwards, so entries before keep_from are dropped as they're found.
//!
//! Devices are read in parallel. Reading every bucket is slow on a big
//! journal on a slow device, so a ring of more than FAST_READ_MIN_BUCKETS is
//! peeked first - a bucket's first block, for its first seq and whether that
//! entry is a flush:
//!
//! - anchor: any non-empty bucket, by bisecting strides, so that finding
//!   none means every bucket was peeked and the journal is empty;
//! - head: a binary search forward from the anchor for the largest seq -
//!   the in-use buckets are a run of increasing seqs, the discarded ones a
//!   run of empties after the head;
//! - walk: back from the head while seqs strictly decrease, to the first
//!   empty bucket. Strictly: a device only sees the seqs written to it, so
//!   gaps are normal, but one seq is in one bucket. Past the newest flush,
//!   writes land in any order, and a crash can leave a bucket empty, or
//!   with an entry from the last time round the ring: until a flush is
//!   peeked, such a bucket is a hole, and the walk goes on past it.
//!
//! If the walk fails, every bucket is peeked. The buckets found are read
//! whole, newest first, until one is entirely before keep_from. A bucket
//! peeked and not read keeps its first seq in the ring.
//!
//! A device can be missing seqs that went to others, so whether the read
//! is complete is only known over all of them: a gap from the replay start,
//! or no flush entry, and the devices that were peeked are read again whole.
//!
//! The newest flush entry gives the window, fs.journal_replay_seqs(): from
//! its last_seq (or the rewind target's) through it. cur_seq, past every
//! entry found, is where new writes start. Noflush entries past the window,
//! and the last flush write if its checksum is bad (torn), are ignored, and
//! recovery blacklists end..cur_seq.
//!
//! A rewind goes to a flush entry, never a noflush one: a bucket emptied in
//! noflush entries is discarded without waiting on a flush. The seqs rewound
//! start after the target: discards may have freed buckets emptied before
//! journal.rewind_seq, so it can't be past that start. Replaying needs
//! entries from the target's last_seq; journal_reread_for_rewind() reads
//! them for a rewind decided after the read.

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
use crate::journal::journal::JournalFlag;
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

impl JsetHead {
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
    fn alloc(fs: &Fs, j: &[u8], csum_good: bool) -> Result<Replay, BchError> {
        let p = kvzalloc::<Self>(Self::J_AT + j.len()).map_err(|_| fs.err(Errcode::ENOMEM_journal_entry_add))?;
        let mut r: Replay = unsafe {
            core::ptr::copy_nonoverlapping(j.as_ptr(), p.as_ptr().cast::<u8>().add(Self::J_AT), j.len());
            ThinBox::from_raw(p.cast())
        };
        r.csum_good = csum_good;
        Ok(r)
    }

    /// XXX: validate_kept() validates the jset in place, and nothing in the
    /// type says it has run: a replay should be Unvalidated until then.
    pub fn jset(&self) -> &Jset {
        unsafe { self.j.assume_validated() }
    }

    pub(crate) fn jset_unvalidated(&self) -> &Jset<Unvalidated> {
        &self.j
    }

    pub(crate) fn key_at(&self, offset: u32) -> &BkeyI {
        let k = &self.j.start.as_u64s()[offset as usize..];
        unsafe { ThinRef::<BkeyI>::from_raw(NonNull::from(k).cast()) }.get()
    }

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

pub type Replay = ThinBox<JournalReplay>;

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
        self.0.range(..).filter_map(|(_, i)| i.as_ref())
    }

    pub fn iter_rev(&self) -> impl Iterator<Item = &Replay> {
        self.0.range_rev(..).filter_map(|(_, i)| i.as_ref())
    }

    fn kept_from(&self, fs: &Fs, seq: u64) -> impl Iterator<Item = &Replay> {
        self.0.range(Self::idx_from(fs, seq)..).filter_map(|(_, i)| i.as_ref().filter(|i| !i.ignored()))
    }

    fn slots_mut(&mut self) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.range_mut(..).map(|(_, i)| i)
    }

    fn slots_mut_from(&mut self, fs: &Fs, seq: u64) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.range_mut(Self::idx_from(fs, seq)..).map(|(_, i)| i)
    }

    pub(crate) fn slots_rev_mut(&mut self) -> impl Iterator<Item = &mut Option<Replay>> {
        self.0.range_rev_mut(..).map(|(_, i)| i)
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
    entries:         &'a mut JournalEntries,
    last_seq:        u64,
    last_seq_before: u64,
    scrub:           bool,
    scrub_seq:       u64,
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
    fn keep_from(&self) -> u64 {
        if self.scrub { self.scrub_seq } else { self.last_seq }
    }

    fn scrub_seq_update(&mut self, fs: &Fs) {
        let last_seq = self.last_seq;
        self.scrub_seq = self.entries.kept_from(fs, self.scrub_seq)
            .take_while(|i| i.seq() < last_seq)
            .filter(|i| !i.j.no_flush())
            .fold(self.scrub_seq, |s, i| s.max(i.seq()));
    }

    fn entry_add(&mut self, fs: &Fs, ca: &Dev, entry_ptr: JournalPtr, j: &mut Jset<Unvalidated>)
        -> Result<(), BchError>
    {
        let seq = j.seq.get();
        let last_seq = if !j.no_flush() && seq < self.last_seq_before { j.last_seq.get().min(seq) } else { 0 };
        let read_entire_journal = fs.opts.read_entire_journal.get();

        let oldest = fs.journal.oldest_seq_found_ondisk.get();
        if oldest == 0 || seq < oldest {
            fs.journal.oldest_seq_found_ondisk.set(seq);
        }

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

        if self.scrub && !j.no_flush() && seq < self.last_seq {
            self.scrub_seq = self.scrub_seq.max(seq);
        }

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

fn bsearch_head(nr: usize, anchor: usize, seq: &mut impl FnMut(usize) -> u64) -> usize {
    let (mut lo, mut hi) = (anchor, anchor + nr - 1);

    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let s_mid = seq(mid % nr);
        let s_lo = seq(lo % nr);

        if s_mid == 0 {
            hi = mid - 1;
        } else if s_mid > s_lo {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    lo % nr
}

fn walk_inuse(nr: usize, head: usize, peek: &mut impl FnMut(usize) -> (u64, bool), order: &mut Vec<(usize, u64)>)
    -> Result<Walk, AllocError>
{
    let (mut prev_seq, mut flush) = peek(head);
    let mut hole = false;

    if prev_seq == 0 {
        return Ok(Walk::Unordered);
    }

    order.push((head, prev_seq))?;

    for idx in ring_back(head, nr) {
        let (s, f) = peek(idx);
        if !flush && (s == 0 || s >= prev_seq) {
            hole = true;
            if s == 0 {
                continue;
            }
        } else if s == 0 {
            break;
        } else if s >= prev_seq {
            return Ok(Walk::Unordered);
        }

        order.push((idx, s))?;
        prev_seq = s;
        flush |= f;
    }
    Ok(if hole { Walk::PastHole } else { Walk::InOrder })
}

enum Walk {
    InOrder,
    PastHole,
    Unordered,
}

fn bsearch_collect(nr: usize, mut peek: impl FnMut(usize) -> (u64, bool))
    -> Result<(Vec<(usize, u64)>, bool), AllocError>
{
    let mut order = Vec::new();

    let head = {
        let mut seq = |i| peek(i).0;
        let Some(anchor) = anchor_bucket(nr, &mut seq) else {
            return Ok((order, false));
        };
        bsearch_head(nr, anchor, &mut seq)
    };

    match walk_inuse(nr, head, &mut peek, &mut order)? {
        Walk::InOrder   => return Ok((order, false)),
        Walk::PastHole  => return Ok((order, true)),
        Walk::Unordered => {}
    }

    order.clear();
    for i in 0..nr {
        let s = peek(i).0;
        if s != 0 {
            order.push((i, s))?;
        }
    }
    Ok((order, false))
}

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

fn read_at<'b>(ca: &DevIoRef<DevReadRefKind>, bio: &'b mut BioBox<Bio<Buffer<IoBuf>>>, sector: u64, bytes: usize)
    -> Result<&'b mut [u8], BchError>
{
    bio.reset(c::req_op_REQ_OP_READ);
    bio.bio_mut().shrink(bytes.try_into().expect("a journal read of 4G or more"));
    bio.submit_wait(ca.bdev(), sector)?;
    Ok(&mut bio.as_mut().get_mut().buf_mut()[..bytes])
}

struct WriteHead {
    seq:          u64,
    bucket:       u32,
    sectors_free: u32,
}

struct Found {
    seqs: Vec<u64>,
    head: Option<WriteHead>,
}

impl Found {
    fn merge(self, ca: &Dev) {
        let Found { seqs, head } = self;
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

const FAST_READ_MIN_BUCKETS: usize = 32;

struct DevReader<'a> {
    fs:      &'a Fs,
    ca:      &'a DevIoRef<DevReadRefKind>,
    buckets: Vec<u64>,
    found:   Found,
    bio:     BioBox<Bio<Buffer<IoBuf>>>,
}

impl<'a> DevReader<'a> {
    fn new(fs: &'a Fs, ca: &'a DevIoRef<DevReadRefKind>) -> Result<Self, BchError> {
        let nr = ca.journal.nr() as usize;
        let mut buckets = Vec::with_capacity(nr)?;
        ca.with_journal_ring(|r| {
            assert_eq!(r.nr() as usize, nr, "{}: the journal ring's nr out of step with its published nr", &**ca);
            buckets.extend_from_slice(r.buckets()).expect("room made for the ring's buckets");
        });

        let bytes = (ca.bucket_bytes() as usize).next_power_of_two();
        let buf = io_buf(bytes, Flags::empty()).map_err(|_| fs.err(Errcode::ENOMEM_journal_read_buf_realloc))?;
        let bio = BioBox::<Bio<Buffer<_>>>::new::<BchError, _>(
            Buffer::nr_vecs(&buf), c::req_op_REQ_OP_READ, |b| b.init_from(|bio| Ok(Buffer::fill(bio, buf))))?;
        let found = Found { seqs: Vec::from_elem(0, buckets.len())?, head: None };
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

    fn peek_bucket(&mut self, bucket: usize) -> bool {
        let sector = self.bucket_to_sector(bucket);
        let Ok(buf) = read_at(self.ca, &mut self.bio, sector, 512 << self.fs.block_bits()) else {
            return false;
        };

        let j = cast_plain::<Head<Jset>>(buf).expect("a jset's header");
        if j.magic.get() != self.fs.jset_magic() {
            return false;
        }

        self.found.seqs[bucket] = j.seq.get();
        !j.no_flush()
    }

    fn peek_once(&mut self, peeked: &mut [Option<bool>], bucket: usize) -> (u64, bool) {
        let flush = *peeked[bucket].get_or_insert_with(|| self.peek_bucket(bucket));
        (self.seqs()[bucket], flush)
    }

    fn read_live(&mut self, read: &ReadLock<'_>, mut order: Vec<(usize, u64)>, past_hole: bool) -> Result<(), BchError> {
        let nr = self.nr();

        heapsort_by(&mut order, |a, b| b.1.cmp(&a.1));

        let mut last_seq_idx = 0;
        let mut nr_read = 0;
        for &(bucket, _) in order.iter() {
            self.read_bucket(read, bucket)?;
            nr_read += 1;

            let keep_from = read.lock().keep_from();
            if keep_from != 0 && self.seqs()[bucket] < keep_from {
                break;
            }

            last_seq_idx = bucket;
        }

        let bucket_seq = self.seqs();
        let max_bucket = (0..nr).fold(0, |m, i| if bucket_seq[i] > bucket_seq[m] { i } else { m });

        /* past a hole isn't monotonic, and is what a crash leaves */
        let mut violations = Printbuf::new();
        if !past_hole && !bucket_seqs_monotonic(bucket_seq, max_bucket, &mut violations) {
            let mut msg = self.fs.log().msg();
            prt!(&mut msg, "{}: journal bucket seqs not monotonic\n  \
                            last_seq bucket {} write head bucket {} seq {}:\n",
                 &**self.ca, last_seq_idx, max_bucket, bucket_seq[max_bucket]);
            violations.to_text(&mut msg);
            sb_error_count(self.fs, id::journal_bucket_seq_not_monotonic);
        }

        if self.fs.opts.verbose.get() {
            self.ca.log().info(message!("journal read: {}/{} buckets read", nr_read, nr));
        }
        Ok(())
    }

    fn read_device(mut self, read: &ReadLock<'_>, full_read: bool) -> Result<Found, BchError> {
        let nr = self.nr();

        let (order, past_hole) = if !self.fs.opts.read_entire_journal.get() && nr > FAST_READ_MIN_BUCKETS && !full_read {
            let mut peeked = Vec::from_elem(None, nr)?;
            bsearch_collect(nr, |i| self.peek_once(&mut peeked, i))?
        } else {
            (Vec::new(), false)
        };

        if !order.is_empty() {
            self.read_live(read, order, past_hole)?;
        } else {
            for i in 0..nr {
                self.read_bucket(read, i)?;
            }
        }
        Ok(self.found)
    }
}

fn read_devices(fs: &Fs, read: &ReadLock<'_>, devs: Vec<DevIoRef<DevReadRefKind>>,
                full_read: bool) -> Result<(), BchError> {
    let mut found: Vec<Option<Found>> = Vec::try_from_iter(devs.iter().map(|_| None))?;

    let ret = par::scope(Backend::Workqueue(Queue::system_dfl()), fs.tasks(), |s| {
        for (io, found) in devs.iter().zip(found.iter_mut()) {
            let ca: &Dev = io;
            s.spawn(format_args!("journal read {}", ca), move || {
                let ret = if ca.journal.nr() == 0 {
                    Ok(())
                } else {
                    DevReader::new(fs, io)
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

    for (ca, found) in devs.iter().zip(found) {
        if let Some(found) = found {
            found.merge(ca);
            ca.with_journal_ring(JournalRing::start);
        }
    }
    ret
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

pub fn journal_missing(fs: &Fs, mut start: u64, end: u64) -> impl Iterator<Item = Range<u64>> + '_ {
    assert!(start <= end);

    core::iter::from_fn(move || {
        start = fs.journal_seq_blacklist.next_nonblacklisted(start);
        if start >= end {
            return None;
        }
        let missing = start..end.min(fs.journal_seq_blacklist.next_blacklisted(start));
        start = missing.end;
        Some(missing)
    })
}

fn journal_gaps<'a>(fs: &'a Fs, entries: &'a JournalEntries, start: u64)
    -> impl Iterator<Item = (Range<u64>, Option<&'a Replay>, &'a Replay)> + 'a
{
    let mut prev: Option<&Replay> = None;
    entries.kept_from(fs, start).flat_map(move |i| {
        let before = prev.replace(i);
        journal_missing(fs, before.map_or(start, |p| p.seq() + 1), i.seq()).map(move |m| (m, before, i))
    })
}

fn journal_check_for_missing(fs: &Fs, entries: &JournalEntries, replay: &Range<u64>)
    -> Result<(), BchError>
{
    for (missing, prev, i) in journal_gaps(fs, entries, replay.start) {
        let mut buf = Printbuf::new();
        prt!(&mut buf, "journal entries {} missing! (replaying {})", Seqs(&missing), Seqs(replay));

        if let Some(prev) = prev {
            prt!(&mut buf, "\n{} at ", prev.seq());
            journal_ptrs_to_text(&mut buf, fs, prev);
            prt!(&mut buf, " size {}", prev.jset_unvalidated().sectors(fs.block_bits()));
        }

        prt!(&mut buf, "\n{} at ", i.seq());
        journal_ptrs_to_text(&mut buf, fs, i);
        prt!(&mut buf, ", continue?");

        fsck_err!(fs, journal_entries_missing, "{}", buf)?;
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

pub fn journal_reread_for_rewind(fs: &Fs) -> Result<(), BchError> {
    let mut not_rw = fs.not_rw();
    let (entries, rewind_ranges) = not_rw.split::<(Mut<field!(journal_keys.*.entries)>,
                                                   Ref<field!(journal.rewind_ranges)>)>();
    let mut need_from = u64::MAX;

    for rewound in rewind_ranges.iter() {
        let Some(p) = entries.iter_rev().find(|i| i.seq() < rewound.start) else {
            fs.log().err(message!("journal rewind: no entry before seq {} to rewind to", rewound.start));
            return fs.throw(Errcode::EINVAL_journal_rewind_before_discard);
        };
        if p.j.no_flush() {
            fs.log().err(message!(
                "journal rewind: entry at seq {} isn't a flush entry, and a rewind can only go to one",
                p.seq()));
            return fs.throw(Errcode::EINVAL_journal_rewind_not_flush);
        }

        need_from = need_from.min(p.j.last_seq.get());
    }

    let reread = need_from..fs.journal_replay_seq_start.get();
    if reread.is_empty() {
        return Ok(());
    }

    fs.log().info(message!("journal rewind: re-reading entries {}", Seqs(&reread)));

    {
        stack_pin_init!(let read: ReadLock<'_> = new_lock!(ReadState {
            entries:         &mut *entries,
            last_seq:        need_from,
            last_seq_before: need_from,
            scrub:           false,
            scrub_seq:       0,
        }));
        read_devices(fs, &read, journal_devs(fs, |_| true, false)?, true)?;
    }

    for i in entries.slots_mut_from(fs, need_from).flatten() {
        i.ignore_not_dirty = false;
    }

    fs.journal_replay_seq_start.set(need_from);
    Ok(())
}

enum Newest {
    Nothing,
    NoFlush { cur_seq: u64 },
    Flush { cur_seq: u64, replay: Range<u64>, clean: bool },
}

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

        return Ok(Newest::Flush {
            cur_seq,
            replay: i.j.last_seq.get()..i.seq() + 1,
            clean:  i.jset_unvalidated().empty(),
        });
    }

    Ok(if cur_seq == 0 { Newest::Nothing } else { Newest::NoFlush { cur_seq } })
}

pub fn journal_read(fs: &Fs) -> Result<JournalStartInfo, BchError> {
    let mut not_rw = fs.not_rw();
    let (entries, rewind_ranges) = not_rw.split::<(Mut<field!(journal_keys.*.entries)>,
                                                   Mut<field!(journal.rewind_ranges)>)>();
    let rewind = fs.opts.journal_rewind.get();
    let rewound_from = fs.journal_rewound_from();
    stack_pin_init!(let read: ReadLock<'_> = new_lock!(ReadState {
        entries,
        last_seq:        0,
        last_seq_before: rewound_from.unwrap_or(u64::MAX),
        scrub:           fs.journal_scrub_will_run(),
        scrub_seq:       0,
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
    read_devices(fs, &read, journal_devs(fs, &wanted, true)?, false)?;

    let mut state = read.lock();

    let read_whole = |newest: &Newest, state: &ReadState<'_>| match newest {
        Newest::Nothing         => true,
        Newest::NoFlush { .. }  => false,
        Newest::Flush { replay, .. } =>
            journal_gaps(fs, state.entries, replay.start.min(state.last_seq)).next().is_none(),
    };

    let mut newest = newest_flush(fs, state.entries)?;
    if !fs.opts.read_entire_journal.get() && !read_whole(&newest, &state) {
        drop(state);
        read_devices(fs, &read, journal_devs(fs, |ca| ca.journal.nr() as usize > FAST_READ_MIN_BUCKETS && wanted(ca), false)?, true)?;
        state = read.lock();

        /* newest_flush() marked what's past the flush entry it chose: it may not be the newest now */
        for i in state.entries.slots_mut().flatten() {
            i.ignore_blacklisted = false;
        }
        newest = newest_flush(fs, state.entries)?;
    }

    let (cur_seq, newest_replay, clean) = match newest {
        Newest::Nothing => {
            fs.log().info(message!("journal read done, but no entries found"));
            return Ok(JournalStartInfo::default());
        }
        Newest::NoFlush { cur_seq } => {
            fsck_err_on!(fs, !fs.sb.clean.get(), dirty_but_no_journal_entries_post_drop_nonflushes,
                         "journal read done, but no entries found after dropping non-flushes")?;
            return Ok(JournalStartInfo { cur_seq, clean: false });
        }
        Newest::Flush { cur_seq, replay, clean } => (cur_seq, replay, clean),
    };

    if rewound_from.is_some() && state.last_seq == 0 {
        fs.log().err(message!("cannot rewind to {}: no flush entry at or before it", rewind));
        return fs.throw(Errcode::EINVAL_journal_rewind_before_discard);
    }

    let replay = newest_replay.start.min(state.last_seq)..newest_replay.end;
    let scrub_seq = if state.scrub && state.scrub_seq < replay.start { state.scrub_seq } else { 0 };
    fs.journal_scrub_seq.set(scrub_seq);

    let mut buf = Printbuf::new();
    prt!(&mut buf, "journal read done, replaying entries {}", Seqs(&replay));
    if rewind != 0 {
        prt!(&mut buf, " (rewinding from {})", rewind);
    }
    let unflushed = replay.end..cur_seq;
    if !unflushed.is_empty() {
        prt!(&mut buf, " (unflushed {})", Seqs(&unflushed));
    }
    if scrub_seq != 0 {
        prt!(&mut buf, " (scrubbing from {})", scrub_seq);
    }
    fs.log().info(message!("{}", buf));

    let keep_from = match scrub_seq { 0 => replay.start, s => s };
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

    journal_check_for_missing(fs, state.entries, &replay)?;
    validate_kept(fs, rewind_ranges, state.entries, replay.start)?;

    let rewind_seq = fs.journal.lock.rewind_seq.get();
    if rewound_from.is_some_and(|from| rewind_seq > from) {
        fs.log().err(message!(
            "cannot rewind to {}: discards have invalidated journal entries before {}",
            rewind, rewind_seq));
        return fs.throw(Errcode::EINVAL_journal_rewind_before_discard);
    }

    fs.journal_replay_seq_start.set(replay.start);
    fs.journal_replay_seq_end.set(replay.end);
    Ok(JournalStartInfo { cur_seq, clean })
}

fn validate_kept(fs: &Fs, rewind_ranges: &mut Vec<Range<u64>>, entries: &mut JournalEntries, replay_start: u64)
    -> Result<(), BchError>
{
    for i in entries.slots_mut() {
        let Some(i) = i.as_mut().filter(|i| !i.ignored()) else { continue };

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
        if i.seq() < replay_start {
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
                    let _ = rewind_ranges.push(r.to.get().saturating_add(1)..r.from.get().saturating_add(1));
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

    pub fn journal_replay_seqs(&self) -> Range<u64> {
        self.journal_replay_seq_start.get()..self.journal_replay_seq_end.get()
    }

    pub fn journal_rewound_from(&self) -> Option<u64> {
        match self.opts.journal_rewind.get() {
            0      => None,
            target => Some(target.saturating_add(1)),
        }
    }
}

pub struct Seqs<'a>(pub &'a Range<u64>);

impl core::fmt::Display for Seqs<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            r if r.is_empty() => write!(f, "none"),
            r                 => write!(f, "{}-{}", r.start, r.end - 1),
        }
    }
}

pub fn entry_type(entry: &Head<JsetEntry>) -> JsetEntryType {
    JsetEntryType(entry.type_ as u32)
}

pub fn entry_btree_id(entry: &Head<JsetEntry>) -> Option<Btree> {
    Btree::from_raw(entry.btree_id as u32)
}

pub fn entry_log_msg(entry: &JsetEntry) -> &[u8] {
    let Ok(JsetEntryRef::log(l)) = entry.typed() else { return &[] };
    let data = &l.d;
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
        let (order, _) = bsearch_collect(r.len(), |i| { peeked[i] = true; (r[i], true) }).unwrap();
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

    /// A flush write a crash caught waiting on its preflushes, noflush writes
    /// landed past it: the walk goes on past its empty bucket, to the flush
    /// entries before it.
    #[test]
    fn the_walk_goes_on_past_a_hole() {
        let mut r = ring(1024, 100, 20, 1000, 1);
        r[115] = 0;
        let (order, past_hole) = bsearch_collect(r.len(), |i| (r[i], i < 115)).unwrap();
        assert!(past_hole);
        assert_eq!(newest_first(order.iter().copied().collect()), in_use(&r));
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
