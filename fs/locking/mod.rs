// SPDX-License-Identifier: GPL-2.0

//! Locks.
//!
//! A lock is a RawLock (lock.rs): how one is initialized, taken and released.
//! os/ has Mutex, SpinLock, SpinLockIrq, RawSpinLock, RwSem and PercpuRwSem,
//! the same in both builds: the kernel's own locks in os/linux_kernel, Rust's
//! in os/linux_user. Locked<R, G, P> is lock R and the things it
//! protects: G, reached only with it held - its guard derefs to it - and P,
//! published: read by anyone, held or not - the lock derefs to it - and
//! written only by its holder. A plain mutex over a T is Locked<Mutex, T>;
//! readers share a RawRwLock's, through read(). LockedBy<G, P> is the same two
//! halves where they can't be in the lock: spread through the objects the
//! lock's owner reaches, and reached through it.
//!
//! Noio<R> (noio.rs) is any lock, held in a PF_MEMALLOC_NOIO scope - itself
//! a RawLock. A seqmutex
//! (seqmutex.rs) is a mutex that can be dropped and taken back only if no one
//! took it meanwhile. SeqLock (seqlock.rs) and ByteLock (bytelock.rs) have no
//! C state: atomics - SeqLock's readers copying out, ByteLock a sleeping lock
//! in one byte, on util/futex.rs.
//!
//! MaybeLocked (maybe_locked.rs) is a Locked its owner reaches without
//! taking it, until it says others may.
//!
//! compat.rs is what exists because C owns the lock, and goes as the C does.
//!
//! Initializing a lock in place, new_lock!(), gives it a lockdep class of
//! its own: one per call site, as C's mutex_init() is.

pub mod bitlock;
pub mod bytelock;
mod compat;
pub mod cycle;
mod lock;
mod lockdep;
pub mod maybe_locked;
mod noio;
mod publish;
mod seqlock;
pub mod seqmutex;
pub mod six;
mod two_state;

pub use crate::new_lock;
pub use bytelock::ByteLock;
pub use lockdep::Lockdep;
pub use maybe_locked::MaybeLocked;
pub use crate::os::lockdep::LockdepMap;
pub use crate::os::percpu_rwsem::PercpuRwSem;
pub use crate::os::spinlock::{RawSpinLock, SpinLock, SpinLockIrq};
pub use crate::os::rwsem::RwSem;
pub use crate::os::mutex::Mutex;
pub use lock::{AsLocked, AsLockedBy, Excludes, Exclusive, ExclusiveGuard, Held, Locked, LockedBy, NoInit, RawLock, RawLockBase, RawNestedLock, RawReadLock, RawRwLock, RawSixLock, RawTimedLock, RawTryLock, RawTryReadLock, Shared, SharedGuard,
              SixIntent, SixRead, SixWrite, SixWriteIntent, Unlock};
pub use lock::{Alone, Guard, HoldsRef, Mut, Ref};
pub use publish::{Publish, Published, Unpublished};
pub use noio::{noio, InMemalloc, InNoio, Memalloc, MemallocFlags, MutexNoio, Noio, PercpuRwsemNoio};
pub use noio::{memalloc_flags_restore, memalloc_flags_save, PF_MEMALLOC_NOIO, PF_MEMALLOC_NORECLAIM,
                      PF_MEMALLOC_NOWARN};
pub use seqlock::SeqLock;
pub use seqmutex::SeqMutexSeq;
pub use two_state::{TwoStateLock, TwoState, TwoStateGuard};
