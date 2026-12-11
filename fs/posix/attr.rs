// SPDX-License-Identifier: GPL-2.0

//! setattr: an inode's attributes changed - all but a size change, whose
//! truncate is the caller's, first. Both builds': the kernel's ->setattr
//! (vfs/attr.rs), and FUSE's. The caller resolves a new owner and mode first:
//! they come as stored, in a SetAttr.
//!
//! The quota follows the owner: a chown is a quota transfer, made before the
//! transaction - it can fail, and then nothing changes - and undone if the
//! transaction fails.

use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags};
use crate::errcode::BchError;
use crate::os::iattr::SetAttr;
use crate::os::posix_acl::AclType;
use crate::posix::{acl, inode};
use crate::posix::inode::InodeUnpacked;
use crate::posix::inode_info::InodeInfo;
use crate::posix::quota::QuotaAcctMode;
use crate::posix::quota_format::{QuotaType, QuotaTypes};

impl InodeInfo {
    fn setattr_copy(&self, attr: &SetAttr, bi: &mut InodeUnpacked) {
        let fs = self.fs();

        if let Some(uid) = attr.uid {
            bi.bi_uid = uid;
        }
        if let Some(gid) = attr.gid {
            bi.bi_gid = gid;
        }

        if let Some(size) = attr.size {
            bi.bi_size = size;
        }

        for (ts, t) in [(attr.atime, &mut bi.bi_atime), (attr.mtime, &mut bi.bi_mtime),
                        (attr.ctime, &mut bi.bi_ctime)] {
            if let Some(ts) = ts {
                *t = fs.timespec_to_time(ts) as u64;
            }
        }

        if let Some(mode) = attr.mode {
            bi.bi_mode = mode;
        }
    }

    pub fn setattr_nonsize(&self, attr: &SetAttr) -> Result<(), BchError> {
        let lock = self.update_lock();
        let fs = self.fs();

        let old_qid = self.ei_quota.lock().ei_qid;
        let mut qid = old_qid;
        if let Some(uid) = attr.uid {
            qid.q[QuotaType::QTYP_USR] = uid;
        }
        if let Some(gid) = attr.gid {
            qid.q[QuotaType::QTYP_GRP] = gid;
        }

        lock.quota_transfer(qid, QuotaTypes::all(), QuotaAcctMode::PREALLOC)?;

        let trans = crate::btree_trans!(fs);
        let ret = trans.lockrestart_do(|t| {
            let mut iter = BtreeIter::uninit(t.trans());
            let mut bi = inode::peek_warn(t, &mut iter, self.inum(), BtreeIterFlags::INTENT,
                                          Some(crate::here!()))?;

            self.fold_times(&mut bi);
            self.setattr_copy(attr, &mut bi);

            let acl = match attr.mode {
                Some(_) => match acl::acl_chmod(t, self.inum(), &bi, bi.bi_mode)? {
                    Some(acl) => self.alloc_cached_acl(t, Some(&acl))?,
                    None      => None,
                },
                None => None,
            };

            inode::write(t, &mut iter, &mut bi)?;
            t.commit(None, CommitFlags::NO_ENOSPC)?;

            self.update_after_write(t.trans(), &bi, attr.fields());
            self.set_cached_acl(AclType::Access, acl);
            Ok(())
        });

        if ret.is_err() {
            /*
             * The btree commit failed, so the inode on disk still has the old
             * qid: without the transfer undone, the in-memory quota counts
             * diverge from what an inode scan would compute - generic/270
             * catches it. NOCHECK: it's a qid we just came from, which had
             * room.
             */
            let _ = lock.quota_transfer(old_qid, QuotaTypes::all(), QuotaAcctMode::NOCHECK);
        }
        ret
    }
}
