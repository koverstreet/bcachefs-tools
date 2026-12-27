// SPDX-License-Identifier: GPL-2.0

use crate::types::Le64;
use cstruct_macros::{whole, MaybeZeroable, Plain, TypeInfo};

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct JournalSeqBlacklistEntry {
    pub start: Le64,
    pub end: Le64,
}

#[whole(sections(start: [JournalSeqBlacklistEntry] to_end))]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldJournalSeqBlacklist {}
