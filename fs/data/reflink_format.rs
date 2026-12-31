// SPDX-License-Identifier: GPL-2.0

use crate::data::extents_format::{AnyExtentEntry, InlineDataCsum};
use crate::format::Val;
use crate::types::{Le32, Le64};
use crate::util::vstructs::List;
use cstruct_macros::{bitfield, whole, BitfieldMembers, MaybeZeroable, Plain, TypeInfo, sized_val};

#[repr(C, align(8))]
#[sum_refinements::summand(ExtentVal, AllocationVal, DataVal)]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct ReflinkP {
    pub v: Val,
    #[members]
    pub idx_flags: ReflinkPIdxFlags,
    /*
     * A reflink pointer might point to an indirect extent which is then
     * later split (by copygc or rebalance). If we only pointed to part of
     * the original indirect extent, and then one of the fragments is
     * outside the range we point to, we'd leak a refcount: so when creating
     * reflink pointers, we need to store pad values to remember the full
     * range we were taking a reference on.
     */
    pub front_pad: Le32,
    pub back_pad: Le32,
}

#[bitfield(Le64)]
pub struct ReflinkPIdxFlags {
    idx:                u56,
    error:              bool,
    may_update_options: bool,
    __:                 u6,
}

#[sum_refinements::summand(HasPtrs, HasPtrsEdit, HasPtrsMut, HasPtrsMutEdit, IndirectVal, IndirectValMut,
                           ExtentVal, AllocationVal, DataVal)]
#[whole(bkey, sections(start: List<AnyExtentEntry<S>, S> to_end))]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct ReflinkV {
    pub v: Val,
    pub refcount: Le64,
}

#[sum_refinements::summand(IndirectVal, IndirectValMut, InlineVal, InlineValMut, ExtentVal, AllocationVal,
                           DataVal)]
#[whole(bkey, sections(data: [u8] to_end))]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IndirectInlineData {
    pub v: Val,
    pub refcount: Le64,
}

#[sum_refinements::summand(IndirectVal, IndirectValMut, InlineVal, InlineValMut, ExtentVal, AllocationVal,
                           DataVal)]
#[whole(bkey, sections(data: [u8] to_end))]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IndirectInlineDataV2 {
    pub v: Val,
    pub refcount: Le64,
    pub csum: InlineDataCsum,
}
