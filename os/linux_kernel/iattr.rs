// SPDX-License-Identifier: GPL-2.0

//! The VFS's struct iattr, for Rust: what a setattr asks to change, each
//! field Some where ia_valid has its ATTR_* bit.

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

#[repr(transparent)]
pub struct Iattr(c::iattr);

/// A setattr's new owner, as stored: already mapped.
#[derive(Clone, Copy)]
pub struct Chown {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

impl Iattr {
    pub(in crate::os) fn raw_mut(&mut self) -> &mut c::iattr {
        &mut self.0
    }

    /// ia_valid: the ATTR_* to change.
    pub fn valid(&self) -> u32 {
        self.0.ia_valid
    }

    fn has(&self, attr: u32) -> bool {
        self.valid() & attr != 0
    }

    pub fn size(&self) -> Option<u64> {
        self.has(ATTR_SIZE).then_some(self.0.ia_size as u64)
    }

    pub(in crate::os) fn vfsuid(&self) -> Option<c::vfsuid_t> {
        // SAFETY: either arm of the union is an id, any value of which is one
        self.has(ATTR_UID).then(|| unsafe { *self.0.__bindgen_anon_1.ia_vfsuid.as_ref() })
    }

    pub(in crate::os) fn vfsgid(&self) -> Option<c::vfsgid_t> {
        // SAFETY: as vfsuid()
        self.has(ATTR_GID).then(|| unsafe { *self.0.__bindgen_anon_2.ia_vfsgid.as_ref() })
    }

    pub fn mode(&self) -> Option<umode_t> {
        self.has(ATTR_MODE).then_some(umode_t(self.0.ia_mode))
    }

    pub(in crate::os) fn set_mode(&mut self, mode: umode_t) {
        self.0.ia_mode = mode.0;
        self.0.ia_valid |= ATTR_MODE;
    }

    pub fn atime(&self) -> Option<c::timespec64> {
        self.has(ATTR_ATIME).then_some(self.0.ia_atime)
    }

    pub fn mtime(&self) -> Option<c::timespec64> {
        self.has(ATTR_MTIME).then_some(self.0.ia_mtime)
    }

    pub fn ctime(&self) -> Option<c::timespec64> {
        self.has(ATTR_CTIME).then_some(self.0.ia_ctime)
    }

    pub fn default_mtime_ctime(&mut self, now: c::timespec64) {
        if !self.has(ATTR_MTIME) {
            self.0.ia_mtime = now;
        }
        if !self.has(ATTR_CTIME) {
            self.0.ia_ctime = now;
        }
        self.0.ia_valid |= ATTR_MTIME | ATTR_CTIME;
    }

    pub fn clear_size(&mut self) {
        self.0.ia_valid &= !ATTR_SIZE;
    }
}
