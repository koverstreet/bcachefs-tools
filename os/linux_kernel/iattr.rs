// SPDX-License-Identifier: GPL-2.0

//! The VFS's struct iattr, for Rust: what a setattr asks to change, each
//! field Some where ia_valid has its ATTR_* bit. What reaches the filesystem
//! is a SetAttr, the owner mapped: Caller::set_attr().

use crate::c;
use crate::posix::mode::umode_t;

#[path = "../iattr.rs"]
mod common;
pub use common::*;

#[repr(transparent)]
pub struct Iattr(c::iattr);

impl Iattr {
    pub(in crate::os) fn raw_mut(&mut self) -> &mut c::iattr {
        &mut self.0
    }

    fn has(&self, attr: u32) -> bool {
        self.0.ia_valid & attr != 0
    }

    pub(in crate::os) fn size(&self) -> Option<u64> {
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

    pub(in crate::os) fn mode(&self) -> Option<umode_t> {
        self.has(ATTR_MODE).then_some(umode_t(self.0.ia_mode))
    }

    pub(in crate::os) fn atime(&self) -> Option<c::timespec64> {
        self.has(ATTR_ATIME).then_some(self.0.ia_atime)
    }

    pub(in crate::os) fn mtime(&self) -> Option<c::timespec64> {
        self.has(ATTR_MTIME).then_some(self.0.ia_mtime)
    }

    pub(in crate::os) fn ctime(&self) -> Option<c::timespec64> {
        self.has(ATTR_CTIME).then_some(self.0.ia_ctime)
    }
}
