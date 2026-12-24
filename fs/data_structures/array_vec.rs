// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Copyright (c) Ulrik Sverdrup "bluss" 2015-2023
//
// Forked from arrayvec 0.7.8: its ArrayVec, with the error type and helpers,
// in one file; the crate's optional std, serde, borsh and zeroize support
// left out. What any vector does is Vector's (vector.rs): this is what's
// ArrayVec's own - its buffer, and what it does when it's full.

use core::cmp;
use core::fmt;
use core::iter;
use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};
use crate::data_structures::vector::{Buf, Cursor, Vector};
use pin_init::Zeroable;

mod sealed {
    pub trait Sealed {}
}

/// The integer an ArrayVec keeps its length in: its capacity must fit.
pub trait LenUint: Copy + sealed::Sealed {
    const MAX: usize;
    const ZERO: Self;

    /// Bytes that, before one, put it where a pointer's low byte is: InlineVec
    /// tags a length there.
    type WordPad: Copy;
    const WORD_PAD: Self::WordPad;

    fn from_usize(n: usize) -> Self;
    fn to_usize(self) -> usize;

    /// One from the native-endian bytes at the start of @b, at any alignment:
    /// None if there aren't enough.
    fn read(b: &[u8]) -> Option<Self>;
}

macro_rules! len_uint {
    ($($t:ty),*) => { $(
        impl sealed::Sealed for $t {}

        impl LenUint for $t {
            const MAX: usize = <$t>::MAX as usize;
            const ZERO: Self = 0;

            #[cfg(target_endian = "little")]
            type WordPad = [u8; 0];
            #[cfg(target_endian = "little")]
            const WORD_PAD: Self::WordPad = [];
            #[cfg(target_endian = "big")]
            type WordPad = [u8; size_of::<usize>() - size_of::<$t>()];
            #[cfg(target_endian = "big")]
            const WORD_PAD: Self::WordPad = [0; size_of::<usize>() - size_of::<$t>()];

            #[inline(always)]
            fn from_usize(n: usize) -> Self { n as $t }
            #[inline(always)]
            fn to_usize(self) -> usize { self as usize }

            fn read(b: &[u8]) -> Option<Self> {
                Some(<$t>::from_ne_bytes(b.get(..size_of::<$t>())?.try_into().ok()?))
            }
        }
    )* };
}
len_uint!(u8, u16, u32, usize);

// ── errors ──

/// Error value indicating insufficient capacity
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct CapacityError<T = ()> {
    element: T,
}

impl<T> CapacityError<T> {
    /// Create a new `CapacityError` from `element`.
    pub const fn new(element: T) -> CapacityError<T> {
        CapacityError {
            element: element,
        }
    }

    /// Extract the overflowing element
    pub fn element(self) -> T {
        self.element
    }

    /// Convert into a `CapacityError` that does not carry an element.
    pub fn simplify(self) -> CapacityError {
        CapacityError { element: () }
    }
}

const CAPERROR: &'static str = "insufficient capacity";

impl<T> fmt::Display for CapacityError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", CAPERROR)
    }
}

/// For what can't fail to be made - an infallible init, given room.
impl From<core::convert::Infallible> for CapacityError {
    fn from(e: core::convert::Infallible) -> Self {
        match e {}
    }
}

impl<T> fmt::Debug for CapacityError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", "CapacityError", CAPERROR)
    }
}

// ── utils ──

pub(crate) struct MakeMaybeUninit<T, const N: usize>(PhantomData<fn() -> T>);

impl<T, const N: usize> MakeMaybeUninit<T, N> {
    pub(crate) const VALUE: MaybeUninit<T> = MaybeUninit::uninit();

    pub(crate) const ARRAY: [MaybeUninit<T>; N] = [Self::VALUE; N];
}


// ── ArrayVec ──

/// A vector with a fixed capacity.
///
/// The `ArrayVec` is a vector backed by a fixed size array. It keeps track of
/// the number of initialized elements. The `ArrayVec<T, CAP, L>` is parameterized
/// by `T` for the element type and `CAP` for the maximum capacity.
///
/// Its length is kept in an `L`, u32 by default: `CAP` must fit in one, checked
/// when it's built.
///
/// The vector is a contiguous value (storing the elements inline) that you can store directly on
/// the stack if needed.
///
/// It offers a simple API but also dereferences to a slice, so that the full slice API is
/// available. The ArrayVec can be converted into a by value iterator.
pub type ArrayVec<T, const CAP: usize, L = u32> = Vector<ArrayBuf<[MaybeUninit<T>; CAP], L>>;

/// An ArrayBuf in slots it borrows - a table in a node's buffer - its length
/// the owner's, given back by len(). It drops nothing: its elements are Copy,
/// and the room's, so it has no destructor to hold its borrow of the room to
/// the end of its scope.
pub type RoomVec<'a, T, L = u32> = ManuallyDrop<Vector<ArrayBuf<&'a mut [T], L>>>;

/// Where an ArrayBuf's elements are: an array of its own, or slots it borrows.
///
/// # Safety
/// as_ptr() and as_mut_ptr() point to len() slots.
pub unsafe trait Slots {
    type Elem;

    fn len(&self) -> usize;
    fn as_ptr(&self) -> *const Self::Elem;
    fn as_mut_ptr(&mut self) -> *mut Self::Elem;
}

unsafe impl<T, const N: usize> Slots for [MaybeUninit<T>; N] {
    type Elem = T;

    fn len(&self) -> usize { N }
    fn as_ptr(&self) -> *const T { <[_]>::as_ptr(self).cast() }
    fn as_mut_ptr(&mut self) -> *mut T { <[_]>::as_mut_ptr(self).cast() }
}

unsafe impl<T: Copy> Slots for &mut [T] {
    type Elem = T;

    fn len(&self) -> usize { <[T]>::len(self) }
    fn as_ptr(&self) -> *const T { <[T]>::as_ptr(self) }
    fn as_mut_ptr(&mut self) -> *mut T { <[T]>::as_mut_ptr(self) }
}

/// An ArrayVec's buffer, or a RoomVec's.
#[repr(C)]
pub struct ArrayBuf<S, L: LenUint = u32> {
    len: L,
    // the `len` first elements of the array are initialized
    xs: S,
}

// zeroed is empty
unsafe impl<T, const CAP: usize, L: LenUint + Zeroable> Zeroable for ArrayBuf<[MaybeUninit<T>; CAP], L> {}

impl<T, const CAP: usize, L: LenUint> ArrayBuf<[MaybeUninit<T>; CAP], L> {
    const CAPACITY_FITS: () = assert!(CAP <= L::MAX, "ArrayVec: capacity doesn't fit its length type");

    const fn new() -> Self {
        let () = Self::CAPACITY_FITS;
        ArrayBuf { xs: MakeMaybeUninit::ARRAY, len: L::ZERO }
    }
}

impl<T, const CAP: usize, L: LenUint> Default for ArrayBuf<[MaybeUninit<T>; CAP], L> {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: xs is capacity() slots, the first len initialized
unsafe impl<S: Slots, L: LenUint> Buf for ArrayBuf<S, L> {
    type Elem = S::Elem;
    type Error = CapacityError;

    #[inline(always)]
    fn len(&self) -> usize {
        let len = self.len.to_usize();
        invariant!(len <= self.capacity());
        len
    }

    unsafe fn set_len(&mut self, length: usize) {
        debug_assert!(length <= self.capacity());
        self.len = L::from_usize(length);
    }

    #[inline(always)]
    fn capacity(&self) -> usize {
        self.xs.len().min(L::MAX)
    }

    fn as_ptr(&self) -> *const S::Elem {
        self.xs.as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut S::Elem {
        self.xs.as_mut_ptr()
    }

    fn reserve(&mut self, additional: usize) -> Result<(), CapacityError> {
        match additional <= self.capacity() - self.len() {
            true  => Ok(()),
            false => Err(CapacityError::new(())),
        }
    }
}

impl<'a, T: Copy, L: LenUint> Vector<ArrayBuf<&'a mut [T], L>> {
    /// A length past the room is the room's.
    pub fn in_room(room: &'a mut [T], len: usize) -> RoomVec<'a, T, L> {
        let len = len.min(room.len()).min(L::MAX);
        ManuallyDrop::new(Vector(ArrayBuf { len: L::from_usize(len), xs: room }))
    }
}

macro_rules! panic_oob {
    ($method_name:expr, $index:expr, $len:expr) => {
        panic!(concat!("ArrayVec::", $method_name, ": index {} is out of bounds in vector of length {}"),
               $index, $len)
    }
}

impl<T, const CAP: usize, L: LenUint> ArrayVec<T, CAP, L> {
    /// Create a new empty `ArrayVec`.
    ///
    /// The maximum capacity is given by the generic parameter `CAP`.
    ///
    /// ```
    /// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
    ///
    /// let mut array = ArrayVec::<_, 16>::new();
    /// array.push(1);
    /// array.push(2);
    /// assert_eq!(&array[..], &[1, 2]);
    /// assert_eq!(array.capacity(), 16);
    ///
    /// static ARRAY: ArrayVec<u8, 1024> = ArrayVec::new();
    /// ```
    #[inline]
    pub const fn new() -> ArrayVec<T, CAP, L> {
        Vector(ArrayBuf::new())
    }

    /// Push `element` to the end of the vector.
    ///
    /// ***Panics*** if the vector is already full.
    ///
    /// ```
    /// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
    ///
    /// let mut array = ArrayVec::<_, 2>::new();
    ///
    /// array.push(1);
    /// array.push(2);
    ///
    /// assert_eq!(&array[..], &[1, 2]);
    /// ```
    #[track_caller]
    pub fn push(&mut self, element: T) {
        self.try_push(element).unwrap()
    }

    /// Its elements, each by @f, in an ArrayVec of its capacity: as many as
    /// it has, so they fit.
    pub fn map<U, M: LenUint>(&self, mut f: impl FnMut(&T) -> U) -> ArrayVec<U, CAP, M> {
        let mut out = ArrayVec::new();
        for e in self.iter() {
            invariant!(out.len() < CAP);
            out.push(f(e));
        }
        out
    }

    /// Insert `element` at position `index`.
    ///
    /// Shift up all elements after `index`.
    ///
    /// It is an error if the index is greater than the length or if the
    /// arrayvec is full.
    ///
    /// ***Panics*** if the array is full or the `index` is out of bounds. See
    /// `try_insert` for fallible version.
    ///
    /// ```
    /// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
    ///
    /// let mut array = ArrayVec::<_, 2>::new();
    ///
    /// array.insert(0, "x");
    /// array.insert(0, "y");
    /// assert_eq!(&array[..], &["y", "x"]);
    ///
    /// ```
    #[track_caller]
    pub fn insert(&mut self, index: usize, element: T) {
        self.try_insert(index, element).unwrap()
    }
}

impl<B: Buf<Error = CapacityError>> Cursor<'_, B> {
    pub fn try_insert(&mut self, element: B::Elem) -> Result<(), CapacityError<B::Elem>> {
        invariant!(self.at <= self.vec.len());
        self.vec.try_insert(self.at, element)
    }
}

impl<B: Buf<Error = CapacityError>> Vector<B> {
    /// Push `element` to the end of the vector.
    ///
    /// Return `Ok` if the push succeeds, or return an error if the vector
    /// is already full.
    ///
    /// ```
    /// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
    ///
    /// let mut array = ArrayVec::<_, 2>::new();
    ///
    /// let push1 = array.try_push(1);
    /// let push2 = array.try_push(2);
    ///
    /// assert!(push1.is_ok());
    /// assert!(push2.is_ok());
    ///
    /// assert_eq!(&array[..], &[1, 2]);
    ///
    /// let overflow = array.try_push(3);
    ///
    /// assert!(overflow.is_err());
    /// ```
    pub fn try_push(&mut self, element: B::Elem) -> Result<(), CapacityError<B::Elem>> {
        if self.len() < self.capacity() {
            unsafe {
                self.push_unchecked(element);
            }
            Ok(())
        } else {
            Err(CapacityError::new(element))
        }
    }

    /// Insert `element` at position `index`.
    ///
    /// Shift up all elements after `index`; the `index` must be less than
    /// or equal to the length.
    ///
    /// Returns an error if vector is already at full capacity.
    ///
    /// ***Panics*** `index` is out of bounds.
    ///
    /// ```
    /// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
    ///
    /// let mut array = ArrayVec::<_, 2>::new();
    ///
    /// assert!(array.try_insert(0, "x").is_ok());
    /// assert!(array.try_insert(0, "y").is_ok());
    /// assert!(array.try_insert(0, "z").is_err());
    /// assert_eq!(&array[..], &["y", "x"]);
    ///
    /// ```
    pub fn try_insert(&mut self, index: usize, element: B::Elem) -> Result<(), CapacityError<B::Elem>> {
        if index > self.len() {
            panic_oob!("try_insert", index, self.len())
        }
        self.try_push(element)?;
        invariant!(index < self.len());
        self[index..].rotate_right(1);
        Ok(())
    }
}

/// Create an `ArrayVec` from an array.
///
/// ```
/// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
///
/// let mut array = ArrayVec::from([1, 2, 3]);
/// assert_eq!(array.len(), 3);
/// assert_eq!(array.capacity(), 3);
/// ```
// The default length type only: inference never applies a type parameter's
// default, so an impl generic over L leaves ArrayVec::from([1, 2, 3])'s L
// unknown - as std's From<[(K, V); N]> is for HashMap's default hasher only.
impl<T, const CAP: usize> From<[T; CAP]> for ArrayVec<T, CAP> {
    #[track_caller]
    fn from(array: [T; CAP]) -> Self {
        let array = ManuallyDrop::new(array);
        let mut vec = <ArrayVec<T, CAP>>::new();
        unsafe {
            (&*array as *const [T; CAP] as *const [MaybeUninit<T>; CAP])
                .copy_to_nonoverlapping(&mut vec.0.xs as *mut [MaybeUninit<T>; CAP], 1);
            vec.set_len(CAP);
        }
        vec
    }
}


/// Try to create an `ArrayVec` from a slice. This will return an error if the slice was too big to
/// fit.
///
/// ```
/// use bcachefs_kernel::data_structures::array_vec::ArrayVec;
/// use core::convert::TryInto as _;
///
/// let array: ArrayVec<_, 4> = (&[1, 2, 3] as &[_]).try_into().unwrap();
/// assert_eq!(array.len(), 3);
/// assert_eq!(array.capacity(), 4);
/// ```
impl<T, const CAP: usize, L: LenUint> core::convert::TryFrom<&[T]> for ArrayVec<T, CAP, L>
    where T: Clone,
{
    type Error = CapacityError;

    fn try_from(slice: &[T]) -> Result<Self, Self::Error> {
        let mut array = Self::new();
        array.extend_from_slice(slice)?;
        Ok(array)
    }
}

/// Extend the `ArrayVec` with an iterator.
///
/// ***Panics*** if extending the vector exceeds its capacity.
impl<T, const CAP: usize, L: LenUint> Extend<T> for ArrayVec<T, CAP, L> {
    /// Extend the `ArrayVec` with an iterator.
    ///
    /// ***Panics*** if extending the vector exceeds its capacity.
    #[track_caller]
    fn extend<I: IntoIterator<Item=T>>(&mut self, iter: I) {
        for elt in iter {
            if self.try_push(elt).is_err() {
                extend_panic();
            }
        }
    }
}

#[cold]
#[inline(never)]
#[track_caller]
fn extend_panic() -> ! {
    panic!("ArrayVec: capacity exceeded in extend/from_iter");
}

/// Create an `ArrayVec` from an iterator.
///
/// ***Panics*** if the number of elements in the iterator exceeds the arrayvec's capacity.
impl<T, const CAP: usize, L: LenUint> iter::FromIterator<T> for ArrayVec<T, CAP, L> {
    /// Create an `ArrayVec` from an iterator.
    ///
    /// ***Panics*** if the number of elements in the iterator exceeds the arrayvec's capacity.
    #[track_caller]
    fn from_iter<I: IntoIterator<Item=T>>(iter: I) -> Self {
        let mut array = ArrayVec::new();
        array.extend(iter);
        array
    }
}

impl<T, const CAP: usize, L: LenUint> Clone for ArrayVec<T, CAP, L>
    where T: Clone
{
    fn clone(&self) -> Self {
        self.iter().cloned().collect()
    }

    fn clone_from(&mut self, rhs: &Self) {
        // recursive case for the common prefix
        let prefix = cmp::min(self.len(), rhs.len());
        self[..prefix].clone_from_slice(&rhs[..prefix]);

        if prefix < self.len() {
            // rhs was shorter
            self.truncate(prefix);
        } else {
            self.extend(rhs[self.len()..].iter().cloned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ArrayBuf, Vector};

    #[test]
    fn room_vec() {
        let mut room = [0u32; 4];
        let mut v = Vector::<ArrayBuf<&mut [_], u8>>::in_room(&mut room, 1);
        v.try_insert(0, 1).unwrap();
        v.try_push(2).unwrap();
        v.try_push(3).unwrap();
        assert!(v.try_push(4).is_err());
        assert_eq!(v.pop_at(1), Some(0));
        assert_eq!(room, [1, 2, 3, 3]);
    }
}
