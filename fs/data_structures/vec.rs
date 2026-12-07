// SPDX-License-Identifier: GPL-2.0

//! Vec<T, A, L>: a growable array allocated by A, its length and capacity
//! L, laid out as C's darray - nr, size, data - with data NULL until it
//! allocates. The same in both builds. What any vector does is Vector's
//! (vector.rs): this is its buffer, and how it grows.

use core::alloc::Layout;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::NonNull;
use crate::data_structures::array_vec::LenUint;
use crate::data_structures::dst_room::VecStorage;
use crate::data_structures::vector::{Buf, Vector};
use crate::util::alloc::{stateless, Alloc, AllocError, AllocFor, AllocGfp, AllocTag, Box, Flags, Global};
use crate::util::vstructs::Plain;
use pin_init::Zeroable;

pub type Vec<T, A = Global, L = usize> = Vector<HeapBuf<T, A, L>>;

/// A Vec's buffer: its allocation, which its drop frees - the elements are
/// dropped by then, Vector's drop having cleared them.
#[repr(C)]
pub struct HeapBuf<T, A: Alloc = Global, L: LenUint = usize> {
    nr:    L,
    size:  L,
    data:  Option<NonNull<T>>,
    _p:    PhantomData<T>,
    /// what it allocates from: nothing, past the darray, for a stateless one
    alloc: A,
}

unsafe impl<T: Send, A: Alloc, L: LenUint> Send for HeapBuf<T, A, L> {}
unsafe impl<T: Sync, A: Alloc, L: LenUint> Sync for HeapBuf<T, A, L> {}

// Its elements are on the heap, and don't move with it: as a Box's
impl<T, A: Alloc, L: LenUint> Unpin for HeapBuf<T, A, L> {}

// zeroed is empty: nr and size 0, data NULL - as a kzalloc()'d darray - from
// an allocator zeroes are
unsafe impl<T, A: Alloc + Zeroable, L: LenUint> Zeroable for HeapBuf<T, A, L> {}

impl<T, A: Alloc, L: LenUint> HeapBuf<T, A, L> {
    const ZST: bool = size_of::<T>() == 0;

    const fn empty(alloc: A) -> Self {
        HeapBuf { nr: L::ZERO, size: L::ZERO, data: None, _p: PhantomData, alloc }
    }

    fn layout(cap: usize) -> Result<Layout, AllocError> {
        Layout::array::<T>(cap).map_err(|_| AllocError)
    }

    /// Room for @additional more, from @realloc - A's allocate() or grow(),
    /// of the old allocation, if any, charged to [T] - if there isn't.
    fn grow(&mut self, additional: usize,
            realloc: impl FnOnce(&A, Option<NonNull<u8>>, Layout, Layout, AllocTag)
                -> Result<NonNull<[u8]>, AllocError>)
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
        let p = realloc(&self.alloc, self.data.map(NonNull::cast), Self::layout(new_cap)?, Self::layout(cap)?,
                        AllocTag::of::<[T]>())?;
        self.data = Some(p.cast());
        self.size = L::from_usize(new_cap);
        Ok(())
    }

    /// Room for @additional more, from @alloc: an allocator for A - A with
    /// flags.
    fn reserve_in<B: AllocFor<A>>(&mut self, additional: usize, alloc: B) -> Result<(), AllocError> {
        // SAFETY: @p is A's, of @old
        self.grow(additional, |_, p, new, old, tag| match p {
            None    => alloc.allocate_tagged(new, tag),
            Some(p) => unsafe { alloc.grow_tagged(p, old, new, tag) },
        })
    }
}

// SAFETY: data is size slots - dangling for none - the first nr initialized
unsafe impl<T, A: Alloc, L: LenUint> Buf for HeapBuf<T, A, L> {
    type Elem = T;
    type Error = AllocError;

    fn len(&self) -> usize {
        self.nr.to_usize()
    }

    unsafe fn set_len(&mut self, len: usize) {
        self.nr = L::from_usize(len);
    }

    fn capacity(&self) -> usize {
        if Self::ZST { L::MAX } else { self.size.to_usize() }
    }

    fn as_ptr(&self) -> *const T {
        self.data.unwrap_or(NonNull::dangling()).as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut T {
        self.data.unwrap_or(NonNull::dangling()).as_ptr()
    }

    /// Room for @additional more: if there isn't, reallocated at least twice
    /// the size.
    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        // SAFETY: @p is A's, of @old
        self.grow(additional, |a, p, new, old, tag| match p {
            None    => a.allocate_tagged(new, tag),
            Some(p) => unsafe { a.grow_tagged(p, old, new, tag) },
        })
    }
}

impl<T, A: Alloc, L: LenUint> Drop for HeapBuf<T, A, L> {
    fn drop(&mut self) {
        if let Some(p) = self.data {
            let layout = Self::layout(self.capacity()).expect("its own layout");
            unsafe { self.alloc.deallocate(p.cast(), layout) };
        }
    }
}

impl<T, A: Alloc, L: LenUint> Default for HeapBuf<T, A, L> {
    fn default() -> Self {
        Self::empty(stateless())
    }
}

/// push_within_capacity()'s, with what wasn't pushed.
pub struct PushError<T>(pub T);

impl<T> Vec<T> {
    pub const fn new() -> Self {
        Vector(HeapBuf::empty(Global))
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

impl<T, A: Alloc> Vec<T, A> {
    pub const fn new_in(alloc: A) -> Self {
        Vector(HeapBuf::empty(alloc))
    }

    pub fn with_capacity_in(capacity: usize, alloc: A) -> Result<Self, AllocError> {
        let mut v = Vector(HeapBuf::empty(alloc));
        v.reserve(capacity)?;
        Ok(v)
    }
}

impl<T, A: Alloc, L: LenUint> Vec<T, A, L> {
    /// reserve(), from @alloc: an allocator for A - A with flags.
    pub fn reserve_in<B: AllocFor<A>>(&mut self, additional: usize, alloc: B) -> Result<(), AllocError> {
        self.0.reserve_in(additional, alloc)
    }

    /// push(), grown from @alloc: A with flags - what mustn't fail, or may
    /// run in interrupt context.
    pub fn push_in<B: AllocFor<A>>(&mut self, v: T, alloc: B) -> Result<(), AllocError> {
        self.reserve_in(1, alloc)?;
        unsafe { self.push_unchecked(v) };
        Ok(())
    }

    pub fn push_within_capacity(&mut self, v: T) -> Result<(), PushError<T>> {
        if self.len() == self.capacity() {
            return Err(PushError(v));
        }
        unsafe { self.push_unchecked(v) };
        Ok(())
    }

    /// # Safety
    /// The @additional past its length are initialized, and within its
    /// capacity.
    pub unsafe fn inc_len(&mut self, additional: usize) {
        invariant!(self.len() <= self.capacity(), additional <= self.capacity() - self.len());
        unsafe { self.set_len(self.len() + additional) };
    }

    /// # Safety
    /// @ptr is A's, of @capacity Ts - dangling, or NULL, for none - its first
    /// @length initialized.
    pub unsafe fn from_raw_parts(ptr: *mut T, length: usize, capacity: usize) -> Self {
        let data = if capacity != 0 && !HeapBuf::<T, A, L>::ZST { NonNull::new(ptr) } else { None };
        Vector(HeapBuf { nr: L::from_usize(length), size: L::from_usize(capacity), data, _p: PhantomData,
                         alloc: stateless() })
    }

    pub fn into_boxed_slice(self) -> Box<[T], A> {
        self.into()
    }

    /// Its allocation - dangling for none - length and capacity, the caller's.
    pub fn into_raw_parts(self) -> (*mut T, usize, usize) {
        let (p, len, cap, _) = self.into_raw_parts_with_alloc();
        (p, len, cap)
    }

    /// into_raw_parts(), and what it allocated from.
    pub fn into_raw_parts_with_alloc(self) -> (*mut T, usize, usize, A) {
        let mut v = ManuallyDrop::new(self);
        let alloc = unsafe { core::ptr::read(&v.0.alloc) };
        (v.as_mut_ptr(), v.len(), v.capacity(), alloc)
    }
}

impl<E: Plain + Copy + Zeroable, A: AllocGfp + Copy, L: LenUint> VecStorage for Vec<E, A, L> {
    type Gfp = Flags;

    fn capacity(&self) -> usize {
        Vector::capacity(self)
    }

    fn reserve(&mut self, additional: usize, gfp: Flags) -> Result<(), AllocError> {
        let alloc = self.0.alloc;
        Vec::reserve_in(self, additional, alloc.with_flags(gfp))
    }

    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [E]> {
        self.extend_zeroed_within_capacity(n)
    }

    fn extend_from_slice(&mut self, s: &[E]) -> Result<(), AllocError> {
        Vec::extend_from_slice(self, s)
    }

    fn truncate(&mut self, len: usize) {
        Vector::truncate(self, len)
    }
}
