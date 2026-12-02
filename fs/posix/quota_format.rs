// SPDX-License-Identifier: GPL-2.0

#![allow(non_camel_case_types)]

use crate::format::Val;
use crate::types::{Le32, Le64};
use cstruct_macros::{bch_enum, whole, MaybeZeroable, Plain, TypeInfo, sized_val};

/* KEY_TYPE_quota: */
#[bch_enum(open)]
#[nr]
#[repr(u32)]
pub enum QuotaType {
    QTYP_USR = 0,
    QTYP_GRP = 1,
    QTYP_PRJ = 2,
}

#[bch_enum(open)]
#[nr]
#[repr(u32)]
pub enum QuotaCounter {
    Q_SPC = 0,
    Q_INO = 1,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct bch_quota_counter {
    pub hardlimit: Le64,
    pub softlimit: Le64,
}

#[repr(C, align(8))]
#[sum_refinements::summand]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Quota {
    pub v: Val,
    pub c: [bch_quota_counter; QuotaCounter::NR as usize],
}

/* BCH_SB_FIELD_quota: */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbQuotaCounter {
    pub timelimit: Le32,
    pub warnlimit: Le32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbQuotaType {
    pub flags: Le64,
    pub c: [SbQuotaCounter; QuotaCounter::NR as usize],
}

#[whole]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldQuota {
    pub q: [SbQuotaType; QuotaType::NR as usize],
}
