// SPDX-License-Identifier: GPL-2.0

//! Fallible allocation for code shared by both builds: allocators of ours,
//! with os::alloc's Flags - the kernel's C allocators in-kernel, with the
//! task's memalloc scope applied; std's in userspace. An allocation failure is
//! an AllocError to handle, never an abort - unless it's NOFAIL.

pub use crate::os::alloc::*;
pub use crate::os::alloc_tag::AllocTag;
pub use core::alloc::{AllocError, Allocator};

use core::alloc::Layout;
use core::marker::Unsize;
use core::mem::MaybeUninit;
use core::ops::CoerceUnsized;
use core::ptr::NonNull;
use crate::data_structures::array_vec::LenUint;
use crate::data_structures::dst_room::{Cursor, DstInit, DstRoom, NoRoom, Storage};
use crate::os::kernel::PAGE_SIZE;
use crate::util::maybe_rcu_alloc::{alloc_at, assert_head_in_place, ByAddr, RcuFreeing};
use crate::util::rcu::{FreeAnytime, HasRcuHead};
use crate::util::vstructs::{SelfSized, Unit, Unsized};
use pin_init::{init_from_closure, pin_init_from_closure, Init, PinInit, Zeroable};

// ── Allocators ───────────────────────────────────────────────────────────
//
// core's Allocator: in-kernel, the kernel's C allocators with the flags the
// task's memalloc scope says - so Vec, KBox and everything built on them
// honour NORECLAIM and NOWARN, which the page allocator doesn't know, and
// what's vmalloc()'d is freed atomically under NORECLAIM, a spinlock's or an
// RCU read section's, where vfree() can't sleep. In userspace, std's
// allocator. Each port's impls are its own (os::alloc).

#[derive(Clone, Copy, Zeroable)]
pub struct Kmalloc;
#[derive(Clone, Copy, Zeroable)]
pub struct KVmalloc;
/// vmalloc(): pages one at a time, mapped - no high-order allocation, to wait on compaction.
#[derive(Clone, Copy, Zeroable)]
pub struct Vmalloc;

/// An Allocator of ours, which says whether kvfree() frees what it gives.
///
/// # Safety
/// If KVFREE, kvfree() - in-kernel - frees what it gives: as kvfree_rcu()
/// does, from a work item or an RCU callback. A zero-sized one has no state:
/// stateless() makes it from nothing. If its Frees are AtOnce, what's freed
/// to it waits out RCU readers before it's anything but the type it was.
pub unsafe trait Alloc: Allocator {
    /// Its memory is kvfree()'s to free: so kvfree_rcu()'s, a grace period on.
    const KVFREE: bool = false;

    /// How a T it gave is freed: as T says, or at once.
    type Frees: Frees = AsTypeSays;

    /// What an allocation it couldn't make is, to what grows in it: NoRoom -
    /// or a transaction's restart, which grows its memory.
    type Exhausted: From<NoRoom> + core::fmt::Debug = NoRoom;

    /// Allocating @need bytes failed: what that is.
    fn exhausted(&self, need: usize) -> Self::Exhausted {
        NoRoom { need, have: 0 }.into()
    }

    /// deallocate() of each of @ps, all @layout: in one call where the
    /// allocator has one - kfree_bulk().
    ///
    /// # Safety
    /// As deallocate()'s, for each.
    unsafe fn deallocate_bulk(&self, ps: &mut [NonNull<u8>], layout: Layout) {
        for p in ps {
            unsafe { self.deallocate(*p, layout) }
        }
    }

    /// allocate() - @p none - or grow() of @p, from @old to @new - zeroed, if
    /// @zeroed - charged to @tag: what's allocated, a Box<T>'s T. An allocator
    /// over another passes @tag on to it. Required, so none can drop it unseen:
    /// one that charges something of its own says so, with charges_itself!().
    ///
    /// # Safety
    /// @p, if any, is this allocator's, of @old.
    unsafe fn realloc_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, zeroed: bool,
                             tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>;

    fn allocate_tagged(&self, layout: Layout, tag: AllocTag) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.realloc_tagged(None, layout, layout, false, tag) }
    }

    fn allocate_zeroed_tagged(&self, layout: Layout, tag: AllocTag) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.realloc_tagged(None, layout, layout, true, tag) }
    }

    /// # Safety
    /// As Allocator::grow()'s.
    unsafe fn grow_tagged(&self, p: NonNull<u8>, old: Layout, new: Layout, tag: AllocTag)
        -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { self.realloc_tagged(Some(p), old, new, false, tag) }
    }
}

/// Alloc's realloc_tagged(), for an allocator that charges what it allocates
/// itself - to what it holds, or to its own line in C - whatever it's asked to
/// charge: its plain methods.
macro_rules! charges_itself {
    () => {
        unsafe fn realloc_tagged(&self, p: Option<::core::ptr::NonNull<u8>>, old: ::core::alloc::Layout,
                                 new: ::core::alloc::Layout, zeroed: bool, _: $crate::util::alloc::AllocTag)
            -> Result<::core::ptr::NonNull<[u8]>, ::core::alloc::AllocError>
        {
            use ::core::alloc::Allocator as A;
            match (p, zeroed) {
                (None, false)    => A::allocate(self, new),
                (None, true)     => A::allocate_zeroed(self, new),
                (Some(p), false) => unsafe { A::grow(self, p, old, new) },
                (Some(p), true)  => unsafe { A::grow_zeroed(self, p, old, new) },
            }
        }
    };
}
pub(crate) use charges_itself;

/// AllocGfp's realloc_gfp_tagged(), as charges_itself!()'s.
macro_rules! charges_itself_gfp {
    () => {
        unsafe fn realloc_gfp_tagged(&self, p: Option<::core::ptr::NonNull<u8>>, old: ::core::alloc::Layout,
                                     new: ::core::alloc::Layout, gfp: $crate::util::alloc::Flags,
                                     _: $crate::util::alloc::AllocTag)
            -> Result<::core::ptr::NonNull<[u8]>, ::core::alloc::AllocError>
        {
            use $crate::util::alloc::AllocGfp as A;
            match p {
                None    => A::allocate_gfp(self, new, gfp),
                Some(p) => unsafe { A::grow_gfp(self, p, old, new, gfp) },
            }
        }
    };
}
pub(crate) use charges_itself_gfp;

/// How a T a box holds - in a WithAlloc<T, A>, @a's memory, nothing else
/// before it - is dropped and freed.
pub trait Frees {
    const AT_ONCE: bool;

    /// # Safety
    /// @p is a WithAlloc<T, A>'s T, in @a's memory, and nothing but RCU
    /// readers uses it after.
    unsafe fn free<T, A: Alloc>(p: NonNull<T>, a: &A);
}

/// As T says: given back at once, or by its own head a grace period on.
pub enum AsTypeSays {}

impl Frees for AsTypeSays {
    const AT_ONCE: bool = false;

    unsafe fn free<T, A: Alloc>(p: NonNull<T>, a: &A) {
        assert_head_in_place::<T>();
        unsafe { <T as RcuFreeing>::free::<_, ByAddr>(p, a) }
    }
}

/// At once: the allocator's frees wait out RCU readers already.
pub enum AtOnce {}

impl Frees for AtOnce {
    const AT_ONCE: bool = true;

    unsafe fn free<T, A: Alloc>(p: NonNull<T>, a: &A) {
        <T as RcuFreeing>::assert_drops_at_free();
        let (layout, off) = with_alloc_layout::<A>(Layout::new::<T>()).expect("a T's layout, with its allocator");
        unsafe {
            core::ptr::drop_in_place(p.as_ptr());
            a.deallocate(p.byte_sub(off).cast(), layout);
        }
    }
}

/// An allocator by reference: what keeps one keeps &A - a pool's.
unsafe impl<A: Alloc + ?Sized> Alloc for &A {
    const KVFREE: bool = A::KVFREE;
    type Frees = A::Frees;

    unsafe fn realloc_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, zeroed: bool,
                             tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { (**self).realloc_tagged(p, old, new, zeroed, tag) }
    }

    unsafe fn deallocate_bulk(&self, ps: &mut [NonNull<u8>], layout: Layout) {
        unsafe { (**self).deallocate_bulk(ps, layout) }
    }
}

/// Allocator's allocate() and grow(), with flags: for what knows its context
/// better than its scope does - ATOMIC, NOWAIT - or mustn't fail: NOFAIL.
///
/// # Safety
/// As Allocator's.
pub unsafe trait AllocGfp: Alloc {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError>;

    fn allocate_zeroed_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_gfp(layout, gfp | flags::ZERO)
    }

    /// # Safety
    /// As Allocator::grow()'s.
    unsafe fn grow_gfp(&self, p: NonNull<u8>, old: Layout, new: Layout, gfp: Flags)
        -> Result<NonNull<[u8]>, AllocError>;

    /// Alloc::realloc_tagged(), with @gfp: zeroed, if it has flags::ZERO.
    ///
    /// # Safety
    /// As realloc_tagged()'s.
    unsafe fn realloc_gfp_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, gfp: Flags,
                                 tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>;

    fn allocate_gfp_tagged(&self, layout: Layout, gfp: Flags, tag: AllocTag)
        -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { self.realloc_gfp_tagged(None, layout, layout, gfp, tag) }
    }

    /// This allocator, its allocations with @gfp: how what takes an
    /// allocator - a Box - allocates specially.
    fn with_flags(self, gfp: Flags) -> WithFlags<Self>
    where
        Self: Sized,
    {
        WithFlags(self, gfp)
    }
}

/// AllocGfp::with_flags()'s.
#[derive(Clone, Copy)]
pub struct WithFlags<A>(A, Flags);

unsafe impl<A: AllocGfp> Allocator for WithFlags<A> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.0.allocate_gfp(layout, self.1)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.0.allocate_zeroed_gfp(layout, self.1)
    }

    unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
        unsafe { self.0.deallocate(p, layout) }
    }

    unsafe fn grow(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.0.grow_gfp(p, old, new, self.1) }
    }
}

unsafe impl<A: AllocGfp> Alloc for WithFlags<A> {
    const KVFREE: bool = A::KVFREE;
    type Frees = A::Frees;

    unsafe fn realloc_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, zeroed: bool,
                             tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
    {
        let gfp = if zeroed { self.1 | flags::ZERO } else { self.1 };
        unsafe { self.0.realloc_gfp_tagged(p, old, new, gfp, tag) }
    }

    unsafe fn deallocate_bulk(&self, ps: &mut [NonNull<u8>], layout: Layout) {
        unsafe { self.0.deallocate_bulk(ps, layout) }
    }
}

/// Its flags, and what's asked
unsafe impl<A: AllocGfp> AllocGfp for WithFlags<A> {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        self.0.allocate_gfp(layout, gfp | self.1)
    }

    unsafe fn grow_gfp(&self, p: NonNull<u8>, old: Layout, new: Layout, gfp: Flags)
        -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { self.0.grow_gfp(p, old, new, gfp | self.1) }
    }

    unsafe fn realloc_gfp_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, gfp: Flags,
                                 tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { self.0.realloc_gfp_tagged(p, old, new, gfp | self.1, tag) }
    }
}

/// What this allocates, @A grows and frees: so what holds an A's allocation
/// may grow it from one of these - with flags of its own.
///
/// # Safety
/// A grows and frees what this allocates, and this grows what A did.
pub unsafe trait AllocFor<A: Alloc>: Alloc {}

// flags don't change whose it is
unsafe impl<A: AllocGfp> AllocFor<A> for WithFlags<A> {}

// no state
unsafe impl AllocFor<KVmalloc> for KVmalloc {}

/// A T and the allocator it returns to, in one allocation: so what holds only
/// a pointer to it - a box, a bio C hands back - frees it to where it came
/// from. A zero-sized A is nothing: laid out as T.
#[repr(C)]
pub struct WithAlloc<T, A> {
    pub(crate) alloc: A,
    pub(crate) t:     T,
}

impl<T, A> WithAlloc<T, A> {
    /// Where its T is in it: as with_alloc_layout() has it, which what's
    /// freed to an A goes by - repr(C) is that rule, and this says so.
    const T_OFF: usize = match with_alloc_layout::<A>(Layout::new::<T>()) {
        Ok((l, off)) => {
            assert!(l.size() == size_of::<Self>() && l.align() == align_of::<Self>()
                    && off == core::mem::offset_of!(Self, t),
                    "a WithAlloc not laid out as with_alloc_layout() says");
            off
        }
        Err(_) => panic!("a WithAlloc past isize::MAX bytes"),
    };

    /// Where its T is, in one at @p.
    pub fn t(p: *mut Self) -> *mut T {
        p.cast::<u8>().wrapping_add(Self::T_OFF).cast()
    }

    /// Where the one its T, at @t, is in is.
    pub fn of_t(t: *mut T) -> *mut Self {
        t.cast::<u8>().wrapping_sub(Self::T_OFF).cast()
    }
}

// its head is its T's
impl<T: HasRcuHead, A> HasRcuHead for WithAlloc<T, A> {
    const HEAD: usize = Self::T_OFF + T::HEAD;
    const WORK: bool = T::WORK;
}

/// What a T of @t - sized or not - freed to an A is allocated as, A before it -
/// a WithAlloc<T, A>'s layout - and where in that the T is: so what holds only
/// a pointer to the T frees it to where it came from. A zero-sized A is
/// nothing, and it's @t.
pub const fn with_alloc_layout<A>(t: Layout) -> Result<(Layout, usize), AllocError> {
    match Layout::new::<A>().extend(t) {
        Ok((l, off)) => Ok((l.pad_to_align(), off)),
        Err(_)       => Err(AllocError),
    }
}

/// An allocator by reference, with flags: a mempool's.
unsafe impl<A: AllocGfp + ?Sized> AllocGfp for &A {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        (**self).allocate_gfp(layout, gfp)
    }

    fn allocate_zeroed_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        (**self).allocate_zeroed_gfp(layout, gfp)
    }

    unsafe fn grow_gfp(&self, p: NonNull<u8>, old: Layout, new: Layout, gfp: Flags)
        -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { (**self).grow_gfp(p, old, new, gfp) }
    }

    unsafe fn realloc_gfp_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, gfp: Flags,
                                 tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
    {
        unsafe { (**self).realloc_gfp_tagged(p, old, new, gfp, tag) }
    }
}

/// The allocator of what keeps none - Vec, MaybeRcuAlloc: zero-sized, made
/// where it's used. Only those, for now.
pub fn stateless<A: Alloc>() -> A {
    const { assert!(size_of::<A>() == 0, "an allocator with state, where nothing keeps it") };
    unsafe { NonNull::<A>::dangling().read() }
}

/// std's Box<T, A>, as much of it as is used, in both builds: the kernel has
/// no alloc crate. Unlike std's, it frees by the size A gave, not T's - a
/// mempool tells its elements by their size.
pub struct Box<T: ?Sized, A: Alloc = Global> {
    ptr:   NonNull<T>,
    /// what A gave, which its free goes by
    given: usize,
    alloc: A,
}

unsafe impl<T: ?Sized + Send, A: Alloc + Send> Send for Box<T, A> {}
unsafe impl<T: ?Sized + Sync, A: Alloc + Sync> Sync for Box<T, A> {}

impl<T: ?Sized + Unsize<U>, U: ?Sized, A: Alloc> CoerceUnsized<Box<U, A>> for Box<T, A> {}

impl<T, A: Alloc> Box<T, A> {
    /// @init's T, in place: pin-init's try_init(), in @alloc.
    pub fn try_init_in<E: From<AllocError>>(init: impl Init<T, E>, alloc: A) -> Result<Self, E> {
        let mem = alloc.allocate_tagged(Layout::new::<T>(), AllocTag::of::<T>())?;
        if let Err(e) = unsafe { init_at(init, mem.cast::<T>().as_ptr()) } {
            unsafe { alloc.deallocate(mem.cast(), Layout::from_size_align_unchecked(mem.len(), align_of::<T>())) };
            return Err(e);
        }
        Ok(Box { ptr: mem.cast(), given: mem.len(), alloc })
    }

    /// try_init_in(), of an @init that can't fail: pin-init's init().
    pub fn init_in(init: impl Init<T>, alloc: A) -> Result<Self, AllocError> {
        let mem = alloc.allocate_tagged(Layout::new::<T>(), AllocTag::of::<T>())?;
        let Ok(()) = unsafe { init_at(init, mem.cast::<T>().as_ptr()) };
        Ok(Box { ptr: mem.cast(), given: mem.len(), alloc })
    }

    /// Its pointer, and its allocator, for from_raw_in() to make it again.
    pub fn into_raw_with_allocator(b: Self) -> (*mut T, A) {
        let b = core::mem::ManuallyDrop::new(b);
        (b.ptr.as_ptr(), unsafe { core::ptr::read(&b.alloc) })
    }

    /// # Safety
    /// @p is into_raw_with_allocator()'s, of an allocator that gave a T's
    /// size - or @alloc's own allocation of a T, of a T's layout - and nothing
    /// else owns it.
    pub unsafe fn from_raw_in(p: *mut T, alloc: A) -> Self {
        Box { ptr: unsafe { NonNull::new_unchecked(p) }, given: size_of::<T>(), alloc }
    }
}

impl<U, A: Alloc> Box<[U], A> {
    pub fn try_new_uninit_slice_in(len: usize, alloc: A) -> Result<Box<[MaybeUninit<U>], A>, AllocError> {
        let layout = Layout::array::<U>(len).map_err(|_| AllocError)?;
        let mem = alloc.allocate_tagged(layout, AllocTag::of::<[U]>())?;
        Ok(Box { ptr: NonNull::slice_from_raw_parts(mem.cast(), len), given: mem.len(), alloc })
    }

    pub fn try_new_zeroed_slice_in(len: usize, alloc: A) -> Result<Box<[MaybeUninit<U>], A>, AllocError> {
        let layout = Layout::array::<U>(len).map_err(|_| AllocError)?;
        let mem = alloc.allocate_zeroed_tagged(layout, AllocTag::of::<[U]>())?;
        Ok(Box { ptr: NonNull::slice_from_raw_parts(mem.cast(), len), given: mem.len(), alloc })
    }

    /// # Safety
    /// @p is @given bytes from @alloc, @len Us of them valid, and nothing else
    /// owns it.
    pub unsafe fn from_raw_slice_in(p: NonNull<U>, len: usize, given: usize, alloc: A) -> Self {
        Box { ptr: NonNull::slice_from_raw_parts(p, len), given, alloc }
    }
}

impl<T: ?Sized + Unsized, A: Alloc> Box<T, A> {
    /// A copy of @v - every byte of which is a field's - from @alloc:
    /// Box::clone_from_ref(), for a DST of ours.
    pub fn try_clone_from_ref_in(v: &T, alloc: A) -> Result<Self, AllocError> {
        let len = size_of_val(v);
        let mem = alloc.allocate_tagged(Layout::for_value(v), AllocTag::of::<T>())?;
        unsafe { core::ptr::copy_nonoverlapping(core::ptr::from_ref(v).cast::<u8>(), mem.cast::<u8>().as_ptr(), len) };
        let ptr = NonNull::new(T::from_raw_mut(mem.cast().as_ptr(), len)).expect("an allocation, not null");
        Ok(Box { ptr, given: mem.len(), alloc })
    }
}

impl<U: Zeroable, A: Alloc> Box<[U], A> {
    /// @len Us, zeroed - each a valid U.
    pub fn try_zeroed_slice_in(len: usize, alloc: A) -> Result<Self, AllocError> {
        // SAFETY: zeroed, a U is valid
        Ok(unsafe { Self::try_new_zeroed_slice_in(len, alloc)?.assume_init() })
    }
}

impl<U, A: Alloc> Box<[MaybeUninit<U>], A> {
    /// # Safety
    /// Every element is a valid U.
    pub unsafe fn assume_init(self) -> Box<[U], A> {
        let (ptr, given, alloc) = {
            let b = core::mem::ManuallyDrop::new(self);
            (b.ptr, b.given, unsafe { core::ptr::read(&b.alloc) })
        };
        Box { ptr: NonNull::slice_from_raw_parts(ptr.cast(), ptr.len()), given, alloc }
    }
}

impl<T: ?Sized, A: AllocGfp> Box<T, WithFlags<A>> {
    /// Its allocator without the flags, which freeing it doesn't use.
    pub fn into_unflagged(b: Self) -> Box<T, A> {
        let b = core::mem::ManuallyDrop::new(b);
        Box { ptr: b.ptr, given: b.given, alloc: unsafe { core::ptr::read(&b.alloc.0) } }
    }
}

impl<T: ?Sized, A: Alloc> Box<T, A> {
    /// Its allocation traded for @p, which it frees from then on: its own
    /// handed back.
    ///
    /// # Safety
    /// @p is an allocation its allocator frees, of the size it gave this one,
    /// and nothing else owns it.
    pub unsafe fn replace_raw(b: &mut Self, p: NonNull<T>) -> NonNull<T> {
        core::mem::replace(&mut b.ptr, p)
    }

    pub fn as_ptr(b: &Self) -> *const T {
        b.ptr.as_ptr()
    }

    pub fn as_mut_ptr(b: &mut Self) -> *mut T {
        b.ptr.as_ptr()
    }

    pub fn as_non_null(b: &mut Self) -> NonNull<T> {
        b.ptr
    }

    /// std's: never freed, nor dropped - for as long as @A's memory lasts.
    pub fn leak<'a>(b: Self) -> &'a mut T
    where
        A: 'a,
    {
        let b = core::mem::ManuallyDrop::new(b);
        unsafe { &mut *b.ptr.as_ptr() }
    }
}

impl<T: ?Sized, A: Alloc + 'static> Box<T, A> {
    pub fn into_pin(b: Self) -> core::pin::Pin<Self> {
        unsafe { core::pin::Pin::new_unchecked(b) }
    }
}

impl<T: ?Sized, A: Alloc> core::ops::Deref for Box<T, A> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: ?Sized, A: Alloc> core::ops::DerefMut for Box<T, A> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { self.ptr.as_mut() }
    }
}

impl<T: ?Sized, A: Alloc> Drop for Box<T, A> {
    fn drop(&mut self) {
        unsafe {
            let align = align_of_val(self.ptr.as_ref());
            core::ptr::drop_in_place(self.ptr.as_ptr());
            // given nothing - an empty Vec's - it has no allocation
            if self.given != 0 {
                self.alloc.deallocate(self.ptr.cast(), Layout::from_size_align_unchecked(self.given, align));
            }
        }
    }
}

/// A T's room of its own, from A: as long as what A gave, grown by A as the T
/// is - in place if A can, else moved.
impl<T: ?Sized + SelfSized + Unsized, A: Alloc> Box<DstRoom<T>, A> {
    fn layout(bytes: usize) -> Result<Layout, NoRoom> {
        Layout::from_size_align(bytes, <T as SelfSized>::ALIGN).map_err(|_| NoRoom { need: bytes, have: 0 })
    }

    /// The T @init makes, in a room of its own from @alloc, as long as it:
    /// what A makes of the allocation it didn't get, if it can't be.
    pub fn new_in(init: impl DstInit<T>, alloc: A) -> Result<Self, A::Exhausted> {
        Self::with_capacity_in(init, 0, alloc)
    }

    /// new_in(), its room at least @bytes long: the T's guess at what it'll
    /// grow to.
    pub fn with_capacity_in(init: impl DstInit<T>, bytes: usize, alloc: A) -> Result<Self, A::Exhausted> {
        let need = init.size()?;
        let mem = alloc.allocate_zeroed_tagged(Self::layout(need.max(bytes))?, AllocTag::of::<T>())
            .map_err(|AllocError| alloc.exhausted(need.max(bytes)))?;
        let p = mem.cast::<u8>().as_ptr();
        let room = unsafe {
            init.init(T::from_raw_mut(p, need));
            DstRoom::from_raw_mut(p, mem.len())
        };
        Ok(Box { ptr: NonNull::from(room), given: mem.len(), alloc })
    }
}

impl<T: ?Sized + SelfSized + Unsized, A: Alloc> Cursor<T> for Box<DstRoom<T>, A> {
    type Err = A::Exhausted;
    type Reborrow<'b> = &'b mut Self where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        self
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        self
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), A::Exhausted> {
        if bytes > self.capacity() {
            let (old, new) = (Self::layout(self.given)?, Self::layout(bytes)?);
            let mem = unsafe { self.alloc.realloc_tagged(Some(self.ptr.cast()), old, new, true, AllocTag::of::<T>()) }
                .map_err(|AllocError| self.alloc.exhausted(bytes))?;
            self.ptr = NonNull::from(unsafe { DstRoom::from_raw_mut(mem.cast::<u8>().as_ptr(), mem.len()) });
            self.given = mem.len();
        }
        Ok(())
    }

    fn reborrow(&mut self) -> &mut Self {
        self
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

/// std's: the Vec's allocation, as it is - the Box frees by its capacity.
impl<T, A: Alloc, L: LenUint> From<Vec<T, A, L>> for Box<[T], A> {
    fn from(v: Vec<T, A, L>) -> Self {
        let (p, len, cap, alloc) = v.into_raw_parts_with_alloc();
        let ptr = NonNull::slice_from_raw_parts(NonNull::new(p).expect("a vec's pointer, dangling if none"), len);
        Box { ptr, given: cap * size_of::<T>(), alloc }
    }
}

/// A T that IO is done to: aligned as userspace's O_DIRECT needs, whatever
/// T's alignment - and so allocated, and freed, by any allocator.
#[repr(C, align(4096))]
pub struct IoAligned<T: ?Sized>(pub T);

impl<U> IoAligned<[U]> {
    /// One of @len Us': what Layout::for_value() says of it.
    pub fn layout(len: usize) -> Result<Layout, AllocError> {
        Layout::array::<U>(len)
            .and_then(|l| l.align_to(align_of::<IoAligned<()>>()))
            .map(|l| l.pad_to_align())
            .map_err(|_| AllocError)
    }
}

impl<U: Zeroable, A: AllocGfp> Box<IoAligned<[U]>, A> {
    /// @len Us, zeroed - each a valid U - allocated with @gfp.
    pub fn try_zeroed_io_slice_in(len: usize, alloc: A, gfp: Flags) -> Result<Self, AllocError> {
        let mem = alloc.allocate_gfp_tagged(IoAligned::<[U]>::layout(len)?, gfp | flags::ZERO, AllocTag::of::<[U]>())?;
        let ptr = core::ptr::slice_from_raw_parts_mut(mem.cast::<U>().as_ptr(), len) as *mut IoAligned<[U]>;
        Ok(Box { ptr: NonNull::new(ptr).expect("an allocation, not null"), given: mem.len(), alloc })
    }
}

/// A Box aligned to @ALIGN, whatever T's alignment - and freed so: kvmalloc()'d.
pub struct AlignedBox<T: ?Sized, const ALIGN: usize> {
    ptr: NonNull<T>,
}

unsafe impl<T: ?Sized + Send, const ALIGN: usize> Send for AlignedBox<T, ALIGN> {}
unsafe impl<T: ?Sized + Sync, const ALIGN: usize> Sync for AlignedBox<T, ALIGN> {}

impl<U, const ALIGN: usize> AlignedBox<[MaybeUninit<U>], ALIGN> {
    pub fn try_new_uninit_slice_gfp(len: usize, gfp: Flags) -> Result<Self, AllocError> {
        let layout = Layout::array::<U>(len).and_then(|l| l.align_to(ALIGN)).map_err(|_| AllocError)?;
        let mem = KVmalloc.allocate_gfp_tagged(layout, gfp, AllocTag::of::<[U]>())?;
        Ok(AlignedBox { ptr: NonNull::slice_from_raw_parts(mem.cast(), len) })
    }

    /// # Safety
    /// Every element is a valid U.
    unsafe fn assume_init(self) -> AlignedBox<[U], ALIGN> {
        let ptr = core::mem::ManuallyDrop::new(self).ptr;
        AlignedBox { ptr: NonNull::slice_from_raw_parts(ptr.cast(), ptr.len()) }
    }
}

impl<U: Zeroable, const ALIGN: usize> AlignedBox<[U], ALIGN> {
    pub fn try_new_zeroed_slice_gfp(len: usize, gfp: Flags) -> Result<Self, AllocError> {
        let b = AlignedBox::<[MaybeUninit<U>], ALIGN>::try_new_uninit_slice_gfp(len, gfp | flags::ZERO)?;
        Ok(unsafe { b.assume_init() })
    }
}

impl<T: ?Sized, const ALIGN: usize> core::ops::Deref for AlignedBox<T, ALIGN> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: ?Sized, const ALIGN: usize> core::ops::DerefMut for AlignedBox<T, ALIGN> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { self.ptr.as_mut() }
    }
}

impl<T: ?Sized, const ALIGN: usize> Drop for AlignedBox<T, ALIGN> {
    fn drop(&mut self) {
        let layout = Layout::for_value(&**self).align_to(ALIGN).expect("its allocation's layout");
        unsafe {
            core::ptr::drop_in_place(self.ptr.as_ptr());
            // a zero-sized one is dangling: no allocation
            if layout.size() != 0 {
                KVmalloc.deallocate(self.ptr.cast(), layout);
            }
        }
    }
}

impl<E: Unit, const A: usize> Storage for AlignedBox<[E], A> {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

pub use crate::data_structures::vec::{PushError, Vec};

/// A KBox frees when it drops, without waiting out RCU readers: what they may
/// reach, which isn't FreeAnytime, can't be in one.
pub fn kbox_pin_init<T: FreeAnytime, E: From<AllocError>>(init: impl PinInit<T, E>)
    -> Result<core::pin::Pin<KBox<T>>, E>
{
    let p = alloc_at::<T, Kmalloc, E>(init, Flags::empty())?;
    Ok(unsafe { core::pin::Pin::new_unchecked(KBox::from_raw(p.as_ptr())) })
}

/// KBox::new_uninit(), charged to T: the kernel crate's charges its own line.
pub fn kbox_new_uninit<T: FreeAnytime>() -> Result<KBox<MaybeUninit<T>>, AllocError> {
    let p = Kmalloc.allocate_tagged(Layout::new::<T>(), AllocTag::of::<T>())?;
    Ok(unsafe { KBox::from_raw(p.cast::<MaybeUninit<T>>().as_ptr()) })
}

/// KBox::new(), charged to T.
pub fn kbox_new<T: FreeAnytime>(v: T) -> Result<KBox<T>, AllocError> {
    Ok(KBox::write(kbox_new_uninit()?, v))
}

/// kmalloc()'s alignment of @n bytes: to the largest power of two in it, up
/// to a page - what IO into it, O_DIRECT's in userspace, needs.
pub fn kv_layout(n: usize) -> Result<Layout, AllocError> {
    let align = if n == 0 { 1 } else { 1 << n.ilog2() };
    let align = align.clamp(size_of::<u64>(), PAGE_SIZE);
    Layout::from_size_align(n, align).map_err(|_| AllocError)
}

/// @size bytes kvmalloc()'d, zeroed, for a @T: for kvfree(), or kvfree_rcu(),
/// to take back.
pub fn kvzalloc<T: ?Sized>(size: usize) -> Result<core::ptr::NonNull<u8>, AllocError> {
    kvrealloc_zeroed::<T>(core::ptr::null_mut(), 0, size)
}

pub use bcachefs_data_structures::init_at;

/// @init, failing with what @f makes of its error: Result::map_err().
pub fn init_map_err<T: ?Sized, E, F>(init: impl PinInit<T, E>, f: impl FnOnce(E) -> F) -> impl PinInit<T, F> {
    unsafe { pin_init_from_closure(move |slot| init_at(init, slot).map_err(f)) }
}

/// An initializer that writes nothing, for a field its owner made already: a
/// write op's bio, a bioset's or its owner's.
///
/// # Safety
/// The field's initialized by the time its struct's initializer runs.
pub unsafe fn untouched<T>() -> impl Init<T> {
    unsafe { init_from_closure(|_| Ok(())) }
}

/// What @make returns, written where it's initialized: for what's too big to
/// make and move, a future.
pub fn init_with<T>(make: impl FnOnce() -> T) -> impl Init<T> {
    unsafe {
        init_from_closure(move |slot: *mut T| {
            slot.write(make());
            Ok(())
        })
    }
}
