// SPDX-License-Identifier: GPL-2.0

//! Comparing positions: a position's Eq and Ord - every field, as its Hash -
//! and bkey_*() - inode and offset, the snapshot field ignored. A position of
//! either layout compares with one of the other, as Bpos.
//!
//! lex_order!(T, |s| fields): T ordered by its fields in turn, as C's ?:
//! chains of cmp_int() are - compares and branches, stopping at the first
//! field that differs, not an Ordering built for each. A field's lex_lt() is
//! None if it's equal, else whether it's less: so a field that's itself
//! lex_order!'d, a position in a sort key, continues the one chain.

use core::cmp::{Ordering, Reverse};
use core::hash::{Hash, Hasher};
use crate::btree::bkey::BposFields;
use crate::format::{Bpos, DiskBpos};

pub trait LexLt: Eq {
    fn lex_lt(&self, o: &Self) -> Option<bool>;
}

macro_rules! lex_lt_scalar {
    ($($t:ty),+) => {$(
        impl LexLt for $t {
            #[inline(always)]
            fn lex_lt(&self, o: &Self) -> Option<bool> {
                if self != o { Some(self < o) } else { None }
            }
        }
    )+};
}

lex_lt_scalar!(bool, u8, u16, u32, u64);

impl<T: LexLt> LexLt for Reverse<T> {
    #[inline(always)]
    fn lex_lt(&self, o: &Self) -> Option<bool> {
        o.0.lex_lt(&self.0)
    }
}

macro_rules! lex_order {
    ($t:ty, |$s:ident| $($f:expr),+ $(,)?) => {
        impl $crate::btree::bkey::LexLt for $t {
            #[inline(always)]
            fn lex_lt(&self, o: &Self) -> Option<bool> {
                $(
                    let lt = $crate::btree::bkey::LexLt::lex_lt(&{ let $s = self; $f }, &{ let $s = o; $f });
                    if lt.is_some() {
                        return lt;
                    }
                )+
                None
            }
        }

        impl PartialEq for $t {
            #[inline(always)]
            fn eq(&self, o: &Self) -> bool {
                $(({ let $s = self; $f }) == ({ let $s = o; $f }))&&+
            }
        }

        impl Eq for $t {}

        impl PartialOrd for $t {
            #[inline(always)]
            fn partial_cmp(&self, o: &Self) -> Option<core::cmp::Ordering> {
                Some(self.cmp(o))
            }
            #[inline(always)]
            fn lt(&self, o: &Self) -> bool { $crate::btree::bkey::LexLt::lex_lt(self, o).unwrap_or(false) }
            #[inline(always)]
            fn le(&self, o: &Self) -> bool { $crate::btree::bkey::LexLt::lex_lt(self, o).unwrap_or(true) }
            #[inline(always)]
            fn gt(&self, o: &Self) -> bool { $crate::btree::bkey::LexLt::lex_lt(o, self).unwrap_or(false) }
            #[inline(always)]
            fn ge(&self, o: &Self) -> bool { $crate::btree::bkey::LexLt::lex_lt(o, self).unwrap_or(true) }
        }

        impl Ord for $t {
            #[inline(always)]
            fn cmp(&self, o: &Self) -> core::cmp::Ordering {
                match $crate::btree::bkey::LexLt::lex_lt(self, o) {
                    None        => core::cmp::Ordering::Equal,
                    Some(true)  => core::cmp::Ordering::Less,
                    Some(false) => core::cmp::Ordering::Greater,
                }
            }
        }
    };
}
pub(crate) use lex_order;

macro_rules! bpos_cmp {
    ($t:ty) => {
        lex_order!($t, |p| p.inode(), p.offset(), p.snapshot());

        impl Hash for $t {
            fn hash<H: Hasher>(&self, h: &mut H) {
                (self.inode(), self.offset(), self.snapshot()).hash(h)
            }
        }
    };
}

macro_rules! bpos_partial_cmp {
    ($l:ty, $r:ty) => {
        impl PartialEq<$r> for $l {
            #[inline(always)]
            fn eq(&self, o: &$r) -> bool { Bpos::from(*self) == Bpos::from(*o) }
        }

        impl PartialOrd<$r> for $l {
            #[inline(always)]
            fn partial_cmp(&self, o: &$r) -> Option<Ordering> { Bpos::from(*self).partial_cmp(&Bpos::from(*o)) }
            #[inline(always)]
            fn lt(&self, o: &$r) -> bool { Bpos::from(*self) < Bpos::from(*o) }
            #[inline(always)]
            fn le(&self, o: &$r) -> bool { Bpos::from(*self) <= Bpos::from(*o) }
            #[inline(always)]
            fn gt(&self, o: &$r) -> bool { Bpos::from(*self) > Bpos::from(*o) }
            #[inline(always)]
            fn ge(&self, o: &$r) -> bool { Bpos::from(*self) >= Bpos::from(*o) }
        }
    };
}

bpos_cmp!(Bpos);
bpos_cmp!(DiskBpos);
bpos_partial_cmp!(Bpos, DiskBpos);
bpos_partial_cmp!(DiskBpos, Bpos);

#[inline(always)]
pub fn bpos_eq(l: &impl BposFields, r: &impl BposFields) -> bool {
    (l.inode(), l.offset(), l.snapshot()) == (r.inode(), r.offset(), r.snapshot())
}

#[inline(always)]
pub fn bkey_eq(l: impl BposFields, r: impl BposFields) -> bool {
    l.inode() == r.inode() && l.offset() == r.offset()
}

#[inline(always)]
pub fn bkey_lt(l: impl BposFields, r: impl BposFields) -> bool {
    if l.inode() != r.inode() {
        l.inode() < r.inode()
    } else {
        l.offset() < r.offset()
    }
}

#[inline(always)]
pub fn bkey_le(l: impl BposFields, r: impl BposFields) -> bool {
    if l.inode() != r.inode() {
        l.inode() < r.inode()
    } else {
        l.offset() <= r.offset()
    }
}

#[inline(always)]
pub fn bkey_gt(l: impl BposFields, r: impl BposFields) -> bool {
    bkey_lt(r, l)
}

#[inline(always)]
pub fn bkey_ge(l: impl BposFields, r: impl BposFields) -> bool {
    bkey_le(r, l)
}

#[inline]
pub fn bkey_min<P: BposFields>(l: P, r: P) -> P {
    if bkey_lt(l, r) { l } else { r }
}
