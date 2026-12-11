// SPDX-License-Identifier: GPL-2.0

//! The namespace operations as the kernel's VFS makes them: a directory's
//! inode ops, DirOps's InodeOps (inode_ops.rs) - InodeInfo's own
//! (posix/namei.rs), and the dentries' part: a link or create gives the
//! dentry its inode - and create, with the LSMs' labels for a new inode.

use core::ffi::CStr;

use crate::btree::iter::{CommitFlags, TransAttempt};
use crate::c;
use crate::errcode::{BchError, Errcode};
use crate::os::file::OpeningTmpfile;
use crate::os::inode_ops::InodeOps;
use crate::os::kernel::current_umask;
use crate::os::posix_acl::{AclType, PosixAcl};
use crate::os::security;
use crate::os::super_block::IsInode;
use crate::posix::{inode, namei, quota};
use crate::posix::dev::dev_t;
use crate::posix::inode::{InodeUnpacked, Owner};
use crate::posix::inode_info::{InodeInfo, InodeInfoFlag, InodeRef, ThisVfs, VfsCache};
use crate::posix::mode::{umode_t, S_IFDIR, S_IFLNK, S_IFREG, S_IRWXUGO};
use crate::posix::namei::{CreateFlags, DIR_ENTRIES_CHANGED};
use crate::posix::quota::{QuotaAcctMode, QuotaWarnings};
use crate::posix::str_hash;
use crate::posix::xattr::{self, XattrType};
use crate::snapshots::{format::Subvolume, subvolume::SubvolInum};
use cstruct_macros::vtable;

use super::dentry::Dentry;
use super::new_inode::NewInode;

impl InodeInfo {
    /// A new inode in this directory for @dentry, in the btree and the inode
    /// cache - linked, unless @flags has TMPFILE; a subvolume's root, a
    /// snapshot of @snapshot_src's subvolume, with SUBVOL and SNAPSHOT. The reference is ours, not yet the dentry's.
    pub(crate) fn create(&self, owner: Owner, dentry: Dentry<'_>, mode: umode_t,
                         rdev: dev_t, snapshot_src: SubvolInum, flags: CreateFlags)
        -> Result<InodeRef, BchError>
    {
        let fs = self.fs();
        let tmpfile = flags.contains(CreateFlags::TMPFILE);
        let name = (!tmpfile).then_some(dentry);
        // Without, the VFS has masked @mode itself
        let umask = (self.sb().flags() & c::SB_POSIXACL != 0).then(current_umask);

        // preallocate vfs inode before btree transaction, so that nothing can
        // fail after the transaction succeeds:
        let mut inode = ThisVfs::alloc(fs, crate::util::alloc::flags::NOIO).ok_or_else(|| fs.err(Errcode::ENOMEM_new_inode))?;
        // so that inserting it, which can't fail, rarely has to allocate
        fs.inode_cache.make_room();

        let mut inode_u = InodeUnpacked::default();
        inode::init_early(fs, &mut inode_u);

        // ei->update_lock must be taken before our transaction:
        let dir_lock = (!tmpfile).then(|| self.update_lock());
        let trans = crate::btree_trans!(fs);
        let mut held = None;
        let mut dir_u = InodeUnpacked::default();
        let mut subvol = Subvolume::default();
        let mut cached_acls = None;

        // Quotas count only master subvolume inodes; a new subvolume's root is
        // in a new snapshot tree, and is its master unless it's a snapshot:
        let quota = if flags.contains(CreateFlags::SUBVOL) {
            !flags.contains(CreateFlags::SNAPSHOT)
        } else {
            !self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT)
        };

        let inum = trans.lockrestart_do(|t| {
            let acls = namei::create_trans(t, self.inum(), &mut dir_u, &mut inode_u, &mut subvol,
                                           name.map(|d| d.name()), owner, mode, rdev,
                                           umask, snapshot_src, flags)?;
            let qid = quota::qid(&inode_u);
            if quota {
                quota::acct(fs, qid, quota::Q_INO, 1, QuotaAcctMode::PREALLOC, &mut QuotaWarnings::new(fs))?;
            }

            let inum = SubvolInum {
                subvol: if inode_u.bi_subvol != 0 { inode_u.bi_subvol } else { self.inum().subvol },
                inum:   inode_u.bi_inum,
            };

            let ret = (|| {
                // Before the commit publishes the key. Only a tmpfile needs it:
                // every other create commits with a dirent and nlink 1, which
                // check_inode() doesn't touch.
                if tmpfile {
                    drop(held.take());
                    held = Some(fs.inode_cache.hold(fs, inum)?);
                }
                if let Some(acls) = &acls {
                    let cached = |acl: Option<&[_]>| acl.map_or(Ok(None), |acl| PosixAcl::from_entries(t, acl));
                    cached_acls = Some([(AclType::Default, cached(acls.default.as_deref())?),
                                        (AclType::Access,  cached(acls.access.as_deref())?)]);
                }
                init_security(t, self, &mut inode, name.map(|d| d.qstr()), inum, &inode_u, flags)?;
                t.commit(None, CommitFlags::empty())
            })();
            if ret.is_err() && quota {
                let _ = quota::acct(fs, qid, quota::Q_INO, -1, QuotaAcctMode::WARN, &mut QuotaWarnings::new(fs));
            }
            ret.map(|()| inum)
        })?;

        if !tmpfile {
            self.update_after_write(&trans, &dir_u, DIR_ENTRIES_CHANGED);
        }
        drop(dir_lock);

        ThisVfs::init(&mut inode, &trans, inum, &inode_u, &subvol);

        // Before it's in the cache, where a set_acl() could get to it first
        for (ty, acl) in cached_acls.into_iter().flatten() {
            inode.v.set_cached_acl(ty, acl.as_ref());
        }

        // we must insert the new inode into the inode cache before dropping
        // the transaction and its locks, else we could race with another
        // thread pulling the inode in and modifying it:
        //
        // also, inserting without passing in the transaction is sketchy - if
        // we could ever end up waiting on an inode being freed, we'd risk
        // deadlock.
        //
        // But that shouldn't be possible, since we still have the inode locked
        // that we just created, and we _really_ can't take a transaction
        // restart here.
        Ok(fs.inode_cache.insert_nofail(inode))
    }
}

/// The LSMs' xattrs for a new @inode in @dir.
fn init_security(t: &TransAttempt<'_, '_>, dir: &InodeInfo, inode: &mut NewInode, name: Option<&c::qstr>,
                 inum: SubvolInum, inode_u: &InodeUnpacked, flags: CreateFlags) -> Result<(), BchError> {
    // A snapshot create doesn't create an inode: create_trans() looks up the
    // source subvolume's root and reuses it at the new snapshot ID, so the
    // source's security xattr is already visible there through snapshot
    // ancestry. Handing that inode to the LSM would have it compute a fresh
    // label and write it with XATTR_CREATE, which finds the inherited key and
    // fails the whole snapshot with EEXIST_str_hash_set.
    //
    // A snapshot inherits the source's label, which is also the semantics we
    // want - the new root is the same inode, not a new object to be labelled
    // from the calling task. create_trans() skips the ACLs for a snapshot for
    // the same reason; ACLs are xattrs too.
    //
    // The in-core label still gets set: the new subvolume root is
    // instantiated after commit, and the LSM's d_instantiate hook reads it
    // back off the inherited xattr.
    if flags.contains(CreateFlags::SNAPSHOT) {
        return Ok(());
    }

    // The LSM computes the new label from the task, the dir, and the new
    // inode's mode; the vfs inode isn't initialized until after commit
    // (NewInode::init()), so give it just enough identity here:
    inode.v.set_mode(inode_u.bi_mode);
    inode.v.set_uid(inode_u.bi_uid);
    inode.v.set_gid(inode_u.bi_gid);

    let hash = str_hash::hash_info_init(t.fs(), inode_u)?;
    security::inode_init_security(&inode.v, &dir.v, name, |name, value| {
        xattr::set_key(t, inum, &hash, name, value, XattrType::SECURITY, xattr::XATTR_CREATE)
    })
}

impl InodeInfo {
    /// unlink(), of @dentry's inode and name. @deleting_subvol: it's a
    /// subvolume's root, the subvolume going.
    pub(super) fn unlink_dentry(&self, dentry: Dentry<'_>, deleting_subvol: bool) -> Result<(), BchError> {
        self.unlink(&dentry.inode(), dentry.name(), deleting_subvol)?;

        /*
         * d_invalidate() waits for other threads killing child dentries, and
         * evicting a deleted child takes btree locks: called with none of ours
         * held, as vfs_rmdir() does shrink_dcache_parent()
         */
        if self.vfs().flag(c::S_CASEFOLD) {
            dentry.invalidate();
        }
        Ok(())
    }
}

pub(crate) struct DirOps;

#[vtable]
impl InodeOps for DirOps {
    type Inode = InodeInfo;

    /// Any error is a negative dentry, as C had it - but a subvolume being
    /// deleted, which is ESTALE.
    fn lookup(dir: &InodeInfo, dentry: Dentry<'_>, _flags: u32) -> *mut c::dentry {
        let inode = match dir.lookup(dentry.name()) {
            Err(e) if e.matches(Errcode::ESTALE_subvolume_revoked) => return crate::os::ops::err_ptr_of(e),
            ret => ret.ok(),
        };

        // No negative dentries in a casefolded directory: one for "blAH" would
        // still say it isn't there once "BLAH" is created - until the VFS has a
        // way to invalidate them
        if inode.is_none() && dir.vfs().flag(c::S_CASEFOLD) {
            return core::ptr::null_mut();
        }
        if let Some(inode) = &inode {
            dentry.set_casefold_ops(inode.vfs());
        }
        dentry.splice_alias(inode)
    }

    fn create(owner: Owner, dir: &InodeInfo, dentry: Dentry<'_>, mode: umode_t,
              #[cfg(not(linux_ge = "7.3"))] _excl: bool) -> Result<(), BchError>
    {
        Self::mknod(owner, dir, dentry, mode | S_IFREG, dev_t::NONE)
    }

    fn link(old: Dentry<'_>, dir: &InodeInfo, dentry: Dentry<'_>) -> Result<(), BchError> {
        let inode = old.inode();
        inode.vfs().assert_locked();

        inode.link(dir, dentry.name())?;
        dentry.instantiate(inode.get());
        Ok(())
    }

    fn unlink(dir: &InodeInfo, dentry: Dentry<'_>) -> Result<(), BchError> {
        dir.unlink_dentry(dentry, false)
    }

    /// The inode made unlinked, its @target written and flushed, then linked
    /// - never a symlink with no target.
    fn symlink(owner: Owner, dir: &InodeInfo, dentry: Dentry<'_>, target: &CStr)
        -> Result<(), BchError>
    {
        let inode = dir.create(owner, dentry, S_IFLNK | S_IRWXUGO, dev_t::NONE,
                               Default::default(), CreateFlags::TMPFILE)?;
        inode.vfs().page_symlink(target)?;
        inode.vfs().write_and_wait()?;
        inode.link(dir, dentry.name())?;
        dentry.instantiate(inode);
        Ok(())
    }

    fn mkdir(owner: Owner, dir: &InodeInfo, dentry: Dentry<'_>, mode: umode_t)
        -> Result<(), BchError>
    {
        Self::mknod(owner, dir, dentry, mode | S_IFDIR, dev_t::NONE)
    }

    fn rmdir(dir: &InodeInfo, dentry: Dentry<'_>) -> Result<(), BchError> {
        dir.unlink_dentry(dentry, false)
    }

    fn mknod(owner: Owner, dir: &InodeInfo, dentry: Dentry<'_>, mode: umode_t,
             rdev: dev_t) -> Result<(), BchError>
    {
        let inode = dir.create(owner, dentry, mode, rdev, Default::default(), CreateFlags::empty())?;
        dentry.set_casefold_ops(inode.vfs());
        dentry.instantiate(inode);
        Ok(())
    }

    fn rename(src_dir: &InodeInfo, src_dentry: Dentry<'_>, dst_dir: &InodeInfo, dst_dentry: Dentry<'_>,
              flags: u32, whiteout: Option<Owner>) -> Result<(), BchError>
    {
        use crate::posix::dirent::RenameMode::*;

        let fs = src_dir.fs();
        let src_inode = src_dentry.inode();
        let dst_inode = dst_dentry.inode_opt();
        let mode = if flags & c::RENAME_EXCHANGE != 0 {
            BCH_RENAME_EXCHANGE
        } else if dst_inode.is_some() {
            BCH_RENAME_OVERWRITE
        } else {
            BCH_RENAME
        };

        if flags & !(c::RENAME_NOREPLACE | c::RENAME_EXCHANGE) != 0 {
            return fs.throw(Errcode::EINVAL_rename_bad_flags);
        }

        if mode == BCH_RENAME_OVERWRITE {
            src_inode.vfs().write_and_wait()?;
        }

        src_dir.rename(src_dentry.name(), &src_inode, dst_dir, dst_dentry.name(), dst_inode.as_deref(), mode, whiteout)
    }

    fn tmpfile(owner: Owner, dir: &InodeInfo, file: OpeningTmpfile<'_, InodeInfo>, mode: umode_t)
        -> Result<(), BchError>
    {
        let inode = dir.create(owner, file.dentry(), mode, dev_t::NONE, Default::default(), CreateFlags::TMPFILE)?;
        Ok(file.finish(inode)?)
    }
}
