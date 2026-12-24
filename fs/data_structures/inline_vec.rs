// SPDX-License-Identifier: GPL-2.0

//! A vector with room for @N elements in itself - on the stack, or in what
//! holds it - that moves them to the heap when it needs more: C's
//! DARRAY_PREALLOCATED(), for what's usually small and occasionally isn't.
//!
//! A union of the two, told apart by the low bit of the first word: on the
//! heap it's a DstVec's pointer, its low bit set; inline, that word's low
//! bytes are an @L holding the length shifted up past a clear low bit, and the
//! elements follow. So an inline length is at most @L's half, and N may be no
//! more; and all zeroes is an empty one, inline - it's Zeroable. Spilling is
//! a DstVec's allocation, from @A - kept beside the union for it; the DstVec
//! keeps its own - and fallible: an AllocError, where darray_make_room() is
//! -ENOMEM. Once on the heap it stays there: shrinking back would move the
//! elements again for nothing.
//!
//! Its elements are a slice, Deref'd: the slice's methods - iteration,
//! indexing, sort_unstable - are its. Growing it is reserve(), push() and
//! insert(), each fallible as the allocation under it is. What any vector
//! does is Vector's (vector.rs): this is its buffer.
//!
//! RCU readers may read it - read_rcu() - while its writer, its lock's holder,
//! changes it. A spill or a grow writes only the first word, with a release,
//! and never the inline elements after it, which nothing writes again once
//! they're spilled; what's grown out of is freed as its elements say, a grace
//! period on if they aren't FreeAnytime.

use core::mem::{offset_of, ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};
use core::slice;
use core::sync::atomic::{AtomicPtr, Ordering::{Acquire, Release}};
use crate::data_structures::array_vec::LenUint;
use crate::data_structures::dst_vec::DstVec;
use crate::data_structures::dst_room::{NoRoom, ReserveIn, Storage, VecStorage};
use crate::data_structures::vector::{Buf, Vector};
use crate::util::alloc::{flags, Alloc, AllocError, AllocGfp, Box, Global};
use crate::util::maybe_rcu_alloc::RcuFreeing;
use crate::util::rcu;
use crate::util::vstructs::Unit;
use cstruct_macros::MaybeZeroable;
use pin_init::Zeroable;

pub type InlineVec<T, const N: usize, L = u32, A = Global> = Vector<InlineBuf<T, N, L, A>>;

/// An InlineVec's buffer: inline, or a DstVec, which its drop frees - the
/// elements are dropped by then, Vector's drop having cleared them.
#[repr(C)]
pub struct InlineBuf<T, const N: usize, L: LenUint = u32, A: Alloc + Copy = Global> {
    repr:  Repr<T, N, L>,
    alloc: A,
}

#[repr(C)]
union Repr<T, const N: usize, L: LenUint> {
    /* a DstVec's into_raw() | SPILLED */
    heap: *mut (),
    inline: ManuallyDrop<Inline<T, N, L>>,
}

#[repr(C)]
struct Inline<T, const N: usize, L: LenUint> {
    pad: L::WordPad,
    /* the length << 1 */
    tag: L,
    elems: [MaybeUninit<T>; N],
}

const SPILLED: usize = 1;

unsafe impl<T: Send, const N: usize, L: LenUint, A: Alloc + Copy + Send> Send for InlineBuf<T, N, L, A> {}
unsafe impl<T: Sync, const N: usize, L: LenUint, A: Alloc + Copy + Sync> Sync for InlineBuf<T, N, L, A> {}

// zeroed, it's inline: a zero tag, its length 0
unsafe impl<T, const N: usize, L: LenUint, A: Alloc + Copy + Zeroable> Zeroable for InlineBuf<T, N, L, A> {}

impl<T, const N: usize, L: LenUint, A: Alloc + Copy> InlineBuf<T, N, L, A> {
    const fn new_in(alloc: A) -> Self {
        const { assert!(N <= L::MAX >> 1, "InlineVec: its inline capacity doesn't fit its length type") };

        let inline = Inline { pad: L::WORD_PAD, tag: L::ZERO, elems: [const { MaybeUninit::uninit() }; N] };
        Self { repr: Repr { inline: ManuallyDrop::new(inline) }, alloc }
    }

    fn spilled(&self) -> bool {
        // spilled, these are the pointer's low bytes
        unsafe { self.repr.inline.tag.to_usize() & SPILLED != 0 }
    }

    /// Its DstVec, spilled: still its own, a copy of the first word.
    fn heap(&self) -> ManuallyDrop<DstVec<T, L, A>> {
        debug_assert!(self.spilled());
        let p = unsafe { self.repr.heap }.map_addr(|a| a & !SPILLED);
        ManuallyDrop::new(unsafe { DstVec::from_raw(NonNull::new_unchecked(p)) })
    }

    /// # Safety
    /// It isn't spilled; the first @len are initialized, and @len is at most N.
    unsafe fn set_inline_len(&mut self, len: usize) {
        unsafe { (*self.repr.inline).tag = L::from_usize(len << 1) };
    }

    /// Its elements moved into @into, empty and with room for them, and what
    /// they were in freed, as they say. The first word alone is written, by a
    /// release, before that free: an RCU reader may be in the elements it
    /// had, and has to see what was copied into @into once it sees @into.
    fn move_into(&mut self, mut into: DstVec<T, L, A>) {
        let len = self.len();
        unsafe {
            ptr::copy_nonoverlapping(self.as_ptr(), into.as_mut_ptr(), len);
            into.set_len(len);
        }
        let old = self.spilled().then(|| ManuallyDrop::into_inner(self.heap()));

        let word = unsafe { AtomicPtr::from_ptr(&raw mut self.repr.heap) };
        word.store(into.into_raw().as_ptr().map_addr(|a| a | SPILLED), Release);

        if let Some(mut old) = old {
            unsafe { old.set_len(0) };
        }
    }

    fn reserve_in(&mut self, additional: usize, alloc: A) -> Result<(), AllocError> {
        let want = self.len().checked_add(additional).ok_or(AllocError)?;
        if want <= self.capacity() {
            return Ok(());
        }
        if want > L::MAX {
            return Err(AllocError);
        }

        let cap = want.max(self.capacity().saturating_mul(2)).min(L::MAX);
        self.move_into(DstVec::with_capacity_in(cap, alloc)?);
        Ok(())
    }
}

// SAFETY: inline, N slots after the tag, the first tag >> 1 initialized;
// spilled, its DstVec's
unsafe impl<T, const N: usize, L: LenUint, A: Alloc + Copy> Buf for InlineBuf<T, N, L, A> {
    type Elem = T;
    type Error = AllocError;

    fn len(&self) -> usize {
        if self.spilled() {
            self.heap().len()
        } else {
            unsafe { self.repr.inline.tag.to_usize() >> 1 }
        }
    }

    unsafe fn set_len(&mut self, len: usize) {
        if self.spilled() {
            unsafe { self.heap().set_len(len) };
        } else {
            unsafe { self.set_inline_len(len) };
        }
    }

    fn capacity(&self) -> usize {
        if self.spilled() { self.heap().capacity() } else { N }
    }

    fn as_ptr(&self) -> *const T {
        if self.spilled() {
            self.heap().as_ptr()
        } else {
            unsafe { self.repr.inline.elems.as_ptr().cast() }
        }
    }

    /// Where its elements are, all capacity() of them: for what writes them
    /// in place, the length its own - C's.
    fn as_mut_ptr(&mut self) -> *mut T {
        if self.spilled() {
            self.heap().as_mut_ptr()
        } else {
            unsafe { (*self.repr.inline).elems.as_mut_ptr().cast() }
        }
    }

    fn parts(&mut self) -> (*mut T, usize, usize) {
        if self.spilled() {
            let mut h = self.heap();
            (h.as_mut_ptr(), h.len(), h.capacity())
        } else {
            (self.as_mut_ptr(), self.len(), N)
        }
    }

    /// Room for @additional more: if there isn't, its elements moved to the
    /// heap, at least twice the room: darray_make_room().
    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        self.reserve_in(additional, self.alloc)
    }
}

impl<T, const N: usize, L: LenUint, A: Alloc + Copy> Drop for InlineBuf<T, N, L, A> {
    fn drop(&mut self) {
        if self.spilled() {
            drop(ManuallyDrop::into_inner(self.heap()));
        }
    }
}

impl<T, const N: usize, L: LenUint> Default for InlineBuf<T, N, L> {
    fn default() -> Self {
        Self::new_in(Global)
    }
}

impl<T, const N: usize, L: LenUint> InlineVec<T, N, L> {
    pub const fn new() -> Self {
        Self::new_in(Global)
    }

    /// new(), its inline room zeroes: so what an RCU reader may see before
    /// it's pushed - a length is published before the element it counts - is
    /// an element.
    pub fn new_zeroed() -> Self
    where
        T: Zeroable,
    {
        pin_init::zeroed()
    }
}

impl<T, const N: usize, L: LenUint, A: Alloc + Copy> InlineVec<T, N, L, A> {
    /// new(), spilling into what @alloc gives.
    pub const fn new_in(alloc: A) -> Self {
        Vector(InlineBuf::new_in(alloc))
    }

    /// Whether its elements are on the heap.
    pub fn spilled(&self) -> bool {
        self.0.spilled()
    }

    /// Its elements moved into @into, if it has more room - allocated before,
    /// as under a spinlock it must be - and what they were in freed, as they
    /// say; else @into back.
    pub fn grow_into(&mut self, into: DstVec<T, L, A>) -> Result<(), DstVec<T, L, A>> {
        if into.capacity() <= self.capacity() || !into.is_empty() {
            return Err(into);
        }
        self.0.move_into(into);
        Ok(())
    }

    /// Its elements, for an RCU reader while its writer - its lock's holder -
    /// changes it: what it's grown out of is freed a grace period on, its
    /// elements not FreeAnytime, and what it's grown into published after
    /// they're copied there. Its length isn't: a reader may see one before
    /// the element it counts, which publishes itself, an atomic.
    ///
    /// # Safety
    /// @v lives for 'a, its writer's stores to its elements are atomic, and
    /// it's had only through &mut by its writer and read_rcu() by readers.
    pub unsafe fn read_rcu<'a>(v: *const Self, _rcu: &'a rcu::ReadGuard) -> &'a [T] {
        <MaybeUninit<T> as RcuFreeing>::assert_rcu_freed();
        const { assert!(offset_of!(Inline<T, N, L>, elems) >= size_of::<usize>(),
                        "InlineVec: RCU readers need its elements past the first word, which a spill rewrites") };

        unsafe {
            let inline = (&raw const (*v).0.repr.inline).cast::<Inline<T, N, L>>();
            let tag = ptr::read_volatile(&raw const (*inline).tag).to_usize();
            if tag & SPILLED == 0 {
                slice::from_raw_parts((&raw const (*inline).elems).cast::<T>(), tag >> 1)
            } else {
                let word = AtomicPtr::from_ptr((&raw const (*v).0.repr.heap).cast_mut());
                DstVec::<T, L, A>::read_rcu(word.load(Acquire).map_addr(|a| a & !SPILLED))
            }
        }
    }
}

impl<E: Unit, const N: usize, L: LenUint, A: Alloc + Copy> VecStorage for InlineVec<E, N, L, A> {
    fn capacity(&self) -> usize {
        Vector::capacity(self)
    }

    fn extend_zeroed(&mut self, n: usize) -> Result<&mut [E], NoRoom> {
        self.extend_zeroed_within_capacity(n)
    }

    fn truncate(&mut self, len: usize) {
        Vector::truncate(self, len)
    }

    fn remove_range(&mut self, r: core::ops::Range<usize>) {
        self.drain(r);
    }
}

impl<E: Unit, const N: usize, L: LenUint, A: Alloc + Copy> ReserveIn<A> for InlineVec<E, N, L, A> {
    fn reserve_in(&mut self, additional: usize, alloc: A) -> Result<(), AllocError> {
        self.0.reserve_in(additional, alloc)
    }
}

/// @N elements in itself, and once they're outgrown, a boxed slice of at
/// least @B - grown __GFP_NOFAIL, doubling past that, so a value growing a
/// word at a time isn't a copy a word. Once boxed it stays boxed. Laid out as
/// a C tagged union, Inline first: zeroed, it's Inline, all zeroes.
#[repr(C, u8)]
#[derive(MaybeZeroable)]
pub enum InlineOrBoxed<E, const N: usize, const B: usize> {
    Inline([E; N]),
    Boxed(Box<[E]>),
}

impl<E: Unit, const N: usize, const B: usize> Storage for InlineOrBoxed<E, N, B> {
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
    /// room that's grown - is grow_slow()'s. It doesn't fail: __GFP_NOFAIL.
    #[inline(always)]
    fn grow(&mut self, n: usize) -> &mut [E] {
        if n <= N && matches!(self, Self::Inline(_)) {
            let Self::Inline(a) = self else { unreachable!() };
            return a;
        }
        self.grow_slow(n)
    }
}

impl<E: Unit, const N: usize, const B: usize> InlineOrBoxed<E, N, B> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spills_past_n_keeping_order() {
        let mut v = InlineVec::<u32, 2>::new();
        v.push(1).unwrap();
        v.insert(0, 0).unwrap();
        assert!(!v.spilled());

        // a third doesn't fit inline: the first two move with it
        v.insert(1, 5).unwrap();
        assert!(v.spilled());
        v.push(9).unwrap();
        assert_eq!(*v, [0, 5, 1, 9]);
    }

    #[test]
    fn reserve_spills_ahead() {
        let mut v = InlineVec::<u32, 4>::new();
        v.reserve(4).unwrap();
        assert!(!v.spilled(), "four fit");
        v.reserve(5).unwrap();
        assert!(v.spilled(), "five don't");
        assert!(v.is_empty());
    }

    #[test]
    fn a_u8_length() {
        let mut v = InlineVec::<u16, 3, u8>::new();
        for i in 0..200 {
            v.push(i).unwrap();
        }
        assert_eq!(v.len(), 200);
        assert_eq!(v[199], 199);
        assert!(v.reserve(100).is_err(), "past u8::MAX");
    }

    #[test]
    fn small_is_small() {
        assert_eq!(size_of::<InlineVec<u8, 7, u8>>(), size_of::<usize>());
    }

    #[test]
    fn grows_into_what_it_is_given() {
        let mut v = InlineVec::<u32, 2>::new_zeroed();
        v.push(1).unwrap();
        v.push(2).unwrap();

        assert!(v.grow_into(DstVec::with_capacity(2).unwrap()).is_err(), "no more room: handed back");
        assert!(v.grow_into(DstVec::with_capacity(4).unwrap()).is_ok());
        assert!(v.spilled());
        v.push(3).unwrap();
        assert!(v.grow_into(DstVec::with_capacity(8).unwrap()).is_ok());
        assert_eq!((&*v, v.capacity()), (&[1, 2, 3][..], 8));
    }
}
