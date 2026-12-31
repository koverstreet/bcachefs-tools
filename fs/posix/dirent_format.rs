// SPDX-License-Identifier: GPL-2.0

//! A dirent's value: its layout, which C shares, making it, reading it, and
//! for kvdb, writing its fields.
//!
//! The value is two tagged unions. The target is an inode number, or for
//! d_type DT_SUBVOL a (child, parent) subvolume pair. The name block is the
//! name alone, its length implied by the value's size and NUL padding - or,
//! with d_casefold set, explicit lengths and the name followed by its
//! casefolded form, which is what the dirent is hashed and looked up by.
//!
//! Trust: nothing in a dirent value is trusted until it has passed validate,
//! and nothing but validate and to_text sees one that hasn't - keys read from
//! the btree were validated reading them in, and keys being committed are
//! validated at commit. So there are two ways to read a value: RawNames, which
//! takes nothing on faith and is for those two alone, and a Validated dirent's
//! names(), with nothing to check. A casefolded dirent's names are sections:
//! validate's check that they're short of the value's padding is C's, and the
//! sections' bounds with it.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BkeyI, BkeySC, In, KeyState, ValidateFlags, BkeyValidateFrom};
use crate::util::vstructs::{cast_plain, plain_bytes, InPlace, Unvalidated, Validated};
use crate::bkey_fsck_err_on;
use crate::btree::bkey_methods::{self, SetError, SetKey};
use crate::data_structures::dst_room::{collect, Cursor, DstInit};
use crate::format::Val;
use crate::errcode::{BchError, Errcode};
use crate::util::once_either::Either;
use crate::fs::Fs;
use crate::init::error::BkeyValidate;
use crate::typeinfo::AccessError;
use crate::types::{Le32, Le64};
use crate::util::os_str::{OsStr, OsStrExt};
use crate::util::Printbuf;
use cstruct_macros::{bitfield, stable_enum, tagged_union, whole, MaybeZeroable, Plain, TypeInfo, BitfieldMembers};
use nestify::nest;
use zerocopy::byteorder::little_endian as le;

// ── The value, which C shares ─────────────────────────────────────────────

/*
 * Dirents (and xattrs) have to implement string lookups; since our b-tree
 * doesn't support arbitrary length strings for the key, we instead index by a
 * 64 bit hash (currently truncated sha1) of the string, stored in the offset
 * field of the key - using linear probing to resolve hash collisions. This also
 * provides us with the readdir cookie posix requires.
 *
 * Linear probing requires us to use whiteouts for deletions, in the event of a
 * collision:
 */
nest! {
    #[sum_refinements::summand]
    #[whole(bkey, sections(name_block: [u8] to_end))]
    #[derive(Clone, Copy, MaybeZeroable, TypeInfo)]*
    #[derive(BitfieldMembers)]
    #[repr(C, align(8))]
    pub struct Dirent {
        pub v: Val,

        /* Target inode number: */
        #>[repr(C)]
        #>[derive(Plain)]
        pub target: pub union DirentTargetRaw {
            pub d_inum: Le64,
            /* DT_SUBVOL */
            #>[repr(C)]
            #>[derive(Plain)]
            pub subvol: pub struct DirentSubvol {
                pub d_child_subvol: Le32,
                pub d_parent_subvol: Le32,
            },
        },

        /*
         * Copy of mode bits 12-15 from the target inode - so userspace can get
         * the filetype without having to do a stat()
         */
        #[members]
        #>[derive(Clone, Copy, MaybeZeroable, TypeInfo)]-
        #>[bitfield(u8)]
        pub bits: pub struct DirentBits {
            #[bits(5)] d_type: DType,
            d_unused:   u2,
            d_casefold: bool,
        },

        /*
         * C's name block: a union of d_name[] and, with d_casefold set,
         * d_cf_name_block - the arms of DirentNames.
         */
    }
}

// A dirent's name block by d_casefold: the name alone, or the names'
// lengths, then the name and its casefolded form.
tagged_union! {
    in crate::posix::dirent_format;
    #[storage(crate::posix::dirent_format::Dirent)]
    #[tag(by crate::posix::dirent_format::dirent_casefold: u8)]
    #[size(header)]
    pub enum DirentNames {
        plain(crate::posix::dirent_format::DirentPlain) = 0,
        casefold(crate::posix::dirent_format::DirentCf) = 1,
    }
}

pub fn dirent_casefold<S: InPlace>(d: &Dirent<S>) -> u8 {
    u8::from(d.d_casefold())
}

/// The name block of a dirent whose name isn't casefolded: d_name, NUL
/// padded to the end of the value.
#[whole(sections(d_name: [u8] to_end))]
#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable, TypeInfo)]
pub struct DirentPlain {}

/// A casefolded dirent's: C's d_cf_name_block - the names' lengths, then the
/// name and its casefolded form, d_names[].
#[whole(sections(
    d_name:    [u8] len(d_name_len),
    d_cf_name: [u8] len(d_cf_name_len),
))]
#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable, TypeInfo)]
pub struct DirentCf {
    pub d_pad: u8,
    /*
     * C's padding, for __le16's alignment: zerocopy's le::U16 has
     * none. The block's __packed is the member's, not its type's.
     */
    pub __d_name_len_align: u8,
    pub d_name_len: le::U16,
    pub d_cf_name_len: le::U16,
}

/// What a dirent names: its target's file type, as the kernel's DT_* say it -
/// its mode's bits 12-15 - or a subvolume.
#[stable_enum(open)]
#[nr]
#[repr(u8)]
pub enum DType {
    unknown  = 0,
    fifo     = 1,
    chr      = 2,
    dir      = 4,
    blk      = 6,
    reg      = 8,
    lnk      = 10,
    sock     = 12,
    whiteout = 14,
    subvol   = 16,
}

pub const DIRENT_NAME_MAX: u32 = 512;

// ── The target ───────────────────────────────────────────────────────────

/// What a dirent names, and lists it as: an inode, of its file type, or for
/// DT_SUBVOL a subvolume (child) and the subvolume the dirent lives in
/// (parent).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirentTarget {
    Inode { inum: u64, d_type: DType },
    Subvol { child: u32, parent: u32 },
}

impl<S: InPlace> Dirent<S> {
    /// The inode number the dirent points at. Meaningless for a DT_SUBVOL
    /// dirent, which keeps subvolume IDs in the same space.
    pub fn d_inum(&self) -> u64 {
        cast_plain::<Le64>(plain_bytes(&self.target)).expect("an arm of the union").get()
    }

    /// The target, read through the half of the union d_type says is live.
    pub fn target(&self) -> DirentTarget {
        if self.d_type() == DType::subvol {
            let s = cast_plain::<DirentSubvol>(plain_bytes(&self.target)).expect("an arm of the union");
            DirentTarget::Subvol {
                child:  s.d_child_subvol.get(),
                parent: s.d_parent_subvol.get(),
            }
        } else {
            DirentTarget::Inode { inum: self.d_inum(), d_type: self.d_type() }
        }
    }
}

impl DirentTarget {
    /// As a dirent stores it, and the type the dirent lists it as.
    pub fn raw(self) -> (DirentTargetRaw, DType) {
        match self {
            DirentTarget::Inode { inum, d_type } => (DirentTargetRaw { d_inum: inum.into() }, d_type),
            DirentTarget::Subvol { child, parent } => (DirentTargetRaw {
                subvol: DirentSubvol { d_child_subvol: child.into(), d_parent_subvol: parent.into() },
            }, DType::subvol),
        }
    }
}

impl Dirent<Validated> {
    /// Point it at @target.
    pub fn set_target(&mut self, target: DirentTarget) {
        let (raw, d_type) = target.raw();
        self.target = raw;
        self.set_d_type(d_type);
    }

    /// Set the subvolume a DT_SUBVOL dirent lives in.
    pub fn set_parent_subvol(&mut self, subvol: u32) {
        assert_eq!(self.d_type(), DType::subvol);
        self.target.subvol.d_parent_subvol = subvol.into();
    }
}

impl Dirent {
    /// A dirent's value: pointing at @target, listed as its type, named
    /// @name. ENAMETOOLONG if the name is.
    pub fn new(target: DirentTarget, name: DirentName<'_>)
        -> Result<impl DstInit<In<Self, Validated>> + '_, BchError>
    {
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

        let head = DirentWhole { v: Val { __nothing: [] }, target, bits };
        Ok(match cf {
            None => Either::Left(collect::<In<Self, Validated>, DirentPlain<Validated>, _>(
                head, collect(DirentPlainWhole {}, name.iter().copied()))),
            Some(cf) => {
                let lens = DirentCfWhole {
                    d_pad:              0,
                    __d_name_len_align: 0,
                    d_name_len:         (name.len() as u16).into(),
                    d_cf_name_len:      (cf.len() as u16).into(),
                };
                Either::Right(collect::<In<Self, Validated>, DirentCf<Validated>, _>(
                    head, DirentCf::with_sections(lens, name.iter().copied(), cf.iter().copied())))
            }
        })
    }
}

// ── The names ────────────────────────────────────────────────────────────

/// A dirent's names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirentName<'k> {
    Plain(&'k OsStr),
    /// In a casefolded directory: the name as given, and the casefolded name
    /// the dirent is hashed and looked up by.
    Casefolded { name: &'k OsStr, cf: &'k OsStr },
}

impl<'k> DirentName<'k> {
    /// The name as given.
    pub fn name(&self) -> &'k OsStr {
        match *self {
            DirentName::Plain(name) | DirentName::Casefolded { name, .. } => name,
        }
    }

    /// The name the dirent is hashed and looked up by.
    pub fn lookup_name(&self) -> &'k OsStr {
        match *self {
            DirentName::Plain(name)            => name,
            DirentName::Casefolded { cf, .. }  => cf,
        }
    }
}

/// @names, a name block's tail, short of the NUL padding at the end of the
/// value. Padding is to a u64, so it's only ever in the last one; on a
/// damaged key it can reach back past the start of @names - C's unsigned
/// arithmetic wraps there, and empty names are what it means.
fn unpadded(mut names: &[u8]) -> &[u8] {
    for _ in 0..size_of::<u64>() {
        match names.split_last() {
            Some((0, rest)) => names = rest,
            _ => break,
        }
    }
    names
}

impl Dirent<Validated> {
    pub fn names(&self) -> DirentName<'_> {
        match self.typed().expect("a dirent's arm, as either d_casefold has one") {
            DirentNamesRef::plain(p) => DirentName::Plain(OsStr::from_bytes(unpadded(p.d_name()))),
            DirentNamesRef::casefold(c) => DirentName::Casefolded {
                name: OsStr::from_bytes(c.d_name()),
                cf:   OsStr::from_bytes(c.d_cf_name()),
            },
        }
    }
}

/// A dirent made one arm or the other - d_casefold set as it chooses - to
/// write its names.
impl<S: InPlace> Dirent<S> {
    pub fn plain_mut(&mut self) -> &mut DirentPlain<S> {
        self.set_d_casefold(false);
        self.arm_mut().expect("a plain dirent, as just made")
    }

    pub fn casefold_mut(&mut self) -> &mut DirentCf<S> {
        self.set_d_casefold(true);
        self.arm_mut().expect("a casefolded dirent, as just made")
    }
}

/// A dirent's name block as an unvalidated value describes it, for validate
/// and to_text - see the top of the file. The lengths are as stored, and
/// name() and cf() check them against the value.
pub struct RawNames<'k> {
    /// The value from the start of the name block to its end.
    block:        &'k [u8],
    /// The block short of the NUL padding at the end of the value.
    pub block_len: usize,
    pub casefold:  bool,
    pub name_len:  usize,
    /// 0 if not casefolded.
    pub cf_len:    usize,
}

impl<'k> RawNames<'k> {
    /// @k's, a dirent in any state.
    pub fn new<S: KeyState + InPlace>(k: BkeySC<'k, Dirent<S>>) -> Self {
        let (block, lens) = match k.v().typed().expect("a dirent's arm, as either d_casefold has one") {
            DirentNamesRef::plain(p) => (p.d_name(), None),
            DirentNamesRef::casefold(c) =>
                (c.tail_bytes(), Some((c.d_name_len.get() as usize, c.d_cf_name_len.get() as usize))),
        };
        let block_len = unpadded(block).len();
        let (name_len, cf_len) = lens.unwrap_or((block_len, 0));

        RawNames { block, block_len, casefold: lens.is_some(), name_len, cf_len }
    }

    /// The name, if it's within the value.
    pub fn name(&self) -> Option<&'k [u8]> {
        self.block.get(..self.name_len)
    }

    /// The casefolded name, if the dirent is casefolded and it's within the
    /// value.
    pub fn cf(&self) -> Option<&'k [u8]> {
        if !self.casefold {
            return None;
        }
        self.block.get(self.name_len..self.name_len + self.cf_len)
    }

    /// Both names, if they're within the value.
    pub fn names(&self) -> Option<DirentName<'k>> {
        let name = OsStr::from_bytes(self.name()?);
        Some(if self.casefold {
            DirentName::Casefolded { name, cf: OsStr::from_bytes(self.cf()?) }
        } else {
            DirentName::Plain(name)
        })
    }
}

// ── to_text ──────────────────────────────────────────────────────────────

/// @k, a dirent, as text. @k may not have passed validate - a name that
/// overruns the value is said to, not printed.
pub fn to_text(out: &mut Printbuf, k: BkeySC<'_, Dirent<Unvalidated>>) {
    let d = k.v();
    let raw = RawNames::new(k);

    let Some(name) = raw.name() else {
        write!(out, "(invalid, dirent name overruns value)");
        return;
    };
    out.write_bytes(name);

    if raw.casefold {
        write!(out, " (casefold ");
        match raw.cf() {
            Some(cf) => out.write_bytes(cf),
            None     => write!(out, "(invalid, lookup name overruns value)"),
        }
        write!(out, ")");
    }

    match d.target() {
        DirentTarget::Inode { inum, .. }       => write!(out, " -> {inum}"),
        DirentTarget::Subvol { child, parent } => write!(out, " -> {parent} -> {child}"),
    }

    write!(out, " type {}", d.d_type());
}

impl crate::btree::bkey::BkeyOps for Dirent {
    fn validate(v: &BkeyValidate<'_, '_, Dirent<Unvalidated>>) -> Result<(), BchError> {
        validate(v)
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Dirent<Unvalidated>>) {
        to_text(out, k)
    }
}

// ── Validate: where a dirent becomes trusted ─────────────────────────────

/// Check @v.k, a dirent: the error the key fails with, if it does.
///
/// Only new keys are held to DIRENT_NAME_MAX: it used to be bigger, and older
/// keys can have longer names.
pub fn validate(v: &BkeyValidate<'_, '_, Dirent<Unvalidated>>) -> Result<(), BchError> {
    let d = v.k.v();
    let raw = RawNames::new(v.k);

    bkey_fsck_err_on!(v, raw.name_len == 0, dirent_empty_name,
                      "empty name")?;

    bkey_fsck_err_on!(v, raw.name_len + raw.cf_len > raw.block_len, dirent_val_too_big,
                      "dirent names exceed bkey size ({} + {} > {})",
                      raw.name_len, raw.cf_len, raw.block_len)?;

    // Within the block, and so the value:
    let names = raw.names().expect("names within the name block");
    let name = names.name().as_bytes();

    bkey_fsck_err_on!(v, v.from.flags().contains(ValidateFlags::commit) &&
                      name.len() > DIRENT_NAME_MAX as usize,
                      dirent_name_too_long,
                      "dirent name too big ({} > {})", name.len(), DIRENT_NAME_MAX)?;

    bkey_fsck_err_on!(v, name.contains(&0), dirent_name_embedded_nul,
                      "dirent has stray data after name's NUL")?;

    bkey_fsck_err_on!(v, name == b"." || name == b"..", dirent_name_dot_or_dotdot,
                      "invalid name")?;

    bkey_fsck_err_on!(v, name.contains(&b'/'), dirent_name_has_slash,
                      "name with /")?;

    bkey_fsck_err_on!(v, d.d_type() != DType::subvol && d.d_inum() == v.k.k.p.inode,
                      dirent_to_itself,
                      "dirent points to own directory")?;

    if let DirentName::Casefolded { cf, .. } = names {
        let cf = cf.as_bytes();
        bkey_fsck_err_on!(v, v.from.from() == BkeyValidateFrom::commit &&
                          cf.len() > DIRENT_NAME_MAX as usize,
                          dirent_cf_name_too_big,
                          "dirent w/ cf name too big ({} > {})", cf.len(), DIRENT_NAME_MAX)?;

        bkey_fsck_err_on!(v, cf.contains(&0), dirent_stray_data_after_cf_name,
                          "dirent has stray data after cf name's NUL")?;
    }

    Ok(())
}

// ── Writing fields, for kvdb ─────────────────────────────────────────────

/// Set @field of dirent @k to @val, from text, for SetKey::set(): see
/// btree/bkey_methods.rs.
///
/// The target is a union tagged by d_type - d_inum, or (d_child_subvol,
/// d_parent_subvol) for DT_SUBVOL - and d_type is a C bitfield: typeinfo
/// reaches neither. Each of these writes exactly the field named, tag or not,
/// so a test can make them disagree. d_name rewrites the name, not casefolded,
/// and leaves the key where it is - at the old name's offset, which is the
/// point: a key at the wrong offset, or a duplicate of another name.
pub fn set_field<'p>(k: &mut SetKey, field: &'p str, val: &'p str)
    -> Result<(), SetError<'p>>
{
    let overflow = |bytes, val| SetError::Access {
        field,
        err: AccessError::Overflow { bytes, val },
    };

    if field == "d_name" {
        return set_name(k, val);
    }

    if !matches!(field, "d_type" | "d_inum" | "d_child_subvol" | "d_parent_subvol") {
        return k.set_fixed(field, val);
    }

    let v = bkey_methods::parse_val(k.k.type_, field, val)?;
    let (need, have) = (k.k.key_type().min_val_size(), k.k.val_bytes());
    let d = (&mut **k).arm::<Dirent>()
        .ok_or(SetError::Access { field, err: AccessError::OutOfBounds { need, have } })?
        .v_mut();

    match field {
        "d_type" => {
            if v >= 1 << 5 {
                return Err(SetError::Access {
                    field,
                    err: AccessError::BitsOverflow { bits: 5, val: v },
                });
            }
            d.set_d_type(DType(v as u8));
        }
        "d_inum" => d.target.d_inum = v.into(),
        _ => {
            let v = u32::try_from(v).map_err(|_| overflow(4, v))?;
            if field == "d_child_subvol" {
                d.target.subvol.d_child_subvol = v.into();
            } else {
                d.target.subvol.d_parent_subvol = v.into();
            }
        }
    }
    Ok(())
}

fn set_name<'p>(k: &mut SetKey, val: &'p str) -> Result<(), SetError<'p>> {
    if val.is_empty() {
        return Err(SetError::BadName { val });
    }

    let d = (&**k).arm::<Dirent>().expect("a dirent");
    let (h, target) = (d.k, d.v().target());
    let v = Dirent::new(target, DirentName::Plain(OsStr::from_bytes(val.as_bytes())))
        .map_err(|_| SetError::BadName { val })?;
    let Ok(()) = Cursor::set(k, BkeyI::with_header(h, v));
    Ok(())
}
