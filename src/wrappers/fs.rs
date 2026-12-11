// SPDX-License-Identifier: GPL-2.0
//! Userspace-only `Fs` methods.
//!
//! Filesystem open (device paths), buffered read/write over the userspace
//! data/io ops, accounting readout, device add, and create, link and unlink,
//! each its own transaction — all depend on std/alloc
//! or the userspace data/io wrappers. They can't be inherent methods on the
//! core `Fs` from this crate (orphan rule), so they're an extension trait;
//! callers `use crate::wrappers::fs::FsExt` to get the method syntax back.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use bcachefs_kernel::btree::iter::CommitFlags;
use bcachefs_kernel::format::Key;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::posix::{dev::dev_t, mode::umode_t, namei};
use bcachefs_kernel::posix::inode::{self, InodeUnpacked, Owner};
use bcachefs_kernel::snapshots::{format::Subvolume, subvolume::SubvolInum};
use bcachefs_kernel::errcode::BchError;
use bcachefs_kernel::fs::{Fs, OpenFs};
use bcachefs_kernel::util::Printbuf;

use crate::wrappers::io::{self, WriteResult};

/// Userspace extension methods on the core [`Fs`].
pub trait FsExt {
    fn open(devs: &[PathBuf], opts: OptsGiven) -> Result<OpenFs, BchError>;
    fn open_with_key(devs: &[PathBuf], opts: OptsGiven, user_key: Option<&Key>)
        -> Result<OpenFs, BchError>;
    fn write(&self, inum: u64, offset: u64, subvol: u32, replicas: u32, data: &[u8], new_i_size: u64)
        -> Result<WriteResult, BchError>;
    fn read(&self, inum: SubvolInum, offset: u64, inode: &InodeUnpacked, buf: &mut [u8])
        -> Result<(), BchError>;
    fn dev_add(&self, path: &str) -> Result<(), BchError>;

    /// @name made in @dir, by @owner: the new inode. @dir_u is @dir, as the
    /// create left it.
    fn create(&self, dir: SubvolInum, dir_u: &mut InodeUnpacked, name: &OsStr,
              owner: Owner, mode: umode_t, rdev: dev_t) -> Result<InodeUnpacked, BchError>;
    /// @name in @dir unlinked: its inode, as the unlink left it.
    fn unlink(&self, dir: SubvolInum, dir_u: &mut InodeUnpacked, name: &OsStr)
        -> Result<InodeUnpacked, BchError>;
    /// @inum linked into @dir as @name: its inode, as the link left it.
    fn link(&self, dir: SubvolInum, inum: SubvolInum, name: &OsStr) -> Result<InodeUnpacked, BchError>;
}

impl FsExt for Fs {
    fn open(devs: &[PathBuf], opts: OptsGiven) -> Result<OpenFs, BchError> {
        Self::open_with_key(devs, opts, None)
    }

    /// @user_key: the passphrase-derived key, for a passphrase-protected
    /// filesystem. Without it the open looks in the keyring, and failing
    /// that prompts for the passphrase on stdin itself (request_key()).
    fn open_with_key(devs: &[PathBuf], mut opts: OptsGiven, user_key: Option<&Key>)
        -> Result<OpenFs, BchError>
    {
        let devs: Vec<_> = devs
            .iter()
            .map(|i| CString::new(i.as_os_str().as_bytes()).unwrap())
            .collect();

        OpenFs::open(devs.iter().map(CString::as_c_str), &mut opts, user_key)
    }

    fn write(&self, inum: u64, offset: u64, subvol: u32, replicas: u32, data: &[u8], new_i_size: u64)
        -> Result<WriteResult, BchError>
    {
        io::write(self, inum, offset, subvol, replicas, data, new_i_size)
    }

    fn read(
        &self,
        inum: SubvolInum,
        offset: u64,
        inode: &InodeUnpacked,
        buf: &mut [u8],
    ) -> Result<(), BchError> {
        io::read(self, inum, offset, inode, buf)
    }


    fn dev_add(&self, path: &str) -> Result<(), BchError> {
        let path_cstr = CString::new(path).unwrap();
        let mut err = Printbuf::new();
        let ret = Fs::dev_add(self, &path_cstr, &mut err);
        if ret.is_err() {
            match err.as_str().trim_end() {
                ""  => eprintln!("error adding device {path}"),
                msg => eprintln!("error adding device {path}: {msg}"),
            }
        }
        ret
    }

    fn create(&self, dir: SubvolInum, dir_u: &mut InodeUnpacked, name: &OsStr,
              owner: Owner, mode: umode_t, rdev: dev_t) -> Result<InodeUnpacked, BchError> {
        let mut inode = InodeUnpacked::default();
        let mut subvol = Subvolume::default();
        inode::init_early(self, &mut inode);

        self.trans_commit_do(None, CommitFlags::empty(), |t| {
            namei::create_trans(t, dir, dir_u, &mut inode, &mut subvol, Some(name), owner, mode,
                                rdev, None, SubvolInum::default(), namei::CreateFlags::empty())?;
            Ok(())
        })?;
        Ok(inode)
    }

    fn unlink(&self, dir: SubvolInum, dir_u: &mut InodeUnpacked, name: &OsStr)
        -> Result<InodeUnpacked, BchError>
    {
        let mut inode = InodeUnpacked::default();
        self.trans_commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            namei::unlink_trans(t, dir, dir_u, SubvolInum::default(), &mut inode, name, false)
        })?;
        Ok(inode)
    }

    fn link(&self, dir: SubvolInum, inum: SubvolInum, name: &OsStr) -> Result<InodeUnpacked, BchError> {
        let (mut dir_u, mut inode) = Default::default();
        self.trans_commit_do(None, CommitFlags::empty(), |t| {
            namei::link_trans(t, dir, &mut dir_u, inum, &mut inode, name)
        })?;
        Ok(inode)
    }
}
