// SPDX-License-Identifier: GPL-2.0

//! BkeyP, a key as a btree node holds it: mod.rs has how it fits with the
//! other forms.

use core::cmp::Ordering;
use crate::btree::bkey::{types::{cast_unsized, cast_unsized_mut}, AnyKey, AnyKeyS, AnyKeySC, AnyVal, BKEY_U64S,
    BkeyS, BkeySC, In, KeyState};
use sum_refinements::SumRefinement;
use crate::btree::node::NodeMeta;
use crate::format::{Bkey, BkeyFormat, BkeyFormatBits, BkeyPacked, BkeyType, Bpos,
    KEY_FORMAT_CURRENT};
use crate::os::kernel::likely;
use crate::util::vstructs::{cast_plain, cast_plain_slice, get, plain_bytes, plain_bytes_mut, ArmRef, State, Unsized,
    Unvalidated};
use cstruct_macros::{unsized_vstruct, MaybeZeroable, Plain};

/// A key as a node holds it, in state S: its header, then the rest of its
/// u64s - as many as its header says, the header's included. The key's own
/// fields are in the node's format, so they're worked with unpacked -
/// disassemble() is the key in S, its value any type's, to narrow. Its value
/// isn't packed: it's where the format says the fields end, laid out as an
/// unpacked key's - arm_mut().
///
/// Its header, Head<BkeyP>: its first u64, its u64s, format and type the first
/// three bytes. BkeyPacked itself is padded to a bkey's size, so a reference
/// to one reaches past a short key. What every key has, so what's read of a
/// key before its u64s are checked.
#[unsized_vstruct(tail = [u64], u64s = u64s, start = 0)]
#[repr(C, align(8))]
#[derive(MaybeZeroable, Plain)]
pub struct BkeyP {
    pub(super) u64s:        u8,
    pub(super) format_bits: BkeyFormatBits,
    pub(super) type_:       u8,
    _key:                   [u8; 5],
}

impl BkeyPHead {
    pub(super) fn of(w: &u64) -> &Self {
        unsafe { &*(w as *const u64).cast() }
    }

    pub(super) fn of_mut(w: &mut u64) -> &mut Self {
        unsafe { &mut *(w as *mut u64).cast() }
    }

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

/// Family @K's value in state @S.
type KeyIn<S, K> = In<K, <S as KeyState>::Narrow>;

/// A packed key whose u64s don't hold it: short of its fields, or a value
/// longer than a bkey_i's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadU64s;

impl BkeyP<Unvalidated> {
    /// The key @s starts with, if all of it is in @s.
    pub fn from_slice(s: &[u64]) -> Option<&Self> {
        Self::from_bytes(plain_bytes(s)).ok()
    }

    /// A key in a BkeyPacked of its own, as one packed onto the stack.
    pub fn from_packed(k: &BkeyPacked) -> Option<&Self> {
        Self::from_slice(cast_plain_slice(plain_bytes(k)).expect("a bkey_packed is whole u64s"))
    }

    pub fn from_slice_mut(s: &mut [u64]) -> Option<&mut Self> {
        Self::from_bytes_mut(plain_bytes_mut(s)).ok()
    }
}

impl<S: State> BkeyP<S> {
    /// Its u64s, the header's included.
    pub fn as_slice(&self) -> &[u64] {
        cast_plain_slice(self.as_bytes()).expect("a packed key is whole u64s")
    }

    pub(crate) fn cast<T: State>(&self) -> &BkeyP<T> {
        unsafe { &*(self as *const Self as *const BkeyP<T>) }
    }

    pub(crate) fn cast_mut<T: State>(&mut self) -> &mut BkeyP<T> {
        unsafe { &mut *(self as *mut Self as *mut BkeyP<T>) }
    }

    pub fn bytes(&self) -> usize {
        self.u64s() * size_of::<u64>()
    }

    pub fn needs_whiteout(&self) -> bool {
        self.format_bits.needs_whiteout() != 0
    }

    pub fn set_needs_whiteout(&mut self, v: bool) {
        self.format_bits.set_needs_whiteout(v as u8);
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
            Ok(b.format.unpack_key(self))
        } else {
            self.try_unpacked_header()
        }
    }

    /// Its value, to edit, if the key is a @K - its header unpacked in @b's
    /// format, for its type - in the key's state: None if it isn't one, or
    /// its u64s don't hold one.
    pub fn arm_mut<K>(&mut self, b: &NodeMeta) -> Option<&mut KeyIn<S, K>>
    where
        K: ?Sized + SumRefinement<AnyVal<S::Narrow>>,
        KeyIn<S, K>: ArmRef,
    {
        let k = self.unpack(b).ok()?;
        if !K::has(k.type_.into()) || !KeyIn::<S, K>::WRITABLE {
            return None;
        }
        let at = self.key_bytes(&b.format);
        let len = KeyIn::<S, K>::arm_len(&self.as_bytes()[at..])?;
        Some(unsafe { &mut *KeyIn::<S, K>::from_raw_mut((self as *mut Self).cast::<u8>().add(at), len) })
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
        Ok(unsafe { BkeyS::from_parts(u, (self as *mut Self).cast::<u8>().add(at).cast()) })
    }

    /// The key, unpacked as @k, into @u, and its value, @val, where it is.
    fn split<'a>(&'a self, val: &'a [u64], k: Bkey, u: &'a mut Bkey) -> AnyKeySC<'a, S> {
        *u = k;
        unsafe { BkeySC::from_parts(u, val.as_ptr().cast()) }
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
            b.format.unpack_pos(self)
        } else {
            let Ok(k) = self.try_unpacked_header();
            k.p
        }
    }

    /// The key and the value, into @dst.
    pub fn unpack_into(&self, b: &NodeMeta, dst: &mut [u64]) {
        let Ok(k) = self.unpack(b);
        self.unpacked_into(&b.format, k, dst);
    }

    /// unpack_into(), of the key unpacked already: @k.
    pub(crate) fn unpacked_into(&self, f: &BkeyFormat, k: Bkey, dst: &mut [u64]) {
        let val = self.val(f);

        plain_bytes_mut(&mut dst[..BKEY_U64S]).copy_from_slice(plain_bytes(&k));
        dst[BKEY_U64S..][..val.len()].copy_from_slice(val);
    }

    /// disassemble(), of the key unpacked already: @k.
    pub(crate) fn disassembled<'a>(&'a self, f: &BkeyFormat, k: Bkey,
                                   u: &'a mut Bkey) -> BkeySC<'a> {
        self.split(self.val(f), k, u)
    }
}

/// Keys validate made compared: their u64s hold their fields.
impl NodeMeta {
    pub fn cmp_packed(&self, l: &BkeyP, r: &BkeyP) -> Ordering {
        self.cmp_packed_inlined(l, r)
    }

    /// For the sorts' merge loops.
    #[inline(always)]
    pub fn cmp_packed_inlined(&self, l: &BkeyP, r: &BkeyP) -> Ordering {
        if likely(l.is_packed() && r.is_packed()) {
            self.cmp_packed_format_checked(l, r)
        } else {
            self.cmp_mixed(l, r)
        }
    }

    #[cold]
    #[inline(never)]
    fn cmp_mixed(&self, l: &BkeyP, r: &BkeyP) -> Ordering {
        l.unpack_pos(self).cmp(&r.unpack_pos(self))
    }

    /// Both keys packed.
    #[inline(always)]
    pub fn cmp_packed_format_checked(&self, l: &BkeyP, r: &BkeyP) -> Ordering {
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

    pub fn cmp_left_packed(&self, l: &BkeyP, r: &Bpos) -> Ordering {
        l.unpack_pos(self).cmp(r)
    }
}

/*
 * It's safe to treat an unpacked bkey as a packed one, but not the reverse
 */
impl<'a, S: State> From<&'a AnyKey<S>> for &'a BkeyP<S> {
    fn from(k: &'a AnyKey<S>) -> Self {
        unsafe { &*<BkeyP<S> as Unsized>::from_raw(core::ptr::from_ref(k).cast(), k.k.bytes()) }
    }
}

impl<'a, S: State> From<&'a mut AnyKey<S>> for &'a mut BkeyP<S> {
    fn from(k: &'a mut AnyKey<S>) -> Self {
        let bytes = k.k.bytes();
        unsafe { &mut *<BkeyP<S> as Unsized>::from_raw_mut(core::ptr::from_mut(k).cast(), bytes) }
    }
}

/// Only a key that isn't packed is a bkey_i: the key back if it is.
impl<'a, S: State> TryFrom<&'a BkeyP<S>> for &'a AnyKey<S> {
    type Error = &'a BkeyP<S>;

    fn try_from(k: &'a BkeyP<S>) -> Result<Self, Self::Error> {
        if !k.is_bkey_i() {
            return Err(k);
        }
        Ok(unsafe { &*cast_unsized(core::ptr::from_ref(k).cast()) })
    }
}

impl<'a, S: State> TryFrom<&'a mut BkeyP<S>> for &'a mut AnyKey<S> {
    type Error = &'a mut BkeyP<S>;

    fn try_from(k: &'a mut BkeyP<S>) -> Result<Self, Self::Error> {
        if !k.is_bkey_i() {
            return Err(k);
        }
        Ok(unsafe { &mut *cast_unsized_mut(core::ptr::from_mut(k).cast()) })
    }
}

