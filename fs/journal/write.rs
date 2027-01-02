// SPDX-License-Identifier: GPL-2.0

//! Journal writes: a journal buf's entry compacted, its devices allocated,
//! checksummed and submitted - a preflush first, if its flush goes
//! separately - and, once written, completed in seq order.
//!
//! A written entry's buffer is kept as a spare for the next, up to one past the
//! journal's activity less the entries in flight: at its peak, there's still a
//! buffer for the next entry to open with. Activity goes up to the entries in
//! flight as each opens, and down one every ACTIVITY_TICK, counted from the
//! time elapsed whenever it's next looked at. The spares past it are freed as
//! writes are done, and by reclaim - which, with the journal empty, sleeps no
//! longer than till they're due.

use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::Ordering::{Relaxed, SeqCst};
use crate::alloc::dev_select::DevStripeState;
use crate::alloc::{disk_groups::{ChosenDomains, Target}, disk_groups_format::TargetEncoded};
use crate::alloc::foreground::{DevAllocList, Watermark};
use crate::alloc::replicas::DevlistEntry;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BKEY_U64S, BkeyI, BkeySC, KeyWords, ValidateFlags, POS_MIN};
use crate::btree::interior::btree_roots_to_journal_entries;
use crate::btree::iter::TransBkey;
use crate::btree::write_buffer;
use crate::c;
use crate::data::dev_bio::{DevBio, DevErrs};
use crate::data::extents_format::{Extent, ExtentPtr};
use crate::data::ptrs::{BkeyVPtrs, ExtentEntry, Ptrs, PtrsMut};
use crate::data::write_replicas::{CloneSet, InFlight, IoRefs, Refs, ReplicaErrs};
use crate::data_structures::{array_vec::ArrayVec, dst_room::{DstRoomIn, Storage}, fifo::FifoRead};
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{jset_entry_u64s, Btree, Btrees, DataType, Jset, JsetEntry, JsetEntryDatetime,
    JsetEntryRewindLimit, JsetEntryType, JsetEntryWriter, MetadataVersion, REPLICAS_MAX};
use crate::fs::{Dev, Fs};
use crate::init::dev::{DevFlag, DevsList, DevsMask};
use crate::journal::buckets::JournalBucketStage::JOURNAL_BUCKET_cur;
use crate::journal::flush_wait::{buf_waiters, JOURNAL_BUF_FLUSH, JOURNAL_BUF_FLUSH_NO_WAIT,
    JOURNAL_BUF_NOFLUSH, JOURNAL_BUF_NOT_IN_FLIGHT};
use crate::journal::journal::{Journal, JournalBuf, JournalCycleFlags, JournalFlag, JournalGuard,
    JournalLockAt, WritesInFlightAt};
use crate::journal::pins::PinsRead;
use crate::journal::reclaim::JournalSpaceFrom::journal_space_discarded;
use crate::journal::validate::jset_validate;
use crate::locking::{noio, ExclusiveGuard, Guard as _, InNoio, LockedBy, MemallocFlags, Mutex, Noio};
use crate::os::bio::{BioHead, BioRange, MappedPages};
use crate::os::kernel::{unlikely, WRITE};
use crate::os::time::{Deadline, Duration, Instant, Slack, UNIX_EPOCH};
use crate::os::workqueue::{Own, Queue};
use crate::sb::clean::{super_entries_add_common, COMMON_U64S};
use crate::sb::members::{DevIoRef, DevWriteRefKind};
use crate::util::alloc::{init_with, AllocError, Box, Global};
use crate::util::gather::Gather;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use crate::util::place::Placed;
use crate::util::ratelimit::Ratelimit;
use crate::util::rcu::read_lock;
use crate::util::refcount::{AtomicRef, RefGuard, TryRefcount};
use crate::util::task::{requeue, waiter, Resume, RunqLease, Spawn, Task, TaskDone, TaskInPlace};
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::{cast_plain_mut, cast_plain_slice_mut, plain_bytes,
    plain_bytes_mut, Head, SelfSized, Unvalidated};
use crate::util::{HumanReadable, Printbuf, ToText};
use crate::{fs_fatal_error, prt, warn_on, warn_once};
use cstruct_macros::{bitfield, in_place};
use pin_init::{pin_data, pin_init, stack_pin_init, PinInit, Zeroable};

/// A journal entry's buffer, freed with it. Its pages a bio's own, in high
/// order allocations, which the CPU sees as one buffer: up to 4M, written by
/// clones of the bio - a few bvecs each - and page aligned, O_DIRECT in
/// userspace. Made with the write that writes it, so a write allocates
/// nothing: the two go from j->free to an open entry's buf, side by side;
/// the buffer into the write as it starts, then its task, and back as it's
/// done.
pub type JsetBuf = DstRoomIn<Jset<Unvalidated>, Box<MappedPages>>;

#[cstruct_macros::incoherent]
impl JsetBuf {
    pub fn new(size: u32) -> Result<Self, BchError> {
        let pages = MappedPages::new(size as usize)?;
        Ok(DstRoomIn::from_storage(Box::init_in(init_with(|| pages), Global)?))
    }

    /// The bio it's written from, split: by clones, which borrow the range.
    pub fn split(&mut self) -> (&mut BioHead, BioRange<'_>) {
        self.storage_mut().split()
    }

    pub fn size(&self) -> u32 {
        self.capacity() as u32
    }

    pub fn as_ptr(&self) -> *mut Head<Jset> {
        self.storage().as_non_null().as_ptr().cast()
    }

    pub fn head(&self) -> &Head<Jset> {
        self.jset()
    }

    pub fn head_mut(&mut self) -> &mut Head<Jset> {
        cast_plain_mut(self.bytes_mut()).expect("a journal buffer, a jset's header at its start")
    }

    /// Where the body's first @u64s are, the entries, without the header: for
    /// the write buffer's flush, which has them by buf_lock.
    pub(crate) fn entries_ptr(&self, u64s: usize) -> NonNull<[u8]> {
        let hdr = size_of::<Head<Jset>>();
        let d = self.storage().as_non_null();
        assert!(hdr + u64s * 8 <= d.len(), "journal entries of {u64s} u64s past a buffer of {} bytes", d.len());
        let entries = d.cast::<u8>().map_addr(|a| a.checked_add(hdr).expect("a journal buffer's entries, within it"));
        NonNull::slice_from_raw_parts(entries, u64s * 8)
    }

    pub fn jset(&self) -> &Jset<Unvalidated> {
        self
    }

    pub fn jset_mut(&mut self) -> &mut Jset<Unvalidated> {
        self
    }

    /// The whole buffer, its jset and the room past it.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        plain_bytes_mut(self.storage_mut().elems_mut())
    }

    pub fn bytes(&self) -> &[u8] {
        plain_bytes(self.elems())
    }
}

/// An entry's buffer of @size, and the write that writes it.
pub type FreeBuf = (JsetBuf, MaybeRcuAlloc<JournalWrite>);

pub fn jset_buf_alloc(size: u32) -> Result<FreeBuf, BchError> {
    let buf = JsetBuf::new(size)?;
    let write = MaybeRcuAlloc::new(JournalWrite::new())?;
    Ok((buf, write))
}

/// A buf's JsetBuf, had only as what's held allows: its header with j->lock;
/// its body with buf_lock, once the entry's reservations are put - till then
/// each reservation has its own range, through ring_data
/// (res_append_entries()). The JsetBuf itself is only put in, as the entry's
/// opened, and taken out, into its write as it starts.
pub struct BufJset(BufLocked<Option<JsetBuf>>);

impl BufJset {
    /// With no entry open in its buf.
    pub fn new() -> Self {
        BufJset(LockedBy::new(None, ()))
    }

    /// An entry's buffer, in, as it's opened.
    pub fn put(&self, g: &mut JournalGuard<'_>, data: JsetBuf) {
        let old = g.get_mut_of(&self.0).replace(data);
        assert!(old.is_none(), "a journal buf given an entry's buffer, holding another's");
    }

    /// Out, into its write as it starts.
    pub fn take(&self, g: &mut JournalGuard<'_>) -> JsetBuf {
        g.get_mut_of(&self.0).take().expect("a journal write's buffer, in its buf")
    }

    /// The header, to write, while the body may be another's.
    pub fn header<'g>(&'g self, g: &'g mut JournalGuard<'_>) -> &'g mut Head<Jset> {
        let data = (*g).get_of(&self.0).as_ref().expect("an open journal entry's buffer");
        // SAFETY: j->lock, held by @g for as long as it's borrowed, is the
        // header's: nothing else refers to it
        unsafe { &mut *data.as_ptr() }
    }

    pub fn size(&self, g: &JournalGuard<'_>) -> u32 {
        g.get_of(&self.0).as_ref().map_or(0, JsetBuf::size)
    }

    pub fn to_text(&self, g: &JournalGuard<'_>, out: &mut Printbuf) {
        if let Some(data) = g.get_of(&self.0) {
            prt!(out, "size:\t{}\n", HumanReadable(data.jset().bytes() as u64));
        }
    }

    /// Where its entries are, as many as its header says.
    pub(crate) fn entries_ptr(&self, g: &mut JournalGuard<'_>) -> NonNull<[u8]> {
        let u64s = self.header(g).u64s();
        g.get_of(&self.0).as_ref().expect("an open journal entry's buffer").entries_ptr(u64s)
    }
}

#[bitfield(u16)]
pub struct JournalBufBits {
    separate_flush:             bool,
    need_flush_to_write_buffer: bool,
    write_started:              bool,
    write_allocated:            bool,
    write_done:                 bool,
    empty:                      bool,
    has_overwrites:             bool,
    flush_only:                 bool,
    __pad:                      u8,
}

/* A journal buf's, j->lock's */
pub type BufLocked<T> = LockedBy<T, (), JournalLockAt>;

pub type BufLockGuard<'a> = ExclusiveGuard<'a, Noio<Mutex>>;

/* A journal entry's extent key: a pointer for each device it's written to */
pub type JsetExtent = DstRoomIn<BkeyI, KeyWords<{ BKEY_U64S + REPLICAS_MAX as usize }>>;

#[cstruct_macros::incoherent]
impl JsetExtent {
    pub fn empty() -> Self {
        Self::from_key(BkeyI::new(POS_MIN, Extent::new([] as [&ExtentPtr; 0])))
    }
}

#[derive(Zeroable)]
pub struct WriteAlloc {
    /* The round robin over devices journal writes take: */
    pub stripe: DevStripeState,
    /* The devices the last journal write went to, which the next one prefers: */
    pub wp_prev_devs: DevsMask,
}

/// A journal write's ref on the journal, held to the end of write_done().
pub type JournalWriteRef = RefGuard<Placed<AtomicRef<()>, WritesInFlightAt>>;

/* IOPRIO_PRIO_VALUE(IOPRIO_CLASS_RT, 0) */
const IOPRIO_RT: u16 = 1 << 13;

/*
 * The io refs write_alloc() took, in the order of the dev ptrs it appended to
 * the key: kept, so the alloc → submit (or alloc → no_io) gap doesn't have to
 * re-derive ca via c->devs[idx], which dev_remove may have cleared while our
 * io_ref still pins the dev object.
 */
type Cas = IoRefs<DevWriteRefKind, { REPLICAS_MAX as usize }>;

/// What close settled of an entry, read once as its write starts.
struct Closed {
    need_flush_to_write_buffer: bool,
    has_overwrites:             bool,
    sectors:                    u32,
    u64s_reserved:              u32,
    /* a flush's rewind limit - on the buf too, for what's on disk once it's
     * done: the journal's can advance while it's in flight */
    rewind_limit:               u64,
}

/// What a write decided of its own as it allocated: its devices - the key's
/// pointers, an io ref on each - and whether its flush goes as a preflush of
/// its own. The key and separate_flush are published on the buf.
struct Allocated {
    key:            JsetExtent,
    cas:            Cas,
    separate_flush: bool,
}

/// What a write wrote, to where, and what failed: the task's output, for its
/// done.
pub struct Written {
    /* the buf written, for its done */
    buf:          &'static JournalBuf,
    /* the entry's buffer, the write's from write_start() on */
    data:         JsetBuf,
    devs:         DevsList,
    failed:       ReplicaErrs,
    /* preflushes go to every rw member with unflushed writes */
    flush_failed: PreflushErrs,
    /* no keys, and its last_seq its own: nothing at or before it to replay */
    empty:        bool,
}

impl Written {
    fn new(buf: &'static JournalBuf, data: JsetBuf) -> Self {
        Written {
            buf,
            data,
            devs:         Default::default(),
            failed:       Default::default(),
            flush_failed: Default::default(),
            empty:        false,
        }
    }

    /// What a gather of the write's bios failed on, noted - a preflush's in
    /// flush_failed - and those devices out of what's written.
    fn note_failed(&mut self, errs: impl IntoIterator<Item = (u8, c::blk_status_t)>, preflush: bool) {
        for (dev, status) in errs {
            if preflush {
                self.flush_failed.0.push((dev, status));
            } else {
                self.failed.0.push((dev, status));
            }
            self.devs.retain(|x| *x != dev);
        }
    }
}

#[cstruct_macros::incoherent]
impl JsetBuf {
    fn seq(&self) -> u64 {
        self.head().seq.get()
    }

    fn jset_and_tail(&mut self) -> (&mut [u8], &mut [u8]) {
        let bytes = self.jset().bytes();
        self.bytes_mut().split_at_mut(bytes)
    }

    /// Entries appended to its jset - in the u64s past it - by @f: the u64s
    /// they took, added to the header.
    pub(crate) fn append_entries(&mut self, f: impl FnOnce(&mut JsetEntryWriter<'_>)) -> usize {
        let (_, tail) = self.jset_and_tail();
        let mut ew = JsetEntryWriter::new(cast_plain_slice_mut::<u64>(tail).expect("a journal buf, u64s past its jset"));
        f(&mut ew);
        let u64s = ew.u64s();

        let h = self.head_mut();
        h.set_u64s(h.u64s() + u64s);
        u64s
    }
}

impl JournalBuf {
    pub fn must_not_flush(&self) -> bool {
        self.wait_word().load(Relaxed) == JOURNAL_BUF_NOFLUSH
    }

    /* Decided a flush - false if try_noflush() got there first: */
    fn try_flush(&self) -> bool {
        match self.wait_word().compare_exchange(ptr::null_mut(), JOURNAL_BUF_FLUSH, SeqCst, Relaxed) {
            Ok(_) => true,
            Err(old) => old != JOURNAL_BUF_NOFLUSH,
        }
    }

    /* A noflush made a flush: nothing waits on a noflush's word */
    fn flush_noflushed(&self) -> bool {
        self.wait_word().compare_exchange(JOURNAL_BUF_NOFLUSH, JOURNAL_BUF_FLUSH, SeqCst, Relaxed).is_ok()
    }

    /// The buffer start() moved into its write, out, for its task.
    fn write_take_buf(&self, g: &mut JournalGuard<'_>) -> JsetBuf {
        g.get_mut_through(&self.write, |w| &write_of(w).data).take()
            .expect("a started journal write's buffer, in the write")
    }

    /// Where its entries are, for the write buffer's flush: in the buf, or in
    /// its write once that's started, till its task takes them.
    pub(crate) fn wb_entries(&self, g: &mut JournalGuard<'_>) -> NonNull<[u8]> {
        if !g.get_of(&self.bits).write_started() {
            return self.data.entries_ptr(g);
        }
        let data = g.get_of(&write_of(g.get_of(&self.write)).data).as_ref()
            .expect("a started journal write's buffer, before its task takes it");
        data.entries_ptr(data.head().u64s())
    }
}

fn write_of(w: &Option<MaybeRcuAlloc<JournalWrite>>) -> &JournalWrite {
    w.as_deref().expect("a journal buf's write, made with its buffer")
}

impl Journal {
    fn last_unallocated_seq(&self, g: &JournalGuard<'_>) -> u64 {
        self.in_flight.locked(g).iter_indexed()
            .find(|(_, buf)| !g.get_of(&buf.bits).write_allocated())
            .map_or(0, |(seq, _)| seq)
    }
}

fn advance_devs_to_next_bucket(j: &Journal, devs: &DevsMask, sectors: u32, seq: u64, last_seq: u64) {
    let fs = j.fs();
    let rcu = read_lock();
    let mut g = j.lock.lock();

    for i in devs.iter_ones() {
        let Some(ca) = fs.dev_rcu(i as u32, &rcu) else { continue };
        let ja = &ca.journal;
        let bucket_size: u32 = ca.mi.bucket_size().into();

        if sectors > ja.sectors_free.get() &&
            sectors <= bucket_size &&
            ca.journal_ring(&g).available(journal_space_discarded, last_seq) != 0 {
            /* the new cur bucket's seq must always be something sensible: */
            ca.journal_ring_mut(&mut g).next_bucket(seq);
            ja.sectors_free.set(bucket_size);
        }
    }
}

/*
 * Each new set of journal devices is a new replicas entry, a superblock write:
 * stick with the last write's devices unless another is this much faster.
 */
const JOURNAL_DEV_STICKINESS: u64 = 8;

fn dev_score(a: &WriteAlloc, ca: &Dev) -> u64 {
    let latency = ca.cur_latency[WRITE].load(Relaxed) as u64 + 1;

    if a.wp_prev_devs[usize::from(ca.dev_idx)] {
        latency
    } else {
        latency * JOURNAL_DEV_STICKINESS
    }
}

fn __write_alloc(j: &Journal, a: &mut WriteAlloc, key: &mut JsetExtent, seq: u64, cas: &mut Cas,
                 devs: &DevsMask, sectors: u32, replicas: &mut u32, replicas_want: u32) {
    let fs = j.fs();

    /* the devices its key has a pointer to */
    let mut chosen = DevsMask::default();
    if let Some(k) = BkeySC::from(&**key).arm::<Ptrs>() {
        for ptr in k.ptrs(fs) {
            chosen.set(ptr.dev().into(), true);
        }
    }

    while *replicas < replicas_want {
        /*
         * Journal replicas spread across failure domains, like data:
         * one pick per sort, since each pick changes the occupancy
         * the next should avoid:
         */
        let domains = ChosenDomains::new(fs, &chosen, &read_lock());
        let domain_key = |d: usize| domains.key(fs, d, &read_lock());
        let mut devs_sorted = DevAllocList::new();
        fs.dev_alloc_list_devs(&mut a.stripe, devs, &domains, &mut devs_sorted);

        /* The lowest score in the best failure domain, ties in sort order: */
        let mut ca: Option<DevIoRef<DevWriteRefKind>> = None;
        for &i in devs_sorted.as_slice() {
            if ca.as_ref().is_some_and(|ca| domain_key(i.into()) != domain_key(ca.dev_idx.into())) {
                break;
            }

            let Some(cand) = fs.dev_get_ioref::<DevWriteRefKind>(i.into()) else { continue };
            let ja = &cand.journal;

            /*
             * Check that we can use this device, and aren't
             * already using it:
             */
            if ja.nr() == 0 ||
                chosen[usize::from(cand.dev_idx)] ||
                sectors > ja.sectors_free.get() ||
                ca.as_ref().is_some_and(|ca| dev_score(a, &cand) >= dev_score(a, ca)) {
                continue;
            }

            ca = Some(cand);
        }

        let Some(ca) = ca else { return };
        let ja = &ca.journal;
        let bucket_size: u32 = ca.mi.bucket_size().into();

        a.stripe.increment_unweighted(&ca);

        let bucket = {
            let mut g = j.lock.lock();
            let bucket = ca.journal_ring(&g).bucket(JOURNAL_BUCKET_cur);
            ca.journal_ring_mut(&mut g).set_cur_seq(seq);
            bucket
        };

        let offset = ca.bucket_to_sector(bucket) + u64::from(bucket_size) - u64::from(ja.sectors_free.get());

        /*
         * Checked here, not at submit: flush writes are submitted after
         * their preflushes, so behind later noflush writes - a device's
         * submissions aren't in allocation order, and a ring lap can
         * make two consecutive ones the same sector, legitimately:
         */
        warn_once!(offset == ca.prev_journal_sector.get(), fs, "journal write to {}:{offset} again", ca.dev_idx);
        ca.prev_journal_sector.set(offset);

        let mut k = TransBkey::from_cursor(key.room_mut()).arm::<PtrsMut>().expect("a journal key: an extent");
        let end = k.entries_end();
        k.insert_entry(fs, end, ExtentEntry::ptr(&ExtentPtr::new().with_offset(offset).with_dev(ca.dev_idx)))
            .expect("a journal key's pointers fit in key_pad");
        chosen.set(ca.dev_idx.into(), true);

        ja.sectors_free.set(ja.sectors_free.get() - sectors);
        *replicas += u32::from(ca.mi.durability());
        /* in the order of the key's pointers, as submit takes them */
        cas.push(ca);
    }
}

fn write_alloc(j: &Journal, a: &mut WriteAlloc, key: &mut JsetExtent, data: &JsetBuf, cas: &mut Cas,
               replicas: &mut u32) -> Result<(), BchError>
{
    let fs = j.fs();
    let sectors = data.jset().sectors(fs.block_bits()) as u32;
    let mut target = Target::from(match fs.opts().metadata_target.get() {
        TargetEncoded::NONE => fs.opts().foreground_target.get(),
        t => t,
    });
    let replicas_want = fs.journal_replicas();
    let seq = data.seq();
    /* what this write frees: none, if it's noflush (write_prep()) */
    let last_seq = data.head().last_seq.get();

    'target: loop {
        let devs = fs.target_rw_devs(DataType::journal, target);

        /* The last write's devices, if out of room, move to their next bucket: */
        let mut prev = devs;
        prev &= a.wp_prev_devs;
        advance_devs_to_next_bucket(j, &prev, sectors, seq, last_seq);

        __write_alloc(j, a, key, seq, cas, &devs, sectors, replicas, replicas_want);
        if *replicas >= replicas_want {
            break;
        }

        advance_devs_to_next_bucket(j, &devs, sectors, seq, last_seq);
        __write_alloc(j, a, key, seq, cas, &devs, sectors, replicas, replicas_want);
        if *replicas >= replicas_want {
            break;
        }

        if target != Target::Null {
            /* Retry from all devices: */
            target = Target::Null;
            continue 'target;
        }
        break;
    }

    /* The devices it's allocated, a pointer each: bkey_val_u64s(&w->key.k) */
    let nr_ptrs = key.k.val_u64s();
    assert!(nr_ptrs <= REPLICAS_MAX as usize, "journal write to {nr_ptrs} devices");

    if *replicas != 0 {
        a.wp_prev_devs = DevsMask::default();
        if let Some(k) = BkeySC::from(&**key).arm::<Ptrs>() {
            for ptr in k.ptrs(fs) {
                a.wp_prev_devs.set(ptr.dev().into(), true);
            }
        }
    }

    if *replicas != 0 {
        Ok(())
    } else {
        Err(fs.err(Errcode::insufficient_journal_devices))
    }
}

fn buf_realloc(j: &Journal, data: &mut JsetBuf) {
    let fs = j.fs();

    /* we aren't holding j->lock: */
    let new_size = j.lock.buf_size_want.get();

    if data.size() >= new_size {
        return;
    }

    let btree_write_buffer_size = new_size as usize / 64;

    if fs.btree_write_buffer_resize(btree_write_buffer_size).is_err() {
        return;
    }

    /*
     * Speculative growth, and every failure path here just declines to
     * grow - but we're under j->buf_lock, which the next journal write and
     * the btree write buffer's flush need, so sitting in reclaim for a bigger
     * buffer stalls them. Take the failure immediately instead.
     */
    let new_buf = {
        let _noreclaim = MemallocFlags::noreclaim();
        let _nowarn = MemallocFlags::nowarn();
        JsetBuf::new(new_size)
    };
    let Ok(mut new_buf) = new_buf else {
        return;
    };

    new_buf.bytes_mut()[..data.size() as usize].copy_from_slice(data.bytes());

    *data = new_buf;
}

/*
 * The replicas entries of the seqs last_seq_ondisk is advancing past, with a
 * count each, to put once j->lock is dropped: a fixed number, so they can be
 * gathered under the lock - more than that, and the caller puts these and
 * comes back for the rest.
 */
type ReplicasRefs = ArrayVec<(DevlistEntry, u32), 16>;

fn replicas_refs_put(fs: &Fs, refs: &mut ReplicasRefs) {
    for (r, nr) in refs.iter() {
        fs.replicas_entry_put_many(r, *nr);
    }
    refs.clear();
}

fn update_last_seq_ondisk(j: &Journal, pins: &PinsRead<'_>, g: &mut JournalGuard<'_>, last_seq_ondisk: u64,
                          refs: &mut ReplicasRefs) -> Result<(), BchError> {
    assert!(last_seq_ondisk <= j.pin_range().pin_back.get(),
            "journal last_seq_ondisk {last_seq_ondisk} past pin_back {}", j.pin_range().pin_back.get());

    for seq in j.lock.last_seq_ondisk.get()..last_seq_ondisk {
        let devs = pins.seq_devs(seq);

        if !devs.is_empty() {
            let devs_r = DevlistEntry::new(DataType::journal, devs);

            match refs.iter_mut().find(|(r, _)| *r == devs_r) {
                Some((_, nr)) => *nr += 1,
                None => refs.try_push((devs_r, 1)).map_err(|_| j.fs().err(Errcode::ENOMEM_journal_buf))?,
            }

            pins.seq_set_devs(seq, &DevsList::default());
        }

        let mut bytes = pins.seq_take_bytes(seq) as usize;
        if warn_on!(g.dirty_entry_bytes < bytes) {
            bytes = g.dirty_entry_bytes;
        }

        g.dirty_entry_bytes -= bytes;
    }

    Ok(())
}

/*
 * write_done has two-state semantics that matter for concurrent
 * journal_write_done() callbacks:
 *
 *   write_done == false: bio for this seq has completed, but post-completion
 *	bookkeeping (replicas_refs_put, last_seq_ondisk / flushed_seq_ondisk
 *	advance) has NOT yet finished, OR we haven't entered the callback for
 *	this seq yet.
 *   write_done == true:  ALL post-completion bookkeeping is finished. Safe
 *	for an unrelated thread to treat the seq as fully flushed.
 *
 * The completion loop in journal_write_done() is allowed to drive seqs
 * forward in two cases:
 *
 *   - write_done is set (a prior callback already finished the bookkeeping
 *     and left this seq queued for a later callback to pop), or
 *   - seq == seq_completing (we are the callback for this seq, so we own
 *     its bookkeeping for this iteration of the loop, even though write_done
 *     isn't set yet - it gets set only after the loop finishes).
 *
 * Setting write_done up front would collapse the distinction: a concurrent
 * journal_write_done() callback could observe write_done == true during
 * our lock-drop window for replicas_refs_put, advance flushed_seq_ondisk
 * past our seq, and let going-RO mark the FS clean before our refs are
 * actually put.
 */
fn last_uncompleted_write_seq(j: &Journal, g: &JournalGuard<'_>, seq_completing: u64) -> u64 {
    let in_flight = j.in_flight.locked(g);
    let Some(front) = in_flight.peek_front() else { return 0 };
    let seq = in_flight.front_idx();

    if g.get_of(&front.bits).write_done() || seq == seq_completing { seq } else { 0 }
}

fn write_done(w: &JournalBuf, written: Written) {
    let j = w.journal();
    let fs = j.fs();
    let mut err = Ok(());

    /*
     * kvfree can sleep, so it can't run under j->lock (or any lock here):
     * bufs_to_free is dropped after every lock is.
     */
    let bufs_to_free;

    let data = written.data;
    let seq_wrote = data.seq();

    let no_flush = data.head().no_flush();
    let time = if no_flush {
        TimeStat::journal_noflush_write
    } else {
        TimeStat::journal_flush_write
    };
    fs.time(time).update(j.write_start_time.get());

    /*
     * pin_resize_lock held across the journal pin FIFO updates below; it
     * keeps the pin_list stable while we rebuild temp replicas entries from
     * the compact device list for refcount updates.
     */
    let mut pins = j.pins();
    let write_failed = !written.failed.is_empty();
    let flush_failed = !written.flush_failed.is_empty();

    if unlikely(write_failed || flush_failed) {
        fs.replicas_entry_put_many(&DevlistEntry::new(DataType::journal, pins.seq_devs(seq_wrote)), 1);
        pins.seq_set_devs(seq_wrote, &DevsList::default());
    }

    if pins.seq_devs(seq_wrote).is_empty() && !written.empty {
        err = fs.replicas_entry_get(&DevlistEntry::new(DataType::journal, written.devs.clone()));
        if err.is_ok() {
            pins.seq_set_devs(seq_wrote, &written.devs);
        }
    }

    if unlikely(write_failed || flush_failed || err.is_err()) {
        if written.devs.is_empty() {
            err = Err(fs.err(Errcode::journal_write_err));
        }

        /*
         * Writing degraded because a device was removed is not
         * news: the removal was reported when it happened, and
         * reconcile restores the replicas.
         *
         * After the write_err throw above, not before: with every
         * device removed and nothing written this entry has failed,
         * and that must still be said - we're going emergency
         * read-only on it.
         */
        let mut msg = if err.is_ok() && written.failed.all_dev_removed() && written.flush_failed.all_dev_removed() {
            let mut msg = fs.log().msg();
            msg.set_suppressed(true);
            msg
        } else {
            /* Separate ratelimit_states for hard and soft errors */
            static RATELIMIT: [Ratelimit; 2] = [const { Ratelimit::new() }; 2];
            fs.log().ratelimited(&RATELIMIT[err.is_err() as usize]).msg()
        };

        prt!(&mut *msg, "error writing journal entry {seq_wrote}\n");
        written.failed.to_text(&mut msg, fs);
        if flush_failed {
            prt!(&mut *msg, "preflush errors:\n");
            written.flush_failed.to_text(&mut msg, fs);
        }

        match err {
            Ok(()) => {
                let key = *j.lock.lock().get_of(&w.key);
                if written.devs.len() < BkeySC::from(&*key).arm::<Ptrs>().map_or(0, |k| k.devs(fs).len()) {
                    prt!(&mut *msg, "wrote degraded to ");
                    fs.devs_list_to_text(&mut msg, &written.devs);
                    msg.newline();
                }
            }
            Err(e) => {
                prt!(&mut *msg, "error {}\n", e);
                drop(pins);
                fs.emergency_read_only(&mut msg);
                pins = j.pins();
            }
        }
    }

    let mut g = j.lock.lock();
    assert!(seq_wrote >= j.pin_range().pin_front.get(),
            "journal write of seq {seq_wrote} done, behind pin_front {}", j.pin_range().pin_front.get());
    if err.is_err() && (j.lock.err_seq.get() == 0 || seq_wrote < j.lock.err_seq.get()) {
        g.published().err_seq.set(seq_wrote);
    }

    g.flushes_outstanding -= u32::from(!no_flush);
    g.get_mut_of(&w.bits).set_empty(written.empty);

    let write = g.get_mut_of(&w.write).take().expect("a journal write's own, in its buf");
    let in_flight = j.entries_in_flight().saturating_sub(1);
    Journal::activity_tick(&mut g, in_flight);
    let want = Journal::spares_want(&g, in_flight);
    let keep = data.size() >= j.lock.buf_size_want.get() && g.free.len() < want;
    bufs_to_free = if keep {
        g.free.push((data, write));
        None
    } else {
        Some((data, write))
    };
    let spares_trim = g.free.len() > want;
    let in_flight = g.get_mut_of(&w.in_flight).take();

    let (mut g, done) = complete_writes(j, g, &pins, seq_wrote);

    /*
     * Mark our buffer's bookkeeping done. Two cases:
     *
     *  - complete_writes() popped past us (front advanced beyond seq_wrote):
     *    in_flight.get() returns None, nothing to do - the pop already
     *    obviated the need.
     *  - It stopped before reaching us (some earlier seq is still
     *    in flight): we're still in the FIFO, mark write_done so a later
     *    journal_write_done() callback can drive its loop through our seq.
     *
     * Must come after it: write_done is the "all bookkeeping done"
     * signal. Setting it before opens a race where a concurrent
     * callback observes us as fully done during our lock-drop window for
     * replicas_refs_put.
     */
    if let Some(w) = j.in_flight.locked(&g).get(seq_wrote) {
        g.get_mut_of(&w.bits).set_write_done(true);
    }

    pins.advance_front(j.lock.last_seq_ondisk.get());

    if done.any {
        /*
         * Updating last_seq_ondisk may let bch2_journal_reclaim_work() discard
         * more buckets:
         *
         * Must come before signaling write completion, for
         * journal.stop():
         */
        if j.watermark() != Watermark::stripe {
            j.reclaim_kick();
        }

        j.update_last_seq(&pins, &mut g);
        j.space_available(&mut g);

        fs.time(TimeStat::blocked_journal_max_in_flight).track_event_change(false);

        j.wake_async_wait();
    }

    /*
     * If the pipeline's drained and the open entry has a flush requested
     * (e.g. cascaded onto it from an earlier entry we demoted to noflush),
     * close it now so it gets written as the next flush - we don't close it
     * to write it while there are previous entries still in flight:
     *
     * Barrier needed between incrementing j->in_flight.front and checking
     * for waiters:
     */
    core::sync::atomic::fence(SeqCst);

    let _ = j.cycle_locked(&pins, &mut g, JournalCycleFlags::empty());

    /*
     * We don't typically trigger journal writes from here - the next journal
     * write will be triggered immediately after the previous one is
     * allocated, in bch2_journal_write() - but the journal write error path
     * is special:
     */
    j.do_writes_locked(&mut g);
    drop(g);
    drop(pins);
    drop(bufs_to_free);
    if spares_trim {
        j.spares_trim();
    }

    if done.last_seq_ondisk_moved {
        fs.reset_alloc_cursors();
        fs.do_discards_async();
        fs.accounting_zeroed_kick();
    }

    if done.any {
        fs.replicas_kill_dead(j.lock.flushed_seq_ondisk.get());
    }

    drop(in_flight);
}

struct Completed {
    any:                   bool,
    last_seq_ondisk_moved: bool,
}

/*
 * Every write done in seq order from the front, @seq_wrote's included if the
 * ones before it are: what's on disk advanced past each - and for those not
 * noflush, last_seq_ondisk and flushed_seq_ondisk - its waiters woken and its
 * buf retired. j->lock is dropped to put the replicas refs last_seq_ondisk
 * releases, so the guard is handed back.
 */
fn complete_writes<'a>(j: &'a Journal, mut g: JournalGuard<'a>, pins: &PinsRead<'_>, seq_wrote: u64)
    -> (JournalGuard<'a>, Completed)
{
    let fs = j.fs();
    let mut replicas_refs = ReplicasRefs::new();
    let mut done = Completed { any: false, last_seq_ondisk_moved: false };

    loop {
        let seq = last_uncompleted_write_seq(j, &g, seq_wrote);
        if seq == 0 {
            break;
        }

        let w = j.in_flight.locked(&g).get(seq).expect("an in-flight journal buf");
        let (last_seq, empty, must_not_flush) = (*g.get_of(&w.last_seq), g.get_of(&w.bits).empty(), w.must_not_flush());

        if j.lock.err_seq.get() == 0 && !must_not_flush {
            assert!(!empty || last_seq == seq, "empty journal entry {seq} with last_seq {last_seq}");

            if j.lock.last_seq_ondisk.get() < last_seq {
                let _ = update_last_seq_ondisk(j, pins, &mut g, last_seq + u64::from(empty), &mut replicas_refs);
                /*
                 * update_last_seq_ondisk() can return an error if
                 * appending to replicas_refs failed, but we don't
                 * care - it's preallocated, so it'll always be able
                 * to do some work, and we have to retry anyways,
                 * because we have to drop j->lock to put the
                 * replicas refs before updating j->flushed_seq_ondisk
                 */

                /*
                 * Do this before updating j->last_seq_ondisk,
                 * or journal flushing breaks:
                 */
                if !replicas_refs.is_empty() {
                    drop(g);
                    replicas_refs_put(fs, &mut replicas_refs);
                    g = j.lock.lock();
                    continue;
                }

                assert!(last_seq <= j.lock.last_seq.get(),
                        "journal entry {seq}'s last_seq {last_seq} past last_seq {}", j.lock.last_seq.get());
                g.published().last_seq_ondisk.set(last_seq);
                done.last_seq_ondisk_moved = true;
            }

            /* replicas refs need to be put first */
            let rewind_limit = *g.get_of(&w.rewind_limit);
            let p = g.published();
            p.flushed_seq_ondisk.set(seq);
            p.rewind_seq_ondisk.set(rewind_limit);
        }

        if empty {
            g.last_empty_seq = seq;
        }
        /* in_flight's front, past the buf: its data write_done() already took */
        g.published().seq_ondisk.set(seq);

        if let Some(waiters) = w.take_waiters(JOURNAL_BUF_NOT_IN_FLIGHT) {
            waiters.wake();
        }

        done.any = true;
    }

    (g, done)
}

/// In the last bio's endio, of a flush.
fn wake_flush_waiters(w: &JournalBuf, written: &Written) {
    /*
     * Wake up flush waiters early, if there wasn't an error:
     *
     * Flush writes wait for previous outstanding writes, so there's no
     * ordering concerns here (as journal_write_done normally has to
     * handle). Don't mark it as closed to new flush waiters yet, since
     * we're not taking j->lock and updating the various seq_ondisk fields
     * yet:
     */
    if written.failed.is_empty() &&
        written.flush_failed.is_empty() &&
        buf_waiters(w.wait_word().load(Relaxed)) {
        if let Some(waiters) = w.take_waiters(JOURNAL_BUF_FLUSH) {
            waiters.wake();
        }
    }
}

// The first failures, as many as a write has replicas - what's reported,
// and whether any: not room for every member, in the write task's output
type PreflushErrs = DevErrs<{ REPLICAS_MAX as usize }>;

/// The entry's write: its op, FUA for a flush and PREFLUSH if there's no
/// separate one, traced, and its bytes.
fn write_opf(fs: &Fs, data: &JsetBuf, key: &JsetExtent, separate_flush: bool) -> (u32, u32) {
    let sectors = data.jset().sectors(fs.block_bits()) as u32;
    let flush = !data.head().no_flush();

    fs.event_inc_trace(events::journal_write, |out| {
        prt!(out, "seq {} flush {} sectors {sectors}\n", data.seq(), flush as u32);
        prt!(out, "{}", BkeySC::from(&**key).to_text(fs));
    });

    /*
     * blk-wbt.c throttles all writes except those that have both
     * REQ_SYNC and REQ_IDLE set...
     */
    let mut opf = c::req_op_REQ_OP_WRITE | c::REQ_SYNC | c::REQ_IDLE | c::REQ_META;
    if flush {
        opf |= c::REQ_FUA;
    }
    if flush && !separate_flush {
        opf |= c::REQ_PREFLUSH;
    }
    (opf, sectors << 9)
}

/// An empty REQ_PREFLUSH to every rw member with unflushed writes, or in
/// @devs, which the entry's going to, submitted to @g.
fn write_preflush(w: &JournalBuf, devs: &DevsList, g: &Gather<PreflushErrs, waiter::Async>) {
    let fs = w.journal().fs();

    for ca in fs.rw_members() {
        /*
         * A member with no completed writes since its last
         * flush has nothing for this flush to make durable:
         */
        if !ca.flags.swap(DevFlag::unflushed_writes, false) &&
            !devs.contains(&ca.dev_idx) {
            continue;
        }

        let opf = c::req_op_REQ_OP_WRITE | c::REQ_SYNC | c::REQ_IDLE | c::REQ_META | c::REQ_PREFLUSH;
        let bio = ca.journal.bio_set.alloc::<BchError, _>(0, opf, |b| DevBio::new(b.init()))
            .expect("a journal preflush: its bioset waits for one");
        bio.submit_gathered(ca.into(), 0, g.get_pinned());
    }
}

/// The entries write_prep() adds to every journal entry besides its btree
/// roots - the datetime, and super_entries_add_common()'s: what
/// super_entries_journal_res reserves.
pub(crate) const PREP_ENTRIES_U64S: usize =
    jset_entry_u64s::<JsetEntryDatetime>() + COMMON_U64S;

/// The entry compacted, and whether it's empty. Out of line: the write
/// buffer intake is in no frame write_start()'s allocation and replicas
/// marking run under.
#[inline(never)]
fn write_prep(j: &Journal, w: &JournalBuf, data: &mut JsetBuf, closed: &Closed) -> Result<bool, BchError> {
    let fs = j.fs();
    let mut wb = None;
    let mut btree_roots_have = Btrees::empty();
    let seq = data.seq();

    /*
     * The write's flush or noflush, as do_writes_locked() left its wait word -
     * final by now - into the header: a flush's rewind limit, or a noflush's
     * flag and no last_seq, which empty below is reckoned on.
     */
    if w.must_not_flush() {
        let h = data.head_mut();
        h.set_no_flush(true);
        h.last_seq.set(0);
    } else {
        let mut r = JsetEntryRewindLimit::default();
        r.seq.set(closed.rewind_limit);
        data.append_entries(|ew| ew.push(JsetEntry::new(0, 0, r)).expect("rewind_limit_res's room"));
    }

    let mut empty = data.head().seq.get() == data.head().last_seq.get();

    if closed.need_flush_to_write_buffer {
        wb = Some(write_buffer::Intake::start(fs, seq));

        /*
         * need_flush_to_write_buffer must be cleared under the write buffer's
         * locks, dropped by bch2_journal_keys_to_write_buffer_end(), to avoid
         * racing with write buffer flushing
         */
        j.lock.lock().get_mut_of(&w.bits).set_need_flush_to_write_buffer(false);
    }

    /*
     * Simple compaction, dropping empty jset_entries (from journal
     * reservations that weren't fully used) and merging jset_entries that
     * can be.
     *
     * If we wanted to be really fancy here, we could sort all the keys in
     * the jset and drop keys that were overwritten - probably not worth it:
     */
    // closed: every reservation's entries are in it, whole - not encrypted
    // till write_checksum()
    let jset = unsafe { data.jset_mut().assume_validated_mut() };
    for i in jset.start.iter_mut() {
        /* Empty entry: */
        if i.u64s() == 0 {
            continue;
        }

        let ty = JsetEntryType(i.type_.into());

        /* write buffer keys are retyped to btree keys below: */
        if ty == JsetEntryType::btree_keys ||
            ty == JsetEntryType::write_buffer_keys {
            empty = false;
        }

        /*
         * New btree roots are set by journalling them; when the journal
         * entry gets written we have to propagate them to
         * c->btree_roots
         *
         * But, every journal entry we write has to contain all the
         * btree roots (at least for now); so after we copy btree roots
         * to c->btree_roots we have to get any missing btree roots and
         * add them to this journal entry:
         */
        if ty == JsetEntryType::btree_root {
            fs.journal_entry_to_btree_root(i);
            if let Some(b) = Btrees::try_of(Btree(i.btree_id.into())) {
                btree_roots_have |= b;
            }
        } else if ty == JsetEntryType::write_buffer_keys {
            let intake = wb.as_mut().expect("write buffer keys in a journal entry not flushing to the write buffer");
            if let Err(e) = intake.entry(i) {
                fs_fatal_error!(fs, "flushing journal keys to btree write buffer: {}", e);
                let _ = wb.take().map(write_buffer::Intake::end);
                return Err(e);
            }
        }
    }

    if let Some(wb) = wb {
        if let Err(e) = wb.end() {
            fs_fatal_error!(fs, "error flushing journal keys to btree write buffer: {}", e);
            return Err(e);
        }
    }

    let u64s = data.append_entries(|ew| {
        btree_roots_to_journal_entries(fs, ew, btree_roots_have).expect("root_journal_res's room");

        let mut d = JsetEntryDatetime::default();
        d.seconds.set(UNIX_EPOCH.elapsed().as_secs());
        ew.push(JsetEntry::new(0, 0, d)).expect("super_entries_journal_res's room");

        super_entries_add_common(fs, ew).expect("super_entries_journal_res's room");
    });

    warn_on!(u64s > j.lock.entry_u64s_reserved.get() as usize);

    let sectors = data.jset().sectors(fs.block_bits()) as u32;

    if sectors > closed.sectors {
        fs_fatal_error!(fs, ": journal write overran available space, {} > {} (extra {u64s} reserved {}/{})",
                        data.jset().bytes(), closed.sectors << 9, closed.u64s_reserved,
                        j.lock.entry_u64s_reserved.get());
        return Err(fs.err(Errcode::EINVAL_journal_write_overran_available_space));
    }

    Ok(empty)
}

fn write_checksum(j: &Journal, data: &mut JsetBuf, closed: &Closed) -> Result<(), BchError> {
    let fs = j.fs();
    let csum_type = fs.meta_checksum_type();
    let mut validate_before_checksum = false;

    let h = data.head_mut();

    h.magic.set(fs.jset_magic());
    h.version.set(fs.sb.version.get());

    h.set_big_endian(cfg!(target_endian = "big"));
    h.set_csum_type(csum_type);
    h.set_has_overwrites(closed.has_overwrites);

    if csum_type.is_encryption() {
        validate_before_checksum = true;
    }

    if data.head().version.get() < MetadataVersion::CURRENT {
        validate_before_checksum = true;
    }

    if validate_before_checksum {
        jset_validate(fs, None, data.jset_and_tail().0, 0, ValidateFlags::write)?;
    }

    if let Err(e) = data.jset_mut().encrypt(fs) {
        fs_fatal_error!(fs, "encrypting journal entry: {}", e);
        return Err(e);
    }

    data.head_mut().csum = data.jset().checksum(fs);

    if !validate_before_checksum {
        jset_validate(fs, None, data.jset_and_tail().0, 0, ValidateFlags::write)?;
    }

    let sectors = data.jset().sectors(fs.block_bits());
    let bytes = data.jset().bytes();
    data.bytes_mut()[bytes..sectors << 9].fill(0);
    Ok(())
}

/// The entry's buffer, out of its write for its task, and what close
/// settled of it - under buf_lock, held till write_prep() is done: the write
/// buffer's flush reads the buffer in the write till then.
fn write_take(w: &JournalBuf, seq: u64, _: &BufLockGuard<'_>) -> (Closed, JsetBuf) {
    let mut l = w.journal().lock.lock();
    let bits = l.get_of(&w.bits);
    assert!(bits.write_started(), "journal write of seq {seq} not started");
    assert!(!bits.write_allocated(), "journal write of seq {seq} already allocated");
    assert!(!bits.write_done(), "journal write of seq {seq} already done");

    let closed = Closed {
        need_flush_to_write_buffer: bits.need_flush_to_write_buffer(),
        has_overwrites:             bits.has_overwrites(),
        sectors:                    *l.get_of(&w.sectors),
        u64s_reserved:              *l.get_of(&w.u64s_reserved),
        rewind_limit:               w.journal().lock.rewind_seq.get().min(seq + 1),
    };
    *l.get_mut_of(&w.rewind_limit) = closed.rewind_limit;

    (closed, w.write_take_buf(&mut l))
}

/// The entry compacted - under @b, its buf_lock, from write_take() - its
/// devices allocated - returned - and checksummed, its replicas marked.
fn write_start(w: &JournalBuf, seq: u64, b: BufLockGuard<'_>, closed: &Closed, written: &mut Written)
    -> Result<Allocated, BchError>
{
    let j = w.journal();
    let fs = j.fs();
    let nr_rw_members = fs.allocator.rw_devs[DataType::free].count_ones();

    let data = &mut written.data;
    ebug_assert!(seq == data.seq(), "journal buf for seq {seq} holding {}", data.seq());
    buf_realloc(j, data);
    written.empty = write_prep(j, w, data, closed)?;
    drop(b);

    let ret = j.error();
    if ret.is_err() && j.flags.get(JournalFlag::need_flush_write) {
        ret?;
    }

    let mut key = JsetExtent::empty();
    let mut cas = Cas::default();
    let mut replicas_allocated = 0;
    let ret = loop {
        let ret = write_alloc(j, &mut j.write_alloc.lock(), &mut key, data, &mut cas, &mut replicas_allocated);
        if ret.is_ok() || !j.lock.can_discard.get() {
            break ret;
        }

        j.do_discards();
    };
    ret?;

    write_checksum(j, data, closed)?;

    let separate_flush = nr_rw_members > 1;
    written.devs = BkeySC::from(&*key).arm::<Ptrs>().map(|k| k.devs(fs)).unwrap_or_default();

    {
        let mut g = j.lock.lock();
        assert!(j.last_unallocated_seq(&g) == seq,
                "journal writing seq {seq}, but the first unallocated is {}", j.last_unallocated_seq(&g));

        /*
         * write is allocated, no longer need to account for it in
         * bch2_journal_space_available():
         */
        *g.get_mut_of(&w.sectors) = 0;
        g.get_mut_of(&w.bits).set_write_allocated(true);
        g.entry_bytes_written += data.jset().bytes() as u64;

        g.get_mut_of(&w.bits).set_separate_flush(separate_flush);
        *g.get_mut_of(&w.key) = key;

        /*
         * journal entry has been compacted and allocated, recalculate space
         * available:
         */
        j.space_available(&mut g);
        j.do_writes_locked(&mut g);
    }

    let transition = w.wait_word().load(Relaxed) == JOURNAL_BUF_FLUSH_NO_WAIT;

    // A noflush write's keys are durable once a flush write after it is:
    // that one writes the accounting entries this one's intake added
    if !w.must_not_flush() {
        fs.replicas_write_unwritten(!transition)?;
    }

    if !transition {
        /*
         * Mark journal replicas before we submit the write to guarantee
         * recovery will find the journal entries after a crash.
         *
         * The clean->dirty transition entry (FLUSH_NO_WAIT) is the
         * exception: we defer this until after the write completes, so the
         * fs isn't marked dirty before its journal entry is on disk - and
         * flushers can't wait on that entry, so there's no one to wake
         * early ahead of the deferred superblock write.
         */
        let pins = j.pins();

        if let Err(e) = fs.replicas_entry_get(&DevlistEntry::new(DataType::journal, written.devs.clone())) {
            pins.seq_set_devs(seq, &DevsList::default());
            return Err(e);
        }

        pins.seq_set_devs(seq, &written.devs);
    }

    Ok(Allocated { key, cas, separate_flush })
}

/// write_start()'s error: the filesystem goes emergency read-only, and the
/// write does no IO.
fn write_start_err(w: &JournalBuf, data: &JsetBuf, e: BchError) {
    let j = w.journal();
    let fs = j.fs();
    let mut msg = fs.log().msg();
    msg.set_suppressed(true); /* only print once, when we go ERO */

    prt!(&mut *msg, "Unable to do journal write at seq {} for {} sectors: {}",
         data.seq(), data.jset().sectors(fs.block_bits()), e);
    j.to_text(&mut msg);
    fs.emergency_read_only(&mut msg);
}

/// A journal entry written: it, where to and what failed, for its done.
#[in_place(WriteFut)]
async fn write_task(w: &'static JournalBuf, seq: u64) -> Written {
    let j = w.journal();
    let fs: &'static Fs = j.fs();
    let wq: &'static Queue = &j.wq;

    j.write_start_time.set(Instant::now());

    /*
     * The entry's buffer, ours - but the write buffer reads its body
     * out of the write till write_prep() clears need_flush_to_write_buffer:
     * buf_lock held till then.
     */
    let mut written;
    let a = {
        let b = j.buf_lock.lock();
        let (closed, data) = write_take(w, seq, &b);
        written = Written::new(w, data);
        write_start(w, seq, b, &closed, &mut written)
    };

    /* the task's output, returned from one place: each return is a copy on the stack */
    'io: {
        let a = match a {
            Ok(a) => a,
            Err(e) => {
                write_start_err(w, &written.data, e);
                break 'io;
            }
        };
        if fs.opts().nochanges.get() {
            break 'io;
        }

        let flush = !written.data.jset().no_flush();

        if flush && a.separate_flush {
            stack_pin_init!(let g = Gather::<PreflushErrs, waiter::Async>::new());
            write_preflush(w, &written.devs, &g);
            let errs = g.wait(Resume::queue(wq)).await;
            written.note_failed(errs.0, true);
        }

        let Allocated { key, cas, separate_flush } = a;
        let (opf, bytes) = write_opf(fs, &written.data, &key, separate_flush);
        // the replicas are clones of the buffer's bio, from the journal's own set:
        // they don't wait behind data writes'
        let errs = {
            stack_pin_init!(let done = Gather::new());
            let io = InFlight::with(fs, &done, CloneSet::Journal, DataType::journal, opf, IOPRIO_RT);
            let (_, range) = written.data.split();
            io.submit::<DevWriteRefKind, _>(range.take(bytes), &key, Refs::Given(cas));
            io.wait(Resume::INLINE).await
        };
        written.note_failed(errs.failed(), false);
        if flush {
            wake_flush_waiters(w, &written);
        }
        requeue(wq).await;
    }

    written
}

/// What writes a journal entry, made with its buffer: the task, made for each
/// write where the last one finished.
#[pin_data]
pub struct JournalWrite {
    #[pin]
    task: TaskInPlace<'static, InNoio<WriteFut>>,
    /*
     * The buffer start() moves in, till the task takes it: the write buffer's
     * flush reads it here till then.
     */
    data: BufLocked<Option<JsetBuf>>,
}

impl JournalWrite {
    pub fn new() -> impl PinInit<Self, AllocError> {
        pin_init!(Self {
            task <- TaskInPlace::new(),
            data: LockedBy::new(None, ()),
        }? AllocError)
    }

    /// The task that writes @buf's entry @seq - its write started under
    /// j->lock, @buf holding this write - made where the last write's was, and
    /// started on the journal's workqueue: or on @caller's queue, a flush
    /// waiter's, which runs it to its done function.
    fn start(self: Pin<&mut Self>, buf: &'static JournalBuf, seq: u64, data: JsetBuf, caller: Option<RunqLease>) {
        let j = buf.journal();
        let w = self.project();
        assert!(w.data.get_mut().replace(data).is_none(), "a journal write started, holding the last one's buffer");

        let at = caller.map_or(Spawn::Queue(&j.wq), Spawn::Leased);
        w.task.start::<WriteTaskDone>(at, j.fs().tasks(), move || noio(write_task(buf, seq)))
            .expect("a task on a workqueue: only a thread's fails");
    }

    pub fn to_text(&self, out: &mut Printbuf) {
        match self.task.get() {
            Some(task) => task.task().to_text(out),
            None       => prt!(out, "never started\n"),
        }
    }
}

/// The write's done, where its task finished: on the journal's workqueue.
struct WriteTaskDone;

impl TaskDone<'static, InNoio<WriteFut>> for WriteTaskDone {
    unsafe fn done(_: NonNull<Task<'static, InNoio<WriteFut>>>, written: Written) {
        write_done(written.buf, written);
    }
}

fn waitlist_splice(from: &JournalBuf, to: &JournalBuf) -> bool {
    let Some(waiters) = from.take_waiters(JOURNAL_BUF_NOFLUSH) else { return true };

    match to.add_waiters(waiters) {
        Ok(()) => true,
        Err(waiters) => {
            from.put_back_waiters(waiters, JOURNAL_BUF_NOFLUSH);
            false
        }
    }
}

fn flush_would_free_space(j: &Journal, g: &JournalGuard<'_>, new_last_seq: u64) -> bool {
    let fs = j.fs();
    let rcu = read_lock();

    fs.rw_devs_for_rcu(DataType::journal, &rcu)
        .any(|ca| ca.journal_ring(g).would_free(new_last_seq))
}

impl Journal {
    fn __should_flush(&self, g: &JournalGuard<'_>, w: &JournalBuf, seq: u64) -> bool {
        /*
         * If the journal is in an error state - we did an emergency shutdown -
         * we prefer to continue doing journal writes. We just mark them as
         * noflush so they'll never be used, but they'll still be visible by the
         * list_journal tool - this helps in debugging.
         *
         * There's a caveat: the first journal write after marking the
         * superblock dirty must always be a flush write, because on startup
         * from a clean shutdown we didn't necessarily read the journal and the
         * new journal write might overwrite whatever was in the journal
         * previously - we can't leave the journal without any flush writes in
         * it.
         *
         * So if we're in an error state, and we're still starting up, we don't
         * write anything at all.
         */
        if self.error().is_err() {
            return false;
        }

        /* first write after filesystem was clean? */
        if self.flags.get(JournalFlag::need_flush_write) {
            return true;
        }

        /* did we promise the allocator this write wouldn't be a commit? */
        if w.must_not_flush() {
            return false;
        }

        /* opened into room only a flush may write - never demoted: */
        if g.get_of(&w.bits).flush_only() {
            return true;
        }

        /* does journal reclaim need a flush? */
        let last_seq = *g.get_of(&w.last_seq);
        if !self.flags.get(JournalFlag::may_skip_flush) &&
            last_seq != self.lock.last_seq_ondisk.get() &&
            flush_would_free_space(self, g, last_seq) {
            return true;
        }

        let must_flush = w.must_flush();

        /*
         * With a flush outstanding, demote rather than queue a second flush
         * behind it: the waiters move to the next entry, whose flush - once the
         * outstanding one is done - takes this entry to disk with it. If there
         * isn't a next entry, we can't demote. Only entries with real flush
         * waiters can be demoted; a FLUSH_NO_WAIT transition entry has none
         * (flushers skip it) and must stay a flush write - and splicing it
         * would clobber the sentinel:
         */
        if buf_waiters(w.wait_word().load(Relaxed)) && g.flushes_outstanding != 0 {
            let next = if seq < self.fs().journal_cur_seq() { self.in_flight.locked(g).get(seq + 1) } else { None };

            if next.is_some_and(|next| waitlist_splice(w, next)) {
                /*
                 * Demoting to noflush: a later write will be the flush,
                 * and its preflush will sweep this entry's data to disk.
                 * Carry any flush request and its waiters forward to the
                 * next entry, which will ride that flush (cascading again
                 * if it too gets demoted, until it lands on the entry
                 * that becomes the flush). When that flush completes,
                 * flushed_seq_ondisk advances past all of them, so waking
                 * these waiters there is correct - no re-check needed.
                 *
                 * should_flush() never demotes the last in-flight entry
                 * while it has a flush request, so next != NULL here
                 * except on the emergency-read-only path - and there the
                 * waiters get an error from bch2_journal_error() anyway,
                 * so leaving them on this entry to wake at completion is
                 * fine.
                 */
                return false;
            }
        }

        if must_flush {
            return true;
        }

        g.last_flush_write.elapsed() >= Duration::from_millis(self.fs().opts().journal_flush_delay.get().into())
    }

    fn should_flush(&self, g: &JournalGuard<'_>, w: &JournalBuf, seq: u64) -> bool {
        self.__should_flush(g, w, seq) || !w.try_noflush()
    }

    pub fn do_writes_locked(&self, g: &mut JournalGuard<'_>) {
        let fs = self.fs();
        /* ourself, 'static: the write's task has its buf */
        let j = self.in_flight.journal();
        let seq = self.last_unallocated_seq(g);
        let Some(w) = (seq != 0).then(|| j.in_flight.locked(g).get(seq)).flatten() else { return };

        let flush = {
            if g.get_of(&w.bits).write_started() ||
                self.state_seq_count(self.reservations(), seq) != 0 {
                return;
            }

            let flush = self.should_flush(g, w, seq);

            if flush {
                /*
                 * A flush waits for the writes before it to complete - so for an
                 * outstanding flush to drain, too - and is decided only then, as
                 * it's started: the wait word is the decision, made once, and
                 * until it's made the write may yet become a noflush.
                 */
                if self.lock.seq_ondisk.get() + 1 != seq {
                    return;
                }

                /*
                 * Lost to bch2_journal_noflush_seq(): a noflush, unless it's the
                 * first write since the filesystem was clean, which must be a
                 * flush whatever was promised - as __should_flush() asks first.
                 * The word's made a flush then too: it's what completion and
                 * noflush_seq() go by, and write_prep() writes the header from.
                 */
                w.try_flush() || (self.flags.get(JournalFlag::need_flush_write) && w.flush_noflushed())
            } else {
                false
            }
        };

        if flush {
            g.last_flush_write = Instant::now();
            g.nr_flush_writes += 1;

            self.flags.set(JournalFlag::need_flush_write, false);
            g.flushes_outstanding += 1;

            /*
             * (Re-)arm the auto-commit timer: if nothing else
             * commits first, close + write the open entry in at most
             * journal_flush_delay.
             */
            if seq != fs.journal_cur_seq() {
                let delay = Duration::from_millis(fs.opts().journal_flush_delay.get().into());
                self.write_work.modify(Own, Deadline::after(delay, Slack::Quarter));
            } else {
                self.write_work.cancel();
            }

            if fs.opts().journal_rewind_discard_buffer_percent.get() == 0 {
                g.published().rewind_seq.set(seq + 1);
            }
        } else {
            g.nr_noflush_writes += 1;
            *g.get_mut_of(&w.last_seq) = 0;
        }

        g.seq_write_started = seq;

        g.get_mut_of(&w.bits).set_write_started(true);
        *g.get_mut_of(&w.in_flight) =
            Some(self.writes_in_flight.tryget().expect("a journal write after the filesystem's exit"));

        let data = w.data.take(g);
        let caller = g.get_mut_of(&w.caller).take();
        let write = g.get_mut_of(&w.write).as_mut().expect("a journal buf's write, made with its buffer");
        write.as_pin_mut().start(w, seq, data, caller);
    }

    /// @lease, for @seq's write to run in, if it's yet to start and none's
    /// lent: else given back.
    pub(crate) fn lend_caller(&self, g: &mut JournalGuard<'_>, seq: u64, lease: RunqLease) {
        let j = self.in_flight.journal();
        if seq > g.seq_write_started &&
           let Some(w) = j.in_flight.locked(g).get(seq) &&
           g.get_of(&w.caller).is_none() {
            *g.get_mut_of(&w.caller) = Some(lease);
        }
    }

    /// Every lease lent to a write that's yet to start, given back: halted,
    /// none will.
    pub(crate) fn callers_return(&self, g: &mut JournalGuard<'_>) {
        let j = self.in_flight.journal();
        for seq in g.seq_write_started + 1..=self.fs().journal_cur_seq() {
            if let Some(w) = j.in_flight.locked(g).get(seq) {
                drop(g.get_mut_of(&w.caller).take());
            }
        }
    }

    pub fn do_writes(&self) {
        self.do_writes_locked(&mut self.lock.lock());
    }
}
