// SPDX-License-Identifier: GPL-2.0

/* DOC_LATEX(erasure-coding)
 *
 * Erasure coding in bcachefs works by encoding entire buckets in the background,
 * rather than fragmenting foreground writes into stripes.
 *
 * \paragraph{Write path}
 *
 * Foreground writes are replicated normally (e.g.\ two copies with
 * \texttt{data\_replicas=2}). The reconcile thread tracks buckets containing
 * replicated data that are candidates for erasure coding.
 *
 * When enough candidate buckets accumulate, the erasure coding background job:
 *
 * \begin{enumerate}
 * \item Takes a set of data buckets (e.g.\ 5 buckets with unrelated data)
 * \item Allocates parity buckets (e.g.\ 2 buckets for RAID-6 style redundancy)
 * \item Computes Reed-Solomon parity across the data buckets
 * \item Writes the parity to the new buckets
 * \item Updates every extent pointing into the original data buckets:
 *   \begin{itemize}
 *   \item Drops the extra replica pointers
 *   \item Adds pointers to the parity buckets with a flag indicating
 *         reconstruct-read is required
 *   \end{itemize}
 * \end{enumerate}
 *
 * This approach avoids the write hole entirely: parity is computed once for
 * immutable data, and the extent updates are atomic btree operations.
 *
 * \paragraph{Stripe lifetime}
 *
 * Once buckets are grouped into a stripe, none of them can be reused until
 * \emph{all} data in the stripe is dead or moved. Copygc is aware of this
 * constraint and will evacuate entire stripes when they become fragmented,
 * rewriting live data to new buckets so the old stripe can be reclaimed.
 *
 * \paragraph{Read path}
 *
 * When reading an extent with erasure coding pointers, the read path first
 * attempts to read from the data bucket directly. If that fails (device offline,
 * checksum error), it performs a reconstruct read: fetching the surviving data
 * buckets and parity buckets, then using Reed-Solomon to recover the missing
 * data. The stripe-to-bucket mapping is stored in the stripes btree.
 */

//! Stripes being made - ec/create.c's ec_stripe_new: a new stripe's life,
//! from the stripe head that stages it (head.rs) to its creation. Its
//! blocks' buckets are stripe_new_blocks.rs's, the old stripe it reuses
//! stripe_new_reuse.rs's, and its task stripe_new_tasks.rs's; repair's
//! rebuild (repair.rs) makes one from the stripe it replaces.
//!
//! A stripe being made is a StripeNew. It's owned boxed - a StripeNewBox,
//! pinned, as its writers' open buckets and its task hold pointers to it: by
//! its maker while it's open - its head, or the repair rebuilding a stripe -
//! then, once it's handed on, by the filesystem until its task tears it down
//! - ec.new_stripes, NewStripes, which keeps room for the stripes held so
//! handing one on can't fail. It holds its slot and its old stripe open
//! (StripeClaim), and its buckets in the new stripes' bucket table, till it's
//! freed.
//!
//! Its state:
//! - open: its head's h->s, staged under the head's lock - a slot, buckets,
//!   an old stripe to pack it into, its buffer - and handing blocks to
//!   writers. A repair's is open until it's set up.
//! - filling: handed on, by set_pending(); its writers still writing.
//! - in_flight: every bucket back, its task creating it.
//!
//! Its blocks' buckets, a StripeBlock each: a pin, until a writer claims the
//! block and takes it - then an EcOpenBucket, the bucket's ->ec, which keeps
//! it open past the writer's put. Given back when they're dropped: by
//! teardown, its writers done, or with it.
//!
//! Its io refs, IoRef - a count on the stripe (util/refcount.rs): one per
//! block a writer has claimed, held by the block's open bucket, its ec_io,
//! and put by the bucket's last pin's put - open_bucket_close() - and one of
//! its own, its head's or repair's, put by fill(). The last put takes it in
//! flight, there and then - its seq assigned, the flushes woken - as C's did:
//! a flush must see a stripe in flight as soon as its writers are done, not
//! when its task next runs. It then puts the one ref on @in_flight, the
//! Gather its task waits on.
//!
//! Its task, one: made with it, in its box (a TaskBox), unstarted, so
//! starting it can't fail - and started when it's staged, or when it's
//! handed on before. It folds the old stripe's carried blocks in, if it's
//! reading one; folds each new data block into the parity as it's written,
//! and frees its buffer, till it's in flight; creates the stripe; and tears
//! it down:
//! what it holds given back. Its done, after its last run, takes it out of
//! new_stripes and drops the box, the task with it. Every await
//! resumes on stripe_create_wq. That's what makes its borrow of the
//! filesystem sound: going read-only has the heads hand theirs on, and waits
//! for new_stripes to empty and for the task's write ref, which it puts as
//! it returns; and stripe_create_wq, a Workqueue, is destroyed as the
//! filesystem's freed, which drains the task's done - so what the task does
//! after tearing its stripe down, the stripe's drop included, still has a
//! filesystem. (C's fold ran on
//! system_dfl_wq, as create waited for it on stripe_create_wq and would
//! have waited on itself; here the fold is the same task, which waits by
//! awaiting, holding no worker.)
//!
//! Who touches it, and how: a StripeNew is its async state - io refs and the
//! Gather, @seq, @state, @err, and @idx, its slot from launch - atomics,
//! anyone's; and its internal state, Internal, under its lock (lock()),
//! which publishes its blocks' devices (BlockDevs).
//! Everyone has it by &: its head while it's open, its writers through their
//! open buckets' ->ec, cancelling (@err), its task, to_text.
//!
//! - The head stages it under the head's lock and its own - holding its own
//!   across the allocation, in the write's transaction, before launch, when
//!   no writer can have a block - and claims blocks for writers under both.
//! - Writers take it briefly, for their block's buffer - under their write
//!   point's lock - and the allocator stopping a device, for its blocks. An
//!   open bucket's to_text, under spinlocks, reads @idx and takes nothing.
//! - Its task takes it in short sections, never across an await - a mutex
//!   is released by the task that took it, and the task resumes on any
//!   worker: what it reads and writes with - the old stripe's buffer for the
//!   fold, the buffers and keys for create - is taken out, and put back
//!   after. It's kilobytes, so it's taken in place: into Working, in
//!   stripe_task()'s own future, which spawning makes in the task's
//!   allocation - keys copied, buffers swapped. Not in the fold's or
//!   create's futures, which they borrow it from: an awaited future is made
//!   on the worker's stack and moved into its awaiter. The fold's carry
//!   swaps the old buffer's blocks into the new buffer's carried slots under
//!   it, beside writers reading theirs: no writer is ever given a carried
//!   block.
//!
//! The order: a write point's lock, the head's, btree locks, then the
//! stripe's - a stripe is staged inside a transaction, a head's in the write's
//! (head_stage()), repair's in its own: held across the transaction's work,
//! never across its begin, which would take the btree's lock after it.
//! Writers have dropped their btree locks before they ask for their buffer.
//! And new_stripes' before the stripe's, as to_text takes them, so nothing
//! takes new_stripes' holding the stripe's.

use crate::alloc::buckets::{bucket_to_u64, ReservationFlags};
use crate::alloc::capacity::DiskReserved;
use crate::alloc::foreground::{EcOpenBucket, OpenBucket, OpenBucketRef, Watermark};
use crate::btree::bkey::{pos, BkeyV};
use crate::alloc::write_point::WritePointLocked;
use crate::data::ec::head::{StripeBlockMask, EcStripeNewState as State};
use crate::init::dev::DevsMask;
use crate::data::ec::buf::{blocks_in, parity_blocks, MemWait, StripeBuf};
use crate::data::ec::open::StripeClaim;
use crate::data::ec::stripe::{StripeKey, MAX_BLOCKS};
use crate::data::ec::stripe_new_blocks::new_stripe_key;
use crate::data::ec::stripe_new_reuse::Reuse;
use crate::data::ec::stripe_new_tasks::{stripe_done, stripe_task};
use crate::data::moving::MovingIo;
use crate::errcode::{Errcode, BchError, AtomicError};
use crate::fs::Fs;
use crate::locking::{ExclusiveGuard, Locked, MemallocFlags, Mutex};
use crate::util::alloc::{AllocError, KBox, Vec};
use crate::util::backref::BackRef;
use crate::util::futex::EventCount;
use crate::util::gather::{Gather, GatherRef};
use crate::util::refcount::{RefGuard, RefSlot, Refcount};
use crate::os::kernel::local_clock;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, TaskBox, TaskRef, TaskSlot};
use crate::util::projections::Volatile;
use crate::util::{HumanReadable, Nsecs, Printbuf};
use crate::{new_lock, published, prt};
use crate::data_structures::array_vec::ArrayVec;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

// ── A stripe being made ──────────────────────────────────────────────────

#[pin_data(PinnedDrop)]
pub struct StripeNew {
    /// The filesystem that owns it, which outlives it
    fs:                   BackRef<Fs>,
    /* seq is only assigned once the refs are gone, so it can't give an age */
    start_time:           u64,
    /// Its slot, from launch: for what can't take its lock - an open bucket's
    /// to_text, under spinlocks
    pub(crate) idx:                  AtomicU64,

    io_refs:              AtomicI32,
    /// The io refs' ref on @in_flight, put by the last: before it, as a
    /// Gather's drop waits for its refs
    in_flight_ref:        RefSlot<GatherRef<'static, (), waiter::Async>>,
    /// What its task waits on to be in flight
    #[pin]
    pub(crate) in_flight:            Gather<(), waiter::Async>,
    seq:                  AtomicU64,
    /// Why it's cancelled - a writer's IO failed, or its head gave up on it:
    /// the first error
    pub(crate) err:       AtomicError,
    /// An EcStripeNewState
    state:                AtomicU32,
    /// Woken as an io ref's put - a block's bucket closing - and as it goes
    /// in flight
    pub(crate) io_ref_put:           EventCount,

    #[pin]
    internal:             Locked<Mutex, Internal, BlockDevs>,
}

published! {
    /// The devices its blocks' new buckets are on, for stopping a device -
    /// under the allocator's spinlocks, where its lock can't be waited for.
    /// A bucket's device is set as it's given a block, and never cleared: one
    /// moved or dropped leaves its bit, and a stop drops a bucket it needn't
    /// have, as stopping the filesystem drops them all.
    #[derive(::pin_init::Zeroable)]
    pub(crate) struct BlockDevs {
        pub(crate) block_devs: Volatile<DevsMask>,
    }
}

impl BlockDevsWriter {
    /// @dev, given a block.
    pub(crate) fn add(&self, dev: u32) {
        let mut devs = self.block_devs.get();
        devs.set(dev as usize);
        self.block_devs.set(devs);
    }
}

/// A stripe being made's lock, held: its internal state, and the writer of
/// what it publishes.
pub(crate) type InternalGuard<'a> = ExclusiveGuard<'a, Mutex, Internal, BlockDevs>;

/// What a stripe being made holds on one of its blocks' buckets: a pin, or -
/// once a writer's claimed the block - the bucket's ->ec. Given back when
/// it's dropped: the pin put, the claimed bucket closed.
pub(crate) enum StripeBlock {
    Pinned(OpenBucket),
    Claimed(EcOpenBucket),
}

impl core::ops::Deref for StripeBlock {
    type Target = OpenBucketRef;

    fn deref(&self) -> &OpenBucketRef {
        match self {
            StripeBlock::Pinned(ob)  => ob,
            StripeBlock::Claimed(ob) => ob,
        }
    }
}

/// A block of a stripe being made, by what it holds: a new bucket, or a block
/// of the old stripe it reuses - carried in place, or moved to a new bucket.
/// What C kept as blocks_gotten, blocks_allocated, blocks_moving, blocks[]
/// and old_block_map, each a view of this.
///
/// The old stripe's blocks are a prefix, in order: init_new_stripe_from_old()
/// lays them out, so the map to them - old_block_map() - is the slots up to
/// the first that isn't one.
#[derive(Default)]
pub(crate) enum Slot {
    /// Nothing yet: a bucket's to be allocated for it.
    #[default]
    Empty,
    /// A new bucket: Pinned until a writer claims it - only data blocks'
    /// are - then Claimed.
    Bucket(StripeBlock),
    /// Block @old of the old stripe, in place: its bucket is the old
    /// stripe's, so no open bucket of ours.
    Carried { old: u8 },
    /// Block @old of the old stripe, its data to a new bucket - once it's
    /// allocated, Pinned, and never a writer's.
    Moving { old: u8, bucket: Option<StripeBlock> },
}

impl Slot {
    /// Whether it has its block: a bucket, or the old stripe's in place.
    pub(crate) fn gotten(&self) -> bool {
        !matches!(self, Slot::Empty | Slot::Moving { bucket: None, .. })
    }

    /// Whether it's no writer's to be given: one has it, or it's the old
    /// stripe's.
    pub(crate) fn allocated(&self) -> bool {
        matches!(self, Slot::Bucket(StripeBlock::Claimed(_)) | Slot::Carried { .. } | Slot::Moving { .. })
    }

    pub(crate) fn moving(&self) -> bool {
        matches!(self, Slot::Moving { .. })
    }

    /// Its bucket, if it's a new one.
    pub(crate) fn bucket(&self) -> Option<&StripeBlock> {
        match self {
            Slot::Bucket(b) | Slot::Moving { bucket: Some(b), .. } => Some(b),
            _ => None,
        }
    }

    /// The old stripe's block it carries forward, in place or moved.
    pub(crate) fn old(&self) -> Option<u8> {
        match *self {
            Slot::Carried { old } | Slot::Moving { old, .. } => Some(old),
            _ => None,
        }
    }

    /// A new bucket, for a slot that hasn't got its block.
    pub(crate) fn fill(&mut self, b: StripeBlock) {
        match self {
            Slot::Empty => *self = Slot::Bucket(b),
            Slot::Moving { bucket: bucket @ None, .. } => *bucket = Some(b),
            _ => panic!("filling a stripe block that has its bucket"),
        }
    }
}

#[pin_data]
pub(crate) struct Internal {
    /// A repair's: its writes, in flight in the repair's moving context
    pub(crate) write:                Option<MovingIo>,
    /// Its task, until it's started
    task:                 Option<TaskRef>,
    /// Its maker's io ref - its head's or repair's - till fill() puts it
    maker:                Option<IoRef>,

    pub(crate) devs:      DevsMask,
    pub(crate) watermark: Watermark,

    pub(crate) allocated:           bool,

    pub(crate) blocks:           [Slot; MAX_BLOCKS],
    /// Its parity's reservation, reserve_parity()'s: put by release()
    pub(crate) res:              DiskReserved,

    /// Its buckets in ec.stripes_new_buckets: buckets_add()'s
    buckets:                     ArrayVec<u64, MAX_BLOCKS>,

    /// Its key: at its slot, once it has one
    pub(crate) new_stripe:       StripeKey,
    /// Its data blocks' buffer: each block's, from when a writer claims it
    /// until it's written and folded into the parity
    pub(crate) new_buf:          Option<KBox<StripeBuf>>,
    /// Its parity blocks', made with @new_buf: its task's, once it's started
    pub(crate) parity_buf:       Option<KBox<StripeBuf>>,
    /// Its slot, held open: stripe_idx_alloc()'s
    pub(crate) slot_claim:       Option<StripeClaim>,

    /// The old stripe it reuses, if it does
    pub(crate) reuse:            Option<KBox<Reuse>>,
}

/// A stripe being made, owned: pinned, as its task, its writers' open buckets
/// and its blocks point into it. Its task's in its box; started, the task's
/// done takes it out of new_stripes and drops it.
/// 'static: its queue, stripe_create_wq, is the filesystem's, which holds the
/// box, and destroying it drains the task - see the file comment.
pub(crate) type StripeNewBox = TaskBox<'static, StripeNew>;

/// The stripes being made that their heads and repairs have handed on: in
/// FsEc.new_stripes, each until its task is done with it. A stripe is
/// its maker's until it's handed on, and comes here then - where nothing can
/// fail - so room is kept for every stripe held: capacity >= len + @held.
pub struct NewStripes {
    v:          Vec<StripeNewBox>,
    held:       usize,
}

impl NewStripes {
    pub(crate) fn new() -> Self {
        NewStripes { v: Vec::new(), held: 0 }
    }

    /// Room for one more stripe, held by its maker until it's handed on.
    pub(crate) fn reserve(&mut self) -> Result<(), AllocError> {
        self.v.reserve(self.held + 1)?;
        self.held += 1;
        Ok(())
    }

    /// A held stripe is gone without being handed on: its room is no
    /// longer kept.
    pub(crate) fn release(&mut self) {
        self.held = self.held.checked_sub(1).expect("a held stripe, room kept for it");
    }

    /// A held stripe, handed on: into the room kept for it, so this can't
    /// fail.
    pub(crate) fn push_reserved(&mut self, b: StripeNewBox) {
        self.release();
        assert!(self.v.len() < self.v.capacity(), "no room kept for a held stripe");
        let Ok(()) = self.v.push(b) else { unreachable!("pushed within capacity") };
    }

    fn take(&mut self, p: NonNull<StripeNew>) -> StripeNewBox {
        let i = self.v.iter().position(|b| core::ptr::eq(&**b, p.as_ptr())).expect("a stripe being made, in new_stripes");
        let last = self.v.len() - 1;
        self.v.swap(i, last);
        self.v.pop().expect("just found")
    }

    /// No stripes, and none held.
    pub(crate) fn is_empty(&self) -> bool {
        self.v.is_empty() && self.held == 0
    }
}

impl core::ops::Deref for NewStripes {
    type Target = [StripeNewBox];

    fn deref(&self) -> &[StripeNewBox] {
        &self.v
    }
}


impl StripeNew {
    /// A new stripe of @nr_data data blocks and @nr_parity parity of
    /// @blocksize sectors, in @disk_label, by @algorithm, on @devs - and its
    /// task, made - open: ec_new_stripe_alloc(). Its one io ref is its
    /// maker's, in @maker.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn alloc(fs: &Fs, devs: DevsMask, watermark: Watermark, disk_label: u32, algorithm: u32,
             nr_data: u32, nr_parity: u32, blocksize: u32) -> Result<StripeNewBox, BchError> {
        let init = pin_init!(StripeNew {
            // SAFETY: its head, a repair on reconcile's thread - stopped
            // first - and new_stripes, which own it, are emptied going
            // read-only, and its task's done, which it lasts to,
            // is drained with stripe_create_wq as the filesystem's freed
            fs:         unsafe { BackRef::new(fs) },
            start_time: local_clock(),
            idx:        AtomicU64::new(0),
            io_refs:    AtomicI32::new(0),
            in_flight_ref: RefSlot::new(),
            in_flight   <- Gather::new(),
            seq:        AtomicU64::new(0),
            err:        AtomicError::new(),
            state:      AtomicU32::new(State::open as u32),
            io_ref_put: EventCount::new(),
            internal    <- new_lock!(<- Internal::new(devs, watermark), ::pin_init::zeroed(), "stripe_new.internal"),
        }? BchError);

        let b = TaskSlot::alloc::<_, BchError>(init)?
            .init_held(|s| (&s.fs.ec.stripe_create_wq, s.fs.tasks()),
                       async |s: &StripeNew| stripe_task(s.fs_ref(), s).await, Some(stripe_done))?;
        {
            let mut s = b.lock();
            new_stripe_key(fs, &mut s.new_stripe, algorithm as u8, nr_data as u8, nr_parity as u8,
                           blocksize as u16, disk_label as u8);
            s.task = Some(b.task());
            s.maker = Some(unsafe { IoRef::get(&b) });
        }

        b.in_flight_ref.set(b.in_flight.get_pinned());
        Ok(b)
    }

    /// Its filesystem, for reserve_parity().
    pub(crate) fn fs_ref(&self) -> &BackRef<Fs> {
        &self.fs
    }

    /// Never held across an await
    /// - a mutex is released by the task that took it, and its task resumes
    /// on any worker - and, once it's launched, never long.
    pub(crate) fn lock(&self) -> InternalGuard<'_> {
        self.internal.lock()
    }

    fn state(&self) -> State {
        State::from_bits(self.state.load(Ordering::Relaxed))
    }

    /// Every bucket back: its writers are done.
    pub(crate) fn in_flight(&self) -> bool {
        self.state() == State::in_flight
    }

    /// Its task started, unless it has been, and its slot published - @s its
    /// internal state, locked: from here on, writers may have it.
    pub(crate) fn launch(&self, s: &mut Internal) {
        if let Some(t) = s.task.take() {
            self.idx.store(s.new_stripe.idx(), Ordering::Relaxed);
            // SAFETY: in its box, which new_stripes holds till its done
            unsafe { t.start() };
        }
    }

    /// Filling: its task started, and its maker's io ref put - the maker's last
    /// touch of it. @_v, new_stripes, locked, and it's in them: so its task,
    /// which takes it out to free it, can't before we're done.
    pub(crate) fn fill(&self, _v: &NewStripes) {
        self.state.store(State::filling as u32, Ordering::Relaxed);
        let maker = {
            let mut i = self.lock();
            self.launch(&mut i);
            i.maker.take().expect("a stripe handed on twice")
        };
        drop(maker);
    }
}

/// An io ref on a stripe being made.
pub(crate) type IoRef = RefGuard<StripeNew>;

// SAFETY: @io_refs counts them. The last dec() puts the io refs' ref on
// @in_flight, the last touch: the task may free the stripe after it - while
// dec()'s &self is still on the stack, as Gather::put()'s is.
unsafe impl Refcount for StripeNew {
    type Target = Self;

    fn target(&self) -> &Self {
        self
    }

    unsafe fn inc(&self) {
        self.io_refs.fetch_add(1, Ordering::Relaxed);
    }

    /// The last takes it in flight - its seq the next, the flushes woken -
    /// and has its task go on to create it.
    unsafe fn dec(&self) {
        let fs = &*self.fs;
        // while ours keeps it: after the put the task may free it
        self.io_ref_put.wake();
        let v = self.io_refs.fetch_sub(1, Ordering::AcqRel);
        assert!(v > 0, "stripe {} io ref put with none held", self.idx.load(Ordering::Relaxed));
        if v != 1 {
            return;
        }

        // Every bucket is back: the data is all in. This is the filling ->
        // in_flight transition, after which the stripe completes without
        // needing anything from a writer; seq is the commit-ready marker
        // fs_ec_flush_outstanding() waits on.
        self.state.store(State::in_flight as u32, Ordering::Relaxed);
        self.seq.store(fs.ec.stripe_new_seq.fetch_add(1, Ordering::Relaxed) as u64 + 1, Ordering::Release);
        fs.ec.new_stripes_changed.wake();
        self.io_ref_put.wake();
        self.in_flight_ref.take().expect("the io refs' ref on its in flight, put once").put(());
    }
}

impl Internal {
    /// Open, on @devs, at @watermark: its keys zeroed, for new_stripe_key().
    fn new(devs: DevsMask, watermark: Watermark) -> impl PinInit<Self> {
        pin_init!(Internal {
            write:               None,
            task:                None,
            maker:               None,
            devs,
            watermark,
            allocated:           false,
            blocks:              Default::default(),
            res:                 DiskReserved::default(),
            buckets:             ArrayVec::new(),
            new_stripe           <- StripeKey::empty(),
            new_buf:             None,
            parity_buf:          None,
            slot_claim:          None,
            reuse:               None,
        })
    }

    /// Its buffers, both or neither: the parity's, and its data blocks',
    /// empty - each block's is made as a writer claims it, or carried in.
    pub(crate) fn make_bufs(&mut self, fs: &Fs, wait: MemWait) -> Result<(), BchError> {
        let s = self.new_stripe.stripe();
        let sectors = s.v().sectors.get().into();
        let parity = StripeBuf::new(fs, s, parity_blocks(s), 0, sectors, wait)?;
        self.new_buf = Some(StripeBuf::new(fs, s, 0, 0, sectors, MemWait::Never)?);
        self.parity_buf = Some(parity);
        Ok(())
    }

    pub(crate) fn nr_data(&self) -> u32 {
        self.new_stripe.stripe().v().nr_data()
    }

    pub(crate) fn io_ref(&self) -> IoRef {
        self.maker.as_ref().expect("an open stripe has its maker's io ref").borrow().get()
    }

    /// Its blocks that have one: a bucket, or the old stripe's in place.
    pub(crate) fn gotten(&self) -> StripeBlockMask {
        let mut m = StripeBlockMask::default();
        for (i, b) in self.blocks.iter().enumerate() {
            if b.gotten() {
                m.set(i);
            }
        }
        m
    }

    /// The old stripe's blocks it carries forward, by new block: block i is
    /// the old stripe's old_block_map()[i].
    pub(crate) fn old_block_map(&self) -> ArrayVec<u8, MAX_BLOCKS> {
        self.blocks.iter().map_while(Slot::old).collect()
    }

    /// Its parity's disk reservation: the stripe's sectors for each parity
    /// block, which a full stripe's data was reserved without.
    pub(crate) fn reserve_parity(&mut self, fs: &Fs, flags: ReservationFlags) -> Result<(), BchError> {
        let v = self.new_stripe.stripe().v();
        let (sectors, nr_parity) = (v.sectors.get().into(), v.nr_redundant.into());
        self.res.add(fs, sectors, nr_parity, flags)
    }

    /// Its blocks' buckets into ec.stripes_new_buckets, for reconcile to
    /// leave alone while it's made: none of them, on an error.
    pub(crate) fn buckets_add(&mut self, fs: &Fs) -> Result<(), BchError> {
        let nr = self.new_stripe.stripe().v().nr_blocks.into();

        for b in self.blocks[..nr].iter().filter_map(Slot::bucket) {
            let id = b.id();
            let bucket = bucket_to_u64(pos(id.dev().into(), id.bucket()));

            let inserted = {
                let _noreclaim = MemallocFlags::noreclaim();
                fs.ec.stripes_new_buckets.insert_new(bucket)
            };
            match inserted {
                Ok(Ok(())) => self.buckets.push(bucket),
                Ok(Err(_)) => panic!("bucket {}:{} in two stripes being made", id.dev(), id.bucket()),
                Err(AllocError) => {
                    self.buckets_del(fs);
                    return fs.throw(Errcode::ENOMEM_stripe_new_bucket);
                }
            }
        }
        Ok(())
    }

    /// buckets_add()'s buckets out.
    fn buckets_del(&mut self, fs: &Fs) {
        for b in self.buckets.drain(..) {
            fs.ec.stripes_new_buckets.remove(&b);
        }
    }
}

impl StripeNew {
    /// What it holds of the filesystem's given back: its blocks' buckets,
    /// its disk reservation, its buckets in the new stripes' bucket table,
    /// its slot claim and old stripe - stripe_repair_rebuild_abort() -
    /// and a repair's writes, done. By its
    /// task's teardown, before it's out of new_stripes - its memory goes in
    /// the task's done, after its write ref, which going read-only waits on -
    /// and by its drop, for one discarded.
    pub(crate) fn release(&self) {
        let fs = &*self.fs;
        let mut s = self.lock();

        // out of the table before they're closed: a bucket nothing was
        // written to is free once it is, and can be had by the next stripe
        s.buckets_del(fs);
        s.blocks = Default::default();
        s.res.put(fs);

        if let Some(claim) = s.slot_claim.take() {
            claim.put(fs);
        }
        if let Some(r) = s.reuse.take() {
            r.put(fs);
        }
        drop(s.write.take());
    }
}

#[pinned_drop]
impl PinnedDrop for StripeNew {
    /// release()d, if teardown hasn't; its buffers go with it.
    fn drop(self: Pin<&mut Self>) {
        assert!(self.lock().maker.is_none(), "stripe {} freed holding its maker's io ref",
                self.idx.load(Ordering::Relaxed));
        self.release();
    }
}

/// @b, never launched, freed: a repair's rebuild that failed, or a head's
/// stripe at shutdown. Only its own io ref is held - no writer has a block -
/// and its task, never started, goes with the box.
pub(crate) fn discard(b: StripeNewBox) {
    let task = b.lock().task.take();
    assert!(task.is_some(), "discarding stripe {} with its task started", b.idx.load(Ordering::Relaxed));
    // given up without its put: never launched, it's not taken in flight
    b.lock().maker.take().expect("discarding a stripe handed on").leak();
    let v = b.io_refs.swap(0, Ordering::Relaxed);
    assert_eq!(v, 1, "discarding stripe {} with writers' io refs", b.idx.load(Ordering::Relaxed));
    b.in_flight_ref.take().expect("the io refs' ref on its in flight").put(());
    drop(b);
}

pub(crate) fn new_stripes_take(fs: &Fs, p: NonNull<StripeNew>) -> StripeNewBox {
    fs.ec.new_stripes.lock().take(p)
}

// ── Its writers' ───────────────────────────────────────────────────────────

impl OpenBucketRef {
    /// The stripe being made it's a block of, if a writer's claimed it for
    /// one.
    pub fn stripe(&self) -> Option<&StripeNew> {
        let s = self.ec.load(Ordering::Relaxed);
        // SAFETY: its ->ec holds an io ref on the stripe while it's open,
        // which it is while it's borrowed
        (!s.is_null()).then(|| unsafe { &*s })
    }
}

impl StripeNew {
    /// Whether it has a block on device @dev - or had: BlockDevs.
    pub(crate) fn has_dev(&self, dev: u32) -> bool {
        self.internal.block_devs.get().test(dev as usize)
    }
}

/// Where @wp's writes go in its stripe's buffer - its free space in its block -
/// if one of its open buckets is a block of a stripe being made.
pub(crate) fn writepoint_ec_buf(fs: &Fs, wp: &WritePointLocked) -> Option<NonNull<[u8]>> {
    // the write point's pins, which its lock keeps
    let (ob, s) = wp.ptrs.iter(fs).find_map(|ob| Some((ob, ob.into_ref().stripe()?)))?;

    let offset = u32::from(ob.ca().mi.get().bucket_size) - ob.sectors_free.get();
    let mut s = s.lock();
    let buf = s.new_buf.as_mut().expect("a stripe with blocks claimed has its buffer");
    // its writer's to write, at its write point's free space
    Some(NonNull::from(&mut buf.block_mut(usize::from(ob.ec_idx.get()))[(offset as usize) << 9..]))
}


// ── Waiting for them ─────────────────────────────────────────────────────

impl Fs {
    /// Sleep until @done, checked with new_stripes locked - so not in the
    /// sleep's state, as the lock may sleep.
    fn new_stripes_wait(&self, mut done: impl FnMut(&[StripeNewBox]) -> bool) {
        loop {
            let seen = self.ec.new_stripes_changed.snapshot();
            if done(&self.ec.new_stripes.lock()) {
                return;
            }
            let Ok(()) = self.ec.new_stripes_changed.wait(seen, Sleep::UNINTERRUPTIBLE);
        }
    }
}

impl Fs {
    /// Wait for every stripe being made to be done with.
    pub fn ec_flush(&self) {
        self.new_stripes_wait(|v| v.is_empty())
    }

    /// Wait for every stripe that had gone in flight - its io refs drained,
    /// its seq assigned - when we were called to finish committing. Those
    /// still filling (seq 0) are skipped: they either complete after us, a
    /// later seq, or get cancelled via their io refs, which we shouldn't
    /// block on from under state_lock - the caller's own teardown
    /// (stripe_heads_stop(), say) cancels them before this.
    pub fn ec_flush_outstanding(&self) {
        let wait_seq = self.ec.stripe_new_seq.load(Ordering::Relaxed) as u64;
        self.new_stripes_wait(|v| !v.iter().any(|s| {
            let seq = s.seq.load(Ordering::Acquire);
            seq != 0 && seq <= wait_seq
        }))
    }
}

/// A held stripe's room let go, the stripe never handed on: the flushes
/// woken, as one waiting for new_stripes to empty waits on that room too.
pub(crate) fn release_held(fs: &Fs) {
    fs.ec.new_stripes.lock().release();
    fs.ec.new_stripes_changed.wake();
}

/// @b, a held stripe never handed on, freed and its room let go: a head's,
/// taken from it at shutdown, or a repair's rebuild that failed.
pub(crate) fn discard_held(fs: &Fs, b: StripeNewBox) {
    discard(b);
    release_held(fs);
}

// ── To text ──────────────────────────────────────────────────────────────

/// @s: its key, its blocks, and how long it's been being made. Blocks are
/// listed when handed out, not when full, so per claimed block: is its bucket
/// still checked out, and how much room is left?
#[cold]
pub(crate) fn new_stripe_to_text(out: &mut Printbuf, fs: &Fs, s: &StripeNew) {
    let i = s.lock();
    let v = i.new_stripe.stripe().v();
    prt!(out, "\tidx {} blocks {}+{} allocated {} ref {} {} {} obs",
         i.new_stripe.idx(), v.nr_data(), v.nr_redundant,
         i.blocks[..v.nr_data() as usize].iter().filter(|b| b.allocated()).count(),
         s.io_refs.load(Ordering::Relaxed), i.watermark, s.state());

    for b in i.blocks[..usize::from(v.nr_blocks)].iter().filter(|b| b.gotten()) {
        prt!(out, " {}", b.bucket().map_or(0, |ob| ob.idx().get()));

        let Slot::Bucket(StripeBlock::Claimed(ob)) = b else { continue };
        let bucket_size = u32::from(ob.ca().mi.get().bucket_size);
        prt!(out, "(pin {} {}/{})", ob.pin.load(Ordering::Relaxed), bucket_size - ob.sectors_free.get(), bucket_size);
    }

    // the blocks each buffer has memory for: what the stripe holds of the
    // stripe buffer limit
    let bufs = |out: &mut Printbuf, name: &str, buf: Option<&StripeBuf>| {
        let Some(buf) = buf else { return };
        prt!(out, " {name}");
        for i in (0..usize::from(v.nr_blocks)).filter(|&i| buf.has(i)) {
            prt!(out, " {i}");
        }
    };
    bufs(out, "bufs:", i.new_buf.as_deref());
    bufs(out, "parity:", i.parity_buf.as_deref());
    // launched, its task took the parity's (stripe_task()) - made before it's
    // launched, unless the stripe was cancelled
    if i.parity_buf.is_none() && i.task.is_none() && s.err.load().is_none() {
        prt!(out, " parity (task's):");
        for b in blocks_in(parity_blocks(i.new_stripe.stripe())) {
            prt!(out, " {b}");
        }
    }
    bufs(out, "reuse:", i.reuse.as_ref().and_then(|r| r.buf.as_deref()));
    out.newline();
    prt!(out, "{}\n", i.new_stripe.stripe().to_text(fs));
    prt!(out, "age:\t{}\n", Nsecs(local_clock() - s.start_time));
}

impl Fs {
    /// Stripe buffer memory, the stripe heads, and the stripes being made.
    #[cold]
    pub fn new_stripes_to_text(&self, out: &mut Printbuf) {
        let (in_use, limit) = self.stripe_buf_mem();
        prt!(out, "stripe buf memory: {}/{}\n", HumanReadable(in_use as u64), HumanReadable(limit as u64));

        crate::data::ec::head::stripe_heads_to_text(out, self);

        prt!(out, "in flight:\n");
        for s in self.ec.new_stripes.lock().iter().filter(|s| s.state() != State::open) {
            new_stripe_to_text(out, self, s);
        }
    }
}
