// SPDX-License-Identifier: GPL-2.0

//! A bio's owners. Each owns a T with a bio in it - HasBio: the T is found
//! from its bio by its offset.
//!
//! - BioBox<T>: a T from a BioSet<T>'s pool - or, from BioBox::new_in(), a T
//!   from a pool, or kmalloc(). Dropped, it's freed to where it came from.
//! - TaskSlot::exclusive_bio_in(): a T that's a task's home.
//!
//! They deref to the T, and change it through Pin<&mut T>: a T may have
//! pinned fields of its own.
//!
//! A T is made around its bio: the bioset, or BioBox::new(), puts the bio
//! where it goes - bio_init() - then the caller's initializer does the rest of
//! the T - its bio field from BioInPlace::init(), or init_from(), which fills
//! its bvecs with what the bio's to own.
//!
//! A box submitted to a Gather (BioBox::submit_gathered()) is given up to its
//! IO, and its endio has it back from the bio - its allocator beside it, in
//! its WithAlloc - drops it, then puts what its T makes of the IO's status
//! (Gathered) to the gather.

use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::future::Future;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::NonNull;

use pin_init::{pin_data, pin_init, PinInit};

use core::task::{ready, Context, Poll};

use super::{bio_of, of_bio, AtEnd, Bio, BioData, BioField, BioHead, BioOwner, BioOwns, BioRange, BioSubmit,
            BioVecs, Data, HasBio, VecsAt};
use crate::util::gather::{Fold, GatherRef, Width};
use crate::util::task::{waiter, Completion, Exclusive, Resumable, TaskSlot, Waiter};
use crate::c;
use crate::data_structures::dst_vec::DstVec;
use crate::errcode::{BchError, Errcode};
use crate::os::blkdev::BlockDevice;
use crate::util::alloc::{Frees, init_at, Alloc, AllocError, AllocTag, Allocator, Kmalloc, WithAlloc};
use crate::util::late::LateInit;
use crate::util::mempool::Mempool;

/// Where a bio goes in what it's in, and what it's made with, for that one's
/// initializer: the bio's field's makes it - bio_init() - so a bio is made
/// only once its field is, and dropped by pin-init as any field is. 'a is as
/// long as it may borrow from what it's made of - a clone's source - and as
/// long as its box may live. Invariant, so an initializer can't shorten it.
pub struct BioInPlace<'a> {
    bio:     *mut c::bio,
    nr_vecs: u16,
    opf:     u32,
    bvecs:   BioAlloc,
    _a:      PhantomData<fn(&'a ()) -> &'a ()>,
}

impl BioInPlace<'static> {
    /// A Bio<B> in a struct no bio owner made - a data update's, the tools'
    /// write's - @init's, of what bio_init() makes: room for @nr_vecs bvecs of
    /// its own, past its inline few kmalloc()'s.
    pub fn own<B, E, I>(nr_vecs: u16, opf: u32, init: impl FnOnce(Self) -> I) -> impl PinInit<Bio<B>, E>
    where
        B: BioOwns,
        I: PinInit<Bio<B>, E>,
        E: From<BchError>,
    {
        bio_in(nr_vecs, opf, BioAlloc::KMALLOC, init)
    }

    /// For what's built in it to borrow for 'a: a task's home, which its
    /// task holds.
    ///
    /// # Safety
    /// What it's built into doesn't outlive 'a.
    pub unsafe fn borrowing<'a>(self) -> BioInPlace<'a> {
        let Self { bio, nr_vecs, opf, bvecs, .. } = self;
        BioInPlace { bio, nr_vecs, opf, bvecs, _a: PhantomData }
    }
}

impl<'a> BioInPlace<'a> {
    /// A Bio<B>, its bvecs empty, and B what owns none yet.
    pub fn init<E: From<BchError>, B: BioOwns + Default>(self) -> impl PinInit<Bio<B>, E> {
        self.init_from(|_| Ok(B::default()))
    }

    /// A clone of @src, at @range of its bvecs: they, and the data, the
    /// source's, where they are - borrowed for 'a, as long as its box lives.
    ///
    /// __bio_clone(), which isn't exported - but for its device's half, as a
    /// clone's made for no device and bio_set_dev() associates the blkg, and
    /// the crypt context and integrity payload a source has only once
    /// submitted.
    pub fn clone_of<E: From<BchError>>(self, src: &BioHead, range: BioRange<'a>) -> impl PinInit<Bio, E> {
        self.init_from(move |b| {
            let table = range.data;
            b.data.at = VecsAt::Borrowed(NonNull::from(table));
            let (b, s) = (&mut b.bio.0, &src.0);
            assert!(b.bi_bdev.is_null(), "a clone made for a device: it's its submit's");
            b.bi_flags |= 1 << c::BIO_CLONED;
            b.bi_ioprio = s.bi_ioprio;
            clone_hints(b, s);
            b.bi_iter = range.pos();
            bi_io_vec!(clone b, s);
            bi_io_vec!(b) = table.vecs.as_ptr().cast_mut();
            Ok(Data)
        })
    }

    /// A Bio<B>, and what it owns made by @owns from the bio: its bvecs
    /// filled - room for them made already - or, failing, nothing in them.
    /// Fails as bio_init() does, or @owns: the bio dropped, if it was made.
    pub fn init_from<E, B>(self, owns: impl FnOnce(&mut Bio) -> Result<B, E>) -> impl PinInit<Bio<B>, E>
    where
        E: From<BchError>,
        B: BioOwns,
    {
        let Self { bio, nr_vecs, opf, bvecs, .. } = self;
        // SAFETY: its slot, checked, made there but what it owns
        unsafe {
            ::pin_init::pin_init_from_closure(move |slot: *mut Bio<B>| {
                assert_eq!(slot.cast::<c::bio>(), bio, "BioInPlace: another bio's slot");
                bio_init(slot.cast(), nr_vecs, opf, bvecs)?;
                match owns(&mut *slot.cast::<Bio>()) {
                    Ok(owns) => {
                        (&raw mut (*slot).owns).write(owns);
                        Ok(())
                    }
                    Err(e) => {
                        core::ptr::drop_in_place(slot.cast::<Bio>());
                        Err(e)
                    }
                }
            })
        }
    }
}

/// The rest of __bio_clone()'s copies, as each kernel's struct bio has them;
/// the shim's has none.
#[cfg(kernel)]
fn clone_hints(b: &mut c::bio, s: &c::bio) {
    b.bi_write_hint = s.bi_write_hint;
    #[cfg(linux_ge = "6.16")]
    { b.bi_write_stream = s.bi_write_stream; }
    #[cfg(linux_ge = "6.19")]
    { b.bi_bvec_gap_bit = s.bi_bvec_gap_bit; }
}

#[cfg(not(kernel))]
fn clone_hints(_: &mut c::bio, _: &c::bio) {}

/// A bio in something shared by & - a read bio, which each fragment of its
/// read holds - lent &mut to one holder at a time: lend() hands it out, and
/// its Lent's drop gives it back. Lending twice at once is a bug, and
/// panics.
#[pin_data]
#[repr(C)]
pub struct BioLend<B: BioOwns = Data> {
    lent: AtomicBool,
    #[pin]
    bio:  UnsafeCell<Bio<B>>,
}

// SAFETY: this is what makes a &BioLend's bio writable, so here's the whole
// of it.
//
// A &mut Bio is made through get_mut(), by an owner that has the BioLend
// alone, or through a Lent, and only one Lent is out at a time: lend() takes it
// by an atomic swap of `lent`, Acquire, and the Lent's drop gives it back,
// Release - so one holder's writes happen before the next's, whichever CPU
// each runs on. It's atomic, not a RefCell, because the holders are tasks,
// which run on any CPU: a read's bio is lent, if the read isn't split, to its
// one fragment, whose task holds it through the IO. So the flag never
// actually sees two at once; it says so if that's ever broken.
//
// What's read through & while the bio's lent isn't ordered against the
// holder, so a & reader reads only what the holder doesn't change: the bvecs
// as mapped, and the data through a BioRange - which borrows the bvecs, its
// BioData, and nothing else of the bio - or it's the holder itself, reading
// its own.
unsafe impl<B: BioOwns + Send> Sync for BioLend<B> {}

impl<B: BioOwns> BioLend<B> {
    pub fn new<E>(bio: impl PinInit<Bio<B>, E>) -> impl PinInit<Self, E> {
        let bio = unsafe { ::pin_init::cast_pin_init::<Bio<B>, UnsafeCell<Bio<B>>, E>(bio) };
        ::pin_init::pin_init!(BioLend { lent: AtomicBool::new(false), bio <- bio }? E)
    }

    pub fn lend(&self) -> Lent<'_, B> {
        assert!(!self.lent.swap(true, Acquire), "a bio lent while it's lent already");
        Lent(self)
    }

    pub fn get_mut(&mut self) -> &mut Bio<B> {
        self.bio.get_mut()
    }

    /// For C to make the bio in place: bio_init(), before anything's lent it.
    pub fn as_ptr(&self) -> *mut c::bio {
        self.bio.get().cast()
    }
}

unsafe impl<B: BioOwns> BioField for BioLend<B> {
    type Owns = B;
    const AT: usize = core::mem::offset_of!(BioLend<B>, bio);
}

/// A BioLend's bio, lent: given back as it's dropped.
#[must_use = "dropped, the bio's given back"]
pub struct Lent<'a, B: BioOwns = Data>(&'a BioLend<B>);

impl<B: BioOwns> Lent<'_, B> {
    pub fn bio_mut(&mut self) -> &mut Bio<B> {
        unsafe { &mut *self.0.bio.get() }
    }

    /// For C to change it, through the lend.
    pub fn as_ptr(&mut self) -> *mut c::bio {
        self.0.as_ptr()
    }
}

impl<B: BioOwns> Deref for Lent<'_, B> {
    type Target = Bio<B>;

    fn deref(&self) -> &Bio<B> {
        unsafe { &*self.0.bio.get() }
    }
}

impl<B: BioOwns> Drop for Lent<'_, B> {
    fn drop(&mut self) {
        self.0.lent.store(false, Release);
    }
}

/// A pool of bvecs, BIO_MAX_VECS each: a bioset's bvec_pool.
#[pin_data]
#[repr(transparent)]
#[derive(::pin_init::Zeroable)]
pub struct BvecMempool {
    #[pin]
    pool: Mempool<[c::bio_vec]>,
}

impl BvecMempool {
    /// @min_nr held in reserve: as many as the bios it serves.
    pub fn new(min_nr: usize) -> impl PinInit<Self, BchError> {
        pin_init!(Self {
            pool <- Mempool::with_size(min_nr, Self::element_size()),
        }? BchError)
    }

    fn element_size() -> usize {
        DstVec::<c::bio_vec, u16, BioAlloc>::alloc_size(c::BIO_MAX_VECS as usize)
    }
}

impl LateInit for BvecMempool {
    fn is_made(&self) -> bool {
        LateInit::is_made(&self.pool)
    }
}

impl BvecMempool {
    /// For its bios to take bvecs from: a static's, which outlives them all.
    pub fn alloc(&'static self) -> BioAlloc {
        BioAlloc(Bvecs::Pool(&self.pool))
    }
}

/// Where a bio's bvecs past its inline few come from: a pool that outlives the
/// bio - so made only by a static pool's alloc(), or a set's, unbound().
#[derive(Clone, Copy)]
pub struct BioAlloc(Bvecs);

#[derive(Clone, Copy)]
enum Bvecs {
    Pool(&'static Mempool<[c::bio_vec]>),
    Kmalloc,
}

impl BioAlloc {
    pub(super) const KMALLOC: Self = BioAlloc(Bvecs::Kmalloc);
}

/// What a set's bios are in: its pool, unbound().
pub type SetAlloc<T> = &'static Mempool<T>;

/// A set's pool, for its bios to hold.
///
/// # Safety
/// @pool outlives every bio that takes memory from it.
unsafe fn unbound<T: ?Sized>(pool: &Mempool<T>) -> &'static Mempool<T> {
    unsafe { &*core::ptr::from_ref(pool) }
}

unsafe impl Allocator for BioAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        match self.0 {
            Bvecs::Pool(p) => p.allocate(layout),
            Bvecs::Kmalloc => Kmalloc.allocate(layout),
        }
    }

    unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
        match self.0 {
            Bvecs::Pool(pool) => unsafe { pool.deallocate(p, layout) },
            Bvecs::Kmalloc    => unsafe { Kmalloc.deallocate(p, layout) },
        }
    }
}

unsafe impl Alloc for BioAlloc {
    unsafe fn realloc_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, zeroed: bool,
                             tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
    {
        match self.0 {
            Bvecs::Pool(pool) => unsafe { pool.realloc_tagged(p, old, new, zeroed, tag) },
            Bvecs::Kmalloc    => unsafe { Kmalloc.realloc_tagged(p, old, new, zeroed, tag) },
        }
    }
}

/// Fails as @bvecs does, in the task's memalloc scope, or past BIO_MAX_VECS,
/// as bvec_alloc() does: so a buffer whose bvecs it was made with room for
/// fits.
///
/// # Safety
/// @bio is room for a Bio, not in flight.
unsafe fn bio_init(bio: *mut Bio, nr_vecs: u16, opf: u32, bvecs: BioAlloc) -> Result<(), BchError> {
    let mut vecs = BioVecs::<Data>::new_in(bvecs);
    super::reserve_bvecs(&mut vecs, nr_vecs.into())?;
    unsafe {
        (&raw mut (*bio).data).write(BioData { vecs, at: VecsAt::Own });
        (&raw mut (*bio).bio).write(BioHead(::pin_init::zeroed()));
        let (b, vecs) = (&mut (*bio).bio.0, &mut (*bio).data.vecs);
        crate::os::bio::sys::init(b, opf);
        bi_io_vec!(b) = vecs.as_mut_ptr().cast();
        b.bi_max_vecs = vecs.capacity().min(c::BIO_MAX_VECS as usize) as u16;
    }
    Ok(())
}

// ── BioSet, BioBox ───────────────────────────────────────────────────────

/// A bioset of T's bios: T's from a pool, each a WithAlloc of the pool, their
/// bvecs past their inline few from the set's BvecMempool.
#[pin_data]
pub struct BioSet<T: HasBio> {
    #[pin]
    pool:  Mempool<T>,
    #[pin]
    bvecs: BvecMempool,
}

impl<T: HasBio + 'static> BioSet<T> {
    /// @pool_size bios, with BIO_MAX_VECS bvecs each, held in reserve.
    /// Nothing to undo if it fails.
    pub fn new(pool_size: u32) -> impl PinInit<Self, BchError> {
        pin_init!(Self {
            pool  <- Mempool::with_size(pool_size as usize, size_of::<WithAlloc<T, SetAlloc<T>>>()),
            bvecs <- BvecMempool::new(pool_size as usize),
        }? BchError)
    }

    pub fn reserve_drawn(&self) -> bool {
        self.pool.reserve_drawn()
    }

    /// A T with a bio for @opf, of @nr_vecs bvecs - inline, or the set's - and
    /// its other fields from @init. GFP_KERNEL: NOIO or NOFS is the caller's
    /// memalloc scope's. Fails only if @init does, or past BIO_MAX_VECS or the
    /// set's bvec pool; otherwise it waits on the mempool.
    ///
    /// Which deadlocks, if what it waits for is a bio this task holds from
    /// the set, unsubmitted: one at a time, or a pool as big as how many are
    /// held at once.
    pub fn alloc<'a, E, I>(&self, nr_vecs: u16, opf: u32, init: impl FnOnce(BioInPlace<'a>) -> I)
        -> Result<BioBox<'a, T, SetAlloc<T>>, E>
    where
        I: PinInit<T, E>,
        E: From<BchError>,
    {
        self.alloc_as(nr_vecs, opf, init)
    }

    /// alloc(), of a U laid out as T - T over a buffer of another lifetime, or
    /// mutability: the set's memory is T's size and alignment, its bio at T's
    /// offset, and nothing else of T's.
    pub fn alloc_as<'a, U: HasBio, E, I>(&self, nr_vecs: u16, opf: u32, init: impl FnOnce(BioInPlace<'a>) -> I)
        -> Result<BioBox<'a, U, SetAlloc<T>>, E>
    where
        I: PinInit<U, E>,
        E: From<BchError>,
    {
        const {
            assert!(size_of::<U>() == size_of::<T>() && align_of::<U>() == align_of::<T>() &&
                    U::BIO_OFFSET == T::BIO_OFFSET, "a bio allocated from a set of another layout")
        };
        let (alloc, bvecs) = unsafe { (unbound(&self.pool), BioAlloc(Bvecs::Pool(unbound(&self.bvecs.pool)))) };
        BioBox::alloc_in(alloc, bvecs, nr_vecs, opf, init, Errcode::ENOMEM_bio_alloc)
    }
}

unsafe impl<T: HasBio> ::pin_init::Zeroable for BioSet<T> {}

impl<T: HasBio> crate::util::late::LateInit for BioSet<T> {
    fn is_made(&self) -> bool {
        self.pool.is_made()
    }
}

impl<T: HasBio> crate::util::late::LateStop for BioSet<T> {}

/// A T, with @A - what it's freed to, a bioset's its BioAlloc - beside it in
/// its allocation: a pointer, which its endio has back from the bio alone.
/// 'a: as long as what it was made of may be borrowed - a clone's source -
/// for most, 'static.
pub struct BioBox<'a, T: HasBio, A: Alloc + Copy = Kmalloc> {
    p:     NonNull<WithAlloc<T, A>>,
    _init: PhantomData<&'a ()>,
}

// SAFETY: a T, as a Box's: what has the box has the T
unsafe impl<T: HasBio + Send, A: Alloc + Copy + Send> Send for BioBox<'_, T, A> {}
unsafe impl<T: HasBio + Sync, A: Alloc + Copy + Sync> Sync for BioBox<'_, T, A> {}

/// A bio submitted to a Gather: what its T makes of its IO's status, to put
/// to the gather. It runs where the IO completes - softirq, or an interrupt -
/// so it may not sleep, nor may T's Drop: what would goes to a workqueue.
pub trait Gathered<F: Fold>: HasBio {
    fn done(self: Pin<&mut Self>, status: Result<(), BchError>) -> F::Item;
}

/// A T that keeps its bio's device open through the IO by the ref it's given
/// at submit: for a bio given up to its IO, which a borrow wouldn't outlast.
pub trait HoldsDev: HasBio {
    type Dev;

    fn hold(self: Pin<&mut Self>, dev: Self::Dev);

    /// The device of the ref it holds: hold()'s, first.
    fn bdev(&self) -> &BlockDevice;
}

/// @t's bio aimed at @dev's device, @dev held by @t: the device read from
/// where it's held, which stays put till the IO's done.
fn hold_dev<T: HoldsDev>(mut t: Pin<&mut T>, dev: T::Dev, sector: u64) -> *mut c::bio {
    t.as_mut().hold(dev);
    let bdev = core::ptr::from_ref(t.bdev());
    t.bio_mut().aim(bdev, sector)
}

impl<T: HasBio, A: Alloc + Copy> BioBox<'_, T, A> {
    /// Submitted at @sector of @dev's device, which it holds, given up to the
    /// IO with its ref to @r's Gather: once it's done, what its T makes of
    /// the IO's status (Gathered) is put - after the box is dropped, so its
    /// bio's freed before the gather's waiter can wake. What it borrows
    /// outlives the Gather, 'g, which is gone only once the IO is done.
    pub fn submit_gathered<'g, F: Fold, Wt: Waiter, W: Width>(self, dev: T::Dev, sector: u64,
                                                               r: GatherRef<'g, F, Wt, W>)
    where
        T: Gathered<F> + HoldsDev,
        Self: Send + 'g,
    {
        let bio = hold_dev(core::mem::ManuallyDrop::new(self).as_mut(), dev, sector);
        unsafe {
            (*bio).bi_private = r.into_raw().cast_mut().cast();
            (*bio).bi_end_io = Some(gathered_endio::<T, A, F, Wt, W>);
            crate::os::blkdev::submit_bio(bio);
        }
    }
}

unsafe extern "C" fn gathered_endio<T, A, F, Wt, W>(bio: *mut c::bio)
where
    T: Gathered<F>,
    A: Alloc + Copy,
    F: Fold,
    Wt: Waiter,
    W: Width,
{
    let (r, mut b) = unsafe {
        (GatherRef::<F, Wt, W>::from_raw((*bio).bi_private.cast()),
         BioBox::<T, A> { p: NonNull::new_unchecked(WithAlloc::of_t(of_bio::<T>(bio))), _init: PhantomData })
    };
    let status = b.bio().status();
    let v = b.as_mut().done(status);
    drop(b);
    r.put(v);
}

/// A box submitted: given up to its IO till it's done, and then, awaited,
/// given back - its bio's status its own. Dropped before that, it asserts.
#[must_use = "a bio's IO is waited on, or awaited, to its end"]
pub struct Submitted<'a, T: AtEnd, W: Waiter, A: Alloc + Copy = Kmalloc> {
    /* first: its Done is the box's bi_private, so it's done before the box goes */
    c: Completion<'static, W>,
    b: Option<BioBox<'a, T, A>>,
}

// moving it moves neither the box's allocation nor the Done in it
impl<T: AtEnd, W: Waiter, A: Alloc + Copy> Unpin for Submitted<'_, T, W, A> {}

impl<'a, T: AtEnd + HoldsDev, A: Alloc + Copy> BioBox<'a, T, A> {
    /// Submitted at @sector of @dev's device, which it holds, its T's
    /// at_end() run in the endio: Submitted's till it's awaited.
    pub fn submit_owned<W: Waiter>(mut self, dev: T::Dev, sector: u64, waiter: W) -> Submitted<'a, T, W, A> {
        let bio = hold_dev(self.as_mut(), dev, sector);
        let c = unsafe {
            let c = Completion::init_at((&raw mut (*bio).bi_private).cast(), waiter);
            (*bio).bi_end_io = Some(super::at_end_endio::<T, W>);
            crate::os::blkdev::submit_bio(bio);
            c
        };
        Submitted { c, b: Some(self) }
    }
}

impl<'a, T: AtEnd, A: Alloc + Copy> Resumable for Submitted<'a, T, waiter::Async, A> {
    type Output = BioBox<'a, T, A>;

    fn poll_resume(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        ready!(Pin::new(&mut this.c).poll_resume(cx));
        Poll::Ready(this.b.take().expect("a submitted bio, given back twice"))
    }
}

impl<T: HasBio, A: Alloc + Copy> Deref for BioBox<'_, T, A> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the T, live while it's had
        unsafe { &*self.as_ptr() }
    }
}

impl<T: HasBio, A: Alloc + Copy> BioBox<'_, T, A> {
    /// The T, for an owner that keeps the box and reaches it by pointer.
    pub fn as_ptr(&self) -> *mut T {
        WithAlloc::t(self.p.as_ptr())
    }

    pub fn as_mut(&mut self) -> Pin<&mut T> {
        // SAFETY: the T, live while it's had, and the box's alone - a bio in
        // flight has given up its box; never moved from where its set made it
        unsafe { Pin::new_unchecked(&mut *self.as_ptr()) }
    }
}

impl<'a, T: HasBio> BioBox<'a, T> {
    /// As BioSet::alloc(), from kmalloc() - its bvecs past its inline few
    /// too. kzalloc(), not kvzalloc(): an endio may drop it, and kvfree()
    /// isn't safe in interrupt context.
    pub fn new<E, I>(nr_vecs: u16, opf: u32, init: impl FnOnce(BioInPlace<'a>) -> I) -> Result<Self, E>
    where
        I: PinInit<T, E>,
        E: From<BchError>,
    {
        Self::new_in(Kmalloc, BioAlloc::KMALLOC, nr_vecs, opf, init)
    }
}

impl<'a, T: HasBio, A: Alloc + Copy> BioBox<'a, T, A> {
    /// new(), from @alloc - a pool, whose elements are its reserve - and its
    /// bvecs past its inline few from @bvecs.
    pub fn new_in<E, I>(alloc: A, bvecs: BioAlloc, nr_vecs: u16, opf: u32,
                        init: impl FnOnce(BioInPlace<'a>) -> I) -> Result<Self, E>
    where
        I: PinInit<T, E>,
        E: From<BchError>,
    {
        Self::alloc_in(alloc, bvecs, nr_vecs, opf, init, Errcode::ENOMEM_bio_new_in)
    }

    fn alloc_in<E, I>(alloc: A, bvecs: BioAlloc, nr_vecs: u16, opf: u32,
                      init: impl FnOnce(BioInPlace<'a>) -> I, err: Errcode) -> Result<Self, E>
    where
        I: PinInit<T, E>,
        E: From<BchError>,
    {
        let layout = Layout::new::<WithAlloc<T, A>>();
        let p = alloc.allocate_zeroed_tagged(layout, AllocTag::of::<T>()).map_err(|_| BchError::from(err))?
            .cast::<WithAlloc<T, A>>();
        unsafe {
            (&raw mut (*p.as_ptr()).alloc).write(alloc);
            match init_at(bio_in(nr_vecs, opf, bvecs, init), WithAlloc::t(p.as_ptr())) {
                Ok(()) => Ok(BioBox { p, _init: PhantomData }),
                Err(e) => {
                    alloc.deallocate(p.cast(), layout);
                    Err(e)
                }
            }
        }
    }
}

fn bio_in<'a, T: HasBio, E, I>(nr_vecs: u16, opf: u32, bvecs: BioAlloc, init: impl FnOnce(BioInPlace<'a>) -> I)
    -> impl PinInit<T, E>
where
    I: PinInit<T, E>,
    E: From<BchError>,
{
    unsafe {
        ::pin_init::pin_init_from_closure(move |t: *mut T| {
            init_at(init(BioInPlace { bio: bio_of(t), nr_vecs, opf, bvecs, _a: PhantomData }), t)
        })
    }
}

impl<'q, T, F, A> TaskSlot<'q, T, F, A, Exclusive>
where
    T: HasBio + Send + 'q,
    A: Alloc + Copy,
    F: Future + Send,
{
    /// An Exclusive task's TaskSlot from @alloc, its home a T made around its
    /// bio, as BioBox::new_in()'s is - which may borrow for 'q, as long as the
    /// home's handed to the task's future.
    pub fn exclusive_bio_in<E, I>(alloc: A, bvecs: &'static BvecMempool, nr_vecs: u16, opf: u32,
                                  init: impl FnOnce(BioInPlace<'q>) -> I) -> Result<Self, BchError>
    where
        I: PinInit<T, E>,
        E: From<BchError>,
        BchError: From<E>,
    {
        Self::exclusive_in(alloc, bio_in(nr_vecs, opf, bvecs.alloc(), init))
    }
}

// An Option of one is None as its pointer is null, all zeroes
unsafe impl<T: HasBio, A: Alloc + Copy> ::pin_init::ZeroableOption for BioBox<'_, T, A> {}

impl<T: HasBio, A: Alloc + Copy> BioSubmit for BioBox<'_, T, A> {
    fn bio(&self) -> &Bio {
        HasBio::bio(&**self)
    }

    fn bio_mut(&mut self) -> &mut Bio {
        HasBio::bio_mut(self.as_mut())
    }
}

// SAFETY: has_bio!() checks T's Owns is its bio's
unsafe impl<T: HasBio, A: Alloc + Copy> BioOwner for BioBox<'_, T, A> {
    type Owns = T::Owns;
}

impl BioSubmit for Bio {
    fn bio(&self) -> &Bio {
        self
    }

    fn bio_mut(&mut self) -> &mut Bio {
        self
    }
}

/// A T with a bio, wherever it's held: a task's home, a node's.
impl<T: HasBio> BioSubmit for Pin<&mut T> {
    fn bio(&self) -> &Bio {
        HasBio::bio(&**self)
    }

    fn bio_mut(&mut self) -> &mut Bio {
        HasBio::bio_mut(self.as_mut())
    }
}

// SAFETY: has_bio!() checks T's Owns is its bio's
unsafe impl<T: HasBio> BioOwner for Pin<&mut T> {
    type Owns = T::Owns;
}

impl<T: HasBio, A: Alloc + Copy> Drop for BioBox<'_, T, A> {
    fn drop(&mut self) {
        unsafe {
            let a = (*self.p.as_ptr()).alloc;
            <A::Frees as Frees>::free(NonNull::new_unchecked(self.as_ptr()), &a)
        }
    }
}
