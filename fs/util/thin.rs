// SPDX-License-Identifier: GPL-2.0

//! Thin pointers to a SelfSized type - a DST whose head records its length:
//! one word, the value's address, whatever its length.
//!
//! - ThinRef<'a, T>, ThinMut<'a, T>: a &T or &mut T, thin - for a slot that
//!   has room for a word.
//! - ThinBox<T, A>: an owned one, freed as T says (RcuFreeing): at once, or a
//!   grace period on - to the allocator it keeps before it.
//!
//! Each is made from a reference or a box, and derefs back to the T through
//! SelfSized::from_thin(): the value says how long it is, and nothing holding
//! one can change that.

use core::alloc::{Allocator, Layout};
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull, Pointee};
use crate::util::alloc::{with_alloc_layout, Alloc, AllocError, AllocTag, Box, Global};
use crate::util::maybe_rcu_alloc::{ByThin, RcuFreeing};
use crate::util::rcu::FreeAnytime;
use crate::util::vstructs::{dst_room::{DstInit, NoRoom, Slot}, SelfSized, Unsized};
use pin_init::{pin_init_from_closure, PinInit};

/// A &'a T, thin.
pub struct ThinRef<'a, T: ?Sized + SelfSized> {
    p:  NonNull<()>,
    _t: PhantomData<&'a T>,
}

// a &T's
unsafe impl<T: ?Sized + SelfSized + Sync> Send for ThinRef<'_, T> {}
unsafe impl<T: ?Sized + SelfSized + Sync> Sync for ThinRef<'_, T> {}

impl<T: ?Sized + SelfSized> Clone for ThinRef<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized + SelfSized> Copy for ThinRef<'_, T> {}

impl<'a, T: ?Sized + SelfSized> From<&'a T> for ThinRef<'a, T> {
    fn from(r: &'a T) -> Self {
        ThinRef { p: NonNull::from(r).cast(), _t: PhantomData }
    }
}

impl<'a, T: ?Sized + SelfSized> ThinRef<'a, T> {
    /// What a word that's a T's address - a ThinBox's into_raw(), linked from
    /// something readers walk - refers to.
    ///
    /// # Safety
    /// @p is a valid T's address, live and changed only through atomics for
    /// 'a.
    pub unsafe fn from_raw(p: NonNull<()>) -> Self {
        ThinRef { p, _t: PhantomData }
    }

    pub fn get(self) -> &'a T {
        // SAFETY: a &'a T's address
        unsafe { &*T::from_thin(self.p.as_ptr()) }
    }
}

impl<T: ?Sized + SelfSized> Deref for ThinRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.get()
    }
}

/// A &'a mut T, thin.
pub struct ThinMut<'a, T: ?Sized + SelfSized> {
    p:  NonNull<()>,
    _t: PhantomData<&'a mut T>,
}

// a &mut T's
unsafe impl<T: ?Sized + SelfSized + Send> Send for ThinMut<'_, T> {}
unsafe impl<T: ?Sized + SelfSized + Sync> Sync for ThinMut<'_, T> {}

impl<'a, T: ?Sized + SelfSized> From<&'a mut T> for ThinMut<'a, T> {
    fn from(r: &'a mut T) -> Self {
        ThinMut { p: NonNull::from(r).cast(), _t: PhantomData }
    }
}

impl<'a, T: ?Sized + SelfSized> ThinMut<'a, T> {
    /// ThinRef::from_raw(), mutably.
    ///
    /// # Safety
    /// @p is a valid T's address, live and referred to by nothing else for
    /// 'a.
    pub unsafe fn from_raw(p: NonNull<()>) -> Self {
        ThinMut { p, _t: PhantomData }
    }

    pub fn into_mut(self) -> &'a mut T {
        unsafe { &mut *T::from_thin(self.p.as_ptr()).cast_mut() }
    }
}

impl<T: ?Sized + SelfSized> Deref for ThinMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a &mut T's address, borrowed
        unsafe { &*T::from_thin(self.p.as_ptr()) }
    }
}

impl<T: ?Sized + SelfSized> DerefMut for ThinMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: a &mut T's address, borrowed mutably
        unsafe { &mut *T::from_thin(self.p.as_ptr()).cast_mut() }
    }
}

/// A Box<T, A>, thin, T freed as its markers say, by its reference's size, to
/// the A before it, as with_alloc_layout() has it.
#[repr(transparent)]
#[derive(cstruct_macros::NonZeroWord)]
pub struct ThinBox<T: ?Sized + SelfSized, A: Alloc + Copy = Global> {
    p:  NonNull<()>,
    _t: PhantomData<(Box<T, A>, A)>,
}

// a Box<T>'s
unsafe impl<T: ?Sized + SelfSized + Send, A: Alloc + Copy> Send for ThinBox<T, A> {}
unsafe impl<T: ?Sized + SelfSized + Sync, A: Alloc + Copy> Sync for ThinBox<T, A> {}

impl<T: ?Sized + SelfSized + Pointee<Metadata = usize>, A: Alloc + Copy> ThinBox<T, A> {
    /// What one @nr long - its tail array's length - is allocated as from A:
    /// A before it, as with_alloc_layout() has it, after an rcu_head if T
    /// needs one it hasn't; and its offset in that. An error past isize::MAX:
    /// the size for_value_raw() computes mustn't overflow, so it's bounded
    /// first, by the size at 0 plus @nr times the size at 1.
    pub fn layout(nr: usize) -> Result<(Layout, usize), AllocError> {
        let at = |n| unsafe { Layout::for_value_raw(ptr::from_raw_parts::<T>(ptr::null::<()>(), n)) };
        let (head, one) = (at(0).size(), at(1).size());
        nr.checked_mul(one).and_then(|b| b.checked_add(head)).filter(|&b| b <= isize::MAX as usize).ok_or(AllocError)?;
        let (with, off) = with_alloc_layout::<A>(at(nr))?;
        let (layout, offset) = <T as RcuFreeing>::layout_of(with)?;
        Ok((layout, offset + off))
    }
}

impl<T: ?Sized + SelfSized + Pointee<Metadata = usize>> ThinBox<T> {
    /// One @nr long made in place by @init, in zeroed memory: freed as T
    /// says. Fails with @init's error, or the allocation's.
    pub fn pin_init<E: From<AllocError>>(nr: usize, init: impl PinInit<T, E>) -> Result<Self, E> {
        const { assert!(T::ALIGN <= 8, "kvzalloc() aligns to 8") };
        let (layout, offset) = Self::layout(nr)?;
        let given = Global.allocate_zeroed_tagged(layout, AllocTag::of::<T>())?;
        let p = unsafe { given.cast::<u8>().add(offset) };
        if let Err(e) = unsafe { init.__init(ptr::from_raw_parts_mut::<T>(p.as_ptr().cast::<()>(), nr)) } {
            unsafe { Global.deallocate(given.cast(), layout) };
            return Err(e);
        }
        Ok(unsafe { Self::place(p, Global) })
    }
}

impl<T: ?Sized + SelfSized + Unsized + Pointee<Metadata = usize>> ThinBox<T> {
    /// The T @init makes, in zeroed memory: freed as T says. NoRoom if it can't
    /// be allocated.
    pub fn init(init: impl DstInit<T>) -> Result<Self, NoRoom> {
        let need = init.size();
        let nr = ptr::metadata(<T as Unsized>::from_raw(ptr::null(), need));
        let init = unsafe {
            pin_init_from_closure(move |slot: *mut T| {
                init.init(Slot::new(slot.cast(), need));
                Ok::<(), AllocError>(())
            })
        };
        Self::pin_init(nr, init).map_err(|AllocError| NoRoom { need, have: 0 })
    }
}

impl<T: ?Sized + SelfSized, A: Alloc + Copy> ThinBox<T, A> {
    /// FreeAnytime: a Box has no head before it, for what waits out readers
    /// with none of its own.
    pub fn new(b: Box<T, A>) -> Self
    where
        T: FreeAnytime,
    {
        const { assert!(size_of::<A>() == 0, "a ThinBox from a Box with an allocator with state: kept beside it, not before") };
        // the Box's allocation, ours: A has no state
        let mut b = ManuallyDrop::new(b);
        ThinBox { p: Box::as_non_null(&mut b).cast(), _t: PhantomData }
    }

    /// Its address, for something that holds a word - an atomic, a union's
    /// arm, a field C reads - to hand back to from_raw().
    pub fn into_raw(b: Self) -> NonNull<()> {
        ManuallyDrop::new(b).p
    }

    /// Its address, still its own - as into_raw()'s, its Box's: for a holder
    /// that hands its T out mutably by its own means.
    pub fn as_ptr(b: &Self) -> NonNull<()> {
        b.p
    }

    /// # Safety
    /// @p is a T that's had by nothing else: into_raw()'s, of a ThinBox<T, A>,
    /// this the one from_raw() of it - or @A's allocation of a T, its A before
    /// it as with_alloc_layout() has it, at RcuFreeing::layout_of() of that.
    pub unsafe fn from_raw(p: NonNull<()>) -> Self {
        ThinBox { p, _t: PhantomData }
    }

    pub fn as_ref(&self) -> ThinRef<'_, T> {
        ThinRef { p: self.p, _t: PhantomData }
    }

    pub fn as_mut(&mut self) -> ThinMut<'_, T> {
        ThinMut { p: self.p, _t: PhantomData }
    }

    /// The T at @p owned, @a written before it.
    ///
    /// # Safety
    /// @p is a T, made at layout()'s offset in @a's allocation of it.
    pub unsafe fn place(p: NonNull<u8>, a: A) -> Self {
        let b = unsafe { Self::from_raw(p.cast()) };
        unsafe { Self::allocator_at(&b).write(a) };
        b
    }

    /// What it was allocated from, before it: to grow it from.
    pub fn allocator(b: &Self) -> &A {
        unsafe { &*Self::allocator_at(b) }
    }

    fn allocator_at(t: &T) -> *mut A {
        let (_, off) = with_alloc_layout::<A>(Layout::for_value(t)).expect("a ThinBox's layout");
        unsafe { NonNull::from(t).cast::<u8>().sub(off).cast::<A>().as_ptr() }
    }
}

impl<T: ?Sized + SelfSized, A: Alloc + Copy> Deref for ThinBox<T, A> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: a Box<T>'s address
        unsafe { &*T::from_thin(self.p.as_ptr()) }
    }
}

impl<T: ?Sized + SelfSized, A: Alloc + Copy> DerefMut for ThinBox<T, A> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: a Box<T>'s address, ours
        unsafe { &mut *T::from_thin(self.p.as_ptr()).cast_mut() }
    }
}

impl<T: ?Sized + SelfSized, A: Alloc + Copy> Drop for ThinBox<T, A> {
    fn drop(&mut self) {
        let a = *Self::allocator(self);
        unsafe { <T as RcuFreeing>::free::<_, ByThin>(NonNull::from(&mut **self), &a) }
    }
}

#[cfg(test)]
mod unsized_tests {
    use crate::util::vstructs::*;
    use crate::types::{Le16, Le32};
    use crate::util::thin::ThinRef;
    use cstruct_macros::{unsized_vstruct, MaybeZeroable, Plain};

    /// A container of tents: 8 bytes of header, its u64s counting what follows.
    #[unsized_vstruct(u64s = u64s, tail = start: [u64], entries = Tent)]
    #[repr(C, align(8))]
    #[derive(Default, MaybeZeroable, Plain)]
    pub struct Tcont {
        u64s:      Le32,
        pub tag:   u32,
    }

    /// An entry, its u64s counting itself, as a superblock field's does.
    #[unsized_vstruct(u64s = u64s, start = 0)]
    #[repr(C)]
    #[derive(Default, MaybeZeroable, Plain)]
    pub struct Tent {
        u64s:      Le16,
        pub ty:    u16,
        pub pad:   u32,
        pub _data: [u64; 0],
    }

    /// A Tcont of entries @sizes long, in u64s, typed 1, 2, ...: and @extra
    /// u64s past it, all ones - what's next, not its.
    fn buf(sizes: &[u16], extra: usize) -> Vec<u64> {
        let total: usize = sizes.iter().map(|&s| s as usize).sum();
        let mut buf = vec![0u64; 1 + total + extra];
        let mut h = Head::<Tcont>::default();
        h.set_u64s(total);
        h.tag = 7;
        buf[0] = u64::from_le_bytes(plain_bytes(&h).try_into().unwrap());
        let mut at = 1;
        for (i, &s) in sizes.iter().enumerate() {
            let mut e = Head::<Tent>::default();
            e.set_u64s(s as usize);
            e.ty = i as u16 + 1;
            buf[at] = u64::from_le_bytes(plain_bytes(&e).try_into().unwrap());
            at += s as usize;
        }
        buf[1 + total..].fill(u64::MAX);
        buf
    }

    fn bytes(buf: &[u64]) -> &[u8] {
        plain_bytes(buf)
    }

    /// A reference has the value's length - every byte of it, none past -
    /// and its walk the entries', in its state.
    #[test]
    fn unsized_reference_is_the_value() {
        let buf = buf(&[1, 3, 2], 2);

        let c = Tcont::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        assert_eq!((c.u64s(), c.tag, c.start.as_bytes().len(), size_of_val(c)), (6, 7, 48, 56));
        let mut walk = c.start.iter();
        let e: Vec<(u16, usize)> = walk.by_ref().map(|e| (e.ty, e.as_bytes().len())).collect();
        assert!(walk.error().is_none());
        assert_eq!(e, [(1, 8), (2, 24), (3, 16)]);

        // validated, through a thin pointer - its address alone
        // SAFETY: valid, as built
        let c = unsafe { c.assume_validated() };
        let c = ThinRef::from(c).get();
        assert_eq!(c.as_bytes().len(), 56);
        assert_eq!(c.start.iter().map(|e| e.ty).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(c.as_bytes().as_ptr(), buf.as_ptr().cast::<u8>());
        let e = c.start.iter().nth(1).unwrap();
        assert_eq!((e.u64s(), e._data.len()), (3, 2));
    }

    /// An Unvalidated container's count past its bytes, or an entry's past
    /// the container's, is an error.
    #[test]
    fn unsized_overrun() {
        let buf = buf(&[1, 3], 0);
        assert!(matches!(Tcont::<Unvalidated>::from_bytes(&bytes(&buf)[..24]),
                         Err(VStructError::Overrun { want: 40, have: 24, .. })));

        // the second entry says 5, in 3
        let mut buf = buf;
        buf[2] = 5 | (2 << 16);
        let c = Tcont::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        let mut walk = c.start.iter();
        assert_eq!(walk.by_ref().count(), 1);
        assert!(matches!(walk.error(), Some(VStructError::Overrun { want: 40, have: 24, .. })));
    }

    /// Walked mutably, each entry is its own bytes - and an error ends it.
    #[test]
    fn unsized_entries_mut() {
        let mut buf = buf(&[2, 1], 1);
        let mut b = bytes(&buf).to_vec();
        let c = Tcont::<Unvalidated>::from_bytes_mut(&mut b).unwrap();
        for e in c.start.iter_mut() {
            e._data.fill(0x5a);
        }
        buf[2] = 0x5a;
        assert_eq!(b, bytes(&buf));
    }
}
