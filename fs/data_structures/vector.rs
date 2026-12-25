// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Copyright (c) Ulrik Sverdrup "bluss" 2015-2023
//
// Vector<B>: a contiguous vector, over a buffer B that says where its
// elements are and how it grows - ArrayVec's inline array, Vec's allocation,
// DstVec's thin one, InlineVec's either. What a vector does is written once,
// here: most of it arrayvec 0.7.8's ArrayVec, made generic over the buffer.

use core::borrow::{Borrow, BorrowMut};
use core::cmp;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::mem::{self, MaybeUninit};
use core::ops::{Bound, Deref, DerefMut, RangeBounds};
use core::ptr;
use core::slice;
use crate::data_structures::dst_room::{fits_in, sizes_whole, DstInit, NoRoom, Slot, Storage};
use crate::util::alloc::{init_at, AllocError};
use crate::util::vstructs::{Unit, Unsized, VecStorage};
use pin_init::{Init, Zeroable};

/// Where a vector's elements are, and how it grows: users name the vector,
/// never this.
///
/// # Safety
/// as_ptr() and as_mut_ptr() point to capacity() slots - memory, at most
/// isize::MAX bytes - the first len() of them initialized; set_len(n) makes
/// the first n the initialized ones; reserve(n) Ok means there are n slots
/// past len().
pub unsafe trait Buf {
    type Elem;
    /// What growing fails with: AllocError, or CapacityError for one that
    /// doesn't grow.
    type Error;

    fn len(&self) -> usize;

    /// # Safety
    /// The first @len slots are initialized; whatever's past them is the
    /// caller's.
    unsafe fn set_len(&mut self, len: usize);

    fn capacity(&self) -> usize;

    fn as_ptr(&self) -> *const Self::Elem;

    fn as_mut_ptr(&mut self) -> *mut Self::Elem;

    fn parts(&mut self) -> (*mut Self::Elem, usize, usize) {
        (self.as_mut_ptr(), self.len(), self.capacity())
    }

    fn reserve(&mut self, additional: usize) -> Result<(), Self::Error>;
}

#[repr(transparent)]
pub struct Vector<B: Buf>(pub(crate) B);

// zeroed is empty, if the buffer's zeroed is
unsafe impl<B: Buf + Zeroable> Zeroable for Vector<B> {}

impl<B: Buf> Drop for Vector<B> {
    fn drop(&mut self) {
        self.clear();
    }
}

macro_rules! panic_oob {
    ($method_name:expr, $index:expr, $len:expr) => {
        panic!(concat!("Vector::", $method_name, ": index {} is out of bounds in vector of length {}"),
               $index, $len)
    }
}

impl<B: Buf> Vector<B> {
    /// Return the number of elements in the vector.
    #[inline(always)]
    pub fn len(&self) -> usize { self.0.len() }

    /// Returns whether the vector is empty.
    #[inline]
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// Return the capacity of the vector.
    #[inline(always)]
    pub fn capacity(&self) -> usize { self.0.capacity() }

    #[inline(always)]
    fn parts(&mut self) -> (*mut B::Elem, usize, usize) {
        let (p, len, cap) = self.0.parts();
        invariant!(len <= cap, cap <= isize::MAX as usize / size_of::<B::Elem>().max(1));
        (p, len, cap)
    }

    /// Return true if the vector is completely filled to its capacity, false otherwise.
    pub fn is_full(&self) -> bool { self.len() == self.capacity() }

    /// Returns the capacity left in the vector.
    pub fn remaining_capacity(&self) -> usize {
        invariant!(self.len() <= self.capacity());
        self.capacity() - self.len()
    }

    /// Room for @additional more: Ok if there's room, or the buffer grew.
    pub fn reserve(&mut self, additional: usize) -> Result<(), B::Error> {
        self.0.reserve(additional)
    }

    /// @init's element, made in place at the end - never on the stack.
    pub fn push_init<E: From<B::Error>>(&mut self, init: impl Init<B::Elem, E>) -> Result<&mut B::Elem, E> {
        self.reserve(1)?;
        let len = self.len();
        // SAFETY: reserve() left a slot past len(), uninitialized till @init
        // fills it - and counted only once it has
        unsafe {
            let slot = self.as_mut_ptr().add(len);
            init_at(init, slot)?;
            self.set_len(len + 1);
            Ok(&mut *slot)
        }
    }

    /// Push `element` to the end of the vector without checking the capacity.
    ///
    /// It is up to the caller to ensure the capacity of the vector is
    /// sufficiently large.
    ///
    /// This method uses *debug assertions* to check that the vector is not full.
    pub unsafe fn push_unchecked(&mut self, element: B::Elem) {
        let len = self.len();
        invariant!(len < self.capacity());
        unsafe {
            ptr::write(self.as_mut_ptr().add(len), element);
            self.set_len(len + 1);
        }
    }

    /// Clones of @other's elements, added: none if there isn't room for all
    /// of them, and it can't grow to make it.
    pub fn extend_from_slice(&mut self, other: &[B::Elem]) -> Result<(), B::Error>
    where
        B::Elem: Clone,
    {
        self.reserve(other.len())?;
        for e in other {
            unsafe { self.push_unchecked(e.clone()) };
        }
        Ok(())
    }

    /// @n more, zeroed, if there's room for them: None, never a reallocation,
    /// if there isn't.
    pub fn extend_zeroed_within_capacity(&mut self, n: usize) -> Option<&mut [B::Elem]>
    where
        B::Elem: Zeroable,
    {
        let (p, len, cap) = self.parts();
        if n > cap - len {
            return None;
        }
        unsafe {
            let p = p.add(len);
            p.write_bytes(0, n);
            self.set_len(len + n);
            Some(slice::from_raw_parts_mut(p, n))
        }
    }

    /// The T @init makes, in elements added for it, if there's room for them:
    /// NoRoom, never a reallocation, if there isn't.
    #[inline]
    pub fn extend_init_within_capacity<T>(&mut self, init: impl DstInit<T>) -> Result<&mut T, NoRoom>
    where
        T: ?Sized + Unsized,
        B::Elem: Unit,
    {
        const {
            assert!(<T as Unsized>::ALIGN <= align_of::<B::Elem>(), "a T in elements less aligned than it");
            assert!(sizes_whole::<T>(0, size_of::<B::Elem>()), "a T not whole elements long");
        }
        let len = self.len();
        let spare = self.spare_capacity_mut();
        let (p, free, room) = (spare.as_mut_ptr().cast::<u8>(), spare.len(), size_of_val(spare));
        let elem = size_of::<B::Elem>();
        unsafe {
            let need = fits_in(init.size(), room)?;
            let bytes = init.init(Slot::new(p, room));
            let n = bytes / elem;
            invariant!(bytes == need, n <= free);
            self.set_len(len + n);
            Ok(&mut *T::from_raw_mut(p, bytes))
        }
    }

    /// Shortens the vector, keeping the first `len` elements and dropping
    /// the rest.
    ///
    /// If `len` is greater than the vector’s current length this has no
    /// effect.
    pub fn truncate(&mut self, new_len: usize) {
        unsafe {
            let len = self.len();
            if new_len < len {
                self.set_len(new_len);
                let tail = slice::from_raw_parts_mut(self.as_mut_ptr().add(new_len), len - new_len);
                ptr::drop_in_place(tail);
            }
        }
    }

    /// Remove all elements in the vector.
    pub fn clear(&mut self) {
        self.truncate(0)
    }

    /// Remove the last element in the vector and return it.
    ///
    /// Return `Some(` *element* `)` if the vector is non-empty, else `None`.
    pub fn pop(&mut self) -> Option<B::Elem> {
        let new_len = self.len().checked_sub(1)?;
        unsafe {
            self.set_len(new_len);
            Some(ptr::read(self.as_ptr().add(new_len)))
        }
    }

    /// Remove the element at `index` and swap the last element into its place.
    ///
    /// This operation is O(1).
    ///
    /// Return the *element* if the index is in bounds, else panic.
    ///
    /// ***Panics*** if the `index` is out of bounds.
    pub fn swap_remove(&mut self, index: usize) -> B::Elem {
        self.swap_pop(index)
            .unwrap_or_else(|| {
                panic_oob!("swap_remove", index, self.len())
            })
    }

    /// Remove the element at `index` and swap the last element into its place.
    ///
    /// This is a checked version of `.swap_remove`.
    /// This operation is O(1).
    ///
    /// Return `Some(` *element* `)` if the index is in bounds, else `None`.
    pub fn swap_pop(&mut self, index: usize) -> Option<B::Elem> {
        let len = self.len();
        if index >= len {
            return None;
        }
        self.swap(index, len - 1);
        self.pop()
    }

    /// Remove the element at `index` and shift down the following elements.
    ///
    /// The `index` must be strictly less than the length of the vector.
    ///
    /// ***Panics*** if the `index` is out of bounds.
    pub fn remove(&mut self, index: usize) -> B::Elem {
        self.pop_at(index)
            .unwrap_or_else(|| {
                panic_oob!("remove", index, self.len())
            })
    }

    /// Remove the element at `index` and shift down the following elements.
    ///
    /// This is a checked version of `.remove(index)`. Returns `None` if there
    /// is no element at `index`. Otherwise, return the element inside `Some`.
    pub fn pop_at(&mut self, index: usize) -> Option<B::Elem> {
        if index >= self.len() {
            None
        } else {
            self.drain(index..index + 1).next()
        }
    }

    pub fn cursor_at(&mut self, at: usize) -> Cursor<'_, B> {
        let at = at.min(self.len());
        Cursor { vec: self, at }
    }

    /// Retains only the elements specified by the predicate.
    ///
    /// In other words, remove all elements `e` such that `f(&mut e)` returns false.
    /// This method operates in place and preserves the order of the retained
    /// elements.
    pub fn retain<F>(&mut self, mut f: F)
        where F: FnMut(&mut B::Elem) -> bool
    {
        // Check the implementation of
        // https://doc.rust-lang.org/std/vec/struct.Vec.html#method.retain
        // for safety arguments (especially regarding panics in f and when
        // dropping elements). Implementation closely mirrored here.

        let original_len = self.len();
        unsafe { self.set_len(0) };

        struct BackshiftOnDrop<'a, B: Buf> {
            v: &'a mut Vector<B>,
            processed_len: usize,
            deleted_cnt: usize,
            original_len: usize,
        }

        impl<B: Buf> Drop for BackshiftOnDrop<'_, B> {
            fn drop(&mut self) {
                invariant!(self.deleted_cnt <= self.processed_len, self.processed_len <= self.original_len);
                if self.deleted_cnt > 0 {
                    unsafe {
                        ptr::copy(
                            self.v.as_ptr().add(self.processed_len),
                            self.v.as_mut_ptr().add(self.processed_len - self.deleted_cnt),
                            self.original_len - self.processed_len
                        );
                    }
                }
                unsafe {
                    self.v.set_len(self.original_len - self.deleted_cnt);
                }
            }
        }

        let mut g = BackshiftOnDrop { v: self, processed_len: 0, deleted_cnt: 0, original_len };

        #[inline(always)]
        fn process_one<F: FnMut(&mut B::Elem) -> bool, B: Buf, const DELETED: bool>(
            f: &mut F,
            g: &mut BackshiftOnDrop<'_, B>
        ) -> bool {
            invariant!(g.deleted_cnt <= g.processed_len, g.processed_len < g.original_len);
            let cur = unsafe { g.v.as_mut_ptr().add(g.processed_len) };
            if !f(unsafe { &mut *cur }) {
                g.processed_len += 1;
                g.deleted_cnt += 1;
                unsafe { ptr::drop_in_place(cur) };
                return false;
            }
            if DELETED {
                unsafe {
                    let hole_slot = cur.sub(g.deleted_cnt);
                    ptr::copy_nonoverlapping(cur, hole_slot, 1);
                }
            }
            g.processed_len += 1;
            true
        }

        // Stage 1: Nothing was deleted.
        while g.processed_len != original_len {
            if !process_one::<F, B, false>(&mut f, &mut g) {
                break;
            }
        }

        // Stage 2: Some elements were deleted.
        while g.processed_len != original_len {
            process_one::<F, B, true>(&mut f, &mut g);
        }

        drop(g);
    }

    /// Each run of elements @same_bucket calls the same collapsed to its
    /// first: as std's - it's called on (later, kept), the later dropped if
    /// it says so.
    pub fn dedup_by(&mut self, mut same_bucket: impl FnMut(&mut B::Elem, &mut B::Elem) -> bool) {
        let mut kept = 0;
        for i in 1..self.len() {
            let (l, r) = self.split_at_mut(i);
            if !same_bucket(&mut r[0], &mut l[kept]) {
                kept += 1;
                self.swap(kept, i);
            }
        }
        self.truncate(kept + 1);
    }

    /// Returns the remaining spare capacity of the vector as a slice of
    /// `MaybeUninit<T>`.
    ///
    /// The returned slice can be used to fill the vector with data (e.g. by
    /// reading from a file) before marking the data as initialized using the
    /// [`set_len`] method.
    ///
    /// [`set_len`]: Vector::set_len
    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<B::Elem>] {
        let (p, len, cap) = self.parts();
        unsafe { slice::from_raw_parts_mut(p.add(len).cast(), cap - len) }
    }

    /// Set the vector’s length without dropping or moving out elements
    ///
    /// This method is `unsafe` because it changes the notion of the
    /// number of “valid” elements in the vector. Use with care.
    ///
    /// This method uses *debug assertions* to check that `length` is
    /// not greater than the capacity.
    pub unsafe fn set_len(&mut self, length: usize) {
        debug_assert!(length <= self.capacity());
        unsafe { self.0.set_len(length) }
    }

    /// Create a draining iterator that removes the specified range in the vector
    /// and yields the removed items from start to end. The element range is
    /// removed even if the iterator is not consumed until the end.
    ///
    /// Note: It is unspecified how many elements are removed from the vector,
    /// if the `Drain` value is leaked.
    ///
    /// **Panics** if the starting point is greater than the end point or if
    /// the end point is greater than the length of the vector.
    pub fn drain<R>(&mut self, range: R) -> Drain<'_, B>
        where R: RangeBounds<usize>
    {
        // Memory safety
        //
        // When the Drain is first created, it shortens the length of
        // the source vector to make sure no uninitialized or moved-from elements
        // are accessible at all if the Drain's destructor never gets to run.
        //
        // Drain will ptr::read out the values to remove.
        // When finished, remaining tail of the vec is copied back to cover
        // the hole, and the vector length is restored to the new length.
        //
        let len = self.len();
        let (start, end) = bounds(range, len);
        assert!(start <= end && end <= len, "drain: {start}..{end} out of 0..{len}");

        unsafe {
            self.set_len(start);
            let range_slice = slice::from_raw_parts(self.as_ptr().add(start), end - start);
            Drain {
                tail_start: end,
                tail_len: len - end,
                iter: range_slice.iter(),
                vec: self as *mut _,
            }
        }
    }

    /// The elements in `range` that `filter` picks, removed as the iterator
    /// gets to them, the rest staying in order: as `Vec::extract_if()`. Each
    /// removal shifts the elements after it down, as `remove()` does.
    ///
    /// **Panics** if the starting point is greater than the end point or if
    /// the end point is greater than the length of the vector.
    pub fn extract_if<F, R>(&mut self, range: R, filter: F) -> ExtractIf<'_, B, F>
        where F: FnMut(&mut B::Elem) -> bool,
              R: RangeBounds<usize>
    {
        let len = self.len();
        let (start, end) = bounds(range, len);
        assert!(start <= end && end <= len, "extract_if: {start}..{end} out of 0..{len}");
        ExtractIf { vec: self, idx: start, end, filter }
    }

    /// Returns the vector, replacing the original with a new empty one.
    pub fn take(&mut self) -> Self
        where B: Default
    {
        mem::take(self)
    }

    /// Return a slice containing all elements of the vector.
    pub fn as_slice(&self) -> &[B::Elem] {
        unsafe { slice::from_raw_parts(self.as_ptr(), self.len()) }
    }

    /// Return a mutable slice containing all elements of the vector.
    pub fn as_mut_slice(&mut self) -> &mut [B::Elem] {
        let len = self.len();
        unsafe { slice::from_raw_parts_mut(self.as_mut_ptr(), len) }
    }

    /// Return a raw pointer to the vector's buffer.
    pub fn as_ptr(&self) -> *const B::Elem {
        self.0.as_ptr()
    }

    /// Return a raw mutable pointer to the vector's buffer.
    pub fn as_mut_ptr(&mut self) -> *mut B::Elem {
        self.0.as_mut_ptr()
    }
}

/// A vector that allocates: what's added when it's full grows it, failing as
/// its allocation can - ArrayVec, which doesn't grow, has its own.
impl<B: Buf<Error = AllocError>> Vector<B> {
    pub fn push(&mut self, element: B::Elem) -> Result<(), AllocError> {
        self.reserve(1)?;
        unsafe { self.push_unchecked(element) };
        Ok(())
    }

    /// @iter's elements, added - Extend's, if it can allocate. An error keeps
    /// those added before it.
    pub fn extend(&mut self, iter: impl IntoIterator<Item = B::Elem>) -> Result<(), AllocError> {
        let mut iter = iter.into_iter();
        self.reserve(iter.size_hint().0)?;
        iter.try_for_each(|e| self.push(e))
    }

    /// A vector of @iter's elements: FromIterator's, if it can allocate.
    pub fn try_from_iter(iter: impl IntoIterator<Item = B::Elem>) -> Result<Self, AllocError>
        where B: Default
    {
        let mut v = Self::default();
        v.extend(iter)?;
        Ok(v)
    }

    /// @element put at @index, those after it moved up: std's, if it can
    /// allocate.
    pub fn insert(&mut self, index: usize, element: B::Elem) -> Result<(), AllocError> {
        let len = self.len();
        assert!(index <= len, "inserting at {index} in a vector of {len}");
        self.push(element)?;
        self[index..].rotate_right(1);
        Ok(())
    }
}

/// As many elements as it has: what's in it, within its capacity.
impl<B: Buf> Storage for Vector<B> where B::Elem: Unit {
    type Elem = B::Elem;

    fn elems(&self) -> &[B::Elem] {
        self
    }

    fn elems_mut(&mut self) -> &mut [B::Elem] {
        self
    }

    fn grow(&mut self, n: usize) -> &mut [B::Elem] {
        if let Some(more) = n.checked_sub(self.len()).filter(|&m| m != 0)
            && self.reserve(more).is_ok()
        {
            self.extend_zeroed_within_capacity(more).expect("room, just reserved");
        }
        self
    }
}

impl<B: Buf> VecStorage for Vector<B> where B::Elem: Unit {
    fn capacity(&self) -> usize {
        Vector::capacity(self)
    }

    #[inline]
    fn extend_init<T: ?Sized + Unsized>(&mut self, init: impl DstInit<T>) -> Result<&mut T, NoRoom> {
        self.extend_init_within_capacity(init)
    }

    fn truncate(&mut self, len: usize) {
        Vector::truncate(self, len)
    }

    fn remove_range(&mut self, r: core::ops::Range<usize>) {
        self.drain(r);
    }
}

/// @range's start and end, in something @len long.
fn bounds<R: RangeBounds<usize>>(range: R, len: usize) -> (usize, usize) {
    let start = match range.start_bound() {
        Bound::Unbounded => 0,
        Bound::Included(&i) => i,
        Bound::Excluded(&i) => i.saturating_add(1),
    };
    let end = match range.end_bound() {
        Bound::Excluded(&j) => j,
        Bound::Included(&j) => j.saturating_add(1),
        Bound::Unbounded => len,
    };
    (start, end)
}

impl<B: Buf> Deref for Vector<B> {
    type Target = [B::Elem];
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<B: Buf> DerefMut for Vector<B> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl<B: Buf + Default> Default for Vector<B> {
    /// Return an empty vector
    fn default() -> Self {
        Vector(B::default())
    }
}

/// A position between a vector's elements, not at one.
pub struct Cursor<'v, B: Buf> {
    pub(crate) vec: &'v mut Vector<B>,
    pub(crate) at:  usize,
}

impl<B: Buf> Cursor<'_, B> {
    fn split(&self) -> (&[B::Elem], &[B::Elem]) {
        invariant!(self.at <= self.vec.len());
        self.vec.split_at(self.at)
    }

    fn split_mut(&mut self) -> (&mut [B::Elem], &mut [B::Elem]) {
        invariant!(self.at <= self.vec.len());
        self.vec.split_at_mut(self.at)
    }

    pub fn prev(&self) -> Option<&B::Elem> { self.split().0.last() }
    pub fn next(&self) -> Option<&B::Elem> { self.split().1.first() }
    pub fn next_mut(&mut self) -> Option<&mut B::Elem> { self.split_mut().1.first_mut() }
    pub fn rest_mut(&mut self) -> &mut [B::Elem] { self.split_mut().1 }
    pub fn advance(&mut self) { self.at += usize::from(self.at < self.vec.len()) }
    pub fn remove_next(&mut self) -> Option<B::Elem> { self.vec.pop_at(self.at) }
    pub fn is_full(&self) -> bool { self.vec.is_full() }
}

/// Iterate the vector with references to each element.
impl<'a, B: Buf> IntoIterator for &'a Vector<B> {
    type Item = &'a B::Elem;
    type IntoIter = slice::Iter<'a, B::Elem>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}

/// Iterate the vector with mutable references to each element.
impl<'a, B: Buf> IntoIterator for &'a mut Vector<B> {
    type Item = &'a mut B::Elem;
    type IntoIter = slice::IterMut<'a, B::Elem>;
    fn into_iter(self) -> Self::IntoIter { self.iter_mut() }
}

/// Iterate the vector with each element by value.
///
/// The vector is consumed by this operation.
impl<B: Buf> IntoIterator for Vector<B> {
    type Item = B::Elem;
    type IntoIter = IntoIter<B>;
    fn into_iter(self) -> IntoIter<B> {
        IntoIter { index: 0, v: self, }
    }
}

/// By-value iterator for a vector.
pub struct IntoIter<B: Buf> {
    index: usize,
    v: Vector<B>,
}

impl<B: Buf> IntoIter<B> {
    /// Returns the remaining items of this iterator as a slice.
    pub fn as_slice(&self) -> &[B::Elem] {
        &self.v[self.index..]
    }

    /// Returns the remaining items of this iterator as a mutable slice.
    pub fn as_mut_slice(&mut self) -> &mut [B::Elem] {
        &mut self.v[self.index..]
    }
}

impl<B: Buf> Iterator for IntoIter<B> {
    type Item = B::Elem;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.v.len() {
            None
        } else {
            unsafe {
                let index = self.index;
                self.index = index + 1;
                Some(ptr::read(self.v.as_ptr().add(index)))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.v.len() - self.index;
        (len, Some(len))
    }
}

impl<B: Buf> DoubleEndedIterator for IntoIter<B> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.index == self.v.len() {
            None
        } else {
            unsafe {
                let new_len = self.v.len() - 1;
                self.v.set_len(new_len);
                Some(ptr::read(self.v.as_ptr().add(new_len)))
            }
        }
    }
}

impl<B: Buf> ExactSizeIterator for IntoIter<B> { }

impl<B: Buf> Drop for IntoIter<B> {
    fn drop(&mut self) {
        // panic safety: Set length to 0 before dropping elements.
        let index = self.index;
        let len = self.v.len();
        unsafe {
            self.v.set_len(0);
            let elements = slice::from_raw_parts_mut(
                self.v.as_mut_ptr().add(index),
                len - index);
            ptr::drop_in_place(elements);
        }
    }
}

impl<B: Buf> fmt::Debug for IntoIter<B>
where
    B::Elem: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(&self.v[self.index..])
            .finish()
    }
}

/// `Vector::extract_if()`'s.
pub struct ExtractIf<'a, B: Buf, F> {
    vec: &'a mut Vector<B>,
    idx: usize,
    end: usize,
    filter: F,
}

impl<B: Buf, F: FnMut(&mut B::Elem) -> bool> Iterator for ExtractIf<'_, B, F> {
    type Item = B::Elem;

    fn next(&mut self) -> Option<B::Elem> {
        let Some(i) = self.vec[self.idx..self.end].iter_mut().position(&mut self.filter) else {
            self.idx = self.end;
            return None;
        };
        self.idx += i;
        self.end -= 1;
        Some(self.vec.remove(self.idx))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.end - self.idx))
    }
}

/// A draining iterator for a vector.
pub struct Drain<'a, B: Buf> {
    /// Index of tail to preserve
    tail_start: usize,
    /// Length of tail
    tail_len: usize,
    /// Current remaining range to remove
    iter: slice::Iter<'a, B::Elem>,
    vec: *mut Vector<B>,
}

unsafe impl<'a, B: Buf> Sync for Drain<'a, B> where B::Elem: Sync {}
unsafe impl<'a, B: Buf> Send for Drain<'a, B> where B::Elem: Send {}

impl<'a, B: Buf> Iterator for Drain<'a, B> {
    type Item = B::Elem;

    fn next(&mut self) -> Option<Self::Item> {
        self.iter.next().map(|elt|
            unsafe {
                ptr::read(elt as *const _)
            }
        )
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl<'a, B: Buf> DoubleEndedIterator for Drain<'a, B>
{
    fn next_back(&mut self) -> Option<Self::Item> {
        self.iter.next_back().map(|elt|
            unsafe {
                ptr::read(elt as *const _)
            }
        )
    }
}

impl<'a, B: Buf> ExactSizeIterator for Drain<'a, B> {}

impl<'a, B: Buf> Drop for Drain<'a, B> {
    fn drop(&mut self) {
        // len is currently 0 so panicking while dropping will not cause a double drop.

        // exhaust self first
        while let Some(_) = self.next() { }

        if self.tail_len > 0 {
            unsafe {
                let source_vec = &mut *self.vec;
                // memmove back untouched tail, update to new length
                let start = source_vec.len();
                let tail = self.tail_start;
                let ptr = source_vec.as_mut_ptr();
                ptr::copy(ptr.add(tail), ptr.add(start), self.tail_len);
                invariant!(start.checked_add(self.tail_len).is_some());
                source_vec.set_len(start + self.tail_len);
            }
        }
    }
}

impl<B: Buf> Hash for Vector<B>
    where B::Elem: Hash
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        Hash::hash(&**self, state)
    }
}

impl<B: Buf> PartialEq for Vector<B>
    where B::Elem: PartialEq
{
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<B: Buf> PartialEq<[B::Elem]> for Vector<B>
    where B::Elem: PartialEq
{
    fn eq(&self, other: &[B::Elem]) -> bool {
        **self == *other
    }
}

impl<B: Buf> Eq for Vector<B> where B::Elem: Eq { }

impl<B: Buf> Borrow<[B::Elem]> for Vector<B> {
    fn borrow(&self) -> &[B::Elem] { self }
}

impl<B: Buf> BorrowMut<[B::Elem]> for Vector<B> {
    fn borrow_mut(&mut self) -> &mut [B::Elem] { self }
}

impl<B: Buf> AsRef<[B::Elem]> for Vector<B> {
    fn as_ref(&self) -> &[B::Elem] { self }
}

impl<B: Buf> AsMut<[B::Elem]> for Vector<B> {
    fn as_mut(&mut self) -> &mut [B::Elem] { self }
}

impl<B: Buf> fmt::Debug for Vector<B> where B::Elem: fmt::Debug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { (**self).fmt(f) }
}

impl<B: Buf> PartialOrd for Vector<B> where B::Elem: PartialOrd {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        (**self).partial_cmp(other)
    }

    fn lt(&self, other: &Self) -> bool {
        (**self).lt(other)
    }

    fn le(&self, other: &Self) -> bool {
        (**self).le(other)
    }

    fn ge(&self, other: &Self) -> bool {
        (**self).ge(other)
    }

    fn gt(&self, other: &Self) -> bool {
        (**self).gt(other)
    }
}

impl<B: Buf> Ord for Vector<B> where B::Elem: Ord {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        (**self).cmp(other)
    }
}
