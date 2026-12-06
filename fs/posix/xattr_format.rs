// SPDX-License-Identifier: GPL-2.0

#![allow(non_camel_case_types)]

use crate::format::Val;
use crate::types::Le16;
use cstruct_macros::{stable_enum, whole, MaybeZeroable, TypeInfo};

/* An xattr's type - its namespace; Xattr.x_type: */
#[stable_enum(open)]
#[repr(u32)]
pub enum XattrType {
    USER              = 0,
    POSIX_ACL_ACCESS  = 1,
    POSIX_ACL_DEFAULT = 2,
    TRUSTED           = 3,
    SECURITY          = 4,
}

#[sum_refinements::summand]
#[whole(tail = x_name_and_value: [u8], bkey)]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
pub struct Xattr {
    pub v: Val,
    pub x_type: u8,
    pub x_name_len: u8,
    pub x_val_len: Le16,
    /*
     * x_name contains the name and value counted by
     * x_name_len + x_val_len. The introduction of
     * __counted_by(x_name_len) previously caused a false positive
     * detection of an out of bounds write.
     */
    pub x_name_and_value: [u8; 0],
}
