// SPDX-License-Identifier: GPL-2.0

//! Dirents (fs/dirent.c): directory entries - a hash table per directory in
//! the dirents btree, keyed by the hash of the name - and the operations on
//! them: creating, looking up, iterating.
//!
//! The value itself - its target, its names, and what may be trusted of
//! them - is dirent_format.rs. A dirent's consistency with the inode it names
//! is namei's (namei.rs, as in C).


use cstruct_macros::stable_enum;

#[stable_enum(closed)]
#[repr(u32)]
pub enum RenameMode {
    BCH_RENAME,
    BCH_RENAME_OVERWRITE,
    BCH_RENAME_EXCHANGE,
}

pub use super::dirent_format::{set_field, DType, DirentName, DirentTarget, RawNames};
use crate::btree::bkey::prelude::*;

use crate::btree::bkey::{pos, spos, BkeyI, BkeySC, In};
use crate::data_structures::dst_room::{collect, DstInit};
use crate::util::once_either::Either;
use crate::util::thin::ThinMut;
use crate::util::vstructs::Validated;
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt, UpdateTriggerFlags};
use crate::posix::{dirent_format, inode};
use crate::posix::dirent_format::{DIRENT_NAME_MAX, DirentBits, DirentCf, DirentCfWhole, DirentPlain,
    DirentPlainWhole, DirentTargetRaw, DirentWhole};
use crate::format::Val;
use crate::types::Le16;
use core::mem::offset_of;
use crate::posix::inode::InodeUnpacked;
use crate::snapshots::{subvolume::SubvolInum, subvolume};
use crate::errcode::{Errcode, BchError};
use crate::format::{Bpos, Btree, Deleted};
use crate::fs::Fs;
use crate::posix::str_hash::{self, HashTable, HashInfo};
use crate::os::unicode::UnicodeMap;
use crate::util::os_str::{OsStr, OsStrExt};
use core::ops::ControlFlow;

// ── A valid dirent ───────────────────────────────────────────────────────

/// A valid dirent - one that has passed validate, as every key from the
/// btree has.
#[derive(Clone, Copy)]
pub struct Dirent<'k> {
    k:     BkeySC<'k, dirent_format::Dirent<Validated>>,
    v:     &'k dirent_format::Dirent<Validated>,
    names: DirentName<'k>,
}

impl<'k> Dirent<'k> {
    /// @k as a dirent, if it is one.
    pub fn new(k: BkeySC<'k>) -> Option<Self> {
        k.arm::<dirent_format::Dirent>().map(Dirent::from)
    }

    pub fn k(&self) -> BkeySC<'k, dirent_format::Dirent<Validated>> { self.k }

    pub fn v(&self) -> &'k dirent_format::Dirent<Validated> { self.v }

    pub fn d_type(&self) -> DType { self.v.d_type() }

    pub fn target(&self) -> DirentTarget { self.v.target() }

    pub fn names(&self) -> DirentName<'k> { self.names }

    /// The name as given.
    pub fn name(&self) -> &'k OsStr { self.names.name() }

    /// The name the dirent is hashed and looked up by.
    pub fn lookup_name(&self) -> &'k OsStr { self.names.lookup_name() }
}

impl<'k> From<BkeySC<'k, dirent_format::Dirent<Validated>>> for Dirent<'k> {
    fn from(k: BkeySC<'k, dirent_format::Dirent<Validated>>) -> Self {
        let v = k.v();
        let names = RawNames::new(k).names()
            .expect("dirent names within the value, as validate checked");
        Dirent { k, v, names }
    }
}


// ── The hash table ───────────────────────────────────────────────────────

/// The dirents btree, as a hash table.
pub struct Dirents;

/// Keys are looked up by the name they're hashed by - casefolded, in a
/// casefolded directory.
impl HashTable for Dirents {
    type Key<'k> = OsStr;
    type Val = dirent_format::Dirent;

    const BTREE: Btree = Btree::dirents;

    fn hash_key(info: &HashInfo<'_>, key: &OsStr) -> u64 {
        hash(info, key)
    }

    fn hash_bkey(info: &HashInfo<'_>, k: BkeySC<'_, dirent_format::Dirent<Validated>>) -> u64 {
        hash(info, Dirent::from(k).lookup_name())
    }

    fn matches(k: BkeySC<'_, dirent_format::Dirent<Validated>>, key: &OsStr) -> bool {
        Dirent::from(k).lookup_name() == key
    }

    fn same_name(a: BkeySC<'_, dirent_format::Dirent<Validated>>, b: BkeySC<'_, dirent_format::Dirent<Validated>>) -> bool {
        Dirent::from(a).lookup_name() == Dirent::from(b).lookup_name()
    }

    /// A subvolume's dirent lists only in its parent subvolume.
    fn is_visible(inum: SubvolInum, k: BkeySC<'_, dirent_format::Dirent<Validated>>) -> bool {
        match Dirent::from(k).target() {
            DirentTarget::Subvol { parent, .. } => parent == inum.subvol,
            DirentTarget::Inode { .. }          => true,
        }
    }
}

/// @name's hash under @info, its offset in its directory. Offsets 0 and 1 are
/// kept for . and .., which aren't stored.
pub fn hash(info: &HashInfo<'_>, name: &OsStr) -> u64 {
    str_hash::hash_parts(info, &[name.as_bytes()], true).max(2)
}

// ── Making dirents ───────────────────────────────────────────────────────

/// Where a dirent's names start: past its target and bits.
const NAME_BLOCK: usize = offset_of!(dirent_format::Dirent, repr.name_block);
/// Where a casefolded dirent's start: past their lengths.
const CF_NAMES: usize = offset_of!(DirentCf, repr.d_names);

impl dirent_format::Dirent {
    /// A dirent's value: pointing at @target, listed as its type, named
    /// @name. ENAMETOOLONG if the name is.
    pub fn new(target: DirentTarget, name: DirentName<'_>)
        -> Result<impl DstInit<In<Self, Validated>> + '_, BchError>
    {
        const { assert!(NAME_BLOCK == size_of::<DirentTargetRaw>() + size_of::<DirentBits>(), "target, bits") };
        const { assert!(CF_NAMES == 2 + 2 * size_of::<Le16>(), "d_pad, d_name_len, d_cf_name_len") };

        let (name, cf) = match name {
            DirentName::Plain(name)             => (name.as_bytes(), None),
            DirentName::Casefolded { name, cf } => (name.as_bytes(), Some(cf.as_bytes())),
        };
        if name.len() > DIRENT_NAME_MAX as usize {
            return Err(Errcode::ENAMETOOLONG_dirent_name.into());
        }

        let (target, d_type) = target.raw();
        let mut bits = DirentBits::new();
        bits.set_d_type(d_type);
        bits.set_d_casefold(cf.is_some().into());

        let head = DirentWhole { v: Val { __nothing: [] }, target, bits, name_block: [] };
        Ok(match cf {
            None => Either::Left(collect::<In<Self, Validated>, DirentPlain<Validated>, _>(
                head, collect(DirentPlainWhole { d_name: [] }, name.iter().copied()))),
            Some(cf) => {
                let lens = DirentCfWhole {
                    d_pad:              0,
                    __d_name_len_align: 0,
                    d_name_len:         (name.len() as u16).into(),
                    d_cf_name_len:      (cf.len() as u16).into(),
                    d_names:            [],
                };
                Either::Right(collect::<In<Self, Validated>, DirentCf<Validated>, _>(
                    head, collect(lens, name.iter().chain(cf).copied())))
            }
        })
    }
}

/// @name's names in a directory with @info: and its casefolded name, if the
/// directory casefolds - @cf_name if the caller has it, otherwise made here.
fn names<'n, 'a: 'n>(t: &'a TransAttempt<'_>, info: &HashInfo<'_>, name: &'n OsStr, cf_name: Option<&'n OsStr>)
    -> Result<DirentName<'n>, BchError>
{
    debug_assert!(info.cf_encoding.is_some() || cf_name.is_none(), "a casefolded name for a dirent that isn't");

    Ok(match info.cf_encoding {
        None      => DirentName::Plain(name),
        Some(map) => DirentName::Casefolded {
            name,
            cf: match cf_name {
                Some(cf) => cf,
                None     => casefold(t, map, name)?,
            },
        },
    })
}

/// A new dirent in directory @dir named @name, pointing at @target, its
/// casefolded name @cf_name if the caller has it. Its position in the
/// directory is for the caller to fill in.
pub fn create_key<'a>(
    t:         &'a TransAttempt<'_>,
    hash_info: &HashInfo<'_>,
    dir:       u64,
    name:      &OsStr,
    cf_name:   Option<&OsStr>,
    target:    DirentTarget,
) -> Result<ThinMut<'a, BkeyI<dirent_format::Dirent<Validated>>>, BchError> {
    let v = dirent_format::Dirent::new(target, names(t, hash_info, name, cf_name)?)?;
    t.alloc_dst(BkeyI::new(pos(dir, 0), v))
}

/// Create dirent @name in directory @dir, in subvolume @subvol at @snapshot,
/// pointing at @target. Where it went is returned in @dir_offset.
#[allow(clippy::too_many_arguments)]
pub fn create_snapshot(
    t:            &TransAttempt<'_>,
    subvol:       u32,
    snapshot:     u32,
    dir:          &InodeUnpacked,
    name:         &OsStr,
    target:       DirentTarget,
    dir_offset:   &mut u64,
    set_flags:    str_hash::SetFlags,
    update_flags: UpdateTriggerFlags,
) -> Result<(), BchError> {
    assert!(!matches!(target, DirentTarget::Subvol { parent, .. } if parent != subvol),
            "a subvolume's dirent listed in subvolume {subvol}, not its parent: {target:?}");

    let dir_inum = SubvolInum { subvol: subvol, inum: dir.bi_inum };
    let hash_info = str_hash::hash_info_init(t.fs(), dir)?;

    let k = create_key(t, &hash_info, dir.bi_inum, name, None, target)?;
    *dir_offset = str_hash::set_in_snapshot::<Dirents>(t, &hash_info, dir_inum, snapshot, k,
                                                       set_flags, update_flags)?.offset;
    Ok(())
}

/// Create dirent @name in directory @dir, pointing at @target. Where it went
/// is returned in @dir_offset.
#[allow(clippy::too_many_arguments)]
pub fn create(
    t:            &TransAttempt<'_>,
    dir:          SubvolInum,
    dir_u:        &InodeUnpacked,
    name:         &OsStr,
    target:       DirentTarget,
    dir_offset:   &mut u64,
    set_flags:    str_hash::SetFlags,
    update_flags: UpdateTriggerFlags,
) -> Result<(), BchError> {
    let hash_info = str_hash::hash_info_init(t.fs(), dir_u)?;

    let k = create_key(t, &hash_info, dir.inum, name, None, target)?;
    *dir_offset = str_hash::set::<Dirents>(t, &hash_info, dir, k, set_flags, update_flags)?.offset;
    Ok(())
}

// ── Casefolding ──────────────────────────────────────────────────────────

/// @name casefolded with @map, in transaction memory.
pub fn casefold<'a>(
    t:    &'a TransAttempt<'_>,
    map:  &UnicodeMap,
    name: &OsStr,
) -> Result<&'a OsStr, BchError> {
    let buf = crate::btree::trans::TransBox::leak(t.alloc_slice::<u8>(CASEFOLD_MAX)?);
    casefold_into(t.fs(), map, name, buf)
}

/// The most a casefolded name is, in casefold_into()'s @buf.
pub const CASEFOLD_MAX: usize = DIRENT_NAME_MAX as usize + 1;

/// casefold(), into @buf - CASEFOLD_MAX bytes - which the caller keeps.
#[cfg(CONFIG_UNICODE)]
pub fn casefold_into<'b>(fs: &Fs, map: &UnicodeMap, name: &OsStr, buf: &'b mut [u8])
    -> Result<&'b OsStr, BchError>
{
    fs.casefold_enabled()?;

    let len = map.casefold(name, buf)?;
    Ok(OsStr::from_bytes(&buf[..len]))
}

#[cfg(not(CONFIG_UNICODE))]
pub fn casefold_into<'b>(_fs: &Fs, map: &UnicodeMap, _name: &OsStr, _buf: &'b mut [u8])
    -> Result<&'b OsStr, BchError>
{
    match *map {}
}

/// The name @name is hashed and looked up by in a directory with @info -
/// casefolded, if the directory is.
pub fn maybe_casefold<'a>(
    t:    &'a TransAttempt<'_>,
    info: &HashInfo<'_>,
    name: &'a OsStr,
) -> Result<&'a OsStr, BchError> {
    match info.cf_encoding {
        None      => Ok(name),
        Some(map) => casefold(t, map, name),
    }
}

// ── Reading dirents ──────────────────────────────────────────────────────

/// What @d, a dirent in directory @dir, points at - an inode in @dir's
/// subvolume, or a subvolume's root. None for a subvolume's dirent that lists
/// in another subvolume.
pub fn read_target(
    t:   &TransAttempt<'_>,
    dir: SubvolInum,
    d:   Dirent<'_>,
) -> Result<Option<SubvolInum>, BchError> {
    match d.target() {
        DirentTarget::Subvol { parent, .. } if parent != dir.subvol => Ok(None),
        DirentTarget::Subvol { child, .. } => {
            let s = subvolume::lookup_not_deleted(t, child)?;
            Ok(Some(SubvolInum { subvol: child, inum: s.inode.get() }))
        }
        DirentTarget::Inode { inum, .. } => Ok(Some(SubvolInum { subvol: dir.subvol, inum })),
    }
}

/// What a lookup found: its target - ENOENT for a dirent @dir doesn't list.
pub fn lookup_target(
    t:   &TransAttempt<'_>,
    dir: SubvolInum,
    k:   BkeySC<'_, dirent_format::Dirent<Validated>>,
) -> Result<SubvolInum, BchError> {
    read_target(t, dir, Dirent::from(k))?
        .ok_or_else(|| t.fs().err(Errcode::ENOENT_dirent_target))
}

/// What @name in directory @dir points at, as seen in @snapshot. @iter is
/// left at the dirent.
#[allow(clippy::too_many_arguments)]
pub fn lookup_snapshot<'a>(
    t:         &'a TransAttempt<'_>,
    iter:      &mut BtreeIter<'a>,
    dir:       SubvolInum,
    snapshot:  u32,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
    flags:     BtreeIterFlags,
) -> Result<SubvolInum, BchError> {
    let lookup_name = maybe_casefold(t, hash_info, name)?;
    let k = str_hash::lookup_in_snapshot::<Dirents>(t, iter, hash_info, dir, lookup_name,
                                                    flags, snapshot)?;
    lookup_target(t, dir, k)
}

/// The dirent @name in directory @dir, through @iter - looked up by its
/// casefolded name, in a casefolded directory.
pub fn lookup_key<'i, 'a>(
    t:         &'a TransAttempt<'_>,
    iter:      &'i mut BtreeIter<'a>,
    dir:       SubvolInum,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
    flags:     BtreeIterFlags,
) -> Result<BkeySC<'i, dirent_format::Dirent<Validated>>, BchError> {
    let lookup_name = maybe_casefold(t, hash_info, name)?;
    str_hash::lookup::<Dirents>(t, iter, hash_info, dir, lookup_name, flags)
}

/// What @name in directory @dir points at. @iter is left at the dirent.
pub fn lookup_trans<'a>(
    t:         &'a TransAttempt<'_>,
    iter:      &mut BtreeIter<'a>,
    dir:       SubvolInum,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
    flags:     BtreeIterFlags,
) -> Result<SubvolInum, BchError> {
    lookup_target(t, dir, lookup_key(t, iter, dir, hash_info, name, flags)?)
}

/// What @name in directory @dir points at.
pub fn lookup(
    fs:        &Fs,
    dir:       SubvolInum,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
) -> Result<SubvolInum, BchError> {
    let trans = crate::btree_trans!(fs);

    trans.lockrestart_do(|t| {
        let mut iter = BtreeIter::uninit(t.trans());
        lookup_trans(t, &mut iter, dir, hash_info, name, BtreeIterFlags::empty())
    })
}

/// Whether directory @dir is empty as seen in @snapshot - subvolume dirents
/// count only in their parent, @subvol. ENOTEMPTY_dir_not_empty if it isn't.
pub fn empty_dir_snapshot(
    t:        &TransAttempt<'_>,
    dir:      u64,
    subvol:   u32,
    snapshot: u32,
) -> Result<(), BchError> {
    let mut iter = BtreeIter::new(t, Btree::dirents, spos(dir, 0, snapshot),
                                  BtreeIterFlags::empty());
    iter.for_each_max_norestart(t, pos(dir, u64::MAX), |_, k| {
        let Some(d) = Dirent::new(k) else { return Ok(()) };
        match d.target() {
            DirentTarget::Subvol { parent, .. } if parent != subvol => Ok(()),
            _ => Err(t.fs().err(Errcode::ENOTEMPTY_dir_not_empty)),
        }
    })
}

/// Whether directory @dir is empty, as its subvolume sees it.
/// ENOTEMPTY_dir_not_empty if it isn't.
pub fn empty_dir_trans(t: &TransAttempt<'_>, dir: SubvolInum) -> Result<(), BchError> {
    let snapshot = subvolume::lookup_live(t, dir.subvol)?.snapshot();
    empty_dir_snapshot(t, dir.inum, dir.subvol, snapshot)
}

/// Where readdir's entries go, and where it resumes from: a dir_context -
/// getdents' - or a Rust caller's own.
pub trait DirEmit {
    fn pos(&self) -> u64;
    fn set_pos(&mut self, pos: u64);
    /// @name, inode @ino of type @d_type, at @pos: false once full.
    fn emit(&mut self, name: &[u8], pos: u64, ino: u64, d_type: DType) -> bool;
}

/// Emit @d, pointing at @target, unlocking @t. False once the buffer is
/// full.
fn dir_emit(ctx: &mut impl DirEmit, t: &TransAttempt<'_>, d: Dirent<'_>, target: SubvolInum) -> bool {
    let offset = d.k().k.p.offset;

    // Although not required by the kernel code, updating ctx->pos is
    // needed for the bcachefs FUSE driver. Without this update, the FUSE
    // implementation will be stuck in an infinite loop when reading
    // directories (via the bcachefs_fuse_readdir callback): its actor
    // computes each entry's resume-after cookie as its pos argument + 1.
    // In kernel space, ctx->pos is updated by the VFS code.
    ctx.set_pos(offset);

    let k = BkeyBuf::from_key(d.k().into());
    let d = Dirent::new(BkeySC::from(&k)).expect("a dirent");
    let name = d.name().as_bytes();
    let d_type = match d.d_type() {
        DType::subvol => DType::dir,
        d_type        => d_type,
    };

    // The actor copies to userspace and can fault, so it can't run with
    // btree locks held — drop them, then relock for the next iteration.
    t.unlock();

    let emitted = ctx.emit(name, offset, target.inum, d_type);

    if emitted {
        ctx.set_pos(offset + 1);
    }
    // Don't relock here: a restart return would cause the walk to retry
    // the current key without advancing the iter, which re-emits the
    // just-emitted dirent. Let the next peek relock transparently.
    emitted
}

/// Emit directory @dir's entries to @ctx, from ctx->pos.
///
/// Each dirent is checked against its hash first - one in the wrong place is
/// repaired, as fsck would, and skipped. Emitting unlocks - the walk relocks
/// at the next key.
pub fn readdir(
    fs:        &Fs,
    dir:       SubvolInum,
    hash_info: &mut HashInfo<'_>,
    ctx:       &mut impl DirEmit,
) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::dirents, pos(dir.inum, ctx.pos()),
                                  BtreeIterFlags::empty());

    subvolume::for_each_in_subvolume_max_in_trans(&trans, &mut iter, pos(dir.inum, u64::MAX),
                                                  dir.subvol, BtreeIterFlags::empty(), |t, _, k| {
        let Some(d) = Dirent::new(k) else { return Ok(ControlFlow::Continue(())) };

        let mut need_second_pass = false;
        match str_hash::check_key::<Dirents>(t, None, hash_info, k, &mut need_second_pass) {
            Err(e) if e.matches(Errcode::str_hash_key_repaired) =>
                return Ok(ControlFlow::Continue(())),
            r => r?,
        }

        let Some(target) = read_target(t, dir, d)? else {
            return Ok(ControlFlow::Continue(()));
        };

        Ok(if dir_emit(&mut *ctx, t, d, target) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        })
    })
}

// ── Rename ───────────────────────────────────────────────────────────────

/// What rename keeps of a dirent it replaces - read before anything else
/// moves the iterator that found it.
#[derive(Clone, Copy)]
struct OldDirent {
    target:   DirentTarget,
    snapshot: u32,
}

impl OldDirent {
    fn of(d: Dirent<'_>) -> Self {
        OldDirent { target: d.target(), snapshot: d.k().k.p.snapshot }
    }

    fn is_subvol(&self) -> bool {
        matches!(self.target, DirentTarget::Subvol { .. })
    }

    /// A dirent pointing at what this pointed at - as dirent_copy_target() -
    /// named @name.
    fn renamed<'n>(&self, name: DirentName<'n>) -> Result<impl DstInit<In<dirent_format::Dirent, Validated>> + 'n, BchError> {
        dirent_format::Dirent::new(self.target, name)
    }
}

/// If @k is a subvolume's dirent, it lists in @dir's subvolume - the
/// directory it's being moved into.
fn set_subvol_parent(k: &mut BkeyI, dir: SubvolInum) {
    if let Some(d) = k.arm::<dirent_format::Dirent>().map(|k| k.v_mut()) {
        if d.d_type() == DType::subvol {
            d.set_parent_subvol(dir.subvol);
        }
    }
}

/// What a rename did: what the names pointed at before, and where the dirents
/// now named src and dst went.
#[derive(Default)]
pub struct Renamed {
    pub src_inum:   SubvolInum,
    pub dst_inum:   SubvolInum,
    pub src_offset: u64,
    pub dst_offset: u64,
}

/// Rename @src_name in @src_dir to @dst_name in @dst_dir - for
/// BCH_RENAME_OVERWRITE replacing what's there, for BCH_RENAME_EXCHANGE
/// swapping the two.
///
/// Whether dst exists isn't checked for a plain rename: the VFS has.
#[allow(clippy::too_many_arguments)]
pub fn rename(
    t:        &TransAttempt<'_>,
    src_dir:  SubvolInum,
    src_hash: &HashInfo<'_>,
    dst_dir:  SubvolInum,
    dst_hash: &HashInfo<'_>,
    src_name: &OsStr,
    dst_name: &OsStr,
    mode:     RenameMode,
) -> Result<Renamed, BchError> {
    use self::RenameMode::*;

    let mut r = Renamed::default();
    let mut src_iter = BtreeIter::uninit(t.trans());
    let mut dst_iter = BtreeIter::uninit(t.trans());

    let src_lookup = maybe_casefold(t, src_hash, src_name)?;
    let old_src = {
        let k = str_hash::lookup::<Dirents>(t, &mut src_iter, src_hash, src_dir,
                                            src_lookup, BtreeIterFlags::INTENT)?;
        r.src_inum = lookup_target(t, src_dir, k)?;
        OldDirent::of(Dirent::from(k))
    };

    let dst_lookup = maybe_casefold(t, dst_hash, dst_name)?;
    let dst_hashed = pos(dst_dir.inum, hash(dst_hash, dst_lookup));

    let old_dst = if mode == BCH_RENAME {
        str_hash::hole::<Dirents>(t, &mut dst_iter, dst_hash, dst_dir, dst_lookup)?;
        None
    } else {
        let k = str_hash::lookup::<Dirents>(t, &mut dst_iter, dst_hash, dst_dir,
                                            dst_lookup, BtreeIterFlags::INTENT)?;
        r.dst_inum = lookup_target(t, dst_dir, k)?;
        Some(OldDirent::of(Dirent::from(k)))
    };

    let src_pos = src_iter.pos();
    let dst_pos = dst_iter.pos();

    if mode != BCH_RENAME_EXCHANGE {
        r.src_offset = dst_pos.offset;
    }

    let cf = |hash: &HashInfo<'_>, lookup| hash.cf_encoding.is_some().then_some(lookup);

    // Untyped, as new_src may be a deletion or a whiteout:
    let v = old_src.renamed(names(t, dst_hash, dst_name, cf(dst_hash, dst_lookup))?)?;
    let mut new_dst = t.alloc_dst(BkeyI::new(dst_pos, v))?.into_any();

    // Positions as the hash table orders them, by inode and offset:
    let le = |l: Bpos, r: Bpos| (l.inode, l.offset) <= (r.inode, r.offset);
    let lt = |l: Bpos, r: Bpos| (l.inode, l.offset) <  (r.inode, r.offset);

    let mut new_src = if mode == BCH_RENAME_EXCHANGE {
        let old_dst = old_dst.expect("exchange looked dst up");
        let v = old_dst.renamed(names(t, src_hash, src_name, cf(src_hash, src_lookup))?)?;
        Some(t.alloc_dst(BkeyI::new(src_pos, v))?.into_any())
    } else if le(dst_hashed, src_pos) && lt(src_pos, dst_pos) {
        // A hash collision for the new dst, and src - the key we're deleting -
        // is between dst's hashed slot and the slot it's going in: deleting
        // src would break the probe sequence.
        if mode == BCH_RENAME {
            // Not overwriting: new dst can go in src's slot instead.
            None
        } else {
            // Overwriting: new dst has to go where old dst is, so src gets a
            // whiteout.
            Some(str_hash::deletion(t, src_pos, true)?)
        }
    } else {
        let whiteout = str_hash::needs_whiteout::<Dirents>(t, src_hash, &src_iter)?;
        Some(str_hash::deletion(t, src_pos, whiteout)?)
    };

    let (new_src, new_dst_pos) = match new_src.take() {
        None => {
            new_dst.k.p = src_pos.into();
            (new_dst, src_pos)
        }
        Some(mut new_src) => {
            set_subvol_parent(&mut new_dst, dst_dir);
            if mode == BCH_RENAME_EXCHANGE {
                set_subvol_parent(&mut new_src, src_dir);
            }
            t.update(&dst_iter, new_dst, UpdateTriggerFlags::empty())?;
            (new_src, dst_pos)
        }
    };

    // A subvolume's dirent is deleted outright, not whited out in this
    // snapshot: there's only ever the one dirent for a subvolume, visible in
    // its parent - versions of it in other snapshots would only confuse fsck.
    let new_src_pos = new_src.k.p;
    let new_src_deleted = (&*new_src).is::<Deleted>();
    let delete_src = old_src.is_subvol() && new_src_pos.snapshot != old_src.snapshot;
    let delete_dst = old_dst.is_some_and(|o| o.is_subvol() && new_dst_pos.snapshot() != o.snapshot);

    if !delete_src || !new_src_deleted {
        t.update(&src_iter, new_src, UpdateTriggerFlags::empty())?;
    }

    if delete_src {
        src_iter.set_snapshot(old_src.snapshot);
        src_iter.traverse(t)?;
        t.delete_at(&src_iter, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    }

    if let Some(o) = old_dst.filter(|_| delete_dst) {
        dst_iter.set_snapshot(o.snapshot);
        dst_iter.traverse(t)?;
        t.delete_at(&dst_iter, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    }

    if mode == BCH_RENAME_EXCHANGE {
        r.src_offset = new_src_pos.offset;
    }
    r.dst_offset = new_dst_pos.offset;

    Ok(r)
}

// ── fsck ─────────────────────────────────────────────────────────────────

/// Delete the dirent at @pos, as fsck repair.
pub fn fsck_remove(t: &TransAttempt<'_>, pos: Bpos) -> Result<(), BchError> {
    let inum = pos.inode;
    let dir = t.fs().log().err_msg(inode::find_any_snapshot(t, inum),
                                   crate::message!("fetching inode {inum}"));
    let hash_info = str_hash::hash_info_init_unchecked(t.fs(), dir.as_ref()?); // not dir?, which copies it: rust-lang/rust#42047

    let mut iter = BtreeIter::new(t, Btree::dirents, pos, BtreeIterFlags::INTENT);
    iter.traverse(t)?;
    str_hash::delete_at::<Dirents>(t, &hash_info, &mut iter,
                                   UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}
