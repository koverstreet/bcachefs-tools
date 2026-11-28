// SPDX-License-Identifier: GPL-2.0

//! The kernel's allocation profiling by type: userspace has none.

#[derive(Clone, Copy)]
pub struct AllocTag;

impl AllocTag {
    #[inline(always)]
    pub fn of<T: ?Sized>() -> Self {
        AllocTag
    }
}
