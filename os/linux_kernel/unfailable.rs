// SPDX-License-Identifier: GPL-2.0

//! Debug builds: allocations that can't fail, made without __GFP_IO.
//!
//! Without __GFP_IO - GFP_NOIO, or a PF_MEMALLOC_NOIO scope - direct reclaim
//! writes nothing out, and out_of_memory() kills nothing for an allocation
//! without __GFP_FS: it reports progress, and the page allocator tries again.
//! An allocation it never fails - order <= PAGE_ALLOC_COSTLY_ORDER, or
//! vmalloc's order-0 pages, with direct reclaim and without __GFP_NORETRY,
//! __GFP_RETRY_MAYFAIL or __GFP_NOFAIL - then waits for memory to come from
//! somewhere else. Where finishing a write is the only way to free memory
//! (swap on bcachefs), nothing else frees any: each such allocation on that
//! path is a livelock waiting for memory pressure to set it off. They're kept
//! by call stack, with counts, for debugfs's bcachefs/noio_unfailable.
//!
//! And the other side: those that may fail - __GFP_NORETRY's - failed one in
//! fail_fast_alloc_ratio, so the reserve or wait behind each is seen to run.

use crate::c;
use crate::os::kernel::PAGE_SIZE;
use crate::os::sched::{current, memalloc_flags, PF_MEMALLOC_NOIO};
use crate::os::stacktrace::save_tsk;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

pub const SITES: usize = 1024;
pub const FRAMES: usize = 16;

struct Site {
    /* of its frames; 0 while the slot's free */
    hash:   AtomicU64,
    ready:  AtomicBool,
    count:  AtomicU64,
    frames: [AtomicUsize; FRAMES],
}

impl Site {
    const fn new() -> Self {
        Site { hash: AtomicU64::new(0), ready: AtomicBool::new(false), count: AtomicU64::new(0),
               frames: [const { AtomicUsize::new(0) }; FRAMES] }
    }
}

// Fixed, and filled without locks: it's filled from inside the allocator
static TABLE: [Site; SITES] = [const { Site::new() }; SITES];
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// An allocation with @gfp as the page allocator gets it, but for the task's
/// NOIO scope, which the page allocator applies itself; @vmalloc if it may
/// fall to vmalloc's order-0 pages, whatever its @size.
#[inline]
pub fn note(gfp: c::gfp_t, size: usize, vmalloc: bool) {
    let noio = gfp & c::__GFP_IO == 0 || memalloc_flags() & PF_MEMALLOC_NOIO != 0;
    let retries = gfp & (c::__GFP_NORETRY | c::__GFP_RETRY_MAYFAIL | c::__GFP_NOFAIL) == 0;
    let never_costly = vmalloc || size <= PAGE_SIZE << c::PAGE_ALLOC_COSTLY_ORDER;

    if gfp & c::__GFP_DIRECT_RECLAIM != 0 && noio && retries && never_costly {
        record();
    }
}

#[inline(never)]
fn record() {
    let mut frames = [0usize; FRAMES];
    // record() and note()'s caller, the allocator: what's left starts at its
    // caller - whoever asked for memory, or a wrapper of the allocator's, which
    // inlining may or may not have folded in
    let n = unsafe { save_tsk(current(), frames.as_mut_ptr().cast(), FRAMES, 2) };
    let hash = frames[..n].iter()
        .fold(0xcbf29ce484222325u64, |h, &f| (h ^ f as u64).wrapping_mul(0x100000001b3)) | 1;

    for i in 0..SITES {
        let site = &TABLE[(hash as usize).wrapping_add(i) % SITES];
        match site.hash.compare_exchange(0, hash, Relaxed, Relaxed) {
            Ok(_) => {
                for (f, &addr) in site.frames.iter().zip(&frames) {
                    f.store(addr, Relaxed);
                }
                site.ready.store(true, Release);
            }
            Err(h) if h == hash => {}
            Err(_) => continue,
        }
        site.count.fetch_add(1, Relaxed);
        return;
    }
    DROPPED.fetch_add(1, Relaxed);
}

crate::module_param! {
    /// One in this many allocations that may fail - __GFP_NORETRY's - fails
    /// as under memory pressure: what's behind each, a reserve or a wait, run.
    pub(crate) static fail_fast_alloc_ratio: u32 = 0;
    perm = 0o644, desc = "";
}

/// Whether to fail an allocation with @gfp, by fail_fast_alloc_ratio.
#[inline]
pub fn inject(gfp: c::gfp_t) -> bool {
    let ratio = fail_fast_alloc_ratio.get();
    ratio != 0 && gfp & c::__GFP_NORETRY != 0 && crate::os::kernel::random_u64_below(ratio.into()) == 0
}

/// Slot @i's stack and how many allocations it made, if it has one.
pub fn site(i: usize) -> Option<(u64, [usize; FRAMES])> {
    let site = &TABLE[i];
    if !site.ready.load(Acquire) {
        return None;
    }
    Some((site.count.load(Relaxed), core::array::from_fn(|j| site.frames[j].load(Relaxed))))
}

/// Allocations whose stack found no free slot.
pub fn dropped() -> u64 {
    DROPPED.load(Relaxed)
}
