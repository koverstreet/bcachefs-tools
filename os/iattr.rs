// SPDX-License-Identifier: GPL-2.0

use crate::c;
use crate::posix::mode::umode_t;

/// <linux/fs.h>'s ATTR_*: an iattr's ia_valid, and update_after_write()'s
/// @fields.
pub const ATTR_MODE:  u32 = 1 << 0;
pub const ATTR_UID:   u32 = 1 << 1;
pub const ATTR_GID:   u32 = 1 << 2;
pub const ATTR_SIZE:  u32 = 1 << 3;
pub const ATTR_ATIME: u32 = 1 << 4;
pub const ATTR_MTIME: u32 = 1 << 5;
pub const ATTR_CTIME: u32 = 1 << 6;

/// The owner as stored, already mapped.
#[derive(Clone, Copy, Default)]
pub struct SetAttr {
    pub uid:   Option<u32>,
    pub gid:   Option<u32>,
    pub size:  Option<u64>,
    pub mode:  Option<umode_t>,
    pub atime: Option<c::timespec64>,
    pub mtime: Option<c::timespec64>,
    pub ctime: Option<c::timespec64>,
}

impl SetAttr {
    pub fn fields(&self) -> u32 {
        [(self.mode.is_some(),  ATTR_MODE),
         (self.uid.is_some(),   ATTR_UID),
         (self.gid.is_some(),   ATTR_GID),
         (self.size.is_some(),  ATTR_SIZE),
         (self.atime.is_some(), ATTR_ATIME),
         (self.mtime.is_some(), ATTR_MTIME),
         (self.ctime.is_some(), ATTR_CTIME)]
            .into_iter().filter(|f| f.0).fold(0, |m, f| m | f.1)
    }
}
