// SPDX-License-Identifier: GPL-2.0

//! Bitmaps: C's `unsigned long d[BITS_TO_LONGS(n)]`, and the bitops on it.
//!
//! C uses one array two ways, so here it's two types. Bitmap is the plain
//! kind - __set_bit() and friends, on a mask nothing else can see: one on the
//! stack, an allocation request's. AtomicBitmap is the shared kind - set_bit()
//! and friends, with readers going at it meanwhile: c->devs_online, the
//! allocator's rw_devs[], write completions marking devs_need_flush. Between
//! them is the snapshot C takes by copying the struct - `new_rw_devs =
//! c->allocator.rw_devs[0]`, then __clear_bit() on the copy - which here is
//! AtomicBitArray::load(), into a BitArray to change.
//!
//! Both are unsized, over their words, as the kernel's Rust bitmap is; a
//! fixed-size one is a BitArray or AtomicBitArray, which derefs to it. Sized
//! in words, not bits: a [usize; bits_to_longs(BITS)] with BITS a generic
//! parameter needs generic_const_exprs, which is unstable - so a field says
//! its size where it's declared, BitArray<{ bits_to_longs(N) }>.
//!
//! Nothing here sets a bit past the ones a bitmap is for, so weight() and
//! iter() needn't know where those end; the one thing that looks for a clear
//! bit, next_zero(), is told.
//!
//! Orderings follow C's bitops: set, clear and test are relaxed, and those
//! that return the old value - test_and_set_bit() - are fully ordered.

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::prt;
use crate::types::Le64;
use crate::locking::Publish;
use crate::util::projections::TearSafe;
use crate::util::vstructs::Plain;
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;
use pin_init::Zeroable;

const BITS: usize = usize::BITS as usize;

/// An AtomicBitmap's word, named as C sees it - unsigned long - for a struct
/// C shares to declare its words with.
pub type AtomicULong = AtomicUsize;

/// Bit @bit's word, and its mask in that word.
fn pos(bit: usize) -> (usize, usize) {
    (bit / BITS, 1 << (bit % BITS))
}

/// The first set bit from @start, below @end, of the words @word gives -
/// None past the last: find_next_bit()'s loop, each word read as it's
/// reached.
fn next_set(start: usize, end: usize, word: impl Fn(usize) -> Option<usize>) -> Option<usize> {
    let mut bit = start;
    while bit < end {
        let i = bit / BITS;
        let w = word(i)? & (!0 << (bit % BITS));

        if w != 0 {
            return Some(i * BITS + w.trailing_zeros() as usize).filter(|&b| b < end);
        }
        bit = (i + 1) * BITS;
    }
    None
}

/// The set bits of word @i, @w, in order: for_each_set_bit()'s inner loop.
fn word_bits(i: usize, mut w: usize) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        (w != 0).then(|| {
            let b = w.trailing_zeros() as usize;
            w &= w - 1;
            i * BITS + b
        })
    })
}

// ── Plain ────────────────────────────────────────────────────────────────

/// A bitmap nothing else is changing: __set_bit(), __clear_bit(), bitmap_*().
#[repr(transparent)]
pub struct Bitmap([usize]);

impl Bitmap {
    pub fn from_words(w: &[usize]) -> &Bitmap {
        // SAFETY: repr(transparent) over [usize]
        unsafe { &*(w as *const [usize] as *const Bitmap) }
    }

    pub fn from_words_mut(w: &mut [usize]) -> &mut Bitmap {
        // SAFETY: repr(transparent) over [usize]
        unsafe { &mut *(w as *mut [usize] as *mut Bitmap) }
    }

    pub fn words(&self) -> &[usize] {
        &self.0
    }

    pub fn words_mut(&mut self) -> &mut [usize] {
        &mut self.0
    }

    /// bitmap_zero().
    pub fn zero(&mut self) {
        self.0.fill(0);
    }

    /// test_bit(): false past the end.
    pub fn test(&self, bit: usize) -> bool {
        let (i, m) = pos(bit);
        self.0.get(i).is_some_and(|w| w & m != 0)
    }

    /// __set_bit().
    pub fn set(&mut self, bit: usize) {
        let (i, m) = pos(bit);
        self.0[i] |= m;
    }

    /// __clear_bit().
    pub fn clear(&mut self, bit: usize) {
        let (i, m) = pos(bit);
        self.0[i] &= !m;
    }

    /// __assign_bit(), its word stored whole through its Mut: by the one
    /// writer of a bitmap others peek at.
    pub fn assign_published(&mut self, bit: usize, v: bool) {
        let (i, m) = pos(bit);
        let w = if v { self.0[i] | m } else { self.0[i] & !m };
        self.0[i].writer_mut().set(w);
    }

    /// __test_and_set_bit(): whether it was set.
    pub fn test_and_set(&mut self, bit: usize) -> bool {
        let was = self.test(bit);
        self.set(bit);
        was
    }

    /// bitmap_weight().
    pub fn weight(&self) -> u32 {
        self.0.iter().map(|w| w.count_ones()).sum()
    }

    /// bitmap_empty().
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    /// The set bits, in order: for_each_set_bit().
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &w)| word_bits(i, w))
    }

    /// The first set bit from @start, before @end: find_next_bit().
    pub fn next(&self, start: usize, end: usize) -> Option<usize> {
        next_set(start, end, |i| self.0.get(i).copied())
    }

    /// The first clear bit from @start, before @end: find_next_zero_bit().
    pub fn next_zero(&self, start: usize, end: usize) -> Option<usize> {
        next_set(start, end, |i| self.0.get(i).map(|w| !w))
    }

    fn zip_mut(&mut self, o: &Bitmap, f: impl Fn(usize, usize) -> usize) {
        assert_eq!(self.0.len(), o.0.len(), "bitmaps of different sizes");
        for (a, &b) in self.0.iter_mut().zip(&o.0) {
            *a = f(*a, b);
        }
    }

    /// bitmap_and(), into this one.
    pub fn and(&mut self, o: &Bitmap) {
        self.zip_mut(o, |a, b| a & b)
    }

    /// bitmap_or(), into this one.
    pub fn or(&mut self, o: &Bitmap) {
        self.zip_mut(o, |a, b| a | b)
    }

    /// bitmap_andnot(), into this one: @o's bits cleared.
    pub fn andnot(&mut self, o: &Bitmap) {
        self.zip_mut(o, |a, b| a & !b)
    }

    /// bitmap_andnot() the other way, into this one: @o's bits that this one
    /// hasn't.
    pub fn not_and(&mut self, o: &Bitmap) {
        self.zip_mut(o, |a, b| !a & b)
    }

    /// bitmap_intersects().
    pub fn intersects(&self, o: &Bitmap) -> bool {
        self.0.iter().zip(&o.0).any(|(a, b)| a & b != 0)
    }
}

impl PartialEq for Bitmap {
    /// bitmap_equal().
    fn eq(&self, o: &Bitmap) -> bool {
        self.0 == o.0
    }
}

impl Eq for Bitmap {}

/// A fixed-size Bitmap, of @W words: C's `unsigned long d[W]`.
// Written under a lock and read without it - a preference, the allocator's
// placement - it can be read mid-write, each word as before or after
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, zerocopy_derive::FromZeros)]
pub struct BitArray<const W: usize>([usize; W]);

impl<const W: usize> TearSafe for BitArray<W> {}

// SAFETY: integers; all zeroes is empty
unsafe impl<const W: usize> Zeroable for BitArray<W> {}

// SAFETY: words, unpadded; any bits are a set
unsafe impl<const W: usize> Plain for BitArray<W> {}

impl<const W: usize> Default for BitArray<W> {
    fn default() -> Self {
        Self([0; W])
    }
}

impl<const W: usize> Deref for BitArray<W> {
    type Target = Bitmap;

    fn deref(&self) -> &Bitmap {
        Bitmap::from_words(&self.0)
    }
}

impl<const W: usize> DerefMut for BitArray<W> {
    fn deref_mut(&mut self) -> &mut Bitmap {
        Bitmap::from_words_mut(&mut self.0)
    }
}

// ── Atomic ───────────────────────────────────────────────────────────────

/// A bitmap that's set and cleared under readers: set_bit(), clear_bit().
/// Each bit is atomic - a reader walking it sees each word as it was when
/// it got there, not the whole as of one moment.
#[repr(transparent)]
pub struct AtomicBitmap([AtomicUsize]);

impl AtomicBitmap {
    pub fn from_words(w: &[AtomicUsize]) -> &AtomicBitmap {
        // SAFETY: repr(transparent) over [AtomicUsize]
        unsafe { &*(w as *const [AtomicUsize] as *const AtomicBitmap) }
    }

    /// test_bit(): false past the end.
    pub fn test(&self, bit: usize) -> bool {
        let (i, m) = pos(bit);
        self.0.get(i).is_some_and(|w| w.load(Ordering::Relaxed) & m != 0)
    }

    /// set_bit().
    pub fn set(&self, bit: usize) {
        let (i, m) = pos(bit);
        self.0[i].fetch_or(m, Ordering::Relaxed);
    }

    /// clear_bit().
    pub fn clear(&self, bit: usize) {
        let (i, m) = pos(bit);
        self.0[i].fetch_and(!m, Ordering::Relaxed);
    }

    /// Set if @v, else clear: mod_bit().
    pub fn assign(&self, bit: usize, v: bool) {
        if v { self.set(bit) } else { self.clear(bit) }
    }

    /// test_and_set_bit(): whether it was set.
    pub fn test_and_set(&self, bit: usize) -> bool {
        let (i, m) = pos(bit);
        self.0[i].fetch_or(m, Ordering::SeqCst) & m != 0
    }

    /// test_and_clear_bit(): whether it was set.
    pub fn test_and_clear(&self, bit: usize) -> bool {
        let (i, m) = pos(bit);
        self.0[i].fetch_and(!m, Ordering::SeqCst) & m != 0
    }

    /// Its bits moved to @out, a word at a time: a bit set after its word's
    /// taken stays, for the next take. A word read clear isn't written.
    pub fn take(&self, out: &mut Bitmap) {
        for (w, o) in self.0.iter().zip(out.words_mut()) {
            if w.load(Ordering::Relaxed) != 0 {
                *o |= w.swap(0, Ordering::SeqCst);
            }
        }
    }

    /// bitmap_weight().
    pub fn weight(&self) -> u32 {
        self.0.iter().map(|w| w.load(Ordering::Relaxed).count_ones()).sum()
    }

    /// The set bits, in order, each word read as it's reached:
    /// for_each_set_bit().
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, w)| word_bits(i, w.load(Ordering::Relaxed)))
    }

    /// The first set bit from @start, below @end, each word read as it's
    /// reached: find_next_bit().
    pub fn next(&self, start: usize, end: usize) -> Option<usize> {
        next_set(start, end, |i| self.0.get(i).map(|w| w.load(Ordering::Relaxed)))
    }

    /// The first bit from @start, below @end, set here and clear in @not; @not's
    /// bits past its words count as clear.
    pub fn next_andnot(&self, not: &AtomicBitmap, start: usize, end: usize) -> Option<usize> {
        next_set(start, end, |i| {
            let not_w = not.0.get(i).map_or(0, |w| w.load(Ordering::Relaxed));
            Some(self.0.get(i)?.load(Ordering::Relaxed) & !not_w)
        })
    }
}

/// A fixed-size AtomicBitmap, of @W words: C's `unsigned long d[W]`, set_bit()
/// on.
#[repr(transparent)]
#[derive(zerocopy_derive::FromBytes, MaybeZeroable)]
pub struct AtomicBitArray<const W: usize>([AtomicUsize; W]);

impl<const W: usize> AtomicBitArray<W> {
    /// A copy to work on - C's struct copy of a shared mask.
    pub fn load(&self) -> BitArray<W> {
        BitArray(core::array::from_fn(|i| self.0[i].load(Ordering::Relaxed)))
    }

    /// Replace it with @b, a word at a time - readers can see a mix.
    pub fn store(&self, b: &BitArray<W>) {
        for (a, &b) in self.0.iter().zip(&b.0) {
            a.store(b, Ordering::Relaxed);
        }
    }
}

unsafe impl<const W: usize> Publish for AtomicBitArray<W> {
    type Peek = Self;
    type Mut = Self;
}

impl<const W: usize> Default for AtomicBitArray<W> {
    fn default() -> Self {
        Self([const { AtomicUsize::new(0) }; W])
    }
}

impl<const W: usize> Deref for AtomicBitArray<W> {
    type Target = AtomicBitmap;

    fn deref(&self) -> &AtomicBitmap {
        AtomicBitmap::from_words(&self.0)
    }
}

// ── Flags ────────────────────────────────────────────────────────────────

/// A #[closed] enum as bit numbers - set_bit()'s, as BCH_FS_FLAGS are - and
/// the words a set of it takes: #[stable_enum]'s, from the enum's values.
pub trait BitEnum: Copy {
    type Words: Deref<Target = AtomicBitmap> + Zeroable;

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
        self.0.test(f.bit())
    }

    /// set_bit(), clear_bit()
    pub fn set(&self, f: T, v: bool) {
        self.0.assign(f.bit(), v)
    }

    /// Set to @v, and what it was: test_and_set_bit(), test_and_clear_bit().
    pub fn swap(&self, f: T, v: bool) -> bool {
        if v { self.0.test_and_set(f.bit()) } else { self.0.test_and_clear(f.bit()) }
    }
}

impl<T: BitEnum + ToText> ToText for AtomicBitflags<T> {
    /// The flags set, by name - by number, a bit the enum has no name for.
    fn to_text(&self, out: &mut Printbuf) {
        out.join(",", self.0.iter(), |out, bit| match T::from_bit(bit) {
            Some(f) => f.to_text(out),
            None    => prt!(out, "{bit}"),
        });
    }
}

// ── bitvec's ─────────────────────────────────────────────────────────────

impl<T: bitvec::store::BitStore, O: bitvec::order::BitOrder> ToText for bitvec::slice::BitSlice<T, O> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(words: &[usize]) -> std::vec::Vec<AtomicUsize> {
        words.iter().map(|&w| AtomicUsize::new(w)).collect()
    }

    #[test]
    fn next_andnot_is_find_next_andnot_bit() {
        let set = bitmap(&[1 << 3 | 1 << 63, 1 << 0 | 1 << 5]);
        let not = bitmap(&[1 << 63]);
        let (set, not) = (AtomicBitmap::from_words(&set), AtomicBitmap::from_words(&not));
        let none = AtomicBitmap::from_words(&[]);

        assert_eq!(set.next_andnot(none, 0, 128), Some(3));
        assert_eq!(set.next_andnot(none, 4, 128), Some(63));
        // masked out, and past the end of @not's words: clear there
        assert_eq!(set.next_andnot(not, 4, 128), Some(64));
        assert_eq!(set.next_andnot(not, 65, 128), Some(69));
        // @end bounds it, mid-word too
        assert_eq!(set.next_andnot(not, 65, 69), None);
        assert_eq!(set.next_andnot(none, 70, 128), None);
        // past the bitmap's words
        assert_eq!(set.next_andnot(none, 70, 1000), None);
    }
}
