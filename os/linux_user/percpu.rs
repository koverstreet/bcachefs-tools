// SPDX-License-Identifier: GPL-2.0

//! Per-CPU data in the structs C allocates it in - a `T __percpu *` field -
//! typed and operated on from Rust. The kernel has no per-CPU operations for
//! Rust (as of 7.3 a posted series is x86_64 only, and userspace has none), so
//! these are ours: C's operations, with C's contract.
//!
//! Per-CPU data is of two kinds, which want different things:
//!
//! - Counters - counters.now, io_done, ca->usage, capacity.pcpu's usage and
//!   online_reserved: added to on whatever CPU the adder is on, from any
//!   context, and only read as the sum over every CPU. Each CPU's copy is a
//!   signed delta - a reservation taken on one CPU is put on another - so the
//!   adds wrap, and a sum is exact only with the adders excluded: one that
//!   races them can come out negative. Counters says how a T sums - wrapping,
//!   and clamped for racing reads - field by field for a struct, by
//!   #[derive(Counters)]. A sum reads each CPU's copy a counter at a time:
//!   a volatile read of a whole struct is a register spilled per word.
//!
//! - Slots a CPU owns - capacity.pcpu's reservation caches, a cache of a
//!   freed object: changed by their own CPU, by a read-modify-write or an
//!   xchg or cmpxchg, and at most reset by another. A slot is a Volatile:
//!   every access a relaxed atomic, so another CPU's reset is a store like
//!   any other - each_cpu() reaches every CPU's - and one racing this CPU's
//!   read-modify-write may be lost, which is what a slot is for. A struct of
//!   slots is CpuShared: every part another CPU writes a Volatile, or
//!   Opaque - a local_lock_t, which its CPU's lockers change.
//!
//! The types:
//!
//! - PerCpu<T> is the field. alloc() - or C - allocates it at init, and it's
//!   freed as it drops, or by free(); between, it's live for every possible CPU,
//!   which every operation takes as given, as C's do. Not Copy: nothing holds
//!   it past its struct.
//! - PerCpuRef<'a, T> borrows it, or a part of it - at(i), percpu_field!() -
//!   as every CPU's copy: sum() over all of them; read(), add(), set(),
//!   xchg() and cmpxchg() on this CPU's, each one operation.
//! - CpuCopy<'a, T> is one CPU's, from cpus(), read volatile: to sum part of
//!   a T - percpu_field!() of each - in one sweep over the CPUs, where a sum
//!   of each part would be a sweep apiece.
//! - ThisCpu<'g, T> is this CPU's copy, while a Pinned guard keeps it this
//!   CPU: a place, as util/projections.rs's are, or add() of a delta to a
//!   struct of counters; a slot's, its Volatile. Pinned is a CpuGuard -
//!   preemption off - an IrqGuard, interrupts off, or a LocalLockGuard,
//!   this CPU's local_lock_t held.
//!
//!   Nothing preempts a task here, and an endio runs only in a sleep: a guard
//!   keeps the rest of this CPU out because its task doesn't sleep while it
//!   lives - preempt_count, which might_sleep() checks in a debug build.
//!
//! What's atomic is C's contract and no more: a this_cpu operation is whole
//! against this CPU - its interrupts and preemption - not against another CPU
//! writing the same copy. arm64's happen to be, x86's aren't, so nothing may
//! lean on it. ThisCpu's read-modify-write is a load and a store, as C's
//! under preempt_disable() are: an interrupt adding to the same copy between
//! them is lost, so a counter interrupts add to goes through PerCpuRef::add().
//! And it's whole against this CPU's other tasks only as far as the guard
//! keeps them out: a CpuGuard keeps them all out.
//! Another CPU's copy is only read volatile, never through a reference: it
//! may be being written.
//!
//! But a T only its own CPU ever touches - a cache, under an IrqGuard - is
//! had by reference, as_mut(), unsafely: this CPU's while the guard keeps out
//! the rest of this CPU, and each CPU's, CpuCopy's, at teardown.
//!
//! A per-CPU pointer isn't an address - here it's an offset into a CPU's
//! chunk - so nothing projects through one: a field's offset is taken in a T
//! on the stack, and a CPU's copy is found by its CPU's chunk.
//!
//! A PerCpuWord - u32 or u64 - has three: read, add, cmpxchg. xchg is a
//! cmpxchg loop over them, as x86's C is. A DoubleWord - two u64s - has
//! cmpxchg_double(), this_cpu_cmpxchg128(): its words read one at a time.

use core::cell::Cell;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::mem::{align_of, size_of, ManuallyDrop, MaybeUninit};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::c;
use super::sched::{possible_cpus, smp_processor_id, PreemptOff};
use crate::locking::{ByteLock, Locked, MemallocFlags};
use crate::util::alloc::{init_at, AllocError};
use std::sync::OnceLock;
use crate::util::ffi::Opaque;
use crate::util::vstructs::Plain;
use crate::util::projections::{FakePlaceRef, FakePlaceWrite, FakePlaceRead, Volatile};

/// Don't assume that we have real percpu variables available in userspace.
pub const SIX_PERCPU_READERS: bool = false;

/// Nothing moves a kthread between CPUs here: it runs on its executor's.
pub fn migrate_disable() {}

pub fn migrate_enable() {}

pub fn raw_smp_processor_id() -> u32 {
    super::sched::smp_processor_id()
}

// ── The per-CPU areas: a chunk per CPU ──────────────────────────────────

/*
 * A percpu pointer is an offset into a chunk, and resolves to that offset in
 * whichever CPU's chunk is wanted - which is also how the kernel does it, see
 * __addr_to_pcpu_ptr() in mm/percpu.c. Offset 0 is never handed out: a null
 * PerCpu is an unallocated one.
 *
 * The chunks are one mapping, CPU c's at c * CHUNK_SIZE, made at the first
 * use of any: the CPUs are fixed at startup, so every chunk is there from the
 * start. A CPU is an executor's - this CPU is smp_processor_id() - so a
 * percpu access off an executor, from an OS thread, is a bug, and panics.
 * Nothing is unmapped, at exit either - exit() runs destructors while the
 * executors are still running and may still touch percpu memory, and the
 * process's memory goes away with it anyway.
 *
 * The allocator is bump + freelist. Allocations return zeroed memory across
 * all chunks.
 */

const GRAIN: usize = 8;

/*
 * Address space per chunk, not memory: chunks are NORESERVE anonymous
 * mappings, so pages materialize only as allocations touch them. Sized for the
 * largest consumer - gc's accounting table allocates a percpu counter set per
 * accounting key, and a large filesystem with many snapshots has hundreds of
 * thousands of those.
 *
 * On 64 bit we can be generous - but a 32 bit process has ~3G of address space
 * to share between every CPU's chunk and everything else, so it gets a much
 * smaller reservation.
 */
const CHUNK_SIZE: usize = if size_of::<usize>() > 4 { 256 << 20 } else { 8 << 20 };

thread_local! {
    static MY_CHUNK: Cell<*mut u8> = const { Cell::new(ptr::null_mut()) };
}

struct FreeRun {
    off:  usize,
    size: usize,
}

struct State {
    free_runs:     Vec<FreeRun>,
    dynamic_used:  usize,
    /*
     * Map from grain index to allocation size in grains, so free_percpu()
     * doesn't need a size argument.
     *
     * Grown to cover dynamic_used rather than sized to the whole arena: the
     * bump allocator only moves forward, and free_percpu() only ever looks up
     * a grain that was allocated, so nothing above the high water mark is ever
     * read.
     */
    size_at_grain: Vec<u32>,
}

static STATE: Locked<ByteLock, State> = Locked::new_const(State {
    free_runs:     Vec::new(),
    dynamic_used:  GRAIN,
    size_at_grain: Vec::new(),
}, ());

fn chunk(cpu: u32) -> *mut u8 {
    static BASE: OnceLock<usize> = OnceLock::new();

    let base = *BASE.get_or_init(|| {
        let nr = possible_cpus().iter().max().map_or(0, |&max| max as usize + 1);
        let size = nr.checked_mul(CHUNK_SIZE).expect("percpu: chunks for every CPU overflow the address space");

        /* Address space, not memory - pages fault in as they're touched: */
        use rustix::mm::{mmap_anonymous, MapFlags, ProtFlags};
        match unsafe {
            mmap_anonymous(ptr::null_mut(), size, ProtFlags::READ | ProtFlags::WRITE,
                           MapFlags::PRIVATE | MapFlags::NORESERVE)
        } {
            Ok(p) => p.expose_provenance(),
            Err(e) => {
                eprintln!("percpu: error mapping {nr} CPUs' chunks: {}", std::io::Error::from(e));
                std::process::abort();
            }
        }
    });
    ptr::with_exposed_provenance_mut::<u8>(base).wrapping_add(cpu as usize * CHUNK_SIZE)
}

fn chunks() -> impl Iterator<Item = *mut u8> {
    possible_cpus().iter().map(|&cpu| chunk(cpu))
}

#[inline(always)]
fn per_cpu_ptr<T>(pcp: *const T, chunk: *mut u8) -> *mut T {
    chunk.wrapping_add(pcp.addr()).cast()
}

#[inline(always)]
fn my_chunk() -> *mut u8 {
    let chunk = MY_CHUNK.get();
    if chunk.is_null() {
        return my_chunk_first();
    }
    chunk
}

#[cold]
#[inline(never)]
fn my_chunk_first() -> *mut u8 {
    let chunk = chunk(smp_processor_id());
    MY_CHUNK.set(chunk);
    chunk
}

#[inline(always)]
fn this_cpu<T>(pcp: *const T) -> *mut T {
    per_cpu_ptr(pcp, my_chunk())
}

unsafe fn this_cpu_ptr<T>(pcp: *mut T, _g: &impl Pinned) -> *mut T {
    this_cpu(pcp)
}

impl State {
    fn dynamic_alloc(&mut self, size: usize) -> Option<usize> {
        if let Some(i) = self.free_runs.iter().position(|run| run.size >= size) {
            let run = &mut self.free_runs[i];
            let off = run.off;
            if run.size > size {
                run.off  += size;
                run.size -= size;
            } else {
                self.free_runs.remove(i);
            }
            return Some(off);
        }

        if self.dynamic_used + size > CHUNK_SIZE {
            return None;
        }

        let off = self.dynamic_used;
        self.dynamic_used += size;
        self.size_at_grain.resize(self.dynamic_used / GRAIN, 0);
        Some(off)
    }
}

fn alloc_percpu(size: usize, align: usize) -> *mut c_void {
    /*
     * Zero has no grain to record a size in: the free list would match the
     * first run without consuming anything and hand the same offset out
     * again. No caller wants a zero sized percpu variable anyway.
     */
    assert!(size != 0);
    /* Honored implicitly: all offsets are grain-aligned */
    assert!(align <= GRAIN);
    let size = size.next_multiple_of(GRAIN);

    let mut s = STATE.lock();

    let Some(off) = s.dynamic_alloc(size) else {
        eprintln!("alloc_percpu: dynamic arena exhausted (used {}, requested {size}, max {CHUNK_SIZE})",
                  s.dynamic_used);
        return ptr::null_mut();
    };

    s.size_at_grain[off / GRAIN] = (size / GRAIN) as u32;

    /* Zero across all chunks: covers reuse from the free list */
    let p = ptr::without_provenance_mut::<u8>(off);
    for chunk in chunks() {
        unsafe { per_cpu_ptr(p, chunk).write_bytes(0, size) };
    }
    p.cast()
}

/// A PerCpu's into_raw(), freed.
///
/// # Safety
/// Nothing uses @p after, on any CPU.
pub unsafe fn free_percpu(p: *mut c_void) {
    if p.is_null() {
        return;
    }

    let off = p.addr();
    let mut s = STATE.lock();

    /*
     * Everything else is a caller bug: a pointer from somewhere other than
     * alloc_percpu(), or a double free. Returning quietly turns any of those
     * into an arena slot that is never reused and never reported - so say so
     * instead.
     */
    let size = match s.size_at_grain.get_mut(off / GRAIN) {
        Some(size) if *size != 0 && off % GRAIN == 0 => core::mem::take(size) as usize * GRAIN,
        _ => panic!("free_percpu: {p:p} isn't allocated"),
    };

    s.free_runs.push(FreeRun { off, size });
}

// ── The operations ───────────────────────────────────────────────────────

/// A word per-CPU data is operated on in: u32 or u64. Its operations are
/// this CPU's copy's; xchg is a cmpxchg loop over them, as C's is. Each is
/// C's this_cpu_*() of a Self, for a @pcp - the callers' to keep - to a
/// per-CPU Self, allocated for every possible CPU and live.
pub trait PerCpuWord: Copy + Eq {
    unsafe fn this_cpu_read(pcp: *mut Self) -> Self;
    unsafe fn this_cpu_add(pcp: *mut Self, val: Self);
    unsafe fn this_cpu_cmpxchg(pcp: *mut Self, old: Self, new: Self) -> Self;
}

macro_rules! per_cpu_word {
    ($($t:ty, $a:ty);*) => { $(
        impl PerCpuWord for $t {
            #[inline(always)]
            unsafe fn this_cpu_read(pcp: *mut $t) -> $t {
                unsafe { <$a>::from_ptr(this_cpu(pcp)) }.load(Ordering::Relaxed)
            }

            #[inline(always)]
            unsafe fn this_cpu_add(pcp: *mut $t, val: $t) {
                let v = unsafe { <$a>::from_ptr(this_cpu(pcp)) };
                v.store(v.load(Ordering::Relaxed).wrapping_add(val), Ordering::Relaxed);
            }

            #[inline(always)]
            unsafe fn this_cpu_cmpxchg(pcp: *mut $t, old: $t, new: $t) -> $t {
                let v = unsafe { <$a>::from_ptr(this_cpu(pcp)) };
                let prev = v.load(Ordering::Relaxed);
                if prev == old {
                    v.store(new, Ordering::Relaxed);
                }
                prev
            }
        }
    )* };
}
per_cpu_word!(u32, AtomicU32; u64, AtomicU64; usize, AtomicUsize);

/// Two words, exchanged together - this_cpu_cmpxchg128() - and read one at a
/// time, as u64s. Not aligned to 16, as the kernel's is: nothing here takes
/// both in one instruction, and the allocator's grain is 8.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, ::pin_init::Zeroable)]
pub struct DoubleWord {
    pub lo: u64,
    pub hi: u64,
}

/// The task held to this CPU while it lives: for this CPU's copy, which
/// is the copy of whatever CPU the task is on.
///
/// # Safety
/// While a value lives the task doesn't migrate. Not Send or Sync: it's
/// this CPU's.
pub unsafe trait Pinned {}

/// Preemption off while it lives, and a NORECLAIM scope. Not Send or Sync:
/// it's this CPU's.
pub struct CpuGuard {
    _noreclaim: MemallocFlags,
    _preempt:   PreemptOff,
}

unsafe impl Pinned for CpuGuard {}

impl CpuGuard {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        CpuGuard { _noreclaim: MemallocFlags::noreclaim(), _preempt: PreemptOff::new() }
    }
}

/// This CPU's interrupts off while it lives, as local_irq_save(), and a
/// NORECLAIM scope: for a slot interrupt handlers change too - a read bio's
/// completion - which a CpuGuard's ThisCpu would race. There are no
/// interrupts here. Not Send or Sync: it's this CPU's.
pub struct IrqGuard {
    _noreclaim: MemallocFlags,
    _preempt:   PreemptOff,
}

unsafe impl Pinned for IrqGuard {}

impl IrqGuard {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        IrqGuard { _noreclaim: MemallocFlags::noreclaim(), _preempt: PreemptOff::new() }
    }
}

/// This CPU's copy of a per-CPU local_lock_t, held: local_lock_irqsave(),
/// from PerCpuRef::lock_irqsave(). It pins the task and keeps out this CPU's
/// interrupts and other takers: interrupts off - or on PREEMPT_RT, a sleeping
/// lock with migration off, so what it guards may take sleeping locks. A
/// ThisCpu under it is whole only for what the lock guards.
pub struct LocalLockGuard<'a> {
    _noreclaim: MemallocFlags,
    _preempt:   PreemptOff,
    _p:         PhantomData<(&'a c::local_lock_t, *const ())>,
}

unsafe impl Pinned for LocalLockGuard<'_> {}

// ── PerCpu, and its copies ───────────────────────────────────────────────

/// C's `T __percpu *`: see the top of the file.
#[repr(transparent)]
pub struct PerCpu<T>(*mut T);

// Null: not yet allocated, as C's init finds it.
unsafe impl<T> ::pin_init::Zeroable for PerCpu<T> {}

unsafe impl<T: Send> Sync for PerCpu<T> {}
unsafe impl<T: Send> Send for PerCpu<T> {}

impl<T> Drop for PerCpu<T> {
    fn drop(&mut self) {
        self.free()
    }
}

/// A PerCpu, or a part of one, for as long as it's borrowed.
pub struct PerCpuRef<'a, T>(*mut T, PhantomData<&'a PerCpu<T>>);

impl<T> Clone for PerCpuRef<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for PerCpuRef<'_, T> {}

impl<T: ::pin_init::Zeroable> PerCpu<T> {
    /// Every possible CPU's copy, zeroed: alloc_percpu().
    pub fn alloc() -> Result<Self, AllocError> {
        Self::alloc_gfp(crate::util::alloc::Flags::empty())
    }

    /// alloc(), allocating with @gfp: alloc_percpu_gfp().
    pub fn alloc_gfp(_gfp: crate::util::alloc::Flags) -> Result<Self, AllocError> {
        let p = alloc_percpu(size_of::<T>(), align_of::<T>());
        if p.is_null() { Err(AllocError) } else { Ok(PerCpu(p.cast())) }
    }

    /// alloc(), as a field's initializer.
    pub fn init() -> impl ::pin_init::Init<Self, AllocError> {
        // SAFETY: the slot written, or nothing done
        unsafe {
            ::pin_init::init_from_closure(|slot: *mut Self| {
                slot.write(Self::alloc()?);
                Ok(())
            })
        }
    }
}


impl<T> PerCpu<T> {
    /// Every possible CPU's copy, made by @init(cpu).
    ///
    /// # Safety
    /// @init, and what it borrows, live until the PerCpu is freed, and it may
    /// be run on any CPU till then.
    pub unsafe fn alloc_with<I: ::pin_init::PinInit<T, core::convert::Infallible>>(init: impl Fn(u32) -> I)
        -> Result<Self, AllocError>
    {
        let p = PerCpu::<MaybeUninit<T>>::alloc()?.into_raw().cast::<T>();
        for &cpu in possible_cpus() {
            let Ok(()) = unsafe { init_at(init(cpu), per_cpu_ptr(p, chunk(cpu))) };
        }
        Ok(PerCpu(p))
    }
}

/// @n u64 counters, percpu, of a length known only when they're allocated:
/// freed when dropped.
pub struct PerCpuU64s {
    p: NonNull<u64>,
    n: usize,
}

unsafe impl Sync for PerCpuU64s {}

impl PerCpuU64s {
    pub fn new(n: usize) -> Result<Self, AllocError> {
        let p = alloc_percpu(n * size_of::<u64>(), align_of::<u64>());
        Ok(Self { p: NonNull::new(p.cast()).ok_or(AllocError)?, n })
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn iter(&self) -> impl Iterator<Item = PerCpuRef<'_, u64>> + '_ {
        (0..self.n).map(move |i| unsafe { PerCpuRef::from_raw(self.p.as_ptr().add(i)) })
    }

    /// Each counter set to @v's, zero past its end: through &mut, so no add
    /// races it.
    pub fn set(&mut self, v: &[u64]) {
        for (i, c) in self.iter().enumerate() {
            c.set(v.get(i).copied().unwrap_or(0));
        }
    }
}

impl Drop for PerCpuU64s {
    fn drop(&mut self) {
        unsafe { free_percpu(self.p.as_ptr().cast()) }
    }
}

impl<T> PerCpu<T> {
    /// Whether it's been allocated - and not freed.
    pub fn allocated(&self) -> bool {
        !self.0.is_null()
    }

    /// Its pointer, for a `T __percpu *` to own: freed with free_percpu().
    pub fn into_raw(self) -> *mut T {
        ManuallyDrop::new(self).0
    }

    /// An into_raw()'s pointer, owned again.
    ///
    /// # Safety
    /// @p is into_raw()'s, given up to this.
    pub unsafe fn from_raw(p: *mut T) -> Self {
        PerCpu(p)
    }

    /// Each CPU's copy dropped, then free_percpu(): unallocated after, as
    /// before alloc().
    pub fn free(&mut self) {
        if core::mem::needs_drop::<T>() && self.allocated() {
            for cpu in self.get().cpus() {
                unsafe { core::ptr::drop_in_place(cpu.as_ptr().cast_mut()) };
            }
        }
        unsafe { free_percpu(self.0.cast()) };
        self.0 = core::ptr::null_mut();
    }

    pub fn get(&self) -> PerCpuRef<'_, T> {
        PerCpuRef(self.0, PhantomData)
    }

    pub fn this_cpu<'g>(&'g self, g: &'g impl Pinned) -> ThisCpu<'g, T> {
        self.get().this_cpu(g)
    }
}

impl<T, const N: usize> PerCpu<[T; N]> {
    pub fn at(&self, i: usize) -> PerCpuRef<'_, T> {
        self.get().at(i)
    }
}

/// How far into a @T the field @f projects to is: in a T on the stack, never
/// read.
fn field_offset<T, U>(f: impl FnOnce(*const T) -> *const U) -> usize {
    let t = MaybeUninit::<T>::uninit();
    f(t.as_ptr()) as usize - t.as_ptr() as usize
}

/// A field of a PerCpuRef or ThisCpu: percpu_field!(c.capacity.pcpu.get(),
/// online_reserved[slot]).
#[macro_export]
macro_rules! percpu_field {
    ($p:expr, $($f:tt)+) => {{
        let p = $p;
        // SAFETY: a field of *t, projected without reading it
        unsafe { p.field(|t| ::core::ptr::addr_of!((*t).$($f)+)) }
    }};
}

impl<'a, T> PerCpuRef<'a, T> {
    /// A C `T __percpu *` that isn't a PerCpu: a table's entry's counters.
    ///
    /// # Safety
    /// @p is a percpu allocation of a @T, live for 'a.
    pub unsafe fn from_raw(p: *mut T) -> Self {
        PerCpuRef(p, PhantomData)
    }

    /// percpu_field!()'s.
    ///
    /// # Safety
    /// @f only projects @t to a field of it, reading nothing.
    pub unsafe fn field<U>(self, f: impl FnOnce(*const T) -> *const U) -> PerCpuRef<'a, U> {
        PerCpuRef(self.0.wrapping_byte_add(field_offset(f)).cast(), PhantomData)
    }

    /// Each possible CPU's copy.
    #[inline]
    pub fn cpus(self) -> impl Iterator<Item = CpuCopy<'a, T>> {
        chunks().map(move |chunk| CpuCopy(per_cpu_ptr(self.0, chunk), PhantomData))
    }

    pub fn this_cpu<'g>(self, g: &'g impl Pinned) -> ThisCpu<'g, T>
        where 'a: 'g
    {
        ThisCpu(unsafe { this_cpu_ptr(self.0, g) }, PhantomData)
    }

    /// Every CPU's copy zeroed: as set()'s, an add racing it may or may not
    /// count - and any bytes are a T, so what it races leaves one.
    pub fn zero(self) where T: Default + Plain {
        for cpu in self.cpus() {
            unsafe { cpu.0.cast_mut().write_volatile(T::default()) };
        }
    }
}

// SAFETY: a zeroed local_lock_t is a valid uninitialized one, as in C's
// alloc_percpu()'d struct; init() below initializes it
unsafe impl ::pin_init::Zeroable for Opaque<c::local_lock_t> {}

impl<'a> PerCpuRef<'a, Opaque<c::local_lock_t>> {
    /// Each CPU's initialized: local_lock_init(), before any takes it -
    /// nothing to it here.
    pub fn init(self) {}

    /// This CPU's, taken: local_lock_irqsave().
    pub fn lock_irqsave(self) -> LocalLockGuard<'a> {
        LocalLockGuard { _noreclaim: MemallocFlags::noreclaim(), _preempt: PreemptOff::new(), _p: PhantomData }
    }
}

impl<'a, T, const N: usize> PerCpuRef<'a, [T; N]> {
    pub fn at(self, i: usize) -> PerCpuRef<'a, T> {
        assert!(i < N);
        PerCpuRef(self.0.cast::<T>().wrapping_add(i), PhantomData)
    }
}

impl<T: Counters> PerCpu<T> {
    pub fn sum(&self) -> T {
        self.get().sum()
    }

    pub fn sum_nonnegative(&self) -> T {
        self.get().sum_nonnegative()
    }

    pub fn sum_nonnegative_into(&self, out: &mut T) {
        self.get().sum_nonnegative_into(out)
    }
}

/// The _into()s are for a big T: returned, it's built in a local and copied
/// out - neither rustc nor LLVM builds it in the caller's place.
impl<T: Counters> PerCpuRef<'_, T> {
    /// Exact only with the adders excluded.
    pub fn sum(&self) -> T {
        let mut sum = ::pin_init::zeroed();
        self.sum_into(&mut sum);
        sum
    }

    pub fn sum_into(&self, out: &mut T) {
        *out = ::pin_init::zeroed();
        self.cpus().for_each(|c| out.add_cpu(c));
    }

    /// For a read that races the adds.
    pub fn sum_nonnegative(&self) -> T {
        let mut sum = ::pin_init::zeroed();
        self.sum_nonnegative_into(&mut sum);
        sum
    }

    pub fn sum_nonnegative_into(&self, out: &mut T) {
        self.sum_into(out);
        out.clamp_nonnegative();
    }
}

impl PerCpuRef<'_, DoubleWord> {
    /// This CPU's to @new if it's @old, both words at once: Some(whether it
    /// was). A CPU's copy is only its executor's, as the words' cmpxchg()
    /// has it.
    pub fn cmpxchg_double(&self, old: DoubleWord, new: DoubleWord) -> Option<bool> {
        let p = this_cpu(self.0);
        let (lo, hi) = unsafe { (AtomicU64::from_ptr(&raw mut (*p).lo), AtomicU64::from_ptr(&raw mut (*p).hi)) };
        if lo.load(Ordering::Relaxed) != old.lo || hi.load(Ordering::Relaxed) != old.hi {
            return Some(false);
        }
        lo.store(new.lo, Ordering::Relaxed);
        hi.store(new.hi, Ordering::Relaxed);
        Some(true)
    }
}

impl<T: PerCpuWord + From<u8>> PerCpuRef<'_, T> {
    /// This CPU's, or the one the task was just on: for a cmpxchg() to start
    /// from, which fails unless it's this CPU's value now.
    #[inline(always)]
    pub fn read(&self) -> T {
        unsafe { T::this_cpu_read(self.0) }
    }

    /// A subtraction is the add of its wrapping_neg().
    #[inline(always)]
    pub fn add(&self, v: T) {
        unsafe { T::this_cpu_add(self.0, v) }
    }

    /// This CPU's to @v, every other's to 0. An add racing it may or may not
    /// count: whether that matters is up to what the variable is for - or
    /// there are no adders yet.
    pub fn set(&self, v: T) {
        for chunk in chunks() {
            // SAFETY: a live CPU's copy; another CPU's, written as read
            unsafe { core::ptr::write_volatile(per_cpu_ptr(self.0, chunk), T::from(0)) };
        }
        self.xchg(v);
    }

    #[inline(always)]
    pub fn xchg(&self, v: T) -> T {
        let mut old = self.read();
        loop {
            match self.cmpxchg(old, v) {
                Ok(old) => return old,
                Err(cur) => old = cur,
            }
        }
    }

    /// Err(what it was), if it wasn't @old.
    #[inline(always)]
    pub fn cmpxchg(&self, old: T, new: T) -> Result<T, T> {
        match unsafe { T::this_cpu_cmpxchg(self.0, old, new) } {
            v if v == old => Ok(v),
            v             => Err(v),
        }
    }
}

/// A per-CPU T any CPU may hold a shared reference to: every part another
/// CPU writes atomic - a Volatile - or behind an UnsafeCell - Opaque.
///
/// # Safety
/// A &T races nothing another CPU does to its copy.
pub unsafe trait CpuShared {}

// SAFETY: every access atomic
unsafe impl<T> CpuShared for Volatile<T> {}
// SAFETY: each element's
unsafe impl<T: CpuShared, const N: usize> CpuShared for [T; N] {}
// SAFETY: an UnsafeCell's
unsafe impl<T> CpuShared for Opaque<T> {}

impl<'a, T: CpuShared> PerCpuRef<'a, T> {
    /// Each possible CPU's copy: slots, anyone's to load and store.
    pub fn each_cpu(self) -> impl Iterator<Item = &'a T> {
        // SAFETY: a live CPU's copy, for 'a; CpuShared, so a shared
        // reference races nothing
        chunks().map(move |chunk| unsafe { &*per_cpu_ptr(self.0, chunk) })
    }

    /// This CPU's copy - or by the time it's used, the one this was on:
    /// raw_cpu_ptr(), for a copy any CPU may use.
    pub fn raw_this_cpu(self) -> &'a T {
        let g = CpuGuard::new();
        // SAFETY: as each_cpu()'s, of the CPU @g pinned us to
        unsafe { &*this_cpu_ptr(self.0, &g) }
    }
}

impl<'a> PerCpuRef<'a, Volatile<u64>> {
    /// The slot as a word: its read() and cmpxchg(), this CPU's.
    pub fn word(self) -> PerCpuRef<'a, u64> {
        // Volatile<u64> is laid out as a u64 (repr(transparent))
        PerCpuRef(self.0.cast(), PhantomData)
    }
}

/// One CPU's copy, from PerCpuRef::cpus(): see the top of the file.
pub struct CpuCopy<'a, T>(*const T, PhantomData<&'a PerCpu<T>>);

impl<T> Clone for CpuCopy<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for CpuCopy<'_, T> {}

impl<'a, T> CpuCopy<'a, T> {
    /// percpu_field!()'s.
    ///
    /// # Safety
    /// @f only projects @t to a field of it, reading nothing.
    #[inline]
    pub unsafe fn field<U>(self, f: impl FnOnce(*const T) -> *const U) -> CpuCopy<'a, U> {
        CpuCopy(self.0.wrapping_byte_add(field_offset(f)).cast(), PhantomData)
    }

    /// Its CPU's copy, as a pointer: for its owner to initialize, or tear
    /// down.
    pub fn as_ptr(self) -> *const T {
        self.0
    }

    /// Its CPU's copy, by reference: for its owner while no CPU uses it - its
    /// teardown.
    ///
    /// # Safety
    /// Nothing else reaches it while 'a lasts, here or on any CPU.
    pub unsafe fn as_mut(self) -> &'a mut T {
        unsafe { &mut *self.0.cast_mut() }
    }
}

impl<T: Copy> CpuCopy<'_, T> {
    #[inline]
    pub fn get(&self) -> T {
        // SAFETY: a live CPU's copy, written as it's read
        unsafe { core::ptr::read_volatile(self.0) }
    }
}

impl<'a, T, const N: usize> CpuCopy<'a, [T; N]> {
    #[inline]
    pub fn at(self, i: usize) -> CpuCopy<'a, T> {
        assert!(i < N);
        CpuCopy(self.0.cast::<T>().wrapping_add(i), PhantomData)
    }
}

/// This CPU's copy, as a place: see the top of the file.
/// Not Send or Sync, as its guard isn't.
pub struct ThisCpu<'g, T>(*mut T, PhantomData<(&'g (), *const ())>);

impl<T> Clone for ThisCpu<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ThisCpu<'_, T> {}

impl<'g, T> ThisCpu<'g, T> {
    /// percpu_field!()'s.
    ///
    /// # Safety
    /// @f only projects @t to a field of it, reading nothing.
    pub unsafe fn field<U>(self, f: impl FnOnce(*const T) -> *const U) -> ThisCpu<'g, U> {
        ThisCpu(self.0.wrapping_byte_add(field_offset(f)).cast(), PhantomData)
    }

    /// This CPU's copy, by reference: for a T only its own CPU touches, which
    /// the guard keeps the rest of this CPU out of - an IrqGuard, for one
    /// interrupt handlers change.
    ///
    /// # Safety
    /// Nothing else reaches it while 'g lasts: no other CPU, nothing the guard
    /// lets in on this one, and no other ThisCpu of it.
    pub unsafe fn as_mut(self) -> &'g mut T {
        unsafe { &mut *self.0 }
    }
}

impl<'g, T: CpuShared> core::ops::Deref for ThisCpu<'g, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this CPU's copy, live while the guard is; CpuShared, so a
        // shared reference races nothing
        unsafe { &*self.0 }
    }
}

impl<'g, T, const N: usize> ThisCpu<'g, [T; N]> {
    pub fn at(self, i: usize) -> ThisCpu<'g, T> {
        assert!(i < N);
        ThisCpu(self.0.cast::<T>().wrapping_add(i), PhantomData)
    }
}

impl<T: Copy> ThisCpu<'_, T> {
    pub fn get(&self) -> T {
        unsafe { core::ptr::read_volatile(self.0) }
    }

    pub fn set(&self, v: T) {
        unsafe { core::ptr::write_volatile(self.0, v) }
    }

    /// As a place, to read-modify-write: `*x.place() += 1`.
    pub fn place(&self) -> FakePlaceRef<'_, Self> {
        FakePlaceWrite::place(self)
    }
}

impl<T: Counters> ThisCpu<'_, T> {
    /// Not atomic as a whole: a load and a store of the struct.
    pub fn add(&self, delta: T) {
        let mut v = self.get();
        v.wrapping_add_assign(&delta);
        self.set(v)
    }
}

impl<T: Copy> FakePlaceRead for ThisCpu<'_, T> {
    type Value = T;

    fn get(&self) -> T {
        ThisCpu::get(self)
    }
}

impl<T: Copy> FakePlaceWrite for ThisCpu<'_, T> {
    fn set(&self, v: T) {
        ThisCpu::set(self, v)
    }
}

// ── Counters ─────────────────────────────────────────────────────────────

/// How a counter, or a struct or array of them, sums: see the top of the
/// file. A struct gets it with #[derive(Counters)]. In place: a sum of big
/// structs isn't a stack of copies of them.
pub trait Counters: Copy + ::pin_init::Zeroable {
    fn wrapping_add_assign(&mut self, rhs: &Self);
    fn clamp_nonnegative(&mut self);
    /// @src, another CPU's copy, added a counter at a time.
    fn add_cpu(&mut self, src: CpuCopy<'_, Self>);
}

pub use cstruct_macros::Counters;

macro_rules! counters {
    ($($t:ty, $signed:ty);*) => { $(
        impl Counters for $t {
            #[inline]
            fn wrapping_add_assign(&mut self, rhs: &$t) {
                *self = self.wrapping_add(*rhs);
            }

            #[inline]
            fn clamp_nonnegative(&mut self) {
                *self = (*self as $signed).max(0) as $t;
            }

            #[inline]
            fn add_cpu(&mut self, src: CpuCopy<'_, $t>) {
                *self = self.wrapping_add(src.get());
            }
        }
    )* };
}
counters!(u32, i32; u64, i64);

impl<T: Counters, const N: usize> Counters for [T; N] {
    #[inline]
    fn wrapping_add_assign(&mut self, rhs: &Self) {
        self.iter_mut().zip(rhs).for_each(|(a, b)| a.wrapping_add_assign(b));
    }

    #[inline]
    fn clamp_nonnegative(&mut self) {
        self.iter_mut().for_each(Counters::clamp_nonnegative);
    }

    #[inline]
    fn add_cpu(&mut self, src: CpuCopy<'_, Self>) {
        self.iter_mut().enumerate().for_each(|(i, a)| a.add_cpu(src.at(i)));
    }
}
