// SPDX-License-Identifier: GPL-2.0

//! Sets of an enum's values, a bit each.

use core::ops::Deref;
use bitvec::slice::BitSlice;
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::prt;
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;
use pin_init::Zeroable;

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
