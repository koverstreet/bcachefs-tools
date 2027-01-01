// SPDX-License-Identifier: GPL-2.0

//! BkeyP, a key as a btree node holds it: mod.rs has how it fits with the
//! other forms.

use core::cmp::Ordering;
use core::ptr::NonNull;
use crate::btree::bkey::{copy_key_words, AnyKey, AnyKeyS, AnyKeySC, AnyVal, BKEY_U64S, BkeyS, BkeySC, In, KeyState};
use crate::data_structures::dst_room::{DstInit, Slot};
use sum_refinements::SumRefinement;
use crate::btree::node::NodeMeta;
use crate::format::{Bkey, BkeyFormat, BkeyType, Bpos, Bset, KEY_FORMAT_CURRENT};
use crate::os::kernel::likely;
use crate::util::thin::ThinRef;
use crate::util::vstructs::{cast, cast_plain, cast_plain_slice, cast_plain_slice_mut, from_bytes_mut, get,
    plain_bytes, plain_bytes_mut, ArmRef, Plain, State, Unsized, Unvalidated, Validated};

pub use crate::format::BkeyP;

impl<S: State> BkeyP<S> {
    pub fn format(&self) -> u8 {
        self.format_bits.format()
    }

    pub fn is_packed(&self) -> bool {
        self.format() as u32 != KEY_FORMAT_CURRENT
    }

    pub fn key_u64s(&self, f: &BkeyFormat) -> usize {
        if self.is_packed() { f.key_u64s as usize } else { BKEY_U64S }
    }

    /// Its value fits a bkey_i's, once unpacked.
    pub fn u64s_valid(&self, f: &BkeyFormat) -> bool {
        self.u64s()
            .checked_sub(self.key_u64s(f))
            .is_some_and(|v| v <= u8::MAX as usize - BKEY_U64S)
    }
}

/// A packed key whose u64s don't hold it: short of its fields, or a value
/// longer than a bkey_i's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadU64s;

impl BkeyP<Unvalidated> {
    /// The key @s starts with, if all of it is in @s.
    pub fn from_slice(s: &[u64]) -> Option<&Self> {
        Self::from_bytes(plain_bytes(s)).ok()
    }

    pub fn from_slice_mut(s: &mut [u64]) -> Option<&mut Self> {
        Self::from_bytes_mut(plain_bytes_mut(s)).ok()
    }

    /// Its u64s, the header's included, to pack fields into: any are an
    /// Unvalidated key's.
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        cast_plain_slice_mut(self.as_bytes_mut()).expect("a packed key is whole u64s")
    }
}

impl<S: State> BkeyP<S> {
    /// Its u64s, the header's included.
    pub fn as_slice(&self) -> &[u64] {
        cast_plain_slice(self.as_bytes()).expect("a packed key is whole u64s")
    }

    pub fn bytes(&self) -> usize {
        self.u64s() * size_of::<u64>()
    }

    pub fn needs_whiteout(&self) -> bool {
        self.format_bits.needs_whiteout()
    }

    pub fn set_needs_whiteout(&mut self, v: bool) {
        self.format_bits.set_needs_whiteout(v);
    }

    pub fn set_format(&mut self, format: u8) {
        self.format_bits.set_format(format);
    }

    pub fn key_type(&self) -> BkeyType {
        BkeyType(self.type_ as u32)
    }

    pub fn set_key_type(&mut self, t: BkeyType) {
        self.type_ = t.0 as u8;
    }

    pub fn key_bytes(&self, f: &BkeyFormat) -> usize {
        self.key_u64s(f) * size_of::<u64>()
    }

    fn is_bkey_i(&self) -> bool {
        !self.is_packed() && self.u64s() >= BKEY_U64S
    }
}

/// Reading past the header - the value, or an unpacked key's whole header,
/// a bkey - once check() has passed, which a key validate made has.
impl<S: KeyState> BkeyP<S> {
    /// Its u64s hold it: a check validate makes, State::check().
    fn check(&self, f: &BkeyFormat) -> Result<(), S::Err<BadU64s>> {
        S::check(self.u64s_valid(f), || BadU64s)
    }

    /// Its value, past the key in format @f: check()'s.
    pub fn try_val(&self, f: &BkeyFormat) -> Result<&[u64], S::Err<BadU64s>> {
        self.check(f)?;
        let words = self.as_slice();
        get::<S, _>(words, self.key_u64s(f)..words.len()).map_err(|e| S::map_err(e, |_| BadU64s))
    }

    /// An unpacked key's header: its first BKEY_U64S words - BadU64s if it
    /// hasn't them, which a Validated key has.
    fn try_unpacked_header(&self) -> Result<Bkey, S::Err<BadU64s>> {
        S::check_some(cast_plain::<Bkey>(self.as_bytes()), || BadU64s).copied()
    }

    /// Just the key, not the value: BadU64s if its u64s don't hold it, which
    /// a Validated key's do.
    pub fn unpack(&self, b: &NodeMeta) -> Result<Bkey, S::Err<BadU64s>> {
        self.check(&b.format)?;
        if likely(self.is_packed()) {
            Ok(b.format.unpack_key(self.into()))
        } else {
            self.try_unpacked_header()
        }
    }

    /// The key unpacked into @u, the value where it is: unpack()'s Err if
    /// its u64s don't hold it.
    pub fn disassemble<'a>(&'a self, b: &NodeMeta, u: &'a mut Bkey)
        -> Result<AnyKeySC<'a, S>, S::Err<BadU64s>>
    {
        Ok(self.split(self.try_val(&b.format)?, self.unpack(b)?, u))
    }

    /// disassemble(), to edit the value.
    pub fn disassemble_mut<'a>(&'a mut self, b: &NodeMeta, u: &'a mut Bkey)
        -> Result<AnyKeyS<'a, S>, S::Err<BadU64s>>
    {
        *u = self.unpack(b)?;
        let at = self.key_bytes(&b.format);
        Ok(unsafe { BkeyS::from_parts(u, NonNull::from(self).cast::<u8>().add(at).cast()) })
    }

    /// The key, unpacked as @k, into @u, and its value, @val, where it is.
    fn split<'a>(&'a self, val: &'a [u64], k: Bkey, u: &'a mut Bkey) -> AnyKeySC<'a, S> {
        *u = k;
        unsafe { BkeySC::from_parts(u, NonNull::from(val).cast()) }
    }
}

impl BkeyP<Unvalidated> {
    /// Its value, to edit, if the key is a @K - by its type, which a packed
    /// key's header holds as an unpacked one's does: None if it isn't one, or
    /// its u64s don't hold one in @b's format.
    pub fn arm_mut<K>(&mut self, b: &NodeMeta) -> Option<&mut In<K, Unvalidated>>
    where
        K: ?Sized + SumRefinement<AnyVal<Unvalidated>>,
        In<K, Unvalidated>: ArmRef + Plain,
    {
        self.check(&b.format).ok()?;
        if !K::has(self.type_.into()) {
            return None;
        }
        let at = self.key_bytes(&b.format);
        In::<K, Unvalidated>::arm_mut(&mut self.as_bytes_mut()[at..])
    }
}

impl Bset<Unvalidated> {
    /// The key at byte @at unpacked into @u by @b's unpack constants, the
    /// value where it is: None if there's no key there, its format isn't one,
    /// or its u64s don't hold it.
    pub fn disassemble<'a>(&'a self, b: &NodeMeta, at: usize, u: &'a mut Bkey)
        -> Option<AnyKeySC<'a, Unvalidated>>
    {
        let k = self.key(at).ok().filter(|k| k.format() as u32 <= KEY_FORMAT_CURRENT)?;
        let val = k.try_val(&b.format).ok()?;
        Some(k.split(val, b.unpack_key_at(self.as_bytes(), <Bset as Unsized>::TAIL + at), u))
    }
}

/// Reading past the header - the value, or an unpacked key's whole header,
/// a bkey - needs the key's u64s to be validate's.
impl BkeyP {
    pub fn val_u64s(&self, f: &BkeyFormat) -> usize {
        self.u64s() - self.key_u64s(f)
    }

    pub fn val_bytes(&self, f: &BkeyFormat) -> usize {
        self.val_u64s(f) * size_of::<u64>()
    }

    pub fn val(&self, f: &BkeyFormat) -> &[u64] {
        let Ok(v) = self.try_val(f);
        v
    }

    /// Just its position.
    pub fn unpack_pos(&self, b: &NodeMeta) -> Bpos {
        if likely(self.is_packed()) {
            b.format.unpack_pos(self.into())
        } else {
            let Ok(k) = self.try_unpacked_header();
            k.p.into()
        }
    }

    /// disassemble(), of the key unpacked already: @k.
    pub(crate) fn disassembled<'a>(&'a self, f: &BkeyFormat, k: Bkey,
                                   u: &'a mut Bkey) -> BkeySC<'a> {
        self.split(self.val(f), k, u)
    }
}

/// Keys validate made compared: their u64s hold their fields.
impl NodeMeta {
    pub fn cmp_packed(&self, l: ThinRef<'_, BkeyP>, r: ThinRef<'_, BkeyP>) -> Ordering {
        self.cmp_packed_inlined(l, r)
    }

    /// For the sorts' merge loops.
    #[inline(always)]
    pub fn cmp_packed_inlined(&self, l: ThinRef<'_, BkeyP>, r: ThinRef<'_, BkeyP>) -> Ordering {
        if likely(l.is_packed() && r.is_packed()) {
            self.cmp_packed_format_checked_inlined(l, r)
        } else {
            self.cmp_mixed(l, r)
        }
    }

    #[cold]
    #[inline(never)]
    fn cmp_mixed(&self, l: ThinRef<'_, BkeyP>, r: ThinRef<'_, BkeyP>) -> Ordering {
        l.unpack_pos(self).cmp(&r.unpack_pos(self))
    }

    /// Both keys packed.
    #[inline(never)]
    pub fn cmp_packed_format_checked(&self, l: ThinRef<'_, BkeyP>, r: ThinRef<'_, BkeyP>) -> Ordering {
        self.cmp_packed_format_checked_inlined(l, r)
    }

    #[inline(always)]
    fn cmp_packed_format_checked_inlined(&self, l: ThinRef<'_, BkeyP>, r: ThinRef<'_, BkeyP>) -> Ordering {
        let f = &self.format;

        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            assert!(l.is_packed() && r.is_packed());
            assert!(self.nr_key_bits as u32 == f.key_bits());
        }
        invariant!(f.key_u64s != 0);

        let Ok(ret) = f.try_cmp_bits(self.nr_key_bits as u32, l, r);

        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            assert!(ret == l.unpack_pos(self).cmp(&r.unpack_pos(self)));
        }
        ret
    }

    pub fn cmp_left_packed(&self, l: ThinRef<'_, BkeyP>, r: &Bpos) -> Ordering {
        l.unpack_pos(self).cmp(r)
    }
}

/*
 * It's safe to treat an unpacked bkey as a packed one, but not the reverse
 */
impl<'a> From<&'a AnyKey<Unvalidated>> for &'a BkeyP<Unvalidated> {
    fn from(k: &'a AnyKey<Unvalidated>) -> Self {
        cast(k.as_bytes()).expect("a bkey_i is a packed key")
    }
}

impl<'a> From<&'a AnyKey<Validated>> for &'a BkeyP {
    fn from(k: &'a AnyKey<Validated>) -> Self {
        let k: &AnyKey<Unvalidated> = k.into();
        unsafe { <&BkeyP<Unvalidated>>::from(k).assume_validated() }
    }
}

/// Only a key that isn't packed is a bkey_i: the key back if it is.
impl<'a> TryFrom<&'a mut BkeyP<Unvalidated>> for &'a mut AnyKey<Unvalidated> {
    type Error = &'a mut BkeyP<Unvalidated>;

    fn try_from(k: &'a mut BkeyP<Unvalidated>) -> Result<Self, Self::Error> {
        if !k.is_bkey_i() {
            return Err(k);
        }
        Ok(from_bytes_mut(k.as_bytes_mut()).expect("an unpacked key is a bkey_i"))
    }
}

/// A packed key's copy.
unsafe impl<S: State> DstInit<BkeyP<Unvalidated>> for &BkeyP<S> {
    fn size(&self) -> usize {
        self.bytes()
    }

    fn init(self, slot: Slot<'_, BkeyP<Unvalidated>>) -> usize {
        let n = self.bytes();
        unsafe { copy_key_words(slot, self.as_slice()) };
        n
    }
}
