// SPDX-License-Identifier: GPL-2.0

//! Packing keys into a format and back: a packed key's fields are a bit
//! stream from its high word down, each its bits above the format's offset.
//! A key is taken here as its words, from its header on.

use core::cmp::Ordering;
use crate::btree::bkey::format::{bkey_fields, fls64, u64_bitmask, BKEY_FORMAT_CURRENT, FIELDS,
    NR_FIELDS};
use crate::btree::bkey::packed::BadU64s;
use crate::btree::bkey::{copy_key_u64s, spos, BKEY_U64S, BkeyP, BposFields};
use crate::btree::node::{BkeyUnpackField, NodeMeta};
use crate::debug::params::debug_check_bkey_unpack;
use crate::format::BkeyField::{self, *};
use crate::format::{Bkey, BkeyFormat, BkeyFormatBits, Bpos,
    KEY_FORMAT_CURRENT, KEY_FORMAT_LOCAL_BTREE, KEY_PACKED_BITS_START};
use crate::os::kernel::unlikely;
use crate::util::thin::ThinRef;
use crate::util::vstructs::{dst_room::{DstInit, DstRoomIn, Slot, Storage}, plain_bytes, plain_bytes_mut, Align8,
    Plain, State, Unvalidated};
use crate::util::{Printbuf, ToText};

/*
 * The byte-aligned fast paths (BtreeNode::unpack_key_at(), unpack_pos_at(),
 * pack_pos()) issue an 8-byte unaligned load at @bytes +
 * uf->byte_offset, where byte_offset is signed and can be as low as -7
 * (and unpack_key_at()'s header trick reads @bytes - 1). This
 * is safe for bkeys inside a bset (preceded by the bset header or by
 * another bkey), but reads into the stack redzone for a bare stack-local
 * struct BkeyPacked. Wrap stack copies in this to provide the leading
 * padding.
 */
/// Its elements, the key's room, are from its second word on: a Bkey's
/// worth, which a mantissa's read runs into past a short key.
pub struct PaddedKeyWords([u64; 1 + BKEY_U64S]);

impl Storage for PaddedKeyWords {
    type Elem = u64;

    fn elems(&self) -> &[u64] {
        &self.0[1..]
    }

    fn elems_mut(&mut self) -> &mut [u64] {
        &mut self.0[1..]
    }
}

/// A position packed as a node's key - a deleted key in its format, or
/// unpacked if it doesn't pack: what a search, or an aux tree's bounds,
/// compare against a node's keys. Only the packers here make one, and each
/// is a key whose u64s are its fields': so its key is Validated.
pub struct PackedPos(DstRoomIn<BkeyP<Unvalidated>, PaddedKeyWords>);

impl PackedPos {
    /// The key in @room - a Bkey's worth of words, zeroes past the key - with
    /// the word the fast paths read before it.
    fn from_key<W: Plain>(room: &W) -> Self {
        const { assert!(size_of::<W>() == BKEY_U64S * size_of::<u64>(), "a packed key's room: a Bkey's worth") };
        let mut w = PaddedKeyWords([0; 1 + BKEY_U64S]);
        plain_bytes_mut(&mut w.0[1..]).copy_from_slice(plain_bytes(room));
        PackedPos(DstRoomIn::from_storage(w))
    }

    pub fn key(&self) -> ThinRef<'_, BkeyP> {
        unsafe { self.0.assume_validated() }.into()
    }

    /// Its key's words, and those past them, a Bkey's worth.
    fn key_words(&self) -> &[u64] {
        self.0.storage().elems()
    }

    /// Its key's bytes and those past them: for what reads past its u64s.
    pub fn key_bytes(&self) -> &[u8] {
        plain_bytes(self.key_words())
    }

    /// Its words, the one before its key too, and its key's offset in them:
    /// as the fast paths take a key, to pack one.
    fn buf_mut(&mut self) -> (&mut [u64], u16) {
        (&mut self.0.storage_mut().0, 1)
    }
}

const POS_FIELDS: [BkeyField; 3] = [BKEY_FIELD_INODE, BKEY_FIELD_OFFSET, BKEY_FIELD_SNAPSHOT];

/// Where a packed key's position bits start in its high word: past the header,
/// on big endian.
pub const HIGH_BIT_OFFSET: u32 = if cfg!(target_endian = "little") { 0 } else { KEY_PACKED_BITS_START };

/* byte order helpers */

fn high_word_offset(f: &BkeyFormat) -> u32 {
    if cfg!(target_endian = "little") { f.key_u64s as u32 - 1 } else { 0 }
}

fn nth_word(p: u32, n: u32) -> u32 {
    if cfg!(target_endian = "little") { p.wrapping_sub(n) } else { p.wrapping_add(n) }
}

fn next_word(p: u32) -> u32 {
    nth_word(p, 1)
}

fn prev_word(p: u32) -> u32 {
    if cfg!(target_endian = "little") { p.wrapping_add(1) } else { p.wrapping_sub(1) }
}

fn words_high_first(k: &[u64]) -> impl Iterator<Item = &u64> {
    #[cfg(target_endian = "little")]
    return k.iter().rev();
    #[cfg(target_endian = "big")]
    return k.iter();
}

/// The walks over a key's words read the one past its last before they stop.
fn word(k: &[u64], p: u32) -> u64 {
    k.get(p as usize).copied().unwrap_or(0)
}

pub(crate) fn bkey_words(k: &Bkey) -> [u64; BKEY_U64S] {
    let mut w = [0u64; BKEY_U64S];
    plain_bytes_mut(&mut w).copy_from_slice(plain_bytes(k));
    w
}

/// The key at byte @at of @bytes, a node's or a bset's.
fn packed_at(bytes: &[u8], at: usize) -> ThinRef<'_, BkeyP> {
    // XXX: key positions - @at is a key's
    unsafe { BkeyP::from_bytes(&bytes[at..]).expect("a packed key").assume_validated() }.into()
}

/// The key @k starts with, Unvalidated: what the checks here read of what
/// they've packed.
fn packed_as_read(k: &[u64]) -> ThinRef<'_, BkeyP<Unvalidated>> {
    BkeyP::from_slice(k).expect("a packed key").into()
}

struct PackState<'a> {
    format: &'a BkeyFormat,
    k:      &'a mut [u64],
    bits:   u32,	/* bits remaining in current word */
    w:      u64,	/* current word */
    p:      u32,	/* next word */
}

impl<'a> PackState<'a> {
    #[inline(always)]
    fn new(format: &'a BkeyFormat, k: &'a mut [u64]) -> Self {
        // a validated format's: its header's bits are in its key
        invariant!(format.key_u64s != 0);
        Self { format, k, bits: 64 - HIGH_BIT_OFFSET, w: 0, p: high_word_offset(format) }
    }

    /// The current word stored: inside the key, as a valid format's fields
    /// fit its key_u64s.
    #[inline(always)]
    fn store(&mut self) {
        invariant!(self.p < self.format.key_u64s as u32, (self.p as usize) < self.k.len());
        self.k[self.p as usize] |= self.w;
    }

    #[inline(always)]
    fn finish(mut self) {
        self.store();
    }

    #[inline(always)]
    fn set_inc_field_unchecked(&mut self, f: BkeyField, v: u64) {
        let mut bits = self.format.bits(f);
        // a validated format's fields are no wider than an unpacked key's
        invariant!(bits <= 64, self.bits <= 64);

        if bits != 0 {
            if bits > self.bits {
                bits -= self.bits;
                /* avoid shift by 64 if bits is 64 - bits is never 0 here: */
                self.w |= (v >> 1) >> (bits - 1);

                self.store();
                self.p = next_word(self.p);
                self.w = 0;
                self.bits = 64;
            }

            self.bits = self.bits.wrapping_sub(bits);
            self.w |= v.wrapping_shl(self.bits);
        }
    }

    #[inline(always)]
    fn set_inc_field(&mut self, f: BkeyField, v: u64) -> bool {
        let offset = self.format.offset(f);

        if v < offset {
            return false;
        }

        let v = v - offset;

        if fls64(v) > self.format.bits(f) {
            return false;
        }

        self.set_inc_field_unchecked(f, v);
        true
    }
}

struct UnpackState<'a> {
    format: &'a BkeyFormat,
    k:      &'a [u64],
    bits:   u32,	/* bits remaining in current word */
    w:      u64,	/* current word */
    p:      u32,	/* next word */
}

impl<'a> UnpackState<'a> {
    #[inline(always)]
    fn new(format: &'a BkeyFormat, k: &'a [u64]) -> Self {
        let p = high_word_offset(format);

        Self { format, k, bits: 64 - HIGH_BIT_OFFSET, w: word(k, p) << HIGH_BIT_OFFSET, p }
    }

    #[inline(always)]
    fn get_inc_field(&mut self, f: BkeyField) -> u64 {
        let mut bits = self.format.bits(f);
        let offset = self.format.offset(f);
        let mut v = 0;

        if bits >= self.bits {
            v = self.w >> (64 - bits);
            bits -= self.bits;

            self.p = next_word(self.p);
            self.w = word(self.k, self.p);
            self.bits = 64;
        }

        /* avoid shift by 64 if bits is 0 - bits is never 64 here: */
        v |= (self.w >> 1) >> (63 - bits);
        self.w <<= bits;
        self.bits -= bits;

        v.wrapping_add(offset)
    }
}

impl BkeyFormat {
    pub fn unpack_key(&self, k: ThinRef<'_, BkeyP<impl State>>) -> Bkey {
        let mut s = UnpackState::new(self, k.as_slice());

        ebug_assert!(self.nr_fields as usize == NR_FIELDS);
        ebug_assert!(k.u64s >= self.key_u64s);
        ebug_assert!(k.format() as u32 == KEY_FORMAT_LOCAL_BTREE);
        ebug_assert!(k.u64s as u32 - self.key_u64s as u32 + BKEY_U64S as u32 <= u8::MAX as u32);

        let mut out = Bkey {
            u64s:        (k.u64s as u32 - self.key_u64s as u32 + BKEY_U64S as u32) as u8,
            format_bits: BkeyFormatBits::new()
                .with_format(KEY_FORMAT_CURRENT as u8)
                .with_needs_whiteout(k.format_bits.needs_whiteout()),
            type_:       k.type_,
            ..Default::default()
        };

        macro_rules! unpack_fields {
            ($( ($id:ident, $($field:ident).+) ),* $(,)?) => {
                $(out.$($field).+ = s.get_inc_field($id) as _;)*
            };
        }
        bkey_fields!(unpack_fields);
        out
    }

    /// Just its position: BadU64s if its u64s don't hold its fields - a check
    /// validate makes.
    pub fn try_unpack_pos<S: State>(&self, k: ThinRef<'_, BkeyP<S>>) -> Result<Bpos, S::Err<BadU64s>> {
        let mut s = UnpackState::new(self, k.as_slice());

        ebug_assert!(self.nr_fields as usize == NR_FIELDS);
        S::check(k.u64s() >= self.key_u64s as usize, || BadU64s)?;
        ebug_assert!(k.format() as u32 == KEY_FORMAT_LOCAL_BTREE);

        let inode    = s.get_inc_field(BKEY_FIELD_INODE);
        let offset   = s.get_inc_field(BKEY_FIELD_OFFSET);
        let snapshot = s.get_inc_field(BKEY_FIELD_SNAPSHOT) as u32;
        Ok(Bpos::new(inode, offset, snapshot))
    }

    pub fn unpack_pos(&self, k: ThinRef<'_, BkeyP>) -> Bpos {
        let Ok(p) = self.try_unpack_pos(k);
        p
    }

    /// Just the key, its u64s its own - not the value: None if it doesn't fit.
    pub fn pack_key(&self, k: &Bkey) -> Option<DstRoomIn<BkeyP<Unvalidated>, [Align8; BKEY_U64S]>> {
        ebug_assert!(self.nr_fields as usize == NR_FIELDS);
        ebug_assert!(k.format_bits.format() as u32 == KEY_FORMAT_CURRENT);

        let mut packed = DstRoomIn::deleted_in(self);
        let mut s = PackState::new(self, packed.as_mut_slice());

        macro_rules! pack_fields {
            ($( ($id:ident, $($field:ident).+) ),* $(,)?) => {
                $(if !s.set_inc_field($id, k.$($field).+ as u64) {
                    return None;
                })*
            };
        }
        bkey_fields!(pack_fields);
        s.finish();

        packed.format_bits.set_needs_whiteout(k.format_bits.needs_whiteout());
        packed.type_ = k.type_;

        if cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_bkey_unpack() {
            self.pack_verify(ThinRef::from(&*packed), k);
        }
        Some(packed)
    }

    /// @packed, pack_key()'s of @unpacked, unpacks to it - but for its value.
    #[cold]
    #[inline(never)]
    fn pack_verify(&self, packed: ThinRef<'_, BkeyP<Unvalidated>>, unpacked: &Bkey) {
        assert!(packed.u64s() == self.key_u64s as usize,
                "packed to {} u64s, its format's key {}", packed.u64s(), self.key_u64s);

        let unpacked = &Bkey { u64s: BKEY_U64S as u8, ..*unpacked };
        let tmp = self.unpack_key(packed);

        if plain_bytes(&tmp) != plain_bytes(unpacked) {
            let mut buf = Printbuf::new();
            let b = &self.bits_per_field;

            write!(buf, "keys differ: format u64s {} fields {} {} {} {} {}\n",
                   self.key_u64s, b[0], b[1], b[2], b[3], b[4]);

            write!(buf, "compiled unpack: ");
            unpacked.to_text(&mut buf);
            write!(buf, "\n");

            write!(buf, "c unpack:        ");
            tmp.to_text(&mut buf);
            write!(buf, "\n");

            write!(buf, "compiled unpack: ");
            packed_to_binary_text(&mut buf, &BKEY_FORMAT_CURRENT, &bkey_words(unpacked));
            write!(buf, "\n");

            write!(buf, "c unpack:        ");
            packed_to_binary_text(&mut buf, &BKEY_FORMAT_CURRENT, &bkey_words(&tmp));
            write!(buf, "\n");

            panic!("{buf}");
        }
    }

    /// @p's fields, each past its offset: None if one doesn't fit.
    #[inline(always)]
    fn pos_fields(&self, p: Bpos) -> Option<[u64; 3]> {
        let mut v = [p.inode, p.offset, p.snapshot().into()];
        for (v, f) in v.iter_mut().zip(POS_FIELDS) {
            *v = v.wrapping_sub(self.offset(f));
        }

        /*
         * Single compare per field — folds underflow + overflow.
         * Relies on two invariants from bch2_bkey_format_field_overflows():
         *   bits == unpacked_bits  =>  field_offset == 0  (no underflow)
         *   field_offset + (2^bits - 1) <= unpacked_max   (underflow wraps
         *                                                  to fls64 == 64)
         * Bitwise | to keep this branchless.
         */
        let fail = v.iter().zip(POS_FIELDS).fold(false, |fail, (&v, f)| fail | (fls64(v) > self.bits(f)));

        if unlikely(fail) { None } else { Some(v) }
    }

    /*
     * The fields of the greatest position that packs and is <= @p, and whether
     * that's @p:
     *   - underflow (in.X < field_offset): roll up — bump the next-higher
     *     field and set this field (and all below) to MAX. Underflow on inode
     *     is FAIL.
     *   - overflow (delta > field_max): clamp this field to field_max and
     *     set all lower fields to MAX (cascading), since once a higher field
     *     has been rounded down, the only way to keep @out <= @in is to make
     *     everything below it MAX too.
     */
    #[inline(always)]
    fn pos_fields_lossy(&self, mut p: Bpos) -> Option<([u64; 3], bool)> {
        let mut exact = true;

        if unlikely(u64::from(p.snapshot()) < self.offset(BKEY_FIELD_SNAPSHOT)) {
            p = spos(p.inode, p.offset, 0).checked_predecessor()?;
            exact = false;
        }

        if unlikely(p.offset < self.offset(BKEY_FIELD_OFFSET)) {
            p = spos(p.inode, 0, 0).checked_predecessor()?;
            exact = false;
        }

        if unlikely(p.inode < self.offset(BKEY_FIELD_INODE)) {
            return None;
        }

        let mut v = [p.inode, p.offset, p.snapshot().into()];
        for (v, f) in v.iter_mut().zip(POS_FIELDS) {
            *v -= self.offset(f);
        }

        /*
         * Overflow clamping with cascade: an overflowed field clamps
         * to its max and saturates the lower-order fields, giving the
         * largest packed key still <= the original pos.
         *
         * The cascaded fields' widths are independent of the branch
         * condition and can legitimately be 64 (e.g. offset in hash
         * btrees), hence u64_bitmask() and not (1ULL << bits) - 1.
         */
        if let Some(i) = v.iter().zip(POS_FIELDS).position(|(&v, f)| unlikely(fls64(v) > self.bits(f))) {
            for (v, &f) in v[i..].iter_mut().zip(&POS_FIELDS[i..]) {
                *v = u64_bitmask(self.bits(f));
            }
            exact = false;
        }

        Some((v, exact))
    }

    /// The deleted key at @v, a position's fields past their offsets: by the
    /// bit-stream state machine.
    fn pack_pos_key(&self, v: [u64; 3]) -> DstRoomIn<BkeyP<Unvalidated>, [Align8; BKEY_U64S]> {
        /*
         * bch2_bkey_pack_key() will write to all of f->key_u64s, minus the 3
         * byte header, but pack_pos() won't if the len/version fields are big
         * enough - we need to make sure to zero them out:
         */
        let mut k = DstRoomIn::deleted_in(self);

        let mut s = PackState::new(self, k.as_mut_slice());
        for (f, v) in POS_FIELDS.into_iter().zip(v) {
            s.set_inc_field_unchecked(f, v);
        }
        s.finish();
        k
    }

    /*
     * Most significant differing bit
     * Bits are indexed from 0 - return is [0, nr_key_bits)
     */
    pub fn greatest_differing_bit(&self, mut nr_key_bits: u32,
                                  l: ThinRef<'_, BkeyP<impl State>>, r: ThinRef<'_, BkeyP<impl State>>) -> u32 {
        let (l, r) = (l.as_slice(), r.as_slice());
        let mut p = high_word_offset(self);
        let mut word_bits = 64 - HIGH_BIT_OFFSET;

        ebug_assert!(nr_key_bits == self.key_bits());

        /* for big endian, skip past header */
        let mut l_v = word(l, p) & (!0u64 >> HIGH_BIT_OFFSET);
        let mut r_v = word(r, p) & (!0u64 >> HIGH_BIT_OFFSET);

        while nr_key_bits != 0 {
            if nr_key_bits < word_bits {
                l_v >>= word_bits - nr_key_bits;
                r_v >>= word_bits - nr_key_bits;
                nr_key_bits = 0;
            } else {
                nr_key_bits -= word_bits;
            }

            if l_v != r_v {
                return fls64(l_v ^ r_v) - 1 + nr_key_bits;
            }

            p = next_word(p);

            l_v = word(l, p);
            r_v = word(r, p);
            word_bits = 64;
        }

        0
    }

    /// BadU64s if a key's u64s don't hold its fields - a check validate makes.
    #[inline(always)]
    pub(super) fn try_cmp_bits<S: State>(&self, mut nr_key_bits: u32, l: ThinRef<'_, BkeyP<S>>, r: ThinRef<'_, BkeyP<S>>)
        -> Result<Ordering, S::Err<BadU64s>>
    {
        let n = self.key_u64s as usize;
        let (l, r) = (l.as_slice(), r.as_slice());

        if nr_key_bits == 0 {
            return Ok(Ordering::Equal);
        }

        S::check(n <= l.len() && n <= r.len(), || BadU64s)?;

        /* for big endian, skip past header */
        nr_key_bits += HIGH_BIT_OFFSET;
        let mut mask = !0u64 >> HIGH_BIT_OFFSET;

        for (&l_v, &r_v) in words_high_first(&l[..n]).zip(words_high_first(&r[..n])) {
            let (mut l_v, mut r_v) = (l_v & mask, r_v & mask);
            mask = !0;

            if nr_key_bits < 64 {
                l_v >>= 64 - nr_key_bits;
                r_v >>= 64 - nr_key_bits;
                return Ok(l_v.cmp(&r_v));
            }
            nr_key_bits -= 64;

            if nr_key_bits == 0 || l_v != r_v {
                return Ok(l_v.cmp(&r_v));
            }
        }

        Ok(Ordering::Equal)
    }
}

fn packed_to_binary_text(out: &mut Printbuf, f: &BkeyFormat, k: &[u64]) {
    let mut p = high_word_offset(f);
    let mut word_bits = 64 - HIGH_BIT_OFFSET;
    let mut nr_key_bits = f.key_bits() + HIGH_BIT_OFFSET;
    let mut v = word(k, p) & (!0u64 >> HIGH_BIT_OFFSET);

    if nr_key_bits == 0 {
        write!(out, "(empty)");
        return;
    }

    loop {
        let mut next_key_bits = nr_key_bits;

        if nr_key_bits < 64 {
            v >>= 64 - nr_key_bits;
            next_key_bits = 0;
        } else {
            next_key_bits -= 64;
        }

        write!(out, "{v:0width$b}", width = word_bits.min(nr_key_bits) as usize);

        if next_key_bits == 0 {
            break;
        }

        write!(out, " ");

        p = next_word(p);
        v = word(k, p);
        word_bits = 64;
        nr_key_bits = next_key_bits;
    }
}

/*
 * Note: does NOT set out->format (we don't know what it should be here!)
 *
 * Also: doesn't work on extents - it doesn't preserve the invariant that
 * if k is packed bkey_start_pos(k) will successfully pack
 */
fn transform_key(out_f: &BkeyFormat, in_f: &BkeyFormat, k: ThinRef<'_, BkeyP<impl State>>)
    -> Option<DstRoomIn<BkeyP<Unvalidated>, [Align8; BKEY_U64S]>>
{
    let mut out = DstRoomIn::deleted_in(out_f);
    let mut out_s = PackState::new(out_f, out.as_mut_slice());
    let mut in_s = UnpackState::new(in_f, k.as_slice());

    if !FIELDS.into_iter().all(|f| out_s.set_inc_field(f, in_s.get_inc_field(f))) {
        return None;
    }

    /* Can't happen because the val would be too big to unpack: */
    ebug_assert!(k.u64s() - in_f.key_u64s as usize + out_f.key_u64s as usize <= u8::MAX as usize);

    out_s.finish();

    out.set_needs_whiteout(k.needs_whiteout());
    out.set_key_type(k.key_type());
    Some(out)
}

/// @k in @out_f, its value too: None if its key doesn't pack there.
pub fn transform<'a>(out_f: &BkeyFormat, in_f: &BkeyFormat, k: ThinRef<'a, BkeyP<impl State>>) -> Option<Packed<'a>> {
    let key = transform_key(out_f, in_f, k)?;
    Some(Packed { key, val: &k.get().as_slice()[in_f.key_u64s as usize..] })
}

/// A key as a node holds it, packed: its key in the node's format -
/// pack_key()'s, or transform_key()'s - then its value.
pub struct Packed<'a> {
    pub(crate) key: DstRoomIn<BkeyP<Unvalidated>, [Align8; BKEY_U64S]>,
    pub(crate) val: &'a [u64],
}

unsafe impl DstInit<BkeyP<Unvalidated>> for Packed<'_> {
    fn size(&self) -> usize {
        self.key.bytes() + size_of_val(self.val)
    }

    fn init(self, slot: Slot<'_, BkeyP<Unvalidated>>) -> usize {
        let n = self.key.bytes() + size_of_val(self.val);
        unsafe { copy_key_u64s(slot, self.key.as_slice(), self.val) }.set_u64s(n / size_of::<u64>());
        n
    }
}

/*
 * The byte-aligned fast paths: a key is at @at in @buf, a node's buffer or a
 * PackedPos's, where the word before it is the buffer's too - the
 * loads start up to 8 bytes before the key.
 */

#[inline(always)]
fn le64_at(bytes: &[u8], at: u32) -> u64 {
    invariant!(at as usize + 8 <= bytes.len());

    u64::from_le_bytes(bytes[at as usize..][..8].try_into().unwrap())
}

#[inline(always)]
fn le32_at(bytes: &[u8], at: u32) -> u32 {
    invariant!(at as usize + 4 <= bytes.len());

    u32::from_le_bytes(bytes[at as usize..][..4].try_into().unwrap())
}

/*
 * Pack-direction sibling of unpack_field_fast(): RMW into the same 8-byte
 * window the unpack constants describe, OR'ing @v in at the field's bit
 * position. Branchless even for the zero-width sentinel: @v is guaranteed 0
 * by the caller's range check when bits==0, so the OR is a no-op. The
 * `& 63` is to keep the shift defined when shift_right == 64.
 *
 * Correctness for negative byte_offset (lowest fields): the OR'd value has
 * zeros below the field's LSB bit, so RMW preserves whatever was in those
 * bytes (the byte(s) before @bytes, and the 3-byte bkey header).
 */
#[inline(always)]
fn pack_field_fast(bytes: &mut [u8], k: u32, uf: &BkeyUnpackField, v: u64) {
    let at = k.wrapping_add_signed(uf.byte_offset as i32);
    let raw = le64_at(bytes, at) | v << (uf.shift_right & 63);

    bytes[at as usize..][..8].copy_from_slice(&raw.to_le_bytes());
}

#[inline(always)]
fn unpack_field_fast(bytes: &[u8], k: u32, uf: &BkeyUnpackField, offset: u64) -> u64 {
    if uf.shift_right == 64 {
        return offset;
    }

    let raw = le64_at(bytes, k.wrapping_add_signed(uf.byte_offset as i32));

    /* Field ends at top of register; shr brings it to bit 0 cleanly */
    /* < 64 past the sentinel: the mask only spares the shift its overflow check */
    (raw >> (uf.shift_right & 63)).wrapping_add(offset)
}

impl NodeMeta {
    /*
     * Precompute per-field unpack constants from b->format, stored in struct btree.
     *
     * For each field, picks byte_offset such that an 8-byte unaligned load ends
     * exactly at the byte after the field's MSB byte. The field lands in the
     * top of the loaded value, junk from earlier-in-memory fields lands in the
     * low bits. A single >> (64 - bits) then extracts the field cleanly.
     *
     * Only works when each field's MSB is at a byte boundary
     * (field_msb_bit % 8 == 7). bch2_bkey_format_done() rounds fields up to
     * byte width when there are spare bits, so this is the common case.
     * Formats too tight to byte-align fall back via byte_aligned_fields = false.
     */
    pub fn compute_unpack_consts(&mut self) {
        let format = self.format;
        let mut bit_offset = format.key_u64s as u32 * 64;

        if cfg!(target_endian = "big") {
            /* big-endian: not implemented yet, force fallback */
            self.byte_aligned_fields = false;
            return;
        }

        self.byte_aligned_fields = true;

        for (f, uf) in FIELDS.into_iter().zip(&mut self.unpack) {
            let bits = format.bits(f);

            uf.byte_offset = 0;
            uf.shift_right = 64;	/* sentinel: skip load, return offset */

            if bits == 0 {
                continue;
            }

            if bits > 64 {
                self.byte_aligned_fields = false;
                return;
            }

            bit_offset -= bits;
            let field_msb_bit = bit_offset + bits - 1;

            /* Need MSB at a byte boundary for single-shift extraction */
            if field_msb_bit % 8 != 7 {
                self.byte_aligned_fields = false;
                return;
            }

            /* Load 8 bytes ending at field's MSB byte + 1 */
            uf.byte_offset = ((field_msb_bit + 1) / 8) as i8 - 8;
            uf.shift_right = (64 - bits) as u8;
        }
    }

    /// Just the key at @at in @buf, not the value: by the node's unpack
    /// constants, if it's packed and the format's byte aligned.
    pub fn unpack_key_at(&self, bytes: &[u8], at: usize) -> Bkey {
        let kb = at as u32;
        invariant!(kb as usize == at, kb >= 1, kb as usize + 8 <= bytes.len());

        /*
         * Header trick: the first 4 bytes of struct bkey are
         * { u64s, format/needs_whiteout, type, pad }. Load 4 bytes
         * starting one byte BEFORE @in — so the loaded bytes are
         * [junk, u64s, format, type]. A single >> 8 drops the junk,
         * positions u64s/format/type at bytes 0/1/2, and zero-fills
         * byte 3 (the pad). Then add an immediate to bump u64s by
         * (BKEY_U64s - key_u64s) and change format from LOCAL_BTREE
         * (0) to CURRENT (1).
         *
         * The carry from u64s into the next byte can't fire: BKEY_U64s
         * is small (<= 16) and key_u64s <= BKEY_U64s, so the addition
         * to byte 0 stays within byte 0.
         */
        let hdr = le32_at(bytes, kb - 1) >> 8;

        /*
         * An unpacked key, or a format with fields that don't fit a single
         * load, takes the slow path:
         */
        if unlikely(BkeyFormatBits::from_bits((hdr >> 8) as u8).format() as u32 != KEY_FORMAT_LOCAL_BTREE ||
                    !self.byte_aligned_fields) {
            let Ok(u) = packed_at(bytes, at).unpack(self);
            return u;
        }

        /*
         * Header trick below relies on the packed key's format byte being
         * KEY_FORMAT_LOCAL_BTREE (0): the immediate add bumps it to
         * KEY_FORMAT_CURRENT (1). Also assert that the u64s addition can't
         * overflow byte 0 and corrupt the format byte (carry from u64s into
         * format would silently break things).
         */
        ebug_assert!(hdr as u8 as usize - self.format.key_u64s as usize + BKEY_U64S <= u8::MAX as usize);

        let [u64s, format, type_, pad] = hdr
            .wrapping_add((BKEY_U64S as u32).wrapping_sub(self.format.key_u64s as u32) |
                          ((KEY_FORMAT_CURRENT - KEY_FORMAT_LOCAL_BTREE) << 8))
            .to_le_bytes();
        let mut out = Bkey { u64s, format_bits: BkeyFormatBits::from_bits(format), type_, pad: [pad], ..Bkey::default() };

        macro_rules! unpack_fields {
            ($( ($id:ident, $($field:ident).+) ),* $(,)?) => {
                $(out.$($field).+ = unpack_field_fast(bytes, kb, &self.unpack[$id as usize],
                                                      self.format.offset($id)) as _;)*
            };
        }
        bkey_fields!(unpack_fields);

        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            let check = self.format.unpack_key(packed_at(bytes, at));

            assert!(plain_bytes(&out) == plain_bytes(&check),
                    "unpacked by the node's constants to {out}, by its format to {check}");
        }

        out
    }

    /*
     * Position-only sibling of unpack_key_at(): byte-aligned fast path
     * for the 3 bpos fields, avoiding the bit-stream state machine. Mirrors the
     * gate (byte_aligned_fields) and the precomputed @b->unpack[] constants.
     *
     * Profiling (sqlite-bench under FUSE, vtune): __bkey_unpack_pos was 7.5% of
     * total instructions retired via get_inc_field()'s ~25-insn-per-field state
     * machine. unpack_field_fast() is ~3 insns/field, so this trims ~70%+ of the
     * per-call cost on byte-aligned formats - which is the common case.
     */
    pub fn unpack_pos_at(&self, bytes: &[u8], at: usize) -> Bpos {
        let k = packed_at(bytes, at);

        if unlikely(!k.is_packed()) {
            return k.unpack_pos(self);
        }

        ebug_assert!(self.format.nr_fields as usize == NR_FIELDS);
        ebug_assert!(k.u64s() >= self.format.key_u64s as usize);
        ebug_assert!(k.format() as u32 == KEY_FORMAT_LOCAL_BTREE);

        if unlikely(!self.byte_aligned_fields) {
            return self.format.unpack_pos(k);
        }

        let kb = at as u32;
        let field = |f: BkeyField| unpack_field_fast(bytes, kb, &self.unpack[f], self.format.offset(f));

        let out = Bpos::new(field(BKEY_FIELD_INODE), field(BKEY_FIELD_OFFSET), field(BKEY_FIELD_SNAPSHOT) as u32);

        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            let check = self.format.unpack_pos(k);

            assert!(out == check, "unpacked by the node's constants to {out}, by its format to {check}");
        }

        out
    }

    /*
     * Exact-pack: pack @p into the key at @at in @buf, false if it doesn't fit
     * the format.
     *
     * For byte-aligned formats (the common case after bch2_bkey_format_done()
     * rounds fields up to byte width), uses three pack_field_fast() RMWs
     * against the precomputed per-field load windows.
     */
    fn pack_pos(&self, p: Bpos) -> Option<PackedPos> {
        let k = self.pack_pos_fields(self.format.pos_fields(p)?);

        if cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_bkey_unpack() {
            self.pack_pos_verify(k.key_words(), &p, true);
        }

        Some(k)
    }

    /*
     * Returns a packed key that compares <= in
     *
     * This is used in bset_search_tree(), where we need a packed pos in order to be
     * able to compare against the keys in the auxiliary search tree - and it's
     * legal to use a packed pos that isn't equivalent to the original pos,
     * _provided_ it compares <= to the original pos.
     *
     * Padding requirement is identical to bch2_bkey_pack_pos() — see
     * PackedPos.
     *
     * None if it doesn't pack; else whether it's exact.
     */
    pub fn pack_pos_lossy(&self, p: Bpos) -> Option<(PackedPos, bool)> {
        let (v, exact) = self.format.pos_fields_lossy(p)?;
        let k = self.pack_pos_fields(v);

        if cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_bkey_unpack() {
            self.pack_pos_verify(k.key_words(), &p, exact);
        }

        Some((k, exact))
    }

    /// @pos packed, if it packs, or unpacked: a bound for make_bfloat(), or
    /// a whiteout's key.
    pub fn pack_pos_or_unpacked(&self, pos: Bpos) -> PackedPos {
        self.pack_pos(pos).unwrap_or_else(|| {
            let u = Bkey { p: pos.into(), ..Bkey::new() };
            PackedPos::from_key(&bkey_words(&u))
        })
    }

    /// The deleted key at @v, a position's fields past their offsets: by the
    /// node's unpack constants if the format's byte aligned.
    #[inline(always)]
    fn pack_pos_fields(&self, v: [u64; 3]) -> PackedPos {
        if unlikely(!self.byte_aligned_fields) {
            return PackedPos::from_key(self.format.pack_pos_key(v).storage());
        }

        let mut k = PackedPos::from_key(DstRoomIn::deleted_in(&self.format).storage());
        let (buf, at) = k.buf_mut();
        let (bytes, kb) = (plain_bytes_mut(buf), at as u32 * 8);
        for (f, v) in POS_FIELDS.into_iter().zip(v) {
            pack_field_fast(bytes, kb, &self.unpack[f], v);
        }

        if cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_bkey_unpack() {
            /* Packed key is always <= unpacked struct bkey in size */
            let (packed, check) = (packed_as_read(k.key_words()), self.format.pack_pos_key(v));

            assert!(packed.as_slice() == check.as_slice(),
                    "packed by the node's constants to {:?}, by its format to {:?}",
                    self.format.try_unpack_pos(packed), self.format.try_unpack_pos(ThinRef::from(&*check)));
        }
        k
    }

    /// @out, @orig packed: equal to it if @exact, else below it with no packed
    /// key between.
    #[cold]
    #[inline(never)]
    fn pack_pos_verify(&self, out: &[u64], orig: &Bpos, exact: bool) {
        let pos = |k: &[u64]| self.format.try_unpack_pos(packed_as_read(k));
        let p = pos(out);
        let cmp = p.map(|p| p.cmp(orig));

        if exact {
            assert!(cmp == Ok(Ordering::Equal), "{orig} packed exactly, to {p:?}");
        } else {
            assert!(cmp == Ok(Ordering::Less), "{orig} packed lossily, to {p:?}: not below it");

            if let Some(successor) = self.packed_successor(out) {
                let s = pos(&successor);

                assert!(matches!(s.map(|s| s.cmp(orig)), Ok(Ordering::Equal | Ordering::Greater)),
                        "{orig} packed lossily, to {p:?}: {s:?} packs, and is closer");
            }
        }
    }

    fn packed_successor(&self, k: &[u64]) -> Option<[u64; BKEY_U64S]> {
        let f = &self.format;
        let key_u64s = f.key_u64s as usize;
        let mut nr_key_bits = self.nr_key_bits as u32;

        ebug_assert!(nr_key_bits == f.key_bits());

        if nr_key_bits == 0 {
            return None;
        }

        let mut out = [0u64; BKEY_U64S];
        out[..key_u64s].copy_from_slice(&k[..key_u64s]);

        let first_bit = HIGH_BIT_OFFSET + nr_key_bits - 1;
        let mut p = nth_word(high_word_offset(f), first_bit >> 6);
        let mut offset = 63 - (first_bit & 63);

        while nr_key_bits != 0 {
            let bits = (64 - offset).min(nr_key_bits);
            let mask = (!0u64 >> (64 - bits)) << offset;

            if out[p as usize] & mask != mask {
                out[p as usize] += 1 << offset;
                ebug_assert!(matches!((f.try_unpack_pos(packed_as_read(&out)), f.try_unpack_pos(packed_as_read(k))),
                                      (Ok(s), Ok(k)) if s > k));
                return Some(out);
            }

            out[p as usize] &= !mask;
            p = prev_word(p);
            nr_key_bits -= bits;
            offset = 0;
        }

        None
    }
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
pub fn pack_test() {
    let t = Bkey { p: spos(4134, 1250629070527416633, 0).into(), ..Bkey::new() };
    let t_words = bkey_words(&t);
    let mut p = [0u64; BKEY_U64S];

    let test_format = BkeyFormat {
        key_u64s:       3,
        nr_fields:      BkeyField::NR as u8,
        bits_per_field: [13, 64, 32, 0, 0, 0],
        ..Default::default()
    };

    let mut in_s = UnpackState::new(&BKEY_FORMAT_CURRENT, &t_words);
    let mut out_s = PackState::new(&test_format, &mut p);

    for f in FIELDS {
        let v = in_s.get_inc_field(f);

        macro_rules! field {
            ($( ($id:ident, $($field:ident).+) ),* $(,)?) => {
                match f {
                    $($id => t.$($field).+ as u64,)*
                    _ => unreachable!(),
                }
            };
        }
        let a = bkey_fields!(field);

        if a != v {
            panic!("got {v} actual {a} i {}", f as u32);
        }

        if !out_s.set_inc_field(f, v) {
            panic!("failed at {}", f as u32);
        }
    }

    assert!(test_format.pack_key(&t).is_some());
}
