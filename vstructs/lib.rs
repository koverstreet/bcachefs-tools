// SPDX-License-Identifier: GPL-2.0
//! Variable-size structs: vstructs.h's, and C's flexible array members.
//!
//! A C struct ending in a flexible array member - `u8 devs[]`, `u64
//! _data[]` - runs past sizeof, as far as its own count says:
//! vstruct_bytes() from u64s, replicas_entry_bytes() from nr_devs. C trusts
//! the count, having validated it where the bytes came in.
//!
//! Here the bound travels with the reference. A reference claims its bytes,
//! so one is made at the value's own size, from a buffer or from a pointer
//! to its header: never by widening a &T, which reaches only the T, and never
//! from fewer bytes than the header.
//!
//! What a variable-size type can be, most general first:
//!  - Unsized: a DST of ours made from a byte count, its reference fat - an
//!    unsized vstruct, a #[counted] array, a #[whole] or #[grown] value.
//!  - SelfSized: one whose head says how long it is, so its address alone
//!    reaches all of it - an unsized vstruct, a DstArray, a struct ending in
//!    one (#[derive(SelfSized)]). Its head is DstHead's, Head<T>.
//!  - A container: a vstruct whose entries follow its start[], its tail a
//!    List of them, in its state: x.start.iter().
//!
//! Lengths. SetLen is how a DST's head says its length, as far as its
//! count's type can - Count::MAX - and is written only by what builds or
//! resizes one, in dst_room.rs. A value whose container says how long it is,
//! a key's or an arm's, has a SetLen that says nothing. DstDefault is a T
//! whose head's Default is one: a deleted key, an empty section; a typed key,
//! longer than no value, has none.
//!
//! What's trusted: Plain, that any bytes are a valid value - which
//! #[derive(Plain)] checks at compile time, and zerocopy's FromBytes for the
//! types we define - and, for a reference from a pointer to its header, the
//! count a family's from_thin() reads, which #[unsized_vstruct] and
//! #[counted] generate from the field the struct declares.
//!
//! Storage is made of Units, Plain values - or Align8, eight bytes whose only
//! meaning is the alignment storage needs.
//!
//! A key is thin - its size is its k.u64s, not its reference's - and walked
//! as a key, an AnyKey, in its container's state.
//!
//! A value shorter than its type, written before the type grew, can't be a
//! &T: it's a View, reading only its own bytes, the fields past its end zero;
//! or, for a #[grown] family, its DST - the fields every value has, then the
//! bytes there are.
//!
//! vstructs.h, and where it goes:
//!  - vstruct_bytes(), replicas_entry_bytes(): SelfSized::bytes()
//!  - devs[]: #[counted]
//!  - vstruct_for_each(), vstruct_next(), vstruct_last(): entries()

// no_std comes from the kernel builds' command lines, as fs/mod.rs says.
// Whole isn't InPlace, by a negative impl, which a family's impls for X<Whole>
// and for X<S: InPlace> rely on to not overlap; Plain's impls overlap as a
// #[marker] trait's. AllocError is allocator_api's; DstRoom and DstRoomIn
// take the filesystem's methods by rustc_attrs (#[incoherent]). Storage's Err
// is NoRoom unless it says otherwise (associated_type_defaults).
#![feature(allocator_api, marker_trait_attr, negative_impls, rustc_attrs, with_negative_coherence,
           associated_type_defaults)]
// IntRepr's Bits: a machine integer - ZeroablePrimitive, core's bound for them.
#![feature(nonzero_internals)]
#![allow(internal_features)]
// The kernel build's cfgs are its .config's, which this crate doesn't declare,
// as fs/mod.rs says.
#![cfg_attr(kernel, allow(unexpected_cfgs))]
// bug!()'s trap
#![cfg_attr(kernel, feature(core_intrinsics, const_eval_select))]

/// C's BUG(): in the kernel a trap and its __bug_table entry, so the oops
/// names the call site's file and line, as C's does - no message; in userspace
/// a panic.
#[macro_export]
macro_rules! bug {
    () => {{
        #[cfg(kernel)]
        {
            const fn in_const() -> ! {
                ::core::panic!("BUG")
            }
            #[inline(always)]
            fn at_rt() -> ! {
                #[macro_use]
                mod bug_asm {
                    include!(concat!(env!("BCACHEFS_GEN_DIR"), "/bug_asm.rs"));
                }
                bug_site_trap!($crate)
            }
            ::core::intrinsics::const_eval_select((), in_const, at_rt)
        }
        #[cfg(not(kernel))]
        panic!("BUG")
    }};
}

#[cfg(kernel)]
#[doc(hidden)]
#[inline(always)]
pub fn abort() -> ! {
    #[cfg(bch_abort_immediate)]
    { core::intrinsics::abort_immediate() }
    #[cfg(not(bch_abort_immediate))]
    { core::intrinsics::abort() }
}

// The kernel build's panic!(), assert!()s and unreachable!(): bug!(), bug_on!(),
// their messages type-checked, not built - a test and a trap, where a
// formatted panic is dozens of bytes of argument setup. Written out at each
// crate root, before its modules: a macro-expanded macro_rules! can't shadow
// the prelude's. fs/mod.rs has the same.
#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! panic {
    () => { crate::bug!() };
    ($($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug!()
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! unreachable {
    () => { crate::bug!() };
    ($($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug!()
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert {
    ($cond:expr $(,)?) => { crate::bug_on!(!$cond) };
    ($cond:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug_on!(!$cond)
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert_eq {
    ($l:expr, $r:expr $(,)?) => {
        match (&$l, &$r) { (l, r) => crate::bug_on!(!(*l == *r)) }
    };
    ($l:expr, $r:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        match (&$l, &$r) { (l, r) => crate::bug_on!(!(*l == *r)) }
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert_ne {
    ($l:expr, $r:expr $(,)?) => {
        match (&$l, &$r) { (l, r) => crate::bug_on!(*l == *r) }
    };
    ($l:expr, $r:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        match (&$l, &$r) { (l, r) => crate::bug_on!(*l == *r) }
    }};
}

/// C's BUG_ON().
#[macro_export]
macro_rules! bug_on {
    ($cond:expr) => {
        if $cond {
            $crate::bug!()
        }
    };
}

pub mod dst_room;
mod list;
mod state;
pub mod typeinfo;

pub use list::*;
pub use state::*;

use bcachefs_data_structures::invariant;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::fmt::Debug;
use pin_init::Zeroable;

/// Every byte of every value initialized - no padding, and no variant that
/// leaves some unwritten, as a None in a niche can - so a value can be
/// loaded as an integer, as a Volatile's word is. Plain is; so are a bool,
/// a closed enum and a pointer, which not every bit pattern is a value of.
/// #[derive(NoUninit)] checks a struct's fields as #[derive(Plain)] does.
/// A marker, so its impls may overlap: every Plain is one, and so is an
/// array of any.
///
/// # Safety
/// Every byte of every value of Self is initialized.
#[marker]
pub unsafe trait NoUninit {}

unsafe impl<T: Plain + ?Sized> NoUninit for T {}

macro_rules! no_uninit {
    ($($t:ty),*) => { $(unsafe impl NoUninit for $t {})* };
}
no_uninit!(bool, usize, isize);
unsafe impl<T> NoUninit for *mut T {}
unsafe impl<T> NoUninit for *const T {}
unsafe impl<T: NoUninit, const N: usize> NoUninit for [T; N] {}
unsafe impl<T: NoUninit> NoUninit for [T] {}

/// Nothing, at compile time, if @T is NoUninit: what #[derive(NoUninit)]
/// checks a type's fields with.
pub const fn assert_no_uninit<T: NoUninit>() {}

/// Never all zeroes, and all of it says so: an Option of it is as long, None
/// its zeroes - so that's NoUninit too. NonNull, a reference and NonZero are;
/// #[derive(NonZeroWord)] checks a #[repr(transparent)] struct over one.
///
/// # Safety
/// All zeroes isn't a Self, and Option<Self> is laid out as Self with None
/// all zeroes.
pub unsafe trait NonZeroWord {}

unsafe impl<T> NonZeroWord for core::ptr::NonNull<T> {}
unsafe impl<T> NonZeroWord for &T {}

macro_rules! non_zero_word {
    ($($t:ty),*) => { $(
        unsafe impl NonZeroWord for core::num::NonZero<$t> {}
        unsafe impl NonZeroPlain for core::num::NonZero<$t> {}
    )* };
}
non_zero_word!(u8, u16, u32, u64, usize);

unsafe impl<T: NonZeroWord> NoUninit for Option<T> {}

/// A NonZeroWord whose every other bit pattern is one - a NonZero's: an
/// Option of it is Plain, None its zeroes.
///
/// # Safety
/// Every bit pattern of size_of::<Self>() bytes but all zeroes is a Self.
pub unsafe trait NonZeroPlain: NonZeroWord {}

unsafe impl<T: NonZeroPlain> Plain for Option<T> {}

/// Plain data: any bytes are a valid value, and every byte of one is part of
/// a field - so a value can be read from bytes, and its bytes read back.
///
/// # Safety
/// Every bit pattern of a Self's bytes - size_of_val()'s, for a DST - must
/// be a valid Self, and Self must have no padding.
pub unsafe trait Plain: NoUninit {}

// no bytes
unsafe impl<T: ?Sized> Plain for PhantomData<T> {}
unsafe impl<T: Plain, const N: usize> Plain for [T; N] {}
unsafe impl<T: Plain> Plain for [T] {}

// A bitmap of words: unpadded, and any bits are a set. usize isn't Plain - a
// width that differs by machine is no format - but a bitmap of them is only
// in memory.
unsafe impl<O: bitvec::order::BitOrder, const N: usize> Plain for bitvec::array::BitArray<[usize; N], O> {}
unsafe impl<T: Plain + bitvec::store::BitStore, O: bitvec::order::BitOrder, const N: usize> Plain
    for bitvec::array::BitArray<[T; N], O> {}

/// Nothing, at compile time, if @T is Plain: what #[derive(Plain)] and
/// #[bitfield] check a type's fields with (cstruct-macros' vstructs.rs).
pub const fn assert_plain<T: Plain>() {}

/// The sized @T at the start of @b - an extent entry's arm, from the entry's
/// bytes: None if they're too few for one, or not aligned for it.
pub fn cast_plain<T: Plain>(b: &[u8]) -> Option<&T> {
    // SAFETY: a T's bytes are there, aligned; T is Plain, so any bytes are one
    (b.len() >= size_of::<T>() && b.as_ptr() as usize % align_of::<T>() == 0)
        .then(|| unsafe { &*b.as_ptr().cast::<T>() })
}

/// cast_plain(), mutably: what's written through it is a T's fields, every
/// byte, so @b is still bytes.
pub fn cast_plain_mut<T: Plain>(b: &mut [u8]) -> Option<&mut T> {
    // SAFETY: as cast_plain(); Plain has no padding, so writing a T leaves
    // no byte of @b uninitialized
    (b.len() >= size_of::<T>() && b.as_ptr() as usize % align_of::<T>() == 0)
        .then(|| unsafe { &mut *b.as_mut_ptr().cast::<T>() })
}

/// @b as a slice of Plain @T: None if they're not aligned for one, or not a
/// whole number of them.
pub fn cast_plain_slice<T: Plain>(b: &[u8]) -> Option<&[T]> {
    // SAFETY: aligned, and exactly that many T's bytes; T is Plain, so any
    // bytes are one
    (b.as_ptr() as usize % align_of::<T>() == 0 && b.len() % size_of::<T>() == 0)
        .then(|| unsafe { core::slice::from_raw_parts(b.as_ptr().cast::<T>(), b.len() / size_of::<T>()) })
}

/// cast_plain_slice(), mutably.
pub fn cast_plain_slice_mut<T: Plain>(b: &mut [u8]) -> Option<&mut [T]> {
    // SAFETY: as cast_plain_slice(); Plain has no padding, so writing a T
    // leaves no byte of @b uninitialized
    (b.as_ptr() as usize % align_of::<T>() == 0 && b.len() % size_of::<T>() == 0)
        .then(|| unsafe { core::slice::from_raw_parts_mut(b.as_mut_ptr().cast::<T>(), b.len() / size_of::<T>()) })
}

/// The Plain @T's that fit whole in @w: a table kept in a buffer of u64s. T is
/// no more aligned than a u64, so no check can fail.
pub fn cast_words<T: Plain>(w: &[u64]) -> &[T] {
    const { assert!(align_of::<T>() <= align_of::<u64>() && size_of::<T>() != 0) };
    // SAFETY: u64 aligned, so T aligned; that many T's bytes, all initialized;
    // T is Plain, so any bytes are one
    unsafe { core::slice::from_raw_parts(w.as_ptr().cast::<T>(), size_of_val(w) / size_of::<T>()) }
}

/// cast_words(), mutably.
pub fn cast_words_mut<T: Plain>(w: &mut [u64]) -> &mut [T] {
    const { assert!(align_of::<T>() <= align_of::<u64>() && size_of::<T>() != 0) };
    // SAFETY: as cast_words(); Plain has no padding, so writing a T leaves no
    // byte of @w uninitialized
    unsafe { core::slice::from_raw_parts_mut(w.as_mut_ptr().cast::<T>(), size_of_val(w) / size_of::<T>()) }
}

/// @v's bytes, every one - to write it into bytes that needn't be aligned for
/// it; or a slice's, to read records out of a buffer of u64s. Reading them
/// needs them all initialized, NoUninit, not that any bytes are a value.
pub fn plain_bytes<T: NoUninit + ?Sized>(v: &T) -> &[u8] {
    // SAFETY: NoUninit - every byte initialized
    unsafe { core::slice::from_raw_parts((v as *const T).cast(), size_of_val(v)) }
}

/// plain_bytes(), to write: any bytes written are a Plain value.
pub fn plain_bytes_mut<T: Plain + ?Sized>(v: &mut T) -> &mut [u8] {
    let len = size_of_val(v);
    // SAFETY: Plain - every byte a field's, and any bytes a value
    unsafe { core::slice::from_raw_parts_mut((v as *mut T).cast(), len) }
}

/// The plain T at the start of @b, by value, at any alignment: an error if
/// @b is shorter than it.
pub fn read_plain<T: Plain>(b: &[u8]) -> Result<T, VStructError> {
    if b.len() < size_of::<T>() {
        return Err(VStructError::Overrun { ty: core::any::type_name::<T>(), want: size_of::<T>(), have: b.len() });
    }
    // SAFETY: a T's bytes are there, and any bytes are one
    Ok(unsafe { b.as_ptr().cast::<T>().read_unaligned() })
}

/// The @T at byte @at of @rest - a field a grown type gained, from the bytes
/// past its floor (#[grown]) - or as much of it as there is, the rest zero,
/// as for a value written before the type had it.
pub fn read_past<T: Plain>(rest: &[u8], at: usize) -> T {
    let have = rest.get(at..).unwrap_or_default();
    let n = have.len().min(size_of::<T>());
    let mut v = MaybeUninit::<T>::zeroed();
    // SAFETY: @n of @T's bytes, from @have, which has them; T is Plain, so
    // any bytes - these, then zeroes - are one
    unsafe {
        core::ptr::copy_nonoverlapping(have.as_ptr(), v.as_mut_ptr().cast::<u8>(), n);
        v.assume_init()
    }
}

#[derive(Clone, Copy, Zeroable)]
#[repr(C, align(8))]
pub struct Align8([u8; 8]);

unsafe impl Plain for Align8 {}

pub trait Unit: Plain + Copy + Zeroable + 'static {}

impl<T: Plain + Copy + Zeroable + 'static> Unit for T {}

/// What a value reads as: a little-endian integer's integer, an array's
/// elements' - itself, for anything else. The one conversion a type has,
/// where From and Into allow any number, so generic code can make it without
/// being told the type: a View's get() returns it and set() takes it, and a
/// field reads as a u32, not a Le32 to get() again.
pub trait Native: Sized {
    type Native;
    fn to_native(self) -> Self::Native;
    fn from_native(n: Self::Native) -> Self;
}

impl<T: Native, const N: usize> Native for [T; N] {
    type Native = [T::Native; N];
    fn to_native(self) -> Self::Native { self.map(T::to_native) }
    fn from_native(n: Self::Native) -> Self { n.map(T::from_native) }
}

/// A value stored as an integer: which machine integer - Bits, its own - and
/// which of those are values of it. #[stable_enum]'s are its enums' const
/// fns, which a const context calls.
pub trait IntRepr: Copy {
    type Bits: IntRepr + core::num::ZeroablePrimitive;
    const SIGNED: bool = <Self::Bits as IntRepr>::SIGNED;

    fn into_bits(self) -> Self::Bits;
    fn try_from_bits(v: Self::Bits) -> Option<Self>;
}

/// An IntRepr every integer of which is one of its values: an integer, an
/// open enum, a set.
pub trait Total: IntRepr {}

/// The machine integers: each its own Native, IntRepr and TypeInfo - and
/// Plain, but usize and isize, whose width is the platform's, which no
/// format's is.
macro_rules! machine_int {
    ($($t:ty: $signed:literal),*) => { $(
        unsafe impl Plain for $t {}
        impl Native for $t {
            type Native = Self;
            fn to_native(self) -> Self { self }
            fn from_native(n: Self) -> Self { n }
        }
        machine_int!(@sized $t: $signed);
    )* };
    (@sized $($t:ty: $signed:literal),*) => { $(
        impl IntRepr for $t {
            type Bits = $t;
            const SIGNED: bool = $signed;
            fn into_bits(self) -> $t { self }
            fn try_from_bits(v: $t) -> Option<$t> { Some(v) }
        }
        impl Total for $t {}
        impl typeinfo::TypeInfo for $t {
            const INFO: &'static typeinfo::StructInfo =
                &typeinfo::int_info::<$t>(stringify!($t), typeinfo::Endian::Native);
        }
    )* };
}
machine_int!(u8: false, u16: false, u32: false, u64: false, u128: false,
             i8: true, i16: true, i32: true, i64: true, i128: true);
machine_int!(@sized usize: false, isize: true);

/// zerocopy's byte order integers: an integer's bytes, any of which are one,
/// in their byte order.
macro_rules! byteorder_int {
    ($($t:ident: $n:ty),*) => { $(
        unsafe impl<O: zerocopy::byteorder::ByteOrder> Plain for zerocopy::byteorder::$t<O> {}
        impl<O: zerocopy::byteorder::ByteOrder> Native for zerocopy::byteorder::$t<O> {
            type Native = $n;
            fn to_native(self) -> $n { self.get() }
            fn from_native(n: $n) -> Self { Self::new(n) }
        }
        impl<O: zerocopy::byteorder::ByteOrder> typeinfo::TypeInfo for zerocopy::byteorder::$t<O> {
            const INFO: &'static typeinfo::StructInfo = &typeinfo::int_info::<$n>(stringify!($t), match O::ORDER {
                zerocopy::byteorder::Order::LittleEndian => typeinfo::Endian::Little,
                zerocopy::byteorder::Order::BigEndian    => typeinfo::Endian::Big,
            });
        }
    )* };
}
byteorder_int!(U16: u16, U32: u32, U64: u64, U128: u128, I16: i16, I32: i32, I64: i64, I128: i128);

impl IntRepr for bool {
    type Bits = u8;

    fn into_bits(self) -> u8 {
        self.into()
    }

    fn try_from_bits(v: u8) -> Option<bool> {
        match v {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

/// Bytes that can't be the value read from them: they don't hold its header,
/// aligned, or as many as its count says. What from_bytes() and the checked
/// walks return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VStructError {
    /// They don't hold @ty's header, or what it says: @want bytes, @have.
    Overrun { ty: &'static str, want: usize, have: usize },
    /// They aren't aligned for @ty, which needs @align.
    Misaligned { ty: &'static str, align: usize },
    /// @ty's header says it's @len bytes, fewer than the @min any @ty is - a
    /// header, and any value its type always has: a walk would never get past
    /// a header that short.
    Short { ty: &'static str, len: usize, min: usize },
    /// @ty's header says it's @len bytes, which no @ty is: not a whole number
    /// of its tail's elements, or of its alignment.
    Ragged { ty: &'static str, len: usize },
    /// Its tag is @tag, of which its Measure's table has no length.
    UnknownTag { ty: &'static str, tag: u64 },
    /// @ty, a section of a value, starts at @at, before @end, where what's
    /// before it ends - the value's fields, or the section before.
    Overlap { ty: &'static str, at: usize, end: usize },
}

impl core::fmt::Display for VStructError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::Overrun { ty, want, have } =>
                write!(f, "{ty}: {want} bytes, but only {have} hold it"),
            Self::Misaligned { ty, align } =>
                write!(f, "{ty}: bytes not aligned to {align}"),
            Self::Short { ty, len, min } =>
                write!(f, "{ty}: its header says {len} bytes, fewer than the {min} any is"),
            Self::Ragged { ty, len } =>
                write!(f, "{ty}: its header says {len} bytes, not a whole number of its elements or alignment"),
            Self::UnknownTag { ty, tag } =>
                write!(f, "{ty}: of type {tag}, which its table has no length for"),
            Self::Overlap { ty, at, end } =>
                write!(f, "{ty}: at byte {at}, before {end}, where what's before it ends"),
        }
    }
}

impl core::error::Error for VStructError {}

/// A DST's head: what precedes its tail, and what it derefs to. For an
/// unsized vstruct or a #[counted] type, the struct as written - the header,
/// its tail a zero-length flexible array; a grown type's floor; a DstArray's
/// header.
pub trait DstHead {
    type Head;
}

/// T's head, by T's name: what a pointer to one, and a struct that embeds
/// one, names.
pub type Head<T> = <T as DstHead>::Head;

/// A DST of ours, in a state: a sized head's fields, inline, then its tail -
/// a slice. Its references are fat, with the tail's length, so a reference
/// reaches every byte of the value and none past it. It derefs to its head,
/// to read; never mutably, so no count - the head's, or an embedded
/// header's - can be rewritten from outside what holds the value, and its
/// fields that hold one are private. An unsized vstruct's head is the
/// struct as written, its header, whose count says how long the value is
/// (#[unsized_vstruct]); a grown type's is its floor, the value as long as
/// what holds it says (#[grown]).
///
/// A key value's, whose header is the struct as written, rounded up into its
/// tail's first bytes - bch_inode's fields end at 14, its size is 16 - has its
/// tail from where it starts, TAIL, inside its head (#[whole(tail = ..)]).
///
/// Its layout, only: what bytes are a value is Plain's, or validation's.
///
/// # Safety
/// Self is its head's fields, then its tail at TAIL - where the head ends, or
/// within it; from_raw() and from_raw_mut() make a pointer to all of @bytes,
/// which are no fewer than MIN_BYTES - a sized Self's, to its first
/// size_of::<Self>(), its MIN_BYTES: a reference from it claims them, and
/// none past, if they're a whole number of ALIGN long too. MIN_BYTES is no
/// fewer than its head's size, and ALIGN is its head's alignment.
pub unsafe trait Unsized {
    /// What its tail holds.
    type Elem: Plain;

    /// Where its tail starts.
    const TAIL: usize;

    /// The fewest bytes a reference from it claims: a sized Self's size, an
    /// unsized one's head's.
    const MIN_BYTES: usize;

    /// Its alignment, its head's: what align_of() can't say of a DST.
    const ALIGN: usize;

    /// The value at @p, @bytes long.
    fn from_raw(p: *const u8, bytes: usize) -> *const Self;

    /// The value at @p, @bytes long, mutably.
    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self;
}

unsafe impl<E: Plain> Unsized for [E] {
    type Elem = E;
    const TAIL: usize = 0;
    const MIN_BYTES: usize = 0;
    const ALIGN: usize = align_of::<E>();

    fn from_raw(p: *const u8, bytes: usize) -> *const Self {
        core::ptr::slice_from_raw_parts(p.cast::<E>(), bytes / size_of::<E>())
    }

    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
        core::ptr::slice_from_raw_parts_mut(p.cast::<E>(), bytes / size_of::<E>())
    }
}

/// A type whose value says how long it is: so a thin pointer, the value's
/// address alone, reaches all of one (util/thin.rs's pointer types). A DST
/// whose head records its length - or a sized type that says so, its length
/// its type's.
///
/// # Safety
/// from_thin() of the address of a valid Self is a pointer to all of it. What
/// it reads to say how long it is can't change through a &Self, nor a &mut
/// Self. len_in() of bytes it says hold a Self says no fewer than from_thin()'s
/// pointer to it spans: a room derefs what len_in() passed.
pub unsafe trait SelfSized {
    /// Its alignment, which align_of() can't say of a DST.
    const ALIGN: usize;

    /// The fewest bytes a value is: what from_thin() reads to say how long
    /// it is, at least.
    const MIN_BYTES: usize;

    /// The value at @p - a thin pointer, its address - as long as it says.
    ///
    /// # Safety
    /// @p points to a valid Self.
    unsafe fn from_thin(p: *const ()) -> *const Self;

    /// How many of @b's bytes the value at their start spans: an error if
    /// they don't hold its head, aligned, or as many as it says, or it says a
    /// length no value is. What holds one in bytes - a room - asks this before
    /// from_thin().
    fn len_in(b: &[u8]) -> Result<usize, VStructError>;

    /// The bytes this value spans: vstruct_bytes().
    fn bytes(&self) -> usize {
        size_of_val(self)
    }

    /// Its 512 byte sectors, whole blocks of 512 << @block_bits:
    /// vstruct_sectors().
    fn sectors(&self, block_bits: u32) -> usize {
        self.bytes().next_multiple_of(512 << block_bits) >> 9
    }
}

/// The greater of two alignments, in a const: Ord::max() isn't const.
pub const fn align_max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

pub trait SetLen: DstHead {
    const MAX_BYTES: usize;

    fn set_len(h: &mut Self::Head, bytes: usize);

    #[track_caller]
    fn fits(bytes: usize) -> usize {
        assert!(bytes <= Self::MAX_BYTES, "{bytes} bytes, past a {}'s {}",
                core::any::type_name::<Self>(), Self::MAX_BYTES);
        bytes
    }
}

pub trait DstDefault: SelfSized + SetLen<Head: Default + Plain> {}

/// The head of a #[counted] family - a header, and an array it counts in
/// elements: the family's type in state S, X<S>, by its head - for what
/// holds a value's bytes to hand it out as: an ioctl's buffer, Unvalidated,
/// the count checked against them; a tagged union whose arm it is, in the
/// union's state. And for what has the head apart from its array - copied
/// in, the array still in user memory; given by value, the array to put past
/// it: where the array starts and what it holds are X<S>'s, its Unsized
/// TAIL and Elem, and how many, the head's.
pub trait CountedHead: Plain {
    type Of<S: State>: ?Sized + Unsized + DstHead<Head = Self>;

    /// How many elements its array holds, by its count.
    fn nr(&self) -> usize;
}

/// A header and the array after it, counted in elements: C's `T name[]`, as
/// a DST - a #[counted] type, a DstArray.
pub trait FlexArray: SelfSized + DstHead {
    /// What the array holds.
    type Elem;

    /// How many elements it holds, by its header's count.
    fn nr(&self) -> usize;
}

/// A header and u64s after it holding DSTs - entries, keys: vstructs.h's, an
/// #[unsized_vstruct].
pub trait VStruct: SelfSized + DstHead<Head: Plain> {
    /// Its bytes, every one.
    fn as_bytes(&self) -> &[u8];
}

/// A count a header's field holds - u64s, nr_devs - as a usize: a plain
/// integer, or one of C's little-endian ones.
pub trait Count: Sized {
    const MAX: usize;

    fn count(&self) -> usize;
    /// @n as this count - None if it doesn't fit.
    fn from_count(n: usize) -> Option<Self>;
}

#[doc(hidden)]
pub const fn count_max_of(max: u128) -> usize {
    if max > usize::MAX as u128 { usize::MAX } else { max as usize }
}

/// The most the count @f takes out can say: Count::MAX, by its type, so a
/// field of a packed struct needs no reference. @f is never called.
pub const fn count_max<S, C: Count>(_f: fn(S) -> C) -> usize {
    C::MAX
}

/// The size of the field @f takes out - by its type, so a field of a packed
/// struct needs no reference. @f is never called.
pub const fn field_size<S, F>(_f: fn(S) -> F) -> u64 {
    core::mem::size_of::<F>() as u64
}

macro_rules! count {
    ($($t:ty),*) => { $(impl Count for $t {
        const MAX: usize = count_max_of(<$t>::MAX as u128);
        fn count(&self) -> usize { *self as usize }
        fn from_count(n: usize) -> Option<Self> { n.try_into().ok() }
    })* };
}
count!(u8, u16, u32, u64);

// zerocopy's, aligned to 1: a packed struct's
macro_rules! count_zerocopy_le {
    ($($t:ident $p:ty),*) => { $(impl Count for zerocopy::byteorder::little_endian::$t {
        const MAX: usize = count_max_of(<$p>::MAX as u128);
        fn count(&self) -> usize { self.get() as usize }
        fn from_count(n: usize) -> Option<Self> { Some(Self::new(n.try_into().ok()?)) }
    })* };
}
count_zerocopy_le!(U16 u16, U32 u32, U64 u64);

/// vstruct!(unsized T_head, u64s), for an unsized vstruct - what
/// #[unsized_vstruct(u64s = ..)] makes: @u64s is its header's count of the
/// u64s past the header; hdr.u64s, past the header @hdr it embeds first;
/// `start = 0` where the count includes the header, as a superblock
/// field's does. Each state's length is its reference's, size_of_val(). A
/// count of its own reads as u64s(), on the header, which each state derefs
/// to, and is set by set_u64s() on a header alone: no state derefs to it
/// mutably, so it's set only by what has the room for it.
#[macro_export]
macro_rules! vstruct {
    (unsized $head:ident, $($args:tt)*) => {
        $crate::vstruct!(@start $head, $($args)*);
        $crate::vstruct!(@count $head, $($args)*);

        // its length - a count of u64s from a u64 aligned start, as @aligned
        // asserts - is a whole number of its alignment, its head's, if that's
        // no more than 8: so a reference to one, as long as size_of_val(),
        // claims none past it, whatever its tail holds
        const _: () = assert!(::core::mem::align_of::<$head>() <= 8,
            concat!(stringify!($head), ": counted in u64s, so aligned to no more than 8"));
    };
    (@count $head:ident, $count:ident $(, start = $start:expr)?) => {
        impl $head {
            /// Its count, as a usize.
            pub fn $count(&self) -> usize {
                $crate::Count::count(&{ self.$count })
            }

            /// Set its count, by what holds it, which has room for it; panics
            /// if its field can't hold @u64s.
            #[inline]
            pub fn set_u64s(&mut self, u64s: usize) {
                self.$count = $crate::Count::from_count(u64s).unwrap_or_else(||
                    $crate::count_overflow(stringify!($head), stringify!($count), u64s));
            }
        }
    };
    // counted past the header it embeds - a btree node's bset, its keys: the
    // count is that header's, read as it
    (@count $head:ident, $($embedded:tt)*) => {};
    // where the u64s it counts start
    (@start $t:ty, $($count:ident).+, start = $start:expr) => {
        $crate::vstruct!(@aligned $t, $start);
    };
    (@start $t:ty, $count:ident) => {
        $crate::vstruct!(@aligned $t, ::core::mem::size_of::<$t>());
    };
    (@start $t:ty, $hdr:ident . $count:ident) => {
        $crate::vstruct!(@aligned $t,
            ::core::mem::offset_of!($t, $hdr) + $crate::field_size(|p: $t| p.$hdr) as usize);
    };
    (@aligned $t:ty, $start:expr) => {
        const _: () = assert!(($start) % 8 == 0, concat!(stringify!($t), ": a vstruct's u64s start u64 aligned"));
    };
}

// Out of line: set_u64s() is on the btree's insert path
#[cold]
#[inline(never)]
pub fn count_overflow(head: &str, field: &str, u64s: usize) -> ! {
    panic!("{head}: {u64s} u64s don't fit in its {field}")
}

/// How many of @bytes the T at their start spans, as many as @len says its
/// head claims - a T's SelfSized::len_in(), @len its own: an error if they
/// don't hold its head, aligned, or that many, or it claims fewer than the
/// least T, or a length no T is.
pub fn len_at<T>(bytes: &[u8], len: impl FnOnce(&T::Head) -> usize) -> Result<usize, VStructError>
where
    T: Unsized + DstHead<Head: Plain> + ?Sized,
{
    let ty = core::any::type_name::<T>();
    let head = size_of::<T::Head>();
    let len = len(cast_plain::<T::Head>(bytes)
        .ok_or_else(|| match bytes.len() < head {
            true  => VStructError::Overrun { ty, want: head, have: bytes.len() },
            false => VStructError::Misaligned { ty, align: align_of::<T::Head>() },
        })?);
    if len < T::MIN_BYTES {
        return Err(VStructError::Short { ty, len, min: T::MIN_BYTES });
    }
    if len > bytes.len() {
        return Err(VStructError::Overrun { ty, want: len, have: bytes.len() });
    }
    if !fits::<T>(&bytes[..len]) {
        return Err(VStructError::Ragged { ty, len });
    }
    Ok(len)
}

/// How many of @bytes the sized T at their start spans, its size: a sized
/// T's SelfSized::len_in() - an error if they don't hold one, aligned.
pub fn sized_len_in<T>(bytes: &[u8]) -> Result<usize, VStructError> {
    let ty = core::any::type_name::<T>();
    if bytes.len() < size_of::<T>() {
        return Err(VStructError::Overrun { ty, want: size_of::<T>(), have: bytes.len() });
    }
    if bytes.as_ptr() as usize % align_of::<T>() != 0 {
        return Err(VStructError::Misaligned { ty, align: align_of::<T>() });
    }
    Ok(size_of::<T>())
}

/// The T at the start of @bytes, as many as its count says - an error if they
/// don't hold its header, aligned, or that many, or it says fewer than its
/// header: T::from_bytes(), for an Unvalidated T. Its length is len_in()'s,
/// and any bytes that long are a T.
pub fn from_bytes<T: SelfSized + Unsized + Plain + ?Sized>(bytes: &[u8]) -> Result<&T, VStructError> {
    let len = T::len_in(bytes)?;
    Ok(cast(&bytes[..len]).expect("as len_in() said"))
}

/// from_bytes(), mutably: T::from_bytes_mut().
pub fn from_bytes_mut<T: SelfSized + Unsized + Plain + ?Sized>(bytes: &mut [u8]) -> Result<&mut T, VStructError> {
    let len = T::len_in(bytes)?;
    Ok(cast_mut(&mut bytes[..len]).expect("as len_in() said"))
}

/// Whether @b can be a T, every byte of it: at least MIN_BYTES, aligned for
/// it, and a length a reference to one has - a whole number of its tail's
/// elements past the head, and of its alignment, the head's, so
/// size_of_val() is @b's length and the reference claims none past.
pub fn fits<T: Unsized + ?Sized>(b: &[u8]) -> bool {
    b.len() >= T::MIN_BYTES
        && b.as_ptr() as usize % T::ALIGN == 0
        && b.len() % T::ALIGN == 0
        && (b.len() - T::TAIL) % size_of::<T::Elem>() == 0
}

/// The longest of @len bytes a T can be: its head and as many whole tail
/// elements as fit, a multiple of its alignment - what cast() of a buffer
/// with a partial element at its end would take. None if not even its head
/// fits.
pub fn whole_len<T: Unsized + ?Sized>(len: usize) -> Option<usize> {
    let elem = size_of::<T::Elem>();
    let mut n = len.checked_sub(T::TAIL)?.checked_div(elem).unwrap_or(0);
    loop {
        let l = T::TAIL + n * elem;
        if l >= T::MIN_BYTES && l % T::ALIGN == 0 {
            return Some(l);
        }
        n = n.checked_sub(1)?;
    }
}

/// @b as a T, every byte of it - an arm, as long as what holds it says: None
/// if it can't be one, fits().
pub fn cast<T: Plain + Unsized + ?Sized>(b: &[u8]) -> Option<&T> {
    // SAFETY: fits(): its head is there, aligned, and the reference claims
    // exactly @b; any bytes are a T's
    fits::<T>(b).then(|| unsafe { &*T::from_raw(b.as_ptr(), b.len()) })
}

/// cast(), mutably.
pub fn cast_mut<T: Plain + Unsized + ?Sized>(b: &mut [u8]) -> Option<&mut T> {
    // SAFETY: as cast()
    fits::<T>(b).then(|| unsafe { &mut *T::from_raw_mut(b.as_mut_ptr(), b.len()) })
}

/// How a tagged_union! says which arm it holds: stabby's IDeterminant
/// (docs.rs/stabby), n-way, over a layout that's given rather than chosen.
///
/// get() is the tag - a function of the whole value; tagged_union!'s is its
/// stored tag field. A tagged union is written payload first, then set()
/// marks it as holding that arm - stabby's order, so that a tag that's bits
/// of the payload would be written after the payload that would otherwise
/// overwrite it.
pub trait Determinant<U: ?Sized> {
    type Tag: Copy + PartialEq;
    fn get(u: &U) -> Self::Tag;
    fn set(u: &mut U, tag: Self::Tag);
}

/// An arm of tagged_union! U, by its type: the tag that selects it - for what's
/// generic over the arms, U::from_arm(). tagged_union! implements it for each
/// arm, so two arms of one type are an error.
pub trait ArmOf<U: ?Sized> {
    type Tag;
    const TAG: Self::Tag;
}

/// What a tagged union's arm is handed out as, from the bytes its storage
/// says are its - as many as there are, for one written before its type
/// grew. Every arm's type is a family's, and says which by its declaration:
/// one that never grew (#[whole]), all of it, at the value's length; a grown
/// type (#[grown]), its floor and the bytes there are; an unsized vstruct
/// (#[unsized_vstruct]), as long as its count says. None if the bytes can't
/// be one: fewer than every valid one has.
///
/// Its layout, in every state: the arm is in its storage's, as a field is in
/// its struct's - what holds it hands it out in its own state. Made from
/// bytes, arm_ref(), only where any bytes are one: Unvalidated.
pub trait ArmRef: Unsized {
    /// Every valid one's bytes, at least: its head, or a grown type's floor.
    const MIN_LEN: usize;

    /// Whether it's edited in place: SizedArm's WRITABLE.
    const WRITABLE: bool = true;

    /// How many of @b's bytes it is, at their start: None if they can't be
    /// one - too few, or misaligned.
    fn arm_len(b: &[u8]) -> Option<usize>;

    /// How much of @len bytes arm_len() takes, at most: an unsized vstruct
    /// takes only whole elements - whole_len() - and every other arm all of
    /// them.
    fn whole_len(len: usize) -> Option<usize> {
        Some(len)
    }

    fn arm_ref(b: &[u8]) -> Option<&Self>
        where Self: Plain
    {
        cast(b.get(..Self::arm_len(b)?)?)
    }

    /// None if it has padding, which a write would put over what follows.
    fn arm_mut(b: &mut [u8]) -> Option<&mut Self>
        where Self: Plain
    {
        Self::WRITABLE.then_some(())?;
        let len = Self::arm_len(b)?;
        cast_mut(&mut b[..len])
    }
}

/// A sized arm: all of it, aligned, at the start of the bytes its storage
/// says are its - one longer than it, written by a version since, is still
/// all of it. A key value that's in place whole (SizedVal), a #[whole] or
/// #[grown] type's struct. Its layout, in any state: whether any bytes are
/// one is Plain's.
pub trait SizedArm: Sized + 'static {
    /// Whether it's edited in place: not if it has padding - a key value's
    /// header, rounded up into its tail - which a write would put over the
    /// tail.
    const WRITABLE: bool = true;
}

impl<T: SizedArm> ArmRef for T {
    const MIN_LEN: usize = size_of::<Self>();
    const WRITABLE: bool = T::WRITABLE;

    fn arm_len(b: &[u8]) -> Option<usize> {
        fits::<T>(b.get(..size_of::<T>())?).then_some(size_of::<T>())
    }
}

// its own head, its tail empty
impl<T: SizedArm> DstHead for T {
    type Head = T;
}

// a reference from it claims size_of::<T>() of @bytes, the first - which a
// valid one has, being all of it - not all of them
unsafe impl<T: SizedArm> Unsized for T {
    type Elem = u8;
    const TAIL: usize = size_of::<T>();
    const MIN_BYTES: usize = size_of::<T>();
    const ALIGN: usize = align_of::<T>();

    fn from_raw(p: *const u8, _bytes: usize) -> *const Self {
        p.cast()
    }

    fn from_raw_mut(p: *mut u8, _bytes: usize) -> *mut Self {
        p.cast()
    }
}

/// A sized tagged union @U holding @arm, its arms @at bytes in: the payload
/// into zeroed storage, then @D marks it - stabby's order, so a tag that's
/// bits of the payload is the last thing written, not overwritten by it.
/// Never a typed copy, which leaves the bytes past a short payload undefined.
///
/// # Safety
/// @U is plain data, and @A one of its arms, plain data in bounds @at.
pub unsafe fn from_arm<U, D, A>(arm: A, at: usize) -> U
where D: Determinant<U>, A: ArmOf<U, Tag = D::Tag>
{
    let mut u = unsafe { with_payload(arm, at) };
    D::set(&mut u, A::TAG);
    u
}

/// from_arm() of an arm ending in a flexible array, and that array - as many
/// elements as the arm's header says: an error if @U can't hold them.
///
/// # Safety
/// As from_arm()'s.
pub unsafe fn from_arm_tailed<U, D, A>(arm: A, tail: &[<A::Of<Validated> as Unsized>::Elem], at: usize)
    -> Result<U, VStructError>
where D: Determinant<U>, A: ArmOf<U, Tag = D::Tag> + CountedHead
{
    assert_eq!(arm.nr(), tail.len(), "{}: its header's count, and the elements given",
               core::any::type_name::<A>());
    let a_tail = <A::Of<Validated> as Unsized>::TAIL;
    let (tail_at, len) = (at + a_tail, size_of_val(tail));
    if tail_at + len > size_of::<U>() {
        return Err(VStructError::Overrun { ty: core::any::type_name::<A>(), want: a_tail + len,
                                           have: size_of::<U>() - at });
    }
    let mut u: U = unsafe { with_payload(arm, at) };
    // in bounds, as checked above, and the elements are plain data
    unsafe { core::ptr::copy_nonoverlapping(tail.as_ptr().cast::<u8>(), (&raw mut u).cast::<u8>().add(tail_at), len) };
    D::set(&mut u, A::TAG);
    Ok(u)
}

/// Zeroed @U holding @arm's payload @at, not yet marked as holding it.
///
/// # Safety
/// As from_arm()'s.
unsafe fn with_payload<U, A>(arm: A, at: usize) -> U {
    let mut u: U = unsafe { core::mem::zeroed() };
    unsafe { (&raw mut u).cast::<u8>().add(at).cast::<A>().write_unaligned(arm) };
    u
}

/// Why an Unvalidated tagged union has no arm to hand out: its tag, @T,
/// isn't one this version knows, or the arm is longer than the bytes there
/// are - its header says so, or for one as long as its arm (size: arm), its
/// type does. Short: too few bytes for even the tag - only an entry read off
/// bytes, size: arm, can be; a sized tagged union's storage holds its tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmError<T> {
    Unknown(T),
    Bad { tag: T, err: VStructError },
    Short(VStructError),
}

impl<T: core::fmt::Debug> core::fmt::Display for ArmError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unknown(tag) => write!(f, "unknown type {tag:?}"),
            Self::Bad { tag, err } => write!(f, "type {tag:?}: {err}"),
            Self::Short(err) => write!(f, "{err}"),
        }
    }
}

impl<T: core::fmt::Debug> core::error::Error for ArmError<T> {}

/// A tagged union read off bytes, each value as long as the arm its tag
/// selects - tagged_union!'s `size: arm`: an ACL's entries. Every arm starts
/// with Head, the tag in it.
pub trait ArmSized: Sized {
    type Tag;
    type Head: Plain + Copy;
    /// The tag's, over the head.
    type Det: Determinant<Self::Head>;

    /// The value at the start of @b: an error if its tag isn't one of ours -
    /// how long it is, only its arm says - or @b is shorter than its arm.
    fn read(b: &[u8]) -> Result<Self, ArmError<Self::Tag>>;

    /// Its arm's bytes, its tag among them as its arm has it.
    fn arm_bytes(&self) -> &[u8];

    /// Its tag, as the head holds it: its variant's.
    fn tag_raw(&self) -> <Self::Det as Determinant<Self::Head>>::Tag;

    /// How long it is: its arm's size.
    fn bytes(&self) -> usize {
        self.arm_bytes().len()
    }

    /// Its head, which every arm starts with: the fields they share.
    fn head(&self) -> Self::Head {
        *cast_plain(self.arm_bytes()).expect("an arm starts with the head")
    }

    /// The values @b holds, one after another.
    fn walk(b: &[u8]) -> ArmWalk<'_, Self> {
        ArmWalk::new(b)
    }
}

/// The ArmSized values @b holds, one after another, each as long as its
/// arm: one that can't be read - its tag unknown, so there's no stepping
/// past it, or cut off - is an error, which ends the walk.
#[derive(Clone)]
pub struct ArmWalk<'a, E> {
    /// None after an error
    rest:   Option<&'a [u8]>,
    at:     usize,
    _entry: PhantomData<E>,
}

impl<'a, E> ArmWalk<'a, E> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { rest: Some(b), at: 0, _entry: PhantomData }
    }
}

impl<E: ArmSized> Iterator for ArmWalk<'_, E> {
    type Item = Result<E, ArmWalkError<E::Tag>>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.rest.filter(|r| !r.is_empty())?;
        match E::read(rest) {
            Ok(e) => {
                self.rest = Some(&rest[e.bytes()..]);
                self.at += e.bytes();
                Some(Ok(e))
            }
            Err(err) => {
                self.rest = None;
                Some(Err(ArmWalkError { at: self.at, err }))
            }
        }
    }
}

/// An ArmWalk's error: the entry @at bytes into the walk, and what's wrong
/// with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmWalkError<T> {
    pub at:  usize,
    pub err: ArmError<T>,
}

impl<T: core::fmt::Debug> core::fmt::Display for ArmWalkError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "entry at byte {}: {}", self.at, self.err)
    }
}

impl<T: core::fmt::Debug> core::error::Error for ArmWalkError<T> {}
