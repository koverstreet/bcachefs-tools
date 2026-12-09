// SPDX-License-Identifier: GPL-2.0

//! Bitmaps: C's `unsigned long d[BITS_TO_LONGS(n)]`, and the bitops on it.
//!
//! They're bitvec's. C uses one array two ways: plain - __set_bit() and
//! friends, on a mask nothing else can see, a BitArray - and shared - set_bit()
//! and friends, with readers going at it meanwhile: c->devs_online, the
//! allocator's rw_devs[], write completions marking devs_need_flush; an
//! AtomicBitArray. Between them is the snapshot C takes by copying the struct -
//! `new_rw_devs = c->allocator.rw_devs[0]`, then __clear_bit() on the copy -
//! which here is its iter_ones() collected into a BitArray to change.
//!
//! Over words that aren't an array - a path table's - a bitmap is a BitSlice
//! of them.

use core::ops::Deref;
use bitvec::{array::BitArray, slice::BitSlice};
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::prt;
use crate::types::Le64;
use crate::locking::Publish;
use crate::util::projections::TearSafe;
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;
use pin_init::Zeroable;

/// An atomic bitmap's word, named as C sees it - unsigned long - for a struct
/// C shares to declare its words with.
pub type AtomicULong = AtomicUsize;

// ── Atomic ───────────────────────────────────────────────────────────────

/// A fixed-size bitmap set and cleared under readers, of @W words: C's
/// `unsigned long d[W]`, set_bit() on. Its operations are C's bitops,
/// ordered as theirs: [i] is test_bit(), a relaxed load; set_aliased() is
/// set_bit() and clear_bit(), relaxed; replace_aliased(.., SeqCst) is
/// test_and_set_bit() and test_and_clear_bit(). A reader walking it sees each
/// word as it was when it got there, not the whole as of one moment.
pub type AtomicBitArray<const W: usize> = BitArray<[AtomicUsize; W]>;

unsafe impl<const W: usize> Publish for AtomicBitArray<W> {
    type Peek = Self;
    type Mut = Self;
}

// ── Flags ────────────────────────────────────────────────────────────────

/// A #[closed] enum as bit numbers - set_bit()'s, as BCH_FS_FLAGS are - and
/// the words a set of it takes: #[stable_enum]'s, from the enum's values.
pub trait BitEnum: Copy {
    type Words: Deref<Target = BitSlice<AtomicUsize>> + Zeroable;

    fn bit(self) -> usize;
    /// None for a bit that's no variant's
    fn from_bit(bit: usize) -> Option<Self>;
}

/// C's flags word - `unsigned long flags`, set_bit() on by an enum's numbers -
/// as many words as T needs.
#[repr(transparent)]
#[derive(MaybeZeroable)]
pub struct AtomicBitflags<T: BitEnum>(T::Words, core::marker::PhantomData<T>);

impl<T: BitEnum> AtomicBitflags<T> {
    /// test_bit()
    pub fn get(&self, f: T) -> bool {
        self.0[f.bit()]
    }

    /// set_bit(), clear_bit()
    pub fn set(&self, f: T, v: bool) {
        self.0.set_aliased(f.bit(), v)
    }

    /// Set to @v, and what it was: test_and_set_bit(), test_and_clear_bit().
    pub fn swap(&self, f: T, v: bool) -> bool {
        self.0.replace_aliased(f.bit(), v, Ordering::SeqCst)
    }
}

impl<T: BitEnum + ToText> ToText for AtomicBitflags<T> {
    /// The flags set, by name - by number, a bit the enum has no name for.
    fn to_text(&self, out: &mut Printbuf) {
        out.join(",", self.0.iter_ones(), |out, bit| match T::from_bit(bit) {
            Some(f) => f.to_text(out),
            None    => prt!(out, "{bit}"),
        });
    }
}

// ── bitvec's ─────────────────────────────────────────────────────────────

// Written under a lock and read without it - a preference, the allocator's
// placement - it can be read mid-write, each word as before or after
impl<O: bitvec::order::BitOrder, const N: usize> TearSafe for BitArray<[usize; N], O> {}

impl<T: bitvec::store::BitStore, O: bitvec::order::BitOrder> ToText for BitSlice<T, O> {
    /// The set bits' numbers.
    fn to_text(&self, out: &mut Printbuf) {
        out.join(",", self.iter_ones(), |out, bit| prt!(out, "{bit}"));
    }
}

// ── On disk ──────────────────────────────────────────────────────────────

/// A bitmap on disk - a superblock section's: little-endian u64 words, so
/// bit i is the same bit on every machine, and the words are u64 aligned as
/// the structs that hold them are. C's *_bit_le64().
#[repr(transparent)]
pub struct LeBitmap([Le64]);

impl LeBitmap {
    pub fn from_words(w: &[Le64]) -> &LeBitmap {
        // SAFETY: repr(transparent) over [Le64]
        unsafe { &*(w as *const [Le64] as *const LeBitmap) }
    }

    pub fn from_words_mut(w: &mut [Le64]) -> &mut LeBitmap {
        // SAFETY: repr(transparent) over [Le64]
        unsafe { &mut *(w as *mut [Le64] as *mut LeBitmap) }
    }

    /// test_bit_le64(): false past the end.
    pub fn test(&self, bit: usize) -> bool {
        self.0.get(bit / 64).is_some_and(|w| w.get() & 1 << (bit % 64) != 0)
    }

    /// __set_bit_le64().
    pub fn set(&mut self, bit: usize) {
        self.0[bit / 64] |= 1 << (bit % 64);
    }

    /// __clear_bit_le64().
    pub fn clear(&mut self, bit: usize) {
        let w = &mut self.0[bit / 64];
        *w = Le64::new(w.get() & !(1 << (bit % 64)));
    }

    /// __test_and_set_bit_le64(): whether it was set.
    pub fn test_and_set(&mut self, bit: usize) -> bool {
        let was = self.test(bit);
        self.set(bit);
        was
    }

    /// The set bits, in order.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, w)| {
            let mut w = w.get();
            core::iter::from_fn(move || {
                (w != 0).then(|| {
                    let b = w.trailing_zeros() as usize;
                    w &= w - 1;
                    i * 64 + b
                })
            })
        })
    }
}
