// SPDX-License-Identifier: GPL-2.0

//! Variable-size values, built in place.
//!
//! A DST here - a key, a journal entry, a superblock section - is never built
//! by writing bytes and fixing up its length afterwards. It's described by a
//! constructor, DstInit. init() makes it in a Room at an offset, in one pass,
//! as Vec::extend() collects: each part of a known size - an entry, a copy, a
//! value - reserves its bytes and is written into the exact Slot that gives,
//! and what's made of parts whose number isn't known till they're made - a
//! List of entries, a head and its tail - is them one after another, its head
//! written last, once its length is. It says how long it made, every byte of
//! it written, so what a room is in needn't be zeroed first: the trait's
//! contract, so it's unsafe. A Room's reserve() grows it - a cursor's, Grow -
//! or says NoRoom - a Slot, fixed - or, for a room its caller sized from
//! size_at(), checks nothing - Exact. size_at(at) is where it ends, made at
//! @at, for what has to know first: a bset's gap, an allocation. A size past
//! usize, or past what T's length can say (SetLen::MAX_BYTES), is a bug, not
//! an error: what's sized from input is bounded by its caller first. A Slot's
//! own methods make a T or a part of one; what says what's made is a T -
//! assemble(), copy_parts(), copy_of(), assume_init() - is unsafe, and the
//! constructors here are what use it. Constructors compose: collect() is a
//! head and a tail made by another constructor, its length set through
//! SetLen; entries_by() is a List of entries, each, in debug builds, checked
//! against how the List's walk will measure it; CopyOf is a copy of an
//! existing value; an iterator of plain values makes a slice.
//!
//! A constructor is written into a room. DstRoom<T> is a T and the space
//! after it that it may grow into - a DST whose metadata is the room's
//! length; it derefs to the T at the length its head says. A Cursor holds a
//! room and grows it if it can: DstRoomIn, Box<DstRoom<T>, A> (alloc.rs), or a
//! lent &mut DstRoom, which can't grow. Cursor::set() replaces the T with what
//! a constructor makes, zeroing whatever the old one held past it; resize()
//! changes its length, through SetLen - the one place a head's length is
//! written. A room that can't hold what's asked fails with NoRoom, or whatever
//! its allocator makes of the allocation it didn't get: for transaction
//! memory, the restart that grows it.
//!
//! DstRoomIn<T, B> is a room in storage B: [E; N], &mut [E], an InlineOrBoxed
//! (in itself until outgrown, then a boxed slice), an AlignedBox for IO, or a
//! Box of any storage. The storage is its own element type, not T's - a T's
//! tail may be bytes under a header of words, as a typed key's value is under
//! its bkey. Storage::grow() grows it to at least what's asked, zeroed; fixed
//! storage doesn't grow. Storage::Err is what a room in it says when it can't
//! hold what's asked: NoRoom, or Infallible for storage that can't run out -
//! that grows without failing, or is sized for the most its T can be. A room
//! holds a T in T's state, which is what each way of making one says and what
//! its Deref trusts: made holding T's default or a constructor's T, or from
//! storage that's validated, or - for a T any bytes are - from any storage.
//! realloc_into() moves the storage, not the T: a T read in parts, a
//! superblock's header before the rest, may say it's longer than its room,
//! which is why the room is being grown.
//!
//! EntryCursor edits the List at the end of a T in place - find an entry,
//! then insert, remove, splice or resize there - the T's length following.
//! Its positions are byte offsets into the List; list_start is the List's
//! offset in the T. Entries are measured by M, as the List's walk measures
//! them.
//!
//! VecStorage and ReserveIn are what a ListBuf keeps its entries in: storage
//! as long as what's in it, grown by its own allocator or one the caller
//! passes, with flags of its own.

use core::convert::Infallible;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::alloc::AllocError;
use crate::{cast_plain_mut, plain_bytes, unit_bytes, unit_bytes_mut, DstDefault, Unit,
    DstHead, EntryWalk, InState, List, ListEnd, Measure, Plain, SelfSized, SetLen, Unsized,
    Validated};
use pin_init::{init, init_zeroed, zeroed, Init, Zeroable, ZeroableOption};

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoom<T: ?Sized>(T);

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoomIn<T: ?Sized, B: ?Sized> {
    _t:  PhantomData<fn() -> *const T>,
    buf: B,
}

pub trait Storage {
    type Elem: Unit;
    type Err: From<NoRoom> + core::fmt::Debug = NoRoom;

    fn elems(&self) -> &[Self::Elem];
    fn elems_mut(&mut self) -> &mut [Self::Elem];

    fn grow(&mut self, _n: usize) -> &mut [Self::Elem] {
        self.elems_mut()
    }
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

    fn grow(&mut self, n: usize) -> &mut [S::Elem] {
        (**self).grow(n)
    }
}

pub trait VecStorage: Storage {
    fn capacity(&self) -> usize;

    fn extend_init<T: ?Sized + Unsized>(&mut self, init: impl DstInit<T>)
        -> Result<&mut T, NoRoom>;

    fn truncate(&mut self, len: usize);

    fn remove_range(&mut self, r: core::ops::Range<usize>);
}

pub trait ReserveIn<B>: VecStorage {
    fn reserve_in(&mut self, additional: usize, alloc: B) -> Result<(), AllocError>;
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
        unit_bytes_mut(r.buf.elems_mut())[..size_of::<T::Head>()].copy_from_slice(plain_bytes(&head));
        if let Err(e) = T::len_in(unit_bytes(r.buf.elems())) {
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
        let b = unit_bytes(self.buf.elems());
        unsafe { &*(T::from_raw(b.as_ptr(), b.len()) as *const DstRoom<T>) }
    }

    pub fn room_mut(&mut self) -> &mut DstRoom<T> {
        let () = Self::ALIGNED;
        let b = unit_bytes_mut(self.buf.elems_mut());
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
        self.room
    }

    /// # Safety
    /// @v's bytes are a T.
    pub unsafe fn copy_of<V: ?Sized>(self, v: &V) -> &'a mut T
    where
        T: Unsized,
    {
        let n = size_of_val(v);
        debug_assert!(n <= self.room, "{n} bytes, copied into a slot of {}", self.room);
        unsafe {
            core::ptr::copy_nonoverlapping((v as *const V).cast::<u8>(), self.p, n);
            self.assume_made(n)
        }
    }

    /// # Safety
    /// Its first @bytes are a T.
    pub unsafe fn assume_made(self, bytes: usize) -> &'a mut T
    where
        T: Unsized,
    {
        unsafe { &mut *T::from_raw_mut(self.p, bytes) }
    }
}

impl<'a, T: ?Sized + Unsized> Slot<'a, T> {
    pub fn of<U: Unit>(s: &'a mut [U]) -> Self {
        const { assert!(T::ALIGN <= align_of::<U>(), "a slot in storage less aligned than what's made in it") };
        unsafe { Slot::new(s.as_mut_ptr().cast(), size_of_val(s)) }
    }

    pub fn make(mut self, init: impl DstInit<T>) -> Result<&'a mut T, NoRoom> {
        let n = init.init(&mut self, 0)?;
        Ok(unsafe { self.assume_made(n) })
    }

    pub fn copy(self, src: &T) -> &'a mut T {
        unsafe { self.copy_of(src) }
    }

    /// # Safety
    /// A T has an A at @at.
    pub unsafe fn part<A: ?Sized>(&mut self, at: usize) -> Slot<'_, A> {
        debug_assert!(at <= self.room, "a part at {at}, past its slot's {}", self.room);
        Slot { p: self.p.wrapping_add(at), room: self.room.wrapping_sub(at), _t: PhantomData }
    }

    /// # Safety
    /// As assume_made()'s, once the caller has written its first @bytes.
    pub unsafe fn as_ptr(&mut self, bytes: usize) -> *mut T {
        T::from_raw_mut(self.p, bytes)
    }

    /// # Safety
    /// @head says a T is as long as its head and @tail.
    pub unsafe fn copy_parts(self, head: &T::Head, tail: &[T::Elem]) -> &'a mut T
    where
        T: DstHead,
        T::Elem: Copy,
    {
        let n = T::TAIL + size_of_val(tail);
        debug_assert!(n <= self.room, "{n} bytes, copied into a slot of {}", self.room);
        unsafe {
            self.write_head(head);
            let elems = core::slice::from_raw_parts_mut(self.p.add(T::TAIL).cast::<MaybeUninit<T::Elem>>(), tail.len());
            for (d, s) in elems.iter_mut().zip(tail) {
                d.write(*s);
            }
            self.assume_made(n)
        }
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

/// # Safety
/// Once reserve(@end) has returned, the @end bytes from base() are the room's
/// alone to write, as aligned as what's made at each offset of them needs.
pub unsafe trait Room {
    type Err: From<NoRoom>;
    type Reborrow<'b>: Room<Err = Self::Err> where Self: 'b;

    /// @at is within what it's reserved already: where what's made so far
    /// ends.
    fn reserve(&mut self, at: usize, bytes: usize) -> Result<(), Self::Err>;

    fn base(&mut self) -> *mut u8;

    fn reborrow(&mut self) -> Self::Reborrow<'_>;

    #[inline(always)]
    fn slot<A: ?Sized>(&mut self, at: usize, bytes: usize) -> Result<Slot<'_, A>, Self::Err> {
        self.reserve(at, bytes)?;
        Ok(unsafe { Slot::new(self.base().wrapping_add(at), bytes) })
    }
}

unsafe impl<T: ?Sized> Room for Slot<'_, T> {
    type Err = NoRoom;
    type Reborrow<'b> = Slot<'b, T> where Self: 'b;

    #[inline(always)]
    fn reserve(&mut self, at: usize, bytes: usize) -> Result<(), NoRoom> {
        debug_assert!(at <= self.room, "a part at {at}, past its slot's {}", self.room);
        fits_in(bytes, self.room.wrapping_sub(at))?;
        Ok(())
    }

    fn base(&mut self) -> *mut u8 {
        self.p
    }

    fn reborrow(&mut self) -> Slot<'_, T> {
        Slot { p: self.p, room: self.room, _t: PhantomData }
    }
}

pub struct Exact<'a> {
    p:    *mut u8,
    room: usize,
    _b:   PhantomData<&'a mut [u8]>,
}

impl Exact<'_> {
    /// # Safety
    /// As Slot::new()'s, and what's made in it fits: its maker sized it.
    pub unsafe fn new(p: *mut u8, room: usize) -> Self {
        Exact { p, room, _b: PhantomData }
    }
}

unsafe impl Room for Exact<'_> {
    type Err = NoRoom;
    type Reborrow<'b> = Exact<'b> where Self: 'b;

    #[inline(always)]
    fn reserve(&mut self, at: usize, bytes: usize) -> Result<(), NoRoom> {
        debug_assert!(at <= self.room && bytes <= self.room - at,
                      "{bytes} bytes at {at}, made in a room sized {}", self.room);
        Ok(())
    }

    fn base(&mut self) -> *mut u8 {
        self.p
    }

    fn reborrow(&mut self) -> Exact<'_> {
        Exact { p: self.p, room: self.room, _b: PhantomData }
    }
}

pub struct Grow<'c, C: ?Sized, T: ?Sized>(pub &'c mut C, PhantomData<fn() -> *const T>);

unsafe impl<C, T> Room for Grow<'_, C, T>
where
    C: ?Sized + Cursor<T>,
    T: ?Sized + SelfSized + Unsized,
{
    type Err = C::Err;
    type Reborrow<'b> = Grow<'b, C, T> where Self: 'b;

    fn reserve(&mut self, at: usize, bytes: usize) -> Result<(), C::Err> {
        let Some(end) = at.checked_add(bytes) else { crate::bug!() };
        self.0.reserve(end)
    }

    fn base(&mut self) -> *mut u8 {
        (self.0.room_mut() as *mut DstRoom<T>).cast()
    }

    fn reborrow(&mut self) -> Grow<'_, C, T> {
        Grow(&mut *self.0, PhantomData)
    }
}

/// # Safety
/// @room's @n bytes from @at are what was just made there.
pub(crate) unsafe fn made_bytes<R: Room>(room: &mut R, at: usize, n: usize) -> &[u8] {
    unsafe { core::slice::from_raw_parts(room.base().wrapping_add(at), n) }
}

/// # Safety
/// init() makes a T at @at in @room - every byte of as many as it returns,
/// reserved first, and nothing uninitialized; size_at(@at) is where it ends,
/// for what has to know before it's made.
pub unsafe trait DstInit<T: ?Sized> {
    fn size_at(&self, at: usize) -> usize;

    fn size(&self) -> usize {
        self.size_at(0)
    }

    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err>;
}

pub struct CopyOf<'a, T: ?Sized>(pub &'a T);

unsafe impl<T: ?Sized + Unsized> DstInit<T> for CopyOf<'_, T> {
    fn size_at(&self, at: usize) -> usize {
        at + size_of_val(self.0)
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        Ok(size_of_val(room.slot::<T>(at, size_of_val(self.0))?.copy(self.0)))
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

unsafe impl<T: ?Sized + Unsized + SetLen, A: ?Sized + Unsized, I: DstInit<A>> DstInit<T> for Collect<T, A, I> {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        let end = round_end::<A>(self.tail.size_at(at + T::TAIL).max(at + T::MIN_BYTES),
                                 T::TAIL | T::MIN_BYTES, T::ALIGN);
        T::fits(end - at);
        end
    }

    #[inline]
    fn init<R: Room>(mut self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        room.reserve(at, T::TAIL)?;
        let made = T::TAIL + self.tail.init(room, at.wrapping_add(T::TAIL))?;
        let end = if T::MIN_BYTES <= T::TAIL && sizes_whole::<A>(T::TAIL, T::ALIGN) {
            made
        } else {
            round_end::<A>(made.max(T::MIN_BYTES), T::TAIL | T::MIN_BYTES, T::ALIGN)
        };
        T::fits(end);
        T::set_len(&mut self.head, end);
        unsafe { room.slot::<T>(at, end)?.assemble(&self.head, made, end) };
        Ok(end)
    }
}

fn elems_of<I: Iterator + Clone>(i: &I) -> usize {
    match i.size_hint() {
        (lo, Some(hi)) if lo == hi => lo,
        _                          => i.clone().count(),
    }
}

unsafe impl<I: Iterator<Item: Plain> + Clone> DstInit<[I::Item]> for I {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        let Some(end) = elems_of(self).checked_mul(size_of::<I::Item>()).and_then(|b| b.checked_add(at)) else { crate::bug!() };
        end
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let Some(bytes) = elems_of(&self).checked_mul(size_of::<I::Item>()) else { crate::bug!() };
        let mut slot = room.slot::<[I::Item]>(at, bytes)?;
        let mut written = 0;
        for (at, e) in slot.elems().iter_mut().zip(self) {
            at.write(e);
            written += 1;
        }
        Ok(size_of_val(unsafe { slot.assume_init(written) }))
    }
}

pub fn entries_by<E, M, J>(m: M, entries: J) -> EntriesBy<E, M, J::IntoIter>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: IntoIterator<Item: DstInit<E>, IntoIter: Clone>,
{
    EntriesBy(m, entries.into_iter(), PhantomData)
}

pub struct EntriesBy<E: ?Sized, M, J>(M, J, PhantomData<fn() -> *const E>);

unsafe impl<E, M, J> DstInit<List<E, Validated>> for EntriesBy<E, M, J>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: Iterator<Item: DstInit<E>> + Clone,
{
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        let n = self.1.clone().fold(0, |end, e| e.size_at(end));
        let Some(end) = at.checked_add(n) else { crate::bug!() };
        end
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let m = self.0;
        let mut err = None;
        let (_, end) = self.1.fold((room.reborrow(), Some(at)), #[inline(always)] |(mut r, end), e| {
            let end = end.and_then(|at| match e.init(&mut r, at) {
                Ok(made) => {
                    m.debug_assert_len(unsafe { made_bytes(&mut r, at, made) });
                    Some(at.wrapping_add(made))
                }
                Err(e) => {
                    err = Some(e);
                    None
                }
            });
            (r, end)
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(end.map_or(0, |end| end.wrapping_sub(at)))
    }
}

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

    fn set(&mut self, init: impl DstInit<T>) -> Result<(), Self::Err> {
        let old = size_of_val::<T>(self.room());
        write(self, init, old)
    }

    fn entries<E, End, M, L>(&mut self, list: L, m: M) -> EntryCursor<'_, Self, T, E, End, M, L>
    where
        E: ?Sized,
        L: Fn(&mut T) -> &mut List<E, Validated, End>,
    {
        let t: &mut T = self.room_mut();
        let t_len = size_of_val(t);
        let t_end = (&raw const *t).cast::<u8>().wrapping_add(t_len);
        let l = list(t);
        assert!(core::ptr::eq(l.as_bytes().as_ptr_range().end, t_end), "an entry cursor in a List not at its T's end");
        let list_start = t_len - l.as_bytes().len();
        EntryCursor { c: self, list, m, list_start, at: 0, _t: PhantomData }
    }

    fn reborrow(&mut self) -> Self::Reborrow<'_>;
}

fn write<T, C>(c: &mut C, init: impl DstInit<T>, old: usize) -> Result<(), C::Err>
where
    T: ?Sized + SelfSized + Unsized,
    C: ?Sized + Cursor<T>,
{
    let made = init.init(&mut Grow(&mut *c, PhantomData), 0)?;
    if made < old {
        unsafe { c.room_bytes(old) }?[made..].fill(0);
    }
    Ok(())
}

pub struct EntryCursor<'c, C: ?Sized, T: ?Sized, E: ?Sized, End, M, L> {
    c:          &'c mut C,
    list:       L,
    m:          M,
    list_start: usize,
    at:         usize,
    _t:         PhantomData<fn(&mut T) -> (&mut E, End)>,
}

impl<C, T, E, End, M, L> EntryCursor<'_, C, T, E, End, M, L>
where
    C: ?Sized + Cursor<T>,
    T: ?Sized + SelfSized + Unsized + SetLen<Head: Plain>,
    E: ?Sized + Unsized,
    End: ListEnd<E>,
    M: Measure<E>,
    L: Fn(&mut T) -> &mut List<E, Validated, End>,
{
    pub fn find(&mut self, mut f: impl FnMut(usize, &E) -> bool) -> bool {
        let mut w = (self.list)(self.c.room_mut()).iter_by_from(&self.m, self.at);
        let (at, found) = loop {
            let o = w.offset();
            match w.next() {
                Some(e) if f(o, e) => break (o, true),
                Some(_)            => {}
                None               => break (o, false),
            }
        };
        self.at = at;
        found
    }

    pub fn offset(&self) -> usize {
        self.at
    }

    fn span(&mut self, n: usize) -> (usize, usize) {
        let at = self.at;
        let mut w = (self.list)(self.c.room_mut()).iter_by_from(&self.m, at);
        let old = (0..n).map(|_| w.next().map_or_else(|| panic!("{n} entries from byte {at}, past its List's end"), size_of_val))
            .sum();
        (old, w.bytes_left())
    }

    fn rewrite(&mut self, (old, tail): (usize, usize), new: usize, f: impl FnOnce(&M, &mut [u8])) -> Result<(), C::Err> {
        let at = self.list_start + self.at;
        let (t_old, t_new) = (at + old + tail, T::fits(at + new + tail));
        let b = unsafe { self.c.room_bytes(t_new.max(t_old)) }?;
        b.copy_within(at + old..t_old, at + new);
        b[t_new..].fill(0);
        f(&self.m, &mut b[at..at + new]);
        T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), t_new);
        Ok(())
    }

    pub fn splice(&mut self, n: usize, init: impl DstInit<E>) -> Result<(), C::Err> {
        let (span, need) = (self.span(n), init.size());
        self.rewrite(span, need, |m, b| {
            let Ok(_) = init.init(&mut unsafe { Exact::new(b.as_mut_ptr(), need) }, 0) else { crate::bug!() };
            m.debug_assert_len(b);
        })
    }

    pub fn insert(&mut self, init: impl DstInit<E>) -> Result<(), C::Err> {
        self.splice(0, init)
    }

    pub fn remove_current(&mut self) {
        let span = self.span(1);
        self.rewrite(span, 0, |_, _| {}).expect("a T shrunk, in its room");
    }

    pub fn resize_current(&mut self, bytes: usize) -> Result<(), C::Err>
    where
        E: SetLen<Head: Plain>,
    {
        let span @ (old, _) = self.span(1);
        E::fits(bytes);
        self.rewrite(span, bytes, |m, b| {
            b[old.min(bytes)..].fill(0);
            E::set_len(cast_plain_mut(b).expect("an entry's head, at its start"), bytes);
            m.debug_assert_len(b);
        })
    }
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
        fits_in(bytes, size_of_val(Storage::grow(&mut self.buf, bytes.div_ceil(size_of::<B::Elem>()))))?;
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
