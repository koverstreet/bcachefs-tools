// SPDX-License-Identifier: GPL-2.0

//! A dentry's bcachefs side: our dentries are InodeInfo's, and what of them
//! is bcachefs's - inode options, xattr prefixes; the dentry itself is
//! os::dentry's.

use core::ffi::CStr;

use crate::posix::{inode::InodeUnpacked, xattr::XattrType};

use crate::posix::inode_info::InodeInfo;

/// Ours: a dentry of this filesystem, its inode an InodeInfo.
pub type Dentry<'a> = crate::os::dentry::Dentry<'a, InodeInfo>;

#[cstruct_macros::incoherent]
impl<'a> Dentry<'a> {
    /// The parent directory's inode - None at the root: what clearing an
    /// inode option on this one inherits from.
    pub fn parent_inode(&self) -> Option<InodeUnpacked> {
        self.with_parent_inode(|dir| dir.map(|dir| dir.inode()))
    }

    /// The prefix xattrs of @ty list under, here - None for a type that
    /// isn't listed, or that the caller may not see.
    pub fn xattr_list_prefix(&self, ty: XattrType) -> Option<&'static CStr> {
        crate::posix::xattr::list_prefix(ty, *self)
    }
}
