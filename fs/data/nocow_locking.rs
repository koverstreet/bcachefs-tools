// SPDX-License-Identifier: GPL-2.0

//! Nocow locks. A nocow write overwrites data in place; a data update moving
//! that data meanwhile would copy what's being overwritten and point the
//! extent at the stale copy. So in-place writes lock their buckets for
//! update and data updates for copy: one kind shares a bucket, and excludes
//! the other.
//!
//! The table is fixed: BUCKET_NOCOW_LOCKS hash buckets of
//! NOCOW_LOCK_BUCKET_SIZE slots. A slot is a device bucket and a count -
//! positive for update holders, negative for copy - free at zero. Slots are
//! claimed and counts raised under the hash bucket's lock; release is an
//! atomic decrement, from anywhere - a write's endio - waking waiters at
//! zero.
//!
//! A key's buckets are locked in hash bucket order, so no two lockers each
//! wait on the other - except on a full hash bucket, where the locker drops
//! everything and waits for it to empty.
//!
//! An in-place write holds them by bucket, till each bio's endio; a data
//! update from init to exit.

use core::ops::Deref;

use crate::data_structures::sort::insertion_sort_by_key;
use crate::fs::{Dev, Fs};
use crate::btree::{bkey::{BkeySC, BkeyV}, iter::TransAttempt};
use crate::util::time_stats::TimeStat;
use crate::errcode::{Errcode, BchError};
use crate::alloc::buckets::{bucket_to_u64, u64_to_bucket};
use crate::data::ptrs::{BkeyVPtrs, Ptrs};
use crate::data::write::DevWriteRef;
use crate::sb::members::DevRef;
use crate::locking::{self, SpinLockIrq};
use crate::{new_lock, warn_on_once};
use crate::types::CacheAligned;
use crate::util::futex::EventCount;
use crate::util::hash::hash_64;
use crate::util::sleep::Sleep;
use crate::util::{Printbuf, ToText};
use crate::data_structures::array_vec::ArrayVec;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering::{AcqRel, Relaxed}};
use pin_init::{pin_data, pin_init, pinned_drop, PinInit};
use crate::format::{Bpos, BKEY_PTRS_MAX};

pub const BUCKET_NOCOW_LOCKS_BITS: u32 = 10;
pub const BUCKET_NOCOW_LOCKS: u32 = 1 << BUCKET_NOCOW_LOCKS_BITS;

pub const NOCOW_LOCK_BUCKET_SIZE: u32 = 6;

const NR_SLOTS: usize = NOCOW_LOCK_BUCKET_SIZE as usize;
const NR_BUCKETS: usize = BUCKET_NOCOW_LOCKS as usize;

/// A key's buckets: one per pointer, at most.
type Buckets = ArrayVec<u64, { BKEY_PTRS_MAX as usize }>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NocowKind {
    /// Held by a data update, while it copies the data out
    Copy,
    /// Held by an in-place write
    Update,
}

impl NocowKind {
    fn count(self) -> i32 {
        match self {
            NocowKind::Update => 1,
            NocowKind::Copy   => -1,
        }
    }
}

fn is_contended(e: &BchError) -> bool {
    e.matches(Errcode::nocow_trylock_contended)
}

// ── A hash bucket ────────────────────────────────────────────────────────

#[pin_data]
struct NocowLockBucket {
    _align: CacheAligned,
    /// Taken to claim a slot, or raise its count
    #[pin]
    lock:   locking::Locked<SpinLockIrq>,
    /// Each slot's device bucket, as bucket_to_u64(): meaningful while its
    /// count is nonzero. Read without the lock by unlock and is_locked(),
    /// which only look for a bucket they know is held
    b:      [AtomicU64; NR_SLOTS],
    l:      [AtomicI32; NR_SLOTS],
    wait:   EventCount,
}

impl NocowLockBucket {
    fn new() -> impl PinInit<Self> {
        pin_init!(Self {
            _align: CacheAligned::default(),
            lock <- new_lock!(()),
            b:      [const { AtomicU64::new(0) }; NR_SLOTS],
            l:      [const { AtomicI32::new(0) }; NR_SLOTS],
            wait:   EventCount::new(),
        })
    }

    fn empty(&self) -> bool {
        self.l.iter().all(|l| l.load(Relaxed) == 0)
    }

    fn slot(&self, dev_bucket: u64) -> Option<usize> {
        self.b.iter().position(|b| b.load(Relaxed) == dev_bucket)
    }

    /// nocow_trylock_contended if held the other way, or the count would
    /// overflow; nocow_trylock_bucket_full if there's no free slot.
    fn trylock(&self, fs: &Fs, dev_bucket: u64, kind: NocowKind) -> Result<(), BchError> {
        let v = kind.count();
        let _g = self.lock.lock();

        let i = match self.slot(dev_bucket) {
            Some(i) => {
                let held = self.l[i].load(Relaxed);
                if held.signum() == -v.signum() {
                    return fs.throw(Errcode::nocow_trylock_contended);
                }
                i
            }
            None => {
                let i = self.l.iter().position(|l| l.load(Relaxed) == 0)
                    .ok_or_else(|| fs.err(Errcode::nocow_trylock_bucket_full))?;
                self.b[i].store(dev_bucket, Relaxed);
                i
            }
        };

        if self.l[i].load(Relaxed).checked_add(v).is_none() {
            return fs.throw(Errcode::nocow_trylock_contended);
        }
        self.l[i].fetch_add(v, AcqRel);
        Ok(())
    }

    fn unlock(&self, dev_bucket: u64, kind: NocowKind) {
        let v = kind.count();
        let i = self.slot(dev_bucket)
            .unwrap_or_else(|| panic!("nocow unlock of bucket {dev_bucket:#x}, which isn't locked"));
        let left = self.l[i].fetch_sub(v, AcqRel) - v;

        assert!(left == 0 || left.signum() == v.signum(),
                "nocow unlock of bucket {dev_bucket:#x}, held the other way: {left}");
        if left == 0 {
            self.wait.wake();
        }
    }

    /// @cond is a trylock, so it's called once per wake and its result kept -
    /// unlike EventCount::wait_until(), which calls it again before sleeping.
    fn wait_until<T>(&self, trans: Option<&TransAttempt<'_>>, mut cond: impl FnMut() -> Option<T>) -> T {
        match trans {
            Some(t) => t.wait_until(&self.wait, cond),
            None    => loop {
                let seen = self.wait.snapshot();
                if let Some(v) = cond() {
                    return v;
                }
                let Ok(()) = self.wait.wait(seen, Sleep::UNINTERRUPTIBLE);
            },
        }
    }
}

// ── The table ────────────────────────────────────────────────────────────

#[pin_data(PinnedDrop)]
pub struct NocowLocks {
    #[pin]
    l: [NocowLockBucket; NR_BUCKETS],
}

impl NocowLocks {
    pub fn new() -> impl PinInit<Self> {
        pin_init!(Self { l <- pin_init::pin_init_array_from_fn(|_| NocowLockBucket::new()) })
    }

    fn bucket(&self, dev_bucket: u64) -> &NocowLockBucket {
        &self.l[hash_64(dev_bucket, BUCKET_NOCOW_LOCKS_BITS) as usize & (NR_BUCKETS - 1)]
    }

    pub fn is_locked(&self, bucket: Bpos) -> bool {
        let dev_bucket = bucket_to_u64(bucket);
        let l = self.bucket(dev_bucket);
        l.slot(dev_bucket).is_some_and(|i| l.l[i].load(Relaxed) != 0)
    }

    /// Releases one of a key's buckets alone, as an in-place write's bio does
    /// when it completes.
    pub fn unlock_bucket(&self, bucket: Bpos, kind: NocowKind) {
        let dev_bucket = bucket_to_u64(bucket);
        self.bucket(dev_bucket).unlock(dev_bucket, kind)
    }

    /// Locks all of @buckets, or none.
    pub fn trylock(&self, fs: &Fs, buckets: &[u64], kind: NocowKind) -> bool {
        for (n, &b) in buckets.iter().enumerate() {
            if self.bucket(b).trylock(fs, b, kind).is_err() {
                self.unlock(&buckets[..n], kind);
                return false;
            }
        }
        true
    }

    /// Locks @buckets, waiting if need be - with @trans, as a transaction
    /// waits, its btree locks dropped.
    pub fn lock(&self, fs: &Fs, trans: Option<&TransAttempt<'_>>, buckets: &[u64], kind: NocowKind) {
        if self.trylock(fs, buckets, kind) {
            return;
        }

        // in hash bucket order: we never wait holding what another waits for
        let mut order: ArrayVec<(u64, &NocowLockBucket), { BKEY_PTRS_MAX as usize }> =
            buckets.iter().map(|&b| (b, self.bucket(b))).collect();
        insertion_sort_by_key(&mut order, |&(_, l)| core::ptr::from_ref(l) as usize);
        warn_on_once!(order.len() > NR_SLOTS);

        'retake_all: loop {
            for (n, &(b, l)) in order.iter().enumerate() {
                let mut ret = l.trylock(fs, b, kind);
                if ret.is_ok() {
                    continue;
                }

                let _contended = fs.time(TimeStat::nocow_lock_contended).timer();
                if ret.as_ref().is_err_and(is_contended) {
                    ret = l.wait_until(trans, || {
                        let r = l.trylock(fs, b, kind);
                        (!r.as_ref().is_err_and(is_contended)).then_some(r)
                    });
                }
                if ret.is_ok() {
                    continue;
                }

                let e = ret.unwrap_err();
                assert!(e.matches(Errcode::nocow_trylock_bucket_full),
                        "nocow lock: unexpected error {e}");
                for &(b2, l2) in &order[..n] {
                    l2.unlock(b2, kind);
                }
                l.wait_until(trans, || l.empty().then_some(()));
                continue 'retake_all;
            }
            break;
        }
    }

    pub fn unlock(&self, buckets: &[u64], kind: NocowKind) {
        for &b in buckets {
            self.bucket(b).unlock(b, kind);
        }
    }
}

#[pinned_drop]
impl PinnedDrop for NocowLocks {
    fn drop(self: core::pin::Pin<&mut Self>) {
        for l in &self.l {
            assert!(l.empty(), "nocow locks still held as the filesystem goes");
        }
    }
}

impl ToText for NocowLocks {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        let mut nr_empty = 0;

        for l in &self.l {
            if l.empty() {
                nr_empty += 1;
                continue;
            }
            if nr_empty != 0 {
                write!(out, "({nr_empty} empty entries)\n");
            }
            nr_empty = 0;

            for (b, v) in l.b.iter().zip(&l.l) {
                let v = v.load(Relaxed);
                if v != 0 {
                    u64_to_bucket(b.load(Relaxed)).to_text(out);
                    write!(out, ": {} {} ", if v < 0 { "copy" } else { "update" }, v.unsigned_abs());
                }
            }
            out.newline();
        }

        if nr_empty != 0 {
            write!(out, "({nr_empty} empty entries)\n");
        }
    }
}

// ── A key's buckets ──────────────────────────────────────────────────────

/// The buckets of @k's pointers that @dev gives a device for, by pointer
/// index, added to @into; a pointer without one isn't locked.
fn add_buckets<'a>(into: &mut Buckets, fs: &Fs, k: BkeySC<'_>, dev: impl Fn(usize) -> Option<&'a Dev>) {
    if let Some(k) = k.arm::<Ptrs>() {
        into.extend(k.ptrs(fs).enumerate()
            .filter_map(|(i, ptr)| dev(i).map(|ca| bucket_to_u64(ca.ptr_bucket_pos(ptr)))));
    }
}

/// add_buckets(), from the write path's cas[]: cas[i] is the device of @k's
/// i'th pointer, which the caller holds a ref on.
fn cas_buckets(fs: &Fs, k: BkeySC<'_>, cas: &[DevWriteRef]) -> Buckets {
    let mut buckets = Buckets::new();
    add_buckets(&mut buckets, fs, k, |i| cas.get(i).map(|ca| &**ca));
    buckets
}

/// A key's buckets, locked one way: dropping it unlocks them. Made empty and
/// locked in place - room for a bucket a pointer is too big to move - its
/// buckets worked out once, as they're locked. Unlocking needs only them and
/// @fs, a ref on the filesystem of whatever kind the locker holds.
pub(crate) struct Locked<R: Deref<Target = Fs>> {
    fs:      R,
    buckets: Buckets,
    kind:    NocowKind,
}

impl<R: Deref<Target = Fs>> Drop for Locked<R> {
    fn drop(&mut self) {
        self.fs.nocow_locks.unlock(&self.buckets, self.kind)
    }
}

impl<R: Deref<Target = Fs>> Locked<R> {
    pub(crate) fn new(fs: R, kind: NocowKind) -> Self {
        Locked { fs, buckets: Buckets::new(), kind }
    }

    fn add_buckets(&mut self, k: BkeySC<'_>, devs: &[Option<DevRef>]) {
        assert!(self.buckets.is_empty(), "a nocow lock taken twice");
        add_buckets(&mut self.buckets, &self.fs, k, |i| devs.get(i).and_then(|d| d.as_deref()));
    }

    /// Locks @k's buckets on the devices in @devs, which is parallel to its
    /// pointers - if they're all free to: false, holding none, if not.
    pub(crate) fn trylock(&mut self, k: BkeySC<'_>, devs: &[Option<DevRef>]) -> bool {
        self.add_buckets(k, devs);
        let locked = self.fs.nocow_locks.trylock(&self.fs, &self.buckets, self.kind);
        if !locked {
            self.buckets.clear();
        }
        locked
    }

    /// trylock(), waiting as NocowLocks::lock() does.
    pub(crate) fn lock(&mut self, trans: Option<&TransAttempt<'_>>, k: BkeySC<'_>, devs: &[Option<DevRef>]) {
        self.add_buckets(k, devs);
        self.fs.nocow_locks.lock(&self.fs, trans, &self.buckets, self.kind)
    }
}

/// Locks @k's buckets on the devices of @cas, waiting as NocowLocks::lock()
/// does: the write path's, which unlocks them bucket by bucket as its bios
/// complete.
pub(crate) fn bkey_lock_cas(fs: &Fs, trans: Option<&TransAttempt<'_>>, k: BkeySC<'_>, cas: &[DevWriteRef],
                            kind: NocowKind) {
    fs.nocow_locks.lock(fs, trans, &cas_buckets(fs, k, cas), kind)
}

/// bkey_lock_cas(), if they're all free to.
pub(crate) fn bkey_trylock_cas(fs: &Fs, k: BkeySC<'_>, cas: &[DevWriteRef], kind: NocowKind) -> bool {
    fs.nocow_locks.trylock(fs, &cas_buckets(fs, k, cas), kind)
}

/// With @cas as it was when they were locked.
pub(crate) fn bkey_unlock_cas(fs: &Fs, k: BkeySC<'_>, cas: &[DevWriteRef], kind: NocowKind) {
    fs.nocow_locks.unlock(&cas_buckets(fs, k, cas), kind)
}

