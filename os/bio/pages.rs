// SPDX-License-Identifier: GPL-2.0

//! Pages a bio owns - bounce buffers, the read path's, the write path's and
//! the data update's - allocated into its bvecs, PageBvecs, each of which
//! frees its own as it's dropped. Each allocation is at most the bounce
//! pool's element size, PAGE_SIZE << PAGE_ALLOC_COSTLY_ORDER, and page
//! aligned in the kernel, as the device's DMA alignment isn't known.
//!
//! A PageBvec tells what may have come from the bounce pool apart by size: a
//! bvec of exactly the element size goes back to the pool, which is the
//! module's, as a bvec has no room to say whose it is.

use core::alloc::Layout;
use core::borrow::Borrow;
use core::ptr::NonNull;

use crate::c;
use crate::locking::{bytelock::ByteLock, Locked};
use crate::opts::opt;
use crate::os::module::{Quiesced, ThisModule};
use crate::util::{alloc::{flags, Alloc, AllocError, AllocGfp, Allocator, Flags}, mempool::Mempool};
use crate::util::errno::Errno;
use crate::util::late::{Late, LateInit, ModuleInit};
use crate::os::kernel::PAGE_SIZE;
use pin_init::{pin_data, pin_init, PinInit, Zeroable};

use super::iter::page_address;
use super::{reserve_bvecs, BioAlloc, BioVec, BioVecs, Pages};

/// The bounce pool's element size
pub(crate) const POOL_LEN: usize = PAGE_SIZE << c::PAGE_ALLOC_COSTLY_ORDER;

/// The fallback that can't fail: enough elements for the largest allocation
/// it's made for. They're handed out whole, to one allocator at a time, as two
/// each holding part of the pool would deadlock it.
#[pin_data]
#[derive(Zeroable)]
struct BouncePool {
    lock: Locked<ByteLock>,
    #[pin]
    pool: Mempool<BouncePool, BouncePages>,
}

impl BouncePool {
    /// For allocations of up to @max bytes.
    fn new(max: usize) -> impl PinInit<Self, Errno> {
        pin_init!(Self {
            lock: Locked::new_const((), ()),
            pool <- Mempool::new_in(BouncePages, max / POOL_LEN, POOL_LEN),
        }? Errno)
    }

    /// Allocates the rest of @size onto @vecs, waiting for elements - in a
    /// NORECLAIM scope, where it can't, failing, with what it had allocated
    /// left on them. It hands out whole elements, so they may come to more
    /// than @size. Whether it took any: its elements may be the reserve's, and
    /// one holding those mustn't ask again till they're freed.
    fn alloc(&self, vecs: &mut BioVecs<Pages>, size: usize) -> Result<bool, Errno> {
        let mut have = vecs_len(vecs);
        let took = have < size;
        let _lock = self.lock.lock();

        while have < size {
            reserve_bvecs(vecs, 1)?;
            let p = self.pool.alloc_raw()?;
            push_alloc(vecs, p.as_ptr().cast(), POOL_LEN);
            have += POOL_LEN;
        }
        Ok(took)
    }
}

impl LateInit for BouncePool {
    fn is_made(&self) -> bool {
        LateInit::is_made(&self.pool)
    }
}

/// The module's: for the largest btree node or extent any filesystem has.
static BOUNCE: Late<BouncePool, ModuleInit> = pin_init::zeroed();

pub fn pool_init(m: &ThisModule) -> Result<(), Errno> {
    let max = opt::btree_node_size::BOUNDS.max.max(opt::encoded_extent_max::BOUNDS.max)
        .expect("both have a max");
    BOUNCE.init(m, || BouncePool::new(max as usize))
}

pub fn pool_exit(q: &Quiesced<'_>) {
    BOUNCE.exit(q);
}

/// A bvec of an allocation of pages, alloc_pages()'s or the bounce pool's:
/// freed as it's dropped.
#[repr(transparent)]
pub struct PageBvec(BioVec);

impl PageBvec {
    pub fn len(&self) -> usize {
        self.0.bv_len as usize
    }
}

impl Borrow<c::bio_vec> for PageBvec {
    fn borrow(&self) -> &c::bio_vec {
        self.0.borrow()
    }
}

impl Drop for PageBvec {
    fn drop(&mut self) {
        let bv = &self.0;
        // at offset 0 in the kernel, whole pages, at most the pool's element;
        // in userspace an allocation is anywhere in its first page, and all
        // of what alloc_pages() was asked for
        assert!((cfg!(not(kernel)) || (bv.bv_offset == 0 && self.len() <= POOL_LEN)) && self.len() != 0,
                "freeing a bounce bvec: page {:p} +{}, {} bytes - not one of its allocations",
                bv.bv_page, bv.bv_offset, bv.bv_len);
        unsafe {
            let p = page_address(NonNull::new(bv.bv_page).expect("a bvec's page")).add(bv.bv_offset as usize);
            match self.len() == POOL_LEN {
                true  => BOUNCE.pool.free_raw(p),
                false => crate::util::alloc::bio_pages_free(p.as_ptr().cast(), self.len()),
            }
        }
    }
}

/// The bounce pool's elements: data buffers, overwritten before they're
/// read, so not zeroed.
#[derive(Clone, Copy, Zeroable)]
struct BouncePages;

unsafe impl Allocator for BouncePages {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_gfp(layout, Flags::empty())
    }

    unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
        unsafe { crate::util::alloc::bio_pages_free(p.as_ptr().cast(), layout.size()) }
    }
}

/// Charged in C, to the bio pages' own line
unsafe impl Alloc for BouncePages {
    crate::util::alloc::charges_itself!();
}

unsafe impl AllocGfp for BouncePages {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        let p = NonNull::new(crate::util::alloc::bio_pages_alloc(layout.size(), gfp | flags::SKIP_ZERO)).ok_or(AllocError)?;
        Ok(NonNull::slice_from_raw_parts(p.cast(), layout.size()))
    }

    unsafe fn grow_gfp(&self, _: NonNull<u8>, _: Layout, _: Layout, _: Flags) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    crate::util::alloc::charges_itself_gfp!();
}

pub(super) fn vecs_len(vecs: &BioVecs<Pages>) -> usize {
    vecs.iter().map(PageBvec::len).sum()
}

/// No pages: a buffer alloc() makes later.
pub fn none() -> BioVecs<Pages> {
    BioVecs::<Pages>::new_in(BioAlloc::KMALLOC)
}

/// @size bytes of pages, from the page allocator alone, each allocation a
/// multiple of @bs, in bvecs of their own - a bio's to have, or no bio's, a
/// data update's buffer: failing as it does, with none.
pub fn alloc(bs: u32, size: usize, gfp: Flags) -> Result<BioVecs<Pages>, Errno> {
    let mut vecs = BioVecs::<Pages>::new_in(BioAlloc::KMALLOC);
    alloc_pages(&mut vecs, bs, size, gfp)?;
    Ok(vecs)
}

/// Allocates pages onto @vecs up to @size bytes, each allocation a multiple
/// of @bs. Failing, what was allocated stays on them.
fn alloc_pages(vecs: &mut BioVecs<Pages>, bs: u32, size: usize, gfp: Flags) -> Result<(), Errno> {
    let bs = bs as usize;
    assert!(bs.is_power_of_two() && size % bs == 0, "allocating {size} bytes for a bio of {bs} byte blocks");

    let mut have = vecs_len(vecs);
    while have < size {
        // in userspace all at once, which fragments nothing: one buffer, for
        // MappedPages, which has no vmap there
        let b = if cfg!(kernel) { (size - have).min(bs.max(POOL_LEN)) } else { size - have };
        assert!(b % bs == 0, "a bio's pages {b} bytes, not a multiple of its {bs} byte blocks");

        reserve_bvecs(vecs, 1)?;
        let p = NonNull::new(crate::util::alloc::bio_pages_alloc(b, gfp)).ok_or(AllocError)?;
        push_alloc(vecs, p.as_ptr().cast(), b);
        have += b;
    }
    Ok(())
}

/// @len bytes at @p, a fresh allocation in the direct map - one bvec - pushed
/// where one was reserved.
fn push_alloc(vecs: &mut BioVecs<Pages>, p: *mut u8, len: usize) {
    for bv in unsafe { crate::os::bio::sys::bvecs(p, len) } {
        vecs.push(PageBvec(bv)).expect("pushing a bvec reserved");
    }
}

/// @size bytes of pages onto @vecs - none till now - each allocation a
/// multiple of @bs, with @gfp, and the bounce pool making up all of it, or for
/// a buffer that can do with less, a write's, @at_least. Failing, as the pool
/// does, none: or the bytes they cover, and whether the pool made some up.
pub fn fill(vecs: &mut BioVecs<Pages>, bs: u32, size: usize, at_least: usize, gfp: Flags)
    -> Result<(usize, bool), Errno>
{
    assert!(vecs.is_empty(), "bouncing into {} bvecs already", vecs.len());
    // short is fine: the pool has the rest
    let _ = alloc_pages(vecs, bs, size, gfp);
    let pool = match vecs_len(vecs) < at_least {
        true  => BOUNCE.alloc(vecs, at_least).inspect_err(|_| vecs.clear())?,
        false => false,
    };
    // the pool's whole elements may come to more
    Ok((vecs_len(vecs).min(if pool { at_least } else { size }), pool))
}

/// The most bvecs @size takes, from alloc_pages() and the bounce pool: one an
/// allocation, and each but the last at least the pool's element size.
pub fn nr_vecs(size: usize) -> u16 {
    size.div_ceil(POOL_LEN).try_into().expect("a bio's pages in more than 64k allocations")
}

/// The most bytes nr_vecs() fits in @nr_vecs bvecs.
pub fn max_size(nr_vecs: u16) -> usize {
    usize::from(nr_vecs) * POOL_LEN
}

