// SPDX-License-Identifier: GPL-2.0

//! POSIX ACLs at the VFS's entry points: its struct posix_acl, converted to
//! and from our entries - posix/acl.rs's - and its cache of them kept.

use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt};
use crate::errcode::{BchError, Errcode};
use crate::os::iattr::{ATTR_CTIME, ATTR_MODE};
use crate::os::posix_acl::{AclType, NewPosixAcl, PosixAcl};
use crate::posix::acl::{lookup, set_acl_trans};
use crate::posix::acl_format::AclEntry;
use crate::posix::inode;
use crate::posix::inode_info::InodeInfo;
use crate::posix::mode::umode_t;
use crate::snapshots::subvolume;
use crate::util::alloc::Vec;

#[cstruct_macros::incoherent]
impl PosixAcl {
    /// May unlock to allocate: a restart then.
    pub(crate) fn from_entries(t: &TransAttempt<'_, '_>, entries: &[AclEntry])
        -> Result<Option<Self>, BchError>
    {
        if entries.is_empty() {
            return Ok(None);
        }

        let mut acl = t.allocate_dropping_locks(|| {
            NewPosixAcl::alloc(entries.len() as u32).ok_or(BchError::from(Errcode::ENOMEM_acl))
        })?;
        for (i, e) in entries.iter().enumerate() {
            acl.set(i, e.vfs());
        }
        Ok(Some(acl.into()))
    }

    fn to_entries(&self, fs: &crate::fs::Fs) -> Result<Vec<AclEntry>, BchError> {
        let mut acl = Vec::with_capacity(self.count())?;
        for (tag, perm, id) in self.entries() {
            let e = AclEntry::new(tag, perm, id).map_err(|_| fs.err(Errcode::EINVAL_acl_bad_tag))?;
            acl.push_within_capacity(e).ok().expect("an entry past the ACL's count");
        }
        Ok(acl)
    }
}

/// ->get_inode_acl(): @v's ACL of @ty, None for none - and the VFS's cache
/// of it set.
pub fn get_acl(v: &InodeInfo, ty: AclType) -> Result<Option<PosixAcl>, BchError> {
    let fs = v.fs();
    let inode = &v.inode();
    let inum = v.inum();

    // The flag clear means there's no ACL xattr: skip the lookup, and have
    // the VFS cache that there's none
    if !inode.flag(ty.inode_flag()) {
        v.vfs().set_cached_acl(ty, None);
        return Ok(None);
    }

    let trans = crate::btree_trans!(fs);
    let acl = trans.lockrestart_do(|t| {
        let mut iter = BtreeIter::uninit(t.trans());
        match lookup(t, &mut iter, inode, inum, ty, BtreeIterFlags::empty())? {
            Some(acl) => PosixAcl::from_entries(t, &acl),
            None      => Ok(None),
        }
    })?;

    v.vfs().set_cached_acl(ty, acl.as_ref());
    Ok(acl)
}

/// ->set_acl(): @acl None removes it.
pub(crate) fn set_acl(v: &InodeInfo, acl: Option<&PosixAcl>, ty: AclType, mode: Option<umode_t>)
    -> Result<(), BchError>
{
    let fs = v.fs();
    let inum = v.inum();
    let entries = acl.map(|acl| acl.to_entries(fs)).transpose()?;

    let _lock = v.update_lock();

    let trans = crate::btree_trans!(fs);
    trans.lockrestart_do(|t| {
        subvolume::is_ro_trans(t, inum.subvol)?;

        let mut inode_iter = BtreeIter::uninit(t.trans());
        let mut inode = inode::peek(t, &mut inode_iter, inum, BtreeIterFlags::INTENT)?;

        set_acl_trans(t, inum, &mut inode, entries.as_deref(), ty)?;

        inode.bi_ctime = fs.current_time();
        if let Some(mode) = mode {
            inode.bi_mode = mode;
        }

        inode::write(t, &mut inode_iter, &mut inode)?;
        t.commit(None, CommitFlags::empty())?;

        v.update_after_write(t.trans(), &inode, ATTR_CTIME | ATTR_MODE);
        v.vfs().set_cached_acl(ty, acl);
        Ok(())
    })
}
