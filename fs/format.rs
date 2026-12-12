// SPDX-License-Identifier: GPL-2.0

//! bcachefs on disk data structures
//!
//! OVERVIEW:
//!
//! There are three main types of on disk data structures in bcachefs (this is
//! reduced from 5 in bcache)
//!
//!  - superblock
//!  - journal
//!  - btree
//!
//! The btree is the primary structure; most metadata exists as keys in the
//! various btrees. There are only a small number of btrees, they're not
//! sharded - we have one btree for extents, another for inodes, et cetera.
//!
//! SUPERBLOCK:
//!
//! The superblock contains the location of the journal, the list of devices in
//! the filesystem, and in general any metadata we need in order to decide
//! whether we can start a filesystem or prior to reading the journal/btree
//! roots.
//!
//! The superblock is extensible, and most of the contents of the superblock are
//! in variable length, type tagged fields; see struct AnySbField.
//!
//! Backup superblocks do not reside in a fixed location; also, superblocks do
//! not have a fixed size. To locate backup superblocks we have struct
//! SbLayout; we store a copy of this inside every superblock, and also
//! before the first superblock.
//!
//! JOURNAL:
//!
//! The journal primarily records btree updates in the order they occurred;
//! journal replay consists of just iterating over all the keys in the open
//! journal entries and re-inserting them into the btrees.
//!
//! The journal also contains entry types for the btree roots, and blacklisted
//! journal sequence numbers (see journal_seq_blacklist.c).
//!
//! BTREE:
//!
//! bcachefs btrees are copy on write b+ trees, where nodes are big (typically
//! 128k-256k) and log structured. We use struct BtreeNodeFirstEntry for writing
//! the first entry in a given node (offset 0), and struct BtreeNodeEntry for all
//! subsequent writes.
//!
//! After the header, btree node entries contain a list of keys in sorted order.
//! Values are stored inline with the keys; since values are variable length (and
//! keys effectively are variable length too, due to packing) we can't do random
//! access without building up additional in memory tables in the btree node read
//! path.
//!
//! BTREE KEYS (struct bkey):
//!
//! The various btrees share a common format for the key - so as to avoid
//! switching in fastpath lookup/comparison code - but define their own
//! structures for the key values.
//!
//! The size of a key/value pair is stored as a u8 in units of u64s, so the max
//! size is just under 2k. The common part also contains a type tag for the
//! value, and a format field indicating whether the key is packed or not (and
//! also meant to allow adding new key fields in the future, if desired).
//!
//! bkeys, when stored within a btree node, may also be packed. In that case, the
//! bkey_format in that node is used to unpack it. Packed bkeys mean that we can
//! be generous with field sizes in the common part of the key format (64 bit
//! inode number, 64 bit offset, 96 bit version field, etc.) for negligible cost.

use crate::alloc::{disk_groups_format::{TargetEncoded, LABEL_SIZE}, replicas_format::ReplicasEntryV1};
use crate::data::{compress::CompressionOptValue, extents_format::ExtentPtr, reconcile::format::ReconcileWorkId};
use crate::init::passes_format::RecoveryPassStables;
use crate::types::{Le8, Le16, Le32, Le64};
use crate::util::vstructs::dst_room::{collect, entries_by, Collect, CopyOf, DstInit, DstRoomIn, NoRoom};
use crate::util::vstructs::{cast_plain_mut, from_bytes_mut, plain_bytes_mut, ArmOf, Entries,
                            EntriesMut, Head, List, SelfLen, State, Unsized, Unvalidated, VStructError, Validated};
use crate::btree::bkey::{AnyKey, BkeySC, ValidatedVal, BKEY_U64S};
use cstruct_macros::{bitfield, stable_enum, grown, tagged_union, unsized_vstruct, whole, MaybeZeroable, Plain, TypeInfo, sized_val, BitfieldMembers};

pub use crate::alloc::accounting_format::{DataType, DataTypes};
pub use crate::sb::members_format::{MemberInitialized, MemberState};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, MaybeZeroable, Plain)]
#[allow(non_camel_case_types)]
pub struct __uuid_t {
    pub b: [u8; 16],
}

/// As printk's %pU: lowercase, hyphenated.
impl crate::util::ToText for __uuid_t {
    fn to_text(&self, out: &mut crate::util::Printbuf) {
        for (i, b) in self.b.iter().enumerate() {
            crate::prt!(out, "{}{b:02x}", if matches!(i, 4 | 6 | 8 | 10) { "-" } else { "" });
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo)]
pub struct BkeyFormat {
    pub key_u64s: u8,
    pub nr_fields: u8,
    /* One unused slot for now: */
    pub bits_per_field: [u8; 6],
    pub field_offset: [Le64; 6],
}

/* Btree keys - all units are in sectors */

/*
 * Word order matches machine byte order - btree code treats a bpos as a
 * single large integer, for search/comparison purposes
 *
 * Note that wherever a bpos is embedded in another on disk data
 * structure, it has to be byte swabbed when reading in metadata that
 * wasn't written in native endian order:
 */
#[cfg(target_endian = "little")]
#[repr(C, packed(4))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct DiskBpos {
    pub snapshot: u32,
    pub offset: u64,
    pub inode: u64,
}

#[cfg(target_endian = "big")]
#[repr(C, packed)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct DiskBpos {
    pub inode: u64,
    pub offset: u64, /* Points to end of extent - sectors */
    pub snapshot: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Bpos {
    pub inode: u64,
    pub offset: u64,
    snapshot: u64,
}

impl Bpos {
    #[inline(always)]
    pub const fn new(inode: u64, offset: u64, snapshot: u32) -> Self {
        Bpos { inode, offset, snapshot: snapshot as u64 }
    }

    #[inline(always)]
    pub const fn snapshot(&self) -> u32 {
        self.snapshot as u32
    }
}

impl From<DiskBpos> for Bpos {
    #[inline(always)]
    fn from(p: DiskBpos) -> Self {
        Bpos::new(p.inode, p.offset, p.snapshot)
    }
}

impl From<Bpos> for DiskBpos {
    #[inline(always)]
    fn from(p: Bpos) -> Self {
        DiskBpos { inode: p.inode, offset: p.offset, snapshot: p.snapshot() }
    }
}

// Torn, a mix of two positions: read racily only to be shown
impl crate::util::projections::TearSafe for DiskBpos {}
impl crate::util::projections::TearSafe for Bpos {}

/* Empty placeholder struct, for container_of() */
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo)]
pub struct Val {
    pub __nothing: [u64; 0],
}

#[cfg(target_endian = "little")]
#[repr(C, packed(4))]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo)]
pub struct Bversion {
    pub lo: u64,
    pub hi: u32,
}

#[cfg(target_endian = "big")]
#[repr(C, packed)]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo)]
pub struct Bversion {
    pub hi: u32,
    pub lo: u64,
}

impl Bversion {
    pub const MAX: Self = Self { hi: !0, lo: !0 };
}

/// hi, then lo: not derived, as little endian lays lo out first.
impl Ord for Bversion {
    fn cmp(&self, r: &Self) -> core::cmp::Ordering {
        let (l, r) = (*self, *r);
        (l.hi, l.lo).cmp(&(r.hi, r.lo))
    }
}

impl PartialOrd for Bversion {
    fn partial_cmp(&self, r: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(r))
    }
}

#[bitfield(u8)]
pub struct BkeyFormatBits {
    format:         u7,
    needs_whiteout: bool,
}

/*
 * The big-endian bkey has no align(8): rustc doesn't allow a type to be both
 * packed and aligned. The little-endian one can have it, because packed is
 * redundant there.
 *
 * History: (quoting Kent)
 *
 * Specifically, when i was designing bkey, I wanted the header to be no
 * bigger than necessary so that BkeyPacked could use the rest. That means that
 * decently offten extent keys will fit into only 8 bytes, instead of spilling over
 * to 16.
 *
 * But packed_bkey treats the part after the header - the packed section -
 * as a single multi word, variable length integer. And bkey, the unpacked
 * version, is just a special case version of a BkeyPacked; all the packed
 * bkey code will work on keys in any packed format, the in-memory
 * representation of an unpacked key also is just one type of packed key...
 *
 * So that constrains the key part of a bkig endian bkey to start right
 * after the header.
 *
 * If we ever do a bkey_v2 and need to expand the hedaer by another byte for
 * some reason - that will clean up this wart.
 */
#[cfg(target_endian = "little")]
#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, BitfieldMembers, Plain, TypeInfo)]
pub struct Bkey {
    /* Size of combined key and value, in u64s */
    pub u64s: u8,

    /* Format of key (0 for format local to btree node) */
    #[members]
    pub format_bits: BkeyFormatBits,

    /* Type of the value */
    pub type_: u8,

    pub pad: [u8; 1],

    pub bversion: Bversion,
    pub size: u32, /* extent size, in sectors */
    pub p: DiskBpos,
}

#[cfg(target_endian = "big")]
#[repr(C, packed)]
#[derive(Clone, Copy, MaybeZeroable, BitfieldMembers, Plain, TypeInfo)]
pub struct Bkey {
    /* Size of combined key and value, in u64s */
    pub u64s: u8,

    /* Format of key (0 for format local to btree node) */
    #[members]
    pub format_bits: BkeyFormatBits,

    /* Type of the value */
    pub type_: u8,

    pub p: DiskBpos,
    pub size: u32, /* extent size, in sectors */
    pub bversion: Bversion,

    pub pad: [u8; 1],
}

/// A key as a node holds it, in state S: its header, then the rest of its
/// u64s - as many as its header says, the header's included. The key's own
/// fields are in the node's format, so they're worked with unpacked -
/// disassemble() is the key in S, its value any type's, to narrow. Its value
/// isn't packed: it's where the format says the fields end, laid out as an
/// unpacked key's - arm_mut().
///
/// Its u64s, format and type are its first three bytes, every key's; its
/// key's bits start past them, at key_start, in the same word. Packed onto
/// the stack, one is in a room as long as a Bkey, which any packed key fits.
#[unsized_vstruct(u64s = u64s, start = 0)]
#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo)]
pub struct BkeyP {
    /* Size of combined key and value, in u64s */
    pub(crate) u64s: u8,

    /* Format of key (0 for format local to btree node) */

    /*
     * XXX: next incompat on disk format change, switch format and
     * needs_whiteout - BkeyPacked() will be cheaper if format is the high
     * bits of the bitfield
     */
    pub(crate) format_bits: BkeyFormatBits,

    /* Type of the value */
    pub(crate) type_: u8,
    key_start: [u8; 0],
}

impl<S: State> BkeyP<S> {
    /// Where its key's bits start, in bytes: past its u64s, format and type.
    pub const KEY_START: usize = <Self as Unsized>::TAIL;
}

#[cstruct_macros::incoherent]
impl DstRoomIn<BkeyP<Unvalidated>, [u64; BKEY_U64S]> {
    /// The deleted key in format @f: as long as its key, every field at its
    /// offset - its bits zero - for a packer to fill in.
    pub fn deleted_in(f: &BkeyFormat) -> Self {
        Self::with_head(BkeyPHead {
            u64s:        f.key_u64s,
            format_bits: BkeyFormatBits::new().with_format(KEY_FORMAT_LOCAL_BTREE as u8),
            type_:       BkeyType::deleted.0 as u8,
            key_start:   [],
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Le128 {
    pub lo: Le64,
    pub hi: Le64,
}

#[allow(non_upper_case_globals)]
pub const BKEY_U64s: usize = size_of::<Bkey>() / size_of::<u64>();
#[allow(non_upper_case_globals)]
pub const BKEY_U64s_MAX: u8 = u8::MAX;
#[allow(non_upper_case_globals)]
pub const BKEY_VAL_U64s_MAX: usize = BKEY_U64s_MAX as usize - BKEY_U64s;

pub const KEY_PACKED_BITS_START: u32 = 24;

pub const KEY_FORMAT_LOCAL_BTREE: u32 = 0;
pub const KEY_FORMAT_CURRENT: u32 = 1;

#[stable_enum(closed)]
#[nr]
#[repr(u32)]
pub enum BkeyField {
    BKEY_FIELD_INODE,
    BKEY_FIELD_OFFSET,
    BKEY_FIELD_SNAPSHOT,
    BKEY_FIELD_SIZE,
    BKEY_FIELD_VERSION_HI,
    BKEY_FIELD_VERSION_LO,
}

#[stable_enum(open)]
#[nr]
#[mask(BkeyTypes: u64)]
#[repr(u32)]
pub enum BkeyType {
    /// Transient during btree updates; inserting a deleted key removes any
    /// existing key at that position. Stripped during btree node writes.
    deleted(crate::format::Deleted) = 0,
    /// Blocks visibility of ancestor snapshot versions of a key
    whiteout(crate::format::Whiteout) = 1,
    /// Marks an extent as containing unrecoverable errors: a read of it
    /// fails, as the data was lost with a failed device; a write over it
    /// replaces it
    error(crate::format::Error) = 2,
    /// Used by reconcile to track option changes via incrementing version
    /// numbers in the reconcile_scan btree
    cookie(crate::format::Cookie) = 3,
    /// Whiteout for hash table btrees (dirents, xattrs) that preserves hash
    /// chain integrity
    hash_whiteout(crate::format::HashWhiteout) = 4,
    /// Btree node pointer (v1, legacy)
    btree_ptr(crate::data::extents_format::BtreePtr) = 5,
    /// File data extent with device pointers, checksums, and optional
    /// compression metadata
    extent(crate::data::extents_format::Extent) = 6,
    /// Disk space reservation for a file region
    reservation(crate::data::extents_format::Reservation) = 7,
    /// Inode metadata (v1, legacy)
    inode(crate::posix::inode_format::Inode) = 8,
    /// Tracks generation numbers for deleted inodes
    inode_generation(crate::posix::inode_format::InodeGeneration) = 9,
    /// Directory entry with name hash, inode number, and type
    dirent(crate::posix::dirent_format::Dirent) = 10,
    /// Extended attribute with name hash and value
    xattr(crate::posix::xattr_format::Xattr) = 11,
    /// Bucket allocation metadata (v1, legacy)
    alloc(crate::alloc::format::Alloc) = 12,
    /// Quota counters for a user, group, or project
    quota(crate::posix::quota_format::Quota) = 13,
    /// Erasure code stripe metadata with parity pointers
    stripe(crate::data::ec::format::Stripe) = 14,
    /// Pointer from the extents btree to an indirect extent in the reflink
    /// btree
    reflink_p(crate::data::reflink_format::ReflinkP) = 15,
    /// Indirect extent with refcount in the reflink btree
    reflink_v(crate::data::reflink_format::ReflinkV) = 16,
    /// Small file data stored inline in the btree
    inline_data(crate::data::extents_format::InlineData) = 17,
    /// Btree node pointer (v2) with sequence number and min_key for more
    /// efficient traversal
    btree_ptr_v2(crate::data::extents_format::BtreePtrV2) = 18,
    /// Reflinked inline data with refcount
    indirect_inline_data(crate::data::reflink_format::IndirectInlineData) = 19,
    /// Bucket allocation metadata (v2, legacy)
    alloc_v2(crate::alloc::format::AllocV2) = 20,
    /// Subvolume metadata with root inode and snapshot ID
    subvolume(crate::snapshots::format::Subvolume) = 21,
    /// Snapshot tree node with parent, children, and subvolume references
    snapshot(crate::snapshots::format::Snapshot) = 22,
    /// Inode metadata (v2) with journal sequence number
    inode_v2(crate::posix::inode_format::InodeV2) = 23,
    /// Bucket allocation metadata (v3, legacy)
    alloc_v3(crate::alloc::format::AllocV3) = 24,
    /// Empty value; presence of the key is the information
    set(crate::format::Set) = 25,
    /// LRU tracking entry for cache eviction
    lru(crate::alloc::lru_format::Lru) = 26,
    /// Bucket allocation metadata (v4, current)
    alloc_v4(crate::alloc::format::AllocV4) = 27,
    /// Reverse pointer from a bucket back to the extent referencing it
    backpointer(crate::format::Backpointer) = 28,
    /// Inode metadata (v3, current) with compact encoding
    inode_v3(crate::posix::inode_format::InodeV3) = 29,
    /// Packed bucket generation numbers (256 per key)
    bucket_gens(crate::alloc::format::BucketGens) = 30,
    /// Root entry for a snapshot tree structure
    snapshot_tree(crate::snapshots::format::SnapshotTree) = 31,
    /// Logged truncate operation for crash recovery
    logged_op_truncate(crate::posix::logged_ops_format::LoggedOpTruncate) = 32,
    /// Logged file insert/collapse operation for crash recovery
    logged_op_finsert(crate::posix::logged_ops_format::LoggedOpFinsert) = 33,
    /// Disk accounting delta (replicas, compression, device usage)
    accounting(crate::alloc::accounting_format::Accounting) = 34,
    /// Per-CPU inode number allocation cursor
    inode_alloc_cursor(crate::posix::inode_format::InodeAllocCursor) = 35,
    /// Whiteout specific to the extents btree, blocking visibility of
    /// ancestor snapshot extent versions
    extent_whiteout(crate::format::ExtentWhiteout) = 36,
    /// Logged stripe creation/update operation for crash recovery
    logged_op_stripe_update(crate::posix::logged_ops_format::LoggedOpStripeUpdate) = 37,
    /// Errors that damaged an inode, recorded in the same transaction as
    /// the repair that did the damage: a sorted list of SbErrorId
    damage(crate::init::damage_format::Damage) = 38,
    /// Logged propagation of inode io options to ancestor snapshot versions
    logged_op_inode_opt_propagate(crate::posix::logged_ops_format::LoggedOpInodeOptPropagate) = 39,
    /// Small file data stored inline in the btree, with its own checksum
    inline_data_v2(crate::data::extents_format::InlineDataV2) = 40,
    /// Reflinked inline data with refcount and its own checksum
    indirect_inline_data_v2(crate::data::reflink_format::IndirectInlineDataV2) = 41,
}

#[repr(C)]
#[sum_refinements::summand(ExtentVal, GenericVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Deleted {
    pub v: Val,
}

#[repr(C)]
#[sum_refinements::summand(ExtentVal, GenericVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Whiteout {
    pub v: Val,
}

#[repr(C)]
#[sum_refinements::summand(ExtentVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct ExtentWhiteout {
    pub v: Val,
}

#[sum_refinements::summand(ExtentVal, AllocationVal, GenericVal)]
#[grown(from = err, bkey)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Error {
    pub v: Val,
    pub err: Le8<ErrorKeyReason>,
    pub pad: [u8; 7],
}

/*
 * Why an extent became a KEY_TYPE_error key, recorded in the tombstone so a
 * later reader can tell what killed the data without the damage btree, which
 * fsck can prune.
 *
 * The decompress_ reasons are the data_decompress_err_ list in
 * sb/errors_format.rs, name for name: the superblock counts how often a
 * decompression failed each way, and the key says which of those killed this
 * extent. bch2_decompress_key_type_error() maps between them off the same
 * table that produces the sb error ids, so the two can't drift - adding a
 * decompress error id without a reason here breaks the build.
 */
#[stable_enum(open)]
#[repr(u32)]
pub enum ErrorKeyReason {
    unknown = 0,
    device_removed = 1,
    double_allocation = 2,
    no_valid_pointers_repair = 3,
    decompress_exceeded_max_encoded_extent = 4,
    decompress_lz4_old = 5,
    decompress_lz4 = 6,
    decompress_gzip = 7,
    decompress_gzip_size_mismatch = 8,
    decompress_zstd_src_len_bad = 9,
    decompress_zstd_size_mismatch = 10,
    decompress_zstd_corruption_detected = 11,
    decompress_zstd_checksum_wrong = 12,
    decompress_zstd_prefix_unknown = 13,
    decompress_zstd_src_size_wrong = 14,
    decompress_zstd_dst_size_too_small = 15,
    decompress_zstd_memory_allocation = 16,
    decompress_zstd_unknown = 17,
    decompress_unknown = 18,
}

#[repr(C)]
#[sum_refinements::summand(ExtentVal, GenericVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Cookie {
    pub v: Val,
    pub cookie: Le64,
}

#[repr(C)]
#[sum_refinements::summand]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct HashWhiteout {
    pub v: Val,
}

#[repr(C)]
#[sum_refinements::summand(ExtentVal, GenericVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Set {
    pub v: Val,
}

/* 128 bits, sufficient for cryptographic MACs: */
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo)]
pub struct Csum {
    pub lo: Le64,
    pub hi: Le64,
}

#[repr(C, align(8))]
#[sum_refinements::summand]
#[sized_val]
#[derive(Clone, Copy, Default, PartialEq, Eq, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Backpointer {
    pub v: Val,
    pub btree_id: Le8<Btree>,
    pub level: u8,
    pub data_type: Le8<DataType>,
    pub bucket_gen: u8,
    #[members]
    pub flags: BackpointerFlags,
    pub bucket_len: u32,
    pub pos: DiskBpos,
}

#[bitfield(u32)]
#[derive(PartialEq, Eq)]
pub struct BackpointerFlags {
    /*
     * Denormalized cache of "is this bp's extent listed in reconcile_phys?":
     *
     * fsck needs to check that the reconcile_phys btrees agree with the extents
     * btree, but a direct reconcile_phys <-> extents check would be expensive:
     * for every reconcile_phys entry (keyed by bucket position), we'd have to do
     * a random lookup against the extents btree. Instead, mirror the work_id into
     * the backpointer so fsck can do two cheap pairwise checks:
     *
     *   - reconcile_phys <-> backpointers: both keyed by bucket position, indexed
     *   - backpointers   <-> extents:	already required for backpointer fsck
     *
     * Invariant: when bp.flags PHYS != 0, reconcile_phys[PHYS] must have an entry
     * at bp.k.p, and the extent must carry a ExtentReconcile entry whose
     * rb_work_id_phys() equals PHYS. Every path that mutates reconcile_opts on an
     * extent must keep the bp's PHYS flag in sync.
     */
    #[bits(2)] reconcile_phys:  ReconcileWorkId,
    erasure_coded:              bool,
    stripe_ptr:                 bool,
    __:                         u28,
}

/* Optional/variable size superblock sections: */

/// Its u64s count it from its start, its header's included, as vstructs.h's
/// macros have it: its arm is what's past the header.
#[unsized_vstruct(tail = [u64], u64s = u64s, start = 0)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct AnySbField {
    u64s: Le32,
    pub type_: Le32,
}

#[stable_enum(closed)]
#[mask(BtreeFlags: u32)]
#[repr(u32)]
pub enum BtreeFlag {
    extents = 0,
    snapshots = 1,
    snapshot_field = 2,
    data = 3,
    write_buffer = 4,
    trans_triggers = 5,
    atomic_triggers = 6,
}

#[stable_enum(open)]
#[own_to_text]
#[nr]
#[mask(Btrees: u64, le)]
#[arm_columns(flags: BtreeFlags, holds: set(BkeyType))]
#[repr(u32)]
pub enum Btree {
    /// File data extent pointers and reservations
    #[flags(extents, snapshots, data, trans_triggers)]
    #[holds(whiteout, extent_whiteout, error, cookie, extent, reservation, reflink_p,
            inline_data, inline_data_v2)]
    extents = 0,
    /// Inode metadata
    #[flags(snapshots, trans_triggers, atomic_triggers)]
    #[holds(whiteout, inode, inode_v2, inode_v3, inode_generation)]
    inodes = 1,
    /// Directory entries
    #[flags(snapshots)]
    #[holds(whiteout, hash_whiteout, dirent)]
    dirents = 2,
    /// Extended attributes
    #[flags(snapshots)]
    #[holds(whiteout, cookie, hash_whiteout, xattr)]
    xattrs = 3,
    /// Bucket allocation state
    #[flags(trans_triggers, atomic_triggers)]
    #[holds(alloc, alloc_v2, alloc_v3, alloc_v4)]
    alloc = 4,
    /// User, group, and project quota counters
    #[holds(quota)]
    quotas = 5,
    /// Erasure coding stripe descriptors
    #[flags(data, trans_triggers, atomic_triggers)]
    #[holds(stripe)]
    stripes = 6,
    /// Reflink shared extent pointers
    #[flags(extents, data, trans_triggers)]
    #[holds(reflink_v, indirect_inline_data, indirect_inline_data_v2, error)]
    reflink = 7,
    /// Subvolume metadata
    #[flags(trans_triggers)]
    #[holds(subvolume)]
    subvolumes = 8,
    /// Snapshot tree structure
    #[flags(trans_triggers, atomic_triggers)]
    #[holds(snapshot)]
    snapshots = 9,
    /// Least-recently-used tracking for cache eviction
    #[flags(write_buffer)]
    #[holds(set)]
    lru = 10,
    /// Free space index
    #[flags(extents)]
    #[holds(set)]
    freespace = 11,
    /// Buckets waiting for discard/TRIM
    #[flags(write_buffer)]
    #[holds(set)]
    need_discard = 12,
    /// Reverse pointers from data extents back to btree nodes
    #[flags(snapshot_field, write_buffer)]
    #[holds(backpointer)]
    backpointers = 13,
    /// Bucket generation numbers for stale pointer detection
    #[holds(bucket_gens)]
    bucket_gens = 14,
    /// Snapshot tree roots
    #[holds(snapshot_tree)]
    snapshot_trees = 15,
    /// Inodes pending deletion
    #[flags(snapshot_field, write_buffer)]
    #[holds(set)]
    deleted_inodes = 16,
    /// In-progress logged operations for crash recovery
    #[holds(logged_op_truncate, logged_op_finsert, logged_op_stripe_update,
            logged_op_inode_opt_propagate, inode_alloc_cursor)]
    logged_ops = 17,
    /// Reconcile work items
    #[flags(snapshot_field, write_buffer)]
    #[holds(set, cookie)]
    reconcile_work = 18,
    /// Subvolume parent-child relationships
    #[holds(set)]
    subvolume_children = 19,
    /// Space accounting by replicas and disk groups
    #[flags(snapshot_field, write_buffer)]
    #[holds(accounting)]
    accounting = 20,
    /// High-priority reconcile work items
    #[flags(snapshot_field, write_buffer)]
    #[holds(set)]
    reconcile_hipri = 21,
    /// Pending reconcile work items
    #[flags(snapshot_field, write_buffer)]
    #[holds(set)]
    reconcile_pending = 22,
    /// Reconcile scan state
    #[holds(cookie, backpointer)]
    reconcile_scan = 23,
    /// Physical reconcile work items
    #[flags(snapshot_field, write_buffer)]
    #[holds(set)]
    reconcile_work_phys = 24,
    /// Physical high-priority reconcile work items
    #[flags(snapshot_field, write_buffer)]
    #[holds(set)]
    reconcile_hipri_phys = 25,
    /// Bucket to stripe mapping for erasure coding
    #[holds(set)]
    bucket_to_stripe = 26,
    /// Stripe backpointers
    #[flags(write_buffer)]
    #[holds(backpointer)]
    stripe_backpointers = 27,
    /// Inodes damaged by errors and repairs
    #[flags(snapshots)]
    #[holds(whiteout, damage)]
    damage = 28,
}

impl Btree {
    /// Its name: None for a btree this version doesn't know.
    pub fn name(self) -> Option<&'static str> {
        crate::util::names::name_of(self)
    }
}

/// A btree this version doesn't know is still said to be one: recovery
/// meets them.
impl crate::util::ToText for Btree {
    fn to_text(&self, out: &mut crate::util::Printbuf) {
        match self.name() {
            Some(name) => crate::prt!(out, "{name}"),
            None       => crate::prt!(out, "(unknown btree {})", self.0),
        }
    }
}
crate::display_via_to_text!(Btree);

/* A superblock field is one of its sections, by its type: */
tagged_union! {
    in crate::format;
    #[storage(crate::format::AnySbField)]
    #[tag(type_: u32)]
    #[tag_enum(SbFieldType: u32, nr, mask(SbFieldTypes: u32))]
    #[size(header)]
    pub enum AnySbField {
        /// Journal bucket list for this device
        journal(crate::format::SbFieldJournal) = 0,
        /// Member device list (v1)
        members_v1(crate::sb::members_format::SbFieldMembersV1) = 1,
        /// Encryption key and KDF settings
        crypt(crate::format::SbFieldCrypt) = 2,
        /// Replica entries (v0)
        replicas_v0(crate::alloc::replicas_format::SbFieldReplicasV0) = 3,
        /// Quota timelimit and warnlimit fields
        quota(crate::posix::quota_format::SbFieldQuota) = 4,
        /// Device label strings and label path tree structure
        disk_groups(crate::alloc::disk_groups_format::SbFieldDiskGroups) = 5,
        /// Clean shutdown: btree roots and usage counters, allowing journal
        /// replay to be skipped
        clean(crate::format::SbFieldClean) = 6,
        /// Replica entries: lists of devices with extents replicated across
        /// them
        replicas(crate::alloc::replicas_format::SbFieldReplicas) = 7,
        /// Blacklisted journal sequence numbers
        journal_seq_blacklist(crate::journal::seq_blacklist_format::SbFieldJournalSeqBlacklist) = 8,
        /// Journal bucket list (v2)
        journal_v2(crate::format::SbFieldJournalV2) = 9,
        /// Persistent counters: IO statistics, error counts, and cumulative
        /// metrics across mounts
        counters(crate::sb::counters_format::SbFieldCounters) = 10,
        /// Member device list (v2)
        members_v2(crate::sb::members_format::SbFieldMembersV2) = 11,
        /// Persistent error log: records errors detected during operation or
        /// fsck so they survive across mounts
        errors(crate::sb::errors_format::SbFieldErrors) = 12,
        /// Extended superblock: required recovery passes, accumulated silenced
        /// errors, and other flags
        ext(crate::format::SbFieldExt) = 13,
        /// Minimum on-disk format version for safe downgrade, with required
        /// recovery passes
        downgrade(crate::sb::downgrade_format::SbFieldDowngrade) = 14,
        /// Tracks which recovery passes have been run successfully
        recovery_passes(crate::init::passes_format::SbFieldRecoveryPasses) = 15,
        /// Per-extent-type size limits
        extent_type_u64s(crate::data::extents_sb_format::SbFieldExtentTypeU64s) = 16,
        /// Persistent error log, v2: adds the time of first occurrence to each
        /// entry
        errors_v2(crate::sb::errors_format::SbFieldErrorsV2) = 17,
    }
}

/*
 * Most superblock fields are replicated in all device's superblocks - a few are
 * not:
 */
pub const SINGLE_DEVICE_SB_FIELDS: SbFieldTypes =
    SbFieldTypes::journal.union(SbFieldTypes::journal_v2);

/* BCH_SB_FIELD_journal: */

#[whole(tail = buckets: [Le64])]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldJournal {
    pub buckets: [Le64; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldJournalV2Entry {
    pub start: Le64,
    pub nr: Le64,
}

#[whole(tail = d: [SbFieldJournalV2Entry])]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldJournalV2 {
    pub d: [SbFieldJournalV2Entry; 0],
}

/* BCH_SB_FIELD_crypt: */

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
pub struct Nonce {
    pub d: [Le32; 4],
}

#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Key {
    pub key: [Le64; 4],
}

#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct EncryptedKey {
    pub magic: Le64,
    pub key: Key,
}

impl SbFieldCryptWhole {
    pub fn key(&self) -> &EncryptedKey {
        &self.key
    }
}

// ── Encryption key material ─────────────────────────────────────
//
// Key/EncryptedKey hold the filesystem encryption key. They're
// kept out of DERIVE_READD (see codegen.rs) so they derive neither Copy (a
// Drop type can't be Copy) nor Debug (don't leak key bytes). The key is
// wiped on drop — via the `zeroize` crate in userspace, and a hand-rolled
// volatile memset in-kernel, which can't pull in the `zeroize` crate.

impl Clone for Key {
    fn clone(&self) -> Self {
        Self { key: self.key }
    }
}

impl Clone for EncryptedKey {
    fn clone(&self) -> Self {
        Self { magic: self.magic, key: self.key.clone() }
    }
}

impl EncryptedKey {
    pub const MAGIC: &[u8; 8] = b"bch**key";

    /// Plaintext (unencrypted) key for the crypt field (remove-passphrase).
    pub fn new_unencrypted(key: Key) -> Self {
        Self { magic: u64::from_le_bytes(*Self::MAGIC).into(), key }
    }

    pub fn is_encrypted(&self) -> bool {
        self.magic.get() != u64::from_le_bytes(*Self::MAGIC)
    }

    pub fn into_key(self) -> Key {
        self.key.clone()
    }
}

#[cfg(feature = "std")]
use zeroize::{Zeroize, ZeroizeOnDrop};

#[cfg(feature = "std")]
impl Zeroize for Key {
    fn zeroize(&mut self) { self.key.zeroize(); }
}
#[cfg(feature = "std")]
impl Drop for Key {
    fn drop(&mut self) { self.zeroize(); }
}
#[cfg(feature = "std")]
impl ZeroizeOnDrop for Key {}

#[cfg(feature = "std")]
impl Zeroize for EncryptedKey {
    fn zeroize(&mut self) {
        self.magic.zeroize();
        self.key.zeroize();
    }
}
#[cfg(feature = "std")]
impl Drop for EncryptedKey {
    fn drop(&mut self) { self.zeroize(); }
}
#[cfg(feature = "std")]
impl ZeroizeOnDrop for EncryptedKey {}

#[cfg(not(feature = "std"))]
impl Drop for Key {
    fn drop(&mut self) { crate::util::wipe(&mut self.key); }
}
#[cfg(not(feature = "std"))]
impl Drop for EncryptedKey {
    fn drop(&mut self) { crate::util::wipe(self); }
}

/*
 * If this field is present in the superblock, it stores an encryption key which
 * is used encrypt all other data/metadata. The key will normally be encrypted
 * with the key userspace provides, but if encryption has been turned off we'll
 * just store the master key unencrypted in the superblock so we can access the
 * previously encrypted data.
 */
#[whole]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct SbFieldCrypt {
    #[members]
    pub flags: SbFieldCryptFlags,
    #[members]
    pub kdf_flags: SbFieldCryptKdfFlags,
    pub key: EncryptedKey,
}

#[bitfield(Le64)]
pub struct SbFieldCryptFlags {
    #[bits(4)]  kdf_type:   KdfType,
    __:                     u60,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum KdfType {
    scrypt = 0,
}

#[bitfield(Le64)]
pub struct SbFieldCryptKdfFlags {
    /* stored as base 2 log of scrypt params: */
    scrypt_n:               u16,
    scrypt_r:               u16,
    scrypt_p:               u16,
    __:                     u16,
}

/*
 * On clean shutdown, store btree roots and current journal sequence number in
 * the superblock:
 */
#[unsized_vstruct(u64s = u64s)]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntry {
    u64s: Le16,
    pub btree_id: u8,
    pub level: u8,
    pub type_: u8, /* designates what this jset holds */
    pub pad: [u8; 3],

    pub _data: [u64; 0],
}

#[whole(tail = start: [u64], entries = JsetEntry)]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldClean {
    pub flags: Le32,
    pub _read_clock: Le16, /* no longer used */
    pub _write_clock: Le16,
    pub journal_seq: Le64,
}

/* sections from before btrees_lost_data are 88 bytes, 80 past their header: what validate accepts */
#[grown(from = btrees_lost_data)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct SbFieldExt {
    pub recovery_passes_required: RecoveryPassStables,
    pub errors_silent: crate::sb::errors_format::SbErrorIds,
    pub btrees_lost_data: Btrees,
    #[members]
    pub flags0: SbFieldExtFlags0,
    /*
     * Like btrees_lost_data, but never cleared - btrees_lost_data gates
     * reconstruction and is cleared when repair completes; this is the
     * forensic record of every btree that has ever lost data:
     */
    pub btrees_lost_data_ever: Btrees,
    /*
     * Btrees validated consistent by their check pass and not mutated
     * since. Written synchronously on every change (set on clean pass
     * completion, cleared from the btree's transactional trigger on
     * mutation) so the on-disk value is always current. Lets consistency
     * checks that would otherwise destroy data based on an in-memory table
     * they can't fully trust (check_key_has_snapshot) instead reschedule
     * the check pass. Runtime copy: Sb.btrees_clean.
     */
    pub btrees_clean: Btrees,
}

#[bitfield(Le64)]
pub struct SbFieldExtFlags0 {
    dev_readahead:                          u20,
    ec_stripe_buf_limit:                    u6,
    scrub_max_rewind_secs:                  u12,
    discard_buffer:                         u4,
    btree_cache_shrinker_seeks:             u7,
    missing_dev_timeout:                    u12,
    journal_replicas:                       u3,
}

// Superblock:

// New versioning scheme:
// One common version number for all on disk data structures - superblock, btree
// nodes, journal entries

#[allow(non_snake_case)]
pub const fn BCH_VERSION(major: u64, minor: u64) -> u64 { (major << 10) | minor }

#[stable_enum(open)]
#[own_to_text]
#[nr]
#[arm_columns(date: value(&'static str))]
#[repr(u32)]
pub enum MetadataVersion {
    /// Renumbered bkey type values
    #[date("2018-11")]
    bkey_renumber = BCH_VERSION(0, 10),
    /// Swapped inode/offset fields in bpos for better locality
    #[date("2020-03")]
    inode_btree_change = BCH_VERSION(0, 11),
    /// Snapshot support: snapshot field in bpos,
    /// KEY_TYPE_snapshot, KEY_TYPE_subvolume
    #[date("2021-03")]
    snapshot = BCH_VERSION(0, 12),
    /// Backpointers from extents to inodes
    #[date("2021-04")]
    inode_backpointers = BCH_VERSION(0, 13),
    /// sectors_written field in btree_ptr_v2 for partial write
    /// tracking
    #[date("2021-07")]
    btree_ptr_sectors_written = BCH_VERSION(0, 14),
    /// Snapshot fixes: subvolume root inode tracking
    #[date("2021-09")]
    snapshot_2 = BCH_VERSION(0, 15),
    /// Fixed reflink pointer refcount handling
    #[date("2021-10")]
    reflink_p_fix = BCH_VERSION(0, 16),
    /// Linked subvolumes to directory entries
    #[date("2021-10")]
    subvol_dirent = BCH_VERSION(0, 17),
    /// KEY_TYPE_inode_v2 with improved field layout
    #[date("2021-11")]
    inode_v2 = BCH_VERSION(0, 18),
    /// Freespace btree for faster allocation
    #[date("2022-03")]
    freespace = BCH_VERSION(0, 19),
    /// KEY_TYPE_alloc_v4 with comprehensive allocation metadata
    #[date("2022-03")]
    alloc_v4 = BCH_VERSION(0, 20),
    /// Refined data type classifications in the allocator
    #[date("2022-04")]
    new_data_types = BCH_VERSION(0, 21),
    /// Backpointers btree mapping physical locations back to
    /// logical extents
    #[date("2022-06")]
    backpointers = BCH_VERSION(0, 22),
    /// KEY_TYPE_inode_v3 with compact encoding
    #[date("2022-10")]
    inode_v3 = BCH_VERSION(0, 23),
    /// Preallocated extents that read as zeros
    #[date("2022-11")]
    unwritten_extents = BCH_VERSION(0, 24),
    /// bucket_gens btree for stale pointer detection
    #[date("2022-12")]
    bucket_gens = BCH_VERSION(0, 25),
    /// Improved LRU tracking for cache eviction
    #[date("2022-12")]
    lru_v2 = BCH_VERSION(0, 26),
    /// LRU tracking for fragmented extents
    #[date("2023-02")]
    fragmentation_lru = BCH_VERSION(0, 27),
    /// Backpointers moved fully to backpointers btree
    #[date("2023-03")]
    no_bps_in_alloc_keys = BCH_VERSION(0, 28),
    /// snapshot_trees btree for hierarchical management
    #[date("2023-05")]
    snapshot_trees = BCH_VERSION(0, 29),
    /// Major version bump: format stabilization, major.minor
    /// versioning scheme
    #[date("2023-07")]
    major_minor = BCH_VERSION(1,  0),
    /// Skiplist structure for O(log n) ancestor queries
    #[date("2023-07")]
    snapshot_skiplists = BCH_VERSION(1,  1),
    /// deleted_inodes btree for crash-safe unlink
    #[date("2023-08")]
    deleted_inodes = BCH_VERSION(1,  2),
    /// Background rebalance work tracking
    #[date("2023-10")]
    rebalance_work = BCH_VERSION(1,  3),
    /// Sequence numbers on member devices for stale superblock
    /// detection
    #[date("2023-12")]
    member_seq = BCH_VERSION(1,  4),
    /// fs_parent field on subvolumes for path resolution
    #[date("2024-02")]
    subvolume_fs_parent = BCH_VERSION(1,  5),
    /// subvolume_children btree for parent-child lookups
    #[date("2024-02")]
    btree_subvolume_children = BCH_VERSION(1,  6),
    /// Per-device bitmap tracking which btrees have data
    #[date("2024-04")]
    mi_btree_bitmap = BCH_VERSION(1,  7),
    /// Stripe sector tracking in alloc keys for erasure coding
    #[date("2024-06")]
    bucket_stripe_sectors = BCH_VERSION(1,  8),
    /// On-disk accounting btree for persistent space accounting
    #[date("2024-01")]
    disk_accounting_v2 = BCH_VERSION(1,  9),
    /// Accounting key validation and endianness fixes
    #[date("2024-08")]
    disk_accounting_v3 = BCH_VERSION(1, 10),
    /// Per-inode space accounting
    #[date("2024-08")]
    disk_accounting_inum = BCH_VERSION(1, 11),
    /// Fixed rebalance work accounting bugs
    #[date("2024-08")]
    rebalance_work_acct_fix = BCH_VERSION(1, 12),
    /// Flag on inodes indicating child snapshot data exists
    #[date("2024-10")]
    inode_has_child_snapshots = BCH_VERSION(1, 13),
    /// Bucket generation in backpointers for stale detection
    /// without alloc key reads
    #[date("2024-11")]
    backpointer_bucket_gen = BCH_VERSION(1, 14),
    /// Big-endian disk accounting fix
    #[date("2024-11")]
    disk_accounting_big_endian = BCH_VERSION(1, 15),
    /// reflink_p keys carry independently updatable extent options
    #[date("2024-12")]
    reflink_p_may_update_opts = BCH_VERSION(1, 16),
    /// Directory depth tracking in inodes
    #[date("2024-12")]
    inode_depth = BCH_VERSION(1, 17),
    /// Persistent inode number allocation cursors
    #[date("2024-12")]
    persistent_inode_cursors = BCH_VERSION(1, 18),
    /// Default error action changed to fix_safe
    #[date("2024-12")]
    autofix_errors = BCH_VERSION(1, 19),
    /// Directory size tracking in inode metadata
    #[date("2025-01")]
    directory_size = BCH_VERSION(1, 20),
    /// In-memory backpointer caching for faster lookups
    #[date("2025-02")]
    cached_backpointers = BCH_VERSION(1, 21),
    /// Backpointers for erasure-coded stripes
    #[date("2025-02")]
    stripe_backpointers = BCH_VERSION(1, 22),
    /// LRU tracking for stripe cache eviction
    #[date("2025-02")]
    stripe_lru = BCH_VERSION(1, 23),
    /// Case-insensitive filename support with per-directory flags
    #[date("2025-02")]
    casefolding = BCH_VERSION(1, 24),
    /// Flags field on extent keys for extent-level metadata
    #[date("2025-03")]
    extent_flags = BCH_VERSION(1, 25),
    /// Improved snapshot deletion with better interior node
    /// handling
    #[date("2025-05")]
    snapshot_deletion_v2 = BCH_VERSION(1, 26),
    /// Fast device removal when no stale pointers exist
    #[date("2025-05")]
    fast_device_removal = BCH_VERSION(1, 27),
    /// Casefold flag on inodes for directory handling
    #[date("2025-05")]
    inode_has_case_insensitive = BCH_VERSION(1, 28),
    /// KEY_TYPE_extent_whiteout for efficient snapshot extent
    /// deletion
    #[date("2025-08")]
    extent_snapshot_whiteouts = BCH_VERSION(1, 29),
    /// Extended directory entry offset to 31 bits
    #[date("2025-08")]
    #[label("31bit_dirent_offset")] dirent_offset_31bit = BCH_VERSION(1, 30),
    /// Per-btree-node space accounting
    #[date("2025-09")]
    btree_node_accounting = BCH_VERSION(1, 31),
    /// Superblock field for extent type size limits
    #[date("2025-11")]
    sb_field_extent_type_u64s = BCH_VERSION(1, 32),
    /// Reconcile system for IO options inheritance and background
    /// data movement
    #[date("2025-11")]
    reconcile = BCH_VERSION(1, 33),
    /// KEY_TYPE_error changed to zero-byte value
    #[date("2025-12")]
    extented_key_type_error = BCH_VERSION(1, 34),
    /// Stripe index in alloc keys for efficient stripe-bucket
    /// lookups
    #[date("2026-01")]
    bucket_stripe_index = BCH_VERSION(1, 35),
    /// Removed redundant user_data replicas from superblock
    #[date("2026-01")]
    no_sb_user_data_replicas = BCH_VERSION(1, 36),
    /// First release with fully supported erasure coding: all key
    /// functionality done, resilver integrated with reconcile
    #[date("2026-03")]
    erasure_coding = BCH_VERSION(1, 37),
    /// need_discard btree reindexed by journal seq for O(1)
    /// discard eligibility checks
    #[date("2026-03")]
    need_discard_by_journal_seq = BCH_VERSION(1, 38),
    /// Per-device bucket fragmentation LRUs, so copygc can reason
    /// about fragmentation per device
    #[date("2026-07")]
    per_dev_fragmentation_lru = BCH_VERSION(1, 39),
    /// Inline data extents carry their own checksums; stripe
    /// backpointers carry the stripe index, so stripes sharing a block
    /// during reuse don't share a backpointer; stripes have more than two
    /// parity blocks
    #[date("2026-11")]
    inline_data_csum = BCH_VERSION(1, 40),
}

impl MetadataVersion {
    /* The oldest version this one reads */
    pub const MIN: Self = Self::btree_ptr_sectors_written;
    pub const CURRENT: Self = Self(Self::NR - 1);
}

impl Sb {
    pub const SECTOR: u32 = 8;
    pub const EXTENT_BP_SHIFT_DEFAULT: u32 = 10;
}

impl SbLayout {
    pub const SIZE_BITS_MAX: u32 = 16; /* 32 MB */
    pub const SECTOR: u32 = 7;
}

#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo)]
pub struct SbLayout {
    pub magic: __uuid_t, /* bcachefs superblock UUID */
    pub layout_type: u8,
    pub sb_max_size_bits: u8, /* base 2 of 512 byte sectors */
    pub nr_superblocks: u8,
    pub pad: [u8; 5],
    pub sb_offset: [Le64; 61],
}
// bch_dev's copy is read without sb_lock - by the allocator, until the
// superblock buckets are marked - and may be read mid-edit, each offset as
// before or after
impl crate::util::projections::TearSafe for SbLayout {}

/*
 * @offset	- sector where this sb was written
 * @version	- on disk format version
 * @version_min	- Oldest metadata version this filesystem contains; so we can
 *		  safely drop compatibility code and refuse to mount filesystems
 *		  we'd need it for
 * @magic	- identifies as a bcachefs superblock (BCHFS_MAGIC)
 * @seq		- incremented each time superblock is written
 * @uuid	- used for generating various magic numbers and identifying
 *                member devices, never changes
 * @user_uuid	- user visible UUID, may be changed
 * @label	- filesystem label
 * @seq		- identifies most recent superblock, incremented each time
 *		  superblock is written
 * @features	- enabled incompatible features
 */
#[unsized_vstruct(u64s = u64s, tail = start: [u64], entries = AnySbField)]
#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Sb {
    pub csum: Csum,
    pub version: Le16<MetadataVersion>,
    pub version_min: Le16<MetadataVersion>,
    pub pad: [Le16; 2],
    pub magic: __uuid_t,
    pub uuid: __uuid_t,
    pub user_uuid: __uuid_t,
    pub label: [u8; LABEL_SIZE as usize],
    pub offset: Le64,
    pub seq: Le64,

    pub block_size: Le16,
    pub dev_idx: u8,
    pub nr_devices: u8,
    u64s: Le32,

    pub time_base_lo: Le64,
    pub time_base_hi: Le32,
    pub time_precision: Le32,

    #[members] pub flags0: SbFlags0,
    #[members] pub flags1: SbFlags1,
    #[members] pub flags2: SbFlags2,
    #[members] pub flags3: SbFlags3,
    #[members] pub flags4: SbFlags4,
    #[members] pub flags5: SbFlags5,
    #[members] pub flags6: SbFlags6,
    pub write_time: Le64,
    pub features: SbFeatures,
    /* features 64 on: there are none yet */
    pub features_hi: Le64,
    pub compat: SbCompats,
    pub compat_hi: Le64,

    pub layout: SbLayout,
}

impl Sb<Unvalidated> {
    /// Its count less @u64s, for a section shrunk in place, the sections after
    /// it moved down: sb/io.rs's, as validate repairs one.
    pub(crate) fn sub_u64s(&mut self, u64s: u32) {
        let h = cast_plain_mut::<SbHead>(plain_bytes_mut(self)).expect("a superblock's head");
        h.u64s = Le32::new(h.u64s.get() - u64s);
    }
}

/*
 * Flags:
 * BCH_SB_INITALIZED	- set on first mount
 * BCH_SB_CLEAN		- did we shut down cleanly? Just a hint, doesn't affect
 *			  behaviour of mount/recovery path:
 * BCH_SB_INODE_32BIT	- limit inode numbers to 32 bits
 * BCH_SB_128_BIT_MACS	- 128 bit macs instead of 80
 * BCH_SB_ENCRYPTION_TYPE - if nonzero encryption is enabled; overrides
 *			   DATA/META_CSUM_TYPE. Also indicates encryption
 *			   algorithm in use, if/when we get more than one
 */

#[bitfield(Le64)]
pub struct SbFlags0 {
    initialized:                    bool,
    clean:                          bool,
    #[bits(6)]  csum_type:          CsumType,
    #[bits(4)]  error_action:       ErrorAction,

    btree_node_size:                u16,

    gc_reserve:                     u5,
    root_reserve:                   u7,

    #[bits(4)]  meta_csum_type:     CsumOpt,
    #[bits(4)]  data_csum_type:     CsumOpt,

    meta_replicas_want:             u4,
    data_replicas_want:             u4,

    posix_acl:                      bool,
    usrquota:                       bool,
    grpquota:                       bool,
    prjquota:                       bool,

    has_errors:                     bool,
    has_topology_errors:            bool,

    big_endian:                     bool,
    promote_whole_extents:          bool,
}

#[bitfield(Le64)]
pub struct SbFlags1 {
    #[bits(4)]  str_hash_type:          StrHashOpt,
    compression_type_lo:                u4,
    inode_32bit:                        bool,

    macs_128_bit:                       bool,
    encryption_type:                    u4,

    /*
     * Max size of an extent that may require bouncing to read or write
     * (checksummed, compressed): 64k
     */
    encoded_extent_max_bits:             u6,

    meta_replicas_req:                  u4,
    data_replicas_req:                  u4,

    /*
     * a target is ten bits - all reconcile has ever stored of one; the two
     * above each were a target's, and old superblocks may have them set
     */
    #[bits(10)] promote_target:         TargetEncoded,
    __promote_target_hi_never_reuse:    u2,
    #[bits(10)] foreground_target:      TargetEncoded,
    __foreground_target_hi_never_reuse: u2,
    #[bits(10)] background_target:      TargetEncoded,
    __background_target_hi_never_reuse: u2,
}

#[bitfield(Le64)]
pub struct SbFlags2 {
    background_compression_type_lo:             u4,
    gc_reserve_bytes:                           u60,
}

#[bitfield(Le64)]
pub struct SbFlags3 {
    erasure_code:                       u16,
    #[bits(10)] metadata_target:        TargetEncoded,
    __metadata_target_hi_never_reuse:   u2,     /* as SbFlags1's */
    shard_inums:                        bool,
    __:                                 u1,
    journal_flush_delay:                u32,
    journal_flush_disabled:             bool,
    multi_device:                       bool,
}

#[bitfield(Le64)]
pub struct SbFlags4 {
    journal_reclaim_delay:                      u32,
    journal_transaction_names:                  bool,
    nocow:                                      bool,
    write_buffer_size:                          u20,
    #[bits(2)]  version_upgrade:                VersionUpgradeOpt,

    compression_type_hi:                        u4,
    background_compression_type_hi:             u4,
}

/// A superblock of no sections, every field zero: what a superblock buffer
/// starts as, before what makes one fills it in - bch2_sb_realloc()'s
/// zeroed buffer.
impl Default for SbHead {
    fn default() -> Self {
        ::pin_init::zeroed()
    }
}

/// The compression options, each in two fields: _HI is the bits it grew.
impl SbHead {
    pub fn compression_type(&self) -> CompressionOptValue {
        CompressionOptValue::from_bits(self.compression_type_lo() | self.compression_type_hi() << 4)
    }

    pub fn background_compression_type(&self) -> CompressionOptValue {
        CompressionOptValue::from_bits(self.background_compression_type_lo() | self.background_compression_type_hi() << 4)
    }

    pub fn set_compression_type_checked(&mut self, v: CompressionOptValue) -> Result<(), ()> {
        self.set_compression_type_hi_checked(v.into_bits() >> 4)?;
        self.set_compression_type_lo_checked(v.into_bits() & 15)
    }

    pub fn set_background_compression_type_checked(&mut self, v: CompressionOptValue) -> Result<(), ()> {
        self.set_background_compression_type_hi_checked(v.into_bits() >> 4)?;
        self.set_background_compression_type_lo_checked(v.into_bits() & 15)
    }
}

#[bitfield(Le64)]
pub struct SbFlags5 {
    #[bits(16)] version_upgrade_complete:   MetadataVersion,
    allocator_stuck_timeout:                u16,
    #[bits(16)] version_incompat:           MetadataVersion,
    #[bits(16)] version_incompat_allowed:   MetadataVersion,
}

#[bitfield(Le64)]
pub struct SbFlags6 {
    shard_inums_nbits:                  u4,
    write_error_timeout:                u10,
    csum_err_retry_nr:                  u6,
    #[bits(2)]  degraded_action:        DegradedAction,
    casefold:                           bool,
    rebalance_ac_only:                  bool,
    writeback_timeout:                  u16,
    extent_bp_shift:                    u8,
    #[bits(2)]  scrub_journal:          ScrubJournalOpt,
    ec_max_data_blocks:                 u8,
    move_writes_fua:                    bool,
    /*
     * Set by `bcachefs dump --sanitize` when it scrubs dirent names: the names
     * (and therefore their str_hash positions) are meaningless, so fsck must skip
     * the dirent hash-consistency check rather than "repair" the artifacts.
     */
    dirents_sanitized:                  bool,
    #[bits(2)]  write_degraded_action:  WriteDegradedAction,
    __:                                 u2,
}


impl SbFeatures {
    pub const ALWAYS: Self = Self::new_extent_overwrite
        .union(Self::extents_above_btree_updates)
        .union(Self::btree_updates_journalled)
        .union(Self::alloc_v2)
        .union(Self::extents_across_btree_nodes);

    pub const ALL: Self = Self::ALWAYS
        .union(Self::new_siphash)
        .union(Self::btree_ptr_v2)
        .union(Self::new_varint)
        .union(Self::journal_no_flush)
        .union(Self::incompat_version_field);
}

#[stable_enum(open)]
#[nr]
#[mask(SbFeatures: u64, le)]
#[repr(u32)]
pub enum SbFeature {
    lz4 = 0,
    gzip = 1,
    zstd = 2,
    atomic_nlink = 3,
    ec = 4,
    /// Gates BCH_SB_FIELD_journal_seq_blacklist
    journal_seq_blacklist_v3 = 5,
    /// Gates KEY_TYPE_reflink
    reflink = 6,
    /// Gates BCH_STR_HASH_siphash
    new_siphash = 7,
    /// Gates KEY_TYPE_inline_data
    inline_data = 8,
    /// Gates BTREE_NODE_NEW_EXTENT_OVERWRITE
    new_extent_overwrite = 9,
    incompressible = 10,
    btree_ptr_v2 = 11,
    extents_above_btree_updates = 12,
    btree_updates_journalled = 13,
    reflink_inline_data = 14,
    new_varint = 15,
    journal_no_flush = 16,
    alloc_v2 = 17,
    extents_across_btree_nodes = 18,
    incompat_version_field = 19,
    casefolding = 20,
    no_alloc_info = 21,
    small_image = 22,
    no_default_sb = 23,
}

#[stable_enum(open)]
#[nr]
#[mask(SbCompats: u64, le)]
#[repr(u32)]
pub enum SbCompat {
    alloc_info = 0,
    alloc_metadata = 1,
    extents_above_btree_updates_done = 2,
    bformat_overflow_done = 3,
    no_stale_ptrs = 4,
    stripe_frag_accounting = 5,
    inode_opts_propagated = 6,
}

/* options: */

#[stable_enum(open)]
#[repr(u32)]
pub enum VersionUpgradeOpt {
    compatible = 0,
    incompatible = 1,
    none = 2,
}

pub const REPLICAS_MAX: u32 = 4;

pub const BKEY_PTRS_MAX: u32 = 16;

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum ErrorAction {
    /// Log the error but continue normal operation without attempting
    /// repair
    #[label("continue")] continue_ = 0,
    /// Automatically repair errors that are safe to fix without user
    /// confirmation. Unsafe errors cause emergency read-only with a
    /// message to run fsck.
    fix_safe = 1,
    /// Immediately halt the entire machine, printing a backtrace on the
    /// system console
    panic = 2,
    /// Emergency read-only, immediately halting any changes to the
    /// filesystem on disk
    ro = 3,
}

#[stable_enum(open)]
#[repr(u32)]
pub enum DegradedAction {
    ask = 0,
    yes = 1,
    very = 2,
    no = 3,
}

/*
 * What to do when a write can't be placed at the replica count it asked for:
 * refuse it (-ENOSPC), or reserve at the count we can place at.
 *
 * @degraded is the default because the two reasons we can't place differ in
 * kind. A device that is gone will come back, or be replaced, and refusing
 * writes until then is worse than writing fewer copies; a filesystem whose
 * devices are all present and simply can't hold another copy is the shape the
 * user built, and the honest answer there is -ENOSPC rather than quietly
 * dropping below the replica count they asked for.
 */
#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum WriteDegradedAction {
    degraded = 0,
    yes = 1,
    no = 2,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum StrHashKind {
    crc32c = 0,
    crc64 = 1,
    siphash_old = 2,
    siphash = 3,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum StrHashOpt {
    crc32c = 0,
    crc64 = 1,
    siphash = 2,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum CsumType {
    none = 0,
    crc32c_nonzero = 1,
    crc64_nonzero = 2,
    chacha20_poly1305_80 = 3,
    chacha20_poly1305_128 = 4,
    crc32c = 5,
    crc64 = 6,
    xxhash = 7,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum CsumOpt {
    none = 0,
    crc32c = 1,
    crc64 = 2,
    xxhash = 3,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum CompressionType {
    none = 0,
    lz4_old = 1,
    gzip = 2,
    lz4 = 3,
    zstd = 4,
    incompressible = 5,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum CompressionOpt {
    none = 0,
    lz4 = 1,
    gzip = 2,
    zstd = 3,
}

/*
 * unclean is 0 so that it is the default, and so existing filesystems get the
 * scrub without having to be told to. Which means 0 is an *enabled* value:
 * nothing here may test this option for truthiness.
 */
#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum ScrubJournalOpt {
    unclean = 0,
    no = 1,
    always = 2,
}

/* statfs()'s f_type, and the superblock's s_magic: the kernel's
 * uapi/linux/magic.h has it too, as BCACHEFS_SUPER_MAGIC */
pub const BCACHEFS_STATFS_MAGIC: u32 = 0xca451a4e;

/* Journal */
#[allow(non_upper_case_globals)]
pub const JSET_KEYS_U64s: usize = size_of::<Head<JsetEntry>>() / size_of::<u64>();

/* A journal entry is the type its type says: */
tagged_union! {
    in crate::format;
    #[storage(crate::format::JsetEntry)]
    #[tag(type_: u8)]
    #[tag_enum(JsetEntryType: u32, nr)]
    #[size(header)]
    pub enum JsetEntry {
        /// Btree key updates
        btree_keys(crate::format::jset_entry_btree_keys) = 0,
        /// Btree root pointers, recorded every journal write
        btree_root(crate::format::jset_entry_btree_root) = 1,
        /// Legacy, no longer used
        prio_ptrs(crate::format::JsetEntryPrioPtrs) = 2,
        /// Blacklist a single journal sequence number
        blacklist(crate::format::JsetEntryBlacklist) = 3,
        /// Blacklist a range of journal sequence numbers
        blacklist_v2(crate::format::JsetEntryBlacklistV2) = 4,
        /// Maximum key version for encryption nonce derivation
        usage(crate::format::JsetEntryUsage) = 5,
        /// Legacy: usage accounting moved to accounting btree
        data_usage(crate::format::JsetEntryDataUsage) = 6,
        /// IO clock: total reads and writes in sectors since filesystem
        /// creation
        clock(crate::format::JsetEntryClock) = 7,
        /// Legacy: per-device usage moved to accounting btree
        dev_usage(crate::format::JsetEntryDevUsage) = 8,
        /// Free-form log message for fsck actions and diagnostic events
        log(crate::format::JsetEntryLog) = 9,
        /// Old value being overwritten, for debugging and journal_rewind
        overwrite(crate::format::jset_entry_overwrite) = 10,
        /// Write buffer keys, transformed to btree_keys before writing to disk
        write_buffer_keys(crate::format::jset_entry_write_buffer_keys) = 11,
        /// Wall clock time at journal write
        datetime(crate::format::JsetEntryDatetime) = 12,
        /// Structured log entry containing a btree key
        log_bkey(crate::format::jset_entry_log_bkey) = 13,
        /// Oldest journal seq safe for rewind (discards may have invalidated
        /// earlier seqs)
        rewind_limit(crate::format::JsetEntryRewindLimit) = 14,
        /// Rewind in progress: keys from entries in this seq range use
        /// overwrite entries
        rewind(crate::format::JsetEntryRewind) = 15,
    }
}

/* The entries whose payload is keys: */
macro_rules! jset_entry_keys {
    ($($name:ident),*) => { $(
        #[whole(tail = start: [u64], entries = AnyKey)]
        #[repr(C, align(8))]
        #[derive(Default, MaybeZeroable, Plain, TypeInfo)]
        pub struct $name {}

        impl $name<Validated> {
            /// A copy of @k - any form of key, of any type.
            pub fn of<'a, V: ?Sized + ValidatedVal>(k: BkeySC<'a, V>) -> impl DstInit<Self> + 'a {
                collect::<Self, List<AnyKey<Validated>, Validated>, _>(Default::default(),
                                                                         entries_by(SelfLen, core::iter::once(k)))
            }

            /// Copies of @keys.
            pub fn keys(keys: &List<AnyKey<Validated>, Validated>) -> impl DstInit<Self> + '_ {
                collect::<Self, List<AnyKey<Validated>, Validated>, _>(Default::default(),
                                                                         entries_by(SelfLen, keys.iter().map(CopyOf)))
            }
        }
    )* };
}
jset_entry_keys!(jset_entry_btree_keys, jset_entry_btree_root, jset_entry_overwrite,
                 jset_entry_write_buffer_keys, jset_entry_log_bkey);

impl JsetEntry<Validated> {
    /// An entry for @btree_id at @level, its payload the A @arm makes:
    /// jset_entry_init(), filled in.
    pub fn new<A, I>(btree_id: u8, level: u8, arm: I) -> EntryInit<A, I>
    where
        A: ?Sized + ArmOf<JsetEntry<Validated>, Tag = u8> + Unsized,
        I: DstInit<A>,
    {
        let u64s = arm.size().map_or(0, |s| s / size_of::<u64>()) as u16;
        let h = JsetEntryHead { u64s: u64s.into(), btree_id, level, type_: A::TAG, pad: [0; 3], _data: [] };
        EntryInit(collect(h, arm))
    }

    /// Its keys, if its payload is keys: None for any other entry.
    pub fn keys(&self) -> Option<Entries<'_, AnyKey<Validated>, Validated>> {
        Some(match self.typed().ok()? {
            JsetEntryRef::btree_keys(e)        => e.start.iter(),
            JsetEntryRef::btree_root(e)        => e.start.iter(),
            JsetEntryRef::overwrite(e)         => e.start.iter(),
            JsetEntryRef::write_buffer_keys(e) => e.start.iter(),
            JsetEntryRef::log_bkey(e)          => e.start.iter(),
            _ => return None,
        })
    }
}

/// An A entry as JsetEntry::new() makes it: its header, then its arm.
pub struct EntryInit<A: ?Sized, I>(Collect<JsetEntry<Validated>, A, I>);

impl<A: ?Sized + Unsized, I: DstInit<A>> DstInit<JsetEntry<Validated>> for EntryInit<A, I> {
    /// NoRoom past what an entry's u16 of u64s says.
    #[inline]
    fn size(&self) -> Result<usize, NoRoom> {
        let need = self.0.size()?;
        assert!(need % size_of::<u64>() == 0, "a journal entry of {need} bytes, not whole u64s");
        let max = size_of::<Head<JsetEntry>>() + usize::from(u16::MAX) * size_of::<u64>();
        if need > max {
            return Err(NoRoom { need, have: max });
        }
        Ok(need)
    }

    #[inline]
    unsafe fn init(self, slot: *mut JsetEntry<Validated>) {
        unsafe { self.0.init(slot) }
    }
}

impl JsetEntry<Unvalidated> {
    /// keys(), mutably, each checked against what's left of the entry.
    pub fn keys_mut(&mut self) -> Option<EntriesMut<'_, AnyKey<Unvalidated>, Unvalidated>> {
        Some(match JsetEntryType(self.type_.into()) {
            JsetEntryType::btree_keys        => self.arm_mut::<jset_entry_btree_keys<Unvalidated>>()?.start.iter_mut(),
            JsetEntryType::btree_root        => self.arm_mut::<jset_entry_btree_root<Unvalidated>>()?.start.iter_mut(),
            JsetEntryType::overwrite         => self.arm_mut::<jset_entry_overwrite<Unvalidated>>()?.start.iter_mut(),
            JsetEntryType::write_buffer_keys =>
                self.arm_mut::<jset_entry_write_buffer_keys<Unvalidated>>()?.start.iter_mut(),
            JsetEntryType::log_bkey          => self.arm_mut::<jset_entry_log_bkey<Unvalidated>>()?.start.iter_mut(),
            _ => return None,
        })
    }
}

/* Legacy, no longer written: */
#[whole(tail = _data: [u64])]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryPrioPtrs {
    pub _data: [u64; 0],
}

/*
 * Journal sequence numbers can be blacklisted: bsets record the max sequence
 * number of all the journal entries they contain updates for, so that on
 * recovery we can ignore those bsets that contain index updates newer that what
 * made it into the journal.
 *
 * This means that we can't reuse that journal_seq - we have to skip it, and
 * then record that we skipped it so that the next time we crash and recover we
 * don't think there was a missing journal entry.
 */
#[whole]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryBlacklist {
    pub seq: Le64,
}

#[whole]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryBlacklistV2 {
    pub start: Le64,
    pub end: Le64,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum FsUsageType {
    reserved = 0,
    inodes = 1,
    key_version = 2,
}

#[whole]
#[repr(C, packed)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryUsage {
    pub v: Le64,
}

/* r's devs[] are in the tail: the entry's size is its u64s, not r's nr_devs */
#[whole]
#[repr(C, packed)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryDataUsage {
    pub v: Le64,
    pub r: Head<ReplicasEntryV1>,
}

#[whole]
#[repr(C, packed)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryClock {
    pub rw: u8,
    pub pad: [u8; 7],
    pub time: Le64,
}

#[repr(C, packed)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryDevUsageType {
    pub buckets: Le64,
    pub sectors: Le64,
    pub fragmented: Le64,
}

#[whole(tail = d: [JsetEntryDevUsageType])]
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryDevUsage {
    pub dev: Le32,
    pub pad: u32,

    pub _buckets_ec: Le64, /* No longer used */
    pub _buckets_unavailable: Le64, /* No longer used */

    pub d: [JsetEntryDevUsageType; 0],
}

#[whole(tail = d: [u8])]
#[repr(C, align(8))]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryLog {
    pub d: [u8; 0],
}

impl JsetEntryLog<Validated> {
    /// @msg, zero padded to a u64.
    pub fn new(msg: &[u8]) -> impl DstInit<Self> + '_ {
        let pad = msg.len().next_multiple_of(size_of::<u64>()) - msg.len();
        collect::<Self, _, _>(Default::default(), msg.iter().copied().chain(core::iter::repeat_n(0, pad)))
    }
}

#[whole]
#[repr(C, align(8))]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryDatetime {
    pub seconds: Le64,
}

#[whole]
#[repr(C, align(8))]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryRewindLimit {
    pub seq: Le64,
}

/*
 * Records a journal rewind in progress. Keys from journal entries
 * with seq in (to, from] use overwrite entries instead of btree_keys.
 */
#[whole]
#[repr(C, align(8))]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JsetEntryRewind {
    pub from: Le64,
    pub to: Le64,
}

/*
 * On disk format for a journal entry:
 * seq is monotonically increasing; every journal entry has its own unique
 * sequence number.
 *
 * last_seq is the oldest journal entry that still has keys the btree hasn't
 * flushed to disk yet.
 *
 * version is for on disk format changes.
 */
#[unsized_vstruct(u64s = u64s, tail = start: [u64], entries = JsetEntry)]
#[repr(C, align(8))]
#[derive(Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Jset {
    pub csum: Csum,

    pub magic: Le64,
    pub seq: Le64,
    pub version: Le32<MetadataVersion>,
    #[members]
    pub flags: JsetFlags,

    u64s: Le32, /* size of d[] in u64s */

    pub encrypted_start: [u8; 0],

    pub _read_clock: Le16, /* no longer used */
    pub _write_clock: Le16,

    /* Sequence number of oldest dirty journal entry */
    pub last_seq: Le64,
}


#[bitfield(Le32)]
pub struct JsetFlags {
    #[bits(4)] csum_type:   CsumType,
    big_endian:             bool,
    no_flush:               bool,
    has_overwrites:         bool,
    __:                     u25,
}

pub const JOURNAL_BUCKETS_MIN: u32 = 8;

/* Btree: */

/*
 * Maximum number of btrees that we will _ever_ have under the current scheme,
 * where we refer to them with 64 bit bitfields - and we also need a bit for
 * the interior btree node type:
 */
pub const BTREE_ID_NR_MAX: u32 = 63;

pub const BTREE_MAX_DEPTH: u32 = 4;

/// A btree node's level.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Level(deranged::RangedU8<0, { BTREE_MAX_DEPTH as u8 - 1 }>);

impl Level {
    pub const LEAF: Level = Level(deranged::RangedU8::MIN);

    #[inline]
    pub const fn new(level: u8) -> Option<Level> {
        match deranged::RangedU8::new(level) {
            Some(l) => Some(Level(l)),
            None    => None,
        }
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0.get()
    }

    /// The level above: None above the root of the deepest btree.
    #[inline]
    pub fn parent(self) -> Option<Level> {
        self.0.checked_add(1).map(Level)
    }

    /// The level below: None below a leaf.
    #[inline]
    pub fn child(self) -> Option<Level> {
        self.0.checked_sub(1).map(Level)
    }

    /// For a bitfield member that only ever holds a level.
    pub const fn from_bits(v: u8) -> Level {
        invariant!(v < BTREE_MAX_DEPTH as u8);
        Level(deranged::RangedU8::new_saturating(v))
    }

    pub const fn into_bits(self) -> u8 {
        self.get()
    }
}

impl core::fmt::Display for Level {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.get(), f)
    }
}

macro_rules! level_into {
    ($($t:ty),*) => {$(
        impl From<Level> for $t {
            #[inline]
            fn from(level: Level) -> $t {
                level.get().into()
            }
        }
    )*};
}
level_into!(u8, u16, u32, usize);

/// Every level, leaf first.
pub fn levels() -> impl DoubleEndedIterator<Item = Level> + Clone {
    (0..BTREE_MAX_DEPTH as u8).filter_map(Level::new)
}

/* Btree nodes */

/*
 * Btree nodes
 *
 * On disk a btree node is a list/log of these; within each set the keys are
 * sorted
 */
#[unsized_vstruct(u64s = u64s, tail = start: [u64], entries = BkeyP)]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Bset {
    pub seq: Le64,

    /*
     * Highest journal entry this bset contains keys for.
     * If on recovery we don't see that journal entry, this bset is ignored:
     * this allows us to preserve the order of all index updates after a
     * crash, since the journal records a total order of all index updates
     * and anything that didn't make it to the journal doesn't get used.
     */
    pub journal_seq: Le64,

    #[members]
    pub flags: BsetFlags,
    pub version: Le16<MetadataVersion>,
    u64s: Le16, /* count of d[] in u64s */
}

impl<S: State> Bset<S> {
    /// Its keys include ones journalled at @seq.
    pub fn add_journal_seq(&mut self, seq: u64) {
        self.journal_seq = Le64::new(seq.max(self.journal_seq.get()));
    }
}

/// Validated in place: its keys walked by offset - start.at() - and it
/// shortened - its count, and the reference made over, so it still reaches
/// all of it and nothing past. The bytes past stay what holds it's.
impl Bset<Unvalidated> {
    /// The key at byte @at, if all of it is in the bset: Overrun if it runs
    /// past it, Short if its u64s are 0.
    pub fn key(&self, at: usize) -> Result<&BkeyP<Unvalidated>, VStructError> {
        BkeyP::from_bytes(self.start.as_bytes().get(at..).unwrap_or_default())
    }

    /// Its keys from byte @at on gone.
    pub fn truncate(&mut self, at: usize) -> &mut Self {
        self.shrink(at)
    }

    /// The @bytes of keys at byte @at gone, the keys after moved down.
    pub fn remove(&mut self, at: usize, bytes: usize) -> &mut Self {
        let keys = self.start.as_bytes_mut();
        let len = keys.len();
        keys.copy_within(at + bytes.., at);
        self.shrink(len - bytes)
    }

    fn shrink(&mut self, keys_bytes: usize) -> &mut Self {
        let have = self.u64s() * 8;
        assert!(keys_bytes % 8 == 0 && keys_bytes <= have,
                "shrinking a bset of {have} bytes of keys to {keys_bytes}");

        let bytes = self.as_bytes_mut();
        cast_plain_mut::<Head<Bset>>(bytes).expect("a bset's header").set_u64s(keys_bytes / 8);
        from_bytes_mut(&mut bytes[..<Bset as Unsized>::TAIL + keys_bytes]).expect("a bset, shorter")
    }
}

#[bitfield(Le32)]
pub struct BsetFlags {
    #[bits(4)]  csum_type:  CsumType,

    big_endian:             bool,
    separate_whiteouts:     bool,
    __:                     u10,

    /* Sector offset within the btree node: */
    offset:                 u16,
}

#[unsized_vstruct(tail = keys: Bset, u64s = keys.u64s)]
#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct BtreeNodeFirstEntry {
    pub csum: Csum,
    pub magic: Le64,

    /* this flags field is encrypted, unlike bset->flags: */
    #[members]
    pub flags: BtreeNodeFirstEntryFlags,

    /* Closed interval: */
    pub min_key: DiskBpos,
    pub max_key: DiskBpos,
    pub _ptr: ExtentPtr, /* not used anymore */
    pub format: BkeyFormat,

    /* C's vstruct macros find u64s and _data on the node itself: */
    pub keys: Head<Bset>,
}

#[bitfield(Le64)]
pub struct BtreeNodeFirstEntryFlags {
    id_lo:                          u4,
    level:                          u4,
    new_extent_overwrite:           bool,
    id_hi:                          u16,
    /* 25-32 unused */
    __:                             u7,
    seq:                            u32,
}

/// The btree id, in two fields: id_hi is the bits it grew.
impl BtreeNodeFirstEntryHead {
    pub fn btree_id(&self) -> Btree {
        Btree(u32::from(self.id_lo()) | u32::from(self.id_hi()) << 4)
    }

    pub fn set_btree_id(&mut self, id: Btree) {
        self.set_id_lo(id.0 as u8 & 15);
        self.set_id_hi((id.0 >> 4).try_into().expect("a btree id fits its 20 bits"));
    }
}

#[unsized_vstruct(tail = keys: Bset, u64s = keys.u64s)]
#[repr(C, align(8))]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo)]
pub struct BtreeNodeEntry {
    pub csum: Csum,

    /* C's vstruct macros find u64s and _data on the entry itself: */
    pub keys: Head<Bset>,
}

#[cfg(test)]
mod tests;
