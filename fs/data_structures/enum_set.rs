// SPDX-License-Identifier: GPL-2.0

//! Sets of an enum's values, a bit each: EnumSet<E> - and, its words atomic,
//! a set threads share. #[stable_enum]'s #[mask(SET: REPR)] makes an enum's,
//! and its const fns: each set's own, since a const fn can't call E's.
//!
//! An open enum's set has a bit for every value its REPR holds, so a set read
//! from disk keeps the values a newer version wrote. of() panics on a value
//! past its bits: one from outside goes in by try_of(), and known() says
//! whether a set's bits are all named values.

use core::fmt;
use core::marker::PhantomData;
use core::ops::{BitAndAssign, BitOrAssign, DerefMut, Not};
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use bitvec::{slice::BitSlice, store::BitStore};
use crate::prt;
use crate::util::{Printbuf, ToText};
use crate::util::projections::TearSafe;
use cstruct_macros::{MaybeZeroable, Plain};

/// An enum as bit numbers, and the bits a set of it takes: #[stable_enum]'s,
/// from the enum's values - with #[mask], its REPR's width.
pub trait BitEnum: Copy {
    /// A set's word: its REPR's, up to u32 - a u64 set is two.
    type Word: BitStore<Mem = Self::Word>;
    /// A set's bits, in words @S: Word, or an atomic one.
    type Bits<S: BitStore<Mem = Self::Word>>: Default + DerefMut<Target = BitSlice<S>>
        + BitOrAssign + BitAndAssign + Not<Output = Self::Bits<S>>;

    fn bit(self) -> usize;
    /// None for a bit that's no variant's
    fn from_bit(bit: usize) -> Option<Self>;
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, MaybeZeroable, Plain)]
pub struct EnumSet<E: BitEnum, S: BitStore<Mem = E::Word> = <E as BitEnum>::Word>(
    // #[stable_enum]'s const fns use the bit-array's, on words they know
    pub(crate) E::Bits<S>,
    pub(crate) PhantomData<E>,
);

// read unlocked while it's written, a word at a time, as its bits are: so
// it's published as any plain field is
impl<E: BitEnum> TearSafe for EnumSet<E> where E::Bits<E::Word>: TearSafe {}

impl<E: BitEnum, S: BitStore<Mem = E::Word>> Default for EnumSet<E, S> {
    fn default() -> Self {
        Self(Default::default(), PhantomData)
    }
}

impl<E: BitEnum + fmt::Debug> fmt::Debug for EnumSet<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.iter_ones().map(|i| E::from_bit(i).ok_or(i))).finish()
    }
}

impl<E: BitEnum> From<E> for EnumSet<E> {
    fn from(v: E) -> Self {
        let mut s = Self::default();
        s.0.set(v.bit(), true);
        s
    }
}

impl<E: BitEnum> FromIterator<E> for EnumSet<E> {
    fn from_iter<I: IntoIterator<Item = E>>(i: I) -> Self {
        let mut s = Self::default();
        for v in i {
            s.0.set(v.bit(), true);
        }
        s
    }
}

pub struct IntoIter<E: BitEnum>(EnumSet<E>, usize);

impl<E: BitEnum> Iterator for IntoIter<E> {
    type Item = E;

    fn next(&mut self) -> Option<E> {
        loop {
            let i = self.1 + self.0.0.get(self.1..)?.first_one()?;
            self.1 = i + 1;
            if let Some(v) = E::from_bit(i) {
                return Some(v);
            }
        }
    }
}

impl<E: BitEnum> IntoIterator for EnumSet<E> {
    type Item = E;
    type IntoIter = IntoIter<E>;

    fn into_iter(self) -> IntoIter<E> {
        IntoIter(self, 0)
    }
}

impl<E: BitEnum, R: Into<Self>> core::ops::BitOrAssign<R> for EnumSet<E> {
    fn bitor_assign(&mut self, o: R) {
        self.0 |= o.into().0;
    }
}

impl<E: BitEnum, R: Into<Self>> core::ops::BitAndAssign<R> for EnumSet<E> {
    fn bitand_assign(&mut self, o: R) {
        self.0 &= o.into().0;
    }
}

impl<E: BitEnum, R: Into<Self>> core::ops::SubAssign<R> for EnumSet<E> {
    fn sub_assign(&mut self, o: R) {
        self.0 &= !o.into().0;
    }
}

macro_rules! by_assign {
    ($($op:ident $f:ident = $assign:ident $f_assign:ident),+) => { $(
        impl<E: BitEnum, R: Into<Self>> core::ops::$op<R> for EnumSet<E> {
            type Output = Self;

            fn $f(mut self, o: R) -> Self {
                core::ops::$assign::$f_assign(&mut self, o);
                self
            }
        }
    )+ };
}

by_assign!(BitOr bitor = BitOrAssign bitor_assign,
           BitAnd bitand = BitAndAssign bitand_assign,
           Sub sub = SubAssign sub_assign);

/// A set shared between threads, each flag set and tested on its own: its
/// words atomic - usize, or with #[mask], its own.
macro_rules! atomic_set {
    ($($w:ty => $a:ty),*) => { $(
        impl<E: BitEnum<Word = $w>> EnumSet<E, $a> {
            pub fn get(&self, f: E) -> bool {
                self.0[f.bit()]
            }

            pub fn set(&self, f: E, v: bool) {
                self.0.set_aliased(f.bit(), v)
            }

            /// Set to @v, and what it was.
            pub fn swap(&self, f: E, v: bool) -> bool {
                self.0.replace_aliased(f.bit(), v, Ordering::SeqCst)
            }
        }
    )* };
}

atomic_set!(u8 => AtomicU8, usize => AtomicUsize);

impl<E: BitEnum + ToText, S: BitStore<Mem = E::Word>> ToText for EnumSet<E, S> {
    /// Its values, by name - by number, a bit the enum has no name for.
    fn to_text(&self, out: &mut Printbuf) {
        out.join(",", self.0.iter_ones(), |out, bit| match E::from_bit(bit) {
            Some(v) => v.to_text(out),
            None    => prt!(out, "{bit}"),
        });
    }
}
