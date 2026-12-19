// SPDX-License-Identifier: GPL-2.0

//! The VFS's struct super_block, for Rust: the filesystem's, once it's
//! mounted - Fs::vfs_super(), or an inode's, IsInode::sb(). A SuperBlock is
//! always one of ours: its s_fs_info is its Fs, set before it has an inode
//! and live until the last is evicted.
//!
//! Its operations, os::super_block's SuperOps, are Fs's: SUPER_OPS is the
//! table mount (vfs/fs_type.rs) sets s_op to.


use crate::c;
use crate::format::BCACHEFS_STATFS_MAGIC;
use crate::opts::{OptFlags, OptShowFlags};
use crate::errcode::{BchError, Errcode};
use crate::fs::{Fs, FsFlag};
use crate::locking::Guard as _;
use crate::prt;
use crate::debug::trace::events;
use crate::os::{kernel::uuid_to_fsid, seq_file::SeqFile, time::{Instant, Monotonic}};
use crate::util::{Printbuf, rcu::read_lock};
use cstruct_macros::vtable;

use super::dentry::Dentry;
use crate::posix::inode_info::InodeInfo;
use crate::os::{super_block::{SuperOps, SuperVTable}, iattr::{ATTR_ATIME, ATTR_CTIME, ATTR_MTIME}};
use crate::types::CStatic;

/// One of ours: s_fs_info is its Fs. The type is os/linux_kernel/super_block.rs's.
pub type SuperBlock = crate::os::super_block::SuperBlock<Fs>;

impl Fs {
    /// The VFS superblock it's mounted as: None while it isn't.
    pub fn vfs_super(&self) -> Option<&SuperBlock> {
        self.vfs_sb.as_ref().map(|sb| &**sb)
    }
}

#[cstruct_macros::incoherent]
impl SuperBlock {
    pub fn fs(&self) -> &Fs {
        self.data()
    }
}

// ── The operations ───────────────────────────────────────────────────────

#[vtable]
impl SuperOps for Fs {
    type Error = BchError;
    type Inode = InodeInfo;

    fn write_inode(&self, inode: &InodeInfo, _wbc: *mut c::writeback_control) -> Result<(), BchError> {
        inode.update_lock().write_inode(ATTR_ATIME | ATTR_MTIME | ATTR_CTIME, |_, _| Ok(()))
    }

    fn evict_inode(&self, inode: &InodeInfo) {
        inode.evict()
    }

    fn sync_fs(&self, _sb: &SuperBlock, wait: i32) -> Result<(), BchError> {
        let start = Instant::<Monotonic>::now();
        let disabled = self.opts().journal_flush_disabled.get();

        let ret = if disabled {
            Ok(())
        } else if wait == 0 {
            self.journal.flush_async();
            Ok(())
        } else {
            self.journal_flush()
        };

        self.event_inc_trace(events::sync_fs, |out| {
            prt!(out, "journal_flush_disabled: {}\n", disabled as u32);
            prt!(out, "blocking: {}\n", wait);
            prt!(out, "duration: {}\n", start.elapsed());
        });
        ret
    }

    fn statfs(&self, dentry: Dentry<'_>, buf: &mut c::kstatfs) -> Result<(), BchError> {
        let s = self.statfs(&dentry.inode().io_opts());

        buf.f_type    = BCACHEFS_STATFS_MAGIC as _;
        buf.f_bsize   = s.bsize as _;
        buf.f_blocks  = s.blocks;
        buf.f_bfree   = s.bfree;
        buf.f_bavail  = s.bavail;
        buf.f_files   = s.files;
        buf.f_ffree   = s.ffree;
        buf.f_fsid    = uuid_to_fsid(&self.sb.user_uuid.each_ref().map(|b| b.get()));
        buf.f_namelen = s.namelen as _;
        Ok(())
    }

    fn show_devname(&self, m: &SeqFile, _root: Dentry<'_>) -> Result<(), BchError> {
        let sb = self.sb_lock();
        let rcu = read_lock();
        for (i, ca) in self.online_devs_rcu(&rcu).enumerate() {
            if i > 0 {
                m.write(b":");
            }
            m.write(sb.get_of(&ca.disk_sb).name().to_bytes());
        }
        Ok(())
    }

    fn show_options(&self, m: &SeqFile, _root: Dentry<'_>) -> Result<(), BchError> {
        let mut out = Printbuf::new();
        // No superblock: with the filesystem, every option's to_text reads it
        crate::opts::opts_to_text(&mut out, &self.opts().load(), Some(self), None, Some(&self.mount_opts.load_values()),
                                  OptFlags::mount, OptFlags::hidden,
                                  OptShowFlags::MOUNT_STYLE);
        if out.allocation_failure() {
            return Err(Errcode::ENOMEM_show_options.into());
        }
        m.write(b",");
        m.write(out.as_bytes());
        Ok(())
    }

    fn put_super(&self, _sb: &SuperBlock) {
        let _ = self.stop();
    }

    /// bcachefs doesn't integrate intwrite freeze protection, but the
    /// internal write references serve the same purpose: so this reuses the
    /// read-only transition for the quiesce. The caveat is there's no blocking
    /// tasks that want a write reference while the superblock is frozen. Fine
    /// for now; blocking support, or sb_start_intwrite() and friends, would
    /// close it.
    fn freeze_fs(&self, _sb: &SuperBlock) -> Result<(), BchError> {
        self.state_lock_write().read_only();
        Ok(())
    }

    fn unfreeze_fs(&self, _sb: &SuperBlock) -> Result<(), BchError> {
        if self.flags.get(FsFlag::emergency_ro) {
            return Ok(());
        }
        self.state_lock_write().read_write()
    }
}

pub(crate) static SUPER_OPS: CStatic<c::super_operations, Fs> = SuperVTable::<Fs>::STATIC;
