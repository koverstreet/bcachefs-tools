// SPDX-License-Identifier: GPL-2.0

//! DstVec<T, L, A>: a vector on a DstArray, its length the header and its
//! capacity the count, owned by a ThinBox - so it's a single pointer, its low
//! bit clear: InlineVec tags it. Its allocator is kept before its buffer, so
//! one with state - a bio's BioAlloc - is what it grows from and frees to.
//! What any vector does is Vector's (vector.rs): this is its buffer.

use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};
use core::slice;
use core::sync::atomic::{AtomicPtr, Ordering::Release};
use crate::data_structures::array_vec::LenUint;
use crate::data_structures::dst_array::DstArray;
use crate::data_structures::vector::{Buf, Vector};
use crate::util::alloc::{Alloc, AllocError, Global};
use crate::util::thin::ThinBox;
use crate::util::vstructs::{FlexArray, SelfSized};

#[repr(C)]
pub struct DstVecHead<L> {
    len: L,
}

type Elems<T, L> = DstArray<DstVecHead<L>, MaybeUninit<T>, L>;

pub type DstVec<T, L = u32, A = Global> = Vector<ThinBuf<T, L, A>>;

/// A DstVec's buffer: the allocation, which the ThinBox frees - the
/// elements are dropped by then, Vector's drop having cleared them.
#[repr(transparent)]
pub struct ThinBuf<T, L: LenUint = u32, A: Alloc + Copy = Global> {
    buf: ThinBox<Elems<T, L>, A>,
    _t:  PhantomData<T>,
}

impl<T, L: LenUint> DstVec<T, L> {
    pub fn with_capacity(cap: usize) -> Result<Self, AllocError> {
        Self::with_capacity_in(cap, Global)
    }

    /// with_capacity(), for what mustn't fail to allocate: past its length
    /// type is a bug.
    pub fn with_capacity_nofail(cap: usize) -> Self {
        assert!(cap <= L::MAX, "a DstVec of {cap}, past its length type");
        Vector(ThinBuf { buf: Elems::<T, L>::alloc_nofail(cap, DstVecHead { len: L::ZERO }), _t: PhantomData })
    }
}

impl<T, L: LenUint, A: Alloc + Copy> DstVec<T, L, A> {
    /// with_capacity(), from @alloc: its room what @alloc gave, which it's
    /// freed by.
    pub fn with_capacity_in(cap: usize, alloc: A) -> Result<Self, AllocError> {
        if cap > L::MAX {
            return Err(AllocError);
        }
        Ok(Vector(ThinBuf { buf: Elems::<T, L>::alloc_in(cap, DstVecHead { len: L::ZERO }, &alloc)?, _t: PhantomData }))
    }

    /// reserve(), the new allocation from @alloc - which frees it.
    pub fn reserve_in(&mut self, additional: usize, alloc: A) -> Result<(), AllocError> {
        self.0.reserve_in(additional, alloc)
    }

    /// What one with room for @cap is allocated as, its allocator before it:
    /// a mempool's element, for a pool of them.
    pub fn alloc_size(cap: usize) -> usize {
        Elems::<T, L>::layout::<A>(cap).expect("a DstVec's layout").0.size()
    }

    /// Its buffer, owned by the caller, as a word: from_raw()'s to take back.
    pub(crate) fn into_raw(self) -> NonNull<()> {
        let v = ManuallyDrop::new(self);
        ThinBox::as_ptr(&v.0.buf)
    }

    /// # Safety
    /// @p is a DstVec<T, L, A>'s into_raw(), this the one from_raw() of it.
    pub(crate) unsafe fn from_raw(p: NonNull<()>) -> Self {
        Vector(ThinBuf { buf: unsafe { ThinBox::from_raw(p) }, _t: PhantomData })
    }

    /// The elements of the buffer at @p, as an RCU reader sees them, their
    /// length read whole: as InlineVec::read_rcu().
    ///
    /// # Safety
    /// As InlineVec::read_rcu()'s, @p a DstVec's into_raw().
    pub(crate) unsafe fn read_rcu<'a>(p: *mut ()) -> &'a [T] {
        unsafe {
            let buf = Elems::<T, L>::from_thin(p);
            let len = ptr::read_volatile(&raw const (*p.cast::<DstVecHead<L>>()).len).to_usize();
            slice::from_raw_parts((&raw const (*buf).elems).cast::<T>(), len)
        }
    }
}

// SAFETY: its buffer is nr() slots, the first len initialized
unsafe impl<T, L: LenUint, A: Alloc + Copy> Buf for ThinBuf<T, L, A> {
    type Elem = T;
    type Error = AllocError;

    fn len(&self) -> usize {
        self.buf.head().len.to_usize()
    }

    unsafe fn set_len(&mut self, len: usize) {
        self.buf.head_mut().len = L::from_usize(len);
    }

    fn capacity(&self) -> usize {
        self.buf.nr()
    }

    fn as_ptr(&self) -> *const T {
        self.buf.elems.as_ptr().cast()
    }

    fn as_mut_ptr(&mut self) -> *mut T {
        self.buf.elems.as_mut_ptr().cast()
    }

    /// Room for @additional more: if there isn't, a new allocation at least
    /// twice the size, from its allocator; what it's grown out of freed as its
    /// elements say.
    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        self.reserve_in(additional, *ThinBox::allocator(&self.buf))
    }
}

impl<T, L: LenUint, A: Alloc + Copy> ThinBuf<T, L, A> {
    /// reserve(), the new allocation from @alloc - which frees it.
    fn reserve_in(&mut self, additional: usize, alloc: A) -> Result<(), AllocError> {
        let len = self.len();
        let want = len.checked_add(additional).ok_or(AllocError)?;
        if want <= self.capacity() {
            return Ok(());
        }
        if want > L::MAX {
            return Err(AllocError);
        }

        let cap = want.max(self.capacity().saturating_mul(2)).min(L::MAX);
        let new = unsafe { Elems::<T, L>::realloc_in(&self.buf, len, cap, DstVecHead { len: L::from_usize(len) }, &alloc)? };
        // by a release: an RCU reader that sees @new sees what was copied
        let word = unsafe { AtomicPtr::from_ptr((&raw mut self.buf).cast::<*mut ()>()) };
        let old = word.swap(ThinBox::into_raw(new).as_ptr(), Release);
        drop(unsafe { ThinBox::<Elems<T, L>, A>::from_raw(NonNull::new_unchecked(old)) });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_keeping_order() {
        let mut v = DstVec::<u64, u8>::with_capacity(1).unwrap();
        for i in 0..100 {
            v.push(i).unwrap();
        }
        assert_eq!(v.len(), 100);
        assert!(v.iter().copied().eq(0..100));
        assert!(v.reserve(200).is_err(), "past u8::MAX");
    }

    #[test]
    fn is_a_pointer() {
        assert_eq!(size_of::<DstVec<u64, u8>>(), size_of::<usize>());
    }

    /// Gives 256 bytes for anything up to that, as a mempool gives an element,
    /// and keeps what it's handed back.
    #[derive(Clone, Copy)]
    struct Rounding<'a>(&'a core::cell::Cell<Option<usize>>);

    unsafe impl core::alloc::Allocator for Rounding<'_> {
        fn allocate(&self, layout: core::alloc::Layout) -> Result<NonNull<[u8]>, core::alloc::AllocError> {
            let given = core::alloc::Layout::from_size_align(layout.size().max(256), layout.align()).unwrap();
            std::alloc::Global.allocate(given)
        }

        unsafe fn deallocate(&self, p: NonNull<u8>, layout: core::alloc::Layout) {
            self.0.set(Some(layout.size()));
            let given = core::alloc::Layout::from_size_align(layout.size().max(256), layout.align()).unwrap();
            unsafe { std::alloc::Global.deallocate(p, given) }
        }
    }

    unsafe impl Alloc for Rounding<'_> {
        crate::util::alloc::charges_itself!();
    }

    #[test]
    fn freed_by_what_it_was_given() {
        let freed = core::cell::Cell::new(None);
        let v = DstVec::<u64, u16, _>::with_capacity_in(2, Rounding(&freed)).unwrap();
        assert_eq!(v.capacity(), (256 - size_of::<Rounding>() - Elems::<u64, u16>::TAIL) / 8,
                   "its room is what the allocator gave, past the allocator kept before it");
        drop(v);
        assert_eq!(freed.get(), Some(256), "freed as the size it was given, not asked for");
    }
}
