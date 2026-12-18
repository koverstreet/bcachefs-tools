// SPDX-License-Identifier: GPL-2.0

//! MaybeRcuAlloc<T, A>: the owner of a typed allocation, pinned, and freed as
//! T says (util/rcu.rs's Freeing) - by RcuFreeing, which frees a DST's too,
//! a ThinBox's: SelfSized, A's allocation, its head its own or before it.
//!
//! C holds one by into_raw() and gives it back by from_raw(), never to C's
//! kvfree(): what isn't FreeAnytime may be behind a header, not at its
//! allocation's start.

use core::alloc::Layout;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ops::Deref;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::{Acquire, Relaxed, Release}};
use crate::c;
use crate::new_work;
use crate::os::module::Quiesced;
use crate::os::workqueue::{Queue, RawWork, Workqueue, WqFlags};
use crate::util::alloc::{flags, init_at, kvfree_rcu, stateless, with_alloc_layout, Alloc,
    AllocError, AllocGfp, AllocTag, Flags, Global};
use crate::util::futex::{futex_wait, futex_wake};
use crate::util::rcu::{Detach, DropAnytime, DropAtomic, GraceDomain, FreeAnytime, HasRcuHead, HeadKind,
    NothingToDetach, RcuHead, RcuOwned, RcuWorkHead};
use crate::util::sleep::Sleep;
use crate::util::vstructs::SelfSized;
use pin_init::{pin_init_from_closure, PinInit};

pub(crate) fn alloc_at<T, A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags)
    -> Result<NonNull<T>, E>
{
    const { assert!(size_of::<T>() != 0, "an allocation of a zero sized type") };

    let layout = Layout::new::<T>();
    let p = stateless::<A>().allocate_gfp_tagged(layout, gfp | flags::ZERO, AllocTag::of::<T>())?.cast::<T>();
    match unsafe { init_at(init, p.as_ptr()) } {
        Ok(()) => Ok(p),
        Err(e) => {
            unsafe { stateless::<A>().deallocate(p.cast(), layout) };
            Err(e)
        }
    }
}

#[repr(transparent)]
#[derive(cstruct_macros::NonZeroWord)]
pub struct MaybeRcuAlloc<T, A: Alloc = Global> {
    p:  NonNull<T>,
    _p: PhantomData<(T, A)>,
}

unsafe impl<T: Send, A: Alloc> Send for MaybeRcuAlloc<T, A> {}
unsafe impl<T: Sync, A: Alloc> Sync for MaybeRcuAlloc<T, A> {}

// Its drop frees T as T says, so what holds one needn't wait for T's readers
unsafe impl<T, A: Alloc> FreeAnytime for MaybeRcuAlloc<T, A> {}
unsafe impl<T, A: Alloc> DropAnytime for MaybeRcuAlloc<T, A> {}
unsafe impl<T, A: Alloc> DropAtomic for MaybeRcuAlloc<T, A> {}
unsafe impl<T, A: Alloc> NothingToDetach for MaybeRcuAlloc<T, A> {}

impl<T, A: Alloc> MaybeRcuAlloc<T, A> {
    /// @init's T, in memory that starts zeroed - padding too. Fails with
    /// @init's error, or the allocation's.
    pub fn new<E: From<AllocError>>(init: impl PinInit<T, E>) -> Result<Self, E>
    where
        A: AllocGfp,
    {
        Self::new_gfp(init, Flags::empty())
    }

    /// new(), for what mustn't fail to allocate: failing only with @init's
    /// error.
    pub fn new_nofail<E: From<AllocError>>(init: impl PinInit<T, E>) -> Result<Self, E>
    where
        A: AllocGfp,
    {
        Self::new_gfp(init, flags::NOFAIL)
    }

    pub fn new_gfp<E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<Self, E>
    where
        A: AllocGfp,
    {
        Ok(Self { p: <T as RcuFreeing>::alloc::<A, E>(init, gfp)?, _p: PhantomData })
    }

    pub fn as_pin(&self) -> Pin<&T> {
        unsafe { Pin::new_unchecked(self.p.as_ref()) }
    }

    pub fn as_pin_mut(&mut self) -> Pin<&mut T> {
        unsafe { Pin::new_unchecked(self.p.as_mut()) }
    }

    /// The T, by pointer, borrowed mutably: for a handle to it.
    pub fn as_non_null(&mut self) -> NonNull<T> {
        self.p
    }

    pub fn into_raw(self) -> NonNull<T> {
        ManuallyDrop::new(self).p
    }

    /// # Safety
    /// @p is into_raw()'s, of a MaybeRcuAlloc<T, A>, taken back once.
    pub unsafe fn from_raw(p: NonNull<T>) -> Self {
        Self { p, _p: PhantomData }
    }
}

impl<T, A: Alloc> Deref for MaybeRcuAlloc<T, A> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { self.p.as_ref() }
    }
}

impl<T, A: Alloc> Drop for MaybeRcuAlloc<T, A> {
    fn drop(&mut self) {
        unsafe { <T as RcuFreeing>::free::<_, ByAddr>(self.p, &stateless::<A>()) }
    }
}

// ── Freeing ──────────────────────────────────────────────────────────────

/// How a free gets back to what it frees from its address - a head's, from a
/// callback: as its owner's pointer to it does.
pub trait Reach<T: ?Sized> {
    /// T's alignment: how far past a head before it a T is.
    const ALIGN: usize;
    /// Whether reach() reads the T - which, dropped, it mustn't.
    const READS: bool;

    /// # Safety
    /// @p is a T's address, the T still there if READS.
    unsafe fn reach(p: NonNull<()>) -> NonNull<T>;
}

/// A sized T's address is all of it: MaybeRcuAlloc's, a box's.
pub enum ByAddr {}

impl<T> Reach<T> for ByAddr {
    const ALIGN: usize = align_of::<T>();
    const READS: bool = false;

    unsafe fn reach(p: NonNull<()>) -> NonNull<T> {
        p.cast()
    }
}

/// A thin pointer to a SelfSized T, which says how long it is: ThinBox's.
pub enum ByThin {}

impl<T: ?Sized + SelfSized> Reach<T> for ByThin {
    const ALIGN: usize = T::ALIGN;
    const READS: bool = true;

    unsafe fn reach(p: NonNull<()>) -> NonNull<T> {
        unsafe { NonNull::new_unchecked(T::from_thin(p.as_ptr()).cast_mut()) }
    }
}

/// The head a free uses: T's own, or one put before it - the allocation's
/// start, T past it at its alignment.
trait RcuHeadAt<H: HeadKind> {
    fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<Self, E>, gfp: Flags) -> Result<NonNull<Self>, E>
    where
        Self: Sized;

    /// The allocation a value laid out as @value is in, and its offset there.
    fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError>;

    /// The head, in the allocation @p is in.
    fn head(p: NonNull<Self>) -> NonNull<H>;

    /// # Safety
    /// @h is head()'s, of a Freeing given up as it.
    unsafe fn of_head<R: Reach<Self>>(h: NonNull<H>) -> NonNull<Self>;

    /// free_mem(), a grace period on, RCU readers using it till then: by
    /// kvfree_rcu(), batched, if kvfree() frees A's memory, else a callback.
    fn free_mem_rcu<A: Alloc, R: Reach<Self>>(f: Freeing<Self, H, A, R>);
}

#[repr(C)]
struct Headed<T, H> {
    head:  H,
    value: T,
}

impl<T: ?Sized, H: HeadKind> RcuHeadAt<H> for T {
    default fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        let init = unsafe { pin_init_from_closure(move |slot: *mut Headed<T, H>| init_at(init, &raw mut (*slot).value)) };
        let p = alloc_at::<Headed<T, H>, A, E>(init, gfp)?;
        Ok(unsafe { NonNull::new_unchecked(&raw mut (*p.as_ptr()).value) })
    }

    default fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        head_before(Layout::new::<H>(), value)
    }

    default fn head(p: NonNull<T>) -> NonNull<H> {
        allocation::<T, H>(p).0.cast()
    }

    default unsafe fn of_head<R: Reach<T>>(h: NonNull<H>) -> NonNull<T> {
        // where layout_of() puts it, past the head: by its alignment alone
        let (_, at) = head_before(Layout::new::<H>(), Layout::from_size_align(0, R::ALIGN).expect("an alignment"))
            .expect("a head's layout");
        unsafe { R::reach(h.byte_add(at).cast()) }
    }

    /// By kvfree_rcu() of the head before it, the allocation's start, if
    /// kvfree() frees A's memory.
    default fn free_mem_rcu<A: Alloc, R: Reach<T>>(f: Freeing<T, H, A, R>) {
        if A::KVFREE {
            let (base, layout) = allocation::<T, H>(f.0);
            return unsafe { kvfree_rcu::<H>(base, layout) };
        }
        f.free_mem_later();
    }
}

impl<T: ?Sized + HasRcuHead, H: HeadKind> RcuHeadAt<H> for T {
    fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        const { assert!(!H::WORK || T::WORK, "an RcuDropWorkMember's head is an RcuWorkHead, with room for the work") };
        alloc_at::<T, A, E>(init, gfp)
    }

    fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        Ok((value, 0))
    }

    fn head(p: NonNull<T>) -> NonNull<H> {
        unsafe { p.byte_add(T::HEAD).cast() }
    }

    unsafe fn of_head<R: Reach<T>>(h: NonNull<H>) -> NonNull<T> {
        unsafe { R::reach(h.byte_sub(T::HEAD).cast()) }
    }

    /// By kvfree_rcu() of T, batched, if kvfree() frees A's memory.
    fn free_mem_rcu<A: Alloc, R: Reach<T>>(f: Freeing<T, H, A, R>) {
        if A::KVFREE {
            let (base, layout) = allocation::<T, H>(f.0);
            return unsafe { kvfree_rcu::<T>(base, layout) };
        }
        f.free_mem_later();
    }
}

struct NoHead<T: ?Sized>(PhantomData<T>);

impl<T: ?Sized> NoHead<T> {
    const ERR: () = panic!("freed a grace period on with no room for a head before it - a box's T: it needs an \
                            rcu_head of its own");
}

/// A build error for a T freed a grace period on - !FreeAnytime - with no head
/// of its own: one in memory of its own layout, a box's, has no room for one
/// before it.
pub(crate) fn assert_head_in_place<T: ?Sized>() {
    <T as InPlace>::assert();
}

trait InPlace {
    fn assert();
}

impl<T: ?Sized> InPlace for T {
    default fn assert() {
        <T as OwnHead>::assert();
    }
}

impl<T: ?Sized + FreeAnytime> InPlace for T {
    fn assert() {}
}

trait OwnHead {
    fn assert();
}

impl<T: ?Sized> OwnHead for T {
    default fn assert() {
        let () = NoHead::<T>::ERR;
    }
}

impl<T: ?Sized + HasRcuHead> OwnHead for T {
    fn assert() {}
}

/// @head, then @value: a Headed's layout, and its value's offset.
fn head_before(head: Layout, value: Layout) -> Result<(Layout, usize), AllocError> {
    let (layout, offset) = head.extend(value).map_err(|_| AllocError)?;
    Ok((layout.pad_to_align(), offset))
}

/// The start of the allocation @p is in, and its layout.
fn allocation<T: ?Sized + RcuHeadAt<H>, H: HeadKind>(p: NonNull<T>) -> (NonNull<u8>, Layout) {
    // dropped, but its size is its pointer's metadata: nothing's read
    let (layout, offset) = T::layout_of(unsafe { Layout::for_value_raw(p.as_ptr()) }).expect("its own allocation's layout");
    (unsafe { p.cast::<u8>().byte_sub(offset) }, layout)
}

/// From the most a free has to wait for to the least: dropped after a grace
/// period on the free queue; dropped after one in the RCU callback; dropped
/// at once, its memory freed after one; freed at once.
pub trait RcuFreeing {
    /// A build error for a T that's freed before RCU readers are done with it:
    /// FreeAnytime. What its drop frees is its members' to say.
    fn assert_rcu_freed();

    fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<Self, E>, gfp: Flags) -> Result<NonNull<Self>, E>
    where
        Self: Sized;

    /// The allocation a value laid out as @value is in, and its offset there:
    /// what a DST's maker allocates, for free() to free.
    fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError>;

    /// What's freed at once goes back to @a - with @a's state before it, as
    /// with_alloc_layout() has it; what waits out readers, to stateless() or
    /// kvfree_rcu(), none of @a's state kept till then.
    ///
    /// A callback reaches it back from its head as @R says: its owner's
    /// pointer's - ByAddr, ByThin.
    ///
    /// # Safety
    /// @p is @a's: alloc()'s, or a DST's at layout_of() of its value's layout
    /// with @a's - with_alloc_layout()'s. Nothing but RCU readers uses it
    /// after.
    unsafe fn free<A: Alloc, R: Reach<Self>>(p: NonNull<Self>, a: &A);

    /// Whether it's dropped at its free, nothing readers reach going with it,
    /// or after a grace period.
    fn drops_at_free() -> bool;

    /// A build error unless drops_at_free().
    fn assert_drops_at_free();
}

impl<T: ?Sized + RcuHeadAt<RcuHead> + RcuHeadAt<RcuWorkHead>> RcuFreeing for T {
    default fn assert_rcu_freed() {}

    default fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        <T as RcuHeadAt<RcuWorkHead>>::alloc::<A, E>(init, gfp)
    }

    default fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        <T as RcuHeadAt<RcuWorkHead>>::layout_of(value)
    }

    default unsafe fn free<A: Alloc, R: Reach<T>>(p: NonNull<T>, _: &A) {
        <T as Detach>::detach(unsafe { p.as_ref() });
        PENDING.fetch_add(1, Relaxed);
        GraceDomain::RCU.call(unsafe { Freeing::<T, RcuWorkHead, A, R>::new(p) }, Freeing::queue);
    }

    default fn drops_at_free() -> bool {
        false
    }

    default fn assert_drops_at_free() {
        let () = NotDroppedAtFree::<T>::ERR;
    }
}

impl<T: ?Sized + RcuHeadAt<RcuHead> + RcuHeadAt<RcuWorkHead> + DropAtomic> RcuFreeing for T {
    default fn assert_rcu_freed() {}

    default fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        <T as RcuHeadAt<RcuHead>>::alloc::<A, E>(init, gfp)
    }

    default fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        <T as RcuHeadAt<RcuHead>>::layout_of(value)
    }

    default unsafe fn free<A: Alloc, R: Reach<T>>(p: NonNull<T>, _: &A) {
        <T as Detach>::detach(unsafe { p.as_ref() });
        GraceDomain::RCU.call(unsafe { Freeing::<T, RcuHead, A, R>::new(p) }, Freeing::drop_free);
    }

    default fn drops_at_free() -> bool {
        false
    }

    default fn assert_drops_at_free() {
        let () = NotDroppedAtFree::<T>::ERR;
    }
}

impl<T: ?Sized + RcuHeadAt<RcuHead> + RcuHeadAt<RcuWorkHead> + DropAtomic + DropAnytime> RcuFreeing for T {
    default fn assert_rcu_freed() {}

    default fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        <T as RcuHeadAt<RcuHead>>::alloc::<A, E>(init, gfp)
    }

    default fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        <T as RcuHeadAt<RcuHead>>::layout_of(value)
    }

    /// No detach: its drop takes it out of readers' way.
    default unsafe fn free<A: Alloc, R: Reach<T>>(p: NonNull<T>, _: &A) {
        unsafe { core::ptr::drop_in_place(p.as_ptr()) };
        <T as RcuHeadAt<RcuHead>>::free_mem_rcu(unsafe { Freeing::<T, RcuHead, A, R>::new(p) });
    }

    default fn drops_at_free() -> bool {
        true
    }

    default fn assert_drops_at_free() {}
}

impl<T: ?Sized + RcuHeadAt<RcuHead> + RcuHeadAt<RcuWorkHead> + DropAtomic + DropAnytime + FreeAnytime> RcuFreeing
    for T
{
    fn assert_rcu_freed() {
        let () = NotRcuFreed::<T>::ERR;
    }

    fn alloc<A: AllocGfp, E: From<AllocError>>(init: impl PinInit<T, E>, gfp: Flags) -> Result<NonNull<T>, E>
    where
        T: Sized,
    {
        alloc_at::<T, A, E>(init, gfp)
    }

    fn layout_of(value: Layout) -> Result<(Layout, usize), AllocError> {
        Ok((value, 0))
    }

    unsafe fn free<A: Alloc, R: Reach<T>>(p: NonNull<T>, a: &A) {
        unsafe {
            let (layout, off) = with_alloc_layout::<A>(Layout::for_value(p.as_ref())).expect("a T's layout, with its allocator");
            core::ptr::drop_in_place(p.as_ptr());
            a.deallocate(p.byte_sub(off).cast(), layout);
        }
    }
}

struct NotRcuFreed<T: ?Sized>(PhantomData<T>);

impl<T: ?Sized> NotRcuFreed<T> {
    const ERR: () = panic!("what's read under RCU must be freed a grace period on - !FreeAnytime: it needs an RcuMember");
}

struct NotDroppedAtFree<T: ?Sized>(PhantomData<T>);

impl<T: ?Sized> NotDroppedAtFree<T> {
    const ERR: () = panic!("dropped once readers are past it - not DropAnytime: what frees it can't drop it first");
}

/// RcuDropWorkMembers whose drop is still to come - the word their last write
/// goes to, so barrier() waits on it.
static PENDING: AtomicU32 = AtomicU32::new(0);

/// From module init to exit.
static FREE_WQ: AtomicPtr<c::workqueue_struct> = AtomicPtr::new(core::ptr::null_mut());

pub fn free_init() -> Result<(), AllocError> {
    let wq = Workqueue::new(c"bcachefs_rcu_free", WqFlags::UNBOUND, 0)?;
    FREE_WQ.store(wq.into_raw(), Release);
    Ok(())
}

/// Nothing's on it, nor will be.
pub fn free_exit(_: &Quiesced<'_>) {
    drop(unsafe { Workqueue::from_raw(FREE_WQ.swap(core::ptr::null_mut(), Acquire)) });
}

/// An alloc::<A>()'s, out of readers' reach and its free begun: given up to a
/// grace period at its head, H, and reached back from it as R says.
struct Freeing<T: ?Sized, H: HeadKind, A: Alloc, R>(NonNull<T>, PhantomData<(H, A, R)>);

// memory, and what's in it dropped on whichever thread its callback runs:
// RcuFreeing's impls hold T to what may be
unsafe impl<T: ?Sized, H: HeadKind, A: Alloc, R> Send for Freeing<T, H, A, R> {}

// free()'s alone, once it's begun
unsafe impl<T: ?Sized + RcuHeadAt<H>, H: HeadKind, A: Alloc, R: Reach<T>> RcuOwned for Freeing<T, H, A, R> {
    fn into_head(self) -> NonNull<RcuHead> {
        <T as RcuHeadAt<H>>::head(self.0).cast()
    }

    unsafe fn from_head(head: NonNull<RcuHead>) -> Self {
        Freeing(unsafe { <T as RcuHeadAt<H>>::of_head::<R>(head.cast()) }, PhantomData)
    }
}

impl<T: ?Sized + RcuHeadAt<H>, H: HeadKind, A: Alloc, R: Reach<T>> Freeing<T, H, A, R> {
    /// # Safety
    /// @p is alloc::<A>()'s, and nothing but RCU readers uses it after.
    unsafe fn new(p: NonNull<T>) -> Self {
        Freeing(p, PhantomData)
    }

    fn drop_free(self) {
        unsafe { core::ptr::drop_in_place(self.0.as_ptr()) };
        self.free_mem();
    }

    /// The memory alone: what's in it dropped already, or never to be.
    fn free_mem(self) {
        let (base, layout) = allocation::<T, H>(self.0);
        unsafe { stateless::<A>().deallocate(base, layout) }
    }

    /// free_mem() by a callback a grace period on, for what kvfree_rcu()
    /// doesn't free: dropped already, so the callback mustn't read it to
    /// reach it.
    fn free_mem_later(self) {
        const { assert!(A::KVFREE || !R::READS, "freed a grace period on, dropped already, by a callback that would \
                                                 read it to reach it: by kvfree_rcu(), and kvfree() doesn't free \
                                                 its allocator's memory") };
        GraceDomain::RCU.call(self, Freeing::free_mem);
    }
}

impl<T: ?Sized + RcuHeadAt<RcuWorkHead>, A: Alloc, R: Reach<T>> Freeing<T, RcuWorkHead, A, R> {
    /// Its drop needs process context: on the free queue, the rcu_head's
    /// room become the work's.
    fn queue(self) {
        let work = <T as RcuHeadAt<RcuWorkHead>>::head(self.0).cast::<RawWork>().as_ptr();
        let init = new_work!(work_fn::<T, A, R>, "rcu_free");
        let Ok(()) = unsafe { init_at(init, work) };
        let wq = FREE_WQ.load(Acquire);
        assert!(!wq.is_null(), "an RcuDropWorkMember's freed outside module init and exit");
        unsafe { (*work).queue(Queue::from_raw(wq)) };
    }
}

unsafe extern "C" fn work_fn<T, A, R>(work: *mut c::work_struct)
where
    T: ?Sized + RcuHeadAt<RcuWorkHead>,
    A: Alloc,
    R: Reach<T>,
{
    unsafe { Freeing::<T, RcuWorkHead, A, R>::from_head(NonNull::new_unchecked(work.cast())) }.drop_free();

    if PENDING.fetch_sub(1, Release) == 1 {
        futex_wake(core::ptr::from_ref(&PENDING), usize::MAX);
    }
}

/// Before what pending frees' drops need goes, and at module exit.
pub fn barrier() {
    GraceDomain::RCU.barrier();

    loop {
        let n = PENDING.load(Acquire);
        if n == 0 {
            return;
        }
        let Ok(()) = futex_wait(&PENDING, n, Sleep::UNINTERRUPTIBLE);
    }
}
