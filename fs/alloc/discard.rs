// SPDX-License-Identifier: GPL-2.0

//! Discards and invalidates.
//!
//! A bucket emptied goes need_discard, keyed by the journal seq that emptied
//! it. It's free again only once its old contents can't be read back: that
//! journal entry flushed, and the journal's rewind point past it. The discard
//! worker walks need_discard, oldest first, up to what the journal allows,
//! and for each bucket issues a discard - committing it free when the discard
//! completes - or, on a device that doesn't take them, commits it free at
//! once: Worker::mark_free_key(), the one writer of a free bucket.
//!
//! A device that isn't rw keeps its buckets in need_discard till it is, at
//! the front of every pass: they're skipped by the rw device mask, before
//! their alloc keys are looked up, which on a big read-only device took a pass
//! over an hour.
//!
//! A worker's discards are its own: each pass of the discard worker, and each
//! run of a device's fast discard work, has a Gather - Discards - its bios put
//! into as they complete, each its Discard: the bucket, and its device's
//! write io ref. The worker reaps them as it goes, marking their buckets
//! free, and waits out the rest at the end. The io ref is held until the
//! bucket's marked free, so device removal can't delete the alloc range under
//! an update still to commit.
//!
//! Shared between the workers: each device's count of discards in flight, at
//! most DEV_IN_FLIGHT_MAX - one more for the fast path - so they don't
//! saturate it, a worker refused sleeping on the count till one completes;
//! and c->discards' in_flight, the buckets with a discard issued and not yet
//! marked free, so no bucket has two: the second could land after the first
//! had it marked free, and the bucket was written again.
//!
//! Fast discards: a bucket whose emptying needed no journal flush - the alloc
//! trigger's call - skips the wait in need_discard, queued on its device's
//! discard_fast for the device's fast discard work.
//!
//! Free space short, the worker releases buckets for discard by advancing the
//! journal's rewind seq, flushing the journal, and flushing the write buffer,
//! where need_discard updates from the alloc trigger may be:
//! calculate_discard_sectors_to_release(). Short is the filesystem's, summed,
//! or a waiter's (discards_await()) - not a device's alone, which may be
//! short by how it's used, with nothing wanting room there.
//!
//! Invalidates: a device short of free buckets turns over cached ones, its
//! read lru oldest first, dropping its pointers from what each bucket's
//! backpointers point to. One task for the filesystem does them, a device at
//! a time: kicked when a device is under its start mark, it invalidates to
//! the stop mark, a 64th of the device past it, so a device at the margin
//! isn't turned over a bucket per kick. Each device's walk resumes where its
//! last one stopped, so it isn't walked again past entries just invalidated,
//! their deletions still in the write buffer. It's stopped going read-only;
//! a pass holds a write ref and the device's write io ref.
//!
//! Buckets are invalidated in batches: their backpointers, scanned together,
//! in the order of what they point to, so each leaf is read once a batch,
//! not once a pointer. A bucket frees as its batch ends, so a batch is no
//! more buckets than the device has free for allocations, at least one: with
//! none, allocation is waiting on each bucket.
//!
//! The work items are ReffedWorks: the worker holds a write ref, a device's
//! fast discard work the device's write io ref and a write ref - so going
//! read-only, and a device going offline, wait for them.
//!
//! They freeze in place, on write_ref_wq - but a discard worker doesn't
//! freeze with discards in flight: when the system's freezing it stops
//! issuing them, waits out those in flight, marks their buckets free, and
//! queues itself again, to carry on after the thaw.

use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::alloc::background::alloc_to_v4;
use crate::alloc::backpointers::{backpointer_get_key, BackpointerPos, BpExtents, BpScanIter, Extent};
use crate::alloc::buckets::{bucket_to_u64, u64_to_bucket};
use crate::alloc::capacity::DiskReservation;
use crate::alloc::check_backpointers::check_one_bucket_backpointer_mismatch;
use crate::alloc::format::AllocV4;
use crate::alloc::lru::LruPos;
use crate::alloc::lru_format::LRU_TIME_MAX;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeySC, POS_MIN};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts, LoopFlow,
    TransAttempt, TransBkey, UpdateTriggerFlags, Watermark};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::WbMaybeFlush;
use crate::c;
use crate::data_structures::enum_array::{ArrayEnum, EnumArray};
use crate::data_structures::sort::heapsort_by;
use crate::util::errno::Errno;
use crate::data::ptrs::Ptrs;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{Backpointer, Bpos, Btree, DataType, ErrorKeyReason, MemberState};
use crate::fs::{Dev, Fs, FsFlag};
use crate::init::{damage, error::id};
use crate::locking::{Locked, MemallocFlags, Mutex, SeqLock};
use crate::os::bio::{Bio, BioSet, BioSubmit, BlkStatus, Gathered, HoldsDev};
use crate::os::blkdev;
use crate::os::kernel::{unlikely, READ};
use crate::os::kthread::{self, Daemon};
use crate::os::sched;
use crate::os::workqueue::{FreezeInPlace, ReffedWork};
use crate::sb::members::{DevIoRef, DevWriteRefKind};
use crate::sb::members_format::MEMBERS_MAX;
use crate::util::alloc::Vec;
use crate::util::atomic::try_update;
use crate::util::gather::{Gather, GatherRef, Scope};
use crate::util::place::Contained;
use crate::util::rcu::read_lock;
use crate::util::rcu_pending::RcuRealloc;
use crate::util::sleep::Sleep;
use crate::util::backref::BackRef;
use crate::util::refcount::RefGuard;
use crate::util::task::{waiter, Resume, Spawn, WaitSync};
use crate::util::time_stats::TimeStat;
use crate::util::{HumanReadable, Printbuf, ToText};
use crate::{fsck_err, has_bio, message, new_lock, prt};
use cstruct_macros::{placed, Init, MaybeZeroable, TypeInfo};
use pin_init::{pin_data, pin_init, stack_pin_init};

/// The discard worker's: its work, its bios, the discards in flight - see
/// alloc/discard.rs.
#[placed(Fs.discards)]
#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsDiscards {
    #[pin]
    pub(crate) work: ReffedWork<do_discards_work, FreezeInPlace<crate::field!(super.writes)>>,
    #[pin]
    #[init(BioSet::new(4))]
    pub(crate) bioset: BioSet<DiscardBio>,

    /// Buckets with a discard issued, by any worker, not yet marked free.
    #[pin]
    #[init(new_lock!(Vec::new()))]
    pub(crate) in_flight: Locked<Mutex, Vec<u64>>,

    /// The worker's progress, for sysfs and the allocator's stuck report.
    #[pin]
    #[init(SeqLock::new(DiscardState::default()))]
    pub(crate) s: SeqLock<DiscardState>,

    /// The invalidate task's, every device's, since mount.
    #[pin]
    #[init(SeqLock::new(EnumArray::default()))]
    pub(crate) invalidates: SeqLock<EnumArray<InvalidateCount, u64>>,

    /// Something's waiting on buckets waiting on discard: discards_await()'s,
    /// taken by the worker's next run.
    pub(crate) awaited: AtomicBool,
}


/// Discards in flight at once on a device.
const DEV_IN_FLIGHT_MAX: u8 = 4;

/// What became of the buckets a discard worker looked at: each bucket
/// counted once, by why it was passed over or what was done.
#[derive(Clone, Copy, ToText, ArrayEnum)]
#[allow(non_camel_case_types)]
enum DiscardCount {
    seen,
    not_rw,
    eexist,
    eagain,
    open,
    need_journal_commit,
    need_rewind_advance,
    bad_data_type,
    discarded,
    committed,
}

/// The invalidate task's wakeups, its passes over a device's lru and their
/// CPU time - none in userspace, current_cputime() - what became of the lru
/// entries it looked at, each counted once, and of the backpointers of the
/// buckets it invalidated.
#[derive(Clone, Copy, ToText, ArrayEnum)]
#[allow(non_camel_case_types)]
pub enum InvalidateCount {
    wakeups,
    passes,
    cpu_ns,
    no_bucket,
    open,
    lru_race,
    empty,
    invalidated,
    bp_no_extent,
    bp_dropped,
}

/// The buckets a discard worker looked at, in sectors, and what it last
/// released.
#[derive(Clone, Copy, Default)]
pub struct DiscardState {
    n: EnumArray<DiscardCount, u64>,
    r: DiscardRelease,
}

/// What the worker releases for discard when free space is short, in
/// sectors: calculate_discard_sectors_to_release()'s.
#[derive(Clone, Copy, Default)]
pub(crate) struct DiscardRelease {
    buffer:         u64,
    pending_total:  u64,
    free:           u64,
    reserve:        u64,
    buffer_clamped: u64,
    release:        i64,
    new_rewind_seq: u64,
    awaited:        bool,
    flush_journal:  bool,
    flush_wb:       bool,
}

/// A discard issued, until its bucket's marked free: its claim on the bucket
/// in c->discards.in_flight, released when it's dropped, and its device's
/// write io ref.
pub struct Discard {
    ca:         DevIoRef<DevWriteRefKind>,
    dev_bucket: u64,
}

/// A worker's discards: those in flight, and those done, to reap.
type Discards<'a> = Scope<'a, Vec<Discard>, waiter::Sync>;

enum NotAdded {
    /// One is in flight for the bucket already.
    Exists,
    /// The device has as many in flight as it may - or there was no memory.
    Full(BchError),
}

/// A run of discards - a pass of the discard worker, or a run of a device's
/// fast discard work: its Discards, room for those it reaps, and its counts.
struct Worker<'a> {
    g:        Discards<'a>,
    done:     Vec<Discard>,
    s:        &'a SeqLock<DiscardState>,
    fastpath: bool,
}

/// A discard bio: its Discard, and a ref on its worker's Discards to put it
/// with - Options, for the endio to take.
#[pin_data]
#[repr(C)]
#[derive(cstruct_macros::RcuHead)]
pub struct DiscardBio {
    discard: Option<Discard>,
    #[pin]
    #[rcu_head]
    bio:     Bio,
}
has_bio!(DiscardBio, bio);

// as reusable as its bio: nothing else of it is read under RCU
unsafe impl RcuRealloc for DiscardBio {
    type Claim<'a> = () where Self: 'a;

    fn try_claim(&self) -> Option<()> {
        Some(())
    }
}

impl HoldsDev for DiscardBio {
    type Dev = Discard;

    fn hold(self: Pin<&mut Self>, d: Discard) {
        *self.project().discard = Some(d);
    }

    fn release(self: Pin<&mut Self>) -> Option<Discard> {
        self.project().discard.take()
    }

    fn bdev(&self) -> &blkdev::BlockDevice {
        self.discard.as_ref().expect("a discard bio's discard, before it's submitted").ca.bdev()
    }
}

/// Sectors, as bytes - the release calculation's figures are all sectors.
fn prt_sectors(out: &mut Printbuf, label: &str, sectors: i64) {
    prt!(out, "{label}:\t{}\n", HumanReadable(sectors << 9));
}

impl Fs {
    pub fn discards_to_text(&self, out: &mut Printbuf) {
        let d = &self.discards;
        let s = d.s.read();
        out.tabstop_push(32);
        s.n.to_text(out);

        prt!(out, "Discard release:\n");
        {
            let mut out = out.indent(2);
            prt_sectors(&mut out, "buffer", s.r.buffer as i64);
            prt_sectors(&mut out, "pending_total", s.r.pending_total as i64);
            prt_sectors(&mut out, "free", s.r.free as i64);
            prt_sectors(&mut out, "reserve", s.r.reserve as i64);
            prt_sectors(&mut out, "buffer_clamped", s.r.buffer_clamped as i64);
            prt_sectors(&mut out, "release", s.r.release);
            prt!(out, "awaited:\t{}\n", u8::from(s.r.awaited));
            prt!(out, "flush_journal:\t{}\n", u8::from(s.r.flush_journal));
            prt!(out, "flush_wb:\t{}\n", u8::from(s.r.flush_wb));
        }

        let j = &self.journal;
        prt!(out, "journal seq:\t{}\n", self.journal_cur_seq());
        prt!(out, "journal flushed seq:\t{} -> {}\n",
             j.flushing_seq.load(core::sync::atomic::Ordering::Relaxed), j.lock.flushed_seq_ondisk.get());
        prt!(out, "journal rewind seq:\t{} -> {}\n", j.lock.rewind_seq.get(), j.lock.rewind_seq_ondisk.get());

        prt!(out, "In flight:\n");
        let mut out = out.indent(2);
        // a mutex: taken before RCU, never under it
        let in_flight = d.in_flight.lock();
        let rcu = read_lock();
        for &b in in_flight.iter() {
            let b = u64_to_bucket(b);
            match self.dev_rcu(b.inode as u32, &rcu) {
                Some(ca) => prt!(out, "{}:{}\n", ca.name(), { b.offset }),
                None     => prt!(out, "?:{}\n", { b.offset }),
            }
        }
    }
}

impl Dev {
    pub fn fast_discards_to_text(&self, out: &mut Printbuf) {
        prt!(out, "{}\n", self.discard_fast.lock().len());
    }
}

fn dev_bucket_size(fs: &Fs, dev: u64) -> u64 {
    let rcu = read_lock();
    fs.dev_rcu(dev as u32, &rcu).map_or(0, |ca| ca.mi.bucket_size().into())
}

/// Whether @bucket is one the allocator mustn't use - a device that isn't
/// there, as one.
fn dev_bucket_nouse(fs: &Fs, bucket: Bpos) -> bool {
    let rcu = read_lock();
    fs.dev_rcu(bucket.inode as u32, &rcu).is_none_or(|ca| ca.bucket_nouse(bucket.offset))
}

/*
 * This is needed because discard is both a filesystem option and a device
 * option, and mount options are supposed to apply to that mount and not be
 * persisted, i.e. if it's set as a mount option we can't propagate it to the
 * device.
 */
/// Discards on, for @ca: the mount option, if it was given, or the device's
/// own.
pub(crate) fn discard_opt_enabled(fs: &Fs, ca: &Dev) -> bool {
    if fs.flags.get(FsFlag::discard_mount_opt_set) {
        fs.opts.discard.get()
    } else {
        ca.mi.discard()
    }
}

impl FsDiscards {
    /// Whether a discard of @bucket could be issued, with none in flight for
    /// it and room on its device.
    fn check(&self, bucket: Bpos, fastpath: bool) -> Result<(), NotAdded> {
        if self.in_flight.lock().contains(&bucket_to_u64(bucket)) {
            return Err(NotAdded::Exists);
        }
        let fs = self.container();
        let rcu = read_lock();
        match fs.dev_rcu(bucket.inode as u32, &rcu) {
            Some(ca) if !ca.discard_slot_free(fastpath) =>
                Err(NotAdded::Full(fs.err(Errcode::max_discards_in_flight))),
            _ => Ok(()),
        }
    }
}

/// One more for the fast path, so the discard worker can't keep it from its
/// own.
fn dev_in_flight_max(fastpath: bool) -> u8 {
    DEV_IN_FLIGHT_MAX + u8::from(fastpath)
}

impl Dev {
    fn discard_slot_free(&self, fastpath: bool) -> bool {
        self.discards_in_flight.load(Ordering::Relaxed) < dev_in_flight_max(fastpath)
    }

    /// A discard in flight, if there's room.
    fn discard_slot_get(&self, fastpath: bool) -> bool {
        let max = dev_in_flight_max(fastpath);
        try_update(&self.discards_in_flight, Ordering::Relaxed, Ordering::Relaxed, |n| (n < max).then_some(n + 1))
            .is_ok()
    }

    /// One done: from its endio.
    fn discard_slot_put(&self) {
        let n = self.discards_in_flight.fetch_sub(1, Ordering::Release);
        assert!(n != 0, "discards in flight on {} gone below zero", self.name().to_str().unwrap_or("?"));
        self.discard_slot_freed.wake();
    }

    /// Sleep until there's room for a discard - the transaction's locks
    /// dropped: what's waited for is IO.
    fn discard_slot_wait(&self, trans: &BtreeTrans<'_>, fastpath: bool) {
        loop {
            let seen = self.discard_slot_freed.snapshot();
            if self.discards_in_flight.load(Ordering::Acquire) < dev_in_flight_max(fastpath) {
                return;
            }
            trans.unlock_long();
            let Ok(()) = self.discard_slot_freed.wait(seen, Sleep::IDLE);
        }
    }
}

impl Discard {
    /// @bucket claimed for a discard by @ca, and a slot on it - unless one's
    /// in flight for it, or @ca has as many as it may.
    fn claim(ca: DevIoRef<DevWriteRefKind>, bucket: Bpos, fastpath: bool) -> Result<Self, NotAdded> {
        let fs = ca.fs();
        let dev_bucket = bucket_to_u64(bucket);
        let mut claimed = fs.discards.in_flight.lock();

        if claimed.contains(&dev_bucket) {
            return Err(NotAdded::Exists);
        }
        if !ca.discard_slot_get(fastpath) {
            return Err(NotAdded::Full(fs.err(Errcode::max_discards_in_flight)));
        }
        if claimed.push(dev_bucket).is_err() {
            ca.discard_slot_put();
            return Err(NotAdded::Full(fs.err(Errcode::ENOMEM_discard_claim)));
        }
        drop(claimed);
        Ok(Discard { ca, dev_bucket })
    }
}

impl Drop for Discard {
    fn drop(&mut self) {
        self.ca.fs().discards.in_flight.lock().retain(|&mut b| b != self.dev_bucket);
    }
}

impl Gathered<Vec<Discard>> for DiscardBio {
    fn done(self: Pin<&mut Self>, _: Result<(), BlkStatus>) -> Discard {
        let d = self.project().discard.take().expect("a discard bio, with its discard");
        // while its io ref is ours: once put, it may be reaped
        d.ca.discard_slot_put();
        d
    }
}

impl Discard {
    /// Issue it, to be put to its worker's Discards by @done.
    fn submit(self, fs: &Fs, done: GatherRef<'_, Vec<Discard>, waiter::Sync>) {
        let ca = &self.ca;
        let bucket = u64_to_bucket(self.dev_bucket).offset;
        let sector = ca.bucket_to_sector(bucket);
        let reset = ca.zone_is_seq(bucket);
        let op = if reset { c::req_op_REQ_OP_ZONE_RESET } else { c::req_op_REQ_OP_DISCARD };
        // noio: what this waits on mustn't be our own IO
        let _noio = MemallocFlags::noio();
        let mut bio = fs.discards.bioset
            .alloc::<BchError, _>(0, op, |b| pin_init!(DiscardBio {
                discard: None,
                bio      <- b.init::<BchError, _>(),
            }? BchError))
            .expect("a discard bio: the mempool waits rather than fail");

        if !reset {
            bio.bio_mut().set_size(u32::from(ca.mi.bucket_size()) << 9);
        }
        bio.submit_gathered(self, sector, done);
    }
}

impl<'a> Worker<'a> {
    fn new(g: Discards<'a>, s: &'a SeqLock<DiscardState>, fastpath: bool) -> Self {
        Worker { g, done: Vec::new(), s, fastpath }
    }

    fn count(&self, c: DiscardCount, bucket_size: u64) {
        self.s.write(|s| s.n[c] += bucket_size);
    }

    /// Counted, by why: one in flight for it, or none to be had.
    fn refused(&self, n: NotAdded, bucket_size: u64) -> Result<(), BchError> {
        match n {
            NotAdded::Exists => {
                self.count(DiscardCount::eexist, bucket_size);
                Ok(())
            }
            NotAdded::Full(e) => {
                self.count(DiscardCount::eagain, bucket_size);
                Err(e)
            }
        }
    }

    /// Discard @bucket - or, on a device that doesn't discard, mark it free -
    /// unless something says not yet, which is counted.
    fn one_bucket(&self, t: &TransAttempt<'_>, bucket: Bpos, bucket_size: u64) -> Result<(), BchError> {
        let fs = t.fs();

        if unlikely(dev_bucket_nouse(fs, bucket)) {
            return Ok(());
        }
        if !fs.allocator.rw_devs[DataType::free][bucket.inode as usize] {
            self.count(DiscardCount::not_rw, bucket_size);
            return Ok(());
        }
        if let Err(n) = fs.discards.check(bucket, self.fastpath) {
            return self.refused(n, bucket_size);
        }

        let mut iter = BtreeIter::new(t, Btree::alloc, bucket, BtreeIterFlags::CACHED);
        let k = iter.peek_slot(t)?.expect("a slot always has a key");
        let a = t.alloc_to_v4_mut(k)?;
        let (seq_empty, data_type) = (a.v().journal_seq_empty, a.v().data_type());
        let (flushed, rewind_ondisk) = (fs.journal.lock.flushed_seq_ondisk.get(), fs.journal.lock.rewind_seq_ondisk.get());

        // Why not yet, if not: the count it goes in
        let skip = if self.fastpath && seq_empty != 0 {
            // Queued to the fast path, but emptied again since by a transaction
            // whose journal entry needs a flush
            Some(DiscardCount::need_journal_commit)
        } else if seq_empty > flushed {
            Some(DiscardCount::need_journal_commit)
        } else if seq_empty >= rewind_ondisk {
            Some(DiscardCount::need_rewind_advance)
        } else if data_type != DataType::need_discard {
            // an expected race: the write buffer
            Some(DiscardCount::bad_data_type)
        } else if fs.bucket_is_open_safe(bucket.inode as u32, bucket.offset) {
            // checked having looked at the alloc key, and locked it
            Some(DiscardCount::open)
        } else {
            None
        };
        if let Some(c) = skip {
            self.count(c, bucket_size);
            return Ok(());
        }

        let Some(ca) = fs.dev_get_ioref::<DevWriteRefKind>(bucket.inode as u32) else {
            self.count(DiscardCount::not_rw, bucket_size);
            return Ok(());
        };

        let seq = ca.zone_is_seq(bucket.offset);
        if fs.opts.nochanges.get() || seq && !cfg!(kernel) ||
           !seq && (!discard_opt_enabled(fs, &ca) || blkdev::max_discard_sectors(ca.bdev()) == 0) {
            return self.mark_free_key(t, &iter, a);
        }

        let issued = match self.g.try_get() {
            Ok(r) => Discard::claim(ca, bucket, self.fastpath).map(|d| (r, d)),
            Err(_) => Err(NotAdded::Full(fs.err(Errcode::ENOMEM_discard_scope))),
        };
        match issued {
            Ok((r, d)) => {
                t.unlock();
                d.submit(fs, r);
                self.count(DiscardCount::discarded, bucket_size);
                Ok(())
            }
            Err(n) => self.refused(n, bucket_size),
        }
    }

    /// @a, its bucket discarded or on a device that doesn't discard, committed
    /// free - the one path a bucket takes to free from need_discard.
    fn mark_free_key<'b, 't>(&self, t: &'b TransAttempt<'t>, iter: &BtreeIter<'b>, mut a: TransBkey<'b, 't, AllocV4>)
        -> Result<(), BchError>
    {
        let fs = t.fs();

        if a.v().data_type() != DataType::need_discard {
            let mut msg = fs.log().msg();
            prt!(msg, "Discarded bucket that is no longer BCH_DATA_need_discard!\n{}", a.as_sc().to_text(fs));
            fs.emergency_read_only(&mut msg);
            return fs.throw(Errcode::emergency_ro);
        }

        let orig = BkeyBuf::from_key(a.as_sc());

        let v = a.v_mut();
        // kept in step for downgrades: alloc_data_type() no longer reads it
        v.set_need_discard(false);
        v.journal_seq_nonempty = 0;
        v.journal_seq_empty = 0;
        v.set_data_type(DataType::free);

        let watermark = fs.dev_rcu(iter.pos().inode as u32, &read_lock())
            .map_or(Watermark::btree_copygc, Dev::discard_watermark);
        t.update(iter, a, UpdateTriggerFlags::IS_DISCARD)?;
        t.commit(None, CommitOpts::new().watermark(watermark)
                 .flags(CommitFlags::NO_CHECK_RW | CommitFlags::NO_ENOSPC))?;

        let orig = BkeySC::from(&orig);
        if self.fastpath {
            fs.event_inc_trace(events::bucket_discard_fast, |out| prt!(out, "{}", orig.to_text(fs)));
        } else {
            fs.event_inc_trace(events::bucket_discard, |out| prt!(out, "{}", orig.to_text(fs)));
        }
        let bucket_size = dev_bucket_size(fs, iter.pos().inode);
        self.count(DiscardCount::committed, bucket_size);
        Ok(())
    }

    /// Mark free the buckets of @done's discards - each one's claim and io ref
    /// dropped once its bucket's marked.
    fn mark_free(&self, trans: &BtreeTrans<'_>, done: impl IntoIterator<Item = Discard>) -> Result<(), BchError> {
        let mut ret = Ok(());
        for d in done {
            let bucket = u64_to_bucket(d.dev_bucket);
            ret = trans.lockrestart_do(|t| {
                let mut iter = BtreeIter::new(t, Btree::alloc, bucket,
                                              BtreeIterFlags::CACHED | BtreeIterFlags::INTENT);
                let k = iter.peek_slot(t)?.expect("a slot always has a key");
                let a = t.alloc_to_v4_mut(k)?;
                self.mark_free_key(t, &iter, a)
            }).and(ret);
        }
        ret
    }

    /// Mark free the buckets of the discards done so far. Without the memory
    /// to take them, they're left for finish().
    fn reap(&mut self, trans: &BtreeTrans<'_>) -> Result<(), BchError> {
        let mut done = core::mem::take(&mut self.done);
        let ret = match self.g.take(&mut done) {
            Ok(())  => self.mark_free(trans, done.drain(..)),
            Err(_)  => Ok(()),
        };
        self.done = done;
        ret
    }

    /// Wait out the discards in flight, and mark free the rest's buckets.
    fn finish(self, trans: &TransGuard<'_>) -> Result<(), BchError> {
        trans.unlock_long();
        self.mark_free(trans, self.g.wait_sync(Sleep::IDLE))
    }
}

/// Free space short: release buckets for discard - advancing the journal's
/// rewind seq past them, from @start, where the discard walk stopped - by
/// each device's own shortfall, so one device's pile-up isn't masked by the
/// rest's room. And whether to flush the journal, or the write buffer, where
/// need_discard updates may still be: if the filesystem's short, or
/// @awaited. The figures, and how the walk went.
fn calculate_discard_sectors_to_release(trans: &TransGuard<'_>, s: &DiscardState, start: Bpos,
                                        awaited: bool)
    -> (DiscardRelease, Result<(), BchError>)
{
    let fs = trans.fs();
    let mut r = DiscardRelease { awaited, ..Default::default() };
    // sectors each device has left to release: a bucket counts against its
    // own device's, or a device with plenty pending would release them all
    let mut left: Vec<(u64, i64)> = Vec::new();

    {
        let rcu = read_lock();
        for ca in fs.rw_devs_rcu(&rcu) {
            let u = ca.usage_read_fast();
            let sectors = u64::from(ca.mi.bucket_size());
            let buckets = |t: DataType| u.buckets[t];

            let pending  = sectors * ca.discardable(&u);
            let free     = sectors * buckets(DataType::free);
            let reserve  = sectors * ca.buckets_reserved(Watermark::stripe);
            let held     = sectors * ca.rewind_held(&u);
            let release  = pending as i64 - held as i64;

            r.pending_total  += pending;
            r.free           += free;
            r.reserve        += reserve;
            r.buffer         += sectors * ca.rewind_buffer();
            r.buffer_clamped += held;
            if release > 0 {
                r.release += release;
                if let Err(e) = left.push((ca.dev_idx.into(), release)) {
                    return (r, Err(e.into()));
                }
            }
        }
    }

    // u64s, wrapping: a bucket retried after its device was at its
    // limit is seen once, but may be counted skipped twice
    let seen = s.n[DiscardCount::seen].wrapping_sub(s.n[DiscardCount::bad_data_type])
        .wrapping_sub(s.n[DiscardCount::not_rw]);
    let short = r.free < r.reserve * 2 || awaited;
    r.flush_wb = seen.wrapping_mul(2) <= r.pending_total && short;

    if r.release <= 0 {
        return (r, Ok(()));
    }

    let mut iter = BtreeIter::new(trans, Btree::need_discard, start, BtreeIterFlags::empty());
    let walked = iter.for_each(trans, |_, _, k| {
        let journal_seq = k.k.p.inode;
        let bucket = u64_to_bucket(k.k.p.offset);

        let Some((_, l)) = left.iter_mut().find(|(dev, l)| *dev == bucket.inode && *l > 0) else {
            return Ok(LoopFlow::Continue);
        };
        if fs.bucket_is_open_safe(bucket.inode as u32, bucket.offset) {
            return Ok(LoopFlow::Continue);
        }

        r.new_rewind_seq = r.new_rewind_seq.max(journal_seq + 1);

        *l -= dev_bucket_size(fs, bucket.inode) as i64;
        Ok(if left.iter().all(|&(_, l)| l <= 0) { LoopFlow::Break(()) } else { LoopFlow::Continue })
    });

    // do_discards() takes a bucket only below the rewind limit on disk
    r.flush_journal = short && r.new_rewind_seq > fs.journal.lock.rewind_seq_ondisk.get();
    (r, walked)
}

fn do_discards(fs: &Fs) {
    let d = &fs.discards;
    let trans = crate::btree_trans!(fs);
    let s = &d.s;
    let mut flushed_wb = 0;
    // for the run: a waiter that's still short after it asks again
    let awaited = d.awaited.swap(false, Ordering::Relaxed);

    let ret = loop {
        s.write(|s| *s = DiscardState::default());
        let mut last = None;

        stack_pin_init!(let g = Gather::new());
        let mut w = Worker::new(Scope::new(&g), s, false);

        // need_discard, by the journal seq each bucket was emptied at, up to
        // the rewind limit on disk - flushed, and can no longer be rewound past
        let mut freezing = false;
        let mut iter = BtreeIter::new(&trans, Btree::need_discard, POS_MIN, BtreeIterFlags::empty());
        let mut ret = iter.for_each(&trans, |t, _, k| {
            let journal_seq = k.k.p.inode;
            let p = Bpos::from(k.k.p);
            let bucket = u64_to_bucket(p.offset);
            let bucket_size = dev_bucket_size(fs, bucket.inode);

            if journal_seq >= fs.journal.lock.rewind_seq_ondisk.get() {
                return Ok(LoopFlow::Break(()));
            }
            if kthread::freezing() {
                freezing = true;
                return Ok(LoopFlow::Break(()));
            }

            if last != Some(p) {
                s.write(|s| s.n[DiscardCount::seen] += bucket_size);
            }
            last = Some(p);

            // Refused for its device's limit: the bucket again, once there's
            // room - unless the device is going, when it's left
            let full = match w.one_bucket(t, bucket, bucket_size) {
                Ok(()) => false,
                Err(e) if e.matches(Errcode::max_discards_in_flight) => true,
                // restarts too: this bucket again
                Err(e) => return Err(e),
            };
            let ca = full.then(|| fs.dev_get_ioref::<DevWriteRefKind>(bucket.inode as u32)).flatten();

            // Reaped as we go: each holds its claim, and its io ref, till its
            // bucket's marked free
            let flow = if ca.is_some() { LoopFlow::ContinueFrom(p) } else { LoopFlow::Continue };
            t.close_continue(CommitFlags::empty(), |trans| {
                if let Some(ca) = &ca {
                    ca.discard_slot_wait(trans, false);
                }
                w.reap(trans)
            }).map(|()| flow)
        });

        ret = w.finish(&trans).and(ret);

        if freezing {
            fs.do_discards_async();
            break ret;
        }

        // Calculated whatever the pass's result, for to_text; acted on only
        // if it went well
        let start = last.unwrap_or(POS_MIN);
        let (r, walked) = calculate_discard_sectors_to_release(&trans, &s.read(), start, awaited);
        s.write(|s| s.r = r);
        if let Err(e) = ret.and(walked) {
            break Err(e);
        }

        let mut again = false;
        if r.flush_journal {
            trans.unlock_long();
            let ret = fs.time(TimeStat::blocked_discard_journal_flush)
                .time(|| fs.journal.rewind_to(r.new_rewind_seq));
            if let Err(e) = ret {
                break Err(e);
            }
            again = true;
        } else if r.new_rewind_seq != 0 {
            fs.journal_advance_rewind_seq(r.new_rewind_seq);
        }

        // need_discard may be empty while buckets are short: the alloc
        // trigger's updates to it go through the write buffer
        if r.flush_wb && flushed_wb < 2 {
            match trans.write_buffer_flush_sync() {
                Err(e) if !e.is_restart() => break Err(e),
                _ => {}
            }
            again = true;
            flushed_wb += 1;
        }

        fs.event_inc_trace(events::bucket_discard_worker, |out| {
            prt!(out, "ret 0\n");
            fs.discards_to_text(out);
        });

        if !again {
            break Ok(());
        }
    };

    if let Err(e) = &ret {
        fs.event_inc_trace(events::bucket_discard_worker, |out| {
            prt!(out, "ret {}\n", e);
            fs.discards_to_text(out);
        });
        if !e.matches(Errno::EROFS) {
            let _ = fs.log().err_fn(ret);
        }
    }
}

pub(crate) fn do_discards_work(d: &FsDiscards) {
    do_discards(d.container())
}

impl Fs {
    /// Kick the discard worker - unless the filesystem is going read-only;
    /// it takes its own write ref.
    pub fn do_discards_async(&self) {
        self.discards.work.queue(self.write_ref_wq());
    }

    /// A waiter on buckets waiting on discard: the worker kicked, its next run
    /// releasing them as if the filesystem were short.
    pub fn discards_await(&self) {
        self.discards.awaited.store(true, Ordering::Relaxed);
        self.do_discards_async();
    }

    /// Going read-only, with free space short on a device with buckets waiting
    /// for discard: discard them now, before the allocator stops.
    pub fn do_discards_going_ro(&self) {
        let must = self.rw_devs_rcu(&read_lock()).any(|ca| ca.discards_wanted(&ca.usage_read_fast()));
        if must {
            do_discards(self);
        }
    }
}

/// A device's fast discard work: its queued buckets, each discarded and
/// marked free once its discard completes.
pub(crate) fn do_discards_fast(ca: &Dev) {
    let fs = ca.fs();
    let s = SeqLock::new(DiscardState::default());
    let trans = crate::btree_trans!(fs);
    stack_pin_init!(let g = Gather::new());
    let mut w = Worker::new(Scope::new(&g), &s, true);

    let mut ret = Ok(());
    let mut freezing = false;
    loop {
        if kthread::freezing() {
            freezing = true;
            break;
        }
        // The lock dropped with the bucket popped - not held through the
        // loop, as a while let's would be: the alloc trigger takes it to
        // queue a bucket, in a commit holding btree locks this would wait on
        let Some(bucket) = ca.discard_fast.lock().pop() else { break };
        let bucket = pos(ca.dev_idx.into(), bucket);
        ret = loop {
            match trans.lockrestart_do(|t| w.one_bucket(t, bucket, ca.mi.bucket_size().into())) {
                Err(e) if e.matches(Errcode::max_discards_in_flight) => ca.discard_slot_wait(&trans, true),
                r => break r,
            }
        };
        ret = w.reap(&trans).and(ret);
        if ret.is_err() {
            break;
        }
    }
    ret = w.finish(&trans).and(ret);

    if freezing {
        ca.discard_fast_work.queue(fs.write_ref_wq());
    }

    fs.event_inc_trace(events::bucket_discard_fast_worker, |out| {
        prt!(out, "dev {}: ret {}\n", ca,
             crate::errcode::display_or(ret.as_ref().err().copied(), "0"));
        out.tabstop_push(32);
        s.read().n.to_text(out);
    });
}

/// Queue @bucket of @ca for fast discard, and kick its work: the alloc
/// trigger's, for a bucket emptied by a transaction that needed no flush -
/// or the open bucket's close, if it was emptied while open.
pub(crate) fn fast_discard_bucket_add(ca: &Dev, bucket: u64) {
    if ca.discard_fast.lock().push(bucket).is_err() {
        return;
    }
    if dev_is_rw(ca) {
        ca.discard_fast_work.queue(ca.fs().write_ref_wq());
    }
}

/// As dev_get_ioref() has it for a write ref: work queued holding one is
/// for a device that's rw.
fn dev_is_rw(ca: &Dev) -> bool {
    ca.mi.state() == MemberState::rw
}

/// Drop @ca's pointers from what backpointer @bp points to - its data's lost,
/// recorded, if that leaves it unreadable.
fn invalidate_one_bp(t: &TransAttempt<'_>, ca: &Dev, bp: BkeySC<'_, Backpointer>, ext: Extent<'_, '_>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let no_extent = || {
        fs.count_invalidate(InvalidateCount::bp_no_extent);
        Ok(())
    };
    let Some((iter, k)) = ext else { return no_extent() };
    let Some(k) = k.arm::<Ptrs>() else { return no_extent() };

    let mut n = t.bkey_make_mut_noupdate(k)?;
    n.drop_device_noerror(fs, ca.dev_idx.into());
    let mut n: TransBkey<'_, '_> = n.into();

    if !n.as_sc().can_read(fs) {
        n.set_error(fs, ErrorKeyReason::device_removed)?;
        damage::record_data_loss(t, bp.v().btree_id.get(), n.k().p.into(), id::data_lost_device_removed)?;
    }
    t.update(iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    fs.count_invalidate(InvalidateCount::bp_dropped);
    Ok(())
}

/// At the btree_copygc watermark: invalidating frees space and writes no
/// data - it only shrinks keys - so it mustn't wait behind a reserve for a
/// btree node. It's what copygc's btree node allocations get
/// (watermark_hipri()), and no bucket reserve is below it.
const INVALIDATE_COMMIT: CommitOpts = CommitOpts::new().watermark(Watermark::btree_copygc).flags(CommitFlags::NO_ENOSPC);

/// Invalidate @bucket of generation @generation: drop @ca's pointers from what each
/// of its backpointers of that generation point to.
fn invalidate_one_bucket_by_bps(trans: &TransGuard<'_>, ca: &Dev, bucket: Bpos, generation: u8,
                                last_flushed: &mut WbMaybeFlush) -> Result<(), BchError>
{
    let res = DiskReservation::new(trans.fs());

    BpExtents::bucket(ca, bucket.offset, Some(generation), true)
        .for_each_commit(trans, BtreeIterFlags::INTENT, last_flushed.borrow(), Some(&res), INVALIDATE_COMMIT,
                         |t, bp, ext| invalidate_one_bp(t, ca, bp, ext))
}

/// A bucket an lru entry found due, and its generation: its backpointers of
/// any other are a reuse's.
struct DueBucket {
    bucket:     Bpos,
    generation: u8,
}

enum LruEntry {
    Due(DueBucket),
    Skipped(InvalidateCount),
}

/// The bucket lru entry @lru_k is for, if it's still cached and still due.
fn due_bucket(t: &TransAttempt<'_>, ca: &Dev, lru_k: BkeySC<'_>, last_flushed: &mut WbMaybeFlush)
    -> Result<LruEntry, BchError>
{
    use LruEntry::Skipped;

    let fs = t.fs();
    let lru_pos = Bpos::from(lru_k.k.p);
    let bucket = u64_to_bucket(lru_pos.offset);

    if fs.dev_bucket_tryget_noerror(bucket).is_none() {
        if fsck_err!(t, lru_entry_to_invalid_bucket,
                     "lru key points to nonexistent device:bucket {}:{}", { bucket.inode }, { bucket.offset })? {
            t.bit_mod_buffered(Btree::lru, lru_pos, false)?;
        }
        return Ok(Skipped(InvalidateCount::no_bucket));
    }

    if fs.bucket_is_open_safe(bucket.inode as u32, bucket.offset) {
        return Ok(Skipped(InvalidateCount::open));
    }

    let mut alloc_iter = BtreeIter::new(t, Btree::alloc, bucket, BtreeIterFlags::CACHED);
    let alloc_k = alloc_iter.peek_slot(t)?.expect("a slot always has a key");
    let a = alloc_to_v4(alloc_k);

    // A harmless race: the write buffer
    if LruPos::from_bpos(lru_pos).time != a.lru_idx_read() {
        return Ok(Skipped(InvalidateCount::lru_race));
    }

    // lru_idx_read() is nonzero only for a cached bucket, and an lru entry's
    // validate refuses one at time 0
    assert_eq!(a.data_type(), DataType::cached, "a read lru entry for a bucket not cached");
    assert_eq!({ a.dirty_sectors }, 0, "a read lru entry for a bucket with dirty data");

    if a.cached_sectors == 0 {
        let r = t.close_continue(CommitFlags::empty(), |trans| {
            check_one_bucket_backpointer_mismatch(trans, ca, bucket.offset, true, last_flushed.borrow())
        });
        let _ = fs.log().err_msg(r, message!("checking backpointers of bucket {}:{}", { bucket.inode }, { bucket.offset }));
        return Ok(Skipped(InvalidateCount::empty));
    }

    fs.event_inc_trace(events::bucket_invalidate, |out| prt!(out, "{}", alloc_k.to_text(fs)));
    Ok(LruEntry::Due(DueBucket { bucket, generation: a.generation }))
}

/// Invalidate @due: their backpointers in the order of what they point to,
/// then any bucket that didn't come out empty by its own walk - which flushes
/// the write buffer for those it's short of, and has them repaired.
fn invalidate_batch(trans: &TransGuard<'_>, ca: &Dev, due: &mut Vec<DueBucket>,
                    last_flushed: &mut WbMaybeFlush) -> Result<u64, BchError>
{
    let fs = trans.fs();
    let res = DiskReservation::new(fs);

    heapsort_by(due, |a, b| a.bucket.cmp(&b.bucket));

    BpScanIter::ranges(Btree::backpointers, due.iter().map(|b| BackpointerPos::bucket_range(ca, b.bucket)), None)
        .for_each(trans, last_flushed.borrow(), |t, bp, last_flushed| {
            let bucket = BackpointerPos::from_bpos(fs, bp.k.p).bucket(ca);
            let generation = due.binary_search_by(|b| b.bucket.cmp(&bucket)).ok().map(|i| due[i].generation);
            if generation != Some(bp.v().bucket_gen) {
                return Ok(());
            }

            res.put();
            let mut iter = BtreeIter::uninit(t.trans());
            let ext = backpointer_get_key(t, bp, &mut iter, BtreeIterFlags::INTENT, last_flushed)?;
            invalidate_one_bp(t, ca, bp, ext)?;
            t.commit(Some(&res), INVALIDATE_COMMIT)
        })?;

    let nr = due.len() as u64;
    for b in due.drain(..) {
        let cached = trans.lockrestart_do(|t| {
            let mut iter = BtreeIter::new(t, Btree::alloc, b.bucket, BtreeIterFlags::CACHED);
            let a = alloc_to_v4(iter.peek_slot(t)?.expect("a slot always has a key"));
            Ok(a.generation == b.generation && a.data_type() == DataType::cached && a.cached_sectors != 0)
        })?;
        if cached {
            invalidate_one_bucket_by_bps(trans, ca, b.bucket, b.generation, last_flushed)?;
        }

        fs.count_invalidate(InvalidateCount::invalidated);
    }
    Ok(nr)
}

fn invalidate_dev(ca: &Dev, cursor: &mut u64, d: &Daemon) {
    let fs = ca.fs();
    let cpu = sched::current_cputime();
    let trans = crate::btree_trans!(fs);
    let ret = (|| -> Result<(), BchError> {
        let mut last_flushed = WbMaybeFlush::new();
        let _ = trans.write_buffer_tryflush();

        let mut nr = ca.invalidate_to_stop_mark(&ca.usage_read_fast());
        let (dev, start) = (u16::from(ca.dev_idx), *cursor);
        let mut due = Vec::new();

        for (from, to) in [(start, LRU_TIME_MAX), (0, start)] {
            let mut pos = LruPos::new(dev, from, 0).to_bpos();
            let end = LruPos::new(dev, to, u64::MAX).to_bpos();

            while nr != 0 && !d.should_stop() {
                let batch = ca.free_buckets_at(&ca.usage_read_fast(), Watermark::normal).clamp(1, nr);
                let full = BtreeIter::new(&trans, Btree::lru, pos, BtreeIterFlags::empty())
                    .for_each_max(&trans, end, |t, _, k| {
                        let p = Bpos::from(k.k.p);
                        (pos, *cursor) = (p.successor(), LruPos::from_bpos(p).time);
                        match due_bucket(t, ca, k, &mut last_flushed)? {
                            LruEntry::Due(b) => due.push(b)?,
                            LruEntry::Skipped(c) => fs.count_invalidate(c),
                        }
                        last_flushed.inc();
                        Ok(if due.len() as u64 >= batch || d.should_stop() {
                            LoopFlow::Break(true)
                        } else {
                            LoopFlow::Continue
                        })
                    })?;

                nr = nr.saturating_sub(invalidate_batch(&trans, ca, &mut due, &mut last_flushed)?);
                if nr == 0 {
                    nr = ca.invalidate_to_stop_mark(&ca.usage_read_fast());
                }
                if !full {
                    break;
                }
            }
        }
        Ok(())
    })();
    let _ = fs.log().err_msg(ret, message!("invalidating buckets on {}", ca));

    let cpu = cpu.zip(sched::current_cputime()).map_or(0, |(a, b)| b.saturating_sub(a).as_nanos());
    fs.discards.invalidates.write(|n| {
        n[InvalidateCount::passes] += 1;
        n[InvalidateCount::cpu_ns] += cpu;
    });
}

async fn invalidate_task(fs: &Fs) {
    let d = &fs.invalidates;
    let short = |ca: &Dev| ca.should_invalidate_buckets(&ca.usage_read_fast()) != 0;
    let mut cursors = [(fs.current_io_time(READ) + u64::from(u32::MAX)) & LRU_TIME_MAX; MEMBERS_MAX as usize];

    while !d.should_stop() {
        let seen = d.kick_snapshot();
        if let Some(_w) = RefGuard::tryget(&fs.writes) {
            for ca in fs.rw_members().filter(|ca| short(ca)) {
                invalidate_dev(&ca, &mut cursors[usize::from(ca.dev_idx)], d);
            }
        }
        let mut slept = false;
        d.sleep_until_async(|| {
            if core::mem::replace(&mut slept, true) {
                fs.count_invalidate(InvalidateCount::wakeups);
            }
            d.kicked_since(seen) && fs.rw_members().any(|ca| short(&ca))
        }, Resume::freeze_in_place(fs.write_ref_wq())).await;
    }
}

impl Fs {
    pub fn invalidates_start(&self) -> Result<(), BchError> {
        if self.opts().nochanges.get() {
            return Ok(());
        }

        // stopped before the filesystem goes - invalidates_stop(), going read-only
        let fs = unsafe { BackRef::new(self) };
        let ret = self.invalidates.start(Spawn::FreezeInPlace(self.write_ref_wq()), self.tasks(),
                                         async move |_| invalidate_task(&fs).await);
        Ok(self.log().err_msg(ret, message!("starting the invalidate task"))?)
    }

    pub fn invalidates_stop(&self) {
        self.invalidates.stop();
    }

    pub fn do_invalidates(&self) {
        self.invalidates.kick();
    }

    fn count_invalidate(&self, c: InvalidateCount) {
        self.discards.invalidates.write(|n| n[c] += 1);
    }

    pub fn invalidates_to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(32);
        self.discards.invalidates.read().to_text(out);
    }
}
