// SPDX-License-Identifier: GPL-2.0

use crate::data::reconcile::format::{ExtentReconcile, ExtentReconcileBp};
use crate::types::{Le8, Le16, Le32, Le64};
use crate::util::vstructs::{dst_room::{DstInit, Room}, InPlace};
use cstruct_macros::{bitfield, stable_enum, tagged_union, whole, MaybeZeroable, Plain, TypeInfo, sized_val, BitfieldMembers};
use nestify::nest;
use crate::format::{DiskBpos, Csum, REPLICAS_MAX, Val, BKEY_U64s, CompressionType,
    CsumType};

/* DOC_LATEX(extent-checksums)
 *
 * \paragraph{Why checksums are stored with keys}
 *
 * bcachefs stores checksums in the btree alongside extent pointers, not with
 * the data on disk. This is a deliberate design choice: if the checksum is
 * stored with the data, verifying it only tells you that you got \emph{a}
 * checksum that matches \emph{some} data---not that you got the data you
 * actually wanted. If a write never completed, or you're reading stale data
 * from an old location, a checksum stored with that data would still verify.
 *
 * By storing checksums in the btree, we create a chain of trust: the btree
 * says ``this extent should contain data with this checksum,'' and reading
 * the wrong data (or old data, or no data) is detected.
 *
 * \paragraph{Partial extents}
 *
 * This creates a complication: what happens when an extent is partially
 * overwritten? We can't compute a checksum for just the live portion without
 * reading the data, and the original checksum covers the original extent.
 *
 * The solution is to remember the original extent bounds. When reading a
 * trimmed extent, we read the entire original extent, verify its checksum,
 * then return only the live portion. Compression has the same constraint:
 * we can't decompress a slice, only the whole extent.
 *
 * This is handled by the \texttt{bch\_extent\_crc} structures, which store:
 * \begin{itemize}
 * \item \texttt{compressed\_size}, \texttt{uncompressed\_size}: original extent bounds
 * \item \texttt{offset}: offset into original extent where live data starts
 * \item The \texttt{size} field in the key: current live size
 * \end{itemize}
 *
 * Bucket-based allocation simplifies this: since buckets are reused all at
 * once, as long as any part of an extent is live, the rest of it remains on
 * disk. We don't need separate accounting for ``live'' vs ``needed for
 * checksum/decompression.''
 *
 * \paragraph{Per-replica formats}
 *
 * Different replicas of an extent may have different formats. When copygc or
 * tiering moves one replica, it writes only the live portion (otherwise we
 * could never reclaim the dead portions). The moved replica gets a new
 * \texttt{bch\_extent\_crc} reflecting its new bounds, while other replicas
 * keep their original format.
 *
 * To avoid storing one crc structure per pointer, extents use a compact
 * encoding: crc entries and pointers are interleaved, and each crc applies
 * to all following pointers until the next crc entry.
 */

/*
 * In extent bkeys, the value is a list of pointers (ExtentPtr), optionally
 * preceded by checksum/compression information (ExtentCrc32 or
 * ExtentCrc64).
 *
 * One major determining factor in the format of extents is how we handle and
 * represent extents that have been partially overwritten and thus trimmed:
 *
 * If an extent is not checksummed or compressed, when the extent is trimmed we
 * don't have to remember the extent we originally allocated and wrote: we can
 * merely adjust ptr->offset to point to the start of the data that is currently
 * live. The size field in struct bkey records the current (live) size of the
 * extent, and is also used to mean "size of region on disk that we point to" in
 * this case.
 *
 * Thus an extent that is not checksummed or compressed will consist only of a
 * list of bch_extent_ptrs, with none of the fields in
 * ExtentCrc32/ExtentCrc64.
 *
 * When an extent is checksummed or compressed, it's not possible to read only
 * the data that is currently live: we have to read the entire extent that was
 * originally written, and then return only the part of the extent that is
 * currently live.
 *
 * Thus, in addition to the current size of the extent in struct bkey, we need
 * to store the size of the originally allocated space - this is the
 * compressed_size and uncompressed_size fields in ExtentCrc32/64. Also,
 * when the extent is trimmed, instead of modifying the offset field of the
 * pointer, we keep a second smaller offset field - "offset into the original
 * extent of the currently live region".
 *
 * The other major determining factor is replication and data migration:
 *
 * Each pointer may have its own ExtentCrc32/64. When doing a replicated
 * write, we will initially write all the replicas in the same format, with the
 * same checksum type and compression format - however, when copygc runs later (or
 * tiering/cache promotion, anything that moves data), it is not in general
 * going to rewrite all the pointers at once - one of the replicas may be in a
 * bucket on one device that has very little fragmentation while another lives
 * in a bucket that has become heavily fragmented, and thus is being rewritten
 * sooner than the rest.
 *
 * Thus it will only move a subset of the pointers (or in the case of
 * tiering/cache promotion perhaps add a single pointer without dropping any
 * current pointers), and if the extent has been partially overwritten it must
 * write only the currently live portion (or copygc would not be able to reduce
 * fragmentation!) - which necessitates a different bch_extent_crc format for
 * the new pointer.
 *
 * But in the interests of space efficiency, we don't want to store one
 * bch_extent_crc for each pointer if we don't have to.
 *
 * Thus, a Extent consists of bch_extent_crc32s, bch_extent_crc64s, and
 * bch_extent_ptrs appended arbitrarily one after the other. We determine the
 * type of a given entry with a scheme similar to utf8 (except we're encoding a
 * type, not a size), encoding the type in the position of the first set bit:
 *
 * ExtentCrc32	- 0b1
 * ExtentPtr	- 0b10
 * ExtentCrc64	- 0b100
 *
 * We do it this way because ExtentCrc32 is _very_ constrained on bits (and
 * ExtentCrc64 is the least constrained).
 *
 * Then, each ExtentCrc32/64 applies to the pointers that follow after it,
 * until the next ExtentCrc32/64.
 *
 * If there are no bch_extent_crcs preceding a ExtentPtr, then that pointer
 * is neither checksummed nor compressed.
 */

tagged_union! {
    in crate::data::extents_format;
    #[storage(crate::data::extents_format::AnyExtentEntry)]
    #[tag(by crate::data::extents_format::extent_entry_type: u32)]
    #[tag_enum(ExtentEntryType: u32, nr)]
    #[size(table)]
    pub enum ExtentEntry {
        ptr(crate::data::extents_format::ExtentPtr) = 0,
        crc32(crate::data::extents_format::ExtentCrc32) = 1,
        crc64(crate::data::extents_format::ExtentCrc64) = 2,
        crc128(crate::data::extents_format::ExtentCrc128) = 3,
        stripe_ptr(crate::data::extents_format::ExtentStripePtr) = 4,
        rebalance_v1(crate::data::reconcile::format::ExtentRebalanceV1) = 5,
        flags(crate::data::extents_format::ExtentFlagsEntry) = 6,
        reconcile(crate::data::reconcile::format::ExtentReconcile) = 7,
        reconcile_bp(crate::data::reconcile::format::ExtentReconcileBp) = 8,
    }
}

impl ExtentEntryType {
    pub const fn one_hot(self) -> u64 {
        1 << self.0
    }

    /// The type a first word's lowest set bit says: 64, a type no entry has,
    /// for a word with none.
    pub const fn from_one_hot(w: u64) -> Self {
        Self(w.trailing_zeros())
    }
}

/// An entry's type, from its first word: u32::MAX if it has none.
pub(crate) fn extent_entry_type<S: InPlace>(e: &AnyExtentEntry<S>) -> u32 {
    e._data.first().map_or(u32::MAX, |&w| ExtentEntryType::from_one_hot(w).0)
}

pub(crate) fn set_extent_entry_type<S: InPlace>(e: &mut AnyExtentEntry<S>, ty: u32) {
    if let Some(w) = e._data.first_mut() {
        *w = (*w & !2u64.wrapping_shl(ty).wrapping_sub(1)) | 1u64.wrapping_shl(ty);
    }
}

unsafe impl<S: InPlace> DstInit<AnyExtentEntry<S>> for ExtentEntry<'_> {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        at + self.bytes().len()
    }

    #[inline(always)]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let (ty, bytes) = (self.ty(), self.bytes());
        // an arm's bytes are its entry's, its tag written
        set_extent_entry_type(unsafe { room.slot::<AnyExtentEntry<S>>(at, bytes.len())?.copy_of(bytes) }, ty);
        Ok(bytes.len())
    }
}

unsafe impl<S: InPlace> DstInit<AnyExtentEntry<S>> for &ExtentPtr {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        at + size_of::<ExtentPtr>()
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        DstInit::<AnyExtentEntry<S>>::init(ExtentEntry::ptr(self), room, at)
    }
}

unsafe impl<S: InPlace> DstInit<AnyExtentEntry<S>> for ExtentPtr {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        at + size_of::<ExtentPtr>()
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        DstInit::<AnyExtentEntry<S>>::init(ExtentEntry::ptr(&self), room, at)
    }
}

/// extent_entry_type() of bytes not yet an entry: a walk's measure's.
pub(crate) fn extent_entry_type_at(b: &[u8]) -> u32 {
    b.first_chunk::<8>().map_or(u32::MAX, |w| ExtentEntryType::from_one_hot(u64::from_ne_bytes(*w)).0)
}

/* Compressed/uncompressed size are stored biased by 1: */
#[bitfield(u64, align = 8)]
pub struct ExtentCrc32 {
    #[bits(2, default = ExtentEntryType::crc32,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_:       ExtentEntryType,
    compressed_size_raw:   u7,
    uncompressed_size_raw: u7,
    offset:                u7,
    unused_raw:            u1,
    #[bits(4)] csum_type:  CsumType,
    #[bits(4)] compression_type: CompressionType,
    csum:                  u32,
}

pub const CRC32_SIZE_MAX: u32 = 1 << 7;
pub const CRC32_NONCE_MAX: u32 = 0;

nest! {
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers, Plain, TypeInfo)]
    pub struct ExtentCrc64 {
        #[members]
        #>[bitfield(u64)]
        pub bits: pub struct ExtentCrc64Bits {
            #[bits(3, default = ExtentEntryType::crc64,
                   from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
            pub(self) type_:       ExtentEntryType,
            compressed_size_raw:   u9,
            uncompressed_size_raw: u9,
            offset:                u9,
            nonce:                 u10,
            #[bits(4)] csum_type:  CsumType,
            #[bits(4)] compression_type: CompressionType,
            csum_hi:               u16,
        },
        pub csum_lo: u64,
    }
}

pub const CRC64_SIZE_MAX: u32 = 1 << 9;
pub const CRC64_NONCE_MAX: u32 = (1 << 10) - 1;

nest! {
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers, Plain, TypeInfo)]
    pub struct ExtentCrc128 {
        #[members]
        #>[bitfield(u64)]
        pub bits: pub struct ExtentCrc128Bits {
            #[bits(4, default = ExtentEntryType::crc128,
                   from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
            pub(self) type_:       ExtentEntryType,
            compressed_size_raw:   u13,
            uncompressed_size_raw: u13,
            offset:                u13,
            nonce:                 u13,
            #[bits(4)] csum_type:  CsumType,
            #[bits(4)] compression_type: CompressionType,
        },
        pub csum: Csum,
    }
}

pub const CRC128_SIZE_MAX: u32 = 1 << 13;
pub const CRC128_NONCE_MAX: u32 = (1 << 13) - 1;

/*
 * @reservation - pointer hasn't been written to, just reserved
 */
#[bitfield(u64, align = 8)]
#[derive(PartialEq, Eq)]
pub struct ExtentPtr {
    #[bits(1, default = ExtentEntryType::ptr,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_:      ExtentEntryType,
    cached:     bool,
    unused:     u1,
    unwritten:  bool,
    offset:     u44, /* 8 petabytes */
    dev:        u8,
    generation: u8,
}

#[bitfield(u64)]
pub struct ExtentStripePtr {
    #[bits(5, default = ExtentEntryType::stripe_ptr,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_:      ExtentEntryType,
    block:      u8,
    redundancy: u4,
    idx:        u47,
}

#[stable_enum(open)]
#[mask(ExtentFlags: u64)]
#[repr(u32)]
pub enum ExtentFlag {
    poisoned = 0,
}

#[bitfield(u64)]
pub struct ExtentFlagsEntry {
    #[bits(7, default = ExtentEntryType::flags,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_: ExtentEntryType,
    #[bits(57)] flags: ExtentFlags,
}

/// An extent entry: as long as the arm its type selects, not the union - or,
/// of a type newer than this code, as long as the superblock's table says.
/// A value's entries are a List of them, walked by that table (data/ptrs.rs).
#[whole(tail = _data: [u64])]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct AnyExtentEntry {
    pub _data: [u64; 0],
}

#[sum_refinements::summand(HasPtrs, HasPtrsEdit, HasPtrsMut, HasPtrsMutEdit, BtreePtrVal)]
#[whole(tail = start: [u64], bkey, entries = AnyExtentEntry)]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct BtreePtr {
    pub v: Val,
}

#[sum_refinements::summand(HasPtrs, HasPtrsEdit, HasPtrsMut, HasPtrsMutEdit, BtreePtrVal)]
#[whole(tail = start: [u64], bkey, entries = AnyExtentEntry)]
#[repr(C, align(8))]
#[derive(Clone, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct BtreePtrV2 {
    pub v: Val,

    /* the node in memory: written racing readers, in a node's keys */
    pub mem_ptr: crate::util::projections::Volatile<u64>,
    pub seq: Le64,
    pub sectors_written: Le16,
    #[members]
    pub flags: BtreePtrV2Flags,
    pub min_key: DiskBpos,
}

#[bitfield(Le16)]
pub struct BtreePtrV2Flags {
    range_updated:  bool,
    __:             u15,
}

#[sum_refinements::summand(HasPtrs, HasPtrsEdit, HasPtrsMut, HasPtrsMutEdit, ExtentVal, AllocationVal, DataVal,
                           UserDataVal)]
#[whole(tail = start: [u64], bkey, entries = AnyExtentEntry)]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Extent {
    pub v: Val,
}

/* Maximum size (in u64s) a single pointer could be: */
#[allow(non_upper_case_globals)]
pub const BKEY_EXTENT_PTR_U64s_MAX: usize =
    (size_of::<ExtentCrc128>() +
     size_of::<ExtentPtr>()) / size_of::<u64>();

/*
 * Maximum possible size of an entire extent value:
 *
 * REPLICAS_MAX * 2 pointers because evacuating devices have durability=0
 * and don't count toward durability accounting, but their pointers remain
 * until the data is moved. Reconcile adds MEMBER_INVALID placeholder
 * pointers to bring durability accounting up to the desired level, so both
 * sets of pointers coexist.
 */
#[allow(non_upper_case_globals)]
pub const BKEY_EXTENT_VAL_U64s_MAX: usize =
    5 + BKEY_EXTENT_PTR_U64s_MAX * (REPLICAS_MAX as usize * 2 + 1);

/* Maximum possible size of an entire extent, key + value: */
#[allow(non_upper_case_globals)]
pub const BKEY_EXTENT_U64s_MAX: usize = BKEY_U64s + BKEY_EXTENT_VAL_U64s_MAX;

/*
 * Btree pointers don't carry around checksums:
 *
 * REPLICAS_MAX * 2 pointers because evacuating devices have durability=0
 * and don't count toward durability accounting, but their pointers remain
 * until the data is moved. Reconcile adds MEMBER_INVALID placeholder
 * pointers to bring durability accounting up to the desired level, so both
 * sets of pointers coexist.
 */
#[allow(non_upper_case_globals)]
pub const BKEY_BTREE_PTR_VAL_U64s_MAX: usize =
    (size_of::<BtreePtrV2>() +
     size_of::<ExtentPtr>() * REPLICAS_MAX as usize * 2 +
     size_of::<ExtentReconcile>() +
     size_of::<ExtentReconcileBp>()) / size_of::<u64>();
#[allow(non_upper_case_globals)]
pub const BKEY_BTREE_PTR_U64s_MAX: usize = BKEY_U64s + BKEY_BTREE_PTR_VAL_U64s_MAX;

#[repr(C, align(8))]
#[sum_refinements::summand(ExtentVal, AllocationVal, UserDataVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Reservation {
    pub v: Val,

    pub generation: Le32,
    pub nr_replicas: u8,
    pub pad: [u8; 3],
}

#[sum_refinements::summand(InlineVal, InlineValMut, ExtentVal, AllocationVal, DataVal, UserDataVal)]
#[whole(tail = data: [u8], bkey)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct InlineData {
    pub v: Val,
    pub data: [u8; 0],
}

/*
 * An inline data extent's own checksum, over all of its data[] as it was
 * written - padding included, never recomputed. A cut moves @offset, the
 * sectors into data[] the key starts at, and shrinks the key; it doesn't touch
 * data[]: the btree node's checksum covers a whole bset, and a node read past a
 * bad one is rewritten, so this is what can still say which key's data went bad.
 * Never an encryption type: an encrypted fs encrypts the node.
 *
 * poisoned in @flags: it failed its checksum, and its damage was
 * recorded - reads of it fail without checking it again.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct InlineDataCsum {
    pub csum_type: Le8<CsumType>,
    pub flags: InlineDataCsumFlags,
    pub pad: [u8; 2],
    pub offset: Le32,
    pub csum: Csum,
}

#[stable_enum(open)]
#[mask(InlineDataCsumFlags: u8, le)]
#[repr(u32)]
pub enum InlineDataCsumFlag {
    poisoned = 0,
}

#[sum_refinements::summand(InlineVal, InlineValMut, ExtentVal, AllocationVal, DataVal, UserDataVal)]
#[whole(tail = data: [u8], bkey)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct InlineDataV2 {
    pub v: Val,
    pub csum: InlineDataCsum,
    pub data: [u8; 0],
}
