// SPDX-License-Identifier: GPL-2.0

//! The VFS's dentry, for Rust's VFS entry points. A Dentry is one borrowed
//! for a VFS call, which holds a reference on it for as long as it runs:
//! that's 'a.
//!
//! d_parent changes under rename, and the old parent can go once it has; it's
//! read under d_lock, which rename takes to change it.
//!
//! A directory's dentry has the kernel's casefolding d_hash and d_compare as
//! its ops from when its inode is attached - d_alloc() runs before that, so
//! it can't choose them - but they're used only while DCACHE_OP_HASH and
//! DCACHE_OP_COMPARE are set, while the directory is casefolded: the RCU
//! lookup checks the parent's flag, so other directories keep the inline
//! compare. A change of casefolding changes only the flags - never the ops,
//! so a lockless reader never sees a flag without its op. The flags change
//! under d_lock, as a single write: d_wait_lookup() sets
//! DCACHE_LOOKUP_WAITERS under it, which an unlocked read-modify-write could
//! erase.

use core::marker::PhantomData;
use core::ptr::NonNull;

use crate::c;
use crate::util::errno::{Errno, errptr_to_result};
use crate::locking::{Locked, SpinLockIrq};
use crate::os::file::Any;
use crate::os::ops::{err_ptr_of, from_raw};
use crate::os::super_block::{IsInode, SuperBlock, SuperOps};
use crate::os::vfs_inode::{self, VfsInode};
use crate::util::os_str::{OsStr, OsStrExt};
use crate::util::refcount::{RefBorrow, RefGuard};

/*
 * C's struct qstr is an OsStr with no lifetime: qstr() and qstr_name()
 * convert at the boundary.
 */

/// @name as C's qstr, which points at it: for a C call, which mustn't keep
/// it.
pub fn qstr(name: &OsStr) -> c::qstr {
    let name = name.as_bytes();
    c::qstr {
        __bindgen_anon_1: c::qstr__bindgen_ty_1 {
            __bindgen_anon_1: c::qstr__bindgen_ty_1__bindgen_ty_1 {
                hash: 0,
                len:  name.len() as u32,
            },
        },
        name: name.as_ptr(),
    }
}

/// The name C's qstr @q points at.
///
/// # Safety
/// @q points at its len bytes, and they outlive 'a.
pub unsafe fn qstr_name<'a>(q: &c::qstr) -> &'a OsStr {
    let len = unsafe { q.__bindgen_anon_1.__bindgen_anon_1.len } as usize;
    let bytes = if len == 0 { &[] } else { unsafe { core::slice::from_raw_parts(q.name, len) } };
    OsStr::from_bytes(bytes)
}

#[cfg(CONFIG_UNICODE)]
// SAFETY, of the CStatic: immutable, its only parts that aren't Sync pointers
static CASEFOLD_OPS: crate::types::CStatic<c::dentry_operations> = unsafe {
    crate::types::CStatic::new(c::dentry_operations {
        d_hash:    Some(c::generic_ci_d_hash),
        d_compare: Some(c::generic_ci_d_compare),
        // zero is NULL, an op not implemented
        ..::pin_init::zeroed()
    })
};

/// A dentry whose inode, if it has one, is an I.
#[rustc_has_incoherent_inherent_impls]
pub struct Dentry<'a, I = Any> {
    raw:  *mut c::dentry,
    _ref: PhantomData<(&'a c::dentry, &'a I)>,
}

impl<I> Clone for Dentry<'_, I> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I> Copy for Dentry<'_, I> {}

from_raw! {
    /// An op's: on the filesystem whose inodes are I.
    Dentry<'a, I> [I: IsInode]         = *mut c::dentry => |r| Dentry::borrow_raw(r);
    /// get_link's, None in an RCU walk.
    Option<Dentry<'a, I>> [I: IsInode] = *mut c::dentry => |r| (!r.is_null()).then(|| Dentry::borrow_raw(r));
}

impl<'a, I> Dentry<'a, I> {
    /// # Safety
    /// @raw is a dentry the VFS holds a reference on, for 'a - its inode, if
    /// it has one, an I.
    pub unsafe fn borrow_raw(raw: *mut c::dentry) -> Self {
        Dentry { raw, _ref: PhantomData }
    }

    pub fn as_ptr(&self) -> *mut c::dentry {
        self.raw
    }

    /// As a dentry of @sb's, if it is one: its inode, if it has one, T's.
    pub fn on<T: SuperOps>(&self, sb: &SuperBlock<T>) -> Option<Dentry<'a, T::Inode>> {
        (unsafe { (*self.raw).d_sb } == sb.as_ptr()).then_some(Dentry { raw: self.raw, _ref: PhantomData })
    }

    /// Stable while its directory is locked, as the namespace operations
    /// hold it.
    pub fn name(&self) -> &'a OsStr {
        unsafe { qstr_name(self.qstr()) }
    }

    /// name(), as the VFS has it.
    pub fn qstr(&self) -> &'a c::qstr {
        unsafe {
            // 6.18 made d_name a const union member, __d_name its writable alias
            #[cfg(linux_ge = "6.18")]
            let name = &(*self.raw).__bindgen_anon_1.d_name;
            #[cfg(not(linux_ge = "6.18"))]
            let name = &(*self.raw).d_name;
            name
        }
    }

    /// Drop it, and what's cached under it.
    pub fn invalidate(&self) {
        unsafe { c::d_invalidate(self.raw) }
    }

    /// What's cached under it and unused dropped: shrink_dcache_parent().
    pub fn shrink_children(&self) {
        unsafe { c::shrink_dcache_parent(self.raw) }
    }

    pub(crate) fn d_lock(&self) -> &Locked<SpinLockIrq> {
        // SAFETY: referenced, so live; d_lock is a #define, d_lockref.lock, and
        // SpinLockIrq is the kernel's spinlock_t, in an Opaque
        Locked::from_c(unsafe {
            &*(&raw const (*self.raw).d_lockref.__bindgen_anon_1.__bindgen_anon_1.lock).cast::<SpinLockIrq>()
        })
    }

    /// Its inode, as the VFS has it - None for a negative dentry; stable as
    /// inode_opt()'s.
    fn vfs_inode_opt(&self) -> Option<&'a VfsInode> {
        unsafe { (*self.raw).d_inode.cast::<VfsInode>().as_ref() }
    }

    /// DCACHE_OP_HASH and DCACHE_OP_COMPARE, set while @inode is casefolded.
    /// d_lock held.
    #[cfg(CONFIG_UNICODE)]
    fn set_casefold_flags<S>(&self, inode: &VfsInode<S>) {
        let op = c::DCACHE_OP_HASH | c::DCACHE_OP_COMPARE;
        // SAFETY: referenced; d_flags is written under d_lock, which is held,
        // and read without it - READ_ONCE(), WRITE_ONCE()
        unsafe {
            let p = &raw mut (*self.raw).d_flags;
            let flags = core::ptr::read_volatile(p);
            core::ptr::write_volatile(p, if inode.flag(c::S_CASEFOLD) { flags | op } else { flags & !op });
        }
    }

    /// Casefolding was turned on or off on this directory: drop its cached
    /// children, whose names were folded the old way, and use its ops or
    /// not.
    pub fn casefold_changed(&self) {
        #[cfg(CONFIG_UNICODE)]
        if let Some(dir) = self.vfs_inode_opt().filter(|i| i.is_dir()) {
            self.shrink_children();
            let _d_lock = self.d_lock().lock();
            self.set_casefold_flags(dir);
        }
    }

    /// For a directory @inode, before it's this dentry's: the dentry ops that
    /// fold names, which it uses while @inode is casefolded.
    pub fn set_casefold_ops<S>(&self, inode: &VfsInode<S>) {
        #[cfg(CONFIG_UNICODE)]
        if inode.is_dir() {
            let _d_lock = self.d_lock().lock();
            // SAFETY: referenced; d_op is set under d_lock, before the flags
            // that have it used
            unsafe { (*self.raw).d_op = &*CASEFOLD_OPS };
            self.set_casefold_flags(inode);
        }
        #[cfg(not(CONFIG_UNICODE))]
        let _ = inode;
    }
}

impl<S, St> VfsInode<S, St> {
    pub fn casefold_changed(&self) {
        let Some(d) = NonNull::new(unsafe { c::d_find_alias(self.as_ptr()) }) else { return };
        unsafe { Dentry::<Any>::borrow_raw(d.as_ptr()) }.casefold_changed();
        unsafe { c::dput(d.as_ptr()) }
    }
}

impl<'a, I: IsInode> Dentry<'a, I> {
    pub fn inode(&self) -> RefBorrow<'a, I> {
        self.inode_opt().expect("the inode of a negative dentry")
    }

    pub fn inode_opt(&self) -> Option<RefBorrow<'a, I>> {
        // SAFETY: an I, as borrow_raw() was promised. A referenced positive
        // dentry stays positive - d_delete() only unhashes one with other
        // references - and a negative one stays negative while the call holds
        // its directory locked, as a namespace operation does
        unsafe { (*self.raw).d_inode.cast::<I>().as_ref().map(|i| RefBorrow::new(i)) }
    }

    /// @f, of the parent directory's inode - None at a root, its own parent:
    /// under d_lock, which holds the parent while it's read.
    pub fn with_parent_inode<R>(&self, f: impl FnOnce(Option<&I>) -> R) -> R {
        let _d_lock = self.d_lock().lock();

        let parent = unsafe { (*self.raw).d_parent };
        if parent == self.raw {
            return f(None);
        }
        // SAFETY: held by this dentry while d_lock is; a directory of the
        // same filesystem
        f(Some(unsafe { &*(*parent).d_inode.cast::<I>() }))
    }

    /// Give it @inode - None for a negative dentry - or give @inode's alias
    /// instead, for ->lookup to return: d_splice_alias(), which takes the
    /// reference, whatever it returns.
    pub fn splice_alias(self, inode: Option<RefGuard<I>>) -> *mut c::dentry {
        let inode = inode.map_or(core::ptr::null_mut(), vfs_inode::into_raw);
        unsafe { c::d_splice_alias(inode, self.raw) }
    }

    /// Make this negative dentry @inode's: d_instantiate(), which takes the
    /// reference.
    pub fn instantiate(&self, inode: RefGuard<I>) {
        unsafe { c::d_instantiate(self.raw, vfs_inode::into_raw(inode)) }
    }

    /// A dentry for @inode, connected or not, as exportfs wants one - its
    /// casefold ops set, for a directory: d_obtain_alias(), which takes the
    /// reference. An error, its errno, as an ERR_PTR.
    pub fn obtain_alias<E: Into<Errno>>(inode: Result<RefGuard<I>, E>) -> *mut c::dentry {
        let inode = match inode {
            Ok(inode) => vfs_inode::into_raw(inode),
            Err(e)    => return err_ptr_of(e),
        };
        let dentry = unsafe { c::d_obtain_alias(inode) };
        if errptr_to_result(NonNull::new(dentry).expect("a dentry, or an error")).is_ok() {
            // SAFETY: the dentry's, which holds the inode's reference
            unsafe { Dentry::<I>::borrow_raw(dentry).set_casefold_ops(&*inode.cast::<VfsInode>()) };
        }
        dentry
    }
}
