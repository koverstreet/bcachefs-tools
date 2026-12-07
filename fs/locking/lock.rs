// SPDX-License-Identifier: GPL-2.0

use core::cell::UnsafeCell;
use core::ffi::CStr;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::{offset_of, ManuallyDrop};
use core::ops::{Deref, DerefMut};
use crate::os::lockdep::LockClass;
use crate::typeinfo::{Shape, StructInfo, TypeInfo};
use crate::util::alloc::init_at;
use crate::util::place::{name, Contained, Field, FieldOf, Here, Path, PathField, Place, Placed,
    RefValue, Wrapper};
use super::publish::{Publish, Published};
use crate::util::refcount::AtomicRef;
use crate::util::sharing::{self, Sharing};
use crate::data_structures::{array_vec::LenUint, dst_array::DstArray};
use crate::util::vstructs::{align_max, SelfSized, VStructError};

/// A lock's state, and how it's initialized and torn down - whatever kind of
/// lock it is, which the traits over this one say. All of its state is
/// interior-mutable - the kernel's locks are Opaques, ours atomics - so it's
/// taken and released through a shared reference. It's a lock once init() has
/// run on it - a zeroed kernel mutex's wait list is null - which is before
/// anything takes it: Locked::new()'s, or for one zeroed, init_zeroed().
pub trait RawLockBase {
    /// What releasing it needs: the interrupt state spin_lock_irqsave()
    /// saved, the memalloc flags a Noio saved, or nothing.
    type GuardState;
    /// init()'s, for a lock that allocates: Infallible otherwise.
    type InitError;

    /// In lockdep class @key, named @name, at @l - uninitialized or zeroed
    /// memory, which nothing else reaches until it returns; pinned from here
    /// on.
    unsafe fn init(l: *mut Self, name: &'static CStr, key: LockClass)
        -> Result<(), Self::InitError>;

    /// For a lock that allocates; nothing holds it or will.
    unsafe fn destroy(&self) {}
}

/// A lock taken and released whole, by one holder at a time: lock() excludes
/// every other holder until unlock().
pub trait RawLock: RawLockBase {
    fn lock(&self) -> Self::GuardState;

    /// Held, as lock() took it, with the state it returned.
    unsafe fn unlock(&self, g: Self::GuardState);

    /// That it's held exclusively - lockdep_assert_held(), and
    /// lockdep_assert_held_write() for a lock readers can share: a reader
    /// holding it isn't enough.
    fn assert_held(&self);
}

/// A RawLock that can be tried: taken only if no one holds it, as lock() takes
/// it; when None, nothing's taken, and nothing's left to release.
pub trait RawTryLock: RawLock {
    fn try_lock(&self) -> Option<Self::GuardState>;
}

/// A RawTryLock that can be waited for, for up to @timeout jiffies.
pub trait RawTimedLock: RawTryLock {
    fn try_lock_timeout(&self, timeout: usize) -> Option<Self::GuardState>;
}

/// A RawLock that can be taken as one of several of its lockdep class held
/// at once - the others' order keeping them apart - each a subclass: lock(),
/// but for what lockdep is told.
pub trait RawNestedLock: RawLock {
    fn lock_nested(&self, subclass: u32) -> Self::GuardState;
}

/// A lock readers share, whatever else it has - RawRwLock's writer,
/// RawSixLock's intent and write: lock_read() excludes only what writes,
/// until unlock_read().
pub trait RawReadLock: RawLockBase {
    fn lock_read(&self) -> Self::GuardState;

    /// Held for read, as lock_read() took it, with the state it returned.
    unsafe fn unlock_read(&self, g: Self::GuardState);
}

/// A RawReadLock that can be tried: taken only if no writer holds it; when
/// None, nothing's taken, and nothing's left to release.
pub trait RawTryReadLock: RawReadLock {
    fn try_lock_read(&self) -> Option<Self::GuardState>;
}

/// A RawLock that readers can share: RawLock's lock() and unlock() are the
/// writer's, alone.
pub trait RawRwLock: RawLock + RawReadLock {
    /// lockdep_assert_held(): by a reader or the writer.
    fn assert_held_any(&self);
}

/// A six lock: read; intent, shared with readers but held by one at a time;
/// and write, which only the intent holder takes, excluding readers. Not a
/// RawLock: there's no taking it alone but through intent, which is how an
/// intent holder gets to write without deadlocking against another.
pub trait RawSixLock: RawReadLock {
    fn lock_intent(&self) -> Self::GuardState;

    /// Held for intent, as lock_intent() took it, with the state it returned.
    unsafe fn unlock_intent(&self, g: Self::GuardState);

    /// By the intent holder.
    unsafe fn lock_write(&self) -> Self::GuardState;

    /// Held for write, by the intent holder, before its unlock_intent().
    unsafe fn unlock_write(&self, g: Self::GuardState);
}

/// Lock @R, and a LockedBy's two halves beside it: @G, protected - reached
/// only with it held, its guard derefs to it - and @P, published: anyone's,
/// the lock derefs to it, held or not; written through the guard's
/// published(), so the lock a writer holds is the one it's in. P comes first,
/// at its alignment - a cacheline, for the journal's - so G follows the lock
/// with nothing between them; G last, so it can be a DST, what ends a
/// SelfSized value. Not a LockedBy in it: one would put P between them.
#[repr(C)]
#[rustc_has_incoherent_inherent_impls]
pub struct Locked<R: RawLockBase, G: ?Sized = (), P = ()> {
    published: Published<P>,
    raw:       R,
    // pinned - a kernel lock mustn't move - in a PhantomData: a bare
    // PhantomPinned isn't FFI-safe in a repr(C) struct, and C's hold these
    _pin:      PhantomData<PhantomPinned>,
    protected: UnsafeCell<G>,
}

unsafe impl<R: RawLockBase, G, P> Wrapper for Locked<R, G, P> {
    type Inner = G;
    const INNER_OFFSET: usize = offset_of!(Self, protected);
}

// G is had by one thread at a time, as a std Mutex's; P is every thread's.
// read() shares G, so it wants G: Sync.
unsafe impl<R: RawLockBase + Send, G: ?Sized + Send, P: Send> Send for Locked<R, G, P> {}
unsafe impl<R: RawLockBase + Sync, G: ?Sized + Send, P: Sync> Sync for Locked<R, G, P> {}

// what's published, by path, as anyone reads it: a field of it is had through
// field!(published.x)
unsafe impl<R: RawLockBase, G: ?Sized, P: Publish> Field<{ name("published") }> for Locked<R, G, P> {
    type Type = P::Peek;
    const OFFSET: usize = offset_of!(Self, published);
}

impl<R: RawLockBase, G: ?Sized, P: Publish> PathField<{ name("published") }> for Locked<R, G, P> {}

impl<R: RawLockBase, G: ?Sized, P> Locked<R, G, P> {
    /// new_lock!()'s, which has a static lockdep key per call site.
    #[doc(hidden)]
    pub fn new(g: G, p: P, name: &'static CStr, key: LockClass)
        -> impl ::pin_init::PinInit<Self, R::InitError>
    where
        G: Sized,
    {
        // If init() fails, nothing's written to drop.
        unsafe {
            ::pin_init::pin_init_from_closure(move |slot: *mut Self| {
                R::init(&raw mut (*slot).raw, name, key)?;
                (&raw mut (*slot).protected).write(UnsafeCell::new(g));
                (&raw mut (*slot).published).write(Published::new(p));
                Ok(())
            })
        }
    }

    /// new(), with @g initialized in place: for a G too big to build on the
    /// stack and move in - new_lock!(<- init). For a lock whose init() can't
    /// fail, so that nothing's left to undo if @g's does.
    #[doc(hidden)]
    pub fn new_init<E>(g: impl ::pin_init::PinInit<G, E>, p: P, name: &'static CStr, key: LockClass)
        -> impl ::pin_init::PinInit<Self, E>
    where
        R: RawLockBase<InitError = core::convert::Infallible>,
    {
        unsafe {
            ::pin_init::pin_init_from_closure(move |slot: *mut Self| {
                let Ok(()) = R::init(&raw mut (*slot).raw, name, key);
                init_at(g, UnsafeCell::raw_get(&raw const (*slot).protected))?;
                (&raw mut (*slot).published).write(Published::new(p));
                Ok(())
            })
        }
    }

    /// A Locked for a static: @g and @p, the raw lock zeroed - a kernel lock
    /// can't be made in a const - until init_zeroed().
    ///
    /// # Safety
    /// Zeroes are a valid R, if not a lock yet: init_zeroed() runs before
    /// anything takes it.
    pub const unsafe fn uninit(g: G, p: P) -> Self
    where
        G: Sized,
    {
        Self {
            raw:       unsafe { core::mem::zeroed() },
            protected: UnsafeCell::new(g),
            published: Published::new(p),
            _pin:      PhantomData,
        }
    }

    /// For a Locked in zeroed memory that new() can't reach - a static, or
    /// uninit()'s: its raw lock initialized in place.
    ///
    /// # Safety
    /// Once, before anything takes it, its G and P valid - zeroed, or
    /// uninit()'s.
    pub unsafe fn init_zeroed(&self, name: &'static CStr, key: LockClass) -> Result<(), R::InitError> {
        unsafe { R::init(core::ptr::from_ref(&self.raw).cast_mut(), name, key) }
    }
}

impl<R: RawLock, G: ?Sized, P> Locked<R, G, P> {
    pub fn lock(&self) -> ExclusiveGuard<'_, R, G, P> {
        Held::new(self, self.raw.lock())
    }

    /// lock(), as lockdep subclass @subclass: for locks of one class taken
    /// together, always in the same order.
    pub fn lock_nested(&self, subclass: u32) -> ExclusiveGuard<'_, R, G, P>
    where
        R: RawNestedLock,
    {
        Held::new(self, self.raw.lock_nested(subclass))
    }

    /// lock(), if no one holds it.
    pub fn try_lock(&self) -> Option<ExclusiveGuard<'_, R, G, P>>
    where
        R: RawTryLock,
    {
        Some(Held::new(self, self.raw.try_lock()?))
    }

    /// lock(), if it's free within @timeout jiffies.
    pub fn try_lock_timeout(&self, timeout: usize) -> Option<ExclusiveGuard<'_, R, G, P>>
    where
        R: RawTimedLock,
    {
        Some(Held::new(self, self.raw.try_lock_timeout(timeout)?))
    }

    /// Held exclusively - by the writer, for a lock readers share.
    pub fn assert_held(&self) {
        self.raw.assert_held()
    }

    /// What it protects, unlocked: for a racy peek, one that can live with
    /// what it reads changing under it.
    pub fn data_ptr(&self) -> *const G {
        self.protected.get()
    }

    /// What it protects, had by &mut - no one else's to lock.
    pub fn get_mut(&mut self) -> &mut G {
        self.protected.get_mut()
    }
}

impl<R: RawLockBase, G: ?Sized, P: Publish> Deref for Locked<R, G, P> {
    type Target = P::Peek;

    fn deref(&self) -> &P::Peek {
        &self.published
    }
}

impl<R: RawReadLock, G: ?Sized + Sync, P> Locked<R, G, P> {
    pub fn read(&self) -> SharedGuard<'_, R, G, P> {
        Held::new(self, self.raw.lock_read())
    }

    /// read(), if no writer holds it.
    pub fn try_read(&self) -> Option<SharedGuard<'_, R, G, P>>
    where
        R: RawTryReadLock,
    {
        Some(Held::new(self, self.raw.try_lock_read()?))
    }
}

impl<R: RawRwLock, G: ?Sized + Sync, P> Locked<R, G, P> {
    pub fn write(&self) -> ExclusiveGuard<'_, R, G, P> {
        self.lock()
    }

    pub fn assert_held_any(&self) {
        self.raw.assert_held_any()
    }
}

impl<R: RawSixLock, G: ?Sized + Sync, P> Locked<R, G, P> {
    pub fn intent(&self) -> SharedGuard<'_, R, G, P, SixIntent> {
        Held::new(self, self.raw.lock_intent())
    }
}

impl<R: RawLockBase, G: ?Sized, P> Drop for Locked<R, G, P> {
    fn drop(&mut self) {
        unsafe { self.raw.destroy() }
    }
}

impl<R: RawLockBase, G, P, A> Placed<Locked<R, G, P>, A> {
    /// As Locked::get_mut(): the lock stays where it is.
    pub fn get_mut(&mut self) -> &mut G {
        unsafe { &mut *self.protected.get() }
    }
}

/// A lock and what it covers, as its guards reach them: G, protected, and P,
/// published - anyone's.
///
/// # Safety
/// protected() is reached only through a guard of raw() - by &mut only
/// through one held alone - or through a &mut Self.
pub unsafe trait AsLocked {
    type R: RawLockBase;
    type G: ?Sized;
    type P;
    fn raw(&self) -> &Self::R;
    fn protected(&self) -> &UnsafeCell<Self::G>;
    fn published(&self) -> &Published<Self::P>;
}

// G is reached only through its guards, and get_mut()
unsafe impl<R: RawLockBase, G: ?Sized, P> AsLocked for Locked<R, G, P> {
    type R = R;
    type G = G;
    type P = P;
    fn raw(&self) -> &R {
        &self.raw
    }
    fn protected(&self) -> &UnsafeCell<G> {
        &self.protected
    }
    fn published(&self) -> &Published<P> {
        &self.published
    }
}

impl<R: RawLockBase, H, T, L: LenUint, P> Locked<R, DstArray<H, T, L>, P> {
    /// The array's offset: past the lock, at its alignment, as repr(C) lays
    /// it out.
    const G_AT: usize = (offset_of!(Self, raw) + size_of::<R>()).next_multiple_of(DstArray::<H, T, L>::ALIGN);
}

// The array's, from G_AT: what's before it is sized, and the array says how
// long it is - a pointer to it is one to Self, its tail.
unsafe impl<R: RawLockBase, H, T, L: LenUint, P> SelfSized for Locked<R, DstArray<H, T, L>, P> {
    const ALIGN: usize = align_max(align_max(align_of::<P>(), align_of::<R>()), DstArray::<H, T, L>::ALIGN);
    const MIN_BYTES: usize = (Self::G_AT + DstArray::<H, T, L>::MIN_BYTES).next_multiple_of(Self::ALIGN);

    unsafe fn from_thin(p: *const ()) -> *const Self {
        unsafe { (DstArray::<H, T, L>::from_thin(p.byte_add(Self::G_AT)) as *const Self).byte_sub(Self::G_AT) }
    }

    fn len_in(b: &[u8]) -> Result<usize, VStructError> {
        let ty = core::any::type_name::<Self>();
        if b.as_ptr() as usize % Self::ALIGN != 0 {
            return Err(VStructError::Misaligned { ty, align: Self::ALIGN });
        }
        let g = b.get(Self::G_AT..).ok_or(VStructError::Overrun { ty, want: Self::G_AT, have: b.len() })?;
        let len = (Self::G_AT + DstArray::<H, T, L>::len_in(g)?).next_multiple_of(Self::ALIGN);
        if len > b.len() {
            return Err(VStructError::Overrun { ty, want: len, have: b.len() });
        }
        Ok(len)
    }
}

/// A lock placed in its parent, at A: its guards carry A, so a guard knows
/// where its lock is.
impl<C: AsLocked, A> Placed<C, A> {
    pub fn lock(&self) -> Held<'_, C, Exclusive, A>
    where
        C::R: RawLock,
    {
        let l: &C = self;
        Held::new(l, l.raw().lock())
    }

    pub fn try_lock(&self) -> Option<Held<'_, C, Exclusive, A>>
    where
        C::R: RawTryLock,
    {
        let l: &C = self;
        Some(Held::new(l, l.raw().try_lock()?))
    }

    pub fn read(&self) -> Held<'_, C, Shared, A>
    where
        C::R: RawReadLock,
        C::G: Sync,
    {
        let l: &C = self;
        Held::new(l, l.raw().lock_read())
    }

    pub fn write(&self) -> Held<'_, C, Exclusive, A>
    where
        C::R: RawRwLock,
        C::G: Sync,
    {
        let l: &C = self;
        Held::new(l, l.raw().lock())
    }
}

/// How a guard's lock is released: which of its kind's unlocks. A guard's
/// type says how it was taken - a six lock's read and intent are both shared,
/// and released differently.
pub trait Unlock<R: RawLockBase> {
    /// # Safety
    /// @raw is held as this unlock releases, taken with @state.
    unsafe fn unlock(raw: &R, state: R::GuardState);
}

/// RawLock's unlock().
pub struct Exclusive;

impl<R: RawLock> Unlock<R> for Exclusive {
    unsafe fn unlock(raw: &R, state: R::GuardState) {
        unsafe { raw.unlock(state) }
    }
}

/// RawReadLock's unlock_read().
pub struct Shared;

impl<R: RawReadLock> Unlock<R> for Shared {
    unsafe fn unlock(raw: &R, state: R::GuardState) {
        unsafe { raw.unlock_read(state) }
    }
}

pub struct SixIntent;

impl<R: RawSixLock> Unlock<R> for SixIntent {
    unsafe fn unlock(raw: &R, state: R::GuardState) {
        unsafe { raw.unlock_intent(state) }
    }
}

/// Back to intent alone.
pub struct SixWrite;

impl<R: RawSixLock> Unlock<R> for SixWrite {
    unsafe fn unlock(raw: &R, state: R::GuardState) {
        unsafe { raw.unlock_write(state) }
    }
}

/// Write and the intent under it, held by one guard: released, both go.
pub struct SixWriteIntent;

impl<R: RawSixLock<GuardState = ()>> Unlock<R> for SixWriteIntent {
    unsafe fn unlock(raw: &R, (): ()) {
        unsafe {
            raw.unlock_write(());
            raw.unlock_intent(());
        }
    }
}

/// An Unlock of a mode no other holder shares: its guard has G by &mut.
pub trait Excludes {}

impl Excludes for Exclusive {}
impl Excludes for SixWrite {}
impl Excludes for SixWriteIntent {}

/// What releasing @L's lock needs.
type StateOf<L> = <<L as AsLocked>::R as RawLockBase>::GuardState;

/// A held lock, held as @U says - alone if it Excludes: released when
/// dropped, by @U, if it was taken for the guard. Not Send: released by the
/// task that took it, as lockdep checks - and a spin_lock_irqsave()'s
/// interrupt state is its CPU's. @A is the lock's place, a Placed<L, A>'s,
/// or () for a lock that isn't placed.
#[must_use = "the lock is released as soon as the guard is dropped"]
#[rustc_has_incoherent_inherent_impls]
pub struct Held<'a, L: AsLocked + ?Sized, U: Unlock<L::R>, A = ()> {
    lock:      &'a L,
    state:     ManuallyDrop<StateOf<L>>,
    _not_send: PhantomData<(*mut (), U, A)>,
}

pub type ExclusiveGuard<'a, R, G = (), P = (), U = Exclusive, A = ()> = Held<'a, Locked<R, G, P>, U, A>;
pub type SharedGuard<'a, R, G = (), P = (), U = Shared, A = ()> = Held<'a, Locked<R, G, P>, U, A>;

impl<'a, L: AsLocked + ?Sized, U: Unlock<L::R>> Held<'a, L, U> {
    /// # Safety
    /// @lock is held as @U releases, taken with @state.
    pub(super) unsafe fn from_held(lock: &'a L, state: StateOf<L>) -> Self {
        Self::new(lock, state)
    }
}

impl<'a, L: AsLocked + ?Sized, U: Unlock<L::R>, A> Held<'a, L, U, A> {
    /// Of @lock, just taken, as @U releases, with @state - placed at @A, if
    /// it was taken through the Placed<L, A>.
    fn new(lock: &'a L, state: StateOf<L>) -> Self {
        Held { lock, state: ManuallyDrop::new(state), _not_send: PhantomData }
    }

    pub fn lock(&self) -> &'a L {
        self.lock
    }
}

impl<L: AsLocked + ?Sized, U: Unlock<L::R> + Excludes, A> Held<'_, L, U, A> {
    /// Borrows the guard mutably, so writers had through it are one at a time:
    /// a FakePlaceRef held across another's store is caught, as far as it can
    /// be.
    pub fn published(&mut self) -> &<L::P as Publish>::Mut
    where
        L::P: Publish,
    {
        unsafe { self.lock.published().writer() }
    }

    /// The guard's G and published() at once: borrowing it once for both.
    pub fn parts(&mut self) -> (&mut L::G, &<L::P as Publish>::Mut)
    where
        L::P: Publish,
    {
        unsafe { (&mut *self.lock.protected().get(), self.lock.published().writer()) }
    }
}

impl<'a, L: AsLocked<R: RawRwLock> + ?Sized, A> Held<'a, L, Shared, A> {
    /// Write, for a guard whose own hold its caller has let go: placed as it is.
    pub(super) fn write_placed(&self) -> Held<'a, L, Exclusive, A> {
        Held::new(self.lock, self.lock.raw().lock())
    }
}

impl<L: AsLocked<R: RawSixLock> + ?Sized, A> Held<'_, L, SixIntent, A> {
    /// Write, with intent held: G exclusively, once readers drain. Borrows
    /// the guard mutably, so nothing had through it as intent is held across;
    /// dropped, back to intent alone.
    pub fn write(&mut self) -> Held<'_, L, SixWrite, A> {
        Held::new(self.lock, unsafe { self.lock.raw().lock_write() })
    }
}

impl<L: AsLocked + ?Sized, U: Unlock<L::R>, A> Deref for Held<'_, L, U, A> {
    type Target = L::G;

    fn deref(&self) -> &L::G {
        unsafe { &*self.lock.protected().get() }
    }
}

impl<L: AsLocked + ?Sized, U: Unlock<L::R> + Excludes, A> DerefMut for Held<'_, L, U, A> {
    fn deref_mut(&mut self) -> &mut L::G {
        unsafe { &mut *self.lock.protected().get() }
    }
}

impl<L: AsLocked + ?Sized, U: Unlock<L::R>, A> Drop for Held<'_, L, U, A> {
    fn drop(&mut self) {
        unsafe { U::unlock(self.lock.raw(), ManuallyDrop::take(&mut self.state)) }
    }
}

/// What a LockedBy names for its L, and is had through: a placed lock's
/// guard, by the lock's place. Its root is where paths to what it covers
/// start: the struct its lock is placed in. So writer::<field!(opts)>() of an
/// sb_lock guard is its own filesystem's opts - nothing to check.
///
/// get_of() and the rest are had by reference instead, for a LockedBy no path
/// reaches - a device's, under its filesystem's lock: checked to name this
/// guard's place, but not that it's this lock - not another filesystem's.
///
/// While one lives, what Name names is held - shared, or alone if Alone - and
/// root() is the struct it's in.
pub trait Guard {
    type Name;
    type Root;

    fn root(&self) -> &Self::Root;

    fn writer<'g, F>(&'g self) -> &'g <<F::To as AsLockedBy>::P as Publish>::Mut
    where
        F: Path<Self::Root>,
        F::To: AsLockedBy<L = Self::Name, G: 'g, P: Publish + 'g> + 'g,
    {
        unsafe { F::get(self.root()).locked_by().published_writer() }
    }

    fn get_of<'g, C: AsLockedBy<L = Self::Name>>(&'g self, c: &'g C) -> &'g C::G {
        unsafe { c.locked_by().protected() }
    }

    fn get_mut_of<'g, C: AsLockedBy<L = Self::Name>>(&'g mut self, c: &'g C) -> &'g mut C::G
    where
        Self: Alone,
    {
        unsafe { c.locked_by().protected_mut() }
    }

    /// What it covers, reached through what else it covers: @c read, the one
    /// @f finds from it had mutably - this guard has both. Panics if the two
    /// overlap.
    fn get_mut_through<'g, C, D>(&'g mut self, c: &'g C, f: impl FnOnce(&'g C::G) -> &'g D) -> &'g mut D::G
    where
        C: AsLockedBy<L = Self::Name>,
        D: AsLockedBy<L = Self::Name> + 'g,
        Self: Alone,
    {
        let outer = unsafe { c.locked_by().protected() };
        let inner = f(outer).locked_by();
        let (o, i) = (core::ptr::from_ref(outer).addr(), inner.data_ptr().addr());
        assert!(o + size_of_val(outer) <= i || i + size_of::<D::G>() <= o,
                "a LockedBy reached through another it overlaps");
        unsafe { inner.protected_mut() }
    }

    fn writer_of<'g, C>(&'g self, c: &'g C) -> &'g <C::P as Publish>::Mut
    where
        C: AsLockedBy<L = Self::Name, P: Publish>,
    {
        unsafe { c.locked_by().published_writer() }
    }

    /// Several of what it covers at once, by path from the root: @S a tuple of
    /// Mut<field!(..)> and Ref<field!(..)>, whose bytes are checked when it's
    /// compiled not to overlap - but two Refs'.
    fn split<'g, S: Split<'g, Self>>(&'g mut self) -> S::Out
    where
        Self: Sized + 'g,
    {
        S::get(self)
    }
}

/// A Guard held alone: what it covers is had by &mut - while one lives,
/// nothing else holds what it names.
pub trait Alone: Guard {}

// ── Splits: several pieces under one guard ──────────────────────────────────

/// A Guard holding a ref on the AtomicRef placed at @A: its value is live
/// while the guard is.
pub trait HoldsRef<A>: Guard {}

/// A path from a guard's root down to what a split of it hands out - as
/// field!() writes one, of fields and the values of refs the guard holds: at
/// OFFSET of the root, as many bytes as a To, which get() follows it to.
/// Sealed: a split trusts OFFSET, so only these are.
pub trait GuardPath<G: Guard>: sealed::GuardPath {
    type To;
    const OFFSET: usize;
    fn get(g: &G) -> &Self::To;
}

mod sealed {
    pub trait GuardPath {}
}

impl sealed::GuardPath for Here {}
impl<P, const N: u64> sealed::GuardPath for FieldOf<P, N> {}
impl<P> sealed::GuardPath for RefValue<P> {}

impl<G: Guard> GuardPath<G> for Here {
    type To = G::Root;
    const OFFSET: usize = 0;
    fn get(g: &G) -> &G::Root {
        g.root()
    }
}

impl<G: Guard, P: GuardPath<G>, const N: u64> GuardPath<G> for FieldOf<P, N>
where
    P::To: PathField<N>,
{
    type To = <P::To as Field<N>>::Type;
    const OFFSET: usize = P::OFFSET + <P::To as Field<N>>::OFFSET;
    fn get(g: &G) -> &Self::To {
        unsafe { &*core::ptr::from_ref(P::get(g)).byte_add(<P::To as Field<N>>::OFFSET).cast() }
    }
}

impl<G, P, T, A: 'static> GuardPath<G> for RefValue<P>
where
    G: HoldsRef<A>,
    P: GuardPath<G, To = Placed<AtomicRef<T>, A>>,
{
    type To = T;
    const OFFSET: usize = P::OFFSET
        + <Placed<AtomicRef<T>, A> as Field<{ name("value") }>>::OFFSET
        + <AtomicRef<T> as Field<{ name("value") }>>::OFFSET;
    fn get(g: &G) -> &T {
        unsafe { P::get(g).value_held() }
    }
}

/// A piece of a split: Mut<P>, what the LockedBy at P protects, by &mut - of
/// a guard held alone - and Ref<P>, by &.
pub struct Mut<P>(PhantomData<P>);
pub struct Ref<P>(PhantomData<P>);

/// What get() hands out is in [OFFSET, OFFSET + SIZE) of the guard's root, and
/// only that: by &mut if MUT.
pub trait Piece<'g, G: Guard + 'g> {
    type Out;
    const OFFSET: usize;
    const SIZE: usize;
    const MUT: bool;

    /// # Safety
    /// Nothing else refers to what it hands out while that lives - or, but
    /// for MUT, nothing by &mut.
    unsafe fn get(g: &'g G) -> Self::Out;
}

impl<'g, G: Alone + 'g, P: GuardPath<G>> Piece<'g, G> for Mut<P>
where
    P::To: AsLockedBy<L = G::Name> + 'g,
    <P::To as AsLockedBy>::G: 'g,
{
    type Out = &'g mut <P::To as AsLockedBy>::G;
    const OFFSET: usize = P::OFFSET;
    const SIZE: usize = size_of::<P::To>();
    const MUT: bool = true;

    unsafe fn get(g: &'g G) -> Self::Out {
        unsafe { P::get(g).locked_by().protected_mut() }
    }
}

impl<'g, G: Guard + 'g, P: GuardPath<G>> Piece<'g, G> for Ref<P>
where
    P::To: AsLockedBy<L = G::Name> + 'g,
    <P::To as AsLockedBy>::G: 'g,
{
    type Out = &'g <P::To as AsLockedBy>::G;
    const OFFSET: usize = P::OFFSET;
    const SIZE: usize = size_of::<P::To>();
    const MUT: bool = false;

    unsafe fn get(g: &'g G) -> Self::Out {
        unsafe { P::get(g).locked_by().protected() }
    }
}

/// A tuple of Pieces, Guard::split()'s: DISJOINT evaluates only if the pieces'
/// bytes don't overlap, but two shared pieces'; get() checks it, and hands out
/// each piece, for as long as it has the guard.
pub trait Split<'g, G: Guard + 'g> {
    type Out;
    const DISJOINT: ();

    fn get(g: &'g mut G) -> Self::Out;
}

/// Whether pieces (offset, size, mut) overlap only where both are shared.
const fn pieces_disjoint(p: &[(usize, usize, bool)]) -> bool {
    let mut i = 0;
    while i < p.len() {
        let mut j = i + 1;
        while j < p.len() {
            let ((a, a_len, a_mut), (b, b_len, b_mut)) = (p[i], p[j]);
            if (a_mut || b_mut) && a < b + b_len && b < a + a_len {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}

macro_rules! split_tuple {
    ($($p:ident),+) => {
        impl<'g, G: Guard + 'g, $($p: Piece<'g, G>),+> Split<'g, G> for ($($p,)+) {
            type Out = ($($p::Out,)+);
            const DISJOINT: () = assert!(pieces_disjoint(&[$(($p::OFFSET, $p::SIZE, $p::MUT)),+]),
                                         "a split's pieces overlap");

            fn get(g: &'g mut G) -> Self::Out {
                let () = Self::DISJOINT;
                let g = &*g;
                unsafe { ($($p::get(g),)+) }
            }
        }
    };
}
split_tuple!(A, B);
split_tuple!(A, B, C);

impl<'a, L: AsLocked, U: Unlock<L::R>, A: Place<Type = Placed<L, A>> + 'a> Guard for Held<'a, L, U, A>
where
    Placed<L, A>: Contained,
{
    type Name = A;
    type Root = <Placed<L, A> as Contained>::Parent;

    fn root(&self) -> &Self::Root {
        // placed at A, the guard is of the lock a Placed<L, A> holds, at its
        // start: its lock methods alone make one
        unsafe { &*core::ptr::from_ref(self.lock).cast::<Placed<L, A>>() }.container()
    }
}

impl<'a, L: AsLocked, U: Unlock<L::R> + Excludes, A: Place<Type = Placed<L, A>> + 'a> Alone for Held<'a, L, U, A>
where
    Placed<L, A>: Contained,
{}

/// Locked's two halves, for data that can't live in its lock: @G, reached only
/// with that lock held, and @P, published - anyone's, it derefs to it. Laid
/// out as G then P, as Locked's are.
///
/// Which lock that is, @L names: its place - at!(Fs.sb), of a Placed<Locked>
/// - whose guards have it, as a Guard. With none, () - only the owner knows,
/// and has it only unsafely.
///
/// Shared by default; Unshared, there's no lock, and G is had by get().
///
/// No Send or Sync impls: one for LockedBy<.., Shared> would leave Unshared
/// with none. Shared's Sync is its LockCell's.
pub struct LockedBy<G, P = (), L = (), S: Sharing = sharing::Shared> {
    protected: S::Cell<G>,
    published: Published<P>,
    _lock:     PhantomData<fn() -> L>,
}

unsafe impl<G, P: ::pin_init::Zeroable, L, S: Sharing> ::pin_init::Zeroable for LockedBy<G, P, L, S>
where
    S::Cell<G>: ::pin_init::Zeroable,
{}

impl<G, P, L, S: Sharing> LockedBy<G, P, L, S> {
    pub fn new(protected: G, published: P) -> Self {
        LockedBy { protected: S::cell(protected), published: Published::new(published), _lock: PhantomData }
    }

    /// G, had through the only reference to its owner.
    pub fn get_mut(&mut self) -> &mut G {
        S::cell_get_mut(&mut self.protected)
    }

    /// @P as its writer has it, through the only reference to it.
    pub fn published_writer_mut(&mut self) -> &P::Mut
    where
        P: Publish,
    {
        unsafe { self.published.writer() }
    }
}

impl<G, P, L> LockedBy<G, P, L, sharing::Unshared> {
    pub fn get(&self) -> &G {
        &self.protected
    }
}

impl<G, P, L> LockedBy<G, P, L> {
    /// Where the G is in a LockedBy.
    pub const PROTECTED_OFFSET: usize = offset_of!(Self, protected);

    /// What it protects, unlocked: for a racy peek, as Locked::data_ptr().
    pub fn data_ptr(&self) -> *const G {
        self.protected.get()
    }

    /// # Safety
    /// The lock that protects it is held, for as long as the reference
    /// lives, and nothing has a &mut of it.
    pub unsafe fn protected(&self) -> &G {
        unsafe { &*self.protected.get() }
    }

    /// # Safety
    /// The lock that protects it is held, for as long as the reference
    /// lives, and nothing else refers to it.
    pub unsafe fn protected_mut(&self) -> &mut G {
        unsafe { &mut *self.protected.get() }
    }

    /// # Safety
    /// The lock that publishes it is held, for as long as the reference
    /// lives, and nothing writes it meanwhile.
    pub unsafe fn published(&self) -> &P {
        unsafe { self.published.get() }
    }
}

impl<G, P: Publish, L> LockedBy<G, P, L> {
    /// @P as its writer has it: the owner's to hand out, to whoever shows it
    /// holds the lock.
    ///
    /// # Safety
    /// The lock that publishes it is held, for as long as the reference lives.
    pub unsafe fn published_writer(&self) -> &P::Mut {
        unsafe { self.published.writer() }
    }

    /// @P as its writer has it, by @g: a &mut of the G it protects, which only
    /// whoever holds the lock alone has - and keeps, while it writes.
    pub fn writer_by<'a>(&'a self, g: &'a mut G) -> &'a P::Mut {
        assert!(core::ptr::eq(g, self.data_ptr()), "a LockedBy's writer by another's data");
        unsafe { self.published_writer() }
    }
}

impl<G, P: Publish, L, S: Sharing> Deref for LockedBy<G, P, L, S> {
    type Target = P::Peek;

    fn deref(&self) -> &P::Peek {
        &self.published
    }
}

/// A LockedBy as a struct holds it.
pub trait AsLockedBy {
    type G;
    type P;
    type L;
    fn locked_by(&self) -> &LockedBy<Self::G, Self::P, Self::L>;
}

impl<G, P, L> AsLockedBy for LockedBy<G, P, L> {
    type G = G;
    type P = P;
    type L = L;
    fn locked_by(&self) -> &Self {
        self
    }
}

// Opaque to TypeInfo, size only: G is the owner's to read.
impl<G, P, L, S: Sharing> TypeInfo for LockedBy<G, P, L, S> {
    const INFO: &'static StructInfo = &StructInfo {
        name:   "LockedBy",
        size:   core::mem::size_of::<Self>(),
        shape:  Shape::Struct,
        fields: &[],
    };
}

/// A Locked initializer - new_lock!(g), new_lock!(g, p), either with a "name"
/// last - over @g, publishing @p or nothing, with a lockdep class of its own,
/// named @name or for the call site. new_lock!(<- init), and
/// new_lock!(<- init, p, "name"), initialize @g in place, by @init:
/// Locked::new_init().
#[macro_export]
macro_rules! new_lock {
    (@key) => {
        $crate::lock_class_key!()
    };
    (@init $g:expr, $p:expr, $name:expr) => {{
        let key = $crate::new_lock!(@key);
        let g = $g;
        let p = $p;
        let name = const { $crate::util::ffi::c_str($name) };
        $crate::locking::Locked::new(g, p, name, key)
    }};
    (@init_in_place $g:expr, $p:expr, $name:expr) => {{
        let key = $crate::new_lock!(@key);
        let g = $g;
        let p = $p;
        let name = const { $crate::util::ffi::c_str($name) };
        $crate::locking::Locked::new_init(g, p, name, key)
    }};
    (<- $g:expr $(,)?) => {
        $crate::new_lock!(@init_in_place $g, (), ::core::concat!(::core::file!(), ":", ::core::line!(), "\0"))
    };
    (<- $g:expr, $p:expr, $name:literal $(,)?) => {
        $crate::new_lock!(@init_in_place $g, $p, ::core::concat!($name, "\0"))
    };
    ($g:expr $(,)?) => {
        $crate::new_lock!(@init $g, (), ::core::concat!(::core::file!(), ":", ::core::line!(), "\0"))
    };
    ($g:expr, $name:literal $(,)?) => {
        $crate::new_lock!(@init $g, (), ::core::concat!($name, "\0"))
    };
    ($g:expr, $p:expr $(,)?) => {
        $crate::new_lock!(@init $g, $p, ::core::concat!(::core::file!(), ":", ::core::line!(), "\0"))
    };
    ($g:expr, $p:expr, $name:literal $(,)?) => {
        $crate::new_lock!(@init $g, $p, ::core::concat!($name, "\0"))
    };
}
