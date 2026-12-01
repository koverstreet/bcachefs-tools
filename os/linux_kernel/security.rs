// SPDX-License-Identifier: GPL-2.0

//! The LSMs' hooks a filesystem calls itself.

use core::ffi::{c_int, c_void};
use core::ptr;

use crate::c;
use crate::util::errno::{result_to_ret, ret_to_result_void, Errno};
use crate::os::vfs_inode::VfsInode;
use crate::util::ffi::bytes;
use crate::util::os_str::{cstr_name, OsStr};

/// The xattrs the LSMs label new @inode in @dir with - @name its name - each
/// a name and value to @set: security_inode_init_security(). @set's error is
/// returned as it was; C is handed its errno.
pub fn inode_init_security<S, St, E, F>(inode: &VfsInode<S, St>, dir: &VfsInode<S>, name: Option<&c::qstr>, set: F)
    -> Result<(), E>
where
    E: Into<Errno> + From<Errno> + Copy,
    F: FnMut(&OsStr, &[u8]) -> Result<(), E>,
{
    unsafe extern "C" fn initxattrs<E: Into<Errno> + Copy, F: FnMut(&OsStr, &[u8]) -> Result<(), E>>(
        _inode: *mut c::inode, xattrs: *const c::xattr, s: *mut c_void) -> c_int
    {
        let (set, err) = unsafe { &mut *s.cast::<(F, Option<E>)>() };
        // ended by one with no name
        let mut xattrs = (0..).map(|i| unsafe { &*xattrs.add(i) }).take_while(|x| !x.name.is_null());
        let ret = xattrs.try_for_each(|x| unsafe { set(cstr_name(x.name), bytes(x.value, x.value_len)) });
        *err = ret.err();
        result_to_ret(ret)
    }

    let mut s = (set, None);
    let ret = ret_to_result_void(unsafe {
        c::security_inode_init_security(inode.as_ptr(), dir.as_ptr(), name.map_or(ptr::null(), ptr::from_ref),
                                        Some(initxattrs::<E, F>), (&raw mut s).cast())
    });
    if let Some(e) = s.1 {
        return Err(e);
    }
    Ok(ret?)
}
