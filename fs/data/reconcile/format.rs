// SPDX-License-Identifier: GPL-2.0

use crate::alloc::disk_groups_format::TargetEncoded;
use crate::data::compress::CompressionOptValue;
use crate::data::extents_format::ExtentEntryType;
use crate::format::CsumOpt;
use crate::opts::InodeOpts;
use crate::types::IntRepr;
use cstruct_macros::{bitfield, stable_enum};

/*
 * rebalance on disk data structures:
 *
 * extents will contain a ExtentReconcile if they have background
 * processing pending; additionally, indirect extents will always have a
 * ExtentReconcile if they had any io path options set on the inode, since
 * we don't (yet) have backpointers that would let us look up the "owning" inode
 * of an indirect extent to recover the io path options.
 *
 * We also have 4 btrees for keeping track of pending rebalance work:
 *
 * BTREE_ID_reconcile_scan:
 *   Inum 0:
 *     Holds "scan cookies", which are created on option change to indicate that
 *     new options need to be propagated to each extent; this happens before the
 *     actual data processing.
 *
 *     A scan cookie may be for the entire filesystem, a specific device, or a
 *     specific inode.
 *
 *   Inum 1:
 *     Btree nodes that need background processing cannot be tracked by the
 *     other rebalance btrees; instead they have backpointers
 *     (KEY_TYPE_backpointer) created here.
 *
 *     This has the added benefit that btree nodes will be processed before
 *     regular data, which is beneficial if e.g. we're recovering from data
 *     being degraded.
 *
 *  BTREE_ID_reconcile_work:
 *    The main "pending rebalance work" btree: it's a simple bitset btree where
 *    a set bit indicates that an an extent in BTREE_ID_extents or
 *    BTREE_ID_reflink needs to be processed.
 *
 *  BTREE_ID_reconcile_hipri:
 *    If ExtentReconcile.hipri is set, the extent will be tracked here
 *    instead of BTREE_ID_reconcile_work and processed ahead of extents in
 *    BTREE_ID_reconcile_work; this is so that we can evacuate failed devices
 *    before other work.
 *
 *  BTREE_ID_reconcile_pending:
 *    If we'd like to move an extent to a specific target, but can't because the
 *    target is full, we set ExtentReconcile.pending and switch to tracking
 *    it here; pending rebalance work is re-attempted on device resize, add, or
 *    label change.
 */

#[bitfield(u64)]
pub struct ExtentRebalanceV1 {
    #[bits(6, default = ExtentEntryType::rebalance_v1,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_:                   ExtentEntryType,
    unused:                            u3,

    promote_target_from_inode:         u1,
    erasure_code_from_inode:           u1,
    data_checksum_from_inode:          u1,
    background_compression_from_inode: u1,
    data_replicas_from_inode:          u1,
    background_target_from_inode:      u1,

    #[bits(16)] promote_target:        TargetEncoded,
    erasure_code:                      u1,
    #[bits(4)] data_checksum:          CsumOpt,
    data_replicas:                     u4,
    #[bits(8)] background_compression: CompressionOptValue,
    #[bits(16)] background_target:     TargetEncoded,
}

#[bitfield(u64)]
pub struct ExtentReconcile {
    #[bits(8, default = ExtentEntryType::reconcile,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_:                   ExtentEntryType,
    unused:                            u2,
    ptrs_moving:                       u5,
    hipri:                             u1,
    pending:                           u1,
    #[bits(5)]
    need_rb:                           ReconcileOpts,

    data_replicas_from_inode:          u1,
    data_checksum_from_inode:          u1,
    erasure_code_from_inode:           u1,
    background_compression_from_inode: u1,
    background_target_from_inode:      u1,
    promote_target_from_inode:         u1,

    #[bits(3)] data_replicas:          u8,
    #[bits(4)] data_checksum:          CsumOpt,
    erasure_code:                      u1,
    #[bits(8)] background_compression: CompressionOptValue,
    #[bits(10)] background_target:     TargetEncoded,
    #[bits(10)] promote_target:        TargetEncoded,
}

#[bitfield(u64)]
pub struct ExtentReconcileBp {
    #[bits(9, default = ExtentEntryType::reconcile_bp,
           from = ExtentEntryType::from_one_hot, into = ExtentEntryType::one_hot)]
    pub(self) type_: ExtentEntryType,
    idx:   u55,
}

#[stable_enum(open)]
/* subset of BCH_INODE_OPTS */
#[mask(ReconcileOpts: u8)]
#[repr(u32)]
pub enum ReconcileOpt {
    data_replicas,
    data_checksum,
    erasure_code,
    background_compression,
    background_target,
    promote_target,
}

/// @v as a field of @bits holds it, an @F: its integer cut to them, as C's
/// bitfield assignment cuts it.
fn truncated<T: IntRepr, F: IntRepr>(v: T, bits: usize) -> F
    where T::Bits: Into<u64>, F::Bits: TryFrom<u64>
{
    let v = v.into_bits().into() & ((1u64 << bits) - 1);
    F::Bits::try_from(v).ok().and_then(F::try_from_bits).expect("masked to its field")
}

impl ExtentReconcile {
    /// An entry with @opts' reconcile options, and whether the inode set
    /// each: io_opts_to_reconcile_opts(). Truncated to the entry's fields,
    /// as C's bitfield assignments truncate.
    pub fn from_io_opts(opts: &InodeOpts) -> Self {
        let mut r = Self::new();
        macro_rules! opts {
            ($(($name:tt, $nr:expr)),* $(,)?) => { crate::paste! { $(
                r.[<set_ $name>](truncated(opts.$name, Self::[<$name:upper _BITS>]));
                r.[<set_ $name _from_inode>](opts.[<$name _from_inode>]().into());
            )* } };
        }
        ReconcileOpt_arms!(opts);
        r
    }

    /// Each of @opts' reconcile options too big for its field - what
    /// from_io_opts() truncates - as (name, value).
    pub fn too_big(opts: &InodeOpts) -> impl Iterator<Item = (&'static str, u64)> {
        macro_rules! opts {
            ($(($name:tt, $nr:expr)),* $(,)?) => { crate::paste! { [$(
                (stringify!($name), opts.$name.into_bits().into(), Self::[<$name:upper _BITS>]),
            )*] } };
        }
        ReconcileOpt_arms!(opts).into_iter()
            .filter(|&(_, v, bits)| v >> bits != 0)
            .map(|(name, v, _)| (name, v))
    }

    /// Pointer @i - by index among the key's pointers - marked moving; past
    /// ptrs_moving's bits it isn't tracked, as C's |= of the bit truncates.
    pub fn set_ptr_moving(&mut self, i: usize) {
        if i < Self::PTRS_MOVING_BITS {
            self.update_ptrs_moving(|m| m | 1 << i);
        }
    }
}

#[stable_enum(open)]
#[repr(u32)]
#[mask(ReconcileTypes: u8)]
pub enum ReconcileType {
    replicas = 0,
    checksum = 1,
    erasure_code = 2,
    compression = 3,
    target = 4,
    high_priority = 5,
    pending = 6,
    stripes = 7,
}

impl ReconcileOpt {
    /// The reconcile_work accounting a key needing this counts toward: none
    /// for promote_target, which need_rb has no bit for.
    pub fn work_type(self) -> Option<ReconcileType> {
        use ReconcileType as t;
        Some(match self {
            Self::data_replicas          => t::replicas,
            Self::data_checksum          => t::checksum,
            Self::erasure_code           => t::erasure_code,
            Self::background_compression => t::compression,
            Self::background_target      => t::target,
            _                            => return None,
        })
    }
}

#[stable_enum(open)]
#[repr(u32)]
pub enum ReconcileWorkId {
    none,
    hipri,
    normal,
    pending,
}

#[allow(non_upper_case_globals)]
pub const RECONCILE_SCAN_COOKIE_device: u32 = 32;
#[allow(non_upper_case_globals)]
pub const RECONCILE_SCAN_COOKIE_stripes: u32 = 3;
#[allow(non_upper_case_globals)]
pub const RECONCILE_SCAN_COOKIE_pending: u32 = 2;
#[allow(non_upper_case_globals)]
pub const RECONCILE_SCAN_COOKIE_metadata: u32 = 1;
#[allow(non_upper_case_globals)]
pub const RECONCILE_SCAN_COOKIE_fs: u32 = 0;
