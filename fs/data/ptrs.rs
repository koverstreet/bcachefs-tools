//! Keys with pointers - btree node pointers, extents, indirect extents,
//! stripes: the key types whose value HasPtrs. A key
//! narrows to one with arm::<Ptrs>() - BkeySC<'_, Ptrs> and the rest, the
//! same keys with the other arms dropped. Two families, by what the entries
//! are: PtrsMut's are a List the value ends in, which edits grow and shrink;
//! Ptrs' - those, or a stripe's array of pointers - are walked as the arms
//! they are, in the key's state (BkeyVPtrs).
//!
//! An entry's type is the lowest set bit of its first word; how long a type
//! newer than this code is, only the filesystem's table says (sb
//! extent_type_u64s). So a walk steps by that table, and hands out a type
//! this code doesn't know as Unknown, its bytes - validate passes those.
//! Where an Unvalidated key's walk can't step, error() says why, so printing
//! a damaged key shows the damage: an entry of a type the filesystem doesn't
//! know, or one that runs past the value's end - which validate reports as
//! different errors, and to_text prints differently.
//!
//! The bkey methods - validate, to_text, swab - are ptrs/ops.rs's; editing a
//! key's entries, ptrs/edit.rs's; picking a pointer to read, ptrs/read.rs's;
//! masks of a key's pointers, ptrs/mask.rs's.

use crate::alloc::disk_groups::Target;
use crate::btree::bkey::{AnyVal, BkeyS, BkeySC, BkeyV, BkeyVal, BkeyVMut, KeyCursor, KeyState};
use crate::btree::bkey_methods::SetError;
use crate::btree::iter::{BtreeIter, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::data::checksum::NONCE_EXTENT;
use crate::data::extents::{BkeyVExtents, ExtentCrcUnpacked, ExtentPtrDecoded};
use crate::errcode::BchError;
use crate::data::ec::format::Stripe;
use crate::data::reflink_format::ReflinkV;
use crate::data::extents_format::{BtreePtr, BtreePtrV2, Extent, ExtentCrc32, ExtentPtr, CRC32_NONCE_MAX, CRC32_SIZE_MAX,
    CRC64_NONCE_MAX, CRC64_SIZE_MAX, CRC128_NONCE_MAX, CRC128_SIZE_MAX,
    ExtentCrc128, ExtentCrc64, ExtentFlags, ExtentCrc64Bits,
    ExtentCrc128Bits, ExtentEntryType, AnyExtentEntry, extent_entry_type_at};
use crate::init::dev::DevsList;
use crate::opts::IoOpts;
use crate::sb::members_format::MEMBER_INVALID;
use crate::fs::Fs;
use crate::debug::trace::events;
use crate::typeinfo::{AccessError, ResolveError};
use crate::util::projections::VolatilePeek;
use crate::types::{Le32, Le64};
use crate::util::rcu::{read_lock, ReadGuard};
use crate::util::vstructs::{self, plain_bytes, plain_bytes_mut, Entries, EntryWalk, Exact, InPlace, List, Measure,
                            Unvalidated, UnvalidatedWalk, Validated, VStructError, WalkState};
use crate::data_structures::array_vec::ArrayVec;
use core::mem::size_of;
use crate::format::{Bversion, CompressionType, DataType, MemberState, Nonce, BkeyType,
    Csum, Bkey, CsumType};
use sum_refinements::{sum_refinement, Form, Refines};

mod edit;
mod read;
mod ops;
mod mask;

pub(crate) use edit::CrcPack;
pub use mask::{brand, Branded, PtrBits, PtrMask};
pub use read::{dev_to_text, BkeyVRead, DevIoFailures, IoFailures};
pub use ops::{bkey_ptrs_to_text, bkey_ptrs_validate, ptr_swab};
pub(crate) use ops::{extent_ptr_to_text, ptrs_ops};

pub use crate::data::extents_format::{ExtentEntry, ExtentEntryMut};

/// The filesystem's entry lengths in u64s, which know types newer than this
/// code: its table, each entry's read as the walk steps past it.
#[derive(Clone, Copy)]
pub struct EntrySizes<'a> {
    u64s: &'a [VolatilePeek<u8>; 31],
    nr:   u8,
}

impl<'a> EntrySizes<'a> {
    pub(crate) fn of(fs: &'a Fs) -> Self {
        EntrySizes { u64s: &fs.sb.extent_type_u64s, nr: fs.sb.extent_types_known.get() }
    }
}

impl<'a> From<&'a Fs> for EntrySizes<'a> {
    fn from(fs: &'a Fs) -> Self {
        Self::of(fs)
    }
}

static OURS: [VolatilePeek<u8>; 31] = {
    let mut u64s = [const { VolatilePeek::new(0) }; 31];
    let mut ty = 0;
    while ty < ExtentEntryType::NR {
        if let Some(bytes) = ExtentEntry::arm_bytes(ty) {
            u64s[ty as usize] = VolatilePeek::new((bytes / size_of::<u64>()) as u8);
        }
        ty += 1;
    }
    u64s
};

impl EntrySizes<'static> {
    /// This code's own, for a key it built: no entry of a type newer than it.
    pub(crate) fn ours() -> Self {
        EntrySizes { u64s: &OURS, nr: ExtentEntryType::NR as u8 }
    }
}

/// An entry's length, its type's in the table: an error for a type the
/// filesystem doesn't know - so not its length either - where a walk stops.
impl<S: InPlace> Measure<AnyExtentEntry<S>> for EntrySizes<'_> {
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError> {
        let ty = extent_entry_type_at(b);
        let known = &self.u64s[..usize::from(self.nr).min(self.u64s.len())];
        match known.get(ty as usize).map(VolatilePeek::get) {
            Some(u64s) if u64s != 0 => Ok(usize::from(u64s) * size_of::<u64>()),
            _ => Err(VStructError::UnknownTag { ty: "AnyExtentEntry", tag: ty.into() }),
        }
    }
}

pub trait EntryState: KeyState + InPlace + WalkState<AnyExtentEntry<Self>> {}

impl<S: KeyState + InPlace + WalkState<AnyExtentEntry<S>>> EntryState for S {}

pub(crate) type EntryList<S> = List<AnyExtentEntry<S>, S>;

/// A key's extent entries, in its state S: its List - or a stripe's pointers,
/// which aren't one: nr_blocks of them, or of an Unvalidated stripe those its
/// value has room for.
pub enum KeyEntries<'a, S: InPlace> {
    List(&'a EntryList<S>),
    Stripe(&'a [ExtentPtr]),
}

impl<'a, S: EntryState> KeyEntries<'a, S> {
    pub fn bytes(&self) -> &'a [u8] {
        match *self {
            Self::List(l)   => l.as_bytes(),
            Self::Stripe(p) => plain_bytes(p),
        }
    }

    pub fn walk<'f>(&self, sizes: EntrySizes<'f>) -> ExtentEntries<'a, 'f, S> {
        ExtentEntries(match *self {
            Self::List(l)   => Walk::List(l.iter_by(sizes)),
            Self::Stripe(p) => Walk::Stripe(p.iter().enumerate()),
        })
    }

    /// Each pointer of the key whose header is @k, with the last crc before it
    /// and the stripe_ptr just before it: bkey_for_each_ptr_decode(). Where
    /// the walk stops, it ends, as extent_entry_next_safe().
    pub fn ptrs_decoded<'f>(&self, k: &'a Bkey, sizes: EntrySizes<'f>) -> impl Iterator<Item = DecodedPtr<'a>> + use<'a, 'f, S> {
        let mut crc = None;
        let mut ec = None;

        self.walk(sizes).filter_map(#[inline(always)] move |(pos, e)| match e {
            ExtentEntry::ptr(ptr) => Some(DecodedPtr {
                p: ExtentPtrDecoded {
                    crc: crc.unwrap_or_else(|| crc_none(k)),
                    ptr: *ptr,
                    ec:  ec.take(),
                    ..Default::default()
                },
                ptr,
                pos,
            }),
            ExtentEntry::stripe_ptr(s) => {
                ec = Some(*s);
                None
            }
            e => {
                if let Some(c) = crc_unpack(k, e) {
                    crc = Some(c);
                }
                None
            }
        })
    }
}

enum Walk<'a, 'f, S: EntryState> {
    List(Entries<'a, AnyExtentEntry<S>, S, Exact, EntrySizes<'f>>),
    Stripe(core::iter::Enumerate<core::slice::Iter<'a, ExtentPtr>>),
}

/// An Unvalidated key's walk ends at an entry that can't be one: error() says
/// where, and why.
pub struct ExtentEntries<'a, 'f, S: EntryState>(Walk<'a, 'f, S>);

impl<'a, S: EntryState> Iterator for ExtentEntries<'a, '_, S> {
    type Item = (EntryPos, ExtentEntry<'a>);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Walk::List(w)   => {
                let at = EntryPos(w.offset() / size_of::<u64>());
                w.next().map(|e| (at, e.typed()))
            }
            Walk::Stripe(w) => w.next().map(|(i, p)| (EntryPos(i), ExtentEntry::ptr(p))),
        }
    }
}

impl<'a, 'f, S: EntryState> ExtentEntries<'a, 'f, S> {
    pub fn types(self) -> impl Iterator<Item = u32> + use<'a, 'f, S> {
        let mut w = self.0;
        core::iter::from_fn(move || match &mut w {
            Walk::List(w)   => w.next().map(|e| e.ty()),
            Walk::Stripe(w) => w.next().map(|_| ExtentEntryType::ptr.0),
        })
    }
}

impl ExtentEntries<'_, '_, Unvalidated> {
    pub fn error(&self) -> Option<(usize, VStructError)> {
        match &self.0 {
            Walk::List(w)   => w.error().map(|e| (w.offset(), e)),
            Walk::Stripe(_) => None,
        }
    }
}

pub enum KeyEntriesMut<'a, S: InPlace> {
    List(&'a mut EntryList<S>),
    Stripe(&'a mut [ExtentPtr]),
}

impl<'a, S: EntryState> KeyEntriesMut<'a, S> {
    pub fn walk<'f>(self, sizes: EntrySizes<'f>) -> ExtentEntriesMut<'a, 'f, S> {
        ExtentEntriesMut(match self {
            Self::List(l)   => WalkMut::List(l.iter_mut_by(sizes)),
            Self::Stripe(p) => WalkMut::Stripe(p.iter_mut().enumerate()),
        })
    }
}

impl KeyEntriesMut<'_, Unvalidated> {
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Self::List(l)   => l.as_bytes_mut(),
            Self::Stripe(p) => plain_bytes_mut(*p),
        }
    }
}

enum WalkMut<'a, 'f, S: EntryState> {
    List(vstructs::EntriesMut<'a, AnyExtentEntry<S>, S, Exact, EntrySizes<'f>>),
    Stripe(core::iter::Enumerate<core::slice::IterMut<'a, ExtentPtr>>),
}

pub struct ExtentEntriesMut<'a, 'f, S: EntryState>(WalkMut<'a, 'f, S>);

impl<'a, S: EntryState> Iterator for ExtentEntriesMut<'a, '_, S> {
    type Item = (EntryPos, ExtentEntryMut<'a>);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            WalkMut::List(w)   => {
                let at = EntryPos(w.offset() / size_of::<u64>());
                w.next().map(|e| (at, e.typed_mut()))
            }
            WalkMut::Stripe(w) => w.next().map(|(i, p)| (EntryPos(i), ExtentEntryMut::ptr(p))),
        }
    }
}

// ── keys with pointers ───────────────────────────────────────────────────

/// A value with pointers: its key as Ptrs', whose entries it has - a member
/// type's or family's, widened.
pub trait PtrsVal: BkeyVal<State: EntryState> {
    fn ptrs(k: BkeySC<'_, Self>) -> BkeySC<'_, Ptrs<Self::State>>;

    fn ptrs_mut(k: BkeyS<'_, Self>) -> BkeyS<'_, Ptrs<Self::State>>;
}

impl<V> PtrsVal for V
    where V: ?Sized + BkeyVal<State: EntryState> + Refines<AnyVal<V::State>, Ptrs<V::State>> + 'static
{
    fn ptrs(k: BkeySC<'_, Self>) -> BkeySC<'_, Ptrs<Self::State>> {
        k.widen()
    }

    fn ptrs_mut(k: BkeyS<'_, Self>) -> BkeyS<'_, Ptrs<Self::State>> {
        k.widen()
    }
}

/// A value with pointers, Validated.
pub trait PtrsBkey: PtrsVal + BkeyVal<State = Validated> {}

impl<V: ?Sized + PtrsVal + BkeyVal<State = Validated>> PtrsBkey for V {}

/// A key type's value with pointers, in any state: what makes it one of the
/// Ptrs family's - any of them, a key armed to it: BkeySC<'_, Ptrs>,
/// BkeyS<'_, Ptrs>, &BkeyI<Ptrs>, its value read through typed(). A stripe's
/// entries are its blocks' pointers - of an Unvalidated stripe, those its
/// value has room for, as to_text and swab run before validate has checked
/// nr_blocks against it - and every other type's, PtrsMut's, the List its
/// value ends in.
#[sum_refinement(AnyVal => Ptrs)]
pub trait HasPtrs<'a, S: EntryState> {
    fn entries(self) -> KeyEntries<'a, S>;
}

#[sum_refinement(AnyVal)]
pub trait HasPtrsEdit<'a, S: EntryState> {
    fn into_entries_mut(self) -> KeyEntriesMut<'a, S>;
}

/// One whose pointers' extent entries run to the value's end, so entries
/// can be inserted and dropped: the PtrsMut family's - every HasPtrs type
/// but a stripe.
#[sum_refinement(AnyVal => PtrsMut)]
pub trait HasPtrsMut<'a, S: EntryState>: HasPtrs<'a, S> {
    fn list(self) -> &'a EntryList<S>;
}

#[sum_refinement(AnyVal)]
pub trait HasPtrsMutEdit<'a, S: EntryState> {
    fn into_list_mut(self) -> &'a mut EntryList<S>;
}

/// A btree node pointer's: the BtreePtrs family's - a key above the leaves,
/// or a btree root's.
#[sum_refinement(AnyVal => BtreePtrs)]
pub trait BtreePtrVal<'a, S: EntryState>: HasPtrsMut<'a, S> {}

impl<'a, S: EntryState> HasPtrs<'a, S> for &'a Stripe<S> {
    fn entries(self) -> KeyEntries<'a, S> {
        KeyEntries::Stripe(self.try_block_ptrs().unwrap_or_else(|e| S::err(e).have))
    }
}

impl<'a, S: EntryState> HasPtrsEdit<'a, S> for &'a mut Stripe<S> {
    fn into_entries_mut(self) -> KeyEntriesMut<'a, S> {
        KeyEntriesMut::Stripe(self.try_block_ptrs_mut().unwrap_or_else(|e| S::err(e).have))
    }
}

macro_rules! entry_lists {
    ($($ty:ident),*) => { $(
        impl<'a, S: EntryState> HasPtrs<'a, S> for &'a $ty<S> {
            fn entries(self) -> KeyEntries<'a, S> {
                KeyEntries::List(&self.start)
            }
        }

        impl<'a, S: EntryState> HasPtrsEdit<'a, S> for &'a mut $ty<S> {
            fn into_entries_mut(self) -> KeyEntriesMut<'a, S> {
                KeyEntriesMut::List(&mut self.start)
            }
        }

        impl<'a, S: EntryState> HasPtrsMut<'a, S> for &'a $ty<S> {
            fn list(self) -> &'a EntryList<S> {
                &self.start
            }
        }

        impl<'a, S: EntryState> HasPtrsMutEdit<'a, S> for &'a mut $ty<S> {
            fn into_list_mut(self) -> &'a mut EntryList<S> {
                &mut self.start
            }
        }
    )* };
}
entry_lists!(BtreePtr, Extent, ReflinkV, BtreePtrV2);

/// The extent entries of a key with pointers, in whichever form it's held and
/// whatever its state: any BkeyV whose value is a PtrsVal - armed to Ptrs, or
/// to one of them.
pub trait BkeyVPtrs: BkeyV<Holds: PtrsVal> {
    fn entries(&self) -> KeyEntries<'_, <Self::Holds as BkeyVal>::State> {
        Self::Holds::ptrs(self.as_sc()).entries()
    }

    fn entry_bytes(&self) -> &[u8] {
        self.entries().bytes()
    }

    /// Its extent entries, up to where the walk stops if it can't step to the
    /// end - which validate reports.
    fn extent_entries<'f>(&self, sizes: impl Into<EntrySizes<'f>>) -> impl Iterator<Item = ExtentEntry<'_>> {
        self.extent_entries_at(sizes).map(|(_, e)| e)
    }

    /// extent_entries(), each with where it is.
    fn extent_entries_at<'f>(&self, sizes: impl Into<EntrySizes<'f>>)
        -> ExtentEntries<'_, 'f, <Self::Holds as BkeyVal>::State>
    {
        self.entries().walk(sizes.into())
    }

    fn ptrs(&self, fs: &Fs) -> impl Iterator<Item = &ExtentPtr> {
        self.extent_entries(fs).filter_map(|e| match e {
            ExtentEntry::ptr(p) => Some(p),
            _ => None,
        })
    }

    fn crcs<'f>(&self, sizes: impl Into<EntrySizes<'f>>) -> impl Iterator<Item = ExtentCrcUnpacked> {
        let k = self.k();
        self.extent_entries(sizes).filter_map(move |e| crc_unpack(k, e))
    }

    fn ptrs_decoded(&self, fs: &Fs) -> impl Iterator<Item = DecodedPtr<'_>> {
        self.entries().ptrs_decoded(self.k(), EntrySizes::of(fs))
    }

    /// Whether it has data that didn't compress - a crc of compression type
    /// incompressible.
    fn is_incompressible(&self, fs: &Fs) -> bool {
        self.crcs(fs).any(|crc| crc.compression_type == CompressionType::incompressible)
    }

    /// Its extent flags - its flags entry's, which comes first, if it has one:
    fn extent_flags(&self, fs: &Fs) -> ExtentFlags {
        match self.extent_entries(fs).next() {
            Some(ExtentEntry::flags(f)) => f.flags(),
            _ => ExtentFlags::empty(),
        }
    }

    fn poisoned(&self, fs: &Fs) -> bool {
        self.extent_flags(fs).contains(ExtentFlags::poisoned)
    }

    /// Its pointer to device @dev, if it has one.
    fn has_device(&self, fs: &Fs, dev: u32) -> Option<&ExtentPtr> {
        self.ptrs(fs).find(|p| u32::from(p.dev()) == dev)
    }

    /// Its pointer to device @dev, decoded.
    fn has_device_decode(&self, fs: &Fs, dev: u32) -> Option<DecodedPtr<'_>> {
        self.ptrs_decoded(fs).find(|d| u32::from(d.ptr.dev()) == dev)
    }

    /// Whether the allocator writes to every device it points to:
    fn devs_rw(&self, fs: &Fs) -> bool {
        let rcu = read_lock();
        self.ptrs(fs).all(|p| fs.dev_rcu(p.dev().into(), &rcu).is_some_and(|ca| ca.is_rw()))
    }

    /// The devices it points to, MEMBER_INVALID placeholders skipped:
    fn devs(&self, fs: &Fs) -> DevsList {
        self.ptrs(fs).map(|p| p.dev()).filter(|&d| u32::from(d) != MEMBER_INVALID).collect()
    }

    /// Whether it has its data in target @target - a pointer there that isn't
    /// cached, or is and isn't stale.
    fn has_target(&self, fs: &Fs, target: Target) -> bool {
        let rcu = read_lock();
        self.ptrs(fs).any(|p| {
            fs.dev_in_target(p.dev().into(), target, &rcu) &&
                fs.dev_rcu(p.dev().into(), &rcu)
                    .is_some_and(|ca| !p.cached() || !ca.dev_ptr_stale(p, &rcu))
        })
    }

    /// Whether every pointer is in target @target.
    fn in_target(&self, fs: &Fs, target: Target) -> bool {
        let rcu = read_lock();
        self.ptrs(fs).all(|p| fs.dev_in_target(p.dev().into(), target, &rcu))
    }

    /// Whether it has pointer @m, to data @offset sectors into its extent -
    /// the device, gen and place on disk, given where each extent starts:
    fn matches_ptr(&self, fs: &Fs, m: &ExtentPtr, offset: u64) -> bool {
        let start = self.k().start_offset();
        self.ptrs_decoded(fs).any(|d| {
            d.p.ptr.dev() == m.dev() &&
                d.p.ptr.generation() == m.generation() &&
                ptr_data_start(&d.p, start) == m.offset().wrapping_sub(offset)
        })
    }

    /// The first of its cached pointers that shouldn't be, and why.
    fn cached_ptr_to_drop(&self, fs: &Fs, opts: &IoOpts) -> Option<(EntryPos, &'static str)> {
        let rcu = read_lock();
        let mut have_cached = false;

        for d in self.ptrs_decoded(fs) {
            if let Some(why) = cached_ptr_drop_reason(fs, opts, &d, have_cached, &rcu) {
                return Some((d.pos, why));
            }
            have_cached |= d.ptr.cached();
        }
        None
    }

    /// Whether it has a cached pointer that's stale.
    fn has_stale_ptrs(&self, fs: &Fs) -> bool {
        let rcu = read_lock();
        self.ptrs(fs).any(|p| {
            p.cached() &&
                fs.dev_rcu(p.dev().into(), &rcu)
                    .is_some_and(|ca| ca.ptr_stale(p, &rcu).is_some_and(|stale| stale > 0))
        })
    }
}

impl<K: BkeyV<Holds: PtrsVal>> BkeyVPtrs for K {}

/// A key with pointers, edited, in whichever form it's held and whatever its
/// state: its entries as their arms. A Validated key's pointers are dropped
/// in its room, TransBkey's.
pub trait BkeyVPtrsEdit: BkeyVPtrs + BkeyVMut {
    /// If @src has data that didn't compress, so does this, copied from it:
    /// its uncompressed crcs made incompressible, in place. @src of any type;
    /// one without pointers has no such data.
    ///
    /// XXX (C's): if some data actually is compressed, we want
    /// ExtentReconcile.wont_recompress_smaller
    fn propagate_incompressible(&mut self, fs: &Fs, src: BkeySC<'_>) {
        if !src.arm::<Ptrs>().is_some_and(|s| s.is_incompressible(fs)) {
            return;
        }

        let (none, incompressible) = (CompressionType::none, CompressionType::incompressible);
        for e in self.extent_entries_mut(fs) {
            match e {
                ExtentEntryMut::crc32(e) if e.compression_type() == none => e.set_compression_type(incompressible),
                ExtentEntryMut::crc64(e) if e.compression_type() == none => e.set_compression_type(incompressible),
                ExtentEntryMut::crc128(e) if e.compression_type() == none => e.set_compression_type(incompressible),
                _ => {}
            }
        }
    }

    fn extent_entries_mut<'f>(&mut self, sizes: impl Into<EntrySizes<'f>>) -> impl Iterator<Item = ExtentEntryMut<'_>> {
        self.extent_entries_mut_at(sizes).map(|(_, e)| e)
    }

    fn extent_entries_mut_at<'f>(&mut self, sizes: impl Into<EntrySizes<'f>>)
        -> ExtentEntriesMut<'_, 'f, <Self::Holds as BkeyVal>::State>
    {
        Self::Holds::ptrs_mut(self.as_s()).into_entries_mut().walk(sizes.into())
    }

    fn ptrs_mut<'f>(&mut self, sizes: impl Into<EntrySizes<'f>>) -> impl Iterator<Item = &mut ExtentPtr> {
        self.extent_entries_mut(sizes).filter_map(|e| match e {
            ExtentEntryMut::ptr(p) => Some(p),
            _ => None,
        })
    }

    fn ptr_mut_at(&mut self, fs: &Fs, at: EntryPos) -> Option<&mut ExtentPtr> {
        self.extent_entries_mut_at(fs).find_map(|(pos, e)| match e {
            ExtentEntryMut::ptr(p) if pos == at => Some(p),
            _ => None,
        })
    }
}

impl<K: BkeyVMut<Holds: PtrsVal>> BkeyVPtrsEdit for K {}

/// Its pointers dropped, which shrinks it: in its room.
impl<V: ?Sized + PtrsBkey, C: KeyCursor> TransBkey<'_, '_, V, C> {
    /// Drop the pointer at @at, and what was only its - but a stripe's
    /// pointers are its blocks, which can't be dropped: one is made to point
    /// nowhere, its dev MEMBER_INVALID - for fsck's repairs.
    pub fn drop_ptr_noerror(&mut self, fs: &Fs, at: EntryPos) {
        if let Some(mut k) = self.reborrow().arm::<PtrsMut>() {
            k.drop_ptr_entries(fs, at);
        } else {
            self.ptr_mut_at(fs, at).expect("a pointer at the position to drop")
                .set_dev(MEMBER_INVALID as u8);
        }
    }

    /// drop_ptr_noerror() - unless a pointer to its device has a stripe,
    /// whose redundancy it keeps: then it's made to point nowhere, its dev
    /// MEMBER_INVALID.
    pub fn drop_ptr(&mut self, fs: &Fs, at: EntryPos) {
        let dev = self.ptrs_decoded(fs).find(|p| p.pos == at)
            .expect("a pointer at the position to drop").p.ptr.dev();
        if self.ptrs_decoded(fs).any(|p| p.p.ptr.dev() == dev && p.p.ec.is_some()) {
            self.ptr_mut_at(fs, at).expect("a pointer at the position to drop")
                .set_dev(MEMBER_INVALID as u8);
        } else {
            self.drop_ptr_noerror(fs, at);
        }
    }

    /// drop_ptr_noerror() each pointer @cond picks, the walk restarted after
    /// each.
    pub fn drop_ptrs_noerror(&mut self, fs: &Fs, mut cond: impl FnMut(&DecodedPtr<'_>) -> bool) {
        while let Some(at) = { let at = self.ptrs_decoded(fs).find(|p| cond(p)).map(|p| p.pos); at } {
            self.drop_ptr_noerror(fs, at);
        }
    }

    /// drop_ptrs_noerror(), with drop_ptr().
    pub fn drop_ptrs(&mut self, fs: &Fs, mut cond: impl FnMut(&DecodedPtr<'_>) -> bool) {
        while let Some(at) = { let at = self.ptrs_decoded(fs).find(|p| cond(p)).map(|p| p.pos); at } {
            self.drop_ptr(fs, at);
        }
    }

    /// Its pointers to @dev.
    pub fn drop_device_noerror(&mut self, fs: &Fs, dev: u32) {
        self.drop_ptrs_noerror(fs, |p| u32::from(p.p.ptr.dev()) == dev);
    }

    /// Its pointers to @dev, with drop_ptr().
    pub fn drop_device(&mut self, fs: &Fs, dev: u32) {
        self.drop_ptrs(fs, |p| u32::from(p.p.ptr.dev()) == dev);
    }


    /// Drop its cached pointer at @at, with a cached_ptr_drop event saying
    /// @why: drop_cached_pointer_trace(). Not in a read-side section, as C's
    /// is: the trace's printbuf allocates.
    pub fn drop_cached_ptr(&mut self, fs: &Fs, at: EntryPos, why: &str) {
        let k = self.as_sc();
        let ptr = *self.ptrs_decoded(fs).find(|d| d.pos == at)
            .expect("a cached pointer at the position to drop").ptr;

        fs.event_add_trace(events::cached_ptr_drop, k.k.size.into(), |out| {
            write!(out, "{why}\ndropping pointer\n  ");
            extent_ptr_to_text(out, Some(fs), &ptr, &read_lock());
            crate::prt!(out, "\nfrom:\n{}", k.to_text(fs));
        });

        self.drop_ptr_noerror(fs, at);
    }

    /// Drops the cached pointers it shouldn't have.
    pub fn drop_extra_cached_ptrs(&mut self, fs: &Fs, opts: &IoOpts) {
        while let Some((at, why)) = self.cached_ptr_to_drop(fs, opts) {
            self.drop_cached_ptr(fs, at, why);
        }
    }

    /// Its stale cached pointers dropped - and its cached pointers to devices
    /// that aren't there, which has_stale_ptrs() doesn't count:
    pub fn drop_stale_ptrs(&mut self, fs: &Fs) {
        let rcu = read_lock();
        self.drop_ptrs_noerror(fs, |d| {
            d.ptr.cached() &&
                fs.dev_rcu(d.ptr.dev().into(), &rcu)
                    .is_none_or(|ca| ca.ptr_stale(d.ptr, &rcu).is_some_and(|stale| stale > 0))
        });
    }
}

/// Why @d shouldn't be cached, if it's a cached pointer - @have_cached if one
/// before it is: maybe_drop_cached_ptr()'s tests. A bucket its device doesn't
/// have is stale, as C's -1 is.
fn cached_ptr_drop_reason(fs: &Fs, opts: &IoOpts, d: &DecodedPtr<'_>, have_cached: bool,
                          rcu: &ReadGuard) -> Option<&'static str> {
    let ptr = d.ptr;
    if !ptr.cached() {
        return None;
    }
    if have_cached {
        return Some("extent already has another cached pointer");
    }
    if d.p.ec.is_some() {
        return Some("cached ptr incompatible with erasure coding");
    }

    let dev = u32::from(ptr.dev());
    let ca = fs.dev_rcu(dev, rcu);
    if ca.is_some_and(|ca| ca.dev_ptr_stale(ptr, rcu)) {
        return Some("pointer is stale");
    }
    if ca.is_none_or(|ca| ca.mi.state() == MemberState::evacuating) {
        return Some("device bad or evacuating");
    }

    // cached copies are kept only on the devices set aside for them,
    // promote_target or foreground_target: with neither set, there are none
    let target = match Target::from(opts.promote_target) {
        Target::Null => Target::from(opts.foreground_target),
        t => t,
    };
    if target == Target::Null {
        return Some("no cache target");
    }
    if !fs.dev_in_target(dev, target, rcu) {
        return Some("incorrect target");
    }
    None
}

/// A pointer, decoded: ptrs_decoded()'s. @p is C's ExtentPtrDecoded, a
/// copy - its read path's fields zero; @ptr is the pointer in the key, and
/// @pos where it is, to edit it by.
#[derive(Clone, Copy)]
pub struct DecodedPtr<'a> {
    pub p: ExtentPtrDecoded,
    pub ptr: &'a ExtentPtr,
    pub pos: EntryPos,
}

/// What @d, a pointer of @k, points to - a stripe's parity blocks are parity,
/// its others user data.
pub fn ptr_data_type(fs: &Fs, k: BkeySC<'_>, d: &DecodedPtr<'_>) -> DataType {
    match k.k.key_type() {
        BkeyType::btree_ptr | BkeyType::btree_ptr_v2 => DataType::btree,
        BkeyType::extent | BkeyType::reflink_v =>
            if d.p.ec.is_some() { DataType::stripe }
            else if d.p.ptr.cached() { DataType::cached }
            else { DataType::user },
        BkeyType::stripe => {
            let s = k.arm::<Stripe>().expect("a stripe");
            let block = s.ptrs(fs).position(|p| core::ptr::eq(p, d.ptr))
                .expect("a pointer of the stripe's");
            let s = s.v();
            assert!(block < s.nr_blocks.into(), "stripe pointer past its blocks");
            if block + usize::from(s.nr_redundant) >= s.nr_blocks.into() { DataType::parity } else { DataType::user }
        }
        _ => panic!("the data type of a pointer in a key without pointers"),
    }
}

/// @sectors of @p's extent, as the sectors it takes on disk: compressed, if it is.
pub fn ptr_disk_sectors(sectors: u64, p: &ExtentPtrDecoded) -> u64 {
    if p.crc.is_compressed() {
        (sectors * u64::from(p.crc.compressed_size)).div_ceil(p.crc.uncompressed_size.into())
    } else {
        sectors
    }
}

/// Where an entry is in its key, in u64s from where its entries start: what a
/// key's entries are edited by. Only the walk makes one, and it holds for as
/// long as nothing before it is inserted or dropped.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct EntryPos(usize);

/// The crc of @k's pointers before any crc entry - none, the data as it is,
/// all of it live: crc_unpack() with no entry.
pub(crate) fn crc_none(k: &Bkey) -> ExtentCrcUnpacked {
    ExtentCrcUnpacked {
        compressed_size:   k.size,
        uncompressed_size: k.size,
        live_size:         k.size,
        ..Default::default()
    }
}

/// @entry, if it's a crc entry of @k, unpacked: the sizes unbiased, the
/// checksum's bytes where Csum has them.
pub(crate) fn crc_unpack(k: &Bkey, entry: ExtentEntry<'_>) -> Option<ExtentCrcUnpacked> {
    // The packed checksum bytes, at the start of a Csum word - C stores
    // them there through a cast, with no byte swap:
    fn csum_word(bytes: &[u8]) -> Le64 {
        let mut w = [0u8; 8];
        w[..bytes.len()].copy_from_slice(bytes);
        Le64::new(u64::from_le_bytes(w))
    }

    let unpacked = |csum_type: CsumType, compression_type: CompressionType, compressed_raw: u16,
                    uncompressed_raw: u16, offset: u16, nonce: u16, csum| {
        ExtentCrcUnpacked {
            compressed_size:   u32::from(compressed_raw) + 1,
            uncompressed_size: u32::from(uncompressed_raw) + 1,
            live_size:         k.size,
            csum_type:         csum_type.into(),
            compression_type:  compression_type.into(),
            offset,
            nonce,
            csum,
        }
    };

    Some(match entry {
        ExtentEntry::crc32(e) =>
            unpacked(e.csum_type(), e.compression_type(),
                     e.compressed_size_raw().into(), e.uncompressed_size_raw().into(),
                     e.offset().into(), 0,
                     Csum { lo: csum_word(&e.csum().to_ne_bytes()), hi: Le64::new(0) }),
        ExtentEntry::crc64(e) =>
            unpacked(e.csum_type(), e.compression_type(),
                     e.compressed_size_raw(), e.uncompressed_size_raw(),
                     e.offset(), e.nonce(),
                     Csum { lo: csum_word(&{ e.csum_lo }.to_ne_bytes()),
                                hi: csum_word(&e.csum_hi().to_ne_bytes()) }),
        ExtentEntry::crc128(e) =>
            unpacked(e.csum_type(), e.compression_type(),
                     e.compressed_size_raw(), e.uncompressed_size_raw(),
                     e.offset(), e.nonce(), e.csum),
        _ => return None,
    })
}

// Packing, pack(): each entry type's pack() is None unless
// @crc fits it exactly, where C truncates.

/// @crc's checksum type's size in bytes, if it's one this version knows.
fn crc_csum_bytes(crc: &ExtentCrcUnpacked) -> Option<u32> {
    crc.csum_type.get().bytes()
}

/// The checksum's bytes, lo's then hi's - where a packed entry's come from.
fn csum_bytes(csum: &Csum) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&csum.lo.get().to_le_bytes());
    b[8..].copy_from_slice(&csum.hi.get().to_le_bytes());
    b
}

impl ExtentPtr {
    /// Its field @field, by C's name, set to @v: for kvdb, to make the keys
    /// fsck repairs.
    pub fn set_field<'p>(&mut self, field: &'p str, v: u64) -> Result<(), SetError<'p>> {
        let (bits, set): (u8, fn(&mut Self, u64)) = match field {
            "cached"    => (1,  |p, v| p.set_cached(v != 0)),
            "unwritten" => (1,  |p, v| p.set_unwritten(v != 0)),
            "offset"    => (44, |p, v| p.set_offset(v)),
            "dev"       => (8,  |p, v| p.set_dev(v as u8)),
            "gen"       => (8,  |p, v| p.set_generation(v as u8)),
            _ => return Err(ResolveError::NoSuchField { st: "ExtentPtr", field }.into()),
        };
        if v >> bits != 0 {
            return Err(SetError::Access { field, err: AccessError::BitsOverflow { bits, val: v } });
        }
        set(self, v);
        Ok(())
    }
}

/// A crc entry: the checksum bytes, sizes and nonce it holds, and its packer.
/// pack_fitting() masks each field to its width, C's bitfield assignment,
/// which fits() says loses nothing.
trait PackedCrc: Sized {
    const CSUM: u32;
    const SIZE_MAX: u32;
    const NONCE_MAX: u32;

    fn pack_fitting(crc: &ExtentCrcUnpacked) -> Self;

    #[inline(always)]
    fn fits(crc: &ExtentCrcUnpacked) -> bool {
        crc_csum_bytes(crc).is_some_and(|b| b <= Self::CSUM) &&
            (1..=Self::SIZE_MAX).contains(&crc.compressed_size) &&
            (1..=Self::SIZE_MAX).contains(&crc.uncompressed_size) &&
            u32::from(crc.offset) < Self::SIZE_MAX &&
            u32::from(crc.nonce) <= Self::NONCE_MAX &&
            crc.compression_type.get().into_bits() < 16
    }

    fn pack(crc: &ExtentCrcUnpacked) -> Option<Self> {
        Self::fits(crc).then(|| Self::pack_fitting(crc))
    }

    #[inline(always)]
    fn fields(crc: &ExtentCrcUnpacked) -> [u16; 4] {
        let m = Self::SIZE_MAX - 1;
        [(crc.compressed_size.wrapping_sub(1) & m) as u16, (crc.uncompressed_size.wrapping_sub(1) & m) as u16,
         (u32::from(crc.offset) & m) as u16, (u32::from(crc.nonce) & Self::NONCE_MAX) as u16]
    }
}

impl PackedCrc for ExtentCrc32 {
    const CSUM: u32 = 4;
    const SIZE_MAX: u32 = CRC32_SIZE_MAX;
    const NONCE_MAX: u32 = CRC32_NONCE_MAX;

    #[inline]
    fn pack_fitting(crc: &ExtentCrcUnpacked) -> Self {
        let [compressed, uncompressed, offset, _] = Self::fields(crc);
        Self::new()
            .with_compressed_size_raw(compressed as u8)
            .with_uncompressed_size_raw(uncompressed as u8)
            .with_offset(offset as u8)
            .with_csum_type(crc.csum_type.get())
            .with_compression_type(crc.compression_type.get())
            .with_csum(u32::from_ne_bytes(csum_bytes(&crc.csum)[..4].try_into().unwrap()))
    }
}

impl PackedCrc for ExtentCrc64 {
    const CSUM: u32 = 10;
    const SIZE_MAX: u32 = CRC64_SIZE_MAX;
    const NONCE_MAX: u32 = CRC64_NONCE_MAX;

    #[inline]
    fn pack_fitting(crc: &ExtentCrcUnpacked) -> Self {
        let [compressed, uncompressed, offset, nonce] = Self::fields(crc);
        let csum = csum_bytes(&crc.csum);
        ExtentCrc64 {
            bits: ExtentCrc64Bits::new()
                .with_compressed_size_raw(compressed)
                .with_uncompressed_size_raw(uncompressed)
                .with_offset(offset)
                .with_nonce(nonce)
                .with_csum_type(crc.csum_type.get())
                .with_compression_type(crc.compression_type.get())
                .with_csum_hi(u16::from_ne_bytes([csum[8], csum[9]])),
            csum_lo: u64::from_ne_bytes(csum[..8].try_into().unwrap()),
        }
    }
}

impl PackedCrc for ExtentCrc128 {
    const CSUM: u32 = 16;
    const SIZE_MAX: u32 = CRC128_SIZE_MAX;
    const NONCE_MAX: u32 = CRC128_NONCE_MAX;

    #[inline]
    fn pack_fitting(crc: &ExtentCrcUnpacked) -> Self {
        let [compressed, uncompressed, offset, nonce] = Self::fields(crc);
        ExtentCrc128 {
            bits: ExtentCrc128Bits::new()
                .with_compressed_size_raw(compressed)
                .with_uncompressed_size_raw(uncompressed)
                .with_offset(offset)
                .with_nonce(nonce)
                .with_csum_type(crc.csum_type.get())
                .with_compression_type(crc.compression_type.get()),
            csum: crc.csum,
        }
    }
}

impl ExtentEntryMut<'_> {
    /// Packs @crc into this crc entry, as its own type. None if it isn't a crc
    /// entry, or @crc doesn't fit it.
    pub fn set_crc(&mut self, crc: &ExtentCrcUnpacked) -> Option<()> {
        match self {
            Self::crc32(e)  => **e = ExtentCrc32::pack(crc)?,
            Self::crc64(e)  => **e = ExtentCrc64::pack(crc)?,
            Self::crc128(e) => **e = ExtentCrc128::pack(crc)?,
            _ => return None,
        }
        Some(())
    }
}

impl ExtentCrcUnpacked {
    pub fn is_compressed(&self) -> bool {
        self.compression_type.get().is_compressed()
    }

    /// Checksummed or compressed: read back whole, so bounded by
    /// encoded_extent_max.
    pub fn is_encoded(&self) -> bool {
        self.csum_type != CsumType::none || self.is_compressed()
    }
}

/// The nonce of @crc's data, in an extent of version @version: extent_nonce().
pub fn extent_nonce(version: Bversion, crc: &ExtentCrcUnpacked) -> Nonce {
    let compression_type = if crc.is_compressed() { crc.compression_type.get().0 } else { 0 };
    let size = if compression_type != 0 { crc.uncompressed_size } else { 0 };
    let (lo, hi) = (version.lo, version.hi);
    let nonce = Nonce {
        d: [
            Le32::new(size << 22),
            Le32::new(lo as u32),
            Le32::new((lo >> 32) as u32),
            // C xors the domain into the word once it's little-endian
            Le32::new((hi | compression_type << 24) ^ u32::from_le(NONCE_EXTENT)),
        ],
    };
    nonce + (u32::from(crc.nonce) << 9)
}

/// Drop @k's stale cached pointers, if it has any, as an update through @iter:
pub fn drop_stale_ptrs<'a, 't>(
    t:    &'a TransAttempt<'t>,
    iter: &BtreeIter<'t>,
    k:    BkeySC<'_>,
) -> Result<(), BchError> {
    let fs = t.fs();
    let Some(k) = k.arm::<Ptrs>().filter(|p| p.has_stale_ptrs(fs)) else {
        return Ok(());
    };

    t.bkey_make_mut(iter, k, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE,
                    |u| Ok(u.drop_stale_ptrs(fs)))
}

// ── queries ──────────────────────────────────────────────────────────────

/// Where on @p's device the data of its extent, starting at @start, would
/// start: C's (s64) ptr.offset + crc.offset - bkey_start_offset(), which
/// wraps - two are compared, so wrapping or not doesn't matter.
fn ptr_data_start(p: &ExtentPtrDecoded, start: u64) -> u64 {
    p.ptr.offset().wrapping_add(p.crc.offset.into()).wrapping_sub(start)
}

/// The same pointer: all of it but its entry type.
pub fn ptr_eq(a: &ExtentPtr, b: &ExtentPtr) -> bool {
    a.cached() == b.cached() && a.unwritten() == b.unwritten() && a.offset() == b.offset() &&
        a.dev() == b.dev() && a.generation() == b.generation()
}

/// Whether @p1 of @k1 and @p2 of @k2 point to the same data: the same
/// device - or the same block of the same stripe - and gen, the same place
/// given where each extent starts (one may have been trimmed), and
/// overlapping on disk.
pub fn ptrs_match(k1: &Bkey, p1: &ExtentPtrDecoded, k2: &Bkey, p2: &ExtentPtrDecoded) -> bool {
    let overlaps = |a: &ExtentPtrDecoded, b: &ExtentPtrDecoded| {
        a.ptr.offset() >= b.ptr.offset() && a.ptr.offset() < b.ptr.offset() + u64::from(b.crc.compressed_size)
    };

    (p1.ptr.dev() == p2.ptr.dev() ||
     p1.ec.zip(p2.ec).is_some_and(|(a, b)| a.idx() == b.idx() && a.block() == b.block())) &&
        p1.ptr.generation() == p2.ptr.generation() &&
        ptr_data_start(p1, k1.start_offset()) == ptr_data_start(p2, k2.start_offset()) &&
        /*
         * The same place, given where they start, can be a coincidence when
         * one is partially overwritten by an extent written right after it
         * and compression is in use - adjacent on disk, not the same data:
         * they must overlap too.
         */
        (overlaps(p1, p2) || overlaps(p2, p1))
}

/// Whether @k1 and @k2 refer to the same data: of the same type, and for a
/// type with its data's pointers, both unwritten or neither, with a pointer
/// pair that ptrs_match(). Any other type - KEY_TYPE_deleted, say - always
/// does.
pub fn extents_match(fs: &Fs, k1: BkeySC<'_>, k2: BkeySC<'_>) -> bool {
    if k1.k.key_type() != k2.k.key_type() {
        return false;
    }
    // of one type: both direct data, or neither
    let (Some(p1), Some(p2)) = (k1.arm::<PtrsMut>(), k2.arm::<PtrsMut>()) else {
        return true;
    };
    if k1.extent_is_unwritten(fs) != k2.extent_is_unwritten(fs) {
        return false;
    }

    let matched = p1.ptrs_decoded(fs).any(|a| p2.ptrs_decoded(fs).any(|b| ptrs_match(k1.k, &a.p, k2.k, &b.p)));
    matched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::bkey::{AnyKey, BKEY_U64S};
    use crate::util::vstructs::ArmRef;

    /// An entry's first word: the type field for @ty - its low @ty + 1 bits,
    /// the top one set - under @bits.
    fn word(ty: u32, bits: u64) -> u64 {
        (bits << (ty + 1)) | (1 << ty)
    }

    fn bytes(words: &mut [u64]) -> &mut [u8] {
        crate::util::vstructs::plain_bytes_mut(words)
    }

    fn ours() -> std::vec::Vec<u8> {
        crate::data::extents_sb::ours().collect()
    }

    /// @table as a filesystem's table of entry lengths.
    fn table(table: &[u8]) -> [VolatilePeek<u8>; 31] {
        core::array::from_fn(|i| VolatilePeek::new(table.get(i).copied().unwrap_or(0)))
    }

    /// The entry lengths of @u64s, its first @nr known.
    fn sizes(u64s: &[VolatilePeek<u8>; 31], nr: usize) -> EntrySizes<'_> {
        EntrySizes { u64s, nr: nr as u8 }
    }

    /// walk()'s types for an Unknown, Invalid or PastEnd entry.
    const UNKNOWN: u32 = u32::MAX;
    const INVALID: u32 = u32::MAX - 1;
    const PAST_END: u32 = u32::MAX - 2;

    fn extent_key(words: &[u64]) -> std::vec::Vec<u64> {
        let mut k = Bkey::new();
        k.type_ = BkeyType::extent.0 as u8;
        k.set_val_bytes(words.len() * size_of::<u64>());
        [words_of(&k), words.to_vec()].concat()
    }

    /// The type of each entry of an extent whose value is @words, and where it
    /// is, in u64s - and where the walk stopped, if it did: walked by @table,
    /// as a filesystem's.
    fn walk(table: &[u8], words: std::vec::Vec<u64>) -> std::vec::Vec<(u32, usize)> {
        let key = extent_key(&words);
        let k = vstructs::from_bytes::<AnyKey<Unvalidated>>(plain_bytes(&key[..])).unwrap();
        let es = BkeySC::from(k).arm::<Ptrs>().unwrap().entries();
        let u64s = self::table(table);
        let mut w = es.walk(sizes(&u64s, table.len()));

        let mut ret: std::vec::Vec<_> = w.by_ref()
            .map(|(at, e)| (match e {
                ExtentEntry::ptr(_)          => 0,
                ExtentEntry::crc32(_)        => 1,
                ExtentEntry::crc64(_)        => 2,
                ExtentEntry::crc128(_)       => 3,
                ExtentEntry::stripe_ptr(_)   => 4,
                ExtentEntry::Unknown { .. }  => UNKNOWN,
                _ => panic!("an entry type the test doesn't use"),
            }, at.0))
            .collect();
        if let Some((at, err)) = w.error() {
            ret.push((if matches!(err, VStructError::Overrun { .. }) { PAST_END } else { INVALID }, at / 8));
        }
        ret
    }

    #[test]
    fn extent_entries_each_as_long_as_its_arm() {
        // crc32, ptr, ptr, crc64, ptr, stripe_ptr, crc128, and a ptr at the
        // very end - shorter than a AnyExtentEntry
        assert_eq!(walk(&ours(), vec![word(1, 5), word(0, 6), word(0, 7), word(2, 8), 0, word(0, 9),
                                      word(4, 10), word(3, 11), 0, 0, word(0, 12)]),
                   [(1, 0), (0, 1), (0, 2), (2, 3), (0, 5), (4, 6), (3, 7), (0, 10)]);

        // where it can't step, the rest of the value: a type the filesystem
        // doesn't know, a type word of zero - and a crc128 two u64s long
        assert_eq!(walk(&ours(), vec![word(0, 1), word(20, 0), word(0, 1)]), [(0, 0), (INVALID, 1)]);
        assert_eq!(walk(&ours(), vec![word(0, 1), 0, word(0, 1)]), [(0, 0), (INVALID, 1)]);
        assert_eq!(walk(&ours(), vec![word(0, 1), word(3, 0), 0]), [(0, 0), (PAST_END, 1)]);

        // stepping over one only the filesystem knows, by its table's size
        let mut newer = ours();
        newer.resize(20, 0);
        newer.push(1);
        assert_eq!(walk(&newer, vec![word(0, 1), word(20, 0), word(0, 1)]),
                   [(0, 0), (UNKNOWN, 1), (0, 2)]);
    }

    #[test]
    fn extent_entry_arm_by_type() {
        fn arm(w: &mut [u64]) -> ExtentEntryMut<'_> {
            <AnyExtentEntry<Unvalidated> as ArmRef>::arm_mut(bytes(w)).unwrap().typed_mut()
        }
        assert!(matches!(arm(&mut [word(4, 3)]), ExtentEntryMut::stripe_ptr(_)));
        assert!(matches!(arm(&mut [word(3, 0)]), ExtentEntryMut::Unknown { ty: 3, .. }),
                "a crc128 doesn't fit in a word");
    }

    fn crc(csum_type: CsumType, size: u32, offset: u16, nonce: u16) -> ExtentCrcUnpacked {
        // a checksum as wide as its type, every byte nonzero
        let n = csum_type.bytes().unwrap() as usize;
        let mut b = [0u8; 16];
        b.iter_mut().take(n).enumerate().for_each(|(i, x)| *x = 0xa0 + i as u8);
        ExtentCrcUnpacked {
            compressed_size:   size,
            uncompressed_size: size,
            live_size:         size - u32::from(offset),
            csum_type:         csum_type.into(),
            compression_type:  CompressionType::none.into(),
            offset,
            nonce,
            csum: Csum { lo: Le64::new(u64::from_le_bytes(b[..8].try_into().unwrap())),
                             hi: Le64::new(u64::from_le_bytes(b[8..].try_into().unwrap())) },
        }
    }

    /// @v's words, as this machine has them.
    fn words_of<T: crate::util::vstructs::Plain>(v: &T) -> std::vec::Vec<u64> {
        plain_bytes(v).chunks_exact(8).map(|w| u64::from_ne_bytes(w.try_into().unwrap())).collect()
    }

    #[test]
    fn ptr_swab_reads_the_other_endianness() {
        use crate::format::CsumType as t;

        let c32 = ExtentCrc32::pack(&crc(t::crc32c, 8, 0, 0)).unwrap();
        let c64 = ExtentCrc64::pack(&crc(t::chacha20_poly1305_80, 8, 0, 3)).unwrap();
        let c128 = ExtentCrc128::pack(&crc(t::chacha20_poly1305_128, 8, 0, 3)).unwrap();
        let ptr = word(0, 0x123456789);

        let native: std::vec::Vec<u64> = [words_of(&c32), vec![ptr], words_of(&c64), vec![ptr],
                                          words_of(&c128), vec![ptr]].concat();

        // As the other endianness writes it: each word's value the same, so its
        // bytes reversed - but checksums are bytes: crc128's csum and crc64's
        // csum_lo the same bytes, and the checksum bits in crc32's and crc64's
        // first word byte-swapped values.
        let mut b32 = c32;
        b32.set_csum(c32.csum().swap_bytes());
        let mut b64 = c64;
        b64.set_csum_hi(c64.csum_hi().swap_bytes());
        let c64w = words_of(&c64);
        let c128w = words_of(&c128);
        let other: std::vec::Vec<u64> = [
            vec![words_of(&b32)[0].swap_bytes(), ptr.swap_bytes()],
            vec![words_of(&b64)[0].swap_bytes(), c64w[1], ptr.swap_bytes()],
            vec![c128w[0].swap_bytes(), c128w[1], c128w[2], ptr.swap_bytes()],
        ].concat();

        let mut key = extent_key(&other);
        let k = vstructs::from_bytes_mut::<AnyKey<Unvalidated>>(bytes(&mut key)).unwrap();
        let ours = ours();
        let u64s = table(&ours);
        ops::entries_swab(sizes(&u64s, ours.len()), BkeyS::from(k).arm::<Ptrs>().unwrap().into_entries_mut());
        assert_eq!(key[BKEY_U64S..], native[..]);
    }

    /// The nonces C's extent_nonce() gives on little-endian - worked by hand,
    /// as data on disk was encrypted with them. A wrong one shows only as
    /// encrypted extents whose checksums never verify.
    #[test]
    fn extent_nonce_as_c_makes_it() {
        let version = Bversion { lo: 0x1122_3344_5566_7788, hi: 0x9a };
        let words = |n: Nonce| n.d.map(|w| w.get());

        // not compressed: no size or compression type; crc.nonce 3 is three
        // 512 byte sectors, 24 ChaCha20 blocks
        let mut crc = crc(CsumType::chacha20_poly1305_128, 128, 0, 3);
        assert_eq!(words(extent_nonce(version, &crc)),
                   [24, 0x5566_7788, 0x1122_3344, 0x1000_009a]);

        // incompressible counts as not compressed
        crc.compression_type.set(CompressionType::incompressible);
        assert_eq!(words(extent_nonce(version, &crc)),
                   [24, 0x5566_7788, 0x1122_3344, 0x1000_009a]);

        // lz4 (3), 256 sectors uncompressed: the size at bit 22, the type at
        // bit 24 of the last word, under the extent domain at 28
        crc.compression_type.set(CompressionType::lz4);
        crc.uncompressed_size = 256;
        assert_eq!(words(extent_nonce(version, &crc)),
                   [(256 << 22) + 24, 0x5566_7788, 0x1122_3344, 0x1300_009a]);
    }
}
