// SPDX-License-Identifier: GPL-2.0

//! Xattrs at the VFS's entry points: the handlers it dispatches through, and
//! their table - over posix/xattr.rs's get and set.

use core::ffi::CStr;

use crate::c;
use crate::errcode::BchError;
use crate::os::posix_acl::AclType;
use crate::os::xattr::{posix_acl_list_prefix, Handler, XattrHandler, XattrHandlers, XattrPrefix, XattrVTable};
use crate::posix::inode_info::InodeInfo;
use crate::posix::xattr::{bcachefs_get, bcachefs_set, stored_get, stored_set, XattrType,
                          OPT_EFFECTIVE_PREFIX, OPT_PREFIX};
use crate::types::CStatic;
use crate::util::os_str::{OsStr, OsStrExt};
use cstruct_macros::vtable;

use super::dentry::Dentry;

struct Stored<const TY: u32>;

type User     = Stored<{ XattrType::USER.0 }>;
type Trusted  = Stored<{ XattrType::TRUSTED.0 }>;
type Security = Stored<{ XattrType::SECURITY.0 }>;

impl XattrPrefix for User     { const PREFIX: &'static CStr = c"user."; }
impl XattrPrefix for Trusted  { const PREFIX: &'static CStr = c"trusted."; }
impl XattrPrefix for Security { const PREFIX: &'static CStr = c"security."; }

#[vtable]
impl<const TY: u32> XattrHandler for Stored<TY> where Self: XattrPrefix {
    type Inode = InodeInfo;

    fn list(_dentry: Dentry<'_>) -> bool {
        TY != XattrType::TRUSTED.0 || crate::os::kernel::capable(crate::os::kernel::Capability::SysAdmin)
    }

    fn get(inode: &InodeInfo, name: &CStr, buffer: Option<&mut [u8]>) -> Result<usize, BchError> {
        stored_get(inode, XattrType(TY), OsStr::from_bytes(name.to_bytes()), buffer)
    }

    fn set(_dentry: Dentry<'_>, inode: &InodeInfo, name: &CStr, value: Option<&[u8]>, flags: i32)
        -> Result<(), BchError>
    {
        stored_set(inode, XattrType(TY), OsStr::from_bytes(name.to_bytes()), value, flags)
    }
}

/// bcachefs.*: the inode's options, those set on it.
struct Bcachefs;

impl XattrPrefix for Bcachefs { const PREFIX: &'static CStr = OPT_PREFIX; }

#[vtable]
impl XattrHandler for Bcachefs {
    type Inode = InodeInfo;

    fn get(inode: &InodeInfo, name: &CStr, buffer: Option<&mut [u8]>) -> Result<usize, BchError> {
        bcachefs_get(inode, name.to_bytes(), buffer, false)
    }

    fn set(dentry: Dentry<'_>, inode: &InodeInfo, name: &CStr, value: Option<&[u8]>, _flags: i32)
        -> Result<(), BchError>
    {
        bcachefs_set(inode, name.to_bytes(), value, || Ok(dentry.parent_inode()))
    }
}

/// bcachefs_effective.*: the inode's options, inherited ones too.
struct BcachefsEffective;

impl XattrPrefix for BcachefsEffective { const PREFIX: &'static CStr = OPT_EFFECTIVE_PREFIX; }

#[vtable]
impl XattrHandler for BcachefsEffective {
    type Inode = InodeInfo;

    fn get(inode: &InodeInfo, name: &CStr, buffer: Option<&mut [u8]>) -> Result<usize, BchError> {
        bcachefs_get(inode, name.to_bytes(), buffer, true)
    }

    /// Nothing: xattrs in this namespace are inherited.
    fn set(_dentry: Dentry<'_>, _inode: &InodeInfo, _name: &CStr, _value: Option<&[u8]>, _flags: i32)
        -> Result<(), BchError>
    {
        Ok(())
    }
}

static USER_HANDLER: CStatic<c::xattr_handler, User> = XattrVTable::<User>::STATIC;
static TRUSTED_HANDLER: CStatic<c::xattr_handler, Trusted> = XattrVTable::<Trusted>::STATIC;
static SECURITY_HANDLER: CStatic<c::xattr_handler, Security> = XattrVTable::<Security>::STATIC;
static BCACHEFS_HANDLER: CStatic<c::xattr_handler, Bcachefs> = XattrVTable::<Bcachefs>::STATIC;
static BCACHEFS_EFFECTIVE_HANDLER: CStatic<c::xattr_handler, BcachefsEffective> = XattrVTable::<BcachefsEffective>::STATIC;

/// The VFS's: sb->s_xattr.
pub static XATTR_HANDLERS: XattrHandlers<InodeInfo, 5> = XattrHandlers::new([
    Handler::of(&USER_HANDLER),
    Handler::of(&TRUSTED_HANDLER),
    Handler::of(&SECURITY_HANDLER),
    Handler::of(&BCACHEFS_HANDLER),
    Handler::of(&BCACHEFS_EFFECTIVE_HANDLER),
]);

/// What an xattr of @ty lists under for @dentry's caller - None if it
/// doesn't: the handler's prefix, or its name for a POSIX ACL's.
pub fn list_prefix(ty: XattrType, dentry: Dentry<'_>) -> Option<&'static CStr> {
    match ty {
        XattrType::USER              => User::list(dentry).then_some(User::PREFIX),
        XattrType::POSIX_ACL_ACCESS  => posix_acl_list_prefix(AclType::Access, dentry),
        XattrType::POSIX_ACL_DEFAULT => posix_acl_list_prefix(AclType::Default, dentry),
        XattrType::TRUSTED           => Trusted::list(dentry).then_some(Trusted::PREFIX),
        XattrType::SECURITY          => Security::list(dentry).then_some(Security::PREFIX),
        _ => None,
    }
}
