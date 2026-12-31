// SPDX-License-Identifier: GPL-2.0

use crate::format::MetadataVersion;
use crate::init::passes_format::RecoveryPassStables;
use crate::types::Le16;
use crate::util::vstructs::List;
use cstruct_macros::{counted, whole, MaybeZeroable, Plain, TypeInfo};
use zerocopy::byteorder::little_endian as le;

/*
 * Packed, recovery_passes at offset 2: a set of bytes, aligned to 1, not
 * Le64s, which Rust would pad for.
 */
#[counted(nr_errors)]
#[repr(C, align(2))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldDowngradeEntry {
    pub version: Le16<MetadataVersion>,
    pub recovery_passes: RecoveryPassStables,
    pub nr_errors: le::U16,
    pub errors: [le::U16; 0],
}

/* Each entry is 2 byte aligned and the section's length a multiple of 8, so up
 * to 6 bytes past the last are padding */
#[whole(sections(start: List<SbFieldDowngradeEntry<S>, S> to_end))]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldDowngrade {}
