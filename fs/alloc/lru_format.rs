// SPDX-License-Identifier: GPL-2.0

#![allow(non_camel_case_types)]

use crate::format::Val;
use crate::types::Le64;
use cstruct_macros::{stable_enum, sized_val, MaybeZeroable, Plain, TypeInfo};

#[repr(C, align(8))]
#[sum_refinements::summand]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct Lru {
    pub v: Val,
    pub idx: Le64,
}

#[stable_enum(open)]
#[repr(u32)]
pub enum LruType {
    read = 0,
    fragmentation = 1,
    stripe_fragmentation = 2,
    stripe_reuse = 3,
}

/*
 * LRU id space: read LRUs and bucket fragmentation LRUs are per-device,
 * id = range base + device index:
 */
pub const LRU_READ_MAX: u32 = 1 << 13;
pub const LRU_BUCKET_FRAGMENTATION_START: u32 = 1 << 13;
pub const LRU_BUCKET_FRAGMENTATION_END: u32 = 2 << 13;

pub const LRU_STRIPE_FRAGMENTATION: u32 = (1 << 16) - 2;

/*
 * Stripe reuse: stripes by what a new stripe packed into them must match, then
 * by how many live data blocks they have - stripe.rs's reuse_lru_pos():
 */
pub const LRU_STRIPE_REUSE: u32 = (1 << 16) - 3;

/*
 * Obsolete: the single fs-wide bucket fragmentation lru, replaced by the
 * per-device fragmentation lrus in per_dev_fragmentation_lru; stale entries
 * are deleted by check_lrus:
 */
pub const LRU_BUCKET_FRAGMENTATION_OLD: u32 = (1 << 16) - 1;

pub const LRU_TIME_BITS: u32 = 48;
pub const LRU_TIME_MAX: u64 = (1 << LRU_TIME_BITS) - 1;
