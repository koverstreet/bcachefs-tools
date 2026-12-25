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

//! Stripes being made (StripeNew): staged by a stripe head (head.rs) or a
//! repair's rebuild (repair.rs), filled by writers, created by its task
//! (stripe_new_tasks.rs). Buckets: stripe_new_blocks.rs; reusing an old
//! stripe: stripe_new_reuse.rs.
//!
//! Ownership: boxed and pinned, since writers' open buckets and the task point
//! into it. Its maker owns it while it's open, then ec.new_stripes until the
//! task is done; new_stripes keeps room for every held stripe, so handing one
//! on can't fail. It holds its slot, its old stripe and its buckets' entries
//! in stripes_new_buckets until freed.
//!
//! States: open (being staged, handing blocks to writers), filling (handed on
//! by set_pending(), writers still writing), in_flight (all buckets back; the
//! task creates it).
//!
//! A block's bucket is held by a pin until a writer claims it, then by the
//! bucket's ->ec, which keeps it open past the writer's put.
//!
//! Io refs: one per claimed block, put on the bucket's close, plus the
//! maker's, put by fill(). The last put takes it in flight immediately -
//! seq assigned, flushes woken - since a flush must see it as soon as its
//! writers are done, not when the task next runs.
//!
//! The task is made with it, in its box, so starting it can't fail. It folds
//! each new data block into parity as it's written, and a reused stripe's
//! carried blocks once a subtask has read them; then it creates the stripe
//! and tears it down. Its done frees the stripe. Its borrow
//! of the filesystem is sound because every await resumes on stripe_create_wq:
//! going read-only waits for new_stripes to empty and for the task's write
//! ref, and destroying the workqueue drains the task.
//!
//! Locking: the atomics (io refs, seq, err, idx) and state are anyone's; Internal
//! is under the stripe's lock. The head stages it and claims blocks under its
//! own lock and the stripe's; writers take it briefly for their buffer; the
//! task never holds it across an await, so it works on what it takes out into
//! Working.
//!
//! Lock order: write point, head, btree locks, stripe - staged inside a
//! transaction but never held across its begin. new_stripes before stripe.

use crate::alloc::buckets::bucket_to_u64;
use crate::alloc::capacity::{DiskReserved, ReservationFlags};
use crate::alloc::foreground::{EcOpenBucket, OpenBucket, OpenBucketRef, Watermark};
use crate::btree::bkey::{pos, BkeyV};
use crate::alloc::write_point::WritePointLocked;
use crate::data::ec::head::EcStripeNewState as State;
use crate::init::dev::DevsMask;
use crate::data::ec::buf::{MemWait, StripeBuf};
use crate::data::ec::open::StripeClaim;
use crate::data::ec::stripe::{shape, StripeBlockMask, StripeKey, MAX_BLOCKS};
use crate::data::ec::stripe_new_blocks::new_stripe_key;
use crate::data::ec::stripe_new_reuse::{OldBuf, Reuse};
use crate::data::ec::stripe_new_tasks::{stripe_task, StripeDone};
use crate::data::moving::MovingIo;
use crate::errcode::{Errcode, BchError, AtomicError};
use crate::fs::Fs;
use crate::locking::{ExclusiveGuard, Locked, MemallocFlags, Mutex};
use crate::util::alloc::{AllocError, KBox, Vec};
use crate::util::backref::BackRef;
use crate::util::futex::EventCount;
use crate::util::gather::{Gather, GatherRef};
use crate::util::projections::Volatile;
use crate::util::refcount::{RefGuard, RefSlot, Refcount};
use crate::os::time::{Instant, Local};
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Spawn, TaskBox, TaskRef, TaskSlot};
use crate::util::{HumanReadable, Printbuf};
use crate::{new_lock, prt};
use crate::data_structures::array_vec::ArrayVec;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};
use cstruct_macros::Publish;

#[pin_data(PinnedDrop)]
pub struct StripeNew {
    fs:                   BackRef<Fs>,
    /* seq is only assigned once the refs are gone, so it can't give an age */
    start_time:           Instant<Local>,
    /// For what can't take its lock: an open bucket's to_text, under spinlocks
    pub(crate) idx:                  AtomicU64,
    pub(crate) redundancy:           u8,

    io_refs:              AtomicI32,
    /// Before @in_flight: a Gather's drop waits for its refs
    in_flight_ref:        RefSlot<GatherRef<'static, (), waiter::Async>>,
    #[pin]
    pub(crate) in_flight:            Gather<(), waiter::Async>,
    seq:                  AtomicU64,
    /// Why it's cancelled: the first error
    pub(crate) err:       AtomicError,
    state:                Volatile<State>,
    /// Woken by each io ref put, and by the old stripe's subtask when it's done
    pub(crate) progress:             EventCount,

    #[pin]
    internal:             Locked<Mutex, Internal, BlockDevs>,
}

/// For stopping a device, under the allocator's spinlocks. Never cleared:
/// a stale bit only makes a stop drop a bucket it needn't have.
#[repr(C)]
#[derive(::pin_init::Zeroable, Publish)]
pub(crate) struct BlockDevs {
    pub(crate) block_devs: DevsMask,
}

impl BlockDevsMut {
    pub(crate) fn add(&self, dev: u32) {
        let mut devs = self.block_devs.get();
        devs.set(dev as usize, true);
        self.block_devs.set(devs);
    }
}

pub(crate) type InternalGuard<'a> = ExclusiveGuard<'a, Mutex, Internal, BlockDevs>;

/// A pin on a block's bucket, or once a writer's claimed it, the bucket's ->ec.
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

/// The old stripe's blocks are a prefix, in order, so old_block_map() is the
/// slots up to the first that isn't one.
#[derive(Default)]
pub(crate) enum Slot {
    #[default]
    Empty,
    Bucket(StripeBlock),
    /// Block @old of the old stripe, in place
    Carried { old: u8 },
    /// Block @old of the old stripe, moved to a new bucket; never a writer's
    Moving { old: u8, bucket: Option<StripeBlock> },
}

impl Slot {
    pub(crate) fn gotten(&self) -> bool {
        !matches!(self, Slot::Empty | Slot::Moving { bucket: None, .. })
    }

    /// Not a writer's to be given
    pub(crate) fn allocated(&self) -> bool {
        matches!(self, Slot::Bucket(StripeBlock::Claimed(_)) | Slot::Carried { .. } | Slot::Moving { .. })
    }

    pub(crate) fn moving(&self) -> bool {
        matches!(self, Slot::Moving { .. })
    }

    pub(crate) fn bucket(&self) -> Option<&StripeBlock> {
        match self {
            Slot::Bucket(b) | Slot::Moving { bucket: Some(b), .. } => Some(b),
            _ => None,
        }
    }

    pub(crate) fn old(&self) -> Option<u8> {
        match *self {
            Slot::Carried { old } | Slot::Moving { old, .. } => Some(old),
            _ => None,
        }
    }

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
    /// A repair's writes, in its moving context
    pub(crate) write:                Option<MovingIo>,
    /// Until it's started
    task:                 Option<TaskRef>,
    /// Put by fill()
    maker:                Option<IoRef>,

    pub(crate) devs:      DevsMask,
    pub(crate) watermark: Watermark,

    pub(crate) allocated:           bool,

    pub(crate) blocks:           [Slot; MAX_BLOCKS],
    /// The parity's
    pub(crate) res:              DiskReserved,

    /// In ec.stripes_new_buckets
    buckets:                     ArrayVec<u64, MAX_BLOCKS>,

    pub(crate) new_stripe:       StripeKey,
    pub(crate) new_buf:          Option<KBox<StripeBuf>>,
    /// The task's, once it's started
    pub(crate) parity_buf:       Option<KBox<StripeBuf>>,
    pub(crate) slot_claim:       Option<StripeClaim>,

    pub(crate) reuse:            Option<KBox<Reuse>>,
    /// The carried blocks, read and in their new slots: handed over by the old
    /// stripe's subtask, for the task to fold in
    pub(crate) carried:          Option<KBox<StripeBuf>>,
}

/// 'static: stripe_create_wq is the filesystem's, and destroying it drains the
/// task.
pub(crate) type StripeNewBox = TaskBox<'static, StripeNew>;

/// Room is kept for every stripe held by its maker, so handing one on can't
/// fail: capacity >= len + @held.
pub struct NewStripes {
    v:          Vec<StripeNewBox>,
    held:       usize,
}

impl NewStripes {
    pub(crate) fn new() -> Self {
        NewStripes { v: Vec::new(), held: 0 }
    }

    pub(crate) fn reserve(&mut self) -> Result<(), AllocError> {
        self.v.reserve(self.held + 1)?;
        self.held += 1;
        Ok(())
    }

    pub(crate) fn release(&mut self) {
        self.held = self.held.checked_sub(1).expect("a held stripe, room kept for it");
    }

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
    /// Open, with its task made; its one io ref is its maker's.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn alloc(fs: &Fs, devs: DevsMask, watermark: Watermark, disk_label: u32, algorithm: u32,
             nr_data: u32, nr_parity: u32, blocksize: u32) -> Result<StripeNewBox, BchError> {
        let init = pin_init!(StripeNew {
            fs:         unsafe { BackRef::new(fs) },
            start_time: Instant::now(),
            idx:        AtomicU64::new(0),
            redundancy: nr_parity as u8,
            io_refs:    AtomicI32::new(0),
            in_flight_ref: RefSlot::new(),
            in_flight   <- Gather::new(),
            seq:        AtomicU64::new(0),
            err:        AtomicError::new(),
            state:      Volatile::new(State::open),
            progress:   EventCount::new(),
            internal    <- new_lock!(<- Internal::new(devs, watermark), ::pin_init::zeroed(), "stripe_new.internal"),
        }? BchError);

        let b = TaskSlot::alloc::<_, BchError>(init)?
            .init_held::<StripeDone>(|s| (Spawn::Queue(&s.fs.ec.stripe_create_wq), s.fs.tasks()),
                                     async |s: &StripeNew| stripe_task(s.fs_ref(), s).await)?;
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

    pub(crate) fn fs_ref(&self) -> &BackRef<Fs> {
        &self.fs
    }

    /// Never held across an await: the task resumes on any worker.
    pub(crate) fn lock(&self) -> InternalGuard<'_> {
        self.internal.lock()
    }

    fn state(&self) -> State {
        self.state.get()
    }

    pub(crate) fn in_flight(&self) -> bool {
        self.state() == State::in_flight
    }

    /// From here on, writers may have it.
    pub(crate) fn launch(&self, s: &mut Internal) {
        if let Some(t) = s.task.take() {
            self.idx.store(s.new_stripe.idx(), Ordering::Relaxed);
            unsafe { t.start() };
        }
    }

    /// The maker's last touch of it. @_v: new_stripes locked, so its task -
    /// which takes it out of them to free it - can't before we're done.
    pub(crate) fn fill(&self, _v: &NewStripes) {
        self.state.set(State::filling);
        let maker = {
            let mut i = self.lock();
            self.launch(&mut i);
            i.maker.take().expect("a stripe handed on twice")
        };
        drop(maker);
    }
}

pub(crate) type IoRef = RefGuard<StripeNew>;

// The last dec() puts the io refs' ref on @in_flight, its last touch: the task
// may free the stripe while dec()'s &self is still on the stack, as
// Gather::put()'s is.
unsafe impl Refcount for StripeNew {
    type Target = Self;

    fn target(&self) -> &Self {
        self
    }

    unsafe fn inc(&self) {
        self.io_refs.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn dec(&self) {
        let fs = &*self.fs;
        // before the put: after it the task may free it
        self.progress.wake();
        let v = self.io_refs.fetch_sub(1, Ordering::AcqRel);
        assert!(v > 0, "stripe {} io ref put with none held", self.idx.load(Ordering::Relaxed));
        if v != 1 {
            return;
        }

        // seq is what ec_flush_outstanding() waits on
        self.state.set(State::in_flight);
        self.seq.store(fs.ec.stripe_new_seq.fetch_add(1, Ordering::Relaxed) as u64 + 1, Ordering::Release);
        fs.ec.new_stripes_changed.wake();
        self.progress.wake();
        self.in_flight_ref.take().expect("the io refs' ref on its in flight, put once").put(());
    }
}

impl Internal {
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
            carried:             None,
        })
    }

    /// All or none: the parity's; the data blocks', empty - each block's is
    /// made as a writer claims it; and a reused stripe's carried blocks', for
    /// the task to read, unless a repair has read them already. Made once the
    /// stripe's allocated: its shape is final.
    pub(crate) fn make_bufs(&mut self, fs: &Fs) -> Result<(), BchError> {
        let s = self.new_stripe.stripe();
        let sectors = s.v().sectors.get().into();
        let parity = StripeBuf::new(fs, s, shape(s).parity(), 0, sectors, MemWait::Building)?;
        let new_buf = StripeBuf::new(fs, s, StripeBlockMask::ZERO, 0, sectors, MemWait::Never)?;

        let carried = self.old_blocks();
        if let Some(r) = self.reuse.as_mut().filter(|r| r.buf.is_none()) {
            let old = r.stripe.stripe();
            r.buf = Some(OldBuf::ToRead(StripeBuf::new(fs, old, carried, 0, old.v().sectors.get().into(),
                                                       MemWait::Building)?));
        }
        self.new_buf = Some(new_buf);
        self.parity_buf = Some(parity);
        Ok(())
    }

    pub(crate) fn nr_data(&self) -> u32 {
        self.new_stripe.stripe().v().nr_data()
    }

    pub(crate) fn io_ref(&self) -> IoRef {
        self.maker.as_ref().expect("an open stripe has its maker's io ref").borrow().get()
    }

    pub(crate) fn gotten(&self) -> StripeBlockMask {
        self.blocks.iter().enumerate().filter(|(_, b)| b.gotten()).map(|(i, _)| i).collect()
    }

    /// Block i is the old stripe's old_block_map()[i].
    pub(crate) fn old_block_map(&self) -> ArrayVec<u8, MAX_BLOCKS> {
        self.blocks.iter().map_while(Slot::old).collect()
    }

    /// The old stripe's blocks it carries, as a mask of the old stripe's.
    pub(crate) fn old_blocks(&self) -> StripeBlockMask {
        self.old_block_map().iter().map(|&b| usize::from(b)).collect()
    }

    /// @nr of its blocks' sectors.
    pub(crate) fn reserve_blocks(&mut self, fs: &Fs, nr: u32, flags: ReservationFlags) -> Result<(), BchError> {
        let sectors = self.new_stripe.stripe().v().sectors.get().into();
        self.res.add(fs, sectors, nr, flags)
    }

    /// For reconcile to leave alone while it's made. None of them on error.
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

    fn buckets_del(&mut self, fs: &Fs) {
        for b in self.buckets.drain(..) {
            fs.ec.stripes_new_buckets.remove(&b);
        }
    }
}

impl StripeNew {
    /// What it holds of the filesystem's given back: by its task's teardown,
    /// while it's still in new_stripes, which going read-only waits on - or
    /// by its drop, for one discarded.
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
    fn drop(self: Pin<&mut Self>) {
        assert!(self.lock().maker.is_none(), "stripe {} freed holding its maker's io ref",
                self.idx.load(Ordering::Relaxed));
        self.release();
    }
}

/// @b, never launched: no writer has a block, and its task goes with the box.
pub(crate) fn discard(b: StripeNewBox) {
    let task = b.lock().task.take();
    assert!(task.is_some(), "discarding stripe {} with its task started", b.idx.load(Ordering::Relaxed));
    // leaked, not put: never launched, it mustn't go in flight
    b.lock().maker.take().expect("discarding a stripe handed on").leak();
    let v = b.io_refs.swap(0, Ordering::Relaxed);
    assert_eq!(v, 1, "discarding stripe {} with writers' io refs", b.idx.load(Ordering::Relaxed));
    b.in_flight_ref.take().expect("the io refs' ref on its in flight").put(());
    drop(b);
}

pub(crate) fn new_stripes_take(fs: &Fs, p: NonNull<StripeNew>) -> StripeNewBox {
    fs.ec.new_stripes.lock().take(p)
}

impl OpenBucketRef {
    pub fn stripe(&self) -> Option<&StripeNew> {
        let s = self.ec.load(Ordering::Relaxed);
        // ->ec holds an io ref on the stripe while the bucket's open
        (!s.is_null()).then(|| unsafe { &*s })
    }
}

impl StripeNew {
    /// Or had: see BlockDevs.
    pub(crate) fn has_dev(&self, dev: u32) -> bool {
        self.internal.block_devs.get().test(dev as usize)
    }
}

/// Where @wp's writes go in its stripe's buffer, if one of its open buckets is
/// a block of a stripe being made.
pub(crate) fn writepoint_ec_buf(fs: &Fs, wp: &WritePointLocked) -> Option<NonNull<[u8]>> {
    let (ob, s) = wp.ptrs.iter().map(|i| i.get(fs)).find_map(|ob| Some((ob, ob.into_ref().stripe()?)))?;

    let offset = u32::from(ob.ca().mi.bucket_size()) - ob.sectors_free.get();
    let mut s = s.lock();
    let buf = s.new_buf.as_mut().expect("a stripe with blocks claimed has its buffer");
    Some(NonNull::from(&mut buf.block_mut(usize::from(ob.ec_idx.get()))[(offset as usize) << 9..]))
}


impl Fs {
    /// @done is checked with new_stripes locked, so not in the sleep's state:
    /// the lock may sleep.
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
    pub fn ec_flush(&self) {
        self.new_stripes_wait(|v| v.is_empty())
    }

    /// Wait for the stripes in flight when we were called. Those still filling
    /// (seq 0) are skipped: waiting on their writers from under state_lock
    /// could deadlock, and the caller's teardown cancels them first.
    pub fn ec_flush_outstanding(&self) {
        let wait_seq = self.ec.stripe_new_seq.load(Ordering::Relaxed) as u64;
        self.new_stripes_wait(|v| !v.iter().any(|s| {
            let seq = s.seq.load(Ordering::Acquire);
            seq != 0 && seq <= wait_seq
        }))
    }

    /// Until stripe @idx isn't open: its holder - what's making or repairing
    /// it - is done with it.
    pub fn stripe_wait_closed(&self, idx: u64) {
        self.new_stripes_wait(|_| !self.stripe_is_open(idx))
    }
}

/// The flushes woken: one waiting for new_stripes to empty waits on held room
/// too.
pub(crate) fn release_held(fs: &Fs) {
    fs.ec.new_stripes.lock().release();
    fs.ec.new_stripes_changed.wake();
}

pub(crate) fn discard_held(fs: &Fs, b: StripeNewBox) {
    discard(b);
    release_held(fs);
}

/// Blocks are listed when handed out, not when full, so per claimed block: is
/// its bucket still checked out, and how much room is left?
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
        let bucket_size = u32::from(ob.ca().mi.bucket_size());
        prt!(out, "(pin {} {}/{})", ob.pin.load(Ordering::Relaxed), bucket_size - ob.sectors_free.get(), bucket_size);
    }

    // what the stripe holds of the stripe buffer limit
    let bufs = |out: &mut Printbuf, name: &str, buf: Option<&StripeBuf>| {
        let Some(buf) = buf else { return };
        prt!(out, " {name}");
        for i in (0..usize::from(v.nr_blocks)).filter(|&i| buf.has(i)) {
            prt!(out, " {i}");
        }
    };
    bufs(out, "bufs:", i.new_buf.as_deref());
    bufs(out, "parity:", i.parity_buf.as_deref());
    // launched, its task has the parity
    if i.parity_buf.is_none() && i.task.is_none() && s.err.load().is_none() {
        prt!(out, " parity (task's):");
        for b in shape(i.new_stripe.stripe()).parity().iter_ones() {
            prt!(out, " {b}");
        }
    }
    bufs(out, "reuse:", i.reuse.as_ref().and_then(|r| r.buf.as_ref()).map(OldBuf::buf));
    bufs(out, "carried:", i.carried.as_deref());
    out.newline();
    prt!(out, "{}\n", i.new_stripe.stripe().to_text(fs));
    prt!(out, "age:\t{}\n", s.start_time.elapsed());
}

impl Fs {
    /// Stripe buffer memory, the stripe heads, and the stripes being made.
    #[cold]
    pub fn new_stripes_to_text(&self, out: &mut Printbuf) {
        let (in_use, limit) = self.stripe_buf_mem();
        prt!(out, "stripe buf memory: {}/{}\n", HumanReadable(in_use as u64), HumanReadable(limit as u64));
        prt!(out, "stripes being written: {}\n", HumanReadable(self.ec.stripe_buf_building.used() as u64));

        crate::data::ec::head::stripe_heads_to_text(out, self);

        prt!(out, "in flight:\n");
        for s in self.ec.new_stripes.lock().iter().filter(|s| s.state() != State::open) {
            new_stripe_to_text(out, self, s);
        }
    }
}
