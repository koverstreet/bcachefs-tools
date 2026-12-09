// SPDX-License-Identifier: GPL-2.0

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::ptr;
use core::sync::atomic::{AtomicI64, AtomicPtr};
use crate::types::CacheAligned;
use crate::util::projections::{VolatilePeek, VolatileValue, VolatileWriter};
use pin_init::Zeroable;

/// A type a lock publishes as itself, plain values: anyone else reads it as
/// Peek - volatile loads, maybe torn - and its lock's holder stores to it as
/// Mut, by stores we make, not the compiler.
///
/// # Safety
/// Peek and Mut are laid out as Self, and load and store it only by volatile
/// loads and stores: atomics, of what each leaf is.
pub unsafe trait Publish {
    type Peek;
    type Mut;

    /// Its Mut, from a &mut - as Cell::from_mut(): for a holder that has it
    /// by &mut, not in a Published.
    fn writer_mut(&mut self) -> &Self::Mut {
        unsafe { &*ptr::from_mut(self).cast::<Self::Mut>() }
    }
}

unsafe impl<T: VolatileValue> Publish for T {
    type Peek = VolatilePeek<T>;
    type Mut = VolatileWriter<T>;
}

unsafe impl<T: Publish, const N: usize> Publish for [T; N] {
    type Peek = [T::Peek; N];
    type Mut = [T::Mut; N];
}

unsafe impl Publish for () {
    type Peek = ();
    type Mut = ();
}

/// Publish for what synchronizes itself - an atomic, written by its own
/// methods through &self: anyone and its lock's holder have it as itself.
#[macro_export]
macro_rules! publish_itself {
    ($($t:ty),* $(,)?) => { $(
        unsafe impl $crate::locking::Publish for $t {
            type Peek = $t;
            type Mut = $t;
        }
    )* };
}
publish_itself!(AtomicI64, CacheAligned);

/// A bitmap set and cleared under readers: C's `unsigned long d[W]`,
/// set_bit() on. bitvec's operations on it are C's bitops, ordered as theirs:
/// [i] is test_bit(), a relaxed load; set_aliased() is set_bit() and
/// clear_bit(), relaxed; replace_aliased(.., SeqCst) is test_and_set_bit() and
/// test_and_clear_bit(). A reader walking it sees each word as it was when it
/// got there, not the whole as of one moment.
unsafe impl<const W: usize> Publish for bitvec::array::BitArray<[core::sync::atomic::AtomicUsize; W]> {
    type Peek = Self;
    type Mut = Self;
}

unsafe impl<T> Publish for AtomicPtr<T> {
    type Peek = Self;
    type Mut = Self;
}

/// An #[unpublished] field, as both mirrors have it: nothing - its holder's
/// alone, read and written as itself.
#[repr(transparent)]
pub struct Unpublished<T>(UnsafeCell<MaybeUninit<T>>);

/// A @T its lock publishes: anyone reads it as T::Peek, which it derefs to,
/// and the lock's holder stores to it through T::Mut.
#[repr(transparent)]
#[derive(Zeroable)]
pub struct Published<T>(UnsafeCell<T>);

// unlike a Mutex's T, read by many threads at once: Sync too
unsafe impl<T: Send + Sync> Sync for Published<T> {}

impl<T> Published<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }

    /// # Safety
    /// The lock that publishes it is held, for as long as the reference lives,
    /// and nothing writes it meanwhile.
    pub unsafe fn get(&self) -> &T {
        unsafe { &*self.0.get() }
    }
}

impl<T: Publish> Published<T> {
    /// # Safety
    /// The lock that publishes it is held, for as long as the reference lives.
    pub unsafe fn writer(&self) -> &T::Mut {
        unsafe { &*self.0.get().cast::<T::Mut>() }
    }
}

impl<T: Publish> Deref for Published<T> {
    type Target = T::Peek;

    fn deref(&self) -> &T::Peek {
        unsafe { &*self.0.get().cast::<T::Peek>() }
    }
}
