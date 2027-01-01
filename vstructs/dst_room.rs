// SPDX-License-Identifier: GPL-2.0

//! Variable-size values, built in place.
//!
//! A DST here - a key, a journal entry, a superblock section - is never built
//! by writing bytes and fixing up its length afterwards. It's described by a
//! constructor, DstInit: size() is how long it is, and init() makes it in a
//! Slot that long, in one pass, as Vec::extend() collects - every byte
//! written, so the slot needn't be zeroed first. That's the trait's contract,
//! so it's unsafe. What makes one sizes it first, and checks or grows its room
//! once, for all of it.
//!
//! A size is a length: what's made is made where it's aligned, so its padding
//! is the same wherever it starts. A size past usize, or past what T's length
//! can say (SetLen::MAX_BYTES), is a bug, not an error: what's sized from
//! input is bounded by its caller first.
//!
//! Constructors compose: collect() is a head and a tail made by another
//! constructor, the head written last, once its length is known; entries_by()
//! is a List of entries one after another, each checked in debug builds
//! against how the List's walk will measure it; CopyOf is a copy of an
//! existing value, by a loop - an entry or a key is a few words, where the
//! kernel build's memcpy, a rep movsb, is mostly its startup - and CopyBulk one
//! its caller expects to be big, by memcpy; an iterator of plain values makes
//! a slice. What's made of
//! parts makes each in its part of the slot. Saying that bytes are a T -
//! assemble(), copy_of(), assume_init() - or that a T has a part at an offset
//! - part() - is unsafe, and the constructors here are what do it.
//!
//! A constructor is written into a room. DstRoom<T> is a T and the space
//! after it that it may grow into - a DST whose metadata is the room's
//! length; it derefs to the T at the length its head says. A Cursor holds a
//! room and grows it if it can: Box<DstRoom<T>, A> (alloc.rs) grows by its
//! allocator; a DstRoomIn, or a lent &mut DstRoom, can't. Cursor::set()
//! replaces the T with what a constructor makes, zeroing whatever the old one
//! held past it; resize() changes its length, through SetLen - the one place
//! a head's length is written. A room that can't hold what's asked fails with
//! NoRoom, or whatever its allocator makes of the allocation it didn't get:
//! for transaction memory, the restart that grows it.
//!
//! DstRoomIn<T, B> is a room in fixed storage B, sized as a type parameter
//! or once, when it's made: [E; N], &mut [E], an AlignedBox for IO, or a Box
//! of other storage. The storage is its own element type, not T's - a T's
//! tail may be bytes under a header of words, as a typed key's value is under
//! its bkey. Storage::Err is what a room in it says when it can't hold what's
//! asked: NoRoom, or Infallible for storage sized for the most its T can be.
//! A room holds a T in T's state, which is what each way of making one says
//! and what its Deref trusts: made holding T's default or a constructor's T,
//! or from storage that's validated, or - for a T any bytes are - from any
//! storage.
//! realloc_into() moves the storage, not the T: a T read in parts, a
//! superblock's header before the rest, may say it's longer than its room,
//! which is why the room is being grown.
//!
//! What's assumed, invariant!(), and what proves it, as a dependent type would
//! carry it. A Slot's room is memory - at most isize::MAX bytes: new()'s
//! contract, which Slot::of() has from its slice. A part() is within its slot:
//! part()'s contract, that the T has one there. A slot init() is given holds
//! what it makes, sized from size(); init() makes that much and says so -
//! DstInit's contract, which its callers assume after. So offsets and lengths
//! in a room don't overflow, and the arithmetic on them is plain; and what
//! size() checked - a length its head can say - init() assumes.

use core::convert::Infallible;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use crate::{cast_plain_mut, plain_bytes, plain_bytes_mut, DstDefault, Unit, DstHead,
    EntryCursor, InState, List, Plain, SelfSized, SetLen, Unsized, Validated};
use pin_init::{init, init_zeroed, zeroed, Init, Zeroable, ZeroableOption};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRoom {
    pub need: usize,
    pub have: usize,
}

impl core::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "needs {} bytes, its room has {}", self.need, self.have)
    }
}

impl From<NoRoom> for Infallible {
    #[cold]
    #[track_caller]
    fn from(e: NoRoom) -> Infallible {
        panic!("{e}, in storage that can't run out")
    }
}

#[inline(always)]
pub fn fits_in(need: usize, have: usize) -> Result<usize, NoRoom> {
    if need > have {
        return Err(NoRoom { need, have });
    }
    Ok(need)
}

/// # Safety
/// init() makes a T in @slot - every byte of as many as it returns, size(),
/// and nothing uninitialized.
pub unsafe trait DstInit<T: ?Sized> {
    fn size(&self) -> usize;

    fn init(self, slot: Slot<'_, T>) -> usize;
}

pub struct Slot<'a, T: ?Sized> {
    p:    *mut u8,
    room: usize,
    _t:   PhantomData<&'a mut T>,
}

impl<'a, T: ?Sized> Slot<'a, T> {
    /// # Safety
    /// @p is @room bytes, aligned as a T, lent to the slot alone for 'a.
    pub unsafe fn new(p: *mut u8, room: usize) -> Self {
        Slot { p, room, _t: PhantomData }
    }

    pub fn room(&self) -> usize {
        crate::invariant!(self.room <= isize::MAX as usize);
        self.room
    }

    pub fn base(&mut self) -> *mut u8 {
        self.p
    }
}

impl<'a, T: ?Sized + Unsized> Slot<'a, T> {
    pub fn of<U: Unit>(s: &'a mut [U]) -> Self {
        const { assert!(T::ALIGN <= align_of::<U>(), "a slot in storage less aligned than what's made in it") };
        unsafe { Slot::new(s.as_mut_ptr().cast(), size_of_val(s)) }
    }

    pub fn make(self, init: impl DstInit<T>) -> Result<&'a mut T, NoRoom> {
        let need = fits_in(init.size(), self.room())?;
        let n = init.init(unsafe { Slot::new(self.p, need) });
        crate::invariant!(n == need);
        Ok(unsafe { self.assume_made(n) })
    }

    /// # Safety
    /// A T has an A at @at.
    pub unsafe fn part<A: ?Sized>(&mut self, at: usize) -> Slot<'_, A> {
        crate::invariant!(at <= self.room());
        Slot { p: self.p.wrapping_add(at), room: self.room - at, _t: PhantomData }
    }

    /// # Safety
    /// Its first @bytes are a T.
    pub unsafe fn assume_made(self, bytes: usize) -> &'a mut T {
        unsafe { &mut *T::from_raw_mut(self.p, bytes) }
    }

    /// # Safety
    /// @v's bytes are a T.
    pub unsafe fn copy_of<V: ?Sized>(self, v: &V) -> &'a mut T {
        let n = size_of_val(v);
        crate::invariant!(n <= self.room());
        let src = (v as *const V).cast::<u8>();
        unsafe {
            for i in (0..n / 8).map(|i| i * 8) {
                self.p.add(i).cast::<u64>().write_unaligned(src.add(i).cast::<u64>().read_unaligned());
            }
            for i in n / 8 * 8..n {
                *self.p.add(i) = *src.add(i);
            }
            self.assume_made(n)
        }
    }

    /// # Safety
    /// As copy_of()'s.
    pub unsafe fn copy_bulk<V: ?Sized>(self, v: &V) -> &'a mut T {
        let n = size_of_val(v);
        crate::invariant!(n <= self.room());
        unsafe {
            core::ptr::copy_nonoverlapping((v as *const V).cast::<u8>(), self.p, n);
            self.assume_made(n)
        }
    }

    /// # Safety
    /// As assume_made()'s, once the caller has written its first @bytes.
    pub unsafe fn as_ptr(&mut self, bytes: usize) -> *mut T {
        T::from_raw_mut(self.p, bytes)
    }

    /// # Safety
    /// What's from its tail to @made is a tail made there; @head says it's
    /// @end bytes, at least @made, at most its room.
    pub unsafe fn assemble(self, head: &T::Head, made: usize, end: usize) -> &'a mut T
    where
        T: DstHead,
    {
        unsafe {
            self.write_head(head);
            self.p.add(made).write_bytes(0, end - made);
            self.assume_made(end)
        }
    }

    unsafe fn write_head(&self, head: &T::Head)
    where
        T: DstHead,
    {
        let h = T::TAIL.min(size_of::<T::Head>());
        unsafe {
            core::ptr::copy_nonoverlapping((head as *const T::Head).cast::<u8>(), self.p, h);
            self.p.add(h).write_bytes(0, T::TAIL - h);
        }
    }
}

impl<'a, E> Slot<'a, [E]> {
    pub fn elems(&mut self) -> &mut [MaybeUninit<E>] {
        unsafe { core::slice::from_raw_parts_mut(self.p.cast(), self.room / size_of::<E>()) }
    }

    /// # Safety
    /// elems()' first @n are written.
    pub unsafe fn assume_init(self, n: usize) -> &'a mut [E] {
        unsafe { core::slice::from_raw_parts_mut(self.p.cast(), n) }
    }
}

pub struct CopyOf<'a, T: ?Sized>(pub &'a T);

unsafe impl<T: ?Sized + Unsized> DstInit<T> for CopyOf<'_, T> {
    fn size(&self) -> usize {
        size_of_val(self.0)
    }

    #[inline]
    fn init(self, slot: Slot<'_, T>) -> usize {
        size_of_val(unsafe { slot.copy_of(self.0) })
    }
}

pub struct CopyBulk<'a, T: ?Sized>(pub &'a T);

unsafe impl<T: ?Sized + Unsized> DstInit<T> for CopyBulk<'_, T> {
    fn size(&self) -> usize {
        size_of_val(self.0)
    }

    #[inline]
    fn init(self, slot: Slot<'_, T>) -> usize {
        size_of_val(unsafe { slot.copy_bulk(self.0) })
    }
}

#[inline(always)]
pub const fn sizes_whole<A: ?Sized + Unsized>(offsets: usize, unit: usize) -> bool {
    let g = offsets | crate::align_max(A::ALIGN, align_of::<A::Elem>());
    (g & g.wrapping_neg()) % unit == 0
}

#[inline(always)]
pub fn round_end<A: ?Sized + Unsized>(end: usize, offsets: usize, align: usize) -> usize {
    if sizes_whole::<A>(offsets, align) {
        end
    } else {
        let Some(end) = end.checked_next_multiple_of(align) else { crate::bug!() };
        end
    }
}

/// A #[whole] type's sections, as its with_sections() makes them: zeroes from
/// @from to @at, bytes from the value's start, then @part, a P made there,
/// then @rest.
pub struct SectionsInit<P: ?Sized, I, R> {
    from: usize,
    at:   usize,
    part: I,
    rest: R,
    _p:   PhantomData<fn() -> *const P>,
}

impl<P: ?Sized + Unsized, I: DstInit<P>, R> SectionsInit<P, I, R> {
    pub fn new(from: usize, at: usize, part: I, rest: R) -> Self {
        const { assert!(P::ALIGN <= 8, "a section aligned past its value's slot") };
        assert!(from <= at && at % P::ALIGN == 0, "a section made at {at}, after {from}, or not at its alignment");
        SectionsInit { from, at, part, rest, _p: PhantomData }
    }
}

unsafe impl<P: ?Sized + Unsized, I: DstInit<P>, R: DstInit<[u8]>> DstInit<[u8]> for SectionsInit<P, I, R> {
    #[inline]
    fn size(&self) -> usize {
        self.at - self.from + self.part.size() + self.rest.size()
    }

    #[inline]
    fn init(self, mut slot: Slot<'_, [u8]>) -> usize {
        let gap = self.at - self.from;
        crate::invariant!(gap <= slot.room());
        unsafe { slot.base().write_bytes(0, gap) };
        let n = self.part.init(unsafe { slot.part::<P>(gap) });
        let m = self.rest.init(unsafe { slot.part::<[u8]>(gap + n) });
        gap + n + m
    }
}

pub fn collect<T, A, I>(head: T::Head, tail: I) -> Collect<T, A, I>
where
    T: ?Sized + Unsized + SetLen,
    A: ?Sized + Unsized,
    I: DstInit<A>,
{
    Collect { head, tail, _t: PhantomData }
}

pub struct Collect<T: ?Sized + DstHead, A: ?Sized, I> {
    head: T::Head,
    tail: I,
    _t:   PhantomData<fn() -> (*const T, *const A)>,
}

impl<T: ?Sized + Unsized + SetLen, A: ?Sized + Unsized, I> Collect<T, A, I> {
    #[inline(always)]
    fn len_of(made: usize) -> usize {
        if T::MIN_BYTES <= T::TAIL && sizes_whole::<A>(T::TAIL, T::ALIGN) {
            made
        } else {
            round_end::<A>(made.max(T::MIN_BYTES), T::TAIL | T::MIN_BYTES, T::ALIGN)
        }
    }
}

unsafe impl<T: ?Sized + Unsized + SetLen, A: ?Sized + Unsized, I: DstInit<A>> DstInit<T> for Collect<T, A, I> {
    #[inline]
    fn size(&self) -> usize {
        T::fits(Self::len_of(T::TAIL + self.tail.size()))
    }

    #[inline]
    fn init(mut self, mut slot: Slot<'_, T>) -> usize {
        let made = T::TAIL.wrapping_add(self.tail.init(unsafe { slot.part::<A>(T::TAIL) }));
        let end = Self::len_of(made);
        crate::invariant!(end <= T::MAX_BYTES);
        T::set_len(&mut self.head, end);
        unsafe { slot.assemble(&self.head, made, end) };
        end
    }
}

unsafe impl<I: Iterator<Item: Plain> + Clone> DstInit<[I::Item]> for I {
    #[inline]
    fn size(&self) -> usize {
        let elems = match self.size_hint() {
            (lo, Some(hi)) if lo == hi => lo,
            _                          => self.clone().count(),
        };
        let Some(bytes) = elems.checked_mul(size_of::<I::Item>()) else { crate::bug!() };
        bytes
    }

    #[inline]
    fn init(self, mut slot: Slot<'_, [I::Item]>) -> usize {
        let mut written = 0;
        for (d, e) in slot.elems().iter_mut().zip(self) {
            d.write(e);
            written += 1;
        }
        size_of_val(unsafe { slot.assume_init(written) })
    }
}

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoom<T: ?Sized>(T);

impl<T: ?Sized + SelfSized + Unsized> DstRoom<T> {
    pub fn of_mut(t: &mut T) -> &mut Self {
        unsafe { &mut *(t as *mut T as *mut Self) }
    }

    /// # Safety
    /// @p is a T, the caller's to edit for 'a, and the @bytes from it,
    /// initialized, are its room.
    pub unsafe fn from_raw_mut<'a>(p: *mut u8, bytes: usize) -> &'a mut Self {
        unsafe { &mut *(T::from_raw_mut(p, bytes) as *mut Self) }
    }

    pub fn capacity(&self) -> usize {
        size_of_val(self)
    }

    /// # Safety
    /// What's in them is a T only once the caller has written one.
    unsafe fn room_bytes(&mut self, bytes: usize) -> Result<&mut [u8], NoRoom> {
        let bytes = fits_in(bytes, self.capacity())?;
        Ok(unsafe { core::slice::from_raw_parts_mut((&raw mut self.0).cast::<u8>(), bytes) })
    }
}

impl<T: ?Sized + SelfSized> Deref for DstRoom<T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*T::from_thin((&raw const self.0).cast()) }
    }
}

impl<T: ?Sized + SelfSized> DerefMut for DstRoom<T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *T::from_thin((&raw mut self.0).cast()).cast_mut() }
    }
}

pub trait Storage {
    type Elem: Unit;
    type Err: From<NoRoom> + core::fmt::Debug = NoRoom;

    fn elems(&self) -> &[Self::Elem];
    fn elems_mut(&mut self) -> &mut [Self::Elem];
}

impl<E: Unit> Storage for [E] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<E: Unit, const N: usize> Storage for [E; N] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<S: ?Sized + Storage> Storage for &mut S {
    type Elem = S::Elem;
    type Err = S::Err;

    fn elems(&self) -> &[S::Elem] {
        (**self).elems()
    }

    fn elems_mut(&mut self) -> &mut [S::Elem] {
        (**self).elems_mut()
    }
}

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoomIn<T: ?Sized, B: ?Sized> {
    _t:  PhantomData<fn() -> *const T>,
    buf: B,
}

impl<T: ?Sized + DstDefault + Unsized, B: Storage> DstRoomIn<T, B> {
    pub fn init_storage(buf: B) -> Self {
        Self::new_with(buf, collect(T::Head::default(), core::iter::empty::<T::Elem>()))
            .unwrap_or_else(|e| panic!("{e:?}: {}'s default, in its room", core::any::type_name::<T>()))
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage> DstRoomIn<T, B> {
    pub fn new_with(buf: B, init: impl DstInit<T>) -> Result<Self, B::Err> {
        let mut r = DstRoomIn { _t: PhantomData, buf };
        write(&mut r, init, 0)?;
        Ok(r)
    }

    pub fn init(init: impl DstInit<T>) -> Result<Self, B::Err>
    where
        B: Zeroable,
    {
        Self::new_with(zeroed(), init)
    }
}

impl<T: ?Sized + DstDefault + Unsized, B: Storage + Zeroable> Default for DstRoomIn<T, B> {
    fn default() -> Self {
        Self::init_storage(zeroed())
    }
}

impl<T: ?Sized + SelfSized + Plain + DstHead<Head: Plain>, B: Storage + Zeroable> DstRoomIn<T, B> {
    pub fn with_head(head: T::Head) -> Self {
        let mut r: Self = DstRoomIn { _t: PhantomData, buf: zeroed() };
        plain_bytes_mut(r.buf.elems_mut())[..size_of::<T::Head>()].copy_from_slice(plain_bytes(&head));
        if let Err(e) = T::len_in(plain_bytes(r.buf.elems())) {
            panic!("{e}, in its room");
        }
        r
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + Zeroable> DstRoomIn<T, B> {
    pub fn init_in_place(init: impl DstInit<T>) -> impl Init<Self> {
        init!(Self { _t: PhantomData, buf <- init_zeroed() }).chain(move |r: &mut Self| {
            write(r, init, 0).unwrap_or_else(|e| panic!("{e:?}: a {}, in its room", core::any::type_name::<T>()));
            Ok(())
        })
    }
}

impl<T: ?Sized + Plain, B: Storage> DstRoomIn<T, B> {
    pub fn from_storage(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }

    pub fn storage_mut(&mut self) -> &mut B {
        &mut self.buf
    }
}

impl<T: ?Sized, B: Storage> DstRoomIn<T, B> {
    /// # Safety
    /// @buf holds a T, in T's state.
    pub unsafe fn from_storage_unchecked(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }
}

impl<T: ?Sized + InState, B: Storage> DstRoomIn<T, B> {
    pub fn validate<E>(mut self, validate: impl FnOnce(&mut [B::Elem]) -> Result<&mut T::In<Validated>, E>)
        -> Result<DstRoomIn<T::In<Validated>, B>, E>
    {
        let elems = self.buf.elems_mut();
        let front = elems.as_ptr();
        let v = validate(elems)?;
        assert!(core::ptr::addr_eq(v, front), "a room validated as a value that isn't at its front");
        Ok(DstRoomIn { _t: PhantomData, buf: self.buf })
    }
}

impl<T: ?Sized, B: Storage<Elem: Copy>> DstRoomIn<T, B> {
    pub fn realloc_into(&mut self, mut new: B) {
        let keep = self.buf.elems().len().min(new.elems().len());
        new.elems_mut()[..keep].copy_from_slice(&self.buf.elems()[..keep]);
        self.buf = new;
    }
}

impl<T: ?Sized, B: Storage + ?Sized> DstRoomIn<T, B> {
    pub fn capacity(&self) -> usize {
        size_of_val(self.buf.elems())
    }

    pub fn elems(&self) -> &[B::Elem] {
        self.buf.elems()
    }

    /// XXX: known soundness issue w.r.t. value type: any elements written
    /// under a T in T's state - Validated, if T is.
    pub fn elems_mut(&mut self) -> &mut [B::Elem] {
        self.buf.elems_mut()
    }

    pub fn storage(&self) -> &B {
        &self.buf
    }
}

impl<T: ?Sized + SelfSized, B: Storage + ?Sized> DstRoomIn<T, B> {
    const ALIGNED: () = assert!(T::ALIGN <= align_of::<B::Elem>(),
                                "a DstRoomIn's storage, less aligned than what it holds");
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> DstRoomIn<T, B> {
    pub fn room(&self) -> &DstRoom<T> {
        let () = Self::ALIGNED;
        let b = plain_bytes(self.buf.elems());
        unsafe { &*(T::from_raw(b.as_ptr(), b.len()) as *const DstRoom<T>) }
    }

    pub fn room_mut(&mut self) -> &mut DstRoom<T> {
        let () = Self::ALIGNED;
        let b = plain_bytes_mut(self.buf.elems_mut());
        unsafe { DstRoom::from_raw_mut(b.as_mut_ptr(), b.len()) }
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> Deref for DstRoomIn<T, B> {
    type Target = T;

    fn deref(&self) -> &T {
        self.room()
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> DerefMut for DstRoomIn<T, B> {
    fn deref_mut(&mut self) -> &mut T {
        self.room_mut()
    }
}

impl<T: ?Sized, B: Storage + Copy> Clone for DstRoomIn<T, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized, B: Storage + Copy> Copy for DstRoomIn<T, B> {}

// #[repr(transparent)] over B: zeroed, it's zeroed storage, which holds a T
// if zeroes are one
unsafe impl<T: ?Sized + Zeroable, B: Zeroable> Zeroable for DstRoomIn<T, B> {}

// #[repr(transparent)] over B: None is its None
unsafe impl<T: ?Sized, B: ZeroableOption> ZeroableOption for DstRoomIn<T, B> {}

pub trait Cursor<T: ?Sized + SelfSized + Unsized> {
    type Err: From<NoRoom> + core::fmt::Debug;
    type Reborrow<'b>: Cursor<T, Err = Self::Err> where Self: 'b;

    fn room(&self) -> &DstRoom<T>;

    fn room_mut(&mut self) -> &mut DstRoom<T>;

    fn reserve(&mut self, bytes: usize) -> Result<(), Self::Err>;

    /// # Safety
    /// What's in them is a T only once the caller has written one.
    unsafe fn room_bytes<'a>(&'a mut self, bytes: usize) -> Result<&'a mut [u8], Self::Err>
    where
        T: 'a,
    {
        self.reserve(bytes)?;
        Ok(unsafe { self.room_mut().room_bytes(bytes) }?)
    }

    fn resize(&mut self, bytes: usize) -> Result<(), Self::Err>
    where
        T: SetLen<Head: Plain>,
    {
        T::fits(bytes);
        let old = size_of_val::<T>(self.room());
        let b = unsafe { self.room_bytes(old.max(bytes)) }?;
        b[old.min(bytes)..].fill(0);
        T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), bytes);
        Ok(())
    }

    /// Growing, if it must, then set() again: the room's capacity is checked
    /// once on the way to the write, not again after reserve().
    fn set(&mut self, init: impl DstInit<T>) -> Result<(), Self::Err> {
        let old = size_of_val::<T>(self.room());
        let need = init.size().max(old);
        if need > self.room().capacity() {
            self.reserve(need)?;
            fits_in(need, self.room().capacity())?;
            return self.set(init);
        }
        Ok(write_in(self.room_mut(), init, old)?)
    }

    fn entries<E, End, M, L>(&mut self, list: L, m: M) -> EntryCursor<'_, Self, T, E, End, M, L>
    where
        E: ?Sized,
        L: Fn(&mut T) -> &mut List<E, Validated, End>,
    {
        EntryCursor::new(self, list, m)
    }

    fn reborrow(&mut self) -> Self::Reborrow<'_>;
}

/// Section @k of a #[whole] value at @x_at in its holder T, the value laid
/// out @old, its bytes @cut replaced by what @init makes; the value laid out
/// @new, @new_len bytes long - each section moved there, the bytes between
/// them, from @tail, and past the value zeroed, T's length set: a
/// splice_NAME()'s.
#[allow(clippy::too_many_arguments)]
pub fn splice_section<T, C, P>(c: &mut C, x_at: usize, tail: usize, old: &[core::ops::Range<usize>],
                               new: &[core::ops::Range<usize>], k: usize, cut: core::ops::Range<usize>,
                               init: impl DstInit<P>, new_len: usize) -> Result<(), C::Err>
where
    T: ?Sized + SelfSized + Unsized + SetLen<Head: Plain>,
    C: ?Sized + Cursor<T>,
    P: ?Sized,
{
    let t_old = size_of_val::<T>(c.room());
    let t_new = T::fits(x_at + new_len);
    let need = init.size();
    let b = unsafe { c.room_bytes(t_old.max(t_new)) }?;

    let kept = |j: usize| {
        let (o, n) = (&old[j], &new[j]);
        match j == k {
            false => [Some((o.start, n.start, o.len())), None],
            true  => [Some((o.start, n.start, cut.start)),
                      Some((o.start + cut.end, n.start + cut.start + need, o.len() - cut.end))],
        }
    };
    let parts = || (0..old.len()).flat_map(kept).flatten();
    for (from, to, len) in parts().filter(|&(from, to, _)| to < from) {
        b.copy_within(x_at + from..x_at + from + len, x_at + to);
    }
    for (from, to, len) in parts().rev().filter(|&(from, to, _)| to > from) {
        b.copy_within(x_at + from..x_at + from + len, x_at + to);
    }

    let at = x_at + new[k].start + cut.start;
    let made = init.init(unsafe { Slot::new(b[at..].as_mut_ptr(), need) });
    crate::invariant!(made == need);

    let mut end = tail;
    for r in new {
        b[x_at + end..x_at + r.start].fill(0);
        end = r.end;
    }
    b[x_at + end..].fill(0);
    T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), t_new);
    Ok(())
}

fn write<T, C>(c: &mut C, init: impl DstInit<T>, old: usize) -> Result<(), C::Err>
where
    T: ?Sized + SelfSized + Unsized,
    C: ?Sized + Cursor<T>,
{
    c.reserve(init.size().max(old))?;
    Ok(write_in(c.room_mut(), init, old)?)
}

/// What @init makes, over an @old bytes long T in @room.
fn write_in<T: ?Sized + SelfSized + Unsized>(room: &mut DstRoom<T>, init: impl DstInit<T>, old: usize)
    -> Result<(), NoRoom>
{
    let need = init.size();
    let b = unsafe { room.room_bytes(need.max(old)) }?;
    let made = init.init(unsafe { Slot::new(b.as_mut_ptr(), need) });
    crate::invariant!(made == need);
    if old > made {
        b[made..].fill(0);
    }
    Ok(())
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage> Cursor<T> for DstRoomIn<T, B> {
    type Err = B::Err;
    type Reborrow<'b> = &'b mut Self where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        DstRoomIn::room(self)
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        DstRoomIn::room_mut(self)
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), B::Err> {
        fits_in(bytes, self.capacity())?;
        Ok(())
    }

    fn reborrow(&mut self) -> &mut Self {
        self
    }
}

impl<T: ?Sized + SelfSized + Unsized> Cursor<T> for DstRoom<T> {
    type Err = NoRoom;
    type Reborrow<'b> = &'b mut DstRoom<T> where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        self
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        self
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), NoRoom> {
        fits_in(bytes, self.capacity())?;
        Ok(())
    }

    fn reborrow(&mut self) -> &mut DstRoom<T> {
        self
    }
}

// a reborrow of a lent cursor is the cursor's, not one more reference deep
impl<T: ?Sized + SelfSized + Unsized, C: ?Sized + Cursor<T>> Cursor<T> for &mut C {
    type Err = C::Err;
    type Reborrow<'b> = C::Reborrow<'b> where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        (**self).room()
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        (**self).room_mut()
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), C::Err> {
        (**self).reserve(bytes)
    }

    fn reborrow(&mut self) -> C::Reborrow<'_> {
        (**self).reborrow()
    }
}
