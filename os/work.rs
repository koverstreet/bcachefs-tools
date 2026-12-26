// SPDX-License-Identifier: GPL-2.0

//! ReffedWork, CancelledWork and DelayedWork, the same in both builds, over
//! each one's workqueue - but their classes, in-kernel a lockdep class per
//! field.
//!
//! A FreezeInPlaceQueue is a workqueue whose work freezes in place: work that
//! may wait on work the freezer stops - a btree commit, on a journal write.
//! A WQ_FREEZABLE queue stops starting work, then waits for what's running
//! to finish, which that can't; and the freezer never freezes a worker. So
//! it isn't WQ_FREEZABLE, and its work runs in a FreezableScope (kthread.rs):
//! frozen in its freezable sleeps, as a freezable kthread is - or at once, if
//! it starts while the system's freezing. A work queued on one says so in its
//! type - FreezeInPlace<R>, its refs - and a task, in its Resume's tag. It
//! isn't a Queue, so it can't be handed where one is: a plain run on it
//! wouldn't freeze.

use super::{Queue, RawDelayedWork, RawWork, WorkFn, WqFlags, Workqueue};
use crate::os::kthread::{freezable_scope, FreezableScope};
use crate::util::alloc::AllocError;
use core::ffi::CStr;
use crate::c;
use crate::util::late::{Late, LateLock};
use crate::util::place::{Contained, Enclosing, OnePath, Path, Place, Within};
use crate::util::refcount::{RefGuard, TryRefcount};
use cstruct_macros::{Fields, MaybeZeroable};
use crate::os::time::{Coarse, Deadline};
use core::marker::PhantomData;
use pin_init::{pin_data, pin_init, pinned_drop};

/// A field's work's class: in-kernel its lockdep class - @key, named @name.
#[cfg(kernel)]
pub(crate) type WorkClass = (&'static core::ffi::CStr, core::pin::Pin<&'static kernel::sync::LockClassKey>);
#[cfg(not(kernel))]
pub(crate) type WorkClass = ();

/// A placed work's RawWork, running @func, of its field's @class.
#[cfg(kernel)]
fn raw_work(func: WorkFn, (name, key): WorkClass) -> impl ::pin_init::PinInit<RawWork> {
    RawWork::new(func, name, key)
}
#[cfg(not(kernel))]
fn raw_work(func: WorkFn, (): WorkClass) -> impl ::pin_init::PinInit<RawWork> {
    RawWork::new(func)
}

/// A ReffedWork's, CancelledWork's or DelayedWork's function - or an
/// RcuCallback's, util/rcu.rs - as a type, and
/// the field it runs from: for a field `w: ReffedWork<f, R>`, the parent's
/// #[derive(Init)] makes f - a braced struct, a type only, beside the fn f -
/// and this. At is that field's, and only its initializer makes a work of
/// Self.
pub trait WorkFunc: Sized {
    #[doc(hidden)]
    type At: Place<Base: Enclosing<Visible = <Self::At as Place>::Base>>;

    fn run(p: &<Self::At as Place>::Base);
}

/// The struct F's ReffedWork is the field of.
pub(crate) type Parent<F> = <<F as WorkFunc>::At as Place>::Base;

/// struct work_struct, queued and run holding refs; its field's type says
/// what: F the function, R the refs, by their paths from the struct it's in -
///
/// ```text
/// delete_work: ReffedWork<delete_unlinked, field!(super.writes)>,
/// ```
///
/// runs delete_unlinked(&FsSnapshots) holding a write ref of their Fs.
///
/// The parent's #[derive(Init)] makes it in place, holding the field's At:
/// so C's pointer to it is had back as the ReffedWork, and its container()
/// as the parent. Queued, it holds R's refs until the run's done - and the
/// first keeps the parent: see WorkRefs.
///
/// C has it by address - on the workqueue's lists while it's pending, no
/// borrow held - so it's never copied, cloned or moved: it's not Copy or
/// Clone, and !Unpin, checked below. A mem::swap() of two through &mut
/// parents would still move one: place.rs's known gap, Fs never had by &mut.
#[pin_data]
#[repr(C)]
#[derive(Fields)]
pub struct ReffedWork<F: WorkFunc, Refs> {
    #[pin]
    work:       RawWork,
    _placed_at: F::At,
    _r:         PhantomData<fn() -> Refs>,
}

// Not Copy, Clone or Unpin: an impl of either trait makes check()'s call
// resolve to two impls of NotImpl, and fail to compile.
const _: () = {
    trait NotImpl<A> {
        fn check() {}
    }
    impl<T: ?Sized> NotImpl<()> for T {}
    struct IsClone;
    struct IsUnpin;
    impl<T: ?Sized + Clone> NotImpl<IsClone> for T {}
    impl<T: ?Sized + Unpin> NotImpl<IsUnpin> for T {}

    #[allow(dead_code)]
    fn check<F: WorkFunc, R>() {
        let _ = <ReffedWork<F, R> as NotImpl<_>>::check;
        let _ = <CancelledWork<F> as NotImpl<_>>::check;
    }
};

impl<F: WorkFunc, R> Contained for ReffedWork<F, R>
where
    F::At: Place<Type = Self>,
{
    type Parent = Parent<F>;
    type AtField = crate::field!(_placed_at);
}

/// The refs a ReffedWork holds, by their paths from its parent P: one, or a
/// pair. The first's path is Within what the parent is in, so its ref keeps
/// the parent for the run; a second's count need only outlive the parent -
/// its path may go Through a BackRef. Taken in order; put in reverse, the
/// parent's keeper last - Held's drop order. Held is guards on the refs
/// tryget() takes, and adopt() makes. Or none: OnQueue.
pub trait WorkRefs<P> {
    /// The refs, held: put when it's dropped.
    type Held;

    /// What queue() is handed: the queue to run on - but OnQueue's, Own.
    type On<'a> where P: 'a;

    const FREEZE_IN_PLACE: bool = false;

    fn queue_of<'a>(p: &'a P, on: Self::On<'a>) -> &'a Queue;

    fn tryget(p: &P) -> Option<Self::Held>;

    /// # Safety
    /// The refs are held, from a tryget() whose Held was forgotten, and
    /// given up to this.
    unsafe fn adopt(p: &P) -> Self::Held;
}

impl<P, R: Path<P> + OnePath + Within> WorkRefs<P> for R
where
    R::To: TryRefcount,
{
    type Held = RefGuard<R::To>;
    type On<'a> = &'a Queue where P: 'a;

    fn queue_of<'a>(_: &'a P, on: &'a Queue) -> &'a Queue {
        on
    }

    fn tryget(p: &P) -> Option<Self::Held> {
        R::get(p).tryget()
    }

    unsafe fn adopt(p: &P) -> Self::Held {
        unsafe { RefGuard::adopt(R::get(p)) }
    }
}

// B's guard first, so it's put first
impl<P, A: Path<P> + Within, B: Path<P>> WorkRefs<P> for (A, B)
where
    A::To: TryRefcount,
    B::To: TryRefcount,
{
    type Held = (RefGuard<B::To>, RefGuard<A::To>);
    type On<'a> = &'a Queue where P: 'a;

    fn queue_of<'a>(_: &'a P, on: &'a Queue) -> &'a Queue {
        on
    }

    fn tryget(p: &P) -> Option<Self::Held> {
        let a = A::get(p).tryget()?;
        Some((B::get(p).tryget()?, a))
    }

    unsafe fn adopt(p: &P) -> Self::Held {
        unsafe { (RefGuard::adopt(B::get(p)), RefGuard::adopt(A::get(p))) }
    }
}

/// A ReffedWork's R that's no ref: Q, the path from the parent to the queue
/// it's run on - its own, queue(Own). A run can't outlive the parent, as
/// the parent drains its queue before it goes: the Fs's late queues, by its
/// teardown's stop_late(). That's the parent's to keep, unchecked.
pub struct OnQueue<Q>(PhantomData<Q>);

/// What queue() is handed for an OnQueue work: its queue's its own.
pub struct Own;

/// What an OnQueue's Q is: a workqueue, made late.
pub(crate) trait OwnQueue {
    const FREEZE_IN_PLACE: bool = false;

    fn queue(&self) -> &Queue;
}

impl<L: LateLock> OwnQueue for Late<Workqueue, L> {
    fn queue(&self) -> &Queue {
        self
    }
}

impl<L: LateLock> OwnQueue for Late<FreezeInPlaceWorkqueue, L> {
    const FREEZE_IN_PLACE: bool = true;

    fn queue(&self) -> &Queue {
        (**self).queue()
    }
}

impl<P, Q: Path<P> + OnePath + Within> WorkRefs<P> for OnQueue<Q>
where
    Q::To: OwnQueue + 'static,
{
    type Held = ();
    type On<'a> = Own where P: 'a;

    const FREEZE_IN_PLACE: bool = <Q::To as OwnQueue>::FREEZE_IN_PLACE;

    fn queue_of<'a>(p: &'a P, _: Own) -> &'a Queue {
        Q::get(p).queue()
    }

    fn tryget(_: &P) -> Option<()> {
        Some(())
    }

    unsafe fn adopt(_: &P) {}
}

/// A workqueue whose work freezes in place, by reference.
#[repr(transparent)]
pub struct FreezeInPlaceQueue(Queue);

impl FreezeInPlaceQueue {
    pub(crate) fn queue(&self) -> &Queue {
        &self.0
    }

    /// Everything queued run, and what that queues: drain_workqueue().
    pub fn drain(&self) {
        self.0.drain()
    }
}

/// A FreezeInPlaceQueue owned: a Workqueue that isn't WQ_FREEZABLE.
#[derive(MaybeZeroable)]
pub struct FreezeInPlaceWorkqueue(Workqueue);

impl FreezeInPlaceWorkqueue {
    pub fn new(name: &CStr, flags: WqFlags, max_active: i32) -> Result<Self, AllocError> {
        assert!(!flags.contains(WqFlags::FREEZABLE), "a freeze in place workqueue that's WQ_FREEZABLE");
        Ok(Self(Workqueue::new(name, flags, max_active)?))
    }
}

impl core::ops::Deref for FreezeInPlaceWorkqueue {
    type Target = FreezeInPlaceQueue;

    fn deref(&self) -> &FreezeInPlaceQueue {
        let q: &Queue = &self.0;
        // SAFETY: repr(transparent)
        unsafe { &*core::ptr::from_ref(q).cast() }
    }
}

impl crate::util::late::LateInit for FreezeInPlaceWorkqueue {
    fn is_made(&self) -> bool {
        self.0.is_some()
    }
}

impl crate::util::late::LateStop for FreezeInPlaceWorkqueue {
    fn stop(&self) {
        crate::util::late::LateStop::stop(&self.0)
    }
}

/// R's refs, for a work queued on a FreezeInPlaceQueue - handed it, as a
/// plain R is its Queue - whose runs freeze in place.
pub struct FreezeInPlace<R>(PhantomData<R>);

impl<P, R: WorkRefs<P>> WorkRefs<P> for FreezeInPlace<R> {
    type Held = R::Held;
    type On<'a> = &'a FreezeInPlaceQueue where P: 'a;

    const FREEZE_IN_PLACE: bool = true;

    fn queue_of<'a>(_: &'a P, on: &'a FreezeInPlaceQueue) -> &'a Queue {
        on.queue()
    }

    fn tryget(p: &P) -> Option<Self::Held> {
        R::tryget(p)
    }

    unsafe fn adopt(p: &P) -> Self::Held {
        unsafe { R::adopt(p) }
    }
}

/// The scope a run of R's work runs in.
fn run_scope<P, R: WorkRefs<P>>() -> Option<FreezableScope> {
    R::FREEZE_IN_PLACE.then(freezable_scope)
}

impl<F: WorkFunc, R: WorkRefs<Parent<F>>> ReffedWork<F, R>
where
    F::At: Place<Type = Self>,
{
    /// Run F on @on's queue, holding R's refs: false if they can't all be had
    /// - tryget(). Queued already, the pending run's refs are the ones
    /// there'll be.
    pub fn queue<'a>(&'a self, on: R::On<'a>) -> bool {
        let p = self.container();
        let wq = R::queue_of(p, on);
        // taken first: the run can start, and put them, as soon as it's queued
        let Some(r) = R::tryget(p) else { return false };
        if unsafe { self.work.queue(wq) } {
            // the run's, which adopts them
            core::mem::forget(r);
        }
        // else put: the pending run has its own
        true
    }

    /// Its last queueing run: flush_work().
    pub fn flush(&self) {
        self.work.flush()
    }

    /// Not queued any more, and not running - waiting out a run that is:
    /// cancel_work_sync(). A pending run taken off has its refs put. Whether
    /// it was pending.
    pub fn cancel_sync(&self) -> bool {
        let pending = self.work.cancel_sync();
        if pending {
            // SAFETY: the refs queue() took for the run taken off
            drop(unsafe { R::adopt(self.container()) });
        }
        pending
    }

    /// Whether it's queued or running, as of the look: work_busy().
    pub fn busy(&self) -> bool {
        self.work.busy()
    }

    /// # Safety
    /// @work is a ReffedWork<F, R>'s, queued by queue(), holding its refs.
    unsafe extern "C" fn work_fn(work: *mut c::work_struct) {
        let _freezable = run_scope::<Parent<F>, R>();
        // SAFETY: only a ReffedWork<F, R> runs its work_fn - its work_struct
        // first - and the refs it holds keep its parent
        let p = unsafe { (*work.cast::<Self>()).container() };
        // SAFETY: the refs queue() took for this run: put as it ends, their
        // last touch of the parent
        let _r = unsafe { R::adopt(p) };
        F::run(p);
    }

    /// INIT_WORK(), of the field's class - in-kernel its lockdep class, a
    /// static per field in the parent's #[derive(Init)].
    #[doc(hidden)]
    pub fn new<E: From<core::convert::Infallible>>(at: F::At, class: WorkClass)
        -> impl ::pin_init::PinInit<Self, E>
    {
        pin_init!(Self { work <- raw_work(Self::work_fn, class), _placed_at: at, _r: PhantomData }? E)
    }
}

/// struct work_struct, placed as a ReffedWork is, holding no ref: F run on
/// the queue it's handed. What keeps the parent for the run is its drop,
/// which cancels it - waiting out a run under way, which reaches the parent:
/// so it's the parent's first field, dropped before the fields the run uses.
/// #[derive(Init)] makes it nowhere else. A parent's own Drop runs before
/// its fields', so what the run needs mustn't go there.
#[pin_data(PinnedDrop)]
#[repr(C)]
#[derive(Fields)]
pub struct CancelledWork<F: WorkFunc> {
    #[pin]
    work:       RawWork,
    _placed_at: F::At,
}

impl<F: WorkFunc> Contained for CancelledWork<F>
where
    F::At: Place<Type = Self>,
{
    type Parent = Parent<F>;
    type AtField = crate::field!(_placed_at);
}

impl<F: WorkFunc> CancelledWork<F>
where
    F::At: Place<Type = Self>,
{
    /// Run F on @wq. Queued already, the pending run is the one there'll be.
    pub(crate) fn queue(&self, wq: &Queue) -> bool {
        unsafe { self.work.queue(wq) }
    }

    /// queue(), run on CPU @cpu: queue_work_on().
    pub(crate) fn queue_on(&self, wq: &Queue, cpu: u32) -> bool {
        unsafe { self.work.queue_on(wq, cpu) }
    }

    /// Its last queueing run: flush_work().
    pub(crate) fn flush(&self) {
        self.work.flush()
    }

    /// # Safety
    /// @work is a CancelledWork<F>'s, queued by queue().
    unsafe extern "C" fn work_fn(work: *mut c::work_struct) {
        F::run(unsafe { (*work.cast::<Self>()).container() });
    }

    /// INIT_WORK(), of the field's class.
    #[doc(hidden)]
    pub(crate) fn new<E: From<core::convert::Infallible>>(at: F::At, class: WorkClass)
        -> impl ::pin_init::PinInit<Self, E>
    {
        pin_init!(Self { work <- raw_work(Self::work_fn, class), _placed_at: at }? E)
    }
}

#[pinned_drop]
impl<F: WorkFunc> PinnedDrop for CancelledWork<F> {
    fn drop(self: core::pin::Pin<&mut Self>) {
        self.work.cancel_sync();
    }
}

/// A field's delayed work's class: in-kernel its work's lockdep class, and its
/// timer's.
#[cfg(kernel)]
pub(crate) type DelayedClass = (WorkClass, WorkClass);
#[cfg(not(kernel))]
pub(crate) type DelayedClass = ();

/// A placed delayed work's RawDelayedWork, running @func, of its field's
/// @class.
#[cfg(kernel)]
fn raw_delayed_work(func: WorkFn, ((name, key), (timer_name, timer_key)): DelayedClass)
    -> impl ::pin_init::PinInit<RawDelayedWork>
{
    RawDelayedWork::new(func, name, key, timer_name, timer_key)
}
#[cfg(not(kernel))]
fn raw_delayed_work(func: WorkFn, (): DelayedClass) -> impl ::pin_init::PinInit<RawDelayedWork> {
    RawDelayedWork::new(func)
}

/// struct delayed_work, placed as a ReffedWork is: F run after a delay,
/// holding its Refs - or on its OnQueue - from its queueing to the run's end:
///
/// ```text
/// counters_recent: DelayedWork<recent_counters, field!(ro_ref)>,
/// ```
///
/// A cancel that takes off a pending run puts the refs it held.
#[pin_data]
#[repr(C)]
#[derive(Fields)]
pub struct DelayedWork<F: WorkFunc, Refs> {
    #[pin]
    work:       RawDelayedWork,
    _placed_at: F::At,
    _r:         PhantomData<fn() -> Refs>,
}

impl<F: WorkFunc, Refs> Contained for DelayedWork<F, Refs>
where
    F::At: Place<Type = Self>,
{
    type Parent = Parent<F>;
    type AtField = crate::field!(_placed_at);
}

impl<F: WorkFunc, Refs: WorkRefs<Parent<F>>> DelayedWork<F, Refs>
where
    F::At: Place<Type = Self>,
{
    /// Run F on @on's queue at @at, holding its Refs: queue_delayed_work().
    /// False if they can't all be had, as ReffedWork's. Queued already, that
    /// run, and its refs, are the ones there'll be.
    pub fn queue<'a>(&'a self, on: Refs::On<'a>, at: Deadline<Coarse>) -> bool {
        let p = self.container();
        let wq = Refs::queue_of(p, on);
        let Some(r) = Refs::tryget(p) else { return false };
        if unsafe { self.work.queue(wq, at) } {
            core::mem::forget(r);
        }
        true
    }

    /// queue(), re-armed for @at if it was queued: mod_delayed_work().
    pub fn modify<'a>(&'a self, on: Refs::On<'a>, at: Deadline<Coarse>) -> bool {
        let p = self.container();
        let wq = Refs::queue_of(p, on);
        let Some(r) = Refs::tryget(p) else { return false };
        if !unsafe { self.work.modify(wq, at) } {
            // queued anew: the run's
            core::mem::forget(r);
        }
        true
    }

    /// Not queued any more - a run under way still runs:
    /// cancel_delayed_work(). Whether it was pending.
    pub fn cancel(&self) -> bool {
        self.put_cancelled(self.work.cancel())
    }

    /// Not queued any more, and not running - waiting out a run that is:
    /// cancel_delayed_work_sync(). Whether it was pending.
    pub fn cancel_sync(&self) -> bool {
        self.put_cancelled(self.work.cancel_sync())
    }

    fn put_cancelled(&self, pending: bool) -> bool {
        if pending {
            // SAFETY: the refs queue() took for the run taken off
            drop(unsafe { Refs::adopt(self.container()) });
        }
        pending
    }

    /// # Safety
    /// @work is a DelayedWork<F, Refs>'s, queued by queue() or modify(), holding
    /// its refs.
    unsafe extern "C" fn work_fn(work: *mut c::work_struct) {
        let _freezable = run_scope::<Parent<F>, Refs>();
        // SAFETY: only a DelayedWork<F, Refs> runs its work_fn - its delayed_work
        // first, and that's work_struct first - and the refs it holds keep
        // its parent
        let p = unsafe { (*work.cast::<Self>()).container() };
        // SAFETY: the refs queue() took for this run
        let _r = unsafe { Refs::adopt(p) };
        F::run(p);
    }

    /// INIT_DELAYED_WORK(), of the field's class.
    #[doc(hidden)]
    pub fn new<E: From<core::convert::Infallible>>(at: F::At, class: DelayedClass)
        -> impl ::pin_init::PinInit<Self, E>
    {
        pin_init!(Self { work <- raw_delayed_work(Self::work_fn, class), _placed_at: at, _r: PhantomData }? E)
    }
}
