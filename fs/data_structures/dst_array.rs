// SPDX-License-Identifier: GPL-2.0

//! DstArray<H, T, L>: a header, a count and the array after it in one
//! allocation, reached by a thin pointer to the header - the count says how
//! long the array is, as C's flexible array members are sized by a field
//! before them. For DstVec, and for util/rcu.rs's RcuArray.
//!
//! Allocated as RcuArray's always were, by kvzalloc() - so kvfree_rcu() can
//! free one - or by an allocator of its owner's; at least 8-aligned either
//! way: a thin pointer's low bits are its holder's to tag. Zeroed, so its
//! elements are FromZeros.
//!
//! Freed as it says (RcuFreeing): at once, or - what an RCU reader may still
//! be in, elements that aren't FreeAnytime - a grace period on. With no
//! rcu_head of its own, that's one before the header, where no reader looks:
//! six's wait list and multimap's vals free what they've grown out of under a
//! spinlock, where a kvfree_rcu() with no head to queue may sleep.

use core::alloc::Layout;
use core::ptr::{self, NonNull};
use crate::data_structures::array_vec::LenUint;
use crate::util::alloc::{flags, Alloc, AllocError, AllocGfp, AllocTag, Flags, Global};
use crate::util::rcu::HasRcuHead;
use crate::util::thin::ThinBox;
use crate::util::vstructs::{align_max, DstHead, FlexArray, SelfSized, VStructError};
use pin_init::{pin_init_from_closure, PinInit};
use zerocopy::FromZeros;

/// The count is its own, after the header: written only as it's made, so
/// nothing holding one can change how long it says the array is. 8-aligned,
/// as kvzalloc() aligns, so its size is what it's allocated as.
#[repr(C, align(8))]
pub struct DstArray<H, T, L: LenUint = usize> {
    head: H,
    nr: L,
    pub elems: [T],
}

impl<H, T, L: LenUint> DstArray<H, T, L> {
    /// The count's offset.
    const NR: usize = size_of::<H>().next_multiple_of(align_of::<L>());

    /// The array's offset.
    pub const TAIL: usize = (Self::NR + size_of::<L>()).next_multiple_of(align_of::<T>());

    pub fn head(&self) -> &H {
        &self.head
    }

    /// Its header, to edit: its count is its own, past it.
    pub fn head_mut(&mut self) -> &mut H {
        &mut self.head
    }

    pub fn parts_mut(&mut self) -> (&mut H, &mut [T]) {
        (&mut self.head, &mut self.elems)
    }
}

// SAFETY: its count says how long the array is, and is written only as it's
// made
unsafe impl<H, T, L: LenUint> SelfSized for DstArray<H, T, L> {
    const ALIGN: usize = align_max(8, align_max(align_max(align_of::<H>(), align_of::<L>()), align_of::<T>()));
    const MIN_BYTES: usize = Self::TAIL.next_multiple_of(Self::ALIGN);

    unsafe fn from_thin(p: *const ()) -> *const Self {
        let nr = unsafe { *p.byte_add(Self::NR).cast::<L>() }.to_usize();
        // a slice pointer's length is the DST's tail's
        ptr::slice_from_raw_parts(p.cast::<T>(), nr) as *const Self
    }

    fn len_in(b: &[u8]) -> Result<usize, VStructError> {
        let ty = core::any::type_name::<Self>();
        if b.as_ptr() as usize % Self::ALIGN != 0 {
            return Err(VStructError::Misaligned { ty, align: Self::ALIGN });
        }
        let nr = b.get(Self::NR..).and_then(L::read)
            .ok_or(VStructError::Overrun { ty, want: Self::MIN_BYTES, have: b.len() })?;
        let len = nr.to_usize().checked_mul(size_of::<T>()).and_then(|n| n.checked_add(Self::TAIL))
            .and_then(|n| n.checked_next_multiple_of(Self::ALIGN)).unwrap_or(usize::MAX);
        if len > b.len() {
            return Err(VStructError::Overrun { ty, want: len, have: b.len() });
        }
        Ok(len)
    }
}

impl<H, T, L: LenUint> DstHead for DstArray<H, T, L> {
    type Head = H;
}

impl<H, T, L: LenUint> FlexArray for DstArray<H, T, L> {
    type Elem = T;

    fn nr(&self) -> usize {
        self.nr.to_usize()
    }
}

// its head is first
impl<H: HasRcuHead, T, L: LenUint> HasRcuHead for DstArray<H, T, L> {
    const HEAD: usize = H::HEAD;
    const WORK: bool = H::WORK;
}

impl<H, T, L: LenUint> DstArray<H, T, L> {
    /// What one of @nr elements from @A is allocated as - its header, count
    /// and the array, with A before them, after an rcu_head if it needs one it
    /// hasn't - and the header's offset. An error past what its count holds.
    pub fn layout<A: Alloc + Copy>(nr: usize) -> Result<(Layout, usize), AllocError> {
        const { assert!(size_of::<T>() != 0, "a DstArray of a zero sized type") };
        const { assert!(Self::ALIGN <= 8, "kvzalloc() aligns to 8") };

        if nr > L::MAX {
            return Err(AllocError);
        }
        ThinBox::<Self, A>::layout(nr)
    }

    /// @head, and a count of @nr, at @offset in @given - @a's, at layout() -
    /// owned, @a before it.
    fn place<A: Alloc + Copy>(head: H, nr: usize, given: NonNull<[u8]>, offset: usize, a: A) -> ThinBox<Self, A> {
        let p = unsafe { given.cast::<u8>().add(offset) };
        unsafe {
            p.cast::<H>().write(head);
            p.add(Self::NR).cast::<L>().write(L::from_usize(nr));
            ThinBox::place(p, a)
        }
    }

    /// @head, its elements their default, as many as the slot it's made in is
    /// long - which its count is: for ThinBox::pin_init(), or what it ends.
    /// Panics if that's more than its count holds.
    pub fn new<E>(head: impl PinInit<H, E>) -> impl PinInit<Self, E>
    where
        T: Default,
    {
        unsafe {
            pin_init_from_closure(move |slot: *mut Self| {
                let nr = ptr::metadata(slot);
                assert!(nr <= L::MAX, "a DstArray of {nr}, past what its count holds");
                (&raw mut (*slot).nr).write(L::from_usize(nr));
                let elems = (&raw mut (*slot).elems).cast::<T>();
                (0..nr).for_each(|i| elems.add(i).write(T::default()));
                head.__init(&raw mut (*slot).head)
            })
        }
    }

    /// One of @nr elements, all zero, with @head: freed as its markers say.
    pub fn alloc(nr: usize, head: H) -> Result<ThinBox<Self>, AllocError>
    where
        T: FromZeros,
    {
        Self::alloc_gfp(nr, head, Flags::empty())
    }

    /// alloc(), for what mustn't fail to allocate: a size past isize::MAX
    /// bytes, or past what its count holds, is a bug.
    pub fn alloc_nofail(nr: usize, head: H) -> ThinBox<Self>
    where
        T: FromZeros,
    {
        Self::alloc_gfp(nr, head, flags::NOFAIL).expect("a DstArray past isize::MAX bytes, or its count")
    }

    fn alloc_gfp(nr: usize, head: H, gfp: Flags) -> Result<ThinBox<Self>, AllocError>
    where
        T: FromZeros,
    {
        let (layout, offset) = Self::layout::<Global>(nr)?;
        let given = Global.allocate_gfp_tagged(layout, gfp | flags::ZERO, AllocTag::of::<Self>())?;
        Ok(Self::place(head, nr, given, offset, Global))
    }

    /// alloc(), of room for @nr from @a, before it - its count the room @a
    /// gave, which may be more, and is what it's freed as: a mempool tells its
    /// elements by their size.
    pub fn alloc_in<A: Alloc + Copy>(nr: usize, head: H, a: &A) -> Result<ThinBox<Self, A>, AllocError>
    where
        T: FromZeros,
    {
        let (layout, offset) = Self::layout::<A>(nr)?;
        let given = a.allocate_zeroed_tagged(layout, AllocTag::of::<Self>())?;
        let room = (given.len() - offset - Self::TAIL) / size_of::<T>();
        Ok(Self::place(head, room.min(L::MAX), given, offset, *a))
    }

    /// One of room for @nr from @a, as alloc_in(), @old's first @keep elements
    /// moved into it, the rest zero. @old stays its owner's, to free now or
    /// after a grace period.
    ///
    /// # Safety
    /// @keep is within both. @old's first @keep are moved, not copied: they're
    /// not to be dropped in @old.
    pub unsafe fn realloc_in<A: Alloc + Copy>(old: &Self, keep: usize, nr: usize, head: H, a: &A)
        -> Result<ThinBox<Self, A>, AllocError>
    where
        T: FromZeros,
    {
        let mut new = Self::alloc_in(nr, head, a)?;
        unsafe { ptr::copy_nonoverlapping(old.elems.as_ptr(), new.elems.as_mut_ptr(), keep) };
        Ok(new)
    }
}
