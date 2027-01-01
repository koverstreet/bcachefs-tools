// SPDX-License-Identifier: GPL-2.0

//! Xattrs: extended attributes - a hash table per inode in the xattrs btree,
//! keyed by type and name - and their VFS end: get, set and listxattr, and
//! the bcachefs.* namespace, which is inode options, both builds' - FUSE's
//! in userspace, and the kernel's through vfs/xattr.rs's handlers.
//!
//! POSIX ACLs are xattrs too - types POSIX_ACL_ACCESS and POSIX_ACL_DEFAULT,
//! with an empty name - and are acl.rs's.

use crate::btree::bkey::prelude::*;
pub use crate::posix::xattr_format::XattrType;
use core::ffi::CStr;
use core::mem::size_of;

use crate::posix::{acl, inode};
use crate::util::vstructs::Unsized;
use crate::bkey_fsck_err_on;
use crate::btree::bkey::{pos, BKEY_U64S, BkeyI, BkeySC, In, POS_MIN};
use crate::data_structures::dst_room::DstInit;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::types::Le16;
use crate::format::MetadataVersion;
use crate::locking::MemallocFlags;
use crate::opts::{self, OptChange, OptValue};
use crate::os::iattr::ATTR_CTIME;
use crate::posix::inode::InodeUnpacked;
use crate::posix::inode_format::{InodeFlags, InodeOptId};
use crate::posix::inode_opts::InodeOpt;
use crate::posix::inode_info::{InodeInfo, Vfs};
use crate::posix::xattr_format::{Xattr, XattrWhole};
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::errcode::{BchError, Errcode, Found};
use crate::fs::Fs;
use crate::init::error::BkeyValidate;
use crate::posix::str_hash::{self, HashTable, HashInfo};
use crate::util::{os_str::{OsStr, OsStrExt}, vstructs::{InPlace, Unvalidated, Validated}, Printbuf};
use crate::format::{Btree, Val};

/// setxattr() flags - <uapi/linux/xattr.h>:
pub const XATTR_CREATE:  i32 = 0x1;
pub const XATTR_REPLACE: i32 = 0x2;

// ── The hash table ───────────────────────────────────────────────────────

/// The xattrs btree, as a hash table.
pub struct Xattrs;

/// Keys are a type and a name.
impl HashTable for Xattrs {
    type Key<'k> = XattrKey<'k>;
    type Val = Xattr;

    const BTREE: Btree = Btree::xattrs;

    fn hash_key(info: &HashInfo<'_>, key: &XattrKey<'_>) -> u64 {
        hash(info, key.ty, key.name.as_bytes())
    }

    fn hash_bkey(info: &HashInfo<'_>, k: BkeySC<'_, Xattr<Validated>>) -> u64 {
        let (ty, name) = k.v().key();
        hash(info, ty, name)
    }

    fn matches(k: BkeySC<'_, Xattr<Validated>>, key: &XattrKey<'_>) -> bool {
        k.v().key() == (key.ty, key.name.as_bytes())
    }

    fn same_name(a: BkeySC<'_, Xattr<Validated>>, b: BkeySC<'_, Xattr<Validated>>) -> bool {
        a.v().key() == b.v().key()
    }
}

/// An xattr's hash under @info: its type, then its name.
fn hash(info: &HashInfo<'_>, ty: XattrType, name: &[u8]) -> u64 {
    str_hash::hash_parts(info, &[&[ty.0 as u8], name], false)
}

/// What an xattr lookup searches for.
pub struct XattrKey<'k> {
    pub ty:   XattrType,
    pub name: &'k OsStr,
}

// ── The value ────────────────────────────────────────────────────────────

/// Where the name starts - the value follows it.
const NAME_OFFSET: usize = <Xattr<Validated> as Unsized>::TAIL;

/// The u64s of value an xattr with these takes: as xattr_val_u64s().
pub fn val_u64s(name_len: usize, val_len: usize) -> usize {
    (NAME_OFFSET + name_len + val_len).div_ceil(size_of::<u64>())
}

/// The VFS's names for the types: a prefix, or for a POSIX ACL - whose
/// handler has a name, not a prefix - the whole name.
const TYPE_NAMES: [(&str, XattrType); 5] = [
    ("user.",                    XattrType::USER),
    ("trusted.",                 XattrType::TRUSTED),
    ("security.",                XattrType::SECURITY),
    ("system.posix_acl_access",  XattrType::POSIX_ACL_ACCESS),
    ("system.posix_acl_default", XattrType::POSIX_ACL_DEFAULT),
];

impl XattrType {
    pub fn is_acl(self) -> bool {
        matches!(self, Self::POSIX_ACL_ACCESS |
                       Self::POSIX_ACL_DEFAULT)
    }

    /// What its xattrs are listed under - not a POSIX ACL's, which have a name.
    pub fn prefix(self) -> Option<&'static str> {
        TYPE_NAMES.iter().find(|&&(_, ty)| ty == self && !self.is_acl()).map(|&(p, _)| p)
    }

    /// The type of xattr @name and the name it's stored under, past the
    /// prefix: as the VFS's xattr_resolve_name().
    pub fn from_name(name: &[u8]) -> Option<(Self, &[u8])> {
        TYPE_NAMES.iter().find_map(|&(p, ty)| Some((ty, name.strip_prefix(p.as_bytes())?)))
    }
}

/// An xattr's value, as C reads it: valid, its lengths within it.
impl<S: InPlace> Xattr<S> {
    pub fn ty(&self) -> XattrType {
        XattrType(self.x_type as u32)
    }
}

impl Xattr<Validated> {
    /// What it's hashed and looked up by.
    fn key(&self) -> (XattrType, &[u8]) {
        (self.ty(), self.name())
    }
}

/// @k's value - @k an xattr, valid.
pub fn value(k: BkeySC<'_, Xattr<Validated>>) -> &[u8] {
    k.v().value()
}

impl Xattr {
    /// An xattr's value: of type @ty, named @name, its value @val collected -
    /// None if they don't fit in a key.
    pub fn new<'a>(ty: XattrType, name: &'a [u8], val: impl IntoIterator<Item = u8, IntoIter: Clone + 'a>)
        -> Option<impl DstInit<In<Self, Validated>> + 'a>
    {
        let val = val.into_iter();
        let val_len = val.clone().count();
        (BKEY_U64S + val_u64s(name.len(), val_len) <= u8::MAX as usize).then(|| {
            let head = XattrWhole {
                v:                Val { __nothing: [] },
                x_type:           ty.0 as u8,
                x_name_len:       name.len() as u8,
                x_val_len:        Le16::from(val_len as u16),
            };
            Self::with_sections(head, name.iter().copied(), val)
        })
    }
}

/// The bytes of @b up to its first NUL, as printf's %.*s prints them.
fn to_nul(b: &[u8]) -> &[u8] {
    b.iter().position(|&c| c == 0).map_or(b, |n| &b[..n])
}

/// @k, an xattr, as text. @k may not have passed validate: lengths past the
/// value are cut to it.
pub fn to_text(out: &mut Printbuf, k: BkeySC<'_, Xattr<Unvalidated>>) {
    let x = k.v();
    let ty = x.ty();

    match ty.prefix() {
        Some(prefix)                 => write!(out, "{prefix}"),
        None if ty.known().is_some() => write!(out, "(type {})", ty.0),
        None                         => write!(out, "(unknown type {})", ty.0),
    }

    let name  = x.name().unwrap_or_else(|p| p.have);
    let value = x.value().unwrap_or_else(|p| p.have);

    out.write_bytes(to_nul(name));
    write!(out, ":");
    out.write_bytes(to_nul(value));

    if ty.is_acl() {
        write!(out, " ");
        acl::to_text(out, value);
    }
}

impl crate::btree::bkey::BkeyOps for Xattr {
    fn validate(v: &BkeyValidate<'_, '_, Xattr<Unvalidated>>) -> Result<(), BchError> {
        let x = v.k.v();
        let name_len = x.x_name_len as usize;
        let val_len  = x.x_val_len.get() as usize;
        let have     = v.k.val_bytes().len() / size_of::<u64>();

        let want = val_u64s(name_len, val_len);
        bkey_fsck_err_on!(v, have < want, xattr_val_size_too_small,
                          "value too small ({} < {})", have, want)?;

        // XXX why +4 ?
        let max = val_u64s(name_len, val_len + 4);
        bkey_fsck_err_on!(v, have > max, xattr_val_size_too_big,
                          "value too big ({} > {})", have, max)?;

        bkey_fsck_err_on!(v, x.ty().known().is_none(), xattr_invalid_type,
                          "invalid type ({})", x.x_type)?;

        // within the value, by the size checked above
        let name = x.name().unwrap_or_else(|p| p.have);
        bkey_fsck_err_on!(v, name.contains(&0), xattr_name_invalid_chars,
                          "xattr name has invalid characters")
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Xattr<Unvalidated>>) {
        to_text(out, k)
    }
}

// ── Get and set ──────────────────────────────────────────────────────────

/// The value of xattr @name of @ty on inode @inode (@inum), copied into
/// @buffer if there is one. Its length; ERANGE if @buffer is too small,
/// ENOENT if there's no such xattr.
pub fn get_trans(
    t:      &TransAttempt<'_>,
    inode:  &InodeUnpacked,
    inum:   SubvolInum,
    ty:     XattrType,
    name:   &OsStr,
    buffer: Option<&mut [u8]>,
) -> Result<usize, BchError> {
    let mut iter = BtreeIter::uninit(t.trans());
    let k = lookup(t, &mut iter, inode, inum, ty, name, BtreeIterFlags::empty())?;
    copy_out(buffer, value(k))
}

/// Xattr @name of @ty on inode @inode (@inum), @iter pointed at it: ENOENT
/// if there's no such xattr.
pub fn lookup<'i, 'a>(
    t:     &'a TransAttempt<'_>,
    iter:  &'i mut BtreeIter<'a>,
    inode: &InodeUnpacked,
    inum:  SubvolInum,
    ty:    XattrType,
    name:  &OsStr,
    flags: BtreeIterFlags,
) -> Result<BkeySC<'i, Xattr<Validated>>, BchError> {
    let hash_info = str_hash::hash_info_init(t.fs(), inode)?;
    str_hash::lookup::<Xattrs>(t, iter, &hash_info, inum, &XattrKey { ty, name }, flags)
}

/// @v into @buffer, if there is one - getxattr's: its length, or ERANGE if
/// @buffer is too small.
fn copy_out(buffer: Option<&mut [u8]>, v: &[u8]) -> Result<usize, BchError> {
    if let Some(buffer) = buffer {
        buffer.get_mut(..v.len()).ok_or(BchError::from(Errcode::ERANGE_xattr_get_buf))?.copy_from_slice(v);
    }
    Ok(v.len())
}

/// Set xattr @name of @ty to @value, on inode @inum - with XATTR_CREATE in
/// @flags only if it doesn't exist, with XATTR_REPLACE only if it does.
/// ERANGE if it doesn't fit in a key.
pub fn set_key(
    t:         &TransAttempt<'_>,
    inum:      SubvolInum,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
    value:     &[u8],
    ty:        XattrType,
    flags:     i32,
) -> Result<(), BchError> {
    let v = Xattr::new(ty, name.as_bytes(), value.iter().copied())
        .ok_or_else(|| t.fs().err(Errcode::ERANGE_xattr_set_too_big))?;
    let k = t.alloc_dst(BkeyI::new(POS_MIN, v))?;

    let mut set_flags = str_hash::SetFlags::empty();
    set_flags.set(str_hash::SetFlags::MUST_CREATE,  flags & XATTR_CREATE != 0);
    set_flags.set(str_hash::SetFlags::MUST_REPLACE, flags & XATTR_REPLACE != 0);

    str_hash::set::<Xattrs>(t, hash_info, inum, k, set_flags,
                            UpdateTriggerFlags::empty())?;
    Ok(())
}

/// Set xattr @name of @ty on inode @inum to @value, or with None remove it,
/// and update the inode's ctime - @inode is the inode as written.
/// Removing one that isn't there is ENODATA with
/// XATTR_REPLACE, and nothing otherwise.
#[allow(clippy::too_many_arguments)]
pub fn set_trans(
    t:     &TransAttempt<'_>,
    inum:  SubvolInum,
    inode: &mut InodeUnpacked,
    name:  &OsStr,
    value: Option<&[u8]>,
    ty:    XattrType,
    flags: i32,
) -> Result<(), BchError> {
    let fs = t.fs();

    subvolume::is_ro_trans(t, inum.subvol)?;

    let mut inode_iter = BtreeIter::uninit(t.trans());
    *inode = inode::peek(t, &mut inode_iter, inum, BtreeIterFlags::INTENT)?;

    // Besides the ctime update, extents, dirents and xattrs updates require
    // that an inode update also happens - to ensure that if a key exists in
    // one of those btrees with a given snapshot ID an inode is also present
    inode.bi_ctime = fs.current_time();
    inode::write(t, &mut inode_iter, inode)?;

    let hash_info = str_hash::hash_info_init(fs, inode)?;

    let ret = match value {
        Some(value) => set_key(t, inum, &hash_info, name, value, ty, flags),
        None        => str_hash::delete::<Xattrs>(t, &hash_info, inum, &XattrKey { ty, name }),
    };

    match ret.found()? {
        None if flags & XATTR_REPLACE != 0 => Err(Errcode::ENODATA_xattr_replace_missing.into()),
        _ => Ok(()),
    }
}

pub const OPT_PREFIX: &CStr = c"bcachefs.";
pub const OPT_EFFECTIVE_PREFIX: &CStr = c"bcachefs_effective.";

/// What listxattr writes into: as C's struct xattr_buf. Without a buffer,
/// only how much would be written is counted.
struct XattrBuf<'b> {
    buf:  Option<&'b mut [u8]>,
    used: usize,
}

impl XattrBuf<'_> {
    /// @prefix and @name, NUL terminated. ERANGE if it doesn't fit.
    fn emit(&mut self, prefix: &[u8], name: &[u8]) -> Result<(), BchError> {
        let total = prefix.len() + name.len() + 1;

        if let Some(buf) = self.buf.as_deref_mut() {
            let out = buf.get_mut(self.used..self.used + total)
                .ok_or(BchError::from(Errcode::ERANGE_xattr_list_buf))?;
            out[..prefix.len()].copy_from_slice(prefix);
            out[prefix.len()..][..name.len()].copy_from_slice(name);
            out[total - 1] = 0;
        }

        self.used += total;
        Ok(())
    }
}

/// @inode's options, as bcachefs.* xattrs - or with @all,
/// bcachefs_effective.*, inherited ones too.
fn list_bcachefs(inode: &InodeUnpacked, buf: &mut XattrBuf<'_>, all: bool)
    -> Result<(), BchError>
{
    let prefix = if all { OPT_EFFECTIVE_PREFIX } else { OPT_PREFIX };

    for opt in InodeOpt::all() {
        if opt.is_set(inode) && (all || opt.is_own(inode)) {
            buf.emit(prefix.to_bytes(), opt.name().to_bytes())?;
        }
    }
    Ok(())
}

pub fn listxattr(v: &InodeInfo, list_prefix: impl Fn(XattrType) -> Option<&'static [u8]>,
                 buffer: Option<&mut [u8]>) -> Result<usize, BchError>
{
    let inum = v.inum();
    let mut buf = XattrBuf { buf: buffer, used: 0 };

    let trans = crate::btree_trans!(v.fs());
    let mut iter = BtreeIter::new(&trans, Btree::xattrs, pos(inum.inum, 0),
                                  BtreeIterFlags::empty());

    let ret = subvolume::for_each_in_subvolume_max_in_trans(
        &trans, &mut iter, pos(inum.inum, u64::MAX), inum.subvol,
        BtreeIterFlags::empty(), |_, _, k| {
            let Some(k) = k.arm::<Xattr>() else {
                return Ok(());
            };
            let x = k.v();
            match list_prefix(x.ty()) {
                Some(prefix) => buf.emit(prefix, x.name()),
                None         => Ok(()),
            }
        })
        .and_then(|_| list_bcachefs(&v.inode(), &mut buf, false))
        .and_then(|_| list_bcachefs(&v.inode(), &mut buf, true));

    ret.map(|()| buf.used)
}

pub fn stored_get(v: &InodeInfo, ty: XattrType, name: &OsStr, mut buffer: Option<&mut [u8]>)
    -> Result<usize, BchError>
{
    let trans = crate::btree_trans!(v.fs());
    trans.lockrestart_do(|t| get_trans(t, &v.inode(), v.inum(), ty, name, buffer.as_deref_mut()))
        .found()?.ok_or_else(|| Errcode::ENODATA_xattr_get.into())
}

pub fn stored_set(v: &InodeInfo, ty: XattrType, name: &OsStr, value: Option<&[u8]>, flags: i32)
    -> Result<(), BchError>
{
    let mut inode = InodeUnpacked::default();

    // Updating the VFS inode wants the inode's btree position still
    // locked: in the attempt that wrote it, after its commit.
    let trans = crate::btree_trans!(v.fs());
    trans.lockrestart_do(|t| {
        set_trans(t, v.inum(), &mut inode, name, value, ty, flags)?;
        t.commit(None, CommitFlags::empty())?;
        v.update_after_write(t.trans(), &inode, ATTR_CTIME);
        Ok(())
    })
}

// bcachefs.* and bcachefs_effective.*: inode options

pub fn bcachefs_get(v: &InodeInfo, name: &[u8], buffer: Option<&mut [u8]>, all: bool)
    -> Result<usize, BchError>
{
    let fs = v.fs();
    let inode = &v.inode();

    let Some(opt) = core::str::from_utf8(name).ok().and_then(opts::opt_lookup)
        .filter(|&opt| InodeOpt::from_opt(opt).is_some()) else {
        return Err(fs.err(Errcode::EINVAL_xattr_get_bad_opt));
    };
    let Some(inode_opt) = InodeOpt::from_opt(opt) else {
        return Err(fs.err(Errcode::EINVAL_xattr_get_not_inode_opt));
    };

    let Some(v) = inode_opt.get(inode).filter(|_| all || inode_opt.is_own(inode)) else {
        return Err(Errcode::ENODATA_xattr_bcachefs_get_undefined.into());
    };

    let mut out = Printbuf::new();
    v.to_text(&mut out, Some(fs), None, opts::OptShowFlags::empty());

    if out.allocation_failure() {
        return Err(fs.err(Errcode::ENOMEM_xattr_bcachefs_get_opt_text));
    }

    copy_out(buffer, out.as_bytes())
}

/// Set inode option @opt on @bi, inode @inum, to @v - with None, to
/// @parent's, inheriting it, or without a parent to unset - with what
/// changing it needs: casefolding changes the directory, and 31 bit
/// dirent offsets need an empty one. As inode_opt_set_fn().
fn inode_opt_set(
    t:       &TransAttempt<'_>,
    inum:    SubvolInum,
    bi:      &mut InodeUnpacked,
    opt:     InodeOpt,
    v:       Option<OptValue>,
    parent:  Option<&InodeUnpacked>,
) -> Result<(), BchError> {
    let fs = t.fs();
    let defined = v.is_some();

    if opt.id() == InodeOptId::casefold {
        let v = v.or_else(|| parent.and_then(|p| opt.get(p)));
        inode::set_casefold(t, inum, bi, v == Some(OptValue::casefold(true)))?;
    }

    if opt.id() == InodeOptId::tmpdir {
        let v = v.or_else(|| parent.and_then(|p| opt.get(p)));
        inode::set_tmpdir(t, inum, bi, v == Some(OptValue::tmpdir(true)))?;
    }

    if opt.id() == InodeOptId::inodes_32bit &&
       fs.request_incompat_feature(
           MetadataVersion::dirent_offset_31bit).is_ok() {
        // Make sure the dir is empty, as otherwise we'd need to
        // rehash everything and update the dirent keys.
        crate::posix::dirent::empty_dir_trans(t, inum)?;

        bi.set_flag(InodeFlags::dirent_offset_31bit, defined);
    }

    opt.set_own(bi, defined);
    match (v, parent) {
        (None, Some(parent)) => {
            opt.copy(parent, bi);
        }
        (v, _) => opt.set(bi, v),
    }
    Ok(())
}

pub fn bcachefs_set(v: &InodeInfo, name: &[u8], value: Option<&[u8]>,
                    parent: impl FnOnce() -> Result<Option<InodeUnpacked>, BchError>)
    -> Result<(), BchError>
{
    let fs = v.fs();

    let Some(opt) = core::str::from_utf8(name).ok().and_then(opts::opt_lookup) else {
        return Err(fs.err(Errcode::EINVAL_xattr_set_bad_opt));
    };
    let Some(inode_opt) = InodeOpt::from_opt(opt) else {
        return Err(fs.err(Errcode::EINVAL_xattr_set_not_inode_opt));
    };

    let defined = value.is_some();
    let mut v_parsed = None;
    let mut parent_inode = None;

    let _noio = MemallocFlags::noio();
    let mut change = OptChange::new(fs);

    if let Some(value) = value {
        // as a C string: up to a NUL
        let value = value.split(|&b| b == 0).next().unwrap_or_default();

        let parsed = opt.parse(Some(fs), Some(value), None)?;
        change.pre_set(None, v.inode().bi_inum, parsed)?;
        v_parsed = Some(parsed);
    } else {
        // Set on the parent: switched back to inheriting from it.
        //
        // rename() also has to deal with keeping inherited options
        // up to date - see reinherit_attrs()
        parent_inode = parent()?;
    }

    {
        let lock = v.update_lock();

        // Removing an option the inode doesn't set itself is a no-op -
        // and must not reach inode_opt_set(), which would enable what
        // the option needs
        if !defined && !inode_opt.is_own(&v.inode()) {
            return Err(Errcode::ENODATA_xattr_bcachefs_set_undefined.into());
        }

        if inode_opt.id() == InodeOptId::project {
            let projid = match v_parsed.or_else(|| parent_inode.as_ref().and_then(|p| inode_opt.get(p))) {
                Some(OptValue::project(projid)) => projid,
                _ => 0,
            };
            lock.set_projid(projid)?;
        }

        let inum = v.inum();
        lock.write_inode(0, |t, bi| inode_opt_set(t, inum, bi, inode_opt, v_parsed, parent_inode.as_ref()))?;
    }

    change.post_set(None, v.inode().bi_inum, opt, v_parsed);
    if inode_opt.id() == InodeOptId::casefold {
        v.v.casefold_changed();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::bkey_buf::BkeyBuf;
    use crate::format::Bkey;
    use crate::util::vstructs::ArmRef;

    #[test]
    fn sections_where_c_has_them() {
        assert_eq!(NAME_OFFSET, 4);

        let k = BkeyBuf::from_key(BkeyI::with_header(Bkey::new(),
            Xattr::new(XattrType::USER, b"name", *b"value").expect("a small xattr")));
        let k = BkeySC::from(&k);
        let x = k.arm::<Xattr>().expect("an xattr");
        assert_eq!((x.v().name(), x.v().value()), (&b"name"[..], &b"value"[..]));
        assert_eq!(&k.val_bytes()[4..13], b"namevalue");

        let short = <Xattr<Unvalidated> as ArmRef>::arm_ref(&k.val_bytes()[..8]).expect("an xattr's head");
        assert_eq!(short.name().ok(), Some(&b"name"[..]));
        assert!(matches!(short.value(), Err(p) if p.have.is_empty()));
    }
}
