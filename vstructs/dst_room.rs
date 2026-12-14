// SPDX-License-Identifier: GPL-2.0

//! DstRoomIn<T, B>: one T - SelfSized, its head saying how long it is - at the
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
use core::alloc::AllocError;
use crate::{plain_bytes, plain_bytes_mut, write_counted, CountedHead, DstHead,
    InState, LastField, Plain, SelfSized, Unsized, Validated};
use pin_init::{init, init_zeroed, zeroed, Init, Zeroable, ZeroableOption};

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoomIn<T: ?Sized, B> {
    _t:  PhantomData<fn() -> *const T>,
    buf: B,
}

/// A DstRoomIn's storage: an array of plain elements, its length a type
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

/// A Storage as long as what's in it, within its capacity: a Vec's, an
/// InlineVec's - what a List that grows keeps its words in.
pub trait VecStorage: Storage + Default {
    /// What its reserve() takes besides the count: a Vec's allocation flags.
    type Gfp: Copy + Default;

    fn capacity(&self) -> usize;

    fn reserve(&mut self, additional: usize, gfp: Self::Gfp) -> Result<(), AllocError>;

    /// @n more, zeroed, if there's room for them: None, never a reallocation,
    /// if there isn't.
    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [Self::Elem]>;

    fn extend_from_slice(&mut self, s: &[Self::Elem]) -> Result<(), AllocError>;

    fn truncate(&mut self, len: usize);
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

/// @h written at the front of @elems: what a T's head there says it is.
fn write_head<H: Plain, E: Plain>(elems: &mut [E], h: H) {
    plain_bytes_mut(elems)[..size_of::<H>()].copy_from_slice(plain_bytes(&h));
}

impl<T: ?Sized + SelfSized + DstHead, B: Storage> DstRoomIn<T, B>
where
    T::Head: Default + Plain,
{
    /// @buf as a room, T's empty value - its head's Default - at its front:
    /// of storage it owns, or borrows.
    pub fn init_storage(mut buf: B) -> Self {
        write_head(buf.elems_mut(), T::Head::default());
        DstRoomIn { _t: PhantomData, buf }
    }
}

impl<T, B> DstRoomIn<T, B>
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

impl<T: ?Sized + LastField, B: Storage> DstRoomIn<T, B> {
    /// Its T's last field's room: the storage past its sized fields - what
    /// the last field grows into, growing its T.
    pub fn last_mut(&mut self) -> DstRoomIn<T::Last, &mut [B::Elem]> {
        let elem = size_of::<B::Elem>();
        const { assert!(T::LAST_AT % size_of::<B::Elem>() == 0, "a last field between a room's elements") };
        DstRoomIn { _t: PhantomData, buf: &mut self.buf.elems_mut()[T::LAST_AT / elem..] }
    }
}

impl<'a, T: ?Sized + SelfSized, E: Plain> DstRoomIn<T, &'a mut [E]> {
    /// Its first @n elements, as a room holding its T: past them isn't the
    /// T's to grow into. Panics if the T is longer.
    pub fn cut(self, n: usize) -> Self {
        let have = size_of_val::<T>(&self);
        let room = &mut self.buf[..n];
        assert!(have <= size_of_val(room), "a room cut to {} bytes, its T {have}", size_of_val(room));
        DstRoomIn { _t: PhantomData, buf: room }
    }

    /// Its T, for as long as it was lent: the room given up.
    pub fn into_mut(self) -> &'a mut T {
        let () = Self::ALIGNED;
        if let Err(e) = T::len_in(plain_bytes(self.buf)) {
            panic!("{e}, in its room");
        }
        unsafe { &mut *T::from_thin(self.buf.as_mut_ptr().cast()).cast_mut() }
    }
}

/// T's empty value - its head's Default - and the rest room for it to grow
/// into.
impl<T: ?Sized + SelfSized + DstHead, B: Storage + Zeroable> Default for DstRoomIn<T, B>
where
    T::Head: Default + Plain,
{
    fn default() -> Self {
        let mut r: Self = DstRoomIn { _t: PhantomData, buf: zeroed() };
        r.set_head(T::Head::default());
        r
    }
}

/// Any bytes are a T: the one its head says.
impl<T: ?Sized + SelfSized + Plain + DstHead<Head: Plain>, B: Storage + Zeroable> DstRoomIn<T, B> {
    /// The T @head says, zeroes past it. Panics if the room can't hold as
    /// many as it says.
    pub fn with_head(head: T::Head) -> Self {
        let mut r: Self = DstRoomIn { _t: PhantomData, buf: zeroed() };
        r.set_head(head);
        if let Err(e) = T::len_in(plain_bytes(r.buf.elems())) {
            panic!("{e}, in its room");
        }
        r
    }
}

impl<T: ?Sized + SelfSized + DstHead, B: Storage + Zeroable> DstRoomIn<T, B>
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

impl<T: ?Sized, B: Storage<Elem: Copy>> DstRoomIn<T, B> {
    /// Its room moved to @new, zeroed: as much of its storage as fits copied.
    /// The storage, not the T: a T read in parts - a superblock's header,
    /// before the rest - can say it's longer than its room, which is why that's
    /// grown.
    pub fn realloc_into(&mut self, mut new: B) {
        let keep = self.buf.elems().len().min(new.elems().len());
        new.elems_mut()[..keep].copy_from_slice(&self.buf.elems()[..keep]);
        self.buf = new;
    }
}

impl<T: ?Sized, B: Storage> DstRoomIn<T, B> {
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
    pub fn reborrow(&mut self) -> DstRoomIn<T, &mut [B::Elem]> {
        DstRoomIn { _t: PhantomData, buf: self.buf.elems_mut() }
    }
}

impl<T: ?Sized + SelfSized, B: Storage> DstRoomIn<T, B> {
    const ALIGNED: () = assert!(T::ALIGN <= align_of::<B::Elem>(),
                                "a DstRoomIn's storage, less aligned than what it holds");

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

impl<T: ?Sized + SelfSized, B: Storage> Deref for DstRoomIn<T, B> {
    type Target = T;

    fn deref(&self) -> &T {
        let () = Self::ALIGNED;
        if let Err(e) = T::len_in(plain_bytes(self.buf.elems())) {
            panic!("{e}, in its room");
        }
        unsafe { &*T::from_thin(self.buf.elems().as_ptr().cast()) }
    }
}

impl<T: ?Sized + SelfSized, B: Storage> DerefMut for DstRoomIn<T, B> {
    fn deref_mut(&mut self) -> &mut T {
        self.reborrow().into_mut()
    }
}

/// What holds a T in place, and its room - a DstRoomIn, or a List's entry in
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

impl<T: ?Sized + SelfSized, B: Storage> Cursor<T> for DstRoomIn<T, B> {
    type Elem = B::Elem;
    type Reborrow<'b> = DstRoomIn<T, &'b mut [B::Elem]> where Self: 'b;

    fn elems(&self) -> &[B::Elem] {
        DstRoomIn::elems(self)
    }

    fn grow(&mut self, n: usize) {
        Storage::grow(&mut self.buf, n);
    }

    fn spare_mut(&mut self) -> &mut [B::Elem] {
        let len = size_of_val::<T>(self).div_ceil(size_of::<B::Elem>());
        &mut self.buf.elems_mut()[len..]
    }

    fn reborrow(&mut self) -> DstRoomIn<T, &mut [B::Elem]> {
        DstRoomIn::reborrow(self)
    }
}

impl<T: ?Sized, E: Plain + Copy, const N: usize> Clone for DstRoomIn<T, [E; N]> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized, E: Plain + Copy, const N: usize> Copy for DstRoomIn<T, [E; N]> {}

// #[repr(transparent)] over B: zeroed, it's zeroed storage, which holds a T
// if zeroes are one
unsafe impl<T: ?Sized + Zeroable, B: Zeroable> Zeroable for DstRoomIn<T, B> {}

// #[repr(transparent)] over B: None is its None
unsafe impl<T: ?Sized, B: ZeroableOption> ZeroableOption for DstRoomIn<T, B> {}

/// Any storage as a room holding what it holds: a T any bytes are -
/// Unvalidated. A Validated T's room is made holding one: init_storage(),
/// T's empty value; validate(); cut(), last_mut() or reborrow(), of a room
/// holding one.
impl<T: ?Sized + Plain, B: Storage> DstRoomIn<T, B> {
    /// @buf as a room, holding what it holds.
    pub fn from_storage(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }

    /// What it's stored in, to edit: as any bytes are a T.
    pub fn storage_mut(&mut self) -> &mut B {
        &mut self.buf
    }
}

impl<T: ?Sized, B: Storage> DstRoomIn<T, B> {
    /// from_storage(), of a T that not any bytes are.
    ///
    /// # Safety
    /// @buf holds a T, in T's state.
    pub unsafe fn from_storage_unchecked(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }
}

impl<T: ?Sized + InState, B: Storage> DstRoomIn<T, B> {
    /// The same room, its T Validated: @validate is given its storage, and
    /// returns the Validated T it made of its front - or an error.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cast_plain_slice, cast_plain_slice_mut, DstHead, NoUninit, Plain, SelfSized, Unsized, VStructError};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TestHead {
        count: u32,
        _pad: u32,
    }
    unsafe impl NoUninit for TestHead {}
    unsafe impl Plain for TestHead {}

    #[repr(C)]
    struct TestDst {
        head: TestHead,
        tail: [u64],
    }

    impl DstHead for TestDst {
        type Head = TestHead;
    }

    unsafe impl Unsized for TestDst {
        type Elem = u64;
        const TAIL: usize = size_of::<TestHead>();
        const MIN_BYTES: usize = size_of::<TestHead>();
        const ALIGN: usize = align_of::<TestHead>();
        fn from_raw(p: *const u8, bytes: usize) -> *const Self {
            let n = (bytes - Self::TAIL) / size_of::<u64>();
            core::ptr::slice_from_raw_parts(p.cast::<u64>(), n) as *const Self
        }
        fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
            let n = (bytes - Self::TAIL) / size_of::<u64>();
            core::ptr::slice_from_raw_parts_mut(p.cast::<u64>(), n) as *mut Self
        }
    }

    unsafe impl SelfSized for TestDst {
        const ALIGN: usize = align_of::<TestHead>();
        const MIN_BYTES: usize = size_of::<TestHead>();
        unsafe fn from_thin(p: *const ()) -> *const Self {
            let h = unsafe { &*p.cast::<TestHead>() };
            core::ptr::slice_from_raw_parts(p.cast::<u64>(), h.count as usize) as *const Self
        }
        fn len_in(b: &[u8]) -> Result<usize, VStructError> {
            if b.len() < size_of::<TestHead>() {
                return Err(VStructError::Overrun { ty: "TestDst", want: size_of::<TestHead>(), have: b.len() });
            }
            let h: TestHead = unsafe { b.as_ptr().cast::<TestHead>().read_unaligned() };
            let need = size_of::<TestHead>() + (h.count as usize) * size_of::<u64>();
            if b.len() < need {
                return Err(VStructError::Overrun { ty: "TestDst", want: need, have: b.len() });
            }
            Ok(need)
        }
    }

    unsafe impl NoUninit for TestDst {}
    unsafe impl Plain for TestDst {}

    #[test]
    #[should_panic(expected = "in its room")]
    fn deref_panics_instead_of_oob_after_realloc_shrink() {
        let mut backing_big = [0u64; 8];
        let mut backing_small = [0u64; 1];
        let mut room: DstRoomIn<TestDst, &mut [u64]> =
            DstRoomIn::init_storage(&mut backing_big[..]);
        room.elems_mut()[0] = 4u64;
        room.realloc_into(&mut backing_small[..]);
        let _ = &*room;
    }

    #[test]
    #[should_panic(expected = "in its room")]
    fn into_mut_panics_instead_of_oob_after_realloc_shrink() {
        let mut backing_big = [0u64; 8];
        let mut backing_small = [0u64; 1];
        let mut room: DstRoomIn<TestDst, &mut [u64]> =
            DstRoomIn::init_storage(&mut backing_big[..]);
        room.elems_mut()[0] = 4u64;
        room.realloc_into(&mut backing_small[..]);
        let _ = room.into_mut();
    }

    #[test]
    fn cast_plain_slice_zst_returns_none() {
        let mut buf = [0u8; 8];
        assert!(cast_plain_slice::<core::marker::PhantomData<u8>>(&buf).is_none());
        assert!(cast_plain_slice_mut::<core::marker::PhantomData<u8>>(&mut buf).is_none());
        assert!(cast_plain_slice::<[u8; 0]>(&buf).is_none());
        assert!(cast_plain_slice_mut::<[u8; 0]>(&mut buf).is_none());
    }
}
