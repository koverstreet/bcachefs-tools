// SPDX-License-Identifier: GPL-2.0

//! The types the format and the structs C once shared are built from: C's
//! little-endian integers, and what C reads that Rust defines - CStatic, an
//! ops table.

use bitvec::{order::Lsb0, slice::BitSlice};
use core::marker::PhantomData;
use core::num::{NonZero, ZeroablePrimitive};
use crate::util::vstructs::{plain_bytes, plain_bytes_mut};

// ---- C's little-endian integers -------------------------------------------

/// __le16, __le32, __le64 as C has them: little-endian, and aligned as the
/// integer is - on every target, i386's 4-aligned u64 included, since they're
/// the integer underneath. zerocopy's le::U16..le::U64 are aligned to 1, so a
/// field of one is placed, and aligns its struct, as no C __le field is.
/// The same new(), get(), set(), From conversions and comparison with the
/// integer.
///
/// Or what the field holds, stored as the integer: Le16<MetadataVersion>'s
/// get() is a MetadataVersion. Le8 is a byte that holds one - a u8 field of
/// an enum that's a u32 elsewhere.
macro_rules! le_int {
    ($($name:ident: $t:ty),*) => { $(
        #[repr(transparent)]
        #[derive(Clone, Copy, Default, PartialEq, Eq, Hash, cstruct_macros::Plain)]
        #[plain(own_native)]
        pub struct $name<T = $t>($t, core::marker::PhantomData<T>);

        impl<T> crate::typeinfo::TypeInfo for $name<T> {
            const INFO: &'static crate::typeinfo::StructInfo =
                &crate::typeinfo::int_info::<$t>(stringify!($name), crate::typeinfo::Endian::Little);
        }

        // SAFETY: the integer, and zero is one
        unsafe impl<T> ::pin_init::Zeroable for $name<T> {}

        // one word: a torn one is a whole one
        impl<T> crate::util::projections::TearSafe for $name<T> {}

        impl crate::util::vstructs::Native for $name {
            type Native = $t;
            fn to_native(self) -> $t { self.get() }
            fn from_native(n: $t) -> Self { Self::new(n) }
        }

        impl $name {
            pub const fn new(v: $t) -> Self { Self(v.to_le(), core::marker::PhantomData) }
        }

        impl<T> $name<T> {
            /// The integer it's stored as, whatever it holds - const, as
            /// get() can't be.
            pub const fn to_int(self) -> $t { <$t>::from_le(self.0) }
        }

        impl<T: LeValue<$t>> $name<T> {
            pub fn get(self) -> T { T::from_int(self.to_int()) }
            pub fn set(&mut self, v: T) { self.0 = v.into_int().to_le() }
            pub fn update(&mut self, f: impl FnOnce(T) -> T) { self.set(f(self.get())) }
        }

        impl<T: LeValue<$t>> From<T> for $name<T> {
            fn from(v: T) -> Self { Self(v.into_int().to_le(), core::marker::PhantomData) }
        }

        /// Bits set: OR is the same in either byte order.
        impl core::ops::BitOrAssign<$t> for $name {
            fn bitor_assign(&mut self, v: $t) { self.0 |= v.to_le() }
        }

        /// Bits cleared: as is AND.
        impl core::ops::BitAndAssign<$t> for $name {
            fn bitand_assign(&mut self, v: $t) { self.0 &= v.to_le() }
        }

        impl From<$name> for $t {
            fn from(v: $name) -> Self { v.get() }
        }

        impl<T: LeValue<$t> + PartialEq> PartialEq<T> for $name<T> {
            fn eq(&self, v: &T) -> bool { self.get() == *v }
        }

        impl<T: LeValue<$t> + core::fmt::Debug> core::fmt::Debug for $name<T> {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                self.get().fmt(f)
            }
        }

        impl core::fmt::LowerHex for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                core::fmt::LowerHex::fmt(&self.get(), f)
            }
        }

        #[cfg(feature = "std")]
        impl zeroize::Zeroize for $name {
            fn zeroize(&mut self) { self.0.zeroize() }
        }
    )* };
}
le_int!(Le8: u8, Le16: u16, Le32: u32, Le64: u64);

/// A bitmap on disk - a superblock section's - in little-endian u64 words:
/// bit i is word i / 64's bit i % 64, which is byte i / 8's bit i % 8 on
/// every machine, so it's Lsb0 over the words' bytes. C's *_bit_le64().
pub fn le64_bits(w: &[Le64]) -> &BitSlice<u8, Lsb0> {
    BitSlice::from_slice(plain_bytes(w))
}

pub fn le64_bits_mut(w: &mut [Le64]) -> &mut BitSlice<u8, Lsb0> {
    BitSlice::from_slice_mut(plain_bytes_mut(w))
}

pub use crate::util::vstructs::{IntRepr, Total};

/// What an LeN field holds, stored as @I: a Total IntRepr whose integer @I
/// holds - its own, or narrower, a byte of a u32 enum.
pub trait LeValue<I>: Copy {
    fn from_int(v: I) -> Self;
    fn into_int(self) -> I;
}

impl<I: Copy, T: Total> LeValue<I> for T
    where T::Bits: From<I>, I: TryFrom<T::Bits>
{
    fn from_int(v: I) -> T {
        T::try_from_bits(v.into()).expect("every integer is one")
    }

    fn into_int(self) -> I {
        I::try_from(self.into_bits()).unwrap_or_else(|_|
            panic!("{}: a value too wide for its field", core::any::type_name::<T>()))
    }
}

// ---- An optional value, stored one more than it ----------------------------

/// An optional T, stored as an R one more than its value, 0 for none: an
/// inode's options, packed and unpacked, and a member's label. Unlike an
/// Option<T>, one word - so a Volatile of it is.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Biased<T, R: ZeroablePrimitive> {
    v: Option<NonZero<R>>,
    t: PhantomData<T>,
}

unsafe impl<T, R: ZeroablePrimitive> ::pin_init::Zeroable for Biased<T, R> {}
unsafe impl<T, R: ZeroablePrimitive> crate::util::vstructs::NoUninit for Biased<T, R> {}
crate::volatile_word!(impl<T, R: ZeroablePrimitive> Biased<T, R>);

impl<T, R: ZeroablePrimitive> Biased<T, R> {
    pub const NONE: Self = Self { v: None, t: PhantomData };

    /// Whether it holds a value - one get() may not read, if it's a T this
    /// version doesn't know.
    pub fn is_some(self) -> bool {
        self.v.is_some()
    }
}

impl<T: IntRepr, R: ZeroablePrimitive + Into<u64> + TryFrom<u64>> Biased<T, R>
    where T::Bits: Into<u64> + TryFrom<u64>
{
    /// Err if one more than @v's integer doesn't fit R.
    pub fn new(v: Option<T>) -> Result<Self, ()> {
        let Some(v) = v else { return Ok(Self::NONE) };
        let r = R::try_from(v.into_bits().into().checked_add(1).ok_or(())?).map_err(|_| ())?;
        Ok(Self { v: NonZero::new(r), t: PhantomData })
    }

    /// Its value: None too for one that isn't a T - written by a version
    /// that knew more of them.
    pub fn get(self) -> Option<T> {
        T::try_from_bits(T::Bits::try_from(self.v?.get().into() - 1).ok()?)
    }
}

/// A bitfield's member of one, its eight bits as stored: a member's label.
impl<T> Biased<T, u8> {
    pub const fn from_bits(v: u8) -> Self {
        Self { v: NonZero::new(v), t: PhantomData }
    }

    pub const fn into_bits(self) -> u8 {
        match self.v {
            Some(v) => v.get(),
            None    => 0,
        }
    }
}

/// As stored, the packing's: 0 for none.
impl<T: Copy, R: IntRepr + ZeroablePrimitive + Default> IntRepr for Biased<T, R> {
    type Bits = R;

    fn into_bits(self) -> R {
        self.v.map_or(R::default(), NonZero::get)
    }

    fn try_from_bits(v: R) -> Option<Self> {
        Some(Self { v: NonZero::new(v), t: PhantomData })
    }
}

impl<T: Copy, R: IntRepr + ZeroablePrimitive + Default> Total for Biased<T, R> {}

impl<T, R: IntRepr + ZeroablePrimitive> crate::typeinfo::TypeInfo for Biased<T, R> {
    const INFO: &'static crate::typeinfo::StructInfo =
        &crate::typeinfo::int_info::<R>("Biased", crate::typeinfo::Endian::Native);
}

// ---- Rust's own, that C reads ------------------------------------------------

/// A static C reads, defined in Rust: an ops table - vfs_ops!' of P's ops, or
/// with P (), no one's. Sync for the pointers a C struct holds, which aren't:
/// C reads it from anywhere, and nothing writes it.
#[repr(transparent)]
pub struct CStatic<T, P = ()>(T, core::marker::PhantomData<fn() -> P>);

// SAFETY: new()'s
unsafe impl<T, P> Sync for CStatic<T, P> {}

impl<T, P> CStatic<T, P> {
    /// # Safety
    /// Nothing in @v is written through a shared reference - no Cell, no
    /// atomic: its pointers are its only parts that aren't Sync.
    pub const unsafe fn new(v: T) -> Self {
        CStatic(v, core::marker::PhantomData)
    }
}

impl<T, P> core::ops::Deref for CStatic<T, P> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

pub use crate::data_structures::genradix::GenRadix;
use crate::data_structures::fifo::Fifo;

macro_rules! count_le {
    ($($t:ident),*) => { $(impl crate::util::vstructs::Count for $t {
        fn count(&self) -> usize { self.get() as usize }
        fn from_count(n: usize) -> Option<Self> { Some(Self::new(n.try_into().ok()?)) }
    })* };
}
count_le!(Le16, Le32, Le64);

// Opaque to TypeInfo, as bindgen's were: size only.
macro_rules! typeinfo_opaque {
    ($name:ident <$($g:tt),*>, $($bound:tt)*) => {
        impl<$($bound)*> crate::typeinfo::TypeInfo for $name<$($g),*> {
            const INFO: &'static crate::typeinfo::StructInfo = &crate::typeinfo::StructInfo {
                name:   stringify!($name),
                size:   core::mem::size_of::<Self>(),
                shape:  crate::typeinfo::Shape::Struct,
                fields: &[],
            };
        }
    };
}
typeinfo_opaque!(GenRadix<T>, T: crate::data_structures::genradix::Entry);
typeinfo_opaque!(Fifo<T, I>, T, I: funty::Unsigned);

/// The storage of u64 bitfields C aligns to 8 - __aligned(8), which i386
/// needs said: its u64 is 4-aligned. #[bitfield(u64, align = 8)] uses it.
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, cstruct_macros::Plain)]
pub struct Align8U64(pub u64);

impl Align8U64 {
    pub const fn from_u64(v: u64) -> Self { Self(v) }
    pub const fn to_u64(self) -> u64 { self.0 }
}

impl crate::typeinfo::TypeInfo for Align8U64 {
    const INFO: &'static crate::typeinfo::StructInfo =
        &crate::typeinfo::int_info::<u64>("Align8U64", crate::typeinfo::Endian::Native);
}

/// BITS_TO_LONGS(): the unsigned longs a bitmap of @nr bits takes, for an
/// array dimension - C's `unsigned long d[BITS_TO_LONGS(nr)]`.
pub const fn bits_to_longs(nr: usize) -> usize {
    nr.div_ceil(usize::BITS as usize)
}

/// SMP_CACHE_BYTES, as an alignment: a CacheAligned field - zero-sized -
/// aligns what follows it, and its struct, as C's __aligned(SMP_CACHE_BYTES)
/// does; repr(align) takes only a literal. The generator writes C's
/// __aligned() from it: the struct's, for a first field, or the next
/// member's. The kernel's L1_CACHE_BYTES for each target; the generated
/// headers assert it, so a wrong or missing target fails its build.
#[cfg_attr(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64",
               target_arch = "arm", target_arch = "riscv64", target_arch = "loongarch64"),
           repr(align(64)))]
#[cfg_attr(target_arch = "powerpc64", repr(align(128)))]
#[cfg_attr(target_arch = "s390x", repr(align(256)))]
#[repr(C)]
#[derive(Clone, Copy, Default, ::pin_init::Zeroable)]
pub struct CacheAligned([u8; 0]);

pub const SMP_CACHE_BYTES: usize = align_of::<CacheAligned>();
pub const L1_CACHE_BYTES: usize = SMP_CACHE_BYTES;

