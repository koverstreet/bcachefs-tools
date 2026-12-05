// SPDX-License-Identifier: GPL-2.0

//! Vec<T, A, L>: a growable array allocated by A, its length and capacity
//! L, laid out as C's darray - nr, size, data - with data NULL until it
//! allocates. The same in both builds.

use core::alloc::Layout;
use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull};
use core::slice;
use crate::data_structures::array_vec::LenUint;
use crate::data_structures::dst_room::{Storage, VecStorage};
use crate::util::alloc::{flags, stateless, AllocError, AllocGfp, AllocTag, Box, Flags, Global};
use crate::util::vstructs::Plain;
use pin_init::Zeroable;

#[repr(C)]
pub struct Vec<T, A: AllocGfp = Global, L: LenUint = usize> {
    nr:   L,
    size: L,
    data: Option<NonNull<T>>,
    _p:   PhantomData<(T, A)>,
}

unsafe impl<T: Send, A: AllocGfp, L: LenUint> Send for Vec<T, A, L> {}
unsafe impl<T: Sync, A: AllocGfp, L: LenUint> Sync for Vec<T, A, L> {}

// Its elements are on the heap, and don't move with it: as a Box's
impl<T, A: AllocGfp, L: LenUint> Unpin for Vec<T, A, L> {}

// zeroed is empty: nr and size 0, data NULL - as a kzalloc()'d darray
unsafe impl<T, A: AllocGfp, L: LenUint> Zeroable for Vec<T, A, L> {}

/// push_within_capacity()'s, with what wasn't pushed.
pub struct PushError<T>(pub T);

impl<T> Vec<T> {
    pub const fn new() -> Self {
        Self::empty()
    }

    pub fn with_capacity(capacity: usize) -> Result<Self, AllocError> {
        Self::with_capacity_in(capacity, Global)
    }

    pub fn from_elem(value: T, n: usize) -> Result<Self, AllocError>
    where
        T: Clone,
    {
        let mut v = Self::with_capacity(n)?;
        if n != 0 {
            for _ in 1..n {
                unsafe { v.push_unchecked(value.clone()) };
            }
            unsafe { v.push_unchecked(value) };
        }
        Ok(v)
    }
}

impl<T, A: AllocGfp> Vec<T, A> {
    /// Our allocators are stateless: @alloc only says which.
    pub const fn new_in(_alloc: A) -> Self
    where
        A: Copy,
    {
        Self::empty()
    }

    pub fn with_capacity_in(capacity: usize, _alloc: A) -> Result<Self, AllocError> {
        let mut v = Self::empty();
        v.reserve(capacity)?;
        Ok(v)
    }
}

impl<T, A: AllocGfp, L: LenUint> Vec<T, A, L> {
    const ZST: bool = size_of::<T>() == 0;

    const fn empty() -> Self {
        Vec { nr: L::ZERO, size: L::ZERO, data: None, _p: PhantomData }
    }

    pub fn len(&self) -> usize {
        self.nr.to_usize()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        if Self::ZST { L::MAX } else { self.size.to_usize() }
    }

    pub fn as_ptr(&self) -> *const T {
        self.data.unwrap_or(NonNull::dangling()).as_ptr()
    }

    pub fn as_mut_ptr(&mut self) -> *mut T {
        self.data.unwrap_or(NonNull::dangling()).as_ptr()
    }

    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<T>] {
        let (len, cap) = (self.len(), self.capacity());
        unsafe { slice::from_raw_parts_mut(self.as_mut_ptr().add(len).cast(), cap - len) }
    }

    fn layout(cap: usize) -> Result<Layout, AllocError> {
        Layout::array::<T>(cap).map_err(|_| AllocError)
    }

    /// Room for @additional more: if there isn't, reallocated at least twice
    /// the size.
    pub fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        let a = stateless::<A>();
        // SAFETY: @p is A's, of @old
        self.grow(additional, |p, new, old, tag| match p {
            None    => a.allocate_tagged(new, tag),
            Some(p) => unsafe { a.grow_tagged(p, old, new, tag) },
        })
    }

    pub fn reserve_gfp(&mut self, additional: usize, gfp: Flags) -> Result<(), AllocError> {
        let a = stateless::<A>();
        // SAFETY: @p is A's, of @old
        self.grow(additional, |p, new, old, tag| match p {
            None    => a.allocate_gfp_tagged(new, gfp, tag),
            Some(p) => unsafe { a.grow_gfp_tagged(p, old, new, gfp, tag) },
        })
    }

    /// Room for @additional more, from @realloc - A's allocate() or grow(),
    /// of the old allocation, if any, charged to [T] - if there isn't.
    fn grow(&mut self, additional: usize,
            realloc: impl FnOnce(Option<NonNull<u8>>, Layout, Layout, AllocTag) -> Result<NonNull<[u8]>, AllocError>)
        -> Result<(), AllocError>
    {
        let (len, cap) = (self.len(), self.capacity());
        let want = len.checked_add(additional).ok_or(AllocError)?;
        if want <= cap {
            return Ok(());
        }
        if want > L::MAX {
            return Err(AllocError);
        }

        let new_cap = want.max(cap.saturating_mul(2)).min(L::MAX);
        let p = realloc(self.data.map(NonNull::cast), Self::layout(new_cap)?, Self::layout(cap)?,
                        AllocTag::of::<[T]>())?;
        self.data = Some(p.cast());
        self.size = L::from_usize(new_cap);
        Ok(())
    }

    /// # Safety
    /// There's room.
    unsafe fn push_unchecked(&mut self, v: T) {
        let len = self.len();
        unsafe {
            self.as_mut_ptr().add(len).write(v);
            self.inc_len(1);
        }
    }

    pub fn push(&mut self, v: T) -> Result<(), AllocError> {
        self.reserve(1)?;
        unsafe { self.push_unchecked(v) };
        Ok(())
    }

    /// push(), with flags of its own: what may run in interrupt context.
    pub fn push_gfp(&mut self, v: T, gfp: Flags) -> Result<(), AllocError> {
        self.reserve_gfp(1, gfp)?;
        unsafe { self.push_unchecked(v) };
        Ok(())
    }

    /// push(), for what mustn't fail to allocate.
    pub fn push_nofail(&mut self, v: T) {
        self.push_gfp(v, flags::NOFAIL).expect("a vector grown past its length type")
    }

    pub fn push_within_capacity(&mut self, v: T) -> Result<(), PushError<T>> {
        if self.len() == self.capacity() {
            return Err(PushError(v));
        }
        unsafe { self.push_unchecked(v) };
        Ok(())
    }

    /// @n more, zeroed, if there's room for them: None, never a reallocation,
    /// if there isn't.
    pub fn extend_zeroed_within_capacity(&mut self, n: usize) -> Option<&mut [T]>
    where
        T: Zeroable,
    {
        let len = self.len();
        if n > self.capacity() - len {
            return None;
        }
        unsafe {
            let p = self.as_mut_ptr().add(len);
            p.write_bytes(0, n);
            self.inc_len(n);
            Some(slice::from_raw_parts_mut(p, n))
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        let len = self.len().checked_sub(1)?;
        self.nr = L::from_usize(len);
        Some(unsafe { self.as_ptr().add(len).read() })
    }

    pub fn extend_from_slice(&mut self, other: &[T]) -> Result<(), AllocError>
    where
        T: Clone,
    {
        self.reserve(other.len())?;
        for v in other {
            unsafe { self.push_unchecked(v.clone()) };
        }
        Ok(())
    }

    /// @v put at @index, those after it moved up: std's, if it can allocate.
    pub fn insert(&mut self, index: usize, v: T) -> Result<(), AllocError> {
        let len = self.len();
        assert!(index <= len, "inserting at {index} in a vector of {len}");
        self.push(v)?;
        self[index..].rotate_right(1);
        Ok(())
    }

    /// The element at @index, taken out, those after it moved down: std's.
    pub fn remove(&mut self, index: usize) -> T {
        let len = self.len();
        assert!(index < len, "removing element {index} of a vector of {len}");
        self[index..].rotate_left(1);
        self.pop().expect("not empty")
    }

    /// Its first @len kept, the rest dropped.
    pub fn truncate(&mut self, len: usize) {
        let old = self.len();
        if len >= old {
            return;
        }
        self.nr = L::from_usize(len);
        unsafe { ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.as_mut_ptr().add(len), old - len)) };
    }

    pub fn clear(&mut self) {
        self.truncate(0)
    }

    /// Each run of elements @same_bucket calls the same collapsed to its
    /// first: as std's - it's called on (later, kept), the later dropped if
    /// it says so.
    pub fn dedup_by(&mut self, mut same_bucket: impl FnMut(&mut T, &mut T) -> bool) {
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

    /// Only what @f keeps, in order.
    pub fn retain(&mut self, mut f: impl FnMut(&mut T) -> bool) {
        let len = self.len();
        let p = self.as_mut_ptr();
        /* if @f panics, what's past what it's seen leaks, rather than drops twice */
        self.nr = L::ZERO;

        let mut kept = 0;
        for i in 0..len {
            unsafe {
                let e = p.add(i);
                if f(&mut *e) {
                    if kept != i {
                        ptr::copy_nonoverlapping(e, p.add(kept), 1);
                    }
                    kept += 1;
                    self.nr = L::from_usize(kept);
                } else {
                    ptr::drop_in_place(e);
                }
            }
        }
    }

    /// Every element, by value, the vector left empty - its allocation kept.
    pub fn drain_all(&mut self) -> DrainAll<'_, T> {
        let len = self.len();
        self.nr = L::ZERO;
        DrainAll { elems: unsafe { slice::from_raw_parts_mut(self.as_mut_ptr(), len) }.iter_mut() }
    }

    /// # Safety
    /// The @additional past its length are initialized, and within its
    /// capacity.
    pub unsafe fn inc_len(&mut self, additional: usize) {
        invariant!(self.len() <= self.capacity(), additional <= self.capacity() - self.len());
        self.nr = L::from_usize(self.len() + additional);
    }

    /// # Safety
    /// @ptr is A's, of @capacity Ts - dangling, or NULL, for none - its first
    /// @length initialized.
    pub unsafe fn from_raw_parts(ptr: *mut T, length: usize, capacity: usize) -> Self {
        let data = if capacity != 0 && !Self::ZST { NonNull::new(ptr) } else { None };
        Vec { nr: L::from_usize(length), size: L::from_usize(capacity), data, _p: PhantomData }
    }

    pub fn into_boxed_slice(self) -> Box<[T], A> {
        self.into()
    }

    /// Its allocation - dangling for none - length and capacity, the caller's.
    pub fn into_raw_parts(self) -> (*mut T, usize, usize) {
        let mut v = ManuallyDrop::new(self);
        (v.as_mut_ptr(), v.len(), v.capacity())
    }
}

impl<T, A: AllocGfp, L: LenUint> Drop for Vec<T, A, L> {
    fn drop(&mut self) {
        self.clear();
        if let Some(p) = self.data {
            let layout = Self::layout(self.capacity()).expect("its own layout");
            unsafe { stateless::<A>().deallocate(p.cast(), layout) };
        }
    }
}

impl<T, A: AllocGfp, L: LenUint> Default for Vec<T, A, L> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T, A: AllocGfp, L: LenUint> Deref for Vec<T, A, L> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        unsafe { slice::from_raw_parts(self.as_ptr(), self.len()) }
    }
}

impl<T, A: AllocGfp, L: LenUint> DerefMut for Vec<T, A, L> {
    fn deref_mut(&mut self) -> &mut [T] {
        unsafe { slice::from_raw_parts_mut(self.as_mut_ptr(), self.len()) }
    }
}

/// Vec::drain_all()'s: what isn't taken is dropped with it.
pub struct DrainAll<'v, T> {
    elems: slice::IterMut<'v, T>,
}

impl<T> Iterator for DrainAll<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.elems.next().map(|e| unsafe { ptr::read(e) })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.elems.size_hint()
    }
}

impl<T> Drop for DrainAll<'_, T> {
    fn drop(&mut self) {
        for e in &mut self.elems {
            unsafe { ptr::drop_in_place(e) };
        }
    }
}

/// A Vec by value: its elements, then its allocation freed.
pub struct IntoIter<T, A: AllocGfp, L: LenUint = usize> {
    v:     ManuallyDrop<Vec<T, A, L>>,
    start: usize,
    end:   usize,
}

impl<T, A: AllocGfp, L: LenUint> Iterator for IntoIter<T, A, L> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        if self.start == self.end {
            return None;
        }
        self.start += 1;
        Some(unsafe { self.v.as_ptr().add(self.start - 1).read() })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.end - self.start, Some(self.end - self.start))
    }
}

impl<T, A: AllocGfp, L: LenUint> DoubleEndedIterator for IntoIter<T, A, L> {
    fn next_back(&mut self) -> Option<T> {
        if self.start == self.end {
            return None;
        }
        self.end -= 1;
        Some(unsafe { self.v.as_ptr().add(self.end).read() })
    }
}

impl<T, A: AllocGfp, L: LenUint> ExactSizeIterator for IntoIter<T, A, L> {}

impl<T, A: AllocGfp, L: LenUint> Drop for IntoIter<T, A, L> {
    fn drop(&mut self) {
        unsafe {
            let rest = self.v.as_mut_ptr().add(self.start);
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(rest, self.end - self.start));
            /* the elements are gone: the vector's drop frees the allocation */
            self.v.nr = L::ZERO;
            ManuallyDrop::drop(&mut self.v);
        }
    }
}

impl<T, A: AllocGfp, L: LenUint> IntoIterator for Vec<T, A, L> {
    type Item = T;
    type IntoIter = IntoIter<T, A, L>;

    fn into_iter(self) -> IntoIter<T, A, L> {
        let end = self.len();
        IntoIter { v: ManuallyDrop::new(self), start: 0, end }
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

impl<E: Plain + Copy + Zeroable, A: AllocGfp, L: LenUint> VecStorage for Vec<E, A, L> {
    type Gfp = Flags;

    fn capacity(&self) -> usize {
        Vec::capacity(self)
    }

    fn reserve(&mut self, additional: usize, gfp: Flags) -> Result<(), AllocError> {
        Vec::reserve_gfp(self, additional, gfp)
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
