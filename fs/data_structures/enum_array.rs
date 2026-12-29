// SPDX-License-Identifier: GPL-2.0
//! EnumArray: a value per variant of an enum - counts by outcome, stats by
//! type - indexed by the enum, and printed by its names.
//!
//! It's laid out by value, as an array of the enum's values is on disk or over
//! an ioctl: a variant's slot is its value, and an ArrayEnum's values are 0..n.

use core::fmt::Display;
use core::ops::{Index, IndexMut};

use crate::prt;
use crate::locking::Publish;
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;

pub use cstruct_macros::ArrayEnum;

/// An enum that indexes an array, a slot per variant: #[derive(ArrayEnum)]'s,
/// or #[stable_enum]'s, given #[nr].
pub trait ArrayEnum: Copy + 'static {
    /// [T; ALL.len()]
    type Array<T>: AsRef<[T]> + AsMut<[T]>;

    /// Every variant, in slot order.
    const ALL: &'static [Self];

    /// Its place in ALL: None for a value of an open enum no variant has.
    fn slot(self) -> Option<usize>;

    fn array_from_fn<T>(f: impl FnMut(usize) -> T) -> Self::Array<T>;
}

#[repr(transparent)]
#[derive(MaybeZeroable)]
pub struct EnumArray<E: ArrayEnum, T> {
    v: E::Array<T>,
}

impl<E: ArrayEnum, T> EnumArray<E, T> {
    /// Of @v, in slot order.
    pub const fn new(v: E::Array<T>) -> Self {
        Self { v }
    }

    pub fn from_fn(mut f: impl FnMut(E) -> T) -> Self {
        Self { v: E::array_from_fn(|i| f(E::ALL[i])) }
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (E, &T)> {
        E::ALL.iter().copied().zip(self.v.as_ref())
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (E, &mut T)> {
        E::ALL.iter().copied().zip(self.v.as_mut())
    }

    pub fn values(&self) -> core::slice::Iter<'_, T> {
        self.v.as_ref().iter()
    }

    pub fn values_mut(&mut self) -> core::slice::IterMut<'_, T> {
        self.v.as_mut().iter_mut()
    }

    /// None for a value of an open enum no variant has: one this version
    /// doesn't know.
    pub fn get_mut(&mut self, e: E) -> Option<&mut T> {
        Some(&mut self.v.as_mut()[e.slot()?])
    }

    pub fn map<U>(&self, mut f: impl FnMut(&T) -> U) -> EnumArray<E, U> {
        EnumArray::from_fn(|e| f(&self[e]))
    }
}

#[track_caller]
fn slot<E: ArrayEnum>(e: E) -> usize {
    e.slot().expect("EnumArray: a value with no variant")
}

impl<E: ArrayEnum, T> Index<E> for EnumArray<E, T> {
    type Output = T;

    fn index(&self, e: E) -> &T {
        &self.v.as_ref()[slot(e)]
    }
}

impl<E: ArrayEnum, T> IndexMut<E> for EnumArray<E, T> {
    fn index_mut(&mut self, e: E) -> &mut T {
        &mut self.v.as_mut()[slot(e)]
    }
}

impl<E: ArrayEnum, T: Default> Default for EnumArray<E, T> {
    fn default() -> Self {
        Self::from_fn(|_| T::default())
    }
}

impl<E: ArrayEnum, T: Clone> Clone for EnumArray<E, T> {
    fn clone(&self) -> Self {
        self.map(T::clone)
    }
}

impl<E: ArrayEnum, T: Copy> Copy for EnumArray<E, T> where E::Array<T>: Copy {}

impl<E: ArrayEnum, T: PartialEq> PartialEq for EnumArray<E, T> {
    fn eq(&self, other: &Self) -> bool {
        self.v.as_ref() == other.v.as_ref()
    }
}

// a transparent E::Array<T>, published as it is
unsafe impl<E: ArrayEnum, T: Publish> Publish for EnumArray<E, T>
where
    E::Array<T>: Publish<Peek = E::Array<T::Peek>, Mut = E::Array<T::Mut>>,
{
    type Peek = EnumArray<E, T::Peek>;
    type Mut = EnumArray<E, T::Mut>;
}

impl<E: ArrayEnum + ToText, T: Display> ToText for EnumArray<E, T> {
    /// A line per variant: its name, then its value at the next tabstop.
    fn to_text(&self, out: &mut Printbuf) {
        for (e, v) in self.iter() {
            e.to_text(out);
            prt!(out, ":\t{v}\n");
        }
    }
}
