// SPDX-License-Identifier: GPL-2.0

//! POSIX ACLs: their on-disk form, acl_format.rs's, read and written, and
//! what POSIX does with them - a new inode's from its directory's default
//! ACL, an access ACL's on chmod - over our own entries, in both builds. The
//! VFS's struct posix_acl is the kernel's entry points' alone, converted to
//! and from there.
//!
//! An entry is an AclEntry, a tagged_union! as long as its arm. A tag it
//! doesn't know is one there's no stepping past, so an ACL with one isn't an
//! ACL. An on-disk ACL is checked once, entries(), and read after.
//!
//! An inode records whether it has each kind (BCH_INODE_has_access_acl,
//! _has_default_acl), so that getting the ACL of an inode without one -
//! nearly every inode - needs no lookup.

use core::mem::size_of;

use crate::posix::inode_format::InodeFlags;
use crate::posix::mode::{umode_t, S_IRWXG, S_IRWXO, S_IRWXU, S_IRWXUGO};
use crate::posix::acl_format::{AclEntry, ACL_VERSION, AclEntryLong, AclHeader};
use crate::init::error::id;
use crate::os::posix_acl::AclType;
use crate::sb::errors::SbErrorId;
use crate::util::{vstructs::{cast_plain, plain_bytes, ArmSized, ArmWalkError, Validated}, Printbuf};
use crate::util::{alloc::Vec, errno::Errno, os_str::{OsStr, OsStrExt}};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::errcode::{BchError, Errcode, Found};
use crate::message;
use crate::posix::inode::InodeUnpacked;
use crate::posix::str_hash;
use crate::posix::xattr::{self, XattrType, Xattrs};
use crate::posix::xattr_format::Xattr;
use crate::snapshots::subvolume::SubvolInum;

impl AclEntry {
    /// From the VFS's (tag, perm, id) - @id only for ACL_USER and ACL_GROUP:
    /// Err(the tag) for a tag ACLs don't have. Read as a long entry, whose
    /// start a short one is.
    pub fn new(tag: u16, perm: u16, id: u32) -> Result<Self, u16> {
        let e = AclEntryLong { e_tag: tag.into(), e_perm: perm.into(), e_id: id.into() };
        Self::read(plain_bytes(&e)).map_err(|_| tag)
    }

    /// new()'s (tag, perm, id): the id 0 but for ACL_USER and ACL_GROUP.
    pub fn vfs(&self) -> (u16, u16, u32) {
        let id = match self {
            Self::user(e) | Self::group(e) => e.e_id.get(),
            _                              => 0,
        };
        (self.e_tag(), self.perm(), id)
    }

    pub fn perm(&self) -> u16 {
        self.head().e_perm.get()
    }

    pub fn set_perm(&mut self, perm: u16) {
        match self {
            Self::user(e) | Self::group(e) => e.e_perm = perm.into(),
            Self::user_obj(e) | Self::group_obj(e) | Self::mask(e) | Self::other(e) => e.e_perm = perm.into(),
        }
    }
}

/// Why an on-disk ACL isn't one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclError {
    Short(usize),
    Version(u32),
    /// Cut off, or of a tag ACLs don't have - at its byte offset in the value.
    Entry(ArmWalkError<u16>),
    NoGroup,
}

impl core::fmt::Display for AclError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Short(len)  => write!(f, "{len} bytes, too few for its header"),
            Self::Version(v)  => write!(f, "version {v}, not {ACL_VERSION}"),
            Self::Entry(err)  => write!(f, "{err}"),
            Self::NoGroup     => write!(f, "neither a mask nor a group_obj entry"),
        }
    }
}

/*
 * mode_p initially must contain the mode parameter to the open() / creat()
 * system calls. All permissions that are not granted by the acl are removed.
 * The permissions in the acl are changed to reflect the mode_p parameter.
 */
pub fn create_masq(entries: &mut [AclEntry], mode_p: &mut umode_t) -> Result<bool, AclError> {
    let mut mode = mode_p.0;
    let (mut group_obj, mut mask_obj) = (None, None);
    let mut not_equiv = false;

    for (i, pa) in entries.iter_mut().enumerate() {
        match *pa {
            AclEntry::user_obj(_) => {
                pa.set_perm(pa.perm() & ((mode >> 6) | !S_IRWXO.0));
                mode &= (pa.perm() << 6) | !S_IRWXU.0;
            }
            AclEntry::user(_) | AclEntry::group(_) => not_equiv = true,
            AclEntry::group_obj(_) => group_obj = Some(i),
            AclEntry::other(_) => {
                pa.set_perm(pa.perm() & (mode | !S_IRWXO.0));
                mode &= pa.perm() | !S_IRWXO.0;
            }
            AclEntry::mask(_) => {
                mask_obj = Some(i);
                not_equiv = true;
            }
        }
    }

    let pa = &mut entries[mask_obj.or(group_obj).ok_or(AclError::NoGroup)?];
    pa.set_perm(pa.perm() & ((mode >> 3) | !S_IRWXO.0));
    mode &= (pa.perm() << 3) | !S_IRWXG.0;

    *mode_p = umode_t((mode_p.0 & !S_IRWXUGO.0) | mode);
    Ok(not_equiv)
}

/*
 * Modify the ACL for the chmod syscall.
 */
pub fn chmod_masq(entries: &mut [AclEntry], mode: umode_t) -> Result<(), AclError> {
    let mode = mode.0;
    let (mut group_obj, mut mask_obj) = (None, None);

    for (i, pa) in entries.iter_mut().enumerate() {
        match *pa {
            AclEntry::user_obj(_) => pa.set_perm((mode & S_IRWXU.0) >> 6),
            AclEntry::user(_) | AclEntry::group(_) => {}
            AclEntry::group_obj(_) => group_obj = Some(i),
            AclEntry::mask(_) => mask_obj = Some(i),
            AclEntry::other(_) => pa.set_perm(mode & S_IRWXO.0),
        }
    }

    entries[mask_obj.or(group_obj).ok_or(AclError::NoGroup)?].set_perm((mode & S_IRWXG.0) >> 3);
    Ok(())
}

const HEADER_BYTES: usize = size_of::<AclHeader>();

/// Past the header: an error if the header isn't one.
fn entry_bytes(value: &[u8]) -> Result<&[u8], AclError> {
    let h = cast_plain::<AclHeader>(value).ok_or(AclError::Short(value.len()))?;
    if h.a_version.get() != ACL_VERSION {
        return Err(AclError::Version(h.a_version.get()));
    }
    Ok(&value[HEADER_BYTES..])
}

/// An entry that can't be read is an error, at its offset in the value, and
/// ends the walk.
fn walk(entries: &[u8]) -> impl Iterator<Item = Result<AclEntry, AclError>> + '_ {
    AclEntry::walk(entries)
        .map(|e| e.map_err(|e| AclError::Entry(ArmWalkError { at: HEADER_BYTES + e.at, ..e })))
}

/// Checked first: the right version, and every entry there of a tag ACLs
/// have.
pub fn entries(value: &[u8]) -> Result<impl Iterator<Item = AclEntry> + Clone + '_, AclError> {
    let entries = entry_bytes(value)?;
    walk(entries).try_for_each(|e| e.map(|_| ()))?;
    Ok(AclEntry::walk(entries).map(|e| e.expect("an entry checked above")))
}

/// Header included.
pub fn encoded_len(entries: impl Iterator<Item = AclEntry>) -> usize {
    HEADER_BYTES + entries.map(|e| e.bytes()).sum::<usize>()
}

/// @out must be encoded_len() long.
pub fn encode(entries: impl Iterator<Item = AclEntry>, out: &mut [u8]) {
    let h = AclHeader { a_version: ACL_VERSION.into() };
    out[..HEADER_BYTES].copy_from_slice(plain_bytes(&h));

    let mut rest = &mut out[HEADER_BYTES..];
    for e in entries {
        rest = e.write(rest);
    }
    assert!(rest.is_empty(), "encode() given a buffer encoded_len() didn't size");
}

/// The entries as far as they can be read; where they can't - or the header
/// isn't one - what's wrong, and where.
pub fn to_text(out: &mut Printbuf, value: &[u8]) {
    let mut entries = || -> Result<(), AclError> {
        for (i, e) in walk(entry_bytes(value)?).enumerate() {
            if i > 0 {
                write!(out, " ");
            }
            let e = e?;
            write!(out, "{}", e.name());
            match e {
                AclEntry::user(u)  => write!(out, " uid {}", u.e_id.get()),
                AclEntry::group(g) => write!(out, " gid {}", g.e_id.get()),
                _                  => {}
            }
            write!(out, " {:o}", e.head().e_perm.get());
        }
        Ok(())
    };

    if let Err(err) = entries() {
        write!(out, "(invalid acl: {err})");
    }
}

#[cstruct_macros::incoherent]
impl AclType {
    pub fn xattr_type(self) -> XattrType {
        match self {
            Self::Access  => XattrType::POSIX_ACL_ACCESS,
            Self::Default => XattrType::POSIX_ACL_DEFAULT,
        }
    }

    pub fn from_xattr_type(ty: XattrType) -> Option<Self> {
        Self::ALL.into_iter().find(|acl| acl.xattr_type() == ty)
    }

    pub fn inode_flag(self) -> InodeFlags {
        match self {
            Self::Access  => InodeFlags::has_access_acl,
            Self::Default => InodeFlags::has_default_acl,
        }
    }

    /// The fsck error for the inode's flag and its xattrs disagreeing.
    pub fn flag_wrong(self) -> SbErrorId {
        match self {
            Self::Access  => id::inode_has_access_acl_flag_wrong,
            Self::Default => id::inode_has_default_acl_flag_wrong,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Access  => "access",
            Self::Default => "default",
        }
    }
}

fn invalid(t: &TransAttempt<'_, '_>, err: AclError) -> BchError {
    t.fs().log().err(message!("invalid acl: {err}"));
    t.fs().err(Errcode::EINVAL_acl_from_disk)
}

fn collect(t: &TransAttempt<'_, '_>, entries: impl Iterator<Item = AclEntry> + Clone)
    -> Result<Vec<AclEntry>, BchError>
{
    let nr = entries.clone().count();
    let mut acl = t.allocate_dropping_locks(|| Ok(Vec::with_capacity(nr)?))?;
    for e in entries {
        acl.push_within_capacity(e).ok().expect("an entry past the ACL's count");
    }
    Ok(acl)
}

/// The xattr key storing ACL @entries, of @ty: E2BIG if it doesn't fit in a
/// key.
fn xattr_of<'a, 't>(t: &TransAttempt<'a, 't>, ty: AclType, entries: &[AclEntry])
    -> Result<TransBkey<'a, 't, Xattr<Validated>>, BchError>
{
    let mut k = xattr::new_key(t, ty.xattr_type(), b"", encoded_len(entries.iter().copied()))?
        .ok_or(BchError::from(Errno::E2BIG))?;
    encode(entries.iter().copied(), xattr::value_mut(&mut k));
    Ok(k)
}

/// Inode @inode's (@inum's) ACL of @ty, @iter pointed at its xattr - None if
/// it has none, or one with no entries. May unlock to allocate: a restart
/// then.
pub fn lookup<'a>(t: &TransAttempt<'a, '_>, iter: &mut BtreeIter<'a>,
                  inode: &InodeUnpacked, inum: SubvolInum, ty: AclType,
                  flags: BtreeIterFlags) -> Result<Option<Vec<AclEntry>>, BchError> {
    let Some(k) = xattr::lookup(t, iter, inode, inum, ty.xattr_type(), OsStr::from_bytes(b""), flags)
        .found()? else {
        return Ok(None);
    };
    let entries = entries(xattr::value(k)).map_err(|err| invalid(t, err))?;
    if entries.clone().next().is_none() {
        return Ok(None);
    }
    collect(t, entries).map(Some)
}

#[derive(Default)]
pub struct NewAcls {
    pub default: Option<Vec<AclEntry>>,
    pub access:  Option<Vec<AclEntry>>,
}

pub fn create_acls(t: &TransAttempt<'_, '_>, dir: SubvolInum, dir_u: &InodeUnpacked,
                   mode: &mut umode_t, umask: umode_t)
    -> Result<NewAcls, BchError>
{
    if mode.is_lnk() {
        return Ok(NewAcls::default());
    }

    // The flag clear means there's no ACL xattr
    let mut iter = BtreeIter::uninit(t.trans());
    let default = match dir_u.flag(AclType::Default.inode_flag()) {
        true  => lookup(t, &mut iter, dir_u, dir, AclType::Default, BtreeIterFlags::empty())?,
        false => None,
    };
    let Some(default) = default else {
        *mode &= !umask;
        return Ok(NewAcls::default());
    };

    let mut acl = collect(t, default.iter().copied())?;
    let not_equiv = create_masq(&mut acl, mode).map_err(|err| invalid(t, err))?;
    Ok(NewAcls { default: mode.is_dir().then_some(default), access: not_equiv.then_some(acl) })
}

/// Set inode @inum's ACL of @ty to @acl, or with None remove it, and its
/// flag saying it has one. @inode is the inode to write; a default ACL is
/// only for directories.
pub fn set_acl_trans(
    t:     &TransAttempt<'_, '_>,
    inum:  SubvolInum,
    inode: &mut InodeUnpacked,
    acl:   Option<&[AclEntry]>,
    ty:    AclType,
) -> Result<(), BchError> {
    let hash_info = str_hash::hash_info_init(t.fs(), inode)?;

    if ty == AclType::Default && !inode.bi_mode.is_dir() {
        return if acl.is_none() { Ok(()) } else { t.fs().throw(Errcode::EACCES_default_acl_not_dir) };
    }

    if let Some(acl) = acl {
        let k = xattr_of(t, ty, acl)?;
        str_hash::set::<Xattrs>(t, &hash_info, inum, k, str_hash::SetFlags::empty(),
                                UpdateTriggerFlags::empty())?;
        inode.set_flag(ty.inode_flag(), true);
    } else {
        let search = xattr::XattrKey { ty: ty.xattr_type(), name: OsStr::from_bytes(b"") };
        str_hash::delete::<Xattrs>(t, &hash_info, inum, &search).found()?;
        inode.set_flag(ty.inode_flag(), false);
    }
    Ok(())
}

/// Apply new mode @mode to inode @inum's access ACL, if it has one. The new
/// ACL, which the caller caches once this has committed.
pub fn acl_chmod(
    t:     &TransAttempt<'_, '_>,
    inum:  SubvolInum,
    inode: &InodeUnpacked,
    mode:  umode_t,
) -> Result<Option<Vec<AclEntry>>, BchError> {
    let mut iter = BtreeIter::uninit(t.trans());
    let Some(mut acl) = lookup(t, &mut iter, inode, inum, AclType::Access, BtreeIterFlags::INTENT)? else {
        return Ok(None);
    };
    chmod_masq(&mut acl, mode).map_err(|err| invalid(t, err))?;

    let mut new = xattr_of(t, AclType::Access, &acl)?;
    new.k_mut().p = iter.pos();
    t.update(&iter, new, UpdateTriggerFlags::empty())?;
    Ok(Some(acl))
}

#[cfg(kernel)]
pub use vfs::*;

/// struct posix_acl, and the VFS's entry points: kernel only.
#[cfg(kernel)]
mod vfs {
    use super::*;
    use crate::posix::mode::umode_t;
    use crate::btree::iter::CommitFlags;
    use crate::posix::inode;
    use crate::snapshots::subvolume;
    use crate::os::iattr::{ATTR_CTIME, ATTR_MODE};
    use crate::os::posix_acl::{NewPosixAcl, PosixAcl};
    use crate::posix::inode_info::InodeInfo;

    // ── To and from ours ─────────────────────────────────────────────────

    #[cstruct_macros::incoherent]
    impl PosixAcl {
        /// None for no entries. May unlock to allocate: a restart then.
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

        /// Its entries, ours: EINVAL for a tag ACLs don't have.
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
}
