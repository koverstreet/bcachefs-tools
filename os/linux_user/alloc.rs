// SPDX-License-Identifier: GPL-2.0

//! Allocation, for userspace, for util/alloc.rs: Kmalloc, Vmalloc and KVmalloc
//! over std's allocator, which takes no flags and no memalloc scope, and
//! frees by the layout it was asked for: what's freed a grace period on says
//! it, in its head or in rcu_free_ptr()'s wrapper.

#[path = "../alloc.rs"]
mod common;
pub use common::*;

pub use std::sync::Arc;

use crate::c;
use crate::util::alloc::{kv_layout, Alloc, AllocError, AllocGfp, Allocator, KVmalloc, Kmalloc, Vmalloc};
use crate::util::rcu::{FreeAnytime, HasRcuHead};
use super::rcu::{PackedLayout, RcuHead};
use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr::NonNull;

/// In userspace, a Box is a KBox.
pub type KBox<T> = std::boxed::Box<T>;
/// And a KVBox.
pub type KVBox<T> = std::boxed::Box<T>;

/// What a box or array is allocated by, unless it says otherwise: std's allocator.
pub use crate::util::alloc::KVmalloc as Global;

impl Kmalloc {
    /// The kernel's, PAGE_SIZE << MAX_PAGE_ORDER: what's too big for a
    /// kmalloc() there is here.
    pub const MAX_SIZE: usize = super::kernel::PAGE_SIZE << 10;
}

macro_rules! allocs {
    ($($a:ident),*) => {$(
        unsafe impl Allocator for $a {
            fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                self.allocate_gfp(layout, Flags::empty())
            }

            fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                self.allocate_zeroed_gfp(layout, Flags::empty())
            }

            unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
                if layout.size() != 0 {
                    unsafe { std::alloc::dealloc(p.as_ptr(), layout) };
                }
            }

            unsafe fn grow(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { self.grow_gfp(p, old, new, Flags::empty()) }
            }
        }

        // userspace has no tags
        unsafe impl Alloc for $a {
            const KVFREE: bool = true;
            crate::util::alloc::charges_itself!();
        }

        unsafe impl AllocGfp for $a {
            fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
                if layout.size() == 0 {
                    return Ok(dangling(layout));
                }
                let p = if gfp.contains(flags::ZERO) {
                    unsafe { std::alloc::alloc_zeroed(layout) }
                } else {
                    unsafe { std::alloc::alloc(layout) }
                };
                Ok(NonNull::slice_from_raw_parts(allocated(p, layout, gfp)?, layout.size()))
            }

            unsafe fn grow_gfp(&self, p: NonNull<u8>, old: Layout, new: Layout, gfp: Flags)
                -> Result<NonNull<[u8]>, AllocError>
            {
                // realloc() keeps the old alignment, and wants a block to keep
                if old.size() == 0 || old.align() != new.align() {
                    let q = self.allocate_gfp(new, gfp)?;
                    unsafe {
                        q.cast::<u8>().copy_from_nonoverlapping(p, old.size());
                        self.deallocate(p, old);
                    }
                    return Ok(q);
                }
                let q = allocated(unsafe { std::alloc::realloc(p.as_ptr(), old, new.size()) }, new, gfp)?;
                if gfp.contains(flags::ZERO) {
                    unsafe { q.add(old.size()).write_bytes(0, new.size() - old.size()) };
                }
                Ok(NonNull::slice_from_raw_parts(q, new.size()))
            }

            crate::util::alloc::charges_itself_gfp!();
        }
    )*};
}

allocs!(Kmalloc, KVmalloc, Vmalloc);

/// A zero-sized allocation: none, aligned.
fn dangling(layout: Layout) -> NonNull<[u8]> {
    let p = NonNull::new(core::ptr::without_provenance_mut(layout.align())).expect("an alignment is nonzero");
    NonNull::slice_from_raw_parts(p, 0)
}

/// What an allocation of @layout gave: null is an AllocError - or for NOFAIL,
/// std's allocation failure, which aborts.
fn allocated(p: *mut u8, layout: Layout, gfp: Flags) -> Result<NonNull<u8>, AllocError> {
    match NonNull::new(p) {
        Some(p) => Ok(p),
        None if gfp.contains(flags::NOFAIL) => std::alloc::handle_alloc_error(layout),
        None => Err(AllocError),
    }
}

/// @gfp: there's no memalloc scope to apply.
pub fn current_gfp_context(gfp: Flags) -> Flags {
    gfp
}

/// A plain allocation's gfp_t, for C that takes one: none - the shim's C,
/// percpu_ref_init(), takes one and ignores it.
pub fn current_gfp() -> c::gfp_t {
    0
}

/// The last ref's put frees it at once: what RCU readers may reach, which
/// isn't FreeAnytime, can't be in one.
pub fn arc_new<T: Send + Sync + FreeAnytime>(v: T) -> Result<Arc<T>, AllocError> {
    Ok(Arc::new(v))
}

/// @b's value, out of its box: *b, for a std Box.
pub fn kbox_into_inner<T>(b: KBox<T>) -> T {
    *b
}

/// kmalloc(), as the shim's slab.h had it: kv_layout()'s - aligned to the
/// largest power of two in @size, up to a page - from std's allocator; tried
/// ten times, the shrinkers run between; zeroed with ZERO. Null if it can't -
/// or for NOFAIL, an abort. kfree_sized() takes it back.
fn kmalloc_noprof(size: usize, gfp: Flags) -> *mut c_void {
    let Ok(layout) = kv_layout(size) else { return core::ptr::null_mut() };
    if size == 0 {
        return dangling(layout).as_ptr().cast();
    }

    for _ in 0..10 {
        let p = if gfp.contains(flags::ZERO) {
            unsafe { std::alloc::alloc_zeroed(layout) }
        } else {
            unsafe { std::alloc::alloc(layout) }
        };
        if !p.is_null() {
            return p.cast();
        }

        super::shrinker::run_shrinkers(gfp, true);
    }
    if gfp.contains(flags::NOFAIL) {
        std::alloc::handle_alloc_error(layout);
    }
    core::ptr::null_mut()
}

/// # Safety
/// @p is kmalloc_noprof()'s, of @size bytes, and nothing uses it after.
unsafe fn kfree_sized(p: *mut c_void, size: usize) {
    if size != 0 {
        unsafe { std::alloc::dealloc(p.cast(), kv_layout(size).expect("its allocation's")) };
    }
}

/// @size bytes kvzalloc()'d, NOFAIL: kfree_rcu_mightsleep() takes it back.
pub fn kvzalloc_nofail<T: ?Sized>(size: usize) -> NonNull<u8> {
    NonNull::new(kmalloc_noprof(size, flags::ZERO | flags::NOFAIL).cast()).expect("a NOFAIL allocation failed")
}

/// A zeroed KBox that can't fail to allocate: std's allocator aborts rather
/// than fail.
pub fn kbox_zeroed_nofail<T: ::pin_init::Zeroable + FreeAnytime>() -> KBox<T> {
    // kmalloc()'s alignment, at least
    const { assert!(size_of::<T>() != 0 && align_of::<T>() <= 8) };

    let layout = Layout::new::<T>();
    // SAFETY: not zero sized
    let p = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<T>();
    if p.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    // SAFETY: the global allocator's, of a T's layout; zeroed is a valid T
    unsafe { KBox::from_raw(p) }
}

/// @layout's worth of memory, zeroed, as a KBox allocates: for a KBox of an
/// unsized type it can't make itself - a struct ending in a slice - by
/// KBox::from_raw(). Or kfree(), if it's never made.
pub fn kzalloc<T: ?Sized>(layout: Layout) -> Result<NonNull<u8>, AllocError> {
    // SAFETY: not zero sized, by the caller's use
    NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).ok_or(AllocError)
}

/// # Safety
/// @p is kzalloc()'s, of @layout, and nothing uses it after.
pub unsafe fn kfree(p: NonNull<u8>, layout: Layout) {
    // SAFETY: the caller's
    unsafe { std::alloc::dealloc(p.as_ptr(), layout) };
}

/// kvzalloc(), with @gfp, which takes nothing here. kvfree_sized() takes it
/// back.
pub fn kvzalloc_gfp<T: ?Sized>(size: usize, _gfp: Flags) -> Result<NonNull<u8>, AllocError> {
    NonNull::new(unsafe { std::alloc::alloc_zeroed(kv_layout(size)?) }).ok_or(AllocError)
}

/// @p, @old bytes of kvmalloc()'d memory - or none, null - as @new bytes,
/// what was there kept and the rest zeroed: kvrealloc(), __GFP_ZERO.
/// Aligned as kmalloc() aligns @new. kvfree_sized() takes it back.
pub fn kvrealloc_zeroed<T: ?Sized>(p: *mut u8, old: usize, new: usize) -> Result<NonNull<u8>, AllocError> {
    // A new allocation and a copy: realloc() keeps the old one's alignment
    // SAFETY: @p is std::alloc's, of @old bytes, or null
    unsafe {
        let q = NonNull::new(std::alloc::alloc_zeroed(kv_layout(new)?)).ok_or(AllocError)?;
        if let Some(p) = NonNull::new(p) {
            q.as_ptr().copy_from_nonoverlapping(p.as_ptr(), old.min(new));
            std::alloc::dealloc(p.as_ptr(), kv_layout(old)?);
        }
        Ok(q)
    }
}

/// @p, @old bytes of kvmalloc()'d memory - or none, null - as @new bytes,
/// what was there kept: kvrealloc(), with @gfp. Aligned as kmalloc() aligns
/// @new; kvfree_sized() takes it back.
pub fn kvrealloc<T: ?Sized>(p: *mut u8, old: usize, new: usize, gfp: Flags) -> Result<NonNull<u8>, AllocError> {
    // A new allocation and a copy: realloc() keeps the old one's alignment
    // SAFETY: @p is std::alloc's, of @old bytes, or null
    unsafe {
        let layout = kv_layout(new)?;
        let q = allocated(std::alloc::alloc(layout), layout, gfp)?;
        if let Some(p) = NonNull::new(p) {
            q.as_ptr().copy_from_nonoverlapping(p.as_ptr(), old.min(new));
            std::alloc::dealloc(p.as_ptr(), kv_layout(old)?);
        }
        Ok(q)
    }
}

/// # Safety
/// @p is kvrealloc_zeroed()'s or kvrealloc()'s, of @size bytes, and nothing
/// uses it after.
pub unsafe fn kvfree_sized(p: NonNull<u8>, size: usize) {
    let layout = kv_layout(size).expect("its allocation's");
    // SAFETY: the caller's
    unsafe { std::alloc::dealloc(p.as_ptr(), layout) };
}

/// C's kvfree_rcu(): the allocation at @p, of @layout, freed a grace period
/// on, by T's head, T::HEAD bytes in.
///
/// # Safety
/// @p is a KVFREE allocator's, of @layout, with T's head; only RCU readers
/// use it after.
pub unsafe fn kvfree_rcu<T: ?Sized + HasRcuHead>(p: NonNull<u8>, layout: Layout) {
    let head = p.as_ptr().wrapping_add(T::HEAD).cast::<RcuHead>();
    unsafe {
        (&raw mut (*head).layout).write(PackedLayout::new(layout));
        super::rcu::GraceDomain::RCU.call_raw(head.cast(), kvfree_rcu_cb::<T>);
    }
}

unsafe extern "C" fn kvfree_rcu_cb<T: ?Sized + HasRcuHead>(head: *mut c::rcu_head) {
    unsafe {
        let layout = (*head.cast::<RcuHead>()).layout.get();
        std::alloc::dealloc(head.cast::<u8>().wrapping_sub(T::HEAD), layout)
    }
}

/// C's kfree_rcu_mightsleep(): @p, kvzalloc_nofail()'s of @size bytes, freed
/// a grace period on.
///
/// # Safety
/// Only RCU readers use @p after.
pub unsafe fn kfree_rcu_mightsleep(p: *mut c_void, size: usize) {
    if size != 0 {
        unsafe { rcu_free_ptr(p, kv_layout(size).expect("its allocation's")) }
    }
}

/*
 * The object has no rcu_head of its own to use: carry the pointer, and the
 * layout std's allocator frees it by, in a wrapper.
 *
 * If the wrapper can't be allocated, block for a grace period rather than free
 * under readers - slow, but the alternative is the bug this replaced.
 */
#[repr(C)]
struct RcuFreeWrapper {
    rcu:    c::rcu_head,
    p:      *mut c_void,
    layout: Layout,
}

unsafe extern "C" fn rcu_free_wrapper_cb(head: *mut c::rcu_head) {
    let w = head.cast::<RcuFreeWrapper>();
    unsafe {
        std::alloc::dealloc((*w).p.cast(), (*w).layout);
        std::alloc::dealloc(w.cast(), Layout::new::<RcuFreeWrapper>());
    }
}

/// @p, std's allocator's of @layout, freed a grace period on.
///
/// # Safety
/// Only RCU readers use @p after.
pub(super) unsafe fn rcu_free_ptr(p: *mut c_void, layout: Layout) {
    if p.is_null() {
        return;
    }

    let w = unsafe { std::alloc::alloc(Layout::new::<RcuFreeWrapper>()) }.cast::<RcuFreeWrapper>();
    if !w.is_null() {
        unsafe {
            (&raw mut (*w).p).write(p);
            (&raw mut (*w).layout).write(layout);
            super::rcu::GraceDomain::RCU.call_raw(&raw mut (*w).rcu, rcu_free_wrapper_cb);
        }
    } else {
        super::rcu::synchronize();
        unsafe { std::alloc::dealloc(p.cast(), layout) };
    }
}

/// @size bytes, with @gfp, for a bio's data: kmalloc()'s, here.
pub fn bio_pages_alloc(size: usize, gfp: Flags) -> *mut c_void {
    kmalloc_noprof(size, gfp)
}

/// # Safety
/// @p is bio_pages_alloc()'s, of @size bytes, and nothing uses it after.
pub unsafe fn bio_pages_free(p: *mut c_void, size: usize) {
    unsafe { kfree_sized(p, size) }
}
