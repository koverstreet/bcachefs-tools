// SPDX-License-Identifier: GPL-2.0

//! A mempool, in both builds: elements of a layout, each a @T or its bytes,
//! from an allocator @A - C's mempool_alloc_t and mempool_free_t - with a
//! reserve of them set aside when it's made, so allocating can wait for one to
//! be freed where the allocator would fail. What it allocates is charged to T.
//!
//! A pool of an allocator's elements is an allocator itself, of any size up
//! to its elements': Alloc, below.
//!
//! Zeroed, it isn't made; made after its owner, it's a Late<Mempool>, whose
//! lock serializes making it. It's exited when it drops, a no-op on one never
//! made. Allocating is GFP_KERNEL, as the task's memalloc scope says: it waits
//! for an element - or, in a NORECLAIM scope, where it can't, fails.

use core::alloc::Layout;
use core::marker::PhantomData;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{fence, Ordering};
use crate::util::errno::Errno;
use crate::locking::{Locked, SpinLockIrq};
use crate::new_lock;
use crate::os::time::{Duration, Slack};
use crate::util::alloc::{charges_itself, charges_itself_gfp, current_gfp_context, flags, kv_layout, Alloc,
    AllocError, AllocGfp, AllocTag, Allocator, Flags, Global, Vec};
use crate::util::futex::EventCount;
use crate::util::late::{LateInit, LateStop};
use crate::util::sleep::Sleep;
use pin_init::{pin_data, pin_init, pinned_drop, PinInit, Zeroable};

/// A pool's allocator is its own, made in place - pinned, as an RcuPending is -
/// and dropped once the reserve's given back to it.
#[pin_data(PinnedDrop)]
pub struct Mempool<T: ?Sized, A: AllocGfp = Global> {
    /* the reserve, and its length published, for free_raw()'s unlocked check */
    #[pin]
    reserve: Locked<SpinLockIrq, Vec<Element>, usize>,
    /* bumped by every element freed to the reserve, for alloc_raw() to wait on */
    freed:   EventCount,
    min_nr:  usize,
    /* its elements' layout: align zero, not made - a made pool's elements can
     * be zero sized, as a userspace codec's workspace is */
    size:    usize,
    align:   usize,
    #[pin]
    alloc:   A,
    _t:      PhantomData<fn() -> *const T>,
}

/// An element in the reserve: the pool's, for any thread to take.
struct Element(NonNull<u8>);

unsafe impl Send for Element {}

// SAFETY: zeroed is not made
unsafe impl<T: ?Sized, A: AllocGfp + Zeroable> Zeroable for Mempool<T, A> {}

impl<T: ?Sized, A: AllocGfp + Zeroable> LateInit for Mempool<T, A> {
    fn is_made(&self) -> bool {
        Mempool::<T, A>::is_made(self)
    }
}

impl<T: ?Sized, A: AllocGfp + Zeroable> LateStop for Mempool<T, A> {}

/// @layout's bytes from @alloc, charged to @tag: zeroed, if @gfp has __GFP_ZERO.
fn element_alloc<A: AllocGfp>(alloc: &A, layout: Layout, gfp: Flags, tag: AllocTag) -> Option<NonNull<u8>> {
    alloc.allocate_gfp_tagged(layout, gfp, tag).ok().map(NonNull::cast)
}

/// What's asked of the allocator for an element, as the task's memalloc scope
/// says: the pool is the reserve, so no emergency reserves, no looping in the
/// page allocator, and failing is fine.
fn element_gfp(gfp: Flags) -> Flags {
    current_gfp_context(gfp) | flags::NO_RESERVES | flags::NORETRY | flags::NOWARN
}

/// ...and before the reserve, no waiting either.
fn first_try(gfp: Flags) -> Flags {
    gfp | flags::NOWAIT
}

fn drain<A: AllocGfp>(alloc: &A, reserve: &mut Vec<Element>, layout: Layout) {
    for e in reserve.drain(..) {
        unsafe { alloc.deallocate(e.0, layout) };
    }
}

impl<T: ?Sized, A: AllocGfp> Mempool<T, A> {
    /// @min_nr elements of @size bytes from @alloc, aligned as kmalloc()
    /// aligns them. Nothing to undo if it fails.
    pub fn new_in<E>(alloc: impl PinInit<A, E>, min_nr: usize, size: usize) -> impl PinInit<Self, Errno>
    where
        Errno: From<E>,
    {
        Self::with_layout_in(alloc, min_nr, kv_layout(size))
    }

    /// new_in(), of elements of @layout, as computed - failing, if that
    /// did: a pool of one type, from an allocator of it.
    pub fn with_layout_in<E>(alloc: impl PinInit<A, E>, min_nr: usize, layout: Result<Layout, AllocError>)
        -> impl PinInit<Self, Errno>
    where
        Errno: From<E>,
    {
        pin_init!(Self {
            reserve <- new_lock!(Vec::with_capacity(min_nr)?, 0, "mempool"),
            freed: EventCount::new(),
            min_nr,
            size: layout?.size(),
            align: layout?.align(),
            alloc <- alloc,
            _t: PhantomData,
        }? Errno)
        .pin_chain(|pool| Ok(pool.fill()?))
    }

    /// The reserve, of @min_nr elements, from the allocator it's made after:
    /// failing, those had go back with the pool's drop.
    fn fill(self: Pin<&mut Self>) -> Result<(), AllocError> {
        let layout = self.layout();
        for _ in 0..self.min_nr {
            let p = element_alloc(self.backing(), layout, Flags::empty(), self.tag()).ok_or(AllocError)?;
            let mut reserve = self.reserve.lock();
            let _ = reserve.push_within_capacity(Element(p));
            let nr = reserve.len();
            reserve.published().set(nr);
        }
        Ok(())
    }

    fn is_made(&self) -> bool {
        self.align != 0
    }

    /// The size of its elements: the most it allocates.
    pub fn element_size(&self) -> usize {
        self.size
    }

    /// Whether an element of the reserve is out - a hint, racing frees: who
    /// holds one mustn't wait on the pool for another.
    pub fn reserve_drawn(&self) -> bool {
        (*self.reserve).get() < self.min_nr
    }

    fn backing(&self) -> &A {
        &self.alloc
    }

    fn layout(&self) -> Layout {
        Layout::from_size_align(self.size, self.align).expect("a made pool's element layout")
    }

    fn tag(&self) -> AllocTag {
        AllocTag::of::<T>()
    }

    /// An element, for C to hold: free_raw() takes it back.
    pub fn alloc_raw(&self) -> Result<NonNull<u8>, AllocError> {
        self.alloc_raw_gfp(Flags::empty())
    }

    /// alloc_raw(), allocating with @gfp - as the task's memalloc scope
    /// says. With flags::NO_RESERVES, not the pool's either: the allocator's
    /// or nothing.
    pub fn alloc_raw_gfp(&self, gfp: Flags) -> Result<NonNull<u8>, AllocError> {
        let use_reserve = !gfp.contains(flags::NO_RESERVES);
        let gfp = element_gfp(gfp);
        let layout = self.layout();
        let mut gfp_temp = first_try(gfp);

        loop {
            if let Some(p) = element_alloc(self.backing(), layout, gfp_temp, self.tag()) {
                return Ok(p);
            }

            let seen = self.freed.snapshot();
            if use_reserve {
                let mut reserve = self.reserve.lock();
                if let Some(e) = reserve.pop() {
                    let nr = reserve.len();
                    reserve.published().set(nr);
                    drop(reserve);
                    /* paired with the fence in free_raw() */
                    fence(Ordering::Release);
                    return Ok(e.0);
                }
            }

            /*
             * The first round asks without direct reclaim or IO: if that
             * failed and the reserve was empty, retry at once with what was
             * asked.
             */
            if gfp_temp != gfp {
                gfp_temp = gfp;
                continue;
            }

            if !use_reserve || gfp.intersects(flags::NOWAIT | flags::ATOMIC) {
                return Err(AllocError);
            }

            /*
             * Wait for someone else to return an element to the reserve - or
             * for the allocator to have memory again, which nothing wakes us
             * for.
             */
            let _ = self.freed.wait(seen, Sleep::UNINTERRUPTIBLE.io().timeout(Duration::from_secs(5), Slack::Quarter));
        }
    }

    /// # Safety
    /// @p is this pool's, not used after.
    pub unsafe fn free_raw(&self, p: NonNull<u8>) {
        /*
         * Paired with the fence in alloc_raw(): the length read below is
         * from after @p was allocated, even if @p was passed to this task
         * without going through barriers.
         */
        fence(Ordering::Acquire);

        /*
         * For correctness, we need a test which is guaranteed to trigger if
         * the reserve's length + #allocated == min_nr. Testing that it's
         * short without locking achieves that, and refilling as soon as
         * possible is desirable. Waiters happen only when it's empty, and
         * this guarantees there will be frees that refill it and wake them.
         */
        if (*self.reserve).get() < self.min_nr {
            let mut reserve = self.reserve.lock();
            if reserve.len() < self.min_nr {
                assert!(reserve.push_within_capacity(Element(p)).is_ok(), "a mempool reserve with no room for min_nr");
                let nr = reserve.len();
                reserve.published().set(nr);
                drop(reserve);
                self.freed.wake();
                return;
            }
        }

        unsafe { self.backing().deallocate(p, self.layout()) }
    }
}

impl<T> Mempool<T> {
    /// mempool_init_kmalloc_pool(), of the port's allocator: of @T's.
    pub fn new(min_nr: usize) -> impl PinInit<Self, Errno> {
        Self::with_size(min_nr, size_of::<T>())
    }
}

impl<T: ?Sized> Mempool<T> {
    /// new(), its elements @size bytes: a @T sized as it's made - or a @T's
    /// bytes.
    pub fn with_size(min_nr: usize, size: usize) -> impl PinInit<Self, Errno> {
        Self::new_in(Global, min_nr, size)
    }
}

/// A pool as an allocator, of up to its elements' size: first what's asked,
/// if it's less than an element, from A cheaply, then an element, the worst
/// case. free() goes by the size alloc() gave: an element back to the pool,
/// anything smaller to A.
impl<T: ?Sized, A: AllocGfp> Mempool<T, A> {
    /// Alloc's alloc(), allocating with @gfp - as the task's memalloc scope
    /// says.
    pub fn alloc_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        self.alloc_or_element(layout, false, gfp)
    }

    fn alloc_or_element(&self, layout: Layout, zeroed: bool, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        let size = self.element_size();
        if layout.size() > size || layout.align() > self.align {
            return Err(AllocError);
        }

        if layout.size() < size {
            let gfp = first_try(element_gfp(gfp));
            let gfp = if zeroed { gfp | flags::ZERO } else { gfp };
            if let Some(p) = element_alloc(self.backing(), layout, gfp, self.tag()) {
                return Ok(NonNull::slice_from_raw_parts(p, layout.size()));
            }
        }

        let p = self.alloc_raw_gfp(gfp)?;
        if zeroed {
            unsafe { p.write_bytes(0, size) };
        }
        Ok(NonNull::slice_from_raw_parts(p, size))
    }
}

unsafe impl<T: ?Sized, A: AllocGfp> Allocator for Mempool<T, A> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.alloc_or_element(layout, false, Flags::empty())
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.alloc_or_element(layout, true, Flags::empty())
    }

    unsafe fn deallocate(&self, p: NonNull<u8>, layout: Layout) {
        if layout.size() == self.element_size() {
            unsafe { self.free_raw(p) }
        } else {
            unsafe { self.backing().deallocate(p, layout) }
        }
    }
}

/// With @gfp - flags::NO_RESERVES for the allocator's memory or nothing.
unsafe impl<T: ?Sized, A: AllocGfp> AllocGfp for Mempool<T, A> {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        self.alloc_or_element(layout, gfp.contains(flags::ZERO), gfp)
    }

    /* a pool hands out elements, it doesn't grow them */
    unsafe fn grow_gfp(&self, _: NonNull<u8>, _: Layout, _: Layout, _: Flags) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    charges_itself_gfp!();
}

/// Charging its elements' tag, whatever it's asked to charge: what it gives
/// may be an element the reserve held.
unsafe impl<T: ?Sized, A: AllocGfp> Alloc for Mempool<T, A> {
    type Frees = A::Frees;
    charges_itself!();
}

impl<T: ?Sized, A: AllocGfp> Mempool<T, A> {
    fn free_reserve(&self) {
        if self.is_made() {
            let mut reserve = core::mem::take(&mut *self.reserve.lock());
            drain(self.backing(), &mut reserve, self.layout());
        }
    }
}

#[pinned_drop]
impl<T: ?Sized, A: AllocGfp> PinnedDrop for Mempool<T, A> {
    fn drop(self: Pin<&mut Self>) {
        self.free_reserve()
    }
}
