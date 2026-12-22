// SPDX-License-Identifier: GPL-2.0

//! A count of things in flight, each folding what it produced into one
//! result, and a wait for the last: what a closure is in C for its refs -
//! closure_get() before each bio, closure_put() in its endio, closure_sync()
//! - without the continuation, which is the executor's: a task awaits the
//! Gather. A fork-join's jobs folding their errors, first one wins; a flush's
//! shards summing their counters; () for a barrier on IOs that free
//! themselves; or a Vec of what each put, taken as they come - reaped.
//!
//!     stack_pin_init!(let g = Gather::<Result<(), E>, waiter::Sync>::new());
//!     let s = Scope::new(&g);
//!     let r = s.get();                // one more in flight
//!     r.put(ret);                     // folded in; dropped unput, nothing is
//!     let ret = s.wait_sync(Sleep::IDLE); // an Async Gather: s.wait(at).await
//!
//! It's waited on by & - everything in it is atomic - so one in something
//! shared is waited on by whoever's job that is: a scope's jobs, by the
//! scope (util/par.rs). One wait at a time, as there's one Done: a second,
//! while one's under way, is a bug, and panics. What's in flight
//! holds refs - GatherRef, Send and Sync - got from the owner before it
//! waits, or from a ref. Made, a Gather holds one ref of its own, the
//! owner's, as closure_init()'s; the wait drops it, so the count only
//! reaches zero once the owner waits, and never goes from zero back up.
//!
//! A ref goes where a borrow can't be seen - to C, an endio's private
//! pointer, into_raw() - so what keeps the Gather there for it is a borrow
//! held till it's waited on: a Scope's. Its refs are for 's, its borrow of
//! the Gather - invariant, so what's in flight may borrow for 's: a bio a
//! buffer, a task what its frame lends - and its Drop is the brand, holding
//! 's till then, and asserting it was waited on, or nothing's out. That
//! rests on nothing forgetting it, as a Gather's wait does.
//!
//! What's in flight may borrow what its owner made for it - a write's bounce
//! buffer - which keep() hands the Gather: each in an allocation of its own,
//! linked through a head that says how to free it, and lent for as long as
//! the Gather is borrowed. The Gather frees them as it drops: after its wait,
//! and after every borrow of it - and so of them - is over.
//!
//! Refs held past any borrow of the Gather - a moving context's, a stripe's,
//! a task box's home's - are for 'static, borrowing nothing: get_pinned(). A
//! Gather is only ever made pinned (PinInit), so its Drop runs before its
//! memory's reused, and asserts no ref's out.
//!
//! No lock: what's put folds into atomics - Fold, a trait on the result -
//! from any context, an endio's included, and the count and whether the
//! owner has waited are one word, changed by cmpxchg, as closure_sub()
//! changes a closure's.
//!
//! A Gather<Vec<T>> collects what's put instead: each put is pushed,
//! under an irqsave spinlock, onto a vec that has room for it. A put can't
//! allocate, so the owner makes the room, getting each ref by try_get() -
//! which can fail, where get() can't; get() on one doesn't build. The owner
//! take()s what's been put so far while refs are still out, without waiting
//! for the rest: reaping.
//!
//! A Fold's accumulator starts empty - NewAcc, Gather::new() - or with what
//! its owner lends it, Gather::new_with(): a data write's batch's keys, which
//! what's put edits.
//!
//! The wait is a Completion on the Gather's Done, of its waiter kind: Sync's,
//! wait_sync(), sleeping as closure_sync() does, or Async's, wait(),
//! awaited. The wait starts it, then drops the owner's ref; whichever takes
//! the count to zero - that, or the last put - completes it. The owner waits
//! on the Done, not the count, so the Gather is there until complete() has
//! marked it done, its last touch: the putter's, from its context - an
//! endio's, interrupt context perhaps. A Gather dropped unwaited has no ref
//! out but the owner's, or it's a bug: a drop can't await, and one that
//! slept would hide the wait it was meant to be.

use core::cell::UnsafeCell;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use core::task::{ready, Context, Poll};
use crate::locking::{Locked, SpinLockIrq};
use crate::new_lock;
use crate::util::alloc::{init_with, Alloc, AllocError, Box, Vec};
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Completion, Done, Resumable, Resume, Resumed, WaitSync, Waiter};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};

/// A Gather's result, and how what its refs put is folded into it:
/// concurrently, from any context - an endio's - so into atomics.
pub trait Fold: Sized {
    /// What a ref puts.
    type Item;
    /// Where the puts fold in.
    type Acc: Sync;

    /// Puts need room made for them, before each ref's got: try_get().
    const RESERVES: bool = false;

    fn fold(acc: &Self::Acc, v: Self::Item);
    /// The result, once every ref is put - as often as it's asked for.
    fn result(acc: &Self::Acc) -> Self;

    /// Room for @refs more puts than have been: from the owner, who alone
    /// makes room, so it's not racing another's.
    fn reserve(_acc: &Self::Acc, _refs: usize) -> Result<(), AllocError> {
        Ok(())
    }
}

pub trait NewAcc: Fold {
    /// The accumulator, as it is with nothing put.
    fn acc() -> impl PinInit<Self::Acc>;
}

/// Nothing to fold: a barrier.
impl Fold for () {
    type Item = ();
    type Acc = ();

    fn fold(_: &(), _: ()) {}
    fn result(_: &()) {}
}

impl NewAcc for () {
    fn acc() -> impl PinInit<()> {}
}

/// An error that fits in an atomic, for a Gather of Result<(), Self>.
pub trait AtomicErr: Sized {
    type Atomic: Default + Sync;

    /// @e, unless there's one already: the first set is kept.
    fn set_first(acc: &Self::Atomic, e: Self);
    fn load(acc: &Self::Atomic) -> Option<Self>;
}

/// The first error put, or Ok.
impl<E: AtomicErr> Fold for Result<(), E> {
    type Item = Self;
    type Acc = E::Atomic;

    fn fold(acc: &E::Atomic, v: Self) {
        if let Err(e) = v {
            E::set_first(acc, e);
        }
    }

    fn result(acc: &E::Atomic) -> Self {
        E::load(acc).map_or(Ok(()), Err)
    }
}

impl<E: AtomicErr> NewAcc for Result<(), E> {
    fn acc() -> impl PinInit<E::Atomic> {
        E::Atomic::default()
    }
}

/// What each ref put, in the order put. The result is what's been put since
/// it was last asked for - as Gather::take()'s, which has it while refs are
/// still out.
///
/// Its room: a put pushes within capacity, and only the owner grows it - in
/// reserve(), outside the lock, by a new vec it moves the puts into - so
/// capacity is kept at least the puts so far plus the refs out. A ref
/// counted when room's made either has put - in the vec - or hasn't, as a
/// put pushes before its ref's dropped from the count.
impl<T: Send> Fold for Vec<T> {
    type Item = T;
    type Acc = Locked<SpinLockIrq, Vec<T>>;

    const RESERVES: bool = true;

    fn fold(acc: &Self::Acc, v: T) {
        let pushed = acc.lock().push_within_capacity(v).is_ok();
        assert!(pushed, "Gather<Vec> put with no room: a ref not from try_get()");
    }

    fn result(acc: &Self::Acc) -> Self {
        core::mem::take(&mut *acc.lock())
    }

    fn reserve(acc: &Self::Acc, refs: usize) -> Result<(), AllocError> {
        let (len, cap) = {
            let v = acc.lock();
            (v.len(), v.capacity())
        };
        if len + refs <= cap {
            return Ok(());
        }

        let mut new = Vec::with_capacity((len + refs).max(cap * 2))?;
        let mut v = acc.lock();
        for x in v.drain(..) {
            // puts since are no more than the refs that were out: they fit
            let pushed = new.push_within_capacity(x).is_ok();
            debug_assert!(pushed);
        }
        core::mem::swap(&mut *v, &mut new);
        drop(v);
        // the old buffer freed with the lock dropped
        Ok(())
    }
}

impl<T: Send> NewAcc for Vec<T> {
    fn acc() -> impl PinInit<Self::Acc> {
        new_lock!(Vec::new())
    }
}

/// The width of a Gather's state word: its top two bits are flags, and the
/// rest count refs. u32 by default, 2^30 refs; u64 or usize for more. Worked
/// in as u64.
pub trait Width: sealed::Sealed {
    type Atomic: Send + Sync;
    const BITS: u32;

    fn new(v: u64) -> Self::Atomic;
    fn load(a: &Self::Atomic, order: Ordering) -> u64;
    /// AcqRel, Acquire on failure: every change to the word orders what's
    /// around it.
    fn compare_exchange_weak(a: &Self::Atomic, old: u64, new: u64) -> Result<u64, u64>;
}

mod sealed {
    pub trait Sealed {}
}

macro_rules! width {
    ($t:ty, $atomic:ty) => {
        impl sealed::Sealed for $t {}

        impl Width for $t {
            type Atomic = $atomic;
            const BITS: u32 = <$t>::BITS;

            fn new(v: u64) -> $atomic {
                <$atomic>::new(v as $t)
            }

            fn load(a: &$atomic, order: Ordering) -> u64 {
                a.load(order) as u64
            }

            fn compare_exchange_weak(a: &$atomic, old: u64, new: u64) -> Result<u64, u64> {
                a.compare_exchange_weak(old as $t, new as $t, Ordering::AcqRel, Ordering::Acquire)
                    .map(|v| v as u64)
                    .map_err(|v| v as u64)
            }
        }
    };
}

width!(u32, AtomicU32);
#[cfg(target_has_atomic = "64")]
width!(u64, core::sync::atomic::AtomicU64);
width!(usize, AtomicUsize);

/// Everything in it is atomic: refs reach it through a pointer, and its
/// waiter by &.
#[pin_data(PinnedDrop)]
pub struct Gather<T: Fold, Wt: Waiter, W: Width = u32> {
    state:  W::Atomic,
    /// Born in the wait, with its waiter
    done:   UnsafeCell<Done<Wt>>,
    #[pin]
    acc:    T::Acc,
    kept:   AtomicPtr<KeptHead>,
    /// Only ever made pinned, so a &Gather is one that stays: get_pinned()
    #[pin]
    _pin:   PhantomPinned,
}

#[repr(C)]
struct KeptHead {
    next: *mut KeptHead,
    free: unsafe fn(*mut KeptHead),
}

#[repr(C)]
struct Kept<K, A> {
    head:  KeptHead,
    alloc: A,
    value: K,
}

pub const fn kept_size<K, A>() -> usize {
    size_of::<Kept<K, A>>()
}

unsafe fn free_kept<K, A: Alloc + Copy>(h: *mut KeptHead) {
    let p = h.cast::<Kept<K, A>>();
    unsafe { drop(Box::from_raw_in(p, (*p).alloc)) };
}

// SAFETY: @done is written once, by the wait, before WAITED publishes it to
// the last put; nothing reads it before
unsafe impl<T: Fold, Wt: Waiter, W: Width> Sync for Gather<T, Wt, W> {}

impl<T: Fold, Wt: Waiter, W: Width> Gather<T, Wt, W> {
    /* The state word: */
    /// Refs not put: the owner's, until it waits, and every GatherRef's.
    const COUNT:   u64 = (1 << (W::BITS - 2)) - 1;
    /// The owner has waited: its ref is dropped, and the Done born.
    const WAITED:  u64 = 1 << (W::BITS - 2);
    /// A wait is under way, and the Done is its: one at a time.
    const IN_WAIT: u64 = Self::WAITED << 1;

    pub fn new() -> impl PinInit<Self>
    where
        T: NewAcc,
    {
        Self::new_with(T::acc())
    }

    pub fn new_with(acc: impl PinInit<T::Acc>) -> impl PinInit<Self> {
        pin_init!(Self {
            state:  W::new(1),
            done:   UnsafeCell::new(Done::completed()),
            acc     <- acc,
            kept:   AtomicPtr::new(core::ptr::null_mut()),
            _pin:   PhantomPinned,
        })
    }

    pub fn acc(&self) -> &T::Acc {
        &self.acc
    }

    /// A ref borrowing nothing, for what's held past any borrow of the
    /// Gather: one more thing in flight, before it waits. It's only ever made
    /// pinned, so it's there till its Drop, which asserts no ref's out.
    pub fn get_pinned(&self) -> GatherRef<'static, T, Wt, W> {
        self.get_ref_for()
    }

    /// A ref, from the owner, before it waits: a Scope's 's, or 'static.
    fn get_ref_for<'b>(&self) -> GatherRef<'b, T, Wt, W> {
        const { assert!(!T::RESERVES, "this Gather's refs are try_get()") };
        Self::assert_owner(W::load(&self.state, Ordering::Relaxed));
        self.get_ref()
    }

    /// A ref, with room made for its put: for a Fold that RESERVES.
    fn try_get_for<'b>(&self) -> Result<GatherRef<'b, T, Wt, W>, AllocError> {
        let state = W::load(&self.state, Ordering::Relaxed);
        Self::assert_owner(state);
        // the owner's ref counted too: one put it won't make, room to spare
        T::reserve(&self.acc, (state & Self::COUNT) as usize + 1)?;
        Ok(self.get_ref())
    }

    fn assert_owner(state: u64) {
        assert!(state & Self::WAITED == 0, "Gather::get() after its owner waited: get from a ref");
    }

    /// Whether every ref's been put, its owner's aside - without waiting: for
    /// an owner whose waits poll, as a mover's run its tasks while they do.
    pub fn drained(&self) -> bool {
        let state = W::load(&self.state, Ordering::Acquire);
        Self::assert_owner(state);
        state & Self::COUNT == 1
    }

    /// A ref, from someone holding one.
    fn get_ref<'b>(&self) -> GatherRef<'b, T, Wt, W> {
        // checked before it's changed: a panic leaves the word as it was
        let mut old = W::load(&self.state, Ordering::Relaxed);
        loop {
            assert!(old & Self::COUNT != 0, "Gather ref got with none held");
            assert!(old & Self::COUNT != Self::COUNT, "Gather: too many refs");
            match W::compare_exchange_weak(&self.state, old, old + 1) {
                Ok(_)    => return GatherRef(NonNull::from(self), PhantomData),
                Err(cur) => old = cur,
            }
        }
    }

    /// Fold @v in, if there's one, and drop a ref: the last completes the
    /// Done.
    fn put(&self, v: Option<T::Item>) {
        if let Some(v) = v {
            T::fold(&self.acc, v);
        }

        let mut old = W::load(&self.state, Ordering::Acquire);
        loop {
            assert!(old & Self::COUNT != 0, "Gather put without a ref");
            match W::compare_exchange_weak(&self.state, old, old - 1) {
                Ok(_)    => break,
                Err(cur) => old = cur,
            }
        }
        if (old - 1) & (Self::COUNT|Self::WAITED) == Self::WAITED {
            // the last put, once the wait's begun: the one
            unsafe { self.done().complete() };
        }
    }

    /// Its Done, once WAITED's been seen.
    fn done(&self) -> &Done<Wt> {
        unsafe { &*self.done.get() }
    }

    /// A wait begun: the Done ours, till it's dropped.
    fn begin_wait(&self) -> InWait<'_, T, Wt, W> {
        // checked before it's changed: a panic leaves the word as it was
        let mut old = W::load(&self.state, Ordering::Relaxed);
        loop {
            assert!(old & Self::IN_WAIT == 0, "Gather waited on twice at once");
            match W::compare_exchange_weak(&self.state, old, old | Self::IN_WAIT) {
                Ok(_)    => return InWait(self),
                Err(cur) => old = cur,
            }
        }
    }

    pub fn keep<K: Send, A: Alloc + Copy + Send>(&self, value: K, alloc: A) -> Result<&K, AllocError> {
        let free = free_kept::<K, A>;
        let kept = Box::init_in(init_with(|| Kept { head: KeptHead { next: core::ptr::null_mut(), free }, alloc, value }),
                                alloc)?;
        let (kept, _) = Box::into_raw_with_allocator(kept);
        let mut next = self.kept.load(Ordering::Relaxed);
        loop {
            unsafe { (*kept).head.next = next };
            match self.kept.compare_exchange_weak(next, kept.cast(), Ordering::Release, Ordering::Relaxed) {
                Ok(_)    => break,
                Err(cur) => next = cur,
            }
        }
        Ok(unsafe { &(*kept).value })
    }

    /// Going: not waited on, its owner's ref the only one - no ref's out to
    /// put into it once it's gone.
    fn assert_drained(&self) {
        assert!(self.waited() || self.drained(), "a Gather dropped with refs out, unwaited: wait on it, or await it, first");
    }

    /// Waited on before: that wait is over, as a Completion's drop asserts.
    fn waited(&self) -> bool {
        W::load(&self.state, Ordering::Acquire) & Self::WAITED != 0
    }

    /// The wait's Completion: the Done born, with @waiter, then the owner's ref
    /// dropped - WAITED publishes the Done to the last put.
    fn start(&self, waiter: Wt) -> Completion<'_, Wt> {
        // SAFETY: written once, here, before WAITED; nothing reads it till then
        let c = Completion::new(unsafe { &mut *self.done.get() }, waiter);

        let mut old = W::load(&self.state, Ordering::Acquire);
        while let Err(cur) = W::compare_exchange_weak(&self.state, old, (old - 1) | Self::WAITED) {
            old = cur;
        }
        if (old - 1) & Self::COUNT == 0 {
            // no refs left to put: the one
            unsafe { self.done().complete() };
        }
        c
    }
}

struct InWait<'w, T: Fold, Wt: Waiter, W: Width>(&'w Gather<T, Wt, W>);

impl<T: Fold, Wt: Waiter, W: Width> Drop for InWait<'_, T, Wt, W> {
    fn drop(&mut self) {
        let state = &self.0.state;
        let mut old = W::load(state, Ordering::Relaxed);
        while let Err(cur) = W::compare_exchange_weak(state, old, old & !Gather::<T, Wt, W>::IN_WAIT) {
            old = cur;
        }
    }
}

/// Every ref put, and the result. Sleep::IDLE, for no hung task warnings;
/// freezable, for refs whose holders freeze in place - kthreads that do -
/// whose owner must too.
impl<T: Fold, W: Width> WaitSync for &Gather<T, waiter::Sync, W> {
    type Output = T;

    fn wait_sync(self, how: Sleep) -> T {
        let _w = self.begin_wait();
        if !self.waited() {
            self.start(waiter::Sync::current()).wait_sync(how);
        }
        T::result(&self.acc)
    }
}

impl<T: Fold, W: Width> Gather<T, waiter::Async, W> {
    /// Wait for every ref to be put, resumed @at, for the result.
    pub fn wait<'w>(&'w self, at: Resume<'w>) -> Resumed<'w, GatherWait<'w, T, W>> {
        GatherWait { c: None, w: self.begin_wait() }.resume_on(at)
    }
}

/// A Gather's wait, begun as it's made: its Done born with the task that
/// first polls it, unless it's been waited on before. In every task that
/// waits on a Gather, so a hand-rolled future - an async fn would hold the
/// Gather and @at twice.
pub struct GatherWait<'w, T: Fold, W: Width> {
    /* first: dropped unfinished, it waits for the Done before the wait ends */
    c: Option<Completion<'w, waiter::Async>>,
    w: InWait<'w, T, waiter::Async, W>,
}

impl<T: Fold, W: Width> Resumable for GatherWait<'_, T, W> {
    type Output = T;

    fn poll_resume(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        let g = this.w.0;
        if this.c.is_none() && !g.waited() {
            this.c = Some(g.start(waiter::Async::of(cx)));
        }
        if let Some(c) = &mut this.c {
            ready!(Pin::new(c).poll_resume(cx));
        }
        Poll::Ready(T::result(&g.acc))
    }
}

impl<T: Send, Wt: Waiter, W: Width> Gather<Vec<T>, Wt, W> {
    /// What's been put since the last take, in @out - emptied first - with
    /// refs still out: the puts move into the buffer @out had, which is
    /// given the room theirs had, so any yet to come still fit.
    pub fn take(&self, out: &mut Vec<T>) -> Result<(), AllocError> {
        out.clear();
        // only the owner - us - changes it
        let cap = self.acc.lock().capacity();
        if out.capacity() < cap {
            out.reserve(cap)?;
        }
        core::mem::swap(&mut *self.acc.lock(), out);
        Ok(())
    }
}

#[pinned_drop]
impl<T: Fold, Wt: Waiter, W: Width> PinnedDrop for Gather<T, Wt, W> {
    fn drop(self: Pin<&mut Self>) {
        self.assert_drained();
        let mut kept = self.kept.load(Ordering::Acquire);
        while !kept.is_null() {
            unsafe {
                let next = (*kept).next;
                ((*kept).free)(kept);
                kept = next;
            }
        }
    }
}

/// A ref on a Gather, for 'a: its Scope's borrow of it, or 'static, borrowing
/// nothing, from a pinned owner's. Put with a value, or dropped without one.
#[must_use = "a ref is put as soon as it's dropped"]
#[repr(transparent)]
#[derive(cstruct_macros::NonZeroWord)]
pub struct GatherRef<'a, T: Fold, Wt: Waiter, W: Width = u32>(
    NonNull<Gather<T, Wt, W>>,
    PhantomData<fn(&'a ()) -> &'a ()>,
);

// SAFETY: a Gather is atomics, and stays where it is until every ref is put;
// what's put crosses to the owner's thread, so T::Item: Send
unsafe impl<T: Fold, Wt: Waiter, W: Width> Send for GatherRef<'_, T, Wt, W> where T::Item: Send {}
unsafe impl<T: Fold, Wt: Waiter, W: Width> Sync for GatherRef<'_, T, Wt, W> where T::Item: Send {}

impl<'a, T: Fold, Wt: Waiter, W: Width> GatherRef<'a, T, Wt, W> {
    fn gather(&self) -> &Gather<T, Wt, W> {
        // SAFETY: a ref holds the Gather where it is: its Drop waits for it
        unsafe { self.0.as_ref() }
    }

    /// Another ref, for something this one's holder starts.
    pub fn get(&self) -> GatherRef<'a, T, Wt, W> {
        const { assert!(!T::RESERVES, "this Gather's refs are try_get(), by its owner") };
        self.gather().get_ref()
    }

    /// Fold @v into the result, and drop the ref.
    pub fn put(self, v: T::Item) {
        let g = ManuallyDrop::new(self);
        g.gather().put(Some(v));
    }

    /// The ref as a pointer, for C - an endio's private - to put with
    /// from_raw().put().
    pub fn into_raw(self) -> *const Gather<T, Wt, W> {
        ManuallyDrop::new(self).0.as_ptr()
    }

    /// The ref into_raw() made.
    ///
    /// # Safety
    /// @g is from into_raw() of a ref for 'a, and this is the one from_raw()
    /// of it.
    pub unsafe fn from_raw(g: *const Gather<T, Wt, W>) -> Self {
        GatherRef(NonNull::new(g.cast_mut()).expect("a GatherRef from_raw() of null"), PhantomData)
    }
}

impl<T: Fold, Wt: Waiter, W: Width> Drop for GatherRef<'_, T, Wt, W> {
    fn drop(&mut self) {
        self.gather().put(None);
    }
}

/// A borrow of a Gather, held till it's waited on: its refs are for 's. What's
/// in flight may borrow for 's - a bio a buffer, a task's home and future
/// (TaskSlot::start_in()), dropped before what it returns is put, which,
/// 'static, can't hold what it was lent. 's is never 'static: that'd take a
/// Gather never dropped.
///
/// Its Drop is the brand: 's is held till it's dropped, so what its refs
/// borrow outlives it - and it's waited on before then, as its Gather is.
pub struct Scope<'s, T: Fold, Wt: Waiter, W: Width = u32> {
    gather: &'s Gather<T, Wt, W>,
    _s:     PhantomData<fn(&'s ()) -> &'s ()>,
}

impl<'s, T: Fold, Wt: Waiter, W: Width> Scope<'s, T, Wt, W> {
    pub fn new(gather: &'s Gather<T, Wt, W>) -> Self {
        Scope { gather, _s: PhantomData }
    }

    /// A ref: one more thing in flight, before the wait.
    pub fn get(&self) -> GatherRef<'s, T, Wt, W> {
        self.gather.get_ref_for()
    }

    /// A ref, with room made for its put: for a Fold that RESERVES.
    pub fn try_get(&self) -> Result<GatherRef<'s, T, Wt, W>, AllocError> {
        self.gather.try_get_for()
    }
}

impl<T: Fold, Wt: Waiter, W: Width> core::ops::Deref for Scope<'_, T, Wt, W> {
    type Target = Gather<T, Wt, W>;

    fn deref(&self) -> &Gather<T, Wt, W> {
        self.gather
    }
}

impl<T: Fold, Wt: Waiter, W: Width> Drop for Scope<'_, T, Wt, W> {
    fn drop(&mut self) {
        self.gather.assert_drained();
    }
}
