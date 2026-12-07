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
//! An unsized vstruct is a Family of definitions, one per State, written by
//! #[unsized_vstruct]; jset<S> picks one. Validated, the default, is what's
//! been read and validated (assume_validated()): its counts are trusted.
//! Unvalidated is bytes from outside - off a device, from the kernel
//! (from_bytes()): its count is checked against them, its entries' as
//! they're walked. Each derefs to its header, Head<T>. The count
//! is private, read as u64s(): it changes only through what holds the value,
//! which has the room for it to grow.
//!
//! The states are a type system's, and the rules are:
//!  - The state is in the type, and we trust it. A value typed Validated is
//!    valid because of its type: code that holds one reads it, edits it,
//!    copies it, and makes new ones - inside the boundary our code keeps
//!    values valid; our own keys are valid by construction.
//!  - Validation is at the memory boundary with the outside world - disk,
//!    journal, ioctl, userspace. What comes in is Unvalidated.
//!  - Plain - any bytes are a value - is true of Unvalidated only. Validated
//!    isn't plain: it's what validating established.
//!  - Nothing makes a Validated value from what isn't one - not bytes, not an
//!    Unvalidated value - except validation. No Deref, cast, from-bytes
//!    constructor or conversion around that.
//!  - A part is in its holder's state, by its type: X<S>'s field, tail, arm
//!    or entry is a Y<S> - the holder's type parameter, not a word about its
//!    bytes.
//!  - Fields, and methods that read the same either way, are both states',
//!    written once on X<S>; methods that trust validation - that skip a check,
//!    an entry walk trusting counts - are X<Validated>'s alone.
//!  - A check validation makes - a walk's step is one - goes through the
//!    state, State::check_ok(): a validated value's error is Infallible, its
//!    failure asserted in debug builds, so what follows is code for Ok alone.
//!  - The unsafety is here, in vstructs, not in what uses it.
//! A change to them that breaks code holding a Validated value - reading it,
//! editing it, making one - is the wrong change: such code isn't a route.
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
//!
//! What's trusted: Plain, that any bytes are a valid value - which
//! #[derive(Plain)] checks at compile time, and zerocopy's FromBytes for the
//! types we define - and, for a reference from a pointer to its header, the
//! count a family's from_thin() reads, which #[unsized_vstruct] and
//! #[counted] generate from the field the struct declares.
//!
//! dst_room.rs is the storage a value is built in, and typeinfo.rs what a
//! struct's layout is to what prints it: vstruct!() derives it.

// no_std comes from the kernel builds' command lines, as fs/mod.rs says.
// Whole isn't InPlace, by a negative impl, which a family's impls for X<Whole>
// and for X<S: InPlace> rely on to not overlap; Plain's impls overlap as a
// #[marker] trait's. AllocError is allocator_api's; DstRoom and DstRoomIn
// take the filesystem's methods by rustc_attrs (#[incoherent]).
#![feature(allocator_api, marker_trait_attr, negative_impls, rustc_attrs, with_negative_coherence)]
// IntRepr's Bits: a machine integer - ZeroablePrimitive, core's bound for them.
#![feature(nonzero_internals)]
#![allow(internal_features)]
// The kernel build's cfgs are its .config's, which this crate doesn't declare,
// as fs/mod.rs says.
#![cfg_attr(kernel, allow(unexpected_cfgs))]
// bug!()'s trap
#![cfg_attr(kernel, feature(core_intrinsics, const_eval_select))]

/// C's BUG(): in the kernel a trap, its oops at the call site - no message,
/// as C's has none; in userspace a panic.
#[macro_export]
macro_rules! bug {
    () => {{
        #[cfg(kernel)]
        $crate::trap();
        #[cfg(not(kernel))]
        panic!("BUG")
    }};
}

#[cfg(kernel)]
#[doc(hidden)]
#[inline(always)]
pub const fn trap() -> ! {
    const fn in_const() -> ! {
        ::core::panic!("BUG")
    }
    fn at_rt() -> ! {
        core::intrinsics::abort()
    }
    core::intrinsics::const_eval_select((), in_const, at_rt)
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
pub mod typeinfo;

use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::convert::Infallible;
use core::ops::{Deref, Range};
use crate::dst_room::{DstInit, DstRoom, DstRoomIn, NoRoom, ReserveIn, VecStorage};
use core::alloc::AllocError;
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
    /// The most it can say, as a usize - usize::MAX if it can say more.
    const MAX: usize;

    fn count(&self) -> usize;
    /// @n as this count - None if it doesn't fit.
    fn from_count(n: usize) -> Option<Self>;
}

/// @max, as a usize: usize::MAX if it's more.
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

// ---- Bytes whose counts haven't been checked ---------------------------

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
        }
    }
}

impl core::error::Error for VStructError {}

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

/// The plain T at the start of @b, by value, at any alignment: an error if
/// @b is shorter than it.
pub fn read_plain<T: Plain>(b: &[u8]) -> Result<T, VStructError> {
    if b.len() < size_of::<T>() {
        return Err(VStructError::Overrun { ty: core::any::type_name::<T>(), want: size_of::<T>(), have: b.len() });
    }
    // SAFETY: a T's bytes are there, and any bytes are one
    Ok(unsafe { b.as_ptr().cast::<T>().read_unaligned() })
}

/// A walk over entries that knows where it is: offset() is where the entry
/// next() returns starts, in bytes from where the walk did - as an entry's
/// own length is.
pub trait EntryWalk: Iterator + Sized {
    fn offset(&self) -> usize;

    /// Each entry with its offset().
    fn with_offsets(self) -> WithOffsets<Self> {
        WithOffsets(self)
    }
}

/// An Unvalidated walk, which ends at an entry that can't be one - and says
/// why.
pub trait UnvalidatedWalk: EntryWalk {
    fn error(&self) -> Option<VStructError>;

    /// Its entries, then - if it ended at one that couldn't be - why, an Err:
    /// for what reports a bad entry.
    fn checked(self) -> Checked<Self> {
        Checked { walk: self, done: false }
    }
}

pub struct WithOffsets<I>(I);

impl<I: EntryWalk> Iterator for WithOffsets<I> {
    type Item = (usize, I::Item);

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.0.offset();
        self.0.next().map(|e| (at, e))
    }
}

pub struct Checked<W> {
    walk: W,
    done: bool,
}

impl<W: UnvalidatedWalk> Iterator for Checked<W> {
    type Item = Result<W::Item, VStructError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let e = self.walk.next();
        self.done = e.is_none();
        e.map(Ok).or_else(|| self.walk.error().map(Err))
    }
}

impl<W: UnvalidatedWalk> EntryWalk for Checked<W> {
    fn offset(&self) -> usize {
        self.walk.offset()
    }
}

// ---- Unsized vstructs: a header and its tail, behind one fat reference -----

/// Bytes from outside - off a device, from the kernel: a state, an unsized
/// vstruct's S. Its count was checked against the bytes it was made from;
/// its entries' are checked as they're walked, each an Unvalidated one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unvalidated;

/// What C read and validated: a state, an unsized vstruct's S - the default.
/// Its counts, and its entries', are trusted, as C trusts them; its entries
/// are Validated ones.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Validated;

/// A type's definitions, one per state - written by macro, #[unsized_vstruct],
/// #[counted], #[grown], #[whole] - and X<S>, the type in state S.
///
/// An unsized type's states are laid out alike - its header, then its tail -
/// so X<S> is its definition in each: one DST, generic over S, which says only
/// what's been checked of it.
///
/// A sized type's differ in structure - Whole is the struct, every field
/// there; in place, a DST as long as the value, X_validated<S>, generic over
/// the state as an unsized type is - and X<S> is a generic struct over the
/// one for S:
///
///   pub struct AllocV4<S: State = Whole> {
///       _state:   PhantomData<S>,
///       pub repr: <S as State>::Of<AllocV4Family>,
///   }
///
/// #[repr(transparent)], and its last field the definition, a DST or not: a
/// reference to one is a reference to the other, metadata and all. Not an
/// alias - <S as State>::Of<..> is a projection, and an impl for a projection
/// is E0118 if inherent, and breaks other crates' impls of the same trait
/// (E0119) - so impls attach to X<Validated>, X<Whole>, as to any type, and
/// X is what code names in every state. It derefs to the definition; the
/// definitions, named - X_validated, X_whole - are what the macros build it
/// from.
///
/// The Unvalidated definition is made from bytes, ArmRef, and none borrows:
/// so a container in state S can name a member as <S as State>::Of<its
/// family> and hand it out in S - read Unvalidated, restated in S
/// (tagged_union!'s typed()). The state propagates to every member.
pub trait Family {
    /// A value in place, in state S: one definition, generic over it.
    type InPlace<S: InPlace>: ?Sized + 'static;
    /// Validated and extended to the current type: every field there, so
    /// every field a field. An unsized vstruct's is its Validated - its
    /// header never grew.
    type Whole: ?Sized + 'static;
}

/// A state: which of a Family's definitions X<S> is. 'static, as each
/// definition is: X<S> holds only the state's name.
pub trait State: 'static {
    type Of<F: Family>: ?Sized + 'static;

    /// An error of a check validate makes: none, of a value validate made.
    type Err<E>;

    fn check_ok<T, E>(r: Result<T, E>) -> Result<T, Self::Err<E>>;

    #[inline(always)]
    #[track_caller]
    fn check_some<T, E>(o: Option<T>, err: impl FnOnce() -> E) -> Result<T, Self::Err<E>> {
        Self::check_ok(o.ok_or_else(err))
    }

    #[inline(always)]
    #[track_caller]
    fn check<E>(ok: bool, err: impl FnOnce() -> E) -> Result<(), Self::Err<E>> {
        Self::check_some(ok.then_some(()), err)
    }

    /// check(), of a condition too big to compute where it can't fail: of a
    /// value validate made, @ok is called only in debug builds, to assert -
    /// so what makes the check inlines, and isn't a call to nothing.
    #[track_caller]
    fn check_with<E>(ok: impl FnOnce() -> bool, err: impl FnOnce() -> E) -> Result<(), Self::Err<E>>;

    fn map_err<E, F>(e: Self::Err<E>, f: impl FnOnce(E) -> F) -> Self::Err<F>;

    fn err<E>(e: Self::Err<E>) -> E;
}

/// A check made when a value was made - validate's, or a typed key's arm() -
/// failed on it: unreachable, asserted in debug builds.
#[inline(always)]
#[track_caller]
fn made_check_failed() -> ! {
    if cfg!(debug_assertions) {
        panic!("a check made when the value was, failed on it");
    }
    unsafe { core::hint::unreachable_unchecked() }
}

/// @o, Some by a check made when the value it's of was: what made it says so.
#[inline(always)]
#[track_caller]
pub fn checked<T>(o: Option<T>) -> T {
    match o {
        Some(v) => v,
        None    => made_check_failed(),
    }
}

impl State for Unvalidated {
    type Of<F: Family> = F::InPlace<Unvalidated>;
    type Err<E> = E;

    fn check_ok<T, E>(r: Result<T, E>) -> Result<T, E> {
        r
    }

    #[inline(always)]
    fn check_with<E>(ok: impl FnOnce() -> bool, err: impl FnOnce() -> E) -> Result<(), E> {
        Self::check(ok(), err)
    }

    fn map_err<E, F>(e: E, f: impl FnOnce(E) -> F) -> F {
        f(e)
    }

    fn err<E>(e: E) -> E {
        e
    }
}

/// A state validate made: its checks can't fail.
macro_rules! validated_state {
    ($st:ident, $of:ty) => {
        impl State for $st {
            type Of<F: Family> = $of;
            type Err<E> = Infallible;

            #[inline(always)]
            #[track_caller]
            fn check_ok<T, E>(r: Result<T, E>) -> Result<T, Infallible> {
                match r {
                    Ok(v)  => Ok(v),
                    Err(_) => made_check_failed(),
                }
            }

            #[inline(always)]
            #[track_caller]
            fn check_with<E>(ok: impl FnOnce() -> bool, _: impl FnOnce() -> E) -> Result<(), Infallible> {
                if cfg!(debug_assertions) && !ok() {
                    made_check_failed();
                }
                Ok(())
            }

            fn map_err<E, F>(e: Infallible, _: impl FnOnce(E) -> F) -> Infallible {
                match e {}
            }

            fn err<E>(e: Infallible) -> E {
                match e {}
            }
        }
    };
}

validated_state!(Validated, F::InPlace<Validated>);

/// A value in place, Validated or Unvalidated: a sized family's definition
/// in place, X_validated<S>, which X<S> derefs to in either - for code generic
/// over the state, which can't see that S's Of is it.
pub trait InPlace: State + Sized {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self>;
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self>;

    /// The other way, as a pointer: what X<S> is made from, its Unsized's.
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F>;
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F>;
}

impl InPlace for Unvalidated {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self> { r }
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self> { r }
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F> { p }
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F> { p }
}

impl InPlace for Validated {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self> { r }
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self> { r }
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F> { p }
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F> { p }
}


/// What a Validated value of a type that grew is, extended to the current
/// type - see Family::Whole.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Whole;

validated_state!(Whole, F::Whole);

// Not a definition in place - so a family's X<Whole> has impls of its own,
// beside X<S: InPlace>'s, in the crate that defines X.
impl !InPlace for Whole {}

/// A family's type, X<S>, in another state: In<T> is X<T> - for code generic
/// over X that names it in a state, X<Validated> from X. State is S.
pub trait InState {
    type In<T: State>: ?Sized;
    type State: State;
}

/// What the family macros (cstruct-macros' vstructs.rs) make of a type,
/// beyond what its fields say: a sized type's X<S>, an unsized type's, and
/// each DST definition's impls.
#[doc(hidden)]
#[macro_export]
macro_rules! vstruct_family {
    // A sized type's X<S>, over its definition in S: Whole, the struct
    // @whole, with those of @derives that are X<Whole>'s too; in place,
    // Validated or Unvalidated, its DST @inplace
    (sized $name:ident, $fam:ident, $inplace:ident, $whole:ident, $doc:literal, [$($derive:ident),*]) => {
        $crate::vstruct_family!(@type $name, $fam, $doc);
        $crate::vstruct_family!(@deref $name, $fam);
        $crate::vstruct_family!(@arm $name, $fam);
        $crate::vstruct_family!(@in_place $name, $fam, $inplace);
        $crate::vstruct_family!(@whole $name, $whole $(, $derive)*);
        $crate::vstruct_family!(@whole_init $name<$crate::Whole>);
    };

    // A whole value, by value, is its form in place's constructor
    (@whole_init $by_value:ty) => {
        impl $crate::dst_room::DstInit<<$by_value as $crate::InState>::In<$crate::Validated>> for $by_value {
            #[inline]
            fn size(&self) -> ::core::result::Result<usize, $crate::dst_room::NoRoom> {
                Ok(::core::mem::size_of::<Self>())
            }

            #[inline]
            unsafe fn init(self, slot: *mut <$by_value as $crate::InState>::In<$crate::Validated>) {
                unsafe { ::core::ptr::copy_nonoverlapping((&raw const self).cast::<u8>(), slot.cast::<u8>(),
                                                          ::core::mem::size_of::<Self>()) }
            }
        }
    };

    // An unsized type's X<S>, its own definition in every state: a sized
    // union's arm as long as its count says, and made from bytes, or a
    // pointer to its header @head, in the state the caller names - as long
    // as @len, of the header @h, says
    (unsized $name:ident, $head:ident, |$h:ident| $len:expr) => {
        $crate::vstruct_family!(@in_state $name);
        $crate::vstruct_family!(@self_sized $name, $head, |$h| $len);
        $crate::vstruct_family!(@state $name, Unvalidated);
        $crate::vstruct_family!(@state $name, Validated);
        $crate::vstruct_family!(@restate $name, Unvalidated, Validated);
    };

    // A DST definition, $ty - with impl generics [$g] - its head @head's
    // fields, then its tail of @elem from @tail_at, aligned to @align: it
    // derefs to @deref, as long as its reference says.
    (dst [$($g:tt)*] $ty:ty, $head:ty, $deref:ty, $elem:ty, $tail_at:expr, $align:expr) => { const _: () = {
        use $crate::*;

        impl<$($g)*> ::core::ops::Deref for $ty {
            type Target = $deref;
            #[inline]
            fn deref(&self) -> &$deref {
                // SAFETY: its first bytes, as many as the head has, are the head's
                // fields, at the head's offsets - asserted where it's defined, each
                // Plain - and any of its tail they reach: it's no shorter than the
                // head, as Unsized says; the target is the head, or
                // #[repr(transparent)] over it
                unsafe { &*(self as *const Self).cast::<$deref>() }
            }
        }

        // its fields, typed, in any state: a value is edited by them
        //
        // XXX: known soundness issue w.r.t. value type: a count in the head -
        // its own, or an embedded header's - is written through it, which
        // SelfSized says can't change through a &mut Self. Until counts are
        // private.
        impl<$($g)*> ::core::ops::DerefMut for $ty {
            #[inline]
            fn deref_mut(&mut self) -> &mut $deref {
                unsafe { &mut *(self as *mut Self).cast::<$deref>() }
            }
        }

        impl<$($g)*> DstHead for $ty {
            type Head = $head;
        }

        // SAFETY: its head's fields, each Plain, then its tail at TAIL - as
        // asserted where it's defined - Plain; from_raw() makes the tail as
        // long as @bytes past TAIL
        unsafe impl<$($g)*> Unsized for $ty {
            type Elem = $elem;
            const TAIL: usize = $tail_at;
            const MIN_BYTES: usize = size_of::<$head>();
            const ALIGN: usize = $align;
            #[inline]
            fn from_raw(p: *const u8, bytes: usize) -> *const Self {
                let n = bytes.saturating_sub(Self::TAIL) / size_of::<$elem>();
                ::core::ptr::slice_from_raw_parts(p.cast::<$elem>(), n) as *const Self
            }
            #[inline]
            fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
                let n = bytes.saturating_sub(Self::TAIL) / size_of::<$elem>();
                ::core::ptr::slice_from_raw_parts_mut(p.cast::<$elem>(), n) as *mut Self
            }
        }

        const _: () = {
            assert_plain::<$elem>();
            assert!($tail_at <= size_of::<$head>());
            // the tail is laid out at TAIL rounded up to its elements'
            // alignment: from_raw()'s length is right only if that's TAIL
            assert!($tail_at % align_of::<$elem>() == 0, "a vstruct's tail not aligned for its elements");
        };

        // as a tagged union's arm: all the bytes its storage says are its
        impl<$($g)*> ArmRef for $ty {
            const MIN_LEN: usize = size_of::<$head>();

            fn arm_len(b: &[u8]) -> Option<usize> {
                fits::<Self>(b).then_some(b.len())
            }

            fn whole_len(len: usize) -> Option<usize> {
                whole_len::<Self>(len)
            }
        }

        impl<$($g)*> $ty {
            /// Its bytes, every one.
            pub fn as_bytes(&self) -> &[u8] {
                unsafe { ::core::slice::from_raw_parts((self as *const Self).cast::<u8>(), size_of_val(self)) }
            }

            /// Its bytes, to edit: an Unvalidated one's, as any bytes are one.
            #[allow(dead_code)]
            pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8]
            where
                Self: $crate::Plain,
            {
                $crate::plain_bytes_mut(self)
            }
        }
    }; };

    // A sized type's X<S>: #[repr(transparent)] over its definition in S, so
    // a reference to one is a reference to the other, and impls attach to
    // X<S> for the state they're for
    (@type $name:ident, $fam:ident, $doc:literal) => {
        #[doc = $doc]
        #[repr(transparent)]
        #[allow(non_camel_case_types)]
        pub struct $name<S: $crate::State = $crate::Whole> {
            _state:   ::core::marker::PhantomData<S>,
            /// Its definition in state S - for offset_of!(), repr.field.
            ///
            /// XXX: known soundness issue w.r.t. value type: pub, so a
            /// definition - any bytes - can be assigned over a Validated one.
            pub repr: <S as $crate::State>::Of<$fam>,
        }

        // transparent over its definition: zeroed when that may be
        unsafe impl<S: $crate::State> ::pin_init::Zeroable for $name<S>
            where <S as $crate::State>::Of<$fam>: ::pin_init::Zeroable {}

        $crate::vstruct_family!(@in_state $name);
    };

    (@in_state $name:ident) => {
        impl<S: $crate::State> $crate::InState for $name<S> {
            type In<T: $crate::State> = $name<T>;
            type State = S;
        }
    };

    // To its definition in each state: Whole's, and in place its definition
    // in S, for code generic over the state
    (@deref $name:ident, $fam:ident) => { const _: () = {
        use $crate::{Family, InPlace};

        $crate::vstruct_family!(@deref_to_def $name, $fam, Whole);

        impl<S: InPlace> ::core::ops::Deref for $name<S> {
            type Target = <$fam as Family>::InPlace<S>;
            #[inline]
            fn deref(&self) -> &Self::Target { S::def::<$fam>(&self.repr) }
        }

        impl<S: InPlace> ::core::ops::DerefMut for $name<S> {
            #[inline]
            fn deref_mut(&mut self) -> &mut Self::Target { S::def_mut::<$fam>(&mut self.repr) }
        }
    }; };
    (@deref_to_def $name:ident, $fam:ident, $($st:ident),*) => { $(const _: () = {
        use $crate::{$st, State};

        impl ::core::ops::Deref for $name<$st> {
            type Target = <$st as State>::Of<$fam>;
            #[inline]
            fn deref(&self) -> &Self::Target { &self.repr }
        }

        impl ::core::ops::DerefMut for $name<$st> {
            #[inline]
            fn deref_mut(&mut self) -> &mut Self::Target { &mut self.repr }
        }
    };)* };

    // An arm of what a Validated one is an arm of - the struct, X<Whole> -
    // and in place, laid out as its definition in S is
    (@arm $name:ident, $fam:ident) => { const _: () = {
        use $crate::ArmOf;
        use $crate::{ArmRef, Family, InPlace, Validated, Whole};

        impl<U: ?Sized> ArmOf<U> for $name<Whole>
        where
            $name<Validated>: ArmOf<U>,
        {
            type Tag = <$name<Validated> as ArmOf<U>>::Tag;
            const TAG: Self::Tag = <$name<Validated> as ArmOf<U>>::TAG;
        }

        impl<S: InPlace> ArmRef for $name<S> {
            const MIN_LEN: usize = <<$fam as Family>::InPlace<S> as ArmRef>::MIN_LEN;

            fn arm_len(b: &[u8]) -> Option<usize> {
                <<$fam as Family>::InPlace<S> as ArmRef>::arm_len(b)
            }

            fn whole_len(len: usize) -> Option<usize> {
                <<$fam as Family>::InPlace<S> as ArmRef>::whole_len(len)
            }
        }
    }; };

    // Unsized as its definition @def is, a reference to it made one to @ty by
    // @of - in a state, or generic over the impl's [@g]
    (@unsized [$($g:tt)*] $ty:ty, $def:ty, |$p:ident| $of:expr, |$q:ident| $of_mut:expr) => { const _: () = {
        use $crate::{DstHead, Unsized};

        impl<$($g)*> DstHead for $ty {
            type Head = <$def as DstHead>::Head;
        }

        // SAFETY: #[repr(transparent)] over its definition, whose Unsized it is
        unsafe impl<$($g)*> Unsized for $ty {
            type Elem = <$def as Unsized>::Elem;
            const TAIL: usize = <$def as Unsized>::TAIL;
            const MIN_BYTES: usize = <$def as Unsized>::MIN_BYTES;
            const ALIGN: usize = <$def as Unsized>::ALIGN;
            #[inline]
            fn from_raw(p: *const u8, bytes: usize) -> *const Self {
                let $p = <$def as Unsized>::from_raw(p, bytes);
                $of as *const Self
            }
            #[inline]
            fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
                let $q = <$def as Unsized>::from_raw_mut(p, bytes);
                $of_mut as *mut Self
            }
        }
    }; };

    // Any bytes are one Unvalidated, as its definition's are - and only then:
    // a Validated or Whole one is had by validating
    (@plain $name:ident, Unvalidated, $def:ty) => {
        // SAFETY: as its definition is
        unsafe impl $crate::Plain for $name<$crate::Unvalidated>
            where $def: $crate::Plain {}
    };
    (@plain $name:ident, $st:ident, $def:ty) => {};

    // In place, Validated or Unvalidated: its DST in that state, @def<S>, as
    // long as its reference says - one impl over the state, so code generic
    // over it has one
    (@in_place $name:ident, $fam:ident, $def:ident) => {
        $crate::vstruct_family!(@unsized [S: $crate::InPlace] $name<S>, $def<S>,
            |p| S::of_ptr::<$fam>(p), |p| S::of_ptr_mut::<$fam>(p));
        $crate::vstruct_family!(@plain $name, Unvalidated, $def<$crate::Unvalidated>);
        $crate::vstruct_family!(@restate $name, Validated, Unvalidated);
    };

    // Laid out alike in place, Validated or Unvalidated: one definition,
    // generic over the state
    (@restate $name:ident, $($st:ident),*) => { $(
        // SAFETY: in place, both states are the one generic definition
        unsafe impl $crate::Restate for $name<$crate::$st> {
            type Unvalidated = $name<$crate::Unvalidated>;
        }
    )* };

    // An unsized type, in any state: made from a pointer to its header, @head,
    // as long as @len, of it, says
    (@self_sized $name:ident, $head:ident, |$h:ident| $len:expr) => { const _: () = {
        use $crate::*;

        // SAFETY: its header's count says how long it is, and that's a
        // private field - Deref is to the header, to read - in every state
        // alike
        unsafe impl<S: State> SelfSized for $name<S> {
            const ALIGN: usize = align_max(<Self as Unsized>::ALIGN, align_of::<<Self as Unsized>::Elem>());
            const MIN_BYTES: usize = <Self as Unsized>::MIN_BYTES;

            unsafe fn from_thin(p: *const ()) -> *const Self {
                let $h: &$head = unsafe { &*p.cast() };
                <Self as Unsized>::from_raw(p.cast(), $len)
            }

            fn len_in(b: &[u8]) -> Result<usize, VStructError> {
                len_at::<Self>(b, |$h: &$head| $len)
            }
        }
    }; };

    // An unsized type in state @st: made from bytes, or from the other state
    (@state $name:ident, $st:ident) => { const _: () = {
        use $crate::*;

        // every family's way in, whether or not this one's used
        #[allow(dead_code)]
        impl $name<$st> {
            $crate::vstruct_family!(@state_only $name, $st);
        }
    }; };

    (@state_only $name:ident, Unvalidated) => {
        /// It at the start of @bytes - off a device, from the kernel - as
        /// many as its count says: an error if they don't hold its header,
        /// aligned, or that many.
        pub fn from_bytes(bytes: &[u8]) -> Result<&Self, VStructError> {
            from_bytes::<Self>(bytes)
        }

        /// from_bytes(), mutably.
        pub fn from_bytes_mut(bytes: &mut [u8]) -> Result<&mut Self, VStructError> {
            from_bytes_mut::<Self>(bytes)
        }

        /// It, Validated - the unsafe way up: both states are laid out
        /// alike, so it's the same bytes, at the same length.
        ///
        /// # Safety
        /// What Validated says of it is true: validate passed.
        pub unsafe fn assume_validated(&self) -> &$name<Validated> {
            let p = <$name<Validated> as Unsized>::from_raw((self as *const Self).cast(), size_of_val(self));
            // SAFETY: its bytes, as long as they are; the caller's, that
            // they're Validated
            unsafe { &*p }
        }

        /// assume_validated(), mutably.
        ///
        /// # Safety
        /// As assume_validated()'s.
        pub unsafe fn assume_validated_mut(&mut self) -> &mut $name<Validated> {
            let p = <$name<Validated> as Unsized>::from_raw_mut((self as *mut Self).cast(), size_of_val(self));
            // SAFETY: as assume_validated()'s
            unsafe { &mut *p }
        }
    };

    (@state_only $name:ident, Validated) => {
        /// It, Unvalidated - the safe way down: both states are laid out
        /// alike, and an Unvalidated one trusts nothing - for what reads
        /// one that may not be valid, a printer.
        pub fn as_unvalidated(&self) -> &$name<Unvalidated> {
            let p = <$name<Unvalidated> as Unsized>::from_raw((self as *const Self).cast(), size_of_val(self));
            // SAFETY: its bytes, as long as they are
            unsafe { &*p }
        }
    };

    // X<Whole>, a sized type's: the struct @whole, with the value traits it
    // derives that are X<Whole>'s too
    (@whole $name:ident, $whole:ident $(, $derive:ident)*) => { const _: () = {
        use $crate::*;

        $crate::vstruct_family!(@unsized [] $name<Whole>, $whole, |p| p, |p| p);
        $crate::vstruct_family!(@sized_self_sized [] $name<Whole>);
        $($crate::vstruct_family!(@whole_derive $derive, $name, $whole);)*
    }; };

    // A sized type, as long as its type: with impl generics [$g]
    (@sized_self_sized [$($g:tt)*] $ty:ty) => {
        unsafe impl<$($g)*> $crate::SelfSized for $ty {
            const ALIGN: usize = ::core::mem::align_of::<Self>();
            const MIN_BYTES: usize = ::core::mem::size_of::<Self>();

            unsafe fn from_thin(p: *const ()) -> *const Self {
                p.cast()
            }

            fn len_in(b: &[u8]) -> Result<usize, $crate::VStructError> {
                $crate::sized_len_in::<Self>(b)
            }
        }
    };

    (@whole_derive Clone, $name:ident, $whole:ident) => {
        impl Clone for $name<Whole> {
            fn clone(&self) -> Self {
                $name { _state: ::core::marker::PhantomData, repr: self.repr.clone() }
            }
        }
    };
    (@whole_derive Copy, $name:ident, $whole:ident) => {
        impl Copy for $name<Whole> {}
    };
    (@whole_derive Default, $name:ident, $whole:ident) => {
        impl Default for $name<Whole> {
            fn default() -> Self {
                $name { _state: ::core::marker::PhantomData, repr: Default::default() }
            }
        }
    };
    // Plain, the struct: every byte of a Whole one initialized, to read - not
    // any bytes a Whole one, which is Validated
    (@whole_derive Plain, $name:ident, $whole:ident) => {
        // SAFETY: #[repr(transparent)] over the struct, which is Plain
        unsafe impl NoUninit for $name<Whole> {}
    };
    (@whole_derive TypeInfo, $name:ident, $whole:ident) => {
        impl $crate::typeinfo::TypeInfo for $name<Whole> {
            const INFO: &'static $crate::typeinfo::StructInfo = <$whole as $crate::typeinfo::TypeInfo>::INFO;
        }
    };
}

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

/// How a DST's head says its length: what a collect making one, a cursor
/// resizing one, or an entry in one sets - the one place that does. A value
/// whose container says how long it is - a key's, an arm's - says nothing.
pub trait SetLen: DstHead {
    /// The most its head can say.
    const MAX_BYTES: usize;

    /// @h made to say @bytes.
    fn set_len(h: &mut Self::Head, bytes: usize);

    /// @bytes, if its head can say it.
    fn fits(bytes: usize) -> Result<usize, NoRoom> {
        if bytes > Self::MAX_BYTES {
            return Err(NoRoom { need: bytes, have: Self::MAX_BYTES });
        }
        Ok(bytes)
    }
}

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

/// Elements, from the start: a DST's tail, as a collect makes it.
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

/// A type laid out as its Unvalidated self is - the same bytes, at the same
/// length, are one in each state: a family's X<S> in place, a #[sized_val]
/// value's X<S>.
///
/// # Safety
/// Self and Unvalidated, In<Unvalidated>, are Unsized alike, over the same
/// fields: from_raw() of the same bytes is the same value's pointer in each,
/// and what bytes are an Unvalidated one, as memory, are a Self.
pub unsafe trait Restate: InState + Unsized {
    /// Itself Unvalidated: what its bytes are read as, checked.
    type Unvalidated: ?Sized + Unsized + ArmRef + Plain;
}

/// @v's Unvalidated view, to edit as bytes. Its users write sections' bytes;
/// they go to typed writes, and this goes.
///
/// # Safety
/// What's written through it leaves @v a valid T: it's still typed one.
pub unsafe fn unvalidated_mut<T: Restate + ?Sized>(v: &mut T) -> &mut T::Unvalidated {
    // SAFETY: the same bytes, as long, laid out alike - Restate's
    unsafe { &mut *<T::Unvalidated as Unsized>::from_raw_mut((v as *mut T).cast(), size_of_val(v)) }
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

/// Where a List ends, if not at its last byte: its container's rule, by what
/// an entry holds - the zeroes past a superblock section's last entry, which
/// C's for_each_replicas_entry() stops at.
pub trait ListEnd<E: ?Sized> {
    /// @e, and what follows it, aren't entries: the list ends at it.
    fn ends(e: &E) -> bool;

    /// @rest is padding, after the last entry: the list ends there too.
    #[inline(always)]
    fn padding(_rest: &[u8]) -> bool {
        false
    }
}

/// A list that ends at its last byte, its entries all of it.
pub struct Exact;

impl<E: ?Sized> ListEnd<E> for Exact {
    #[inline(always)]
    fn ends(_: &E) -> bool {
        false
    }
}

/// How long the E at the start of some bytes is, for a walk: as its head
/// says, SelfLen - or a table, an extent entry's in the superblock, which
/// knows types newer than this code. The walk checks it against the bytes.
pub trait Measure<E: ?Sized> {
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError>;

    /// Panics unless @b, an entry just written, measures as long as it is:
    /// what its walk reads back is what was written.
    fn assert_len(&self, b: &[u8]) {
        let len = self.len_in(b).unwrap_or_else(|e| panic!("an entry its List can't measure: {e}"));
        assert_eq!(len, b.len(), "{}: an entry its List measures as another length", core::any::type_name::<E>());
    }
}

impl<E: ?Sized, M: Measure<E>> Measure<E> for &M {
    #[inline(always)]
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError> {
        (**self).len_in(b)
    }
}

#[derive(Clone, Copy, Default)]
pub struct SelfLen;

impl<E: SelfSized + ?Sized> Measure<E> for SelfLen {
    #[inline(always)]
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError> {
        E::len_in(b)
    }
}

#[inline(always)]
fn entry_len<E: ?Sized>(len: usize, have: usize) -> Result<usize, VStructError> {
    match len {
        0               => Err(ragged::<E>(0)),
        _ if len > have => Err(overrun::<E>(0..len, have)),
        _               => Ok(len),
    }
}

fn ragged<E: ?Sized>(len: usize) -> VStructError {
    VStructError::Ragged { ty: core::any::type_name::<E>(), len }
}

/// A vstruct's entries, one after another from its start[] - its tail, in
/// its state S, each an E, the entry in S: a jset's entries, a superblock's
/// sections, a bset's keys. They end at its end, or where End says.
///
/// Its words are u64s: its container counts in them, so the list starts on
/// a u64 - the container 8 aligned, asserted where it's declared - and is
/// whole u64s. An entry is at its own alignment, no more than that: a jset's
/// are whole u64s, a superblock replicas section's, bytes - packed, one after
/// another, up to 7 zero bytes past the last.
///
/// Its walk is one, Entries, its step by S, WalkState: Validated, each
/// entry's length trusted, as C trusts it - a reference to one is had only as
/// the tail of a Validated container; Unvalidated, each checked against
/// what's left, an error ending the walk.
///
/// A List that grows, its own, is a ListBuf's.
#[repr(transparent)]
pub struct List<E: ?Sized, S: State, End = Exact> {
    _entries: PhantomData<(S, End, E)>,
    words:    [u64],
}

impl<E: ?Sized, S: State, End> List<E, S, End> {
    /// Its bytes, every one.
    pub fn as_bytes(&self) -> &[u8] {
        plain_bytes(&self.words)
    }

    /// Its u64s, every one.
    pub fn as_u64s(&self) -> &[u64] {
        &self.words
    }

    /// The u64s its entries take.
    pub fn u64s(&self) -> usize {
        self.words.len()
    }

    /// No entries.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// Its words: a DST's tail, as a collect makes it - whole u64s.
unsafe impl<E: ?Sized, S: State, End> Unsized for List<E, S, End> {
    type Elem = u64;
    const TAIL: usize = 0;
    const MIN_BYTES: usize = 0;
    const ALIGN: usize = align_of::<u64>();

    fn from_raw(p: *const u8, bytes: usize) -> *const Self {
        <[u64]>::from_raw(p, bytes) as *const Self
    }

    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
        <[u64]>::from_raw_mut(p, bytes) as *mut Self
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    /// No words, so no entries.
    pub fn empty() -> &'static Self {
        unsafe { &*(&[] as *const [u64] as *const Self) }
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    /// Its entries made @src's, which are as long. Panics if they aren't.
    pub fn set(&mut self, src: &List<E, Validated, End>) {
        let (dst, src) = (&mut self.words, src.as_u64s());
        assert_eq!(dst.len(), src.len(), "a List of {} u64s set to one of {}", dst.len(), src.len());
        dst.copy_from_slice(src);
    }
}

impl<E, S, End> List<E, S, End>
where
    E: ?Sized,
    S: WalkState<E>,
    End: ListEnd<E>,
{
    pub fn iter(&self) -> Entries<'_, E, S, End>
        where SelfLen: Measure<E>
    {
        self.iter_by(SelfLen)
    }

    pub fn iter_mut(&mut self) -> EntriesMut<'_, E, S, End>
        where SelfLen: Measure<E>
    {
        self.iter_mut_by(SelfLen)
    }

    /// Its entries, each as long as @m says - a table's, not their heads'.
    pub fn iter_by<M: Measure<E>>(&self, m: M) -> Entries<'_, E, S, End, M> {
        Entries { rest: self.as_bytes(), at: 0, m, err: None, _entry: PhantomData }
    }

    /// iter_by(), from byte @at: an entry's start, or the walk reads what
    /// isn't one as one - its caller's word.
    pub(crate) fn iter_by_from<M: Measure<E>>(&self, m: M, at: usize) -> Entries<'_, E, S, End, M> {
        let rest = self.as_bytes().get(at..).unwrap_or_default();
        Entries { rest, at, m, err: None, _entry: PhantomData }
    }

    pub fn iter_mut_by<M: Measure<E>>(&mut self, m: M) -> EntriesMut<'_, E, S, End, M> {
        EntriesMut { rest: plain_bytes_mut(&mut self.words), at: 0, m, err: None, _entry: PhantomData }
    }
}

impl<E, End> List<E, Unvalidated, End>
where
    E: SelfSized + Unsized + Plain + ?Sized,
    End: ListEnd<E>,
{
    /// The bytes its whole entries span, from its start: up to where it ends,
    /// or the first that doesn't fit.
    pub fn entries_len(&self) -> usize {
        self.iter().map(size_of_val).sum()
    }

    /// The entry at byte @at, if all of it is there: None at the end, or if
    /// what's there runs past it.
    pub fn at(&self, at: usize) -> Option<&E> {
        from_bytes(self.as_bytes().get(at..)?).ok()
    }

    pub fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        from_bytes_mut(self.as_bytes_mut().get_mut(at..)?).ok()
    }
}

impl<E: ?Sized, End> List<E, Unvalidated, End> {
    /// Its bytes, to edit: any are an Unvalidated one's.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        plain_bytes_mut(&mut self.words)
    }
}

impl<E, End> List<E, Validated, End>
where
    E: SelfSized + Unsized + ?Sized,
    End: ListEnd<E>,
{
    /// The walk from byte @at: an entry's start, or the walk reads what
    /// isn't one as one - at()'s callers' word.
    fn walk_from(&self, at: usize) -> Entries<'_, E, Validated, End> {
        self.iter_by_from(SelfLen, at)
    }

    /// Its entries from byte @at on - for what keeps where its entries are,
    /// as a btree node's sets do.
    ///
    /// # Safety
    /// As at_mut()'s.
    pub unsafe fn iter_from(&self, at: usize) -> Entries<'_, E, Validated, End> {
        self.walk_from(at)
    }

    /// walk_from(), to edit.
    fn walk_from_mut(&mut self, at: usize) -> EntriesMut<'_, E, Validated, End> {
        let rest = plain_bytes_mut(&mut self.words).get_mut(at..).unwrap_or_default();
        EntriesMut { rest, at, m: SelfLen, err: None, _entry: PhantomData }
    }

    /// The entry at byte @at, to edit - for what keeps where its entries are,
    /// as a write buffer's sorted refs do.
    ///
    /// # Safety
    /// @at is where one of its entries starts: an offset its walk gave, and
    /// no entry before it has moved since.
    pub unsafe fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        self.walk_from_mut(at).next()
    }

    /// The entries at bytes @a and @b, to edit both: None if they're the
    /// same one.
    ///
    /// # Safety
    /// As at_mut()'s, of each.
    pub unsafe fn at_pair_mut(&mut self, a: usize, b: usize) -> Option<(&mut E, &mut E)> {
        let (lo, hi) = (a.min(b), a.max(b));
        let (l, r) = plain_bytes_mut(&mut self.words).split_at_mut(hi);
        let walk = |rest, at| EntriesMut::<E, Validated, End> { rest, at, m: SelfLen, err: None, _entry: PhantomData };
        let lo_e = walk(l.get_mut(lo..)?, lo).next()?;
        let hi_e = walk(r, hi).next()?;
        Some(if a < b { (lo_e, hi_e) } else { (hi_e, lo_e) })
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    /// Its entries replaced by @f's, one after another from its start, and
    /// zeroes past the last: what a section's list ends at, or pads to its
    /// end with.
    pub fn rewrite<R>(&mut self, f: impl FnOnce(&mut ListWriter<'_, E>) -> R) -> R {
        let rest = plain_bytes_mut(&mut self.words);
        rest.fill(0);
        f(&mut ListWriter { rest, written: 0, _entry: PhantomData })
    }
}

impl<E, End> List<E, Validated, End>
where
    E: SelfSized + Unsized + ?Sized,
{
    /// The entries @keep says to, moved to its front, and zeroes past them:
    /// the bytes they take.
    pub fn retain_front(&mut self, mut keep: impl FnMut(&E) -> bool) -> usize
    where
        End: ListEnd<E>,
    {
        let (mut src, mut dst) = (0, 0);
        while let Some(e) = self.walk_from(src).next() {
            let (len, kept) = (size_of_val(e), keep(e));
            if kept {
                plain_bytes_mut(&mut self.words).copy_within(src..src + len, dst);
                dst += len;
            }
            src += len;
        }
        plain_bytes_mut(&mut self.words)[dst..].fill(0);
        dst
    }
}

/// A List being written: its entries one after another from its start, each
/// written whole - a List's own, rewrite(), or room for one, new().
pub struct ListWriter<'a, E: ?Sized> {
    rest:    &'a mut [u8],
    written: usize,
    _entry:  PhantomData<fn(&E)>,
}

impl<'a, E: ?Sized> ListWriter<'a, E> {
    /// Entries written into @room, from its start: what's in it till then
    /// isn't theirs.
    pub fn new<U: Plain>(room: &'a mut [U]) -> Self {
        const { assert!(align_of::<U>() >= align_of::<u64>(), "a List written into storage less aligned than its words") };
        ListWriter { rest: plain_bytes_mut(room), written: 0, _entry: PhantomData }
    }

    /// Copies of @l's entries, next.
    pub fn push_list(&mut self, l: &List<E, Validated>) -> Result<(), VStructError> {
        let b = l.as_bytes();
        if b.len() > self.rest.len() {
            return Err(self.overrun(b.len()));
        }
        self.take(b.len()).copy_from_slice(b);
        Ok(())
    }

    fn overrun(&self, want: usize) -> VStructError {
        VStructError::Overrun { ty: core::any::type_name::<E>(), want, have: self.rest.len() }
    }

    /// The next @len bytes, an entry's - taken before it's written, so
    /// what's left needn't be checked again after.
    fn take(&mut self, len: usize) -> &'a mut [u8] {
        let (slot, rest) = core::mem::take(&mut self.rest).split_at_mut(len);
        self.rest = rest;
        self.written += len;
        slot
    }

    /// The u64s its entries take, so far.
    pub fn u64s(&self) -> usize {
        self.written.div_ceil(size_of::<u64>())
    }

    /// The whole u64s left to write into.
    pub fn room(&self) -> usize {
        self.rest.len() / size_of::<u64>()
    }

    /// The entry @init makes, next: as long as its head says, so the walk
    /// reads it back.
    #[inline(always)]
    pub fn push(&mut self, init: impl DstInit<E>) -> Result<(), VStructError>
    where
        E: Unsized,
        SelfLen: Measure<E>,
    {
        let len = init.size().map_err(|e| self.overrun(e.need))?;
        if len > self.rest.len() {
            return Err(self.overrun(len));
        }
        let slot = self.take(len);
        unsafe { init.init(E::from_raw_mut(slot.as_mut_ptr(), len)) };
        SelfLen.assert_len(slot);
        Ok(())
    }
}

/// A T with a default value: its head's Default, zeroes past it as long as
/// that says - a deleted key, an empty section. What a room is made holding
/// by Default and init_storage(). A type whose default head isn't one of it -
/// a typed key, whose value is longer than none - has none.
pub trait DstDefault: SelfSized + SetLen<Head: Default + Plain> {}

/// The alignment a storage type asks for - a room's, a ListBuf's, a node
/// buffer's: its unit, as aligned as a List's words, and nothing else. Not
/// Plain, nor made but zeroed: what's stored is read and written through the
/// storage, never as Align8s.
#[derive(Clone, Copy, Zeroable)]
#[repr(C, align(8))]
pub struct Align8([u8; 8]);

/// What storage is made of: Plain values, or Align8 - the storage's
/// alignment only.
///
/// # Safety
/// Every bit pattern of a Self is one, and none of its bytes is padding: what
/// storage holds is read and written through its bytes, unit_bytes().
pub unsafe trait Unit: Copy + Zeroable + 'static {}

unsafe impl<T: Plain + Copy + Zeroable + 'static> Unit for T {}
unsafe impl Unit for Align8 {}

/// Storage's bytes: what's stored in it, to read - for storage types, and
/// the IO done to a buffer.
pub fn unit_bytes<U: Unit>(u: &[U]) -> &[u8] {
    // SAFETY: Unit - no padding
    unsafe { core::slice::from_raw_parts(u.as_ptr().cast(), size_of_val(u)) }
}

/// unit_bytes(), to write: any bytes are a Unit's.
pub fn unit_bytes_mut<U: Unit>(u: &mut [U]) -> &mut [u8] {
    // SAFETY: Unit - no padding, and any bytes are one
    unsafe { core::slice::from_raw_parts_mut(u.as_mut_ptr().cast(), size_of_val(u)) }
}

/// A List of its own, that grows - List<E> is a container's tail, and this
/// the container: its entries in B - a Vec, an InlineVec - as many words as
/// they take, so empty is nothing allocated. Each entry is put there whole by
/// its methods - built in place, a head and its tail, or another ListBuf's -
/// so it lends them as a Validated List, and its walks trust them.
pub struct ListBuf<E: ?Sized, B> {
    _entries: PhantomData<fn() -> *const E>,
    buf:      B,
}

impl<E: ?Sized, B: Default> Default for ListBuf<E, B> {
    fn default() -> Self {
        ListBuf { _entries: PhantomData, buf: Default::default() }
    }
}

impl<E: SelfSized + Unsized + ?Sized, B: VecStorage<Elem = Align8>> ListBuf<E, B> {
    const UNIT: () = assert!(<E as SelfSized>::ALIGN == align_of::<Align8>(), "a ListBuf's entries, not whole words");

    /// No entries, in @buf - what was in it dropped.
    pub fn with_storage(mut buf: B) -> Self {
        buf.truncate(0);
        ListBuf { _entries: PhantomData, buf }
    }

    fn words(&self) -> &[u64] {
        let () = Self::UNIT;
        cast_plain_slice(unit_bytes(self.buf.elems())).expect("a ListBuf's units, whole words")
    }

    fn words_mut(&mut self) -> &mut [u64] {
        let () = Self::UNIT;
        cast_plain_slice_mut(unit_bytes_mut(self.buf.elems_mut())).expect("a ListBuf's units, whole words")
    }

    fn list_mut(&mut self) -> &mut List<E, Validated> {
        unsafe { &mut *(self.words_mut() as *mut [u64] as *mut List<E, Validated>) }
    }

    /// The u64s it has room for, before it grows.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Room for @u64s more, from @alloc: its storage's allocator, or one made
    /// for the growth - with flags of its own.
    pub fn reserve<A>(&mut self, u64s: usize, alloc: A) -> Result<(), AllocError>
    where
        B: ReserveIn<A>,
    {
        self.buf.reserve_in(u64s, alloc)
    }

    /// No entries; its room kept.
    pub fn clear(&mut self) {
        self.buf.truncate(0)
    }

    /// Its entries the ones in its first @u64s, as its List's methods left
    /// them.
    fn set_u64s(&mut self, u64s: usize) {
        self.buf.truncate(u64s)
    }

    /// The entry @init makes, added. Panics if reserve() didn't make room
    /// for it, or no E can be as long.
    pub fn push(&mut self, init: impl DstInit<E>) {
        self.push_mut(init);
    }

    /// push(), and the entry where it is - Vec::push_mut()'s.
    pub fn push_mut(&mut self, init: impl DstInit<E>) -> &mut E {
        let size = init.size().unwrap_or_else(|e| panic!("a List entry: {e}"));
        DstRoomIn::<E, _>::new_with(self.extend(size.div_ceil(size_of::<u64>())), init)
            .unwrap_or_else(|e| panic!("a List entry: {e}"))
            .into_mut()
    }

    /// @u64s past its entries, zeroed, added - for what's put there. Panics if
    /// reserve() didn't make them.
    fn extend(&mut self, u64s: usize) -> &mut [Align8] {
        let (at, cap) = (self.u64s(), self.capacity());
        self.buf.extend_zeroed(u64s)
            .unwrap_or_else(|| panic!("a List entry of {u64s} u64s at {at}, past the {cap} reserve() made"))
    }

    /// All of @src's entries added after these, in room reserve() made; @src
    /// left empty.
    pub fn append(&mut self, src: &mut Self) {
        let u64s = src.u64s();
        self.move_u64s(src, u64s)
    }

    /// As many of @src's entries as fit with these in @room u64s, moved here,
    /// in room reserve() made: whole ones, from its front.
    pub fn move_from(&mut self, src: &mut Self, room: usize) {
        let mut u64s = 0;
        for e in src.iter() {
            let next = u64s + size_of_val(e) / size_of::<u64>();
            if self.u64s() + next > room {
                break;
            }
            u64s = next;
        }
        self.move_u64s(src, u64s)
    }

    /// @src's first @u64s - whole entries - moved here, after these.
    fn move_u64s(&mut self, src: &mut Self, u64s: usize) {
        self.extend(u64s).copy_from_slice(&src.buf.elems()[..u64s]);
        src.remove_u64s(0, u64s);
    }

    /// Its first @n entries dropped, the rest moved down. Panics if it has
    /// fewer.
    pub fn drop_front(&mut self, n: usize) {
        let mut entries = self.iter();
        let u64s = (0..n).map(|_| entries.next().map(|e| size_of_val(e) / size_of::<u64>())
                .unwrap_or_else(|| panic!("the first {n} entries of a ListBuf of fewer")))
            .sum();
        self.remove_u64s(0, u64s);
    }

    /// The @u64s at @at - whole entries - dropped, the rest moved down.
    fn remove_u64s(&mut self, at: usize, u64s: usize) {
        let len = self.u64s();
        self.words_mut().copy_within(at + u64s..len, at);
        self.set_u64s(len - u64s);
    }

    /// The entries @keep says to, moved down, the rest dropped.
    pub fn retain(&mut self, keep: impl FnMut(&E) -> bool) {
        let kept = self.list_mut().retain_front(keep);
        self.set_u64s(kept / size_of::<u64>());
    }

    /// The entry at byte @at dropped, those after it moved down: whether one
    /// started there.
    pub fn remove_at(&mut self, at: usize) -> bool {
        let Some(len) = self.iter().with_offsets().find(|&(o, _)| o == at).map(|(_, e)| size_of_val(e)) else {
            return false;
        };
        self.remove_u64s(at / size_of::<u64>(), len / size_of::<u64>());
        true
    }

    /// Its entries, to edit where they are.
    pub fn iter_mut(&mut self) -> EntriesMut<'_, E, Validated> {
        self.list_mut().iter_mut()
    }

    /// @f on each entry, where it is, which it may shrink - the entries after
    /// it moving down - stopping at @f's error.
    pub fn try_for_each_shrink<Err>(&mut self, mut f: impl FnMut(&mut DstRoom<E>) -> Result<(), Err>)
                                    -> Result<(), Err> {
        let (mut src, mut dst, end) = (0, 0, self.u64s());
        let mut ret = Ok(());
        while ret.is_ok() && src < end {
            let (r, len, shrunk) = self.shrink_at(src, &mut f);
            self.words_mut().copy_within(src..src + shrunk, dst);
            (ret, src, dst) = (r, src + len, dst + shrunk);
        }
        self.words_mut().copy_within(src..end, dst);
        self.set_u64s(dst + end - src);
        ret
    }

    /// @f on the first entry, as try_for_each_shrink()'s on each. Panics if
    /// it has none.
    pub fn shrink_front<R>(&mut self, f: impl FnOnce(&mut DstRoom<E>) -> R) -> R {
        assert!(self.u64s() != 0, "the front entry of an empty ListBuf");
        let (ret, len, shrunk) = self.shrink_at(0, f);
        self.remove_u64s(shrunk, len - shrunk);
        ret
    }

    /// @f on the entry at u64 @at, in its own room, which it may shrink in:
    /// and its u64s before and after.
    fn shrink_at<R>(&mut self, at: usize, f: impl FnOnce(&mut DstRoom<E>) -> R) -> (R, usize, usize) {
        let e = self.list_mut().walk_from_mut(at * size_of::<u64>()).next().expect("an entry where the last one ended");
        let len = size_of_val(e) / size_of::<u64>();
        let e = DstRoom::of_mut(e);
        let ret = f(e);
        let shrunk = size_of_val::<E>(e).div_ceil(size_of::<u64>());
        assert!(shrunk <= len, "a List entry grown in place, {len} u64s to {shrunk}");
        (ret, len, shrunk)
    }

    /// The entry at byte @at, to edit - for what keeps where its entries are,
    /// as a write buffer's sorted refs do.
    ///
    /// # Safety
    /// As List::at_mut()'s.
    pub unsafe fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        unsafe { self.list_mut().at_mut(at) }
    }

    /// The entries at bytes @a and @b, to edit both: None if they're the
    /// same one.
    ///
    /// # Safety
    /// As List::at_pair_mut()'s.
    pub unsafe fn at_pair_mut(&mut self, a: usize, b: usize) -> Option<(&mut E, &mut E)> {
        unsafe { self.list_mut().at_pair_mut(a, b) }
    }

    /// Where its entries are, for what reaches them apart by their offsets,
    /// as a write buffer's flush does.
    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self.words_mut().as_mut_ptr()
    }
}

impl<E: SelfSized + Unsized + ?Sized, B: VecStorage<Elem = Align8>> Deref for ListBuf<E, B> {
    type Target = List<E, Validated>;

    fn deref(&self) -> &List<E, Validated> {
        unsafe { &*(self.words() as *const [u64] as *const List<E, Validated>) }
    }
}

/// What an Unvalidated value has of what was asked for: the range cut at its
/// end, and the overrun.
#[derive(Debug)]
pub struct Partial<P> {
    pub have: P,
    pub err:  VStructError,
}

/// @r of @s, a value in state S: its bounds a check validate makes,
/// State::check() - unchecked in a value validate made, a Partial in an
/// Unvalidated one that's short of them. An accessor written once over S
/// returns this Result, and X<Validated> has a wrapper without it.
#[inline(always)]
pub fn get<S: State, T>(s: &[T], r: Range<usize>) -> Result<&[T], S::Err<Partial<&[T]>>> {
    let len = s.len();
    match S::check(r.start <= r.end && r.end <= len, || ()) {
        Ok(())  => Ok(&s[r]),
        Err(e)  => Err(S::map_err(e, |()| Partial { have: &s[r.start.min(len)..], err: overrun::<T>(r, len) })),
    }
}

#[inline(always)]
pub fn get_mut<S: State, T>(s: &mut [T], r: Range<usize>) -> Result<&mut [T], S::Err<Partial<&mut [T]>>> {
    let len = s.len();
    match S::check(r.start <= r.end && r.end <= len, || ()) {
        Ok(())  => Ok(&mut s[r]),
        Err(e)  => Err(S::map_err(e, |()| Partial { have: &mut s[r.start.min(len)..], err: overrun::<T>(r, len) })),
    }
}

fn overrun<T: ?Sized>(r: Range<usize>, have: usize) -> VStructError {
    VStructError::Overrun { ty: core::any::type_name::<T>(), want: r.end, have }
}

pub trait WalkState<E: ?Sized>: State {
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), Self::Err<VStructError>>;

    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8])
                                   -> Result<(&'a mut E, &'a mut [u8]), Self::Err<VStructError>>;
}

impl<E: Unsized + ?Sized> WalkState<E> for Validated {
    #[inline(always)]
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), Infallible> {
        let len = Self::check_ok(m.len_in(rest).and_then(|len| entry_len::<E>(len, rest.len())))?;
        let (e, rest) = rest.split_at(len);
        Self::check(fits::<E>(e), || ragged::<E>(len))?;
        Ok((unsafe { &*E::from_raw(e.as_ptr(), len) }, rest))
    }

    #[inline(always)]
    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8]) -> Result<(&'a mut E, &'a mut [u8]), Infallible> {
        let len = Self::check_ok(m.len_in(rest).and_then(|len| entry_len::<E>(len, rest.len())))?;
        let (e, rest) = rest.split_at_mut(len);
        Self::check(fits::<E>(e), || ragged::<E>(len))?;
        Ok((unsafe { &mut *E::from_raw_mut(e.as_mut_ptr(), len) }, rest))
    }
}

impl<E: Plain + Unsized + ?Sized> WalkState<E> for Unvalidated {
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), VStructError> {
        let len = entry_len::<E>(m.len_in(rest)?, rest.len())?;
        let (e, rest) = rest.split_at(len);
        Ok((cast(e).ok_or_else(|| ragged::<E>(len))?, rest))
    }

    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8]) -> Result<(&'a mut E, &'a mut [u8]), VStructError> {
        let len = entry_len::<E>(m.len_in(rest)?, rest.len())?;
        let (e, rest) = rest.split_at_mut(len);
        Ok((cast_mut(e).ok_or_else(|| ragged::<E>(len))?, rest))
    }
}

/// A walk of a List's entries, by reference or to edit: each as long as M
/// says, up to where End says the list ends. A walk that can't step - an
/// Unvalidated entry that doesn't fit - ends there, and error() says why; a
/// Validated walk can't fail, and has nowhere to say it did.
macro_rules! entries_walk {
    ($name:ident, $step:ident $(, $mut_:tt)?) => {
        pub struct $name<'a, E: ?Sized, S: State, End = Exact, M = SelfLen> {
            rest:   &'a $($mut_)? [u8],
            at:     usize,
            m:      M,
            err:    Option<S::Err<VStructError>>,
            _entry: PhantomData<(&'a $($mut_)? E, S, End)>,
        }

        impl<'a, E: ?Sized + 'a, S: WalkState<E>, End: ListEnd<E>, M: Measure<E>> Iterator
            for $name<'a, E, S, End, M>
        {
            type Item = &'a $($mut_)? E;

            fn next(&mut self) -> Option<Self::Item> {
                let rest = core::mem::take(&mut self.rest);
                let len = rest.len();
                if len == 0 || End::padding(rest) {
                    return None;
                }
                match S::$step(&self.m, rest) {
                    Ok((e, _)) if End::ends(e) => None,
                    Ok((e, rest)) => {
                        let step = len - rest.len();
                        match S::check_some(self.at.checked_add(step), || VStructError::Overrun {
                            ty: core::any::type_name::<E>(), want: step, have: usize::MAX - self.at,
                        }) {
                            Ok(at) => {
                                self.at = at;
                                self.rest = rest;
                                Some(e)
                            }
                            Err(err) => {
                                self.err = Some(err);
                                None
                            }
                        }
                    }
                    Err(err) => {
                        self.err = Some(err);
                        None
                    }
                }
            }
        }

        /// Where the next entry starts, or where the walk ended at an error:
        /// what past it isn't entries, to show.
        impl<'a, E: ?Sized + 'a, S: WalkState<E>, End: ListEnd<E>, M: Measure<E>> EntryWalk
            for $name<'a, E, S, End, M>
        {
            fn offset(&self) -> usize {
                self.at
            }
        }

        impl<'a, E: ?Sized, S: State, End, M> $name<'a, E, S, End, M> {
            pub fn bytes_left(&self) -> usize {
                self.rest.len()
            }
        }

        impl<'a, E: ?Sized + 'a, End, M> UnvalidatedWalk for $name<'a, E, Unvalidated, End, M>
        where
            Unvalidated: WalkState<E>,
            End: ListEnd<E>,
            M: Measure<E>,
        {
            fn error(&self) -> Option<VStructError> {
                self.err
            }
        }
    };
}
entries_walk!(Entries, step);
entries_walk!(EntriesMut, step_mut, mut);

/// A shared walk, walked again from where it is: what a constructor that
/// collects it runs again, if its room was short.
impl<E: ?Sized, S: State<Err<VStructError>: Copy>, End, M: Clone> Clone for Entries<'_, E, S, End, M> {
    fn clone(&self) -> Self {
        Entries { rest: self.rest, at: self.at, m: self.m.clone(), err: self.err, _entry: PhantomData }
    }
}

impl<'a, E: ?Sized> Entries<'a, E, Unvalidated> {
    /// The entries in @rest: a container's, from its start[] - or an ioctl's
    /// reply, one after another.
    pub fn new(rest: &'a [u8]) -> Self {
        Entries { rest, at: 0, m: SelfLen, err: None, _entry: PhantomData }
    }
}

impl<'a, E: ?Sized> EntriesMut<'a, E, Validated> {
    /// A container's entries, to edit, had without its header.
    ///
    /// # Safety
    /// @rest is a Validated container's entry bytes: exactly what its List
    /// would walk.
    pub unsafe fn of_bytes(rest: &'a mut [u8]) -> Self {
        EntriesMut { rest, at: 0, m: SelfLen, err: None, _entry: PhantomData }
    }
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

// SAFETY: a reference from it claims size_of::<T>() of @bytes, the first -
// which a valid one has, being all of it - not all of them
// its own head, its tail empty
impl<T: SizedArm> DstHead for T {
    type Head = T;
}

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

    /// Write it at the start of @out - its arm's bytes, then its tag, last,
    /// as a sized union's new() marks it - and give back the rest of @out.
    /// Panics if @out is shorter than it: bytes() sizes @out.
    fn write<'o>(&self, out: &'o mut [u8]) -> &'o mut [u8] {
        let b = self.arm_bytes();
        let (to, rest) = out.split_at_mut(b.len());
        to.copy_from_slice(b);
        <Self::Det as Determinant<Self::Head>>::set(
            cast_plain_mut(to).expect("an arm starts with the head"), self.tag_raw());
        rest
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
