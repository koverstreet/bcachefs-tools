// SPDX-License-Identifier: GPL-2.0
//! What an enum is named: Names, which #[stable_enum] implements for each, by
//! its variants' names.
//!
//! A static description, not a visitor: VALUES is its labelled variants,
//! NAMES their names, and a value with none is "(unknown 7)". NAMES is apart
//! from the values so what doesn't have the type - an option's choices, to
//! the tools - can still list them.
//!
//! What prints them is generic code over that, not code per enum: #[stable_enum]'s
//! ToText for an open enum is a call to prt_name(), one copy, and #[inline] -
//! an enum nothing prints costs nothing.

use core::ffi::CStr;
use core::fmt::Display;

use crate::util::Printbuf;

pub trait Names: Copy + PartialEq + 'static {
    /// Each labelled variant, in the list's order.
    const VALUES: &'static [Self];
    /// Their names: NAMES[i] is VALUES[i]'s.
    const NAMES: &'static [&'static str];
}

/// @v's place in T::VALUES, and T::NAMES.
pub fn index_of<T: Names>(v: T) -> Option<usize> {
    T::VALUES.iter().position(|&e| e == v)
}

/// @v's name.
pub fn name_of<T: Names>(v: T) -> Option<&'static str> {
    index_of(v).map(|i| T::NAMES[i])
}

/// The value named @name.
pub fn value_of<T: Names>(name: &str) -> Option<T> {
    T::NAMES.iter().position(|&n| n == name).map(|i| T::VALUES[i])
}

/// @v's name, or "(unknown @bits)".
pub fn prt_name<T: Names>(out: &mut Printbuf, v: T, bits: impl Display) {
    match name_of(v) {
        Some(name) => write!(out, "{name}"),
        None       => write!(out, "(unknown {bits})"),
    };
}

// ── As C strings ─────────────────────────────────────────────────────────

/// The length of @names, each NUL terminated.
pub const fn nul_len(names: &[&str]) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < names.len() {
        len += names[i].len() + 1;
        i += 1;
    }
    len
}

/// @names, each NUL terminated, in order.
pub const fn nul_names<const B: usize>(names: &[&str]) -> [u8; B] {
    let mut buf = [0; B];
    let (mut i, mut at) = (0, 0);
    while i < names.len() {
        let name = names[i].as_bytes();
        let mut j = 0;
        while j < name.len() {
            buf[at + j] = name[j];
            j += 1;
        }
        at += name.len() + 1;
        i += 1;
    }
    buf
}

/// @T's NAMES as C strings, in its order - index_of()'s: for what wants
/// &CStr, debugfs's directory names. Built at compile time: the names, NUL
/// terminated, in a static of their own, and the table into it.
#[macro_export]
macro_rules! cstr_names {
    ($t:ty) => {{
        const N: &[&str] = <$t as $crate::util::names::Names>::NAMES;
        static BUF: [u8; $crate::util::names::nul_len(N)] = $crate::util::names::nul_names(N);
        $crate::util::names::cstr_table::<{ N.len() }>(&BUF)
    }};
}

/// nul_names()'s @buf, as C strings.
pub const fn cstr_table<const N: usize>(buf: &'static [u8]) -> [&'static CStr; N] {
    let mut t = [c""; N];
    let (mut i, mut at) = (0, 0);
    while i < N {
        t[i] = match CStr::from_bytes_until_nul(buf.split_at(at).1) {
            Ok(name) => name,
            Err(_)   => panic!("nul_names() without its NUL"),
        };
        at += t[i].count_bytes() + 1;
        i += 1;
    }
    t
}
