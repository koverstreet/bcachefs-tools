// SPDX-License-Identifier: GPL-2.0

use cstruct_macros::{whole, MaybeZeroable, Plain, TypeInfo};

#[whole(sections(d: [u8] to_end))]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SbFieldExtentTypeU64s {}
