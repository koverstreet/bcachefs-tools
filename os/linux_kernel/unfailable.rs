// SPDX-License-Identifier: GPL-2.0

//! Debug builds: allocations that can't fail, made without __GFP_IO - and
//! failing the ones that can.
//!
//! The page allocator retries an allocation until it has it if it may
//! reclaim, isn't NORETRY or RETRY_MAYFAIL, and isn't costly: order <=
//! PAGE_ALLOC_COSTLY_ORDER, or vmalloc's order-0 pages. Without __GFP_IO -
//! GFP_NOIO, or a PF_MEMALLOC_NOIO scope - reclaim writes nothing out, and
//! out_of_memory() kills nothing for an allocation without __GFP_FS: it
//! reports progress and the page allocator tries again, so the allocation
//! waits for memory to come from somewhere else. Where finishing a write is
//! the only way to free memory - swap on bcachefs - nothing else frees any:
//! each such allocation on that path is a livelock waiting for memory
//! pressure to set it off.
//!
//! With noio_unfailable_record on, they're counted by call stack, from the
//! allocator's caller, in debugfs's bcachefs/noio_unfailable. The table is
//! fixed and filled without locks, from inside the allocator: a stack claims
//! the first free slot of PROBES from where it hashes, or is counted dropped.
//!
//! The other side: fail_fast_alloc_ratio fails one in that many of those
//! that may fail - all but those, NOIO or not, and NOFAIL - so the fallback
//! behind each is seen to run.

use crate::c;
use crate::data_structures::array_vec::ArrayVec;
use crate::os::jump_label::StaticKeyFalse;
use crate::os::kernel::{random_u64_below, PAGE_SIZE};
use crate::os::sched::{current, memalloc_flags, PF_MEMALLOC_NOIO};
use crate::os::stacktrace::save_tsk;
use crate::util::alloc::AllocError;
use crate::util::hash::{hash_64, Fold};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

pub const FRAMES: usize = 16;
const SITES: usize = 1024;
const PROBES: usize = 16;

struct Site {
    hash:   AtomicU64,
    ready:  AtomicBool,
    count:  AtomicU64,
    frames: [AtomicUsize; FRAMES],
}

static TABLE: [Site; SITES] = [const {
    Site { hash: AtomicU64::new(0), ready: AtomicBool::new(false), count: AtomicU64::new(0),
           frames: [const { AtomicUsize::new(0) }; FRAMES] }
}; SITES];
static DROPPED: AtomicU64 = AtomicU64::new(0);

static RECORD: StaticKeyFalse = StaticKeyFalse::new();
crate::module_param_static_key!(noio_unfailable_record, RECORD,
                                "record allocations that can't fail under NOIO, for debugfs noio_unfailable");

crate::module_param! {
    pub(crate) static fail_fast_alloc_ratio: u32 = 0;
    perm = 0o644, desc = "fail one in this many allocations that may fail (0: none)";
}

/// Whether the page allocator retries an allocation of @size with @gfp until
/// it has it, NOFAIL aside - @vmalloc if it may be vmalloc's order-0 pages.
fn retries_forever(gfp: c::gfp_t, size: usize, vmalloc: bool) -> bool {
    gfp & c::__GFP_DIRECT_RECLAIM != 0 &&
        gfp & (c::__GFP_NORETRY | c::__GFP_RETRY_MAYFAIL) == 0 &&
        (vmalloc || size <= PAGE_SIZE << c::PAGE_ALLOC_COSTLY_ORDER)
}

/// An allocation of @size with @gfp - all but the kernel's NOIO scope, which
/// the page allocator applies itself - @vmalloc if it may be vmalloc's pages:
/// recorded if it can't fail under NOIO, failed by fail_fast_alloc_ratio if
/// it can.
#[inline]
pub fn pre_alloc_hook(gfp: c::gfp_t, size: usize, vmalloc: bool) -> Result<(), AllocError> {
    if gfp & c::__GFP_NOFAIL != 0 {
        return Ok(());
    }
    if retries_forever(gfp, size, vmalloc) {
        if crate::static_branch_unlikely!(RECORD) &&
           (gfp & c::__GFP_IO == 0 || memalloc_flags() & PF_MEMALLOC_NOIO != 0) {
            record();
        }
        return Ok(());
    }
    let ratio = fail_fast_alloc_ratio.get();
    if ratio != 0 && random_u64_below(ratio.into()) == 0 {
        return Err(AllocError);
    }
    Ok(())
}

#[inline(never)]
fn record() {
    let mut frames = [0usize; FRAMES];
    let n = unsafe { save_tsk(current(), frames.as_mut_ptr().cast(), FRAMES, 2) };
    let hash = Fold::of(&frames[..n]) | 1;
    let slot = hash_64(hash, SITES.ilog2()) as usize;

    for site in (slot..slot + PROBES).map(|i| &TABLE[i % SITES]) {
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

/// Each stack recorded, with how many allocations it made.
pub fn sites() -> impl Iterator<Item = (u64, ArrayVec<usize, FRAMES>)> {
    TABLE.iter().filter(|s| s.ready.load(Acquire)).map(|s| (
        s.count.load(Relaxed),
        s.frames.iter().map(|f| f.load(Relaxed)).take_while(|&f| f != 0).collect(),
    ))
}

/// Allocations whose stack found no free slot.
pub fn dropped() -> u64 {
    DROPPED.load(Relaxed)
}
