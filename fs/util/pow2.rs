// SPDX-License-Identifier: GPL-2.0

//! A power of two, as its shift: dividing by one is a shift and a remainder a
//! mask, which the compiler can't make of a value it doesn't know is one - a
//! block size, from the superblock, it would divide by.

use core::ops::{Div, Rem};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pow2(u8);

impl Pow2 {
    pub const fn from_shift(shift: u32) -> Self {
        assert!(shift < u64::BITS);
        Pow2(shift as u8)
    }

    pub const fn new(v: u64) -> Option<Self> {
        match v.is_power_of_two() {
            true  => Some(Pow2(v.trailing_zeros() as u8)),
            false => None,
        }
    }

    pub const fn get(self) -> u64 {
        1 << self.0
    }

    pub const fn shift(self) -> u32 {
        self.0 as u32
    }

    pub fn round_down<T: Pow2Int>(self, x: T) -> T {
        T::round_down(x, self)
    }

    pub fn round_up<T: Pow2Int>(self, x: T) -> T {
        T::round_up(x, self)
    }
}

pub trait Pow2Int: Copy {
    fn round_down(x: Self, p: Pow2) -> Self;
    fn round_up(x: Self, p: Pow2) -> Self;
}

macro_rules! pow2_int {
    ($($t:ty)*) => {$(
        impl Pow2Int for $t {
            fn round_down(x: $t, p: Pow2) -> $t {
                x & !((1 << p.0) - 1)
            }

            fn round_up(x: $t, p: Pow2) -> $t {
                let m: $t = (1 << p.0) - 1;
                (x + m) & !m
            }
        }

        impl Div<Pow2> for $t {
            type Output = $t;

            fn div(self, p: Pow2) -> $t {
                self >> p.0
            }
        }

        impl Rem<Pow2> for $t {
            type Output = $t;

            fn rem(self, p: Pow2) -> $t {
                self & ((1 << p.0) - 1)
            }
        }
    )*};
}

pow2_int!(u16 u32 u64 usize);
