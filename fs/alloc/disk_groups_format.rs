// SPDX-License-Identifier: GPL-2.0

use crate::types::{IntRepr, Le64};
use cstruct_macros::{bitfield, whole, MaybeZeroable, NoUninit, Plain, TypeInfo};
use pin_init::Zeroable;

pub const LABEL_SIZE: u32 = 32;

/// A device's disk label, as its member stores it: its disk group's index,
/// or none - in eight bits, the member's field.
pub type DiskLabel = crate::types::Biased<u32, u8>;

/// A target as it's stored, on disk and in the options: 0 for none, then a
/// device's index, then a disk group's (TARGET_DEV_START, TARGET_GROUP_START).
/// Ten bits - the narrowest field one is stored in. Decoded, it's a Target.
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Zeroable, NoUninit)]
pub struct TargetEncoded(u16);

crate::volatile_word!(TargetEncoded);

impl TargetEncoded {
    pub const BITS: u32 = 10;
    pub const NONE: Self = Self(0);

    pub const fn from_bits(v: u16) -> Self {
        Self(v)
    }

    pub const fn into_bits(self) -> u16 {
        self.0
    }
}

/// None past ten bits.
impl IntRepr for TargetEncoded {
    type Bits = u16;

    fn into_bits(self) -> u16 {
        self.0
    }

    fn try_from_bits(v: u16) -> Option<Self> {
        (v >> Self::BITS == 0).then_some(Self(v))
    }
}

impl core::fmt::Display for TargetEncoded {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct DiskGroupEntry {
    pub label: [u8; LABEL_SIZE as usize],
    pub flags0: DiskGroupFlags,
    pub flags1: Le64,
}

#[bitfield(Le64)]
pub struct DiskGroupFlags {
    deleted:                    bool,
    data_allowed:               u5,
    parent:                     u18,
    __:                         u40,
}

#[whole(tail = entries: [DiskGroupEntry])]
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldDiskGroups {
    pub entries: [DiskGroupEntry; 0],
}
