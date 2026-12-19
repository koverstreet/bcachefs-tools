// SPDX-License-Identifier: GPL-2.0

//! The kernel's allocation, for util/alloc.rs: Kmalloc, Vmalloc and KVmalloc
//! are core's Allocator over C's krealloc(), vrealloc() and kvrealloc(), with
//! our Flags as the task's memalloc scope says - and the kernel's Rust
//! Allocator, for its Box and Arc, the same. What the kernel's Rust doesn't
//! have - kvfree_rcu() - is through shim.c.

#[path = "../alloc.rs"]
mod common;
pub use common::*;

pub use kernel::sync::Arc;

use crate::c;
use crate::os::alloc_tag::charged;
use crate::util::alloc::{kv_layout, Alloc, AllocError, AllocGfp, AllocTag, Allocator, KVmalloc, Kmalloc, Vmalloc};
use crate::util::rcu::{DropAnytime, DropAtomic, FreeAnytime, HasRcuHead, NothingToDetach};
use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr::NonNull;
use kernel::alloc::NumaNode;

pub type KBox<T> = kernel::alloc::Box<T, Kmalloc>;
pub type KVBox<T> = kernel::alloc::Box<T, KVmalloc>;

/// What a box or array is allocated by, unless it says otherwise: kvmalloc(),
/// which is kmalloc() where vmalloc() can't be - an atomic gfp - and grows past
/// kmalloc()'s limit where it can.
pub use crate::util::alloc::KVmalloc as Global;

/// What a plain allocation may do that NOWAIT, ATOMIC and NOIO take away.
const GFP_DIRECT: c::gfp_t = c::__GFP_DIRECT_RECLAIM | c::__GFP_IO | c::__GFP_FS;

impl Flags {
    /// The kernel's gfp_t of them: GFP_KERNEL, GFP_NOWAIT, GFP_ATOMIC or
    /// GFP_NOIO, and the modifiers.
    pub const fn raw(self) -> c::gfp_t {
        const GFP: [(Flags, c::gfp_t); 8] = [
            (flags::ZERO,        c::__GFP_ZERO),
            (flags::NOWARN,      c::__GFP_NOWARN),
            (flags::NORETRY,     c::__GFP_NORETRY),
            (flags::NO_RESERVES, c::__GFP_NOMEMALLOC),
            (flags::ACCOUNT,     c::__GFP_ACCOUNT),
            (flags::RECLAIMABLE, c::__GFP_RECLAIMABLE),
            (flags::SKIP_ZERO,   c::__GFP_SKIP_ZERO),
            (flags::NOFAIL,      c::__GFP_NOFAIL),
        ];

        let mut gfp = if self.contains(flags::ATOMIC) {
            c::GFP_KERNEL & !GFP_DIRECT | c::__GFP_HIGH
        } else if self.contains(flags::NOWAIT) {
            c::GFP_KERNEL & !GFP_DIRECT | c::__GFP_NOWARN
        } else if self.contains(flags::NOIO) {
            c::GFP_KERNEL & !(c::__GFP_IO | c::__GFP_FS)
        } else {
            c::GFP_KERNEL
        };
        let mut i = 0;
        while i < GFP.len() {
            if self.contains(GFP[i].0) {
                gfp |= GFP[i].1;
            }
            i += 1;
        }
        gfp
    }
}

// The kernel's, under its Box: with the flags the task's memalloc scope says,
// so a KBox honours NORECLAIM and NOWARN, which the page allocator doesn't
// know.
macro_rules! allocators {
    ($($a:ident),*) => {$(
        unsafe impl kernel::alloc::Allocator for $a {
            const MIN_ALIGN: usize = <kernel::alloc::allocator::$a as kernel::alloc::Allocator>::MIN_ALIGN;

            unsafe fn realloc(ptr: Option<NonNull<u8>>, layout: Layout, old_layout: Layout,
                              flags: kernel::alloc::Flags, nid: NumaNode)
                -> Result<NonNull<[u8]>, kernel::alloc::AllocError>
            {
                unsafe {
                    <kernel::alloc::allocator::$a as kernel::alloc::Allocator>::realloc(
                        ptr, layout, old_layout, kernel_gfp_context(flags), nid)
                }
            }

            unsafe fn free(ptr: NonNull<u8>, layout: Layout) {
                unsafe { <kernel::alloc::allocator::$a as kernel::alloc::Allocator>::free(ptr, layout) }
            }
        }
    )*};
}

allocators!(Kmalloc, KVmalloc);

macro_rules! allocs {
    ($($a:ident => $realloc:expr, $layout:expr, $slab:expr),*) => {$(
        // Without a tag, what's allocated is charged to the allocator
        unsafe impl Allocator for $a {
            fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { $a::c_realloc(None, layout, layout, Flags::empty(), AllocTag::of::<Self>()) }
            }

            fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { $a::c_realloc(None, layout, layout, flags::ZERO, AllocTag::of::<Self>()) }
            }

            unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
                let _ = unsafe { $a::c_realloc(Some(p), Layout::new::<()>(), layout, Flags::empty(),
                                               AllocTag::of::<Self>()) };
            }

            unsafe fn grow(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { $a::c_realloc(Some(p), new, old, Flags::empty(), AllocTag::of::<Self>()) }
            }

            unsafe fn grow_zeroed(&self, p: NonNull<u8>, old: Layout, new: Layout)
                -> Result<NonNull<[u8]>, AllocError>
            {
                unsafe { $a::c_realloc(Some(p), new, old, flags::ZERO, AllocTag::of::<Self>()) }
            }

            unsafe fn shrink(&self, p: NonNull<u8>, old: Layout, new: Layout) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { $a::c_realloc(Some(p), new, old, Flags::empty(), AllocTag::of::<Self>()) }
            }
        }

        unsafe impl Alloc for $a {
            const KVFREE: bool = true;

            unsafe fn realloc_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, zeroed: bool,
                                     tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
            {
                let gfp = if zeroed { flags::ZERO } else { Flags::empty() };
                unsafe { $a::c_realloc(p, new, old, gfp, tag) }
            }

            unsafe fn deallocate_bulk(&self, ps: &mut [NonNull<u8>], layout: Layout) {
                let l: Layout = $layout(layout);
                if l.size() != 0 && ($slab)(l) {
                    return unsafe { c::kmem_cache_free_bulk(core::ptr::null_mut(), ps.len(), ps.as_mut_ptr().cast()) };
                }
                for p in ps {
                    unsafe { self.deallocate(*p, layout) }
                }
            }
        }

        unsafe impl AllocGfp for $a {
            fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
                unsafe { $a::c_realloc(None, layout, layout, gfp, AllocTag::of::<Self>()) }
            }

            unsafe fn grow_gfp(&self, p: NonNull<u8>, old: Layout, new: Layout, gfp: Flags)
                -> Result<NonNull<[u8]>, AllocError>
            {
                unsafe { $a::c_realloc(Some(p), new, old, gfp, AllocTag::of::<Self>()) }
            }

            unsafe fn realloc_gfp_tagged(&self, p: Option<NonNull<u8>>, old: Layout, new: Layout, gfp: Flags,
                                         tag: AllocTag) -> Result<NonNull<[u8]>, AllocError>
            {
                unsafe { $a::c_realloc(p, new, old, gfp, tag) }
            }
        }

        impl $a {
            /// C's krealloc(), vrealloc() or kvrealloc(), as the kernel's Rust
            /// allocator calls them, with @gfp as the task's memalloc scope
            /// says, charged to @tag: @p - none for a new allocation - as
            /// @layout.
            ///
            /// # Safety
            /// @p is this allocator's, of @old.
            unsafe fn c_realloc(p: Option<NonNull<u8>>, layout: Layout, old: Layout, gfp: Flags, tag: AllocTag)
                -> Result<NonNull<[u8]>, AllocError>
            {
                use kernel::bindings::NUMA_NO_NODE;

                let layout: Layout = $layout(layout);
                // a zero-sized allocation is dangling: nothing for C to free
                let p = p.filter(|_| old.size() != 0);

                // vfree() may sleep: a vmalloc()'d @p freed or moved where we
                // can't is copied out of here, and freed by vfree_atomic()
                if let Some(old_p) = p && in_noreclaim_scope() && super::kernel::is_vmalloc_addr(old_p.as_ptr()) {
                    unsafe {
                        let q = if layout.size() == 0 {
                            let dangling = core::ptr::without_provenance_mut::<u8>(layout.align());
                            NonNull::slice_from_raw_parts(NonNull::new(dangling).ok_or(AllocError)?, 0)
                        } else {
                            let q = Self::c_realloc(None, layout, layout, gfp, tag)?;
                            q.cast::<u8>().copy_from_nonoverlapping(old_p, old.size().min(layout.size()));
                            q
                        };
                        vfree_atomic(old_p);
                        return Ok(q);
                    }
                }

                // a free, or a shrink, never waits for memory
                #[cfg(CONFIG_BCACHEFS_DEBUG)]
                let allocates = layout.size() > p.map_or(0, |_| old.size());
                let p = p.map_or(core::ptr::null(), |p| p.as_ptr().cast_const().cast());
                ebug_assert!(!gfp.contains(flags::NOFAIL) || !in_noreclaim_scope(),
                             "a NOFAIL allocation, in a NORECLAIM scope");
                let gfp = current_gfp_context_raw(gfp.raw());
                #[cfg(CONFIG_BCACHEFS_DEBUG)]
                if allocates {
                    super::unfailable::note(gfp, layout.size(), !($slab)(layout));
                    if super::unfailable::inject(gfp) {
                        return Err(AllocError);
                    }
                }
                let q = charged(tag, || ($realloc)(p, old.size(), layout.size(), layout.align(), gfp, NUMA_NO_NODE));
                let q = if layout.size() == 0 {
                    core::ptr::without_provenance_mut(layout.align())
                } else {
                    q.cast::<u8>()
                };
                Ok(NonNull::slice_from_raw_parts(NonNull::new(q).ok_or(AllocError)?, layout.size()))
            }
        }
    )*};
}

// kmalloc() sizes a size padded to its alignment, as the kernel's Rust has it.
// What's always a slab object, kfree_bulk()'s: kvmalloc()'s of a page or less
// too, which never falls back to vmalloc().
allocs!(Kmalloc  => |p, _, size, align, gfp, nid| unsafe { krealloc_noprof(p, size, align, gfp, nid) },
                    |l: Layout| l.pad_to_align(), |_: Layout| true,
        Vmalloc  => |p, old, size, align, gfp, nid| unsafe { vrealloc(p, old, size, align, gfp, nid) },
                    |l: Layout| l, |_: Layout| false,
        KVmalloc => |p, old, size, align, gfp, nid| unsafe { kvrealloc_unbounded(p, old, size, align, gfp, nid) },
                    |l: Layout| l.pad_to_align(), |l: Layout| l.size() <= super::kernel::PAGE_SIZE);

/// C's kvrealloc(), past INT_MAX bytes too: kvmalloc() refuses more - "Don't
/// even allow crazy sizes" - and vmalloc() doesn't. A kmalloc()'d @p, of @old
/// bytes, is copied into a vmalloc()'d one, as kvrealloc() does when
/// krealloc() fails.
unsafe fn kvrealloc_unbounded(p: *const c_void, old: usize, size: usize, align: usize, gfp: c::gfp_t, nid: i32)
    -> *mut c_void
{
    if size <= i32::MAX as usize || crate::os::kernel::is_vmalloc_addr(p) {
        return unsafe { kvrealloc_noprof(p, size, align, gfp, nid) };
    }
    let q = unsafe { vrealloc(core::ptr::null(), 0, size, align, gfp, nid) };
    if !q.is_null() && !p.is_null() {
        unsafe {
            core::ptr::copy_nonoverlapping(p.cast::<u8>(), q.cast::<u8>(), old);
            kernel::bindings::kfree(p);
        }
    }
    q
}

/// vfree() where it can't sleep: kvfree_atomic(), from 7.1. Before, neither
/// it nor vfree_atomic() is exported: kvfree_rcu(), by @p's own memory - a
/// page or more - for its head, which never sleeps.
///
/// # Safety
/// @p is vmalloc()'s, and nothing uses it after.
unsafe fn vfree_atomic(p: NonNull<u8>) {
    #[cfg(linux_ge = "7.1")]
    unsafe { kernel::bindings::kvfree_atomic(p.as_ptr().cast()) }
    #[cfg(not(linux_ge = "7.1"))]
    unsafe { c::rust_kvfree_rcu(p.as_ptr().cast(), p.as_ptr().cast()) }
}

/// C's vrealloc(): @p, of @old bytes, as @size - freed if 0.
#[cfg(linux_ge = "7.0")]
unsafe fn vrealloc(p: *const c_void, _old: usize, size: usize, align: usize, gfp: c::gfp_t, nid: i32)
    -> *mut c_void
{
    unsafe { c::vrealloc_node_align_noprof(p, size, align, gfp, nid) }
}

/// Before 7.0 vrealloc() isn't exported, nor __vmalloc_node() but to the
/// vmalloc test module - __vmalloc() is: page aligned, on any node, and a
/// resize is a copy into a new allocation.
#[cfg(not(linux_ge = "7.0"))]
unsafe fn vrealloc(p: *const c_void, old: usize, size: usize, align: usize, gfp: c::gfp_t, _nid: i32)
    -> *mut c_void
{
    if align > super::kernel::PAGE_SIZE {
        return core::ptr::null_mut();
    }
    unsafe {
        if size == 0 {
            c::vfree(p);
            return core::ptr::null_mut();
        }
        let q = c::__vmalloc_noprof(size as _, gfp);
        if !q.is_null() && !p.is_null() {
            core::ptr::copy_nonoverlapping(p.cast::<u8>(), q.cast::<u8>(), old.min(size));
            c::vfree(p);
        }
        q
    }
}

// The _noprof functions, which charge what they allocate to current's
// alloc_tag - c_realloc()'s charged(): the kernel crate's helpers are the
// alloc_hooks() macros, which charge their own line.

/// @f(@p, @size, ...), and the kmalloc partition token after @size where
/// CONFIG_KMALLOC_PARTITION_CACHES gives it one: 0 - every Rust allocation in
/// one partition, as through the kernel crate's helpers. C's macros make it
/// from the call site, or the type; 0 is a partition in either mode.
macro_rules! with_token {
    ($f:path, $p:expr, $size:expr, $($rest:expr),*) => {{
        #[cfg(CONFIG_KMALLOC_PARTITION_CACHES)]
        let r = $f($p, $size, ::pin_init::zeroed(), $($rest),*);
        #[cfg(not(CONFIG_KMALLOC_PARTITION_CACHES))]
        let r = $f($p, $size, $($rest),*);
        r
    }};
}

/// C's krealloc_node_align().
#[cfg(linux_ge = "6.18")]
unsafe fn krealloc_noprof(p: *const c_void, size: usize, align: usize, gfp: c::gfp_t, nid: i32) -> *mut c_void {
    unsafe { with_token!(c::krealloc_node_align_noprof, p, size, align as _, gfp, nid) }
}

/// Before 6.18 there's no krealloc_node_align(): krealloc(), @size padded to
/// @align already.
#[cfg(not(linux_ge = "6.18"))]
unsafe fn krealloc_noprof(p: *const c_void, size: usize, _align: usize, gfp: c::gfp_t, _nid: i32) -> *mut c_void {
    unsafe { c::krealloc_noprof(p, size, gfp) }
}

/// C's kvrealloc_node_align().
#[cfg(linux_ge = "6.18")]
unsafe fn kvrealloc_noprof(p: *const c_void, size: usize, align: usize, gfp: c::gfp_t, nid: i32) -> *mut c_void {
    unsafe { with_token!(c::kvrealloc_node_align_noprof, p, size, align as _, gfp, nid) }
}

/// Before 6.18, kvrealloc(), as krealloc().
#[cfg(not(linux_ge = "6.18"))]
unsafe fn kvrealloc_noprof(p: *const c_void, size: usize, _align: usize, gfp: c::gfp_t, _nid: i32) -> *mut c_void {
    unsafe { c::kvrealloc_noprof(p, size, gfp) }
}

// The kernel's Box and Vec free as their T would.
macro_rules! held_pointers {
    ($($trait:ident),*) => {$(
        unsafe impl<T: ?Sized + $trait, A: kernel::alloc::Allocator> $trait for kernel::alloc::Box<T, A> {}
        unsafe impl<T: $trait, A: kernel::alloc::Allocator> $trait for kernel::alloc::kvec::Vec<T, A> {}
    )*};
}

held_pointers!(FreeAnytime, DropAnytime, DropAtomic, NothingToDetach);

/// What the task's memalloc scope takes from an allocation's flags, and what
/// it adds - the scopes the page allocator doesn't apply itself, as it does
/// NOIO and NOFS: NORECLAIM takes direct reclaim, and the IO and FS that mean
/// nothing without it; NOWARN adds NOWARN.
fn memalloc_scope() -> (bool, bool) {
    use super::sched::{memalloc_flags, PF_MEMALLOC_NORECLAIM, PF_MEMALLOC_NOWARN};

    let pf = memalloc_flags();
    (pf & PF_MEMALLOC_NORECLAIM != 0, pf & PF_MEMALLOC_NOWARN != 0)
}

/// In a NORECLAIM scope - a spinlock's, an RCU read section's, where we
/// can't sleep, or one of its own: no allocation reclaims, nor free sleeps.
fn in_noreclaim_scope() -> bool {
    memalloc_scope().0
}

/// @gfp as the task's memalloc scope says: NORECLAIM makes it NOWAIT, if it
/// isn't ATOMIC; NOWARN adds NOWARN.
pub fn current_gfp_context(gfp: Flags) -> Flags {
    let (noreclaim, nowarn) = memalloc_scope();
    let gfp = if noreclaim && !gfp.contains(flags::ATOMIC) { gfp | flags::NOWAIT } else { gfp };
    if nowarn { gfp | flags::NOWARN } else { gfp }
}

/// current_gfp_context(), for a gfp_t of the kernel's own - a mapping's, which
/// the VFS hands us, or ours: NORECLAIM takes direct reclaim, and the IO and
/// FS that mean nothing without it.
pub fn current_gfp_context_raw(gfp: c::gfp_t) -> c::gfp_t {
    let (noreclaim, nowarn) = memalloc_scope();
    let gfp = if noreclaim { gfp & !GFP_DIRECT } else { gfp };
    if nowarn { gfp | c::__GFP_NOWARN } else { gfp }
}

/// A plain allocation's gfp_t, as the task's memalloc scope says: for C that
/// takes one.
pub fn current_gfp() -> c::gfp_t {
    current_gfp_context_raw(c::GFP_KERNEL)
}

/// current_gfp_context(), for the kernel's Rust Flags - its Box's and Arc's -
/// which name no direct reclaim, IO or FS: GFP_KERNEL less GFP_NOWAIT is
/// those.
fn kernel_gfp_context(f: kernel::alloc::Flags) -> kernel::alloc::Flags {
    use kernel::alloc::flags::{GFP_KERNEL, GFP_NOWAIT, __GFP_NOWARN};

    let (noreclaim, nowarn) = memalloc_scope();
    let f = if noreclaim { f & !(GFP_KERNEL & !GFP_NOWAIT) } else { f };
    if nowarn { f | __GFP_NOWARN } else { f }
}

/// The last ref's put frees it at once: what RCU readers may reach, which
/// isn't FreeAnytime, can't be in one.
pub fn arc_new<T: Send + Sync + FreeAnytime>(v: T) -> Result<Arc<T>, AllocError> {
    Arc::new(v, kernel_gfp_context(kernel::alloc::flags::GFP_KERNEL)).map_err(|_| AllocError)
}

/// @b's value, out of its box: the kernel's Box has into_inner().
pub fn kbox_into_inner<T>(b: KBox<T>) -> T {
    KBox::into_inner(b)
}

/// @size bytes kvzalloc()'d, NOFAIL, for a @T: kfree_rcu_mightsleep() takes it
/// back.
pub fn kvzalloc_nofail<T: ?Sized>(size: usize) -> NonNull<u8> {
    kvzalloc_gfp::<T>(size, flags::NOFAIL).expect("a NOFAIL allocation failed")
}

/// A zeroed KBox that can't fail to allocate: Kmalloc's, NOFAIL - which the
/// kernel's Rust Box can't ask for.
pub fn kbox_zeroed_nofail<T: ::pin_init::Zeroable + FreeAnytime>() -> KBox<T> {
    let p = Kmalloc.allocate_gfp_tagged(Layout::new::<T>(), flags::ZERO | flags::NOFAIL, AllocTag::of::<T>())
        .expect("a NOFAIL allocation failed");
    unsafe { KBox::from_raw(p.as_ptr().cast::<T>()) }
}

/// @layout's worth of memory, zeroed, as a KBox allocates, for a @T: for a
/// KBox of an unsized type it can't make itself - a struct ending in a slice -
/// by KBox::from_raw(). Or kfree(), if it's never made.
pub fn kzalloc<T: ?Sized>(layout: Layout) -> Result<NonNull<u8>, AllocError> {
    Ok(Kmalloc.allocate_zeroed_tagged(layout, AllocTag::of::<T>())?.cast())
}

/// # Safety
/// @p is kzalloc()'s, of @layout, and nothing uses it after.
pub unsafe fn kfree(p: NonNull<u8>, layout: Layout) {
    // SAFETY: the caller's
    unsafe { Kmalloc.deallocate(p, layout) };
}

/// kvzalloc(), with @gfp, for a @T. kvfree_sized() takes it back.
pub fn kvzalloc_gfp<T: ?Sized>(size: usize, gfp: Flags) -> Result<NonNull<u8>, AllocError> {
    Ok(KVmalloc.allocate_gfp_tagged(kv_layout(size)?, gfp | flags::ZERO, AllocTag::of::<T>())?.cast())
}

/// @p, @old bytes of kvmalloc()'d memory - or none, null - as @new bytes of a
/// @T, what was there kept and the rest zeroed: kvrealloc(), __GFP_ZERO.
/// Aligned as kmalloc() aligns @new. kvfree_sized() takes it back.
pub fn kvrealloc_zeroed<T: ?Sized>(p: *mut u8, old: usize, new: usize) -> Result<NonNull<u8>, AllocError> {
    // SAFETY: @p is KVmalloc's, of @old bytes, or null
    Ok(unsafe {
        KVmalloc::c_realloc(NonNull::new(p), kv_layout(new)?, kv_layout(old)?, flags::ZERO, AllocTag::of::<T>())
    }?.cast())
}

/// @p, @old bytes of kvmalloc()'d memory - or none, null - as @new bytes of a
/// @T, what was there kept: kvrealloc(), with @gfp. Aligned as kmalloc()
/// aligns @new; kvfree_sized() takes it back.
pub fn kvrealloc<T: ?Sized>(p: *mut u8, old: usize, new: usize, gfp: Flags) -> Result<NonNull<u8>, AllocError> {
    // SAFETY: @p is KVmalloc's, of @old bytes, or null
    Ok(unsafe {
        KVmalloc::c_realloc(NonNull::new(p), kv_layout(new)?, kv_layout(old)?, gfp, AllocTag::of::<T>())
    }?.cast())
}

/// # Safety
/// @p is kvrealloc_zeroed()'s or kvrealloc()'s, of @size bytes, and nothing
/// uses it after.
pub unsafe fn kvfree_sized(p: NonNull<u8>, size: usize) {
    let layout = kv_layout(size).expect("its allocation's");
    // SAFETY: the caller's
    unsafe { KVmalloc.deallocate(p, layout) };
}

/// C's kvfree_rcu(): the allocation at @p freed a grace period on, by T's
/// head, T::HEAD bytes in. kvfree() needs no layout.
///
/// # Safety
/// @p is a KVFREE allocator's, with T's head; only RCU readers use it after.
pub unsafe fn kvfree_rcu<T: ?Sized + HasRcuHead>(p: NonNull<u8>, _layout: Layout) {
    // its allocation is found by its head rounded down to a page - tiny
    // RCU's passes the offset as its callback
    const { assert!(T::HEAD < 4096, "kvfree_rcu() of a head more than a page into its object") };
    unsafe { c::rust_kvfree_rcu(p.as_ptr().cast(), p.as_ptr().wrapping_add(T::HEAD).cast()) }
}

/// C's kfree_rcu_mightsleep(): @p, kvzalloc_nofail()'s, freed a grace period
/// on - which it may wait out, having nowhere to queue it. kvfree() needs no
/// @size.
///
/// # Safety
/// Only RCU readers use @p after.
pub unsafe fn kfree_rcu_mightsleep(p: *mut c_void, _size: usize) {
    unsafe { c::rust_kfree_rcu_mightsleep(p) }
}

/// @size bytes of pages, with @gfp and the task's memalloc scope, for a bio's
/// data: page aligned, as we don't know the device's DMA alignment.
pub fn bio_pages_alloc(size: usize, gfp: Flags) -> *mut c_void {
    let gfp = current_gfp_context_raw(gfp.raw());
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    {
        super::unfailable::note(gfp, size, false);
        if super::unfailable::inject(gfp) {
            return core::ptr::null_mut();
        }
    }
    unsafe { c::rust_bio_pages_alloc(size, gfp) }
}

/// # Safety
/// @p is bio_pages_alloc()'s, of @size bytes, and nothing uses it after.
pub unsafe fn bio_pages_free(p: *mut c_void, size: usize) {
    unsafe { c::rust_bio_pages_free(p, size) }
}
