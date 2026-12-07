// SPDX-License-Identifier: GPL-2.0

//! The stripe key: its layout, matching an extent's pointer to its block,
//! widening, validate and to_text (the trigger is trigger.rs's); and
//! StripeKey, a key with room for any stripe's value.
//!
//! A stripe's value is its header, then ptrs[nr_blocks] - extent entries -
//! then the checksums, [block][granule] of the type's size, then a u16 sector
//! count per block. Everything after the pointers is found through csum_type:
//! with a type this version doesn't know, a stripe stays readable but its
//! block counts can't be found - validate passes it on purpose, and only what
//! would update it stops.

use crate::util::vstructs::Align8;
use crate::alloc::lru::{LruId, LruPos};
use crate::bkey_fsck_err_on;
use crate::btree::bkey::{bkey_eq, pos, BkeyI, BkeySC, BkeyV, In, POS_MIN, BkeyOps};
use crate::data_structures::dst_room::{collect, Cursor, DstInit};
use crate::util::vstructs::{get, get_mut, InPlace, Partial, Plain, State, Unvalidated, cast_plain_slice,
    cast_plain_slice_mut, plain_bytes, plain_bytes_mut, Validated};
use crate::data::ec::format::{Stripe, StripeRedundancy, StripeWhole};
use crate::data::ec::trigger::GcStripeData;
use crate::data::extents_format::{ExtentPtr, ExtentStripePtr};
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::ptrs::{bkey_ptrs_validate, extent_ptr_to_text};
use crate::errcode::{Errcode, BchError};
use crate::format::{BKEY_PTRS_MAX, Csum, Bkey, BkeyType, BKEY_U64s_MAX, CsumType, Deleted};
use crate::fs::Fs;
use crate::btree::{iter::TransAttempt, trigger::TriggerOp};
use crate::init::error::BkeyValidate;
use crate::types::Le16;
use crate::util::alloc::Vec;
use crate::util::rcu::read_lock;
use crate::util::{Printbuf, ToText};
use crate::data_structures::dst_room::DstRoomIn;
use core::mem::{offset_of, size_of};
use core::ops::{Range, RangeInclusive};

pub(crate) const MAX_BLOCKS: usize = BKEY_PTRS_MAX as usize;

/// A set of a stripe's blocks, by index.
pub type StripeBlockMask = bitvec::BitArr!(for MAX_BLOCKS, in u16);

const STRIPE_PTRS: usize = offset_of!(Stripe, repr.ptrs);

/// The header alone, so any stripe's, in any state. Unsigned arithmetic, as
/// C's: nr_redundant past nr_blocks is damage validate doesn't catch, and wraps
/// nr_data. Offsets are into the value's tail, after the header.
impl StripeWhole {
    pub fn nr_data(&self) -> u32 {
        u32::from(self.nr_blocks).wrapping_sub(self.nr_redundant.into())
    }

    /// A checksum type this version doesn't know is an error, not a guess.
    pub fn csum_type_check(&self, fs: &Fs) -> Result<(), BchError> {
        if self.csum_type.get().known().is_none() {
            return fs.throw(Errcode::stripe_unknown_csum_type);
        }
        Ok(())
    }

    /// What its needs_reconcile should be, @devs_need if a block's device is
    /// going: that, or a redundancy change to make.
    pub fn should_need_reconcile(&self, devs_need: bool) -> bool {
        devs_need || self.redundancy().changing()
    }

    /// How many more data blocks @nr_devs RW members would let it have.
    pub fn want_can_widen(&self, nr_devs: u32, max_data_blocks: u32) -> u8 {
        stripe_widen_value(stripe_widen_target_nr_data(nr_devs, self.nr_redundant.into(), max_data_blocks),
                           self.nr_data())
    }

    pub(crate) fn csums_per_device(&self) -> u32 {
        u32::from(self.sectors.get()).div_ceil(1 << self.csum_granularity_bits)
    }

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

    /// A checksum type this version doesn't know counts as 16 bytes wide, the
    /// widest it knows.
    pub(crate) fn val_u64s(&self) -> u32 {
        let csums = u32::from(self.nr_blocks) * self.csums_per_device() * self.csum_bytes().unwrap_or(16);
        (STRIPE_PTRS as u32 + self.ptrs_bytes() as u32 + csums + u32::from(self.nr_blocks) * 2).div_ceil(8)
    }
}

impl StripeRedundancy {
    pub fn changing(self) -> bool {
        matches!(self, Self::decide | Self::lower)
    }
}

impl Stripe {
    /// A new stripe of @head's shape: none of its blocks allocated yet - their
    /// pointers, checksums and sector counts zeroes.
    pub(crate) fn new(head: &Stripe) -> impl DstInit<In<Self, Validated>> + '_ {
        head.csums_at().expect("a new stripe's checksum type");
        let tail = head.val_u64s() as usize * size_of::<u64>() - STRIPE_PTRS;
        collect(head.repr, core::iter::repeat_n(0, tail))
    }
}

/// Past the end of an Unvalidated stripe's value: a bounds error, with the
/// whole Ts it has room for.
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

/// An Unvalidated stripe's nr_blocks may run past its value.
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

/// For a checksum type this version doesn't know, csums() and blockcounts()
/// are None, and the stripe can't be updated.
impl Stripe<Validated> {
    pub fn block_ptrs(&self) -> &[ExtentPtr] {
        let Ok(p) = self.try_block_ptrs();
        p
    }

    pub fn block_ptrs_mut(&mut self) -> &mut [ExtentPtr] {
        let Ok(p) = self.try_block_ptrs_mut();
        p
    }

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

    fn data_blocks_empty(&self) -> Option<u32> {
        let counts = self.blockcounts()?;
        Some(counts.iter().take(self.nr_data() as usize).filter(|n| n.get() == 0).count() as u32)
    }

    /// Copygc's lru: STRIPE_LRU_POS_EMPTY with no data, for the delete
    /// worker; 0 (not in it) if full, or with an unknown checksum type, as it
    /// can't be updated; else how full its data blocks are, on the scale of a
    /// bucket's fragmentation lru so copygc compares the two directly.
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

    /// Its reuse group, then its live data blocks. 0 (not in it) with no data,
    /// as it's to be deleted; with as many live blocks as any stripe of its
    /// redundancy can have, as nothing can take it; or with an unknown
    /// checksum type.
    pub fn reuse_lru_pos(&self) -> u64 {
        let Some(empty) = self.data_blocks_empty() else { return 0 };
        let live = self.nr_data() - empty;

        if live == 0 || live >= BKEY_PTRS_MAX.saturating_sub(self.nr_redundant.into()) {
            return 0;
        }
        self.reuse_group() << STRIPE_REUSE_LIVE_BITS | u64::from(live)
    }

    /// What a new stripe packed into it must match.
    fn reuse_group(&self) -> u64 {
        u64::from(self.bits.algorithm()) << 32 | u64::from(self.nr_redundant) << 24 |
            u64::from(self.disk_label) << 16 | u64::from(self.sectors.get())
    }
}

/// [block][granule], each the low csum_bytes of a Csum.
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
    pub fn get(&self, block: u32, granule: u32) -> Csum {
        let mut csum = Csum::default();
        plain_bytes_mut(&mut csum)[..self.csum_bytes].copy_from_slice(&self.bytes.as_ref()[self.at(block, granule)]);
        csum
    }
}

impl<B: AsMut<[u8]>> StripeCsums<B> {
    pub fn set(&mut self, block: u32, granule: u32, csum: Csum) {
        let at = self.at(block, granule);
        self.bytes.as_mut()[at].copy_from_slice(&plain_bytes(&csum)[..self.csum_bytes]);
    }
}

pub const STRIPE_LRU_POS_EMPTY: u64 = 1;

/// Live data blocks are fewer than BKEY_PTRS_MAX: the stripes a new stripe
/// fits are one range of the lru.
const STRIPE_REUSE_LIVE_BITS: u32 = 8;

/// None if @new is too narrow to be packed into any.
pub fn stripe_reuse_lru(new: &Stripe<Validated>) -> Option<RangeInclusive<LruPos>> {
    let group = new.reuse_group();
    let at = |live, target| LruPos::new(LruId::StripeReuse.id(), group << STRIPE_REUSE_LIVE_BITS | live, target);
    let nr_data = u64::from(new.nr_data());
    (nr_data > 1).then(|| at(1, 0)..=at(nr_data - 1, u64::MAX))
}

/// A block past the value matches nothing.
pub fn ptr_matches_stripe(s: BkeySC<'_, Stripe<Validated>>, ec: ExtentStripePtr, ptr: &ExtentPtr) -> bool {
    let v = s.v();
    let block = u32::from(ec.block());
    if block >= v.nr_data() {
        return false;
    }
    let Some(sp) = v.block_ptrs().get(block as usize) else { return false };

    ptr_in_block(sp, ptr, u64::from(v.sectors.get()))
}

/// Against gc's copy of the stripe, locked.
pub fn ptr_matches_stripe_m(m: &GcStripeData, ec: ExtentStripePtr, ptr: &ExtentPtr) -> bool {
    // unsigned, as C's
    let nr_data = u32::from(m.nr_blocks).wrapping_sub(m.nr_redundant.into());
    let block = u32::from(ec.block());
    block < nr_data && ptr_in_block(&m.ptrs[block as usize], ptr, u64::from(m.sectors))
}

pub(crate) fn ptr_in_block(stripe_ptr: &ExtentPtr, data_ptr: &ExtentPtr, sectors: u64) -> bool {
    let invalid = MEMBER_INVALID as u8;
    (data_ptr.dev() == stripe_ptr.dev() || data_ptr.dev() == invalid || stripe_ptr.dev() == invalid) &&
        data_ptr.generation() == stripe_ptr.generation() &&
        data_ptr.offset() >= stripe_ptr.offset() &&
        data_ptr.offset() < stripe_ptr.offset() + sectors
}


/// The pool's widening target.
fn stripe_widen_target_nr_data(nr_devs: u32, nr_redundant: u32, max_data_blocks: u32) -> u32 {
    if nr_devs <= nr_redundant {
        return 0;
    }
    // unsigned, as C's
    let t = nr_devs.min(BKEY_PTRS_MAX).wrapping_sub(nr_redundant);
    if max_data_blocks != 0 { t.min(max_data_blocks) } else { t }
}

/// Clamped to can_widen's three bits.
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

        bkey_ptrs_validate(&v.into())
    }

    #[cold]
    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, Stripe<Unvalidated>>) {
        // Unvalidated: only the header's known to be there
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

        if s.needs_reconcile() {
            write!(out, " needs_reconcile");
        }
        if s.redundancy() != StripeRedundancy::none {
            write!(out, " redundancy=");
            s.redundancy().to_text(out);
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

    const TRIGGER: Option<BkeyType> = Some(BkeyType::stripe);

    fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        super::trigger::trigger(t, op)
    }
}


pub(crate) type StripeK<'a> = BkeySC<'a, Stripe<Validated>>;

/// One a stripe has, as only the stripe makes them: the index travels with its
/// stripe, so it can't be used with another.
#[derive(Clone, Copy)]
pub(crate) struct Block<'k> {
    s:   StripeK<'k>,
    idx: u8,
}

impl<'k> StripeK<'k> {
    /// As far as it has pointers: nr_redundant past nr_blocks, damage
    /// validate passes, would wrap nr_data().
    pub(crate) fn data_blocks(self) -> impl Iterator<Item = Block<'k>> {
        let v = self.v();
        let nr = (v.nr_data() as usize).min(v.block_ptrs().len());
        (0..nr as u8).map(move |idx| Block { s: self, idx })
    }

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

    /// Only of a stripe of a checksum type this version knows: one the
    /// trigger checked, or one in copygc's lru, which keeps the others out.
    pub(crate) fn sectors(self) -> u16 {
        let counts = self.s.v().blockcounts().expect("a stripe of a checksum type this version knows");
        counts[usize::from(self.idx)].get()
    }
}

/// Data block j of @new is @old's map[j]. Checked, as a crashed stripe
/// update's map comes from disk.
pub(crate) fn check_block_map(map: &[u8], old: StripeK<'_>, new: StripeK<'_>) -> Result<(), &'static str> {
    if map.len() > new.data_blocks().count() {
        return Err("more blocks mapped than the new stripe has data blocks");
    }

    for (n, &i) in map.iter().enumerate() {
        if old.data_block(i.into()).is_none() {
            return Err("a block mapped that isn't one of the old stripe's data blocks");
        }
        if map[..n].contains(&i) {
            return Err("an old block mapped twice");
        }
    }
    Ok(())
}


/// RW members per (disk_label, sectors), looked up once each. Sorted.
#[derive(Default)]
pub struct WidenCache(Vec<((u8, u16), u32)>);

impl WidenCache {
    pub fn new() -> Self {
        Self::default()
    }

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

    pub fn can_widen(&mut self, fs: &Fs, s: &StripeWhole) -> Result<u8, BchError> {
        let nr_devs = self.lookup(fs, s.disk_label, s.sectors.get())?;
        Ok(s.want_can_widen(nr_devs, fs.opts().ec_max_data_blocks.get().into()))
    }
}


#[derive(Clone, Copy)]
pub(crate) struct Shape {
    pub(crate) nr_blocks:             u32,
    pub(crate) nr_redundant:          u32,
    /// wraps: nr_redundant past nr_blocks is damage
    pub(crate) nr_data:               u32,
    pub(crate) sectors:               u32,
    pub(crate) csum_type:             CsumType,
    pub(crate) csum_granularity_bits: u8,
    pub(crate) csums_per_device:      u32,
}

impl Shape {
    pub(crate) fn blocks(&self) -> StripeBlockMask {
        (0..self.nr_blocks as usize).collect()
    }

    /// Its parity blocks: those after its data blocks - none, of a stripe
    /// whose nr_data wrapped.
    pub(crate) fn parity(&self) -> StripeBlockMask {
        (self.nr_data as usize..self.nr_blocks as usize).collect()
    }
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

/// Room for any stripe's value: a stripe being made's key, edited as its
/// blocks are allocated. Made empty, it's a deleted key.
#[derive(Clone)]
pub struct StripeKey {
    room: DstRoomIn<BkeyI, [Align8; BKEY_U64s_MAX as usize]>,
}

impl StripeKey {
    /// Made in place: kilobytes, too many for the stack.
    pub(crate) fn empty() -> impl ::pin_init::Init<Self> {
        let deleted = BkeyI::new(POS_MIN, Deleted::default());
        ::pin_init::init!(StripeKey { room <- DstRoomIn::init_in_place(deleted) })
    }

    pub(crate) fn stripe(&self) -> BkeySC<'_, Stripe<Validated>> {
        BkeySC::from(&*self.room).arm::<Stripe>().expect("a StripeKey's key is a stripe")
    }

    pub(crate) fn idx(&self) -> u64 {
        self.stripe().k.p.offset
    }

    /// In place: it's too big to pass by value.
    pub(crate) fn copy_from(&mut self, k: &StripeKey) {
        self.room = k.room;
    }

    pub fn set(&mut self, k: BkeySC<'_, Stripe<Validated>>) {
        self.room.set(k).expect("a key, in a room for any key")
    }

    pub(crate) fn init(&mut self, v: &Stripe) {
        self.room.set(BkeyI::new(POS_MIN, Stripe::new(v))).expect("a stripe, in a room for any key");
    }

    pub(crate) fn set_lowered(&mut self, s: BkeySC<'_, Stripe<Validated>>, redundancy: u8) {
        let old = s.v();
        let mut v: Stripe = old.to_whole();
        v.nr_blocks -= v.nr_redundant - redundancy;
        v.nr_redundant = redundancy;
        self.init(&v);
        self.room.k.p = s.k.p;

        let n = usize::from(v.nr_blocks);
        let new = self.stripe_mut();
        new.block_ptrs_mut().copy_from_slice(&old.block_ptrs()[..n]);
        new.blockcounts_mut().expect("a known checksum type").copy_from_slice(&old.blockcounts().expect("as old")[..n]);

        let (from, mut to) = (old.csums().expect("as old"), new.csums_mut().expect("a known checksum type"));
        for b in 0..n as u32 {
            for g in 0..v.csums_per_device() {
                to.set(b, g, from.get(b, g));
            }
        }
    }

    pub(crate) fn k_mut(&mut self) -> &mut Bkey {
        &mut self.room.k
    }

    pub(crate) fn stripe_mut(&mut self) -> &mut Stripe<Validated> {
        (&mut *self.room).arm::<Stripe>().expect("a StripeKey's key is a stripe").v_mut()
    }
}
