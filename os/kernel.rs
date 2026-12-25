// SPDX-License-Identifier: GPL-2.0

//! What of the kernel's API both ports have alike: each port's kernel.rs
//! brings it in beside its own.

use crate::c;
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{cond_resched, random_u64, PAGE_SIZE};

/// C's READ and WRITE, as indices: io_ref[], io_clock[]...
pub const READ:  usize = 0;
pub const WRITE: usize = 1;

pub const NSEC_PER_SEC: u64 = 1_000_000_000;
pub const NSEC_PER_MSEC: u64 = 1_000_000;

/// The bytes in a sector: block IO's unit.
pub const SECTOR_SIZE: u64 = c::SECTOR_SIZE as u64;
/// A block device's name, its NUL included: bdevname()'s buffer.
pub const BDEVNAME_SIZE: usize = c::BDEVNAME_SIZE as usize;

/// PAGE_SIZE, for byte positions.
pub const PAGE_BYTES: u64 = PAGE_SIZE as u64;
/// A page's sectors: PAGE_SECTORS, and its shift.
pub const PAGE_SECTORS_SHIFT: usize = PAGE_SIZE.trailing_zeros() as usize - 9;
pub const PAGE_SECTORS: u64 = 1 << PAGE_SECTORS_SHIFT;

/// C's unlikely(): @b, and the branch it decides is a slowpath to the
/// compiler - laid out of line, kept out of the fastpath's registers.
#[inline(always)]
pub fn unlikely(b: bool) -> bool {
    if b {
        cold_path();
    }
    b
}

/// C's likely(): @b, and the branch it decides against is the slowpath.
#[inline(always)]
pub fn likely(b: bool) -> bool {
    if !b {
        cold_path();
    }
    b
}

/// The path that reaches this is rarely taken: core::hint::cold_path(), which
/// is Rust 1.95 and our MSRV is below it. A call that survives MIR inlining,
/// so both backends see it: LLVM deletes the call and keeps the branch weights,
/// cg_clif marks the block cold.
#[cold]
#[inline(never)]
pub fn cold_path() {}

/// From here to where its path rejoins is moved out of line, into a function
/// of its own: the hot-cold splitter outlines what follows a cold call. It
/// sees calls, not branch weights, so cold_path() - whose call LLVM deletes -
/// doesn't do this; the fence, which emits nothing, is what it can't delete.
#[cold]
#[inline(never)]
pub fn outline_cold() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst)
}

/// C's prefetch(): a hint, which can't fault, whatever @p is. Into every
/// cache level - prefetcht0, arm64's pldl1keep: what we prefetch is used
/// soon, and maybe again, not streamed past - where the kernel's x86-64
/// prefetch() is prefetchnta, which skips L2, so a line pushed out of L1
/// before its use comes back from L3. Elsewhere, only arm64's is kept. asm!,
/// not _mm_prefetch(): that's an SSE target_feature fn, which the kernel's
/// soft-float target can't inline - it'd be a call.
#[inline(always)]
pub fn prefetch<T>(p: *const T) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("prefetcht0 [{}]", in(reg) p, options(nostack, readonly, preserves_flags))
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("prfm pldl1keep, [{}]", in(reg) p, options(nostack, readonly, preserves_flags))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = p;
}

/// __get_random_u32_below()'s algorithm, widened: the high half of
/// @ceil * random, rejecting the few that would bias it.
pub fn random_u64_below(ceil: u64) -> u64 {
    assert!(ceil > 0);
    let mut m = u128::from(ceil) * u128::from(random_u64());

    if (m as u64) < ceil {
        let bound = ceil.wrapping_neg() % ceil;
        while (m as u64) < bound {
            m = u128::from(ceil) * u128::from(random_u64());
        }
    }

    (m >> 64) as u64
}

/// C's _RET_IP_: the return address of the function it's expanded in, after
/// inlining - so a macro, not a function. 0 from a rustc before 1.97, which
/// hasn't core::intrinsics::return_address().
#[cfg(bch_return_address)]
#[macro_export]
macro_rules! ret_ip {
    () => { core::intrinsics::return_address() as crate::util::ffi::c_ulong };
}

#[cfg(not(bch_return_address))]
#[macro_export]
macro_rules! ret_ip {
    () => { 0 as crate::util::ffi::c_ulong };
}

/// race_fault(): dynamic_fault("bcachefs:race"), which no kernel we build
/// against has.
pub fn race_fault() -> bool {
    false
}

/// memcpy_u64s_small(): @src into @dst, as long, inline - a key's few u64s.
/// A loop, not copy_from_slice()'s memcpy(): Makefile.rust keeps LLVM from
/// making it one.
#[inline(always)]
pub fn copy_u64s_small(dst: &mut [u64], src: &[u64]) {
    assert_eq!(dst.len(), src.len(), "copying {} u64s into {}", src.len(), dst.len());

    for (d, s) in dst.iter_mut().zip(src) {
        *d = *s;
    }
}

/// For a slice big enough that sorting it would hog the CPU: it yields from
/// the comparisons, the one call of ours the sort makes.
pub fn sort_nonatomic<T>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> core::cmp::Ordering) {
    let mut n = 0u32;
    crate::data_structures::sort::heapsort_by(v, |a, b| {
        n = n.wrapping_add(1);
        if n % 4096 == 0 {
            cond_resched();
        }
        cmp(a, b)
    })
}

/// A byte position as the kernel takes it: a loff_t, past whose top - LLONG_MAX
/// - there's nothing, so u64::MAX is "to the end".
pub fn loff(pos: u64) -> c::loff_t {
    pos.min(i64::MAX as u64) as c::loff_t
}

/// A thread, as current_id() numbers it: equal to another only if it's the
/// same thread, while both live.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ThreadId(NonZeroUsize);

impl ThreadId {
    pub fn current() -> Self {
        Self(NonZeroUsize::new(super::current_id()).expect("a thread's id is an address"))
    }

    /// As a word, for what keeps one in a word: a waiter in a Done's.
    pub fn into_raw(self) -> NonZeroUsize {
        self.0
    }

    /// # Safety
    /// @raw is into_raw()'s.
    pub unsafe fn from_raw(raw: NonZeroUsize) -> Self {
        Self(raw)
    }

    pub(in crate::os) fn task(self) -> NonNull<crate::os::sched::Thread> {
        NonNull::with_exposed_provenance(self.0)
    }
}

/// A thread live for 'a: this one, one a ref is held on, or one read under
/// the RCU read lock from where it stored itself - a task is freed a grace
/// period after it's reaped. Not sent: what keeps it live is here.
#[derive(Clone, Copy)]
pub struct LiveThread<'a>(ThreadId, PhantomData<&'a *const ()>);

impl<'a> LiveThread<'a> {
    /// # Safety
    /// @t is live for 'a.
    pub unsafe fn new(t: ThreadId) -> Self {
        Self(t, PhantomData)
    }

    pub fn current() -> Self {
        Self(ThreadId::current(), PhantomData)
    }

    pub fn id(self) -> ThreadId {
        self.0
    }

    pub fn pid(self) -> i32 {
        unsafe { crate::os::sched::task_pid(self.0.task().as_ptr()) }
    }

    /// Its name, as the scheduler has it.
    pub fn comm(self) -> &'a core::ffi::CStr {
        unsafe { core::ffi::CStr::from_ptr(self.0.task().as_ref().comm.as_ptr().cast()) }
    }

    pub fn wake_up(self) {
        unsafe { c::wake_up_process(self.0.task().as_ptr()) };
    }

    /// A ref on it, live after it exits.
    pub fn get_ref(self) -> crate::os::sched::ThreadRef {
        unsafe { c::get_task_struct(self.0.task().as_ptr()) };
        crate::os::sched::ThreadRef(self.0.task())
    }
}

impl crate::os::sched::ThreadRef {
    pub fn live(&self) -> LiveThread<'_> {
        LiveThread(ThreadId(self.0.expose_provenance()), PhantomData)
    }
}

/// A thread, or none: whose a thing is - a lock's owner, a waiter's thread.
/// Set by its thread, or handed to it, so only that thread's is_current()
/// needs to see it; and cleared before that thread exits, so one read under
/// the RCU read lock is live in it.
#[derive(cstruct_macros::MaybeZeroable)]
pub struct AtomicThreadId(AtomicUsize);

impl AtomicThreadId {
    pub const fn none() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub fn get(&self) -> Option<ThreadId> {
        NonZeroUsize::new(self.0.load(Ordering::Relaxed)).map(ThreadId)
    }

    /// get(), live while @rcu is held.
    pub fn get_rcu<'a>(&self, _rcu: &'a crate::util::rcu::ReadGuard) -> Option<LiveThread<'a>> {
        self.get().map(|t| LiveThread(t, PhantomData))
    }

    pub fn is_current(&self) -> bool {
        self.get() == Some(ThreadId::current())
    }

    pub fn set_current(&self) {
        self.set(ThreadId::current())
    }

    pub fn set(&self, t: ThreadId) {
        self.0.store(t.0.get(), Ordering::Relaxed)
    }

    /// None again, after what this thread did with it: a thread that sees it
    /// none sees that.
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release)
    }

    /// This thread, if it's none or this thread already - false if another
    /// thread has it.
    pub fn try_take(&self) -> bool {
        let me = ThreadId::current().0.get();
        match self.0.compare_exchange(0, me, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_)    => true,
            Err(old) => old == me,
        }
    }
}

/// A capability, as the kernel's CAP_* - the values are ABI
/// (uapi/linux/capability.h). Defined here because userspace's capable()
/// ignores its argument, so it has no CAP_* constants to bind.
#[derive(Clone, Copy)]
#[repr(i32)]
pub enum Capability {
    Fowner = 3,
    SysAdmin = 21,
    SysResource = 24,
}
