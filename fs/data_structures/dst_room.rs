// SPDX-License-Identifier: GPL-2.0

//! DstRoom<T, B>: one T - SelfSized, its head saying how long it is - at the
//! front of its storage B, the rest room for it to grow into: ArrayVec's, for
//! a single value. B is [E; N], its room a type parameter, or &mut [E], words
//! it borrows - a List's, a transaction's memory, another room's, as
//! reborrow() lends any room on. Or B is an InlineOrBoxed - InlineVec's, for a
//! single value: its room in itself, and once that's outgrown, a boxed slice.
//! Or an AlignedBox<[E], A>, for storage IO needs aligned further. Or a Box of
//! any storage - of MappedPages, a bio's own pages, as words.
//!
//! A room holds a T in T's state: what each way of making one here says, and
//! what its Deref trusts.
//!
//! The storage is its own element type, not T's: a T's tail may be bytes
//! under a header of words, as a typed key's value is under its bkey.

use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use crate::data_structures::{array_vec::LenUint, inline_vec::InlineVec};
use crate::util::alloc::{flags, AlignedBox, Alloc, AllocError, AllocGfp, Box, Flags, Global, Vec};
use crate::util::vstructs::{plain_bytes, plain_bytes_mut, write_counted, AnyBytes, CountedHead, DstHead,
    InState, LastField, Plain, SelfSized, Unsized, Validated};
use pin_init::{init, init_zeroed, zeroed, Init, Zeroable, ZeroableOption};

#[repr(transparent)]
pub struct DstRoom<T: ?Sized, B> {
    _t:  PhantomData<fn() -> *const T>,
    buf: B,
}

/// A DstRoom's storage: an array of plain elements, its length a type
/// parameter or a value - or an InlineOrBoxed's, which grows.
pub trait Storage {
    type Elem: Plain;

    fn elems(&self) -> &[Self::Elem];
    fn elems_mut(&mut self) -> &mut [Self::Elem];

    /// All of it, grown to at least @n elements if it grows - what it didn't
    /// have zeroed. A fixed room doesn't, and is what it is.
    fn grow(&mut self, _n: usize) -> &mut [Self::Elem] {
        self.elems_mut()
    }
}

impl<E: Plain> Storage for [E] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<E: Plain, const N: usize> Storage for [E; N] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<E: Plain, const A: usize> Storage for AlignedBox<[E], A> {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<T: ?Sized, E: Plain + Copy + Zeroable, const A: usize> DstRoom<T, AlignedBox<[E], A>> {
    /// Its room made @n elements, grown or shrunk: as much of its storage as
    /// fits copied, zeroes past it. The storage, not the T: a T read in parts
    /// - a superblock's header, before the rest - can say it's longer than
    /// its room, which is why that's grown.
    pub fn realloc(&mut self, n: usize, gfp: Flags) -> Result<(), AllocError> {
        let mut new = AlignedBox::<[E], A>::try_new_zeroed_slice_gfp(n, gfp)?;
        let keep = self.buf.len().min(n);
        new[..keep].copy_from_slice(&self.buf[..keep]);
        self.buf = new;
        Ok(())
    }
}

/// As many elements as it has: what's in it, within its capacity.
impl<E: Plain, A: AllocGfp, L: LenUint> Storage for Vec<E, A, L> {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<E: Plain, const N: usize, L: LenUint, A: Alloc + Copy> Storage for InlineVec<E, N, L, A> {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

/// A Storage as long as what's in it, within its capacity: a Vec's, an
/// InlineVec's - what a List that grows keeps its words in.
pub trait VecStorage: Storage + Default {
    fn capacity(&self) -> usize;

    fn reserve(&mut self, additional: usize) -> Result<(), AllocError>;

    /// @n more, zeroed, if there's room for them: None, never a reallocation,
    /// if there isn't.
    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [Self::Elem]>;

    fn extend_from_slice(&mut self, s: &[Self::Elem]) -> Result<(), AllocError>;

    fn truncate(&mut self, len: usize);
}

impl<E: Plain + Copy + Zeroable, A: AllocGfp, L: LenUint> VecStorage for Vec<E, A, L> {
    fn capacity(&self) -> usize {
        Vec::capacity(self)
    }

    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        Vec::reserve(self, additional)
    }

    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [E]> {
        self.extend_zeroed_within_capacity(n)
    }

    fn extend_from_slice(&mut self, s: &[E]) -> Result<(), AllocError> {
        Vec::extend_from_slice(self, s)
    }

    fn truncate(&mut self, len: usize) {
        Vec::truncate(self, len)
    }
}

impl<E: Plain + Copy + Zeroable, const N: usize, L: LenUint> VecStorage for InlineVec<E, N, L> {
    fn capacity(&self) -> usize {
        InlineVec::capacity(self)
    }

    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        InlineVec::reserve(self, additional)
    }

    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [E]> {
        let len = self.len();
        if n > self.capacity() - len {
            return None;
        }
        for _ in 0..n {
            self.push(zeroed()).expect("within its capacity");
        }
        Some(&mut self[len..])
    }

    fn extend_from_slice(&mut self, s: &[E]) -> Result<(), AllocError> {
        self.reserve(s.len())?;
        s.iter().try_for_each(|&e| self.push(e))
    }

    fn truncate(&mut self, len: usize) {
        InlineVec::truncate(self, len)
    }
}

impl<S: ?Sized + Storage> Storage for &mut S {
    type Elem = S::Elem;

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

impl<S: ?Sized + Storage, A: Alloc> Storage for Box<S, A> {
    type Elem = S::Elem;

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

/// @N elements in itself, and once they're outgrown, a boxed slice of at
/// least @B - grown __GFP_NOFAIL, doubling past that, so a value growing a
/// word at a time isn't a copy a word. Once boxed it stays boxed. Laid out as
/// a C tagged union, Inline first: zeroed, it's Inline, all zeroes.
#[repr(C, u8)]
pub enum InlineOrBoxed<E, const N: usize, const B: usize> {
    Inline([E; N]),
    Boxed(Box<[E]>),
}

// zeroed, the tag is Inline's, and its elements zeroes
unsafe impl<E: Zeroable, const N: usize, const B: usize> Zeroable for InlineOrBoxed<E, N, B> {}

impl<E: Plain + Copy + Zeroable, const N: usize, const B: usize> Storage for InlineOrBoxed<E, N, B> {
    type Elem = E;

    fn elems(&self) -> &[E] {
        match self {
            Self::Inline(a) => a,
            Self::Boxed(b)  => b,
        }
    }

    fn elems_mut(&mut self) -> &mut [E] {
        match self {
            Self::Inline(a) => a,
            Self::Boxed(b)  => b,
        }
    }

    /// Inline, with room, is all that's inline: the rest - growing, or a
    /// room that's grown - is grow_slow()'s.
    #[inline(always)]
    fn grow(&mut self, n: usize) -> &mut [E] {
        if n <= N && matches!(self, Self::Inline(_)) {
            let Self::Inline(a) = self else { unreachable!() };
            return a;
        }
        self.grow_slow(n)
    }
}

impl<E: Plain + Copy + Zeroable, const N: usize, const B: usize> InlineOrBoxed<E, N, B> {
    #[cold]
    #[inline(never)]
    fn grow_slow(&mut self, n: usize) -> &mut [E] {
        let have = self.elems().len();
        if n > have {
            let mut b = Box::try_zeroed_slice_in(n.max(B).max(have * 2), Global.with_flags(flags::NOFAIL))
                .expect("a __GFP_NOFAIL allocation");
            b[..have].copy_from_slice(self.elems());
            *self = Self::Boxed(Box::into_unflagged(b));
        }
        self.elems_mut()
    }
}

/// @h written at the front of @elems: what a T's head there says it is.
fn write_head<H: Plain, E: Plain>(elems: &mut [E], h: H) {
    plain_bytes_mut(elems)[..size_of::<H>()].copy_from_slice(plain_bytes(&h));
}

impl<T: ?Sized + SelfSized + DstHead, B: Storage> DstRoom<T, B>
where
    T::Head: Default + Plain,
{
    /// @buf as a room, T's empty value - its head's Default - at its front:
    /// of storage it owns, or borrows.
    pub fn init_storage(mut buf: B) -> Self {
        write_head(buf.elems_mut(), T::Head::default());
        DstRoom { _t: PhantomData, buf }
    }
}

impl<T, B> DstRoom<T, B>
where
    T: ?Sized + Unsized + DstHead<Head: CountedHead + Plain>,
    B: Storage,
{
    /// T made of @head and the elements it counts, @tail, zeroes past them:
    /// as from_arm_tailed() makes an arm. Panics if they aren't as many as
    /// @head says, or the room can't hold them.
    pub fn set_counted(&mut self, head: T::Head, tail: &[<T as Unsized>::Elem]) {
        let b = plain_bytes_mut(self.buf.elems_mut());
        b.fill(0);
        write_counted::<T>(b, &head, tail).unwrap_or_else(|e| panic!("{e}, in its room"));
    }
}

impl<T: ?Sized + LastField, B: Storage> DstRoom<T, B> {
    /// Its T's last field's room: the storage past its sized fields - what
    /// the last field grows into, growing its T.
    pub fn last_mut(&mut self) -> DstRoom<T::Last, &mut [B::Elem]> {
        let elem = size_of::<B::Elem>();
        const { assert!(T::LAST_AT % size_of::<B::Elem>() == 0, "a last field between a room's elements") };
        DstRoom { _t: PhantomData, buf: &mut self.buf.elems_mut()[T::LAST_AT / elem..] }
    }
}

impl<'a, T: ?Sized + SelfSized, E: Plain> DstRoom<T, &'a mut [E]> {
    /// Its first @n elements, as a room holding its T: past them isn't the
    /// T's to grow into. Panics if the T is longer.
    pub fn cut(self, n: usize) -> Self {
        let have = size_of_val::<T>(&self);
        let room = &mut self.buf[..n];
        assert!(have <= size_of_val(room), "a room cut to {} bytes, its T {have}", size_of_val(room));
        DstRoom { _t: PhantomData, buf: room }
    }

    /// Its T, for as long as it was lent: the room given up.
    pub fn into_mut(self) -> &'a mut T {
        let () = Self::ALIGNED;
        unsafe { &mut *T::from_thin(self.buf.as_mut_ptr().cast()).cast_mut() }
    }
}

/// T's empty value - its head's Default - and the rest room for it to grow
/// into.
impl<T: ?Sized + SelfSized + DstHead, E: Plain + Zeroable, const N: usize> Default for DstRoom<T, [E; N]>
where
    T::Head: Default + Plain,
{
    fn default() -> Self {
        let mut r: Self = DstRoom { _t: PhantomData, buf: zeroed() };
        r.set_head(T::Head::default());
        r
    }
}

impl<T: ?Sized + SelfSized + DstHead, B: Storage + Zeroable> DstRoom<T, B>
where
    T::Head: Default + Plain,
{
    /// Default's, made in place: for a room too big for the stack.
    pub fn init_default() -> impl Init<Self> {
        init!(Self { _t: PhantomData, buf <- init_zeroed() }).chain(|r: &mut Self| {
            r.set_head(T::Head::default());
            Ok(())
        })
    }
}

/// As the array's: T's empty value in its @N inline elements.
impl<T: ?Sized + SelfSized + DstHead, E: Plain + Copy + Zeroable, const N: usize, const B: usize> Default
    for DstRoom<T, InlineOrBoxed<E, N, B>>
where
    T::Head: Default + Plain,
{
    fn default() -> Self {
        let mut r: Self = DstRoom { _t: PhantomData, buf: InlineOrBoxed::Inline(zeroed()) };
        r.set_head(T::Head::default());
        r
    }
}

impl<T: ?Sized, B: Storage> DstRoom<T, B> {
    /// Its room, in bytes: the most the T may grow to.
    pub fn capacity(&self) -> usize {
        size_of_val(self.buf.elems())
    }

    /// All of its storage, grown to room for @n elements if it grows:
    /// Storage::grow().
    ///
    /// XXX: known soundness issue w.r.t. value type, as elems_mut()'s.
    pub fn grow(&mut self, n: usize) -> &mut [B::Elem] {
        Storage::grow(&mut self.buf, n)
    }

    /// All of its storage, the T first: for a T made in place, as by
    /// unpacking one.
    pub fn elems(&self) -> &[B::Elem] {
        self.buf.elems()
    }

    /// XXX: known soundness issue w.r.t. value type: any elements written
    /// under a T in T's state - Validated, if T is.
    pub fn elems_mut(&mut self) -> &mut [B::Elem] {
        self.buf.elems_mut()
    }

    /// What it's stored in: for what it does besides hold the T - its IO.
    pub fn storage(&self) -> &B {
        &self.buf
    }

    /// The same room, lent: its elements, holding its T - what's passed on,
    /// as BorrowedCursor::reborrow() passes a cursor on.
    pub fn reborrow(&mut self) -> DstRoom<T, &mut [B::Elem]> {
        DstRoom { _t: PhantomData, buf: self.buf.elems_mut() }
    }
}

impl<T: ?Sized + SelfSized, B: Storage> DstRoom<T, B> {
    const ALIGNED: () = assert!(T::ALIGN <= align_of::<B::Elem>(),
                                "a DstRoom's storage, less aligned than what it holds");

    /// @h written at the front of its storage, the T's head: what it says
    /// the T is.
    fn set_head(&mut self, h: T::Head)
    where
        T: DstHead,
        T::Head: Plain,
    {
        write_head(self.buf.elems_mut(), h);
    }
}

impl<T: ?Sized + SelfSized, B: Storage> Deref for DstRoom<T, B> {
    type Target = T;

    fn deref(&self) -> &T {
        let () = Self::ALIGNED;
        unsafe { &*T::from_thin(self.buf.elems().as_ptr().cast()) }
    }
}

impl<T: ?Sized + SelfSized, B: Storage> DerefMut for DstRoom<T, B> {
    fn deref_mut(&mut self) -> &mut T {
        self.reborrow().into_mut()
    }
}

/// What holds a T in place, and its room - a DstRoom, or a List's entry in
/// the List's words: what a T that changes its size is edited through.
pub trait Cursor<T: ?Sized>: DerefMut<Target = T> {
    type Elem: Plain;
    type Reborrow<'b>: Cursor<T, Elem = Self::Elem> where Self: 'b;

    /// Its storage, the T first: all the T may grow to.
    fn elems(&self) -> &[Self::Elem];

    /// Room for @n elements, if its storage grows: Storage::grow().
    fn grow(&mut self, n: usize);

    /// Its storage past the T: what the T may grow into, and what it gave up
    /// shrinking - not the T's, so whatever's written there is.
    fn spare_mut(&mut self) -> &mut [Self::Elem];

    /// The same T, in the same room, lent.
    fn reborrow(&mut self) -> Self::Reborrow<'_>;
}

impl<T: ?Sized + SelfSized, B: Storage> Cursor<T> for DstRoom<T, B> {
    type Elem = B::Elem;
    type Reborrow<'b> = DstRoom<T, &'b mut [B::Elem]> where Self: 'b;

    fn elems(&self) -> &[B::Elem] {
        DstRoom::elems(self)
    }

    fn grow(&mut self, n: usize) {
        Storage::grow(&mut self.buf, n);
    }

    fn spare_mut(&mut self) -> &mut [B::Elem] {
        let len = size_of_val::<T>(self).div_ceil(size_of::<B::Elem>());
        &mut self.buf.elems_mut()[len..]
    }

    fn reborrow(&mut self) -> DstRoom<T, &mut [B::Elem]> {
        DstRoom::reborrow(self)
    }
}

impl<T: ?Sized, E: Plain + Copy, const N: usize> Clone for DstRoom<T, [E; N]> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized, E: Plain + Copy, const N: usize> Copy for DstRoom<T, [E; N]> {}

// #[repr(transparent)] over B: zeroed, it's zeroed storage, which holds a T
// if zeroes are one
unsafe impl<T: ?Sized + Zeroable, B: Zeroable> Zeroable for DstRoom<T, B> {}

// #[repr(transparent)] over B: None is its None
unsafe impl<T: ?Sized, B: ZeroableOption> ZeroableOption for DstRoom<T, B> {}

/// Any storage as a room holding what it holds: a T any bytes are -
/// Unvalidated. A Validated T's room is made holding one: init_storage(),
/// T's empty value; validate(); cut(), last_mut() or reborrow(), of a room
/// holding one.
impl<T: ?Sized + AnyBytes, B: Storage> DstRoom<T, B> {
    /// @buf as a room, holding what it holds.
    pub fn from_storage(buf: B) -> Self {
        DstRoom { _t: PhantomData, buf }
    }

    /// What it's stored in, to edit: as any bytes are a T.
    pub fn storage_mut(&mut self) -> &mut B {
        &mut self.buf
    }
}

impl<T: ?Sized, B: Storage> DstRoom<T, B> {
    /// from_storage(), of a T that not any bytes are.
    ///
    /// # Safety
    /// @buf holds a T, in T's state.
    pub unsafe fn from_storage_unchecked(buf: B) -> Self {
        DstRoom { _t: PhantomData, buf }
    }
}

impl<T: ?Sized + InState, B: Storage> DstRoom<T, B> {
    /// The same room, its T Validated: @validate is given its storage, and
    /// returns the Validated T it made of its front - or an error.
    pub fn validate<E>(mut self, validate: impl FnOnce(&mut [B::Elem]) -> Result<&mut T::In<Validated>, E>)
        -> Result<DstRoom<T::In<Validated>, B>, E>
    {
        let elems = self.buf.elems_mut();
        let front = elems.as_ptr();
        let v = validate(elems)?;
        assert!(core::ptr::addr_eq(v, front), "a room validated as a value that isn't at its front");
        Ok(DstRoom { _t: PhantomData, buf: self.buf })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::Sb;

    /// realloc() keeps the storage, not the T: what a T read in parts has
    /// so far - its header, saying it's longer than its room - is kept, and
    /// never made a T past its room.
    #[test]
    fn realloc_keeps_storage() {
        let mut b = AlignedBox::<[u64], 8>::try_new_zeroed_slice_gfp(2, Flags::empty()).unwrap();
        b.copy_from_slice(&[u64::MAX, 7]);
        let mut r = DstRoom::<Sb<crate::util::vstructs::Unvalidated>, _>::from_storage(b);

        r.realloc(4, Flags::empty()).unwrap();
        assert_eq!(r.elems(), [u64::MAX, 7, 0, 0]);
        r.realloc(1, Flags::empty()).unwrap();
        assert_eq!(r.elems(), [u64::MAX]);
    }
}
