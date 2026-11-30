// SPDX-License-Identifier: GPL-2.0

//! The stripe key - a stripe's value, and its bkey methods but the trigger
//! (trigger.rs's): where in the value each of its parts is, matching an
//! extent's pointer to its block, widening, validate and to_text; and
//! StripeKey, a key with room for any stripe's value.
//!
//! A stripe's value is its header, then its blocks' pointers, ptrs[nr_blocks]
//! - the extent entries data/ptrs.rs walks - then the checksums, a 2D array
//! of [block][checksum block] of the type's size, then a u16 sector count per
//! block. So everything after the pointers is found through csum_type: with
//! one this version doesn't know, a stripe stays readable but its block counts
//! can't be found - validate passes it on purpose, and only what would update
//! it stops.
//!
//! The key is whatever holds it - a BkeyBuf a reader copied it into, or for a
//! stripe being made, a StripeKey: a key with room for all of its value,
//! edited as its blocks are allocated. What only reads a key takes it
//! borrowed, as a BkeySC.

use crate::alloc::lru::{LruId, LruPos};
use crate::bkey_fsck_err_on;
use crate::btree::bkey::{bkey_eq, pos, BkeyI, BkeySC, BkeyV, POS_MIN, BkeyOps};
use crate::util::vstructs::{get, get_mut, InPlace, Partial, Plain, State, Unvalidated, cast_plain_slice,
    cast_plain_slice_mut, plain_bytes, plain_bytes_mut, Validated};
use crate::data::ec::format::{Stripe, StripeWhole};
use crate::data::ec::trigger::GcStripeData;
use crate::data::extents::ExtentPtrDecoded;
use crate::data::extents_format::ExtentPtr;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::ptrs::{bkey_ptrs_validate, extent_ptr_to_text};
use crate::errcode::{Errcode, BchError};
use crate::format::{BkeyType, BKEY_PTRS_MAX, Csum, Bkey, BKEY_U64s_MAX, CsumType};
use crate::fs::Fs;
use crate::btree::trigger::Trigger;
use crate::init::error::BkeyValidate;
use crate::types::Le16;
use crate::util::alloc::Vec;
use crate::util::rcu::read_lock;
use crate::util::Printbuf;
use crate::data_structures::{array_vec::ArrayVec, dst_room::DstRoom};
use core::mem::{offset_of, size_of};
use core::ops::{Range, RangeInclusive};

/// The most blocks a stripe has: a pointer each, of the most a key holds.
pub(crate) const MAX_BLOCKS: usize = BKEY_PTRS_MAX as usize;

/// Where a stripe's pointers start: sizeof(struct bch_stripe).
const STRIPE_PTRS: usize = offset_of!(Stripe, repr.ptrs);

/// The header: its shape, and the sizes of the sections after it - ec/trigger.h's
/// inlines. In C's unsigned arithmetic: nr_redundant past nr_blocks is damage
/// validate doesn't catch, and wraps nr_data; csum_granularity_bits is under 31,
/// as validate checks first. Offsets are into the value's tail, after the header.
/// The header's alone, so any stripe's, in any state.
impl StripeWhole {
    pub fn nr_data(&self) -> u32 {
        u32::from(self.nr_blocks).wrapping_sub(self.nr_redundant.into())
    }

    /// A checksum type this version doesn't know is an error, not a guess.
    pub fn csum_type_check(&self, fs: &Fs) -> Result<(), BchError> {
        if self.csum_type.get().0 >= CsumType::NR {
            return fs.throw(Errcode::stripe_unknown_csum_type);
        }
        Ok(())
    }

    /// The can_widen it should have, with @nr_devs RW members in its disk
    /// label and ec_max_data_blocks @max_data_blocks: how many more data
    /// blocks they'd let it have.
    pub fn want_can_widen(&self, nr_devs: u32, max_data_blocks: u32) -> u8 {
        stripe_widen_value(stripe_widen_target_nr_data(nr_devs, self.nr_redundant.into(), max_data_blocks),
                           self.nr_data())
    }

    /// stripe_csums_per_device().
    pub(crate) fn csums_per_device(&self) -> u32 {
        u32::from(self.sectors.get()).div_ceil(1 << self.csum_granularity_bits)
    }

    /// A checksum's size - None for a type this version doesn't know:
    /// stripe_csum_bytes().
    fn csum_bytes(&self) -> Option<u32> {
        self.csum_type.get().bytes()
    }

    fn ptrs_bytes(&self) -> usize {
        usize::from(self.nr_blocks) * size_of::<ExtentPtr>()
    }

    fn csums_at(&self) -> Option<Range<usize>> {
        let start = self.ptrs_bytes();
        Some(start..start + (u32::from(self.nr_blocks) * self.csums_per_device() * self.csum_bytes()?) as usize)
    }

    fn blockcounts_at(&self) -> Option<Range<usize>> {
        let start = self.csums_at()?.end;
        Some(start..start + usize::from(self.nr_blocks) * size_of::<u16>())
    }

    /// stripe_val_u64s(), as validate has it: for a checksum type this version
    /// doesn't know, as though it were 16 bytes wide, the widest it knows.
    pub(crate) fn val_u64s(&self) -> u32 {
        let csums = u32::from(self.nr_blocks) * self.csums_per_device() * self.csum_bytes().unwrap_or(16);
        (STRIPE_PTRS as u32 + self.ptrs_bytes() as u32 + csums + u32::from(self.nr_blocks) * 2).div_ceil(8)
    }
}

/// The section of a stripe's tail at @r, as Ts: a bounds error past the end of
/// an Unvalidated stripe's value, with the whole Ts it has room for.
fn section<S: State, T: Plain>(b: &[u8], r: Range<usize>) -> Result<&[T], S::Err<Partial<&[T]>>> {
    fn whole<T: Plain>(b: &[u8]) -> &[T] {
        cast_plain_slice(&b[..b.len() / size_of::<T>() * size_of::<T>()]).expect("a stripe's section, aligned")
    }
    get::<S, _>(b, r).map(whole).map_err(|e| S::map_err(e, |p| Partial { have: whole(p.have), err: p.err }))
}

fn section_mut<S: State, T: Plain>(b: &mut [u8], r: Range<usize>)
    -> Result<&mut [T], S::Err<Partial<&mut [T]>>>
{
    fn whole<T: Plain>(b: &mut [u8]) -> &mut [T] {
        let n = b.len() / size_of::<T>() * size_of::<T>();
        cast_plain_slice_mut(&mut b[..n]).expect("a stripe's section, aligned")
    }
    get_mut::<S, _>(b, r).map(whole).map_err(|e| S::map_err(e, |p| Partial { have: whole(p.have), err: p.err }))
}

/// Its blocks' pointers and sector counts, nr_blocks of each, in either
/// state: an Unvalidated stripe's nr_blocks, which validate hasn't checked,
/// may run past its value - a bounds error, with those there are.
impl<S: InPlace> Stripe<S> {
    pub fn try_block_ptrs(&self) -> Result<&[ExtentPtr], S::Err<Partial<&[ExtentPtr]>>> {
        section::<S, _>(&self.ptrs, 0..self.ptrs_bytes())
    }

    pub fn try_block_ptrs_mut(&mut self) -> Result<&mut [ExtentPtr], S::Err<Partial<&mut [ExtentPtr]>>> {
        let n = self.ptrs_bytes();
        section_mut::<S, _>(&mut self.ptrs, 0..n)
    }

    /// None where they can't be found: past checksums of a type this version
    /// doesn't know, or of a granularity validate rejects.
    pub fn try_blockcounts(&self) -> Option<Result<&[Le16], S::Err<Partial<&[Le16]>>>> {
        S::check(self.csum_granularity_bits < 31, || ()).ok()?;
        Some(section::<S, _>(&self.ptrs, self.blockcounts_at()?))
    }
}

/// A stripe's sections: its blocks' pointers, the checksums, a 2D array of
/// [block][granule] of the type's size, and a u16 sector count per block - as
/// long as validate checks they are. Everything past the pointers is found
/// through csum_type: for one this version doesn't know - a newer version's
/// stripe, which validate passes on purpose - csums() and blockcounts() are
/// None, and the stripe can't be updated.
impl Stripe<Validated> {
    pub fn block_ptrs(&self) -> &[ExtentPtr] {
        let Ok(p) = self.try_block_ptrs();
        p
    }

    pub fn block_ptrs_mut(&mut self) -> &mut [ExtentPtr] {
        let Ok(p) = self.try_block_ptrs_mut();
        p
    }

    /// The checksums, a 2D array of [block][granule] - None for a checksum
    /// type this version doesn't know.
    pub fn csums(&self) -> Option<StripeCsums<&[u8]>> {
        let at = self.csums_at()?;
        Some(StripeCsums { bytes: &self.ptrs[at], csum_bytes: self.csum_bytes()? as usize,
                           per_device: self.csums_per_device() as usize })
    }

    pub fn csums_mut(&mut self) -> Option<StripeCsums<&mut [u8]>> {
        let (at, csum_bytes, per_device) = (self.csums_at()?, self.csum_bytes()? as usize,
                                            self.csums_per_device() as usize);
        Some(StripeCsums { bytes: &mut self.ptrs[at], csum_bytes, per_device })
    }

    pub fn blockcounts(&self) -> Option<&[Le16]> {
        let Ok(c) = self.try_blockcounts()?;
        Some(c)
    }

    pub fn blockcounts_mut(&mut self) -> Option<&mut [Le16]> {
        let at = self.blockcounts_at()?;
        Some(cast_plain_slice_mut(&mut self.ptrs[at]).expect("a stripe's block counts, aligned"))
    }

    /// How many of its data blocks are empty: None with a checksum type this
    /// version doesn't know, which hides its block counts.
    fn data_blocks_empty(&self) -> Option<u32> {
        let counts = self.blockcounts()?;
        Some(counts.iter().take(self.nr_data() as usize).filter(|n| n.get() == 0).count() as u32)
    }

    /// Its time in the stripe fragmentation lru, copygc's: STRIPE_LRU_POS_EMPTY
    /// if it has no data, for the stripe_delete worker; 0, not in it, if it's
    /// full; else how full its data blocks are, on the scale of a bucket's
    /// fragmentation lru time, so copygc compares the two directly. Not in it
    /// with a checksum type this version doesn't know: it can't be evacuated
    /// or deleted, which would update it.
    ///
    /// Written by the stripe trigger, checked by check_lrus.
    pub fn fragmentation_lru_pos(&self) -> u64 {
        let Some(empty) = self.data_blocks_empty() else { return 0 };
        let nr_data = self.nr_data();
        let nonempty = u64::from(nr_data - empty);

        if nonempty == 0 {
            STRIPE_LRU_POS_EMPTY
        } else if empty == 0 {
            0
        } else {
            (nonempty << 31) / u64::from(nr_data)
        }
    }

    /// Its time in the stripe reuse lru: its group, reuse_group(), then how
    /// many live data blocks it has - fewer than a new stripe packed into it
    /// has data blocks. Not in it, 0: with no data, as it's to be deleted;
    /// with as many live blocks as a stripe of its redundancy can have data
    /// blocks, as nothing can take it; or with a checksum type this version
    /// doesn't know, as it can't be updated.
    ///
    /// Written by the stripe trigger, checked by check_lrus.
    pub fn reuse_lru_pos(&self) -> u64 {
        let Some(empty) = self.data_blocks_empty() else { return 0 };
        let live = self.nr_data() - empty;

        if live == 0 || live >= BKEY_PTRS_MAX.saturating_sub(self.nr_redundant.into()) {
            return 0;
        }
        self.reuse_group() << STRIPE_REUSE_LIVE_BITS | u64::from(live)
    }

    /// What a new stripe packed into it must match: may_reuse_stripe()'s
    /// static checks.
    fn reuse_group(&self) -> u64 {
        u64::from(self.bits.algorithm()) << 32 | u64::from(self.nr_redundant) << 24 |
            u64::from(self.disk_label) << 16 | u64::from(self.sectors.get())
    }
}

/// A stripe's checksums: a 2D array of [block][granule], each csum_bytes
/// wide - the low bytes of a Csum.
pub struct StripeCsums<B> {
    bytes:      B,
    csum_bytes: usize,
    per_device: usize,
}

impl<B> StripeCsums<B> {
    fn at(&self, block: u32, granule: u32) -> Range<usize> {
        debug_assert!((granule as usize) < self.per_device);
        let start = (block as usize * self.per_device + granule as usize) * self.csum_bytes;
        start..start + self.csum_bytes
    }
}

impl<B: AsRef<[u8]>> StripeCsums<B> {
    /// stripe_csum_get().
    pub fn get(&self, block: u32, granule: u32) -> Csum {
        let mut csum = Csum::default();
        plain_bytes_mut(&mut csum)[..self.csum_bytes].copy_from_slice(&self.bytes.as_ref()[self.at(block, granule)]);
        csum
    }
}

impl<B: AsMut<[u8]>> StripeCsums<B> {
    /// stripe_csum_set().
    pub fn set(&mut self, block: u32, granule: u32, csum: Csum) {
        let at = self.at(block, granule);
        self.bytes.as_mut()[at].copy_from_slice(&plain_bytes(&csum)[..self.csum_bytes]);
    }
}

pub const STRIPE_LRU_POS_EMPTY: u64 = 1;

/// A stripe's time in the reuse lru is its group, then its live data blocks -
/// fewer than BKEY_PTRS_MAX: the stripes a new stripe fits are one range
/// of the lru, and stripe_reuse() walks only that.
const STRIPE_REUSE_LIVE_BITS: u32 = 8;

/// The stripe reuse lru's entries new stripe @new may be packed into, fewest
/// live blocks first: None if it's too narrow to take any.
pub fn stripe_reuse_lru(new: &Stripe<Validated>) -> Option<RangeInclusive<LruPos>> {
    let group = new.reuse_group();
    let at = |live, target| LruPos::new(LruId::StripeReuse.id(), group << STRIPE_REUSE_LIVE_BITS | live, target);
    let nr_data = u64::from(new.nr_data());
    (nr_data > 1).then(|| at(1, 0)..=at(nr_data - 1, u64::MAX))
}

/// Whether @p is the data block its stripe_ptr names in @s. A block past the
/// value matches nothing.
pub fn ptr_matches_stripe(s: BkeySC<'_, Stripe<Validated>>, p: &ExtentPtrDecoded) -> bool {
    assert!(p.has_ec, "matching a pointer without a stripe against one");

    let v = s.v();
    let block = u32::from(p.ec.block());
    if block >= v.nr_data() {
        return false;
    }
    let Some(sp) = v.block_ptrs().get(block as usize) else { return false };

    ptr_in_block(sp, &p.ptr, u64::from(v.sectors.get()))
}

/// ptr_matches_stripe(), against gc's copy of the stripe, locked.
pub fn ptr_matches_stripe_m(m: &GcStripeData, p: &ExtentPtrDecoded) -> bool {
    assert!(p.has_ec, "matching a pointer without a stripe against one");

    // unsigned, as C's
    let nr_data = u32::from(m.nr_blocks).wrapping_sub(m.nr_redundant.into());
    let block = u32::from(p.ec.block());
    block < nr_data && ptr_in_block(&m.ptrs[block as usize], &p.ptr, u64::from(m.sectors))
}

/// Whether @data_ptr is in the block of @sectors at @stripe_ptr.
pub(crate) fn ptr_in_block(stripe_ptr: &ExtentPtr, data_ptr: &ExtentPtr, sectors: u64) -> bool {
    let invalid = MEMBER_INVALID as u8;
    (data_ptr.dev() == stripe_ptr.dev() || data_ptr.dev() == invalid || stripe_ptr.dev() == invalid) &&
        data_ptr.generation() == stripe_ptr.generation() &&
        data_ptr.offset() >= stripe_ptr.offset() &&
        data_ptr.offset() < stripe_ptr.offset() + sectors
}


/// How many data blocks @nr_devs devices could give a stripe with
/// @nr_redundant parity blocks - the pool's widening target - capped at
/// BKEY_PTRS_MAX, and at @max_data_blocks if that's set (the
/// ec_max_data_blocks option): stripe_widen_target_nr_data().
fn stripe_widen_target_nr_data(nr_devs: u32, nr_redundant: u32, max_data_blocks: u32) -> u32 {
    if nr_devs <= nr_redundant {
        return 0;
    }
    // unsigned, as C's
    let t = nr_devs.min(BKEY_PTRS_MAX).wrapping_sub(nr_redundant);
    if max_data_blocks != 0 { t.min(max_data_blocks) } else { t }
}

/// What a stripe's can_widen holds: target - actual data blocks, clamped to
/// its three bits.
fn stripe_widen_value(target_nr_data: u32, actual_nr_data: u32) -> u8 {
    (target_nr_data as i32).wrapping_sub(actual_nr_data as i32).clamp(0, 7) as u8
}

impl BkeyOps for Stripe {
    fn validate(v: &BkeyValidate<'_, '_, Stripe<Unvalidated>>) -> Result<(), BchError> {
        let s = v.k.v();

        // checked before val_u64s(), which shifts by it
        bkey_fsck_err_on!(v, s.csum_granularity_bits >= 31, stripe_csum_granularity_bad,
                          "invalid csum granularity ({} >= 31)", s.csum_granularity_bits)?;

        bkey_fsck_err_on!(v, bkey_eq(v.k.k.p, POS_MIN) || v.k.k.p > pos(0, u32::MAX.into()),
                          stripe_pos_bad, "stripe at bad pos")?;

        let val_u64s = v.k.val_bytes().len() / 8;
        bkey_fsck_err_on!(v, val_u64s < s.val_u64s() as usize, stripe_val_size_bad,
                          "incorrect value size ({} < {})", val_u64s, s.val_u64s())?;

        bkey_fsck_err_on!(v, s.sectors.get() == 0, stripe_sectors_zero, "invalid sectors zero")?;

        bkey_ptrs_validate(&v.as_read())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, Stripe<Unvalidated>>) {
        // the header's there, but not what's after it
        let s = k.v();

        // nr_redundant past nr_blocks is damage, printed as is
        write!(out, "algo {} sectors {} blocks {}:{} csum {} gran ",
               s.algorithm(), s.sectors.get(), s.nr_data(), s.nr_redundant, s.csum_type.get());
        match 1u64.checked_shl(s.csum_granularity_bits.into()) {
            Some(gran) => write!(out, "{gran}"),
            None => write!(out, "(invalid shift {})", s.csum_granularity_bits),
        }

        write!(out, " label=");
        if s.disk_label != 0 {
            match fs {
                Some(fs) => fs.disk_path_to_text(out, u32::from(s.disk_label) - 1),
                None     => write!(out, "{}", s.disk_label - 1),
            }
        } else {
            write!(out, "(none)");
        }

        if s.needs_reconcile() != 0 {
            write!(out, " needs_reconcile");
        }
        if s.can_widen() != 0 {
            write!(out, " can_widen={}", s.can_widen());
        }

        let mut out = out.indent(2);
        let rcu = read_lock();

        let (ptrs, mut short) = match s.try_block_ptrs() {
            Ok(p)  => (p, None),
            Err(p) => (p.have, Some("pointers")),
        };
        let counts = match s.try_blockcounts() {
            Some(Ok(c))  => c,
            Some(Err(c)) => { short = short.or(Some("sector counts")); c.have }
            None         => &[],
        };

        for (i, ptr) in ptrs.iter().enumerate() {
            out.newline();
            extent_ptr_to_text(&mut out, fs, ptr, &rcu);

            if let Some(n) = counts.get(i) {
                write!(out, "#{}", n.get());
            }
        }

        if let Some(what) = short {
            out.newline();
            write!(out, "(its blocks' {what} run past the end of the value)");
        }
    }

    crate::data::ptrs::ptrs_ops!();

    const TRIGGER: Option<&'static Trigger> = Some(&super::trigger::STRIPE);
}


/// A stripe, as the trigger sees one going in or out.
pub(crate) type StripeK<'a> = BkeySC<'a, Stripe<Validated>>;


/// A block of a stripe: the stripe, and one of its blocks by index - one it
/// has, as only the stripe makes them. The index travels with its stripe, so
/// it can't be used with another: what's wanted of a block - its pointer, its
/// number, its sector count - is asked of the Block.
#[derive(Clone, Copy)]
pub(crate) struct Block<'k> {
    s:   StripeK<'k>,
    idx: u8,
}

impl<'k> StripeK<'k> {
    /// Its data blocks, as far as it has pointers: nr_redundant past
    /// nr_blocks, damage validate passes, would wrap nr_data().
    pub(crate) fn data_blocks(self) -> impl Iterator<Item = Block<'k>> {
        let v = self.v();
        let nr = (v.nr_data() as usize).min(v.block_ptrs().len());
        (0..nr as u8).map(move |idx| Block { s: self, idx })
    }

    /// Data block @i, if it has one.
    pub(crate) fn data_block(self, i: usize) -> Option<Block<'k>> {
        self.data_blocks().nth(i)
    }
}

impl<'k> Block<'k> {
    pub(crate) fn stripe(self) -> StripeK<'k> {
        self.s
    }

    pub(crate) fn idx(self) -> u8 {
        self.idx
    }

    pub(crate) fn ptr(self) -> ExtentPtr {
        self.s.v().block_ptrs()[usize::from(self.idx)]
    }

    /// Its sector count. Of a stripe of a checksum type this version knows:
    /// one the trigger's csum_type_check() passed, or one in the stripe lru -
    /// copygc's - which fragmentation_lru_pos() keeps the others out of.
    pub(crate) fn sectors(self) -> u16 {
        let counts = self.s.v().blockcounts().expect("a stripe of a checksum type this version knows");
        counts[usize::from(self.idx)].get()
    }
}

/// The blocks of @old that block map @map says @new carries - data block j
/// of @new is @old's map[j], for the first map.len() - checked against the
/// two: each one of @old's data blocks, none twice, and no more than @new has
/// data blocks. A stripe update's map is checked here, as a crashed one's
/// comes from disk.
pub(crate) fn carried_blocks<'k>(map: &[u8], old: StripeK<'k>, new: StripeK<'_>)
    -> Result<ArrayVec<Block<'k>, MAX_BLOCKS>, &'static str>
{
    if map.len() > new.data_blocks().count() {
        return Err("more blocks mapped than the new stripe has data blocks");
    }

    let mut carried: ArrayVec<Block<'k>, MAX_BLOCKS> = ArrayVec::new();
    for &i in map {
        let b = old.data_block(i.into()).ok_or("a block mapped that isn't one of the old stripe's data blocks")?;
        if carried.iter().any(|c| c.idx == i) {
            return Err("an old block mapped twice");
        }
        carried.push(b);
    }
    Ok(carried)
}


// ── The widen cache ──────────────────────────────────────────────────────

/// How many RW members each (disk_label, sectors) has - the widening target
/// a stripe there has - looked up once each: C's widen_cache. Sorted by
/// (disk_label, sectors).
#[derive(Default)]
pub struct WidenCache(Vec<((u8, u16), u32)>);

impl WidenCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// @disk_label's RW members, for a stripe of @sectors.
    pub fn lookup(&mut self, fs: &Fs, disk_label: u8, sectors: u16) -> Result<u32, BchError> {
        let key = (disk_label, sectors);
        match self.0.binary_search_by_key(&key, |e| e.0) {
            Ok(i) => Ok(self.0[i].1),
            Err(i) => {
                let nr = fs.ec_rw_member_devs_nr(disk_label, sectors);
                self.0.push((key, nr))?;
                self.0[i..].rotate_right(1);
                Ok(nr)
            }
        }
    }

    /// The can_widen stripe @s should have now: how many more data blocks
    /// its disk label's RW members would let it have.
    pub fn can_widen(&mut self, fs: &Fs, s: &StripeWhole) -> Result<u8, BchError> {
        let nr_devs = self.lookup(fs, s.disk_label, s.sectors.get())?;
        Ok(s.want_can_widen(nr_devs, fs.opts().ec_max_data_blocks.get().into()))
    }
}


// ── A stripe's key ───────────────────────────────────────────────────────

/// The stripe's shape, copied out of its header.
#[derive(Clone, Copy)]
pub(crate) struct Shape {
    pub(crate) nr_blocks:             u32,
    pub(crate) nr_redundant:          u32,
    /// unsigned, as C's - nr_redundant past nr_blocks is damage
    pub(crate) nr_data:               u32,
    pub(crate) sectors:               u32,
    pub(crate) csum_type:             CsumType,
    pub(crate) csum_granularity_bits: u8,
    pub(crate) csums_per_device:      u32,
}

pub(crate) fn shape(s: BkeySC<'_, Stripe<Validated>>) -> Shape {
    let v = s.v();
    Shape {
        nr_blocks:             v.nr_blocks.into(),
        nr_redundant:          v.nr_redundant.into(),
        nr_data:               v.nr_data(),
        sectors:               v.sectors.get().into(),
        csum_type:             v.csum_type.get(),
        csum_granularity_bits: v.csum_granularity_bits,
        csums_per_device:      v.csums_per_device(),
    }
}

/// A stripe's key with room for all of its value - as much as any key holds,
/// its u64s being a u8: the key of a stripe being made, edited as its blocks
/// are allocated. Made empty, it's a deleted key, no stripe.
#[repr(C)]
#[derive(Clone)]
pub struct StripeKey {
    room: DstRoom<BkeyI, [u64; BKEY_U64s_MAX as usize]>,
}

impl StripeKey {
    /// A deleted key, no stripe, made in place: kilobytes, too many for the
    /// stack.
    pub(crate) fn empty() -> impl ::pin_init::Init<Self> {
        ::pin_init::init!(StripeKey { room <- DstRoom::init_default() })
    }

    /// Its stripe: the key, as long as its u64s say.
    pub(crate) fn stripe(&self) -> BkeySC<'_, Stripe<Validated>> {
        BkeySC::from(&*self.room).arm::<Stripe>().expect("a StripeKey's key is a stripe")
    }

    /// Its slot: the stripe's index.
    pub(crate) fn idx(&self) -> u64 {
        self.stripe().k.p.offset
    }

    /// Make it a copy of @k, in place: it's too big to pass by value.
    pub(crate) fn copy_from(&mut self, k: &StripeKey) {
        self.room = k.room;
    }

    /// Make it @k: bkey_reassemble().
    pub fn set(&mut self, k: BkeySC<'_, Stripe<Validated>>) {
        self.room.set_key(k)
    }

    /// Make it a new stripe, @v its header: bkey_stripe_init(), and the value
    /// as long as @v says. Past the header it's as it was - zeroed, for a new
    /// stripe.
    pub(crate) fn init(&mut self, v: &Stripe) {
        let mut k = Bkey::new();
        k.set_key_type(BkeyType::stripe);
        k.set_val_bytes(v.val_u64s() as usize * size_of::<u64>());

        self.room.k = k;
        plain_bytes_mut(self.room.val_mut())[..size_of::<Stripe>()].copy_from_slice(plain_bytes(v));
    }

    /// Its header, to edit: its position, say.
    pub(crate) fn k_mut(&mut self) -> &mut Bkey {
        &mut self.room.k
    }

    /// Its stripe's value, to edit.
    pub(crate) fn stripe_mut(&mut self) -> &mut Stripe<Validated> {
        (&mut *self.room).arm::<Stripe>().expect("a StripeKey's key is a stripe").v_mut()
    }
}
