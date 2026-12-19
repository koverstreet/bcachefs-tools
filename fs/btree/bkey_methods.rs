// SPDX-License-Identifier: GPL-2.0

//! set(): assign a field of a key's value by name, from text.
//!
//! Reading is to_text(), the faithful rendering; set() is the write half, for
//! the debug tools and injection tests (kvdb). Fields are named and located by
//! typeinfo, and how depends on how the value is laid out:
//!
//!  - fixed layout: the field is written in place, in the value's bytes. A
//!    field past the end of a short value (an older format version) grows the
//!    value, zero-filled.
//!  - inodes: the varint-packed fields have no fixed position, so set() goes
//!    through the decoded form - inode::unpack(), assign in
//!    bch_inode_unpacked, inode::pack(). That writes inode_v3 whatever
//!    the key was, and can only produce what the packer produces:
//!    has_inode_opts, for one, is recomputed. The key stays where it is -
//!    bi_inum and bi_snapshot are just fields.
//!  - dirents: the target, d_type and the name aren't fields typeinfo can
//!    reach - dirent::set_field().
//!  - pointers, of any key with them: an entry's position depends on the
//!    entries before it, and the entries are C bitfields, which typeinfo
//!    doesn't describe - so ptrs[N].field, N counting only the pointers,
//!    found by the entry walk and set in place: ExtentPtr::set_field().
//!    The other entries - crcs, an extent's stripe_ptr - can't be set yet.
//!
//! A value is an integer (decimal, 0x hex, or negative), or for an
//! enum-coded field the codeword's name.

use core::fmt;
use crate::btree::{bkey::{prelude::*, AnyKey, BkeyI, BkeyP, BkeyS, BkeySC}, bkey_buf::copy_key,
    iter::{NoRoom, TransBkey}};
use crate::data::ptrs::{BkeyVPtrs, BkeyVPtrsEdit, Ptrs};
use crate::data_structures::dst_room::DstRoomIn;
use crate::format::{BkeyType, Bpos, Error, ErrorKeyReason, MetadataVersion};
use crate::fs::Fs;
use crate::posix::{dirent, inode::{self, InodeUnpacked}};
use crate::snapshots::format::{SnapshotState, SubvolumeState};
use crate::typeinfo::{self, AccessError, FieldRef, ResolveError, TypeInfo};
use crate::util::{names::{value_of, Names}, vstructs::Unvalidated};

/// A field holding an enum's codewords: the enum's names, and the codeword
/// each names.
#[derive(Clone, Copy)]
struct EnumField {
    names:    &'static [&'static str],
    codeword: fn(&str) -> Option<u64>,
}

pub enum SetError<'p> {
    Resolve(ResolveError<'p>),
    Access { field: &'p str, err: AccessError },
    BadValue { field: &'p str, val: &'p str, valid: Option<&'static [&'static str]> },
    NoRoom(NoRoom),
    /// A dirent name that isn't one: empty, or past DIRENT_NAME_MAX.
    BadName { val: &'p str },
    Unsupported { type_: u8 },
}

impl fmt::Display for SetError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetError::Resolve(e) => write!(f, "{e}"),
            SetError::Access { field, err } => write!(f, "{field}: {err}"),
            SetError::BadValue { field, val, valid: None } =>
                write!(f, "{field}: expected integer, got '{val}'"),
            SetError::BadValue { field, val, valid: Some(valid) } => {
                write!(f, "{field}: unknown value '{val}' (valid:")?;
                for name in *valid {
                    write!(f, " {name}")?;
                }
                write!(f, ")")
            }
            SetError::NoRoom(e) => write!(f, "{e}"),
            SetError::BadName { val } =>
                write!(f, "d_name: '{val}' isn't a valid dirent name"),
            SetError::Unsupported { type_ } =>
                write!(f, "setting fields of key type {type_} isn't supported"),
        }
    }
}

impl<'p> From<ResolveError<'p>> for SetError<'p> {
    fn from(e: ResolveError<'p>) -> Self {
        SetError::Resolve(e)
    }
}

impl From<NoRoom> for SetError<'_> {
    fn from(e: NoRoom) -> Self {
        SetError::NoRoom(e)
    }
}

/// The fields that hold enum codewords, and the enums' names; this goes away
/// when the format has a real schema.
fn field_enum(type_: u8, field: &str) -> Option<EnumField> {
    match (type_ as u32, field) {
        (ty, "state") if ty == BkeyType::snapshot.0 => Some(EnumField {
            names:    SnapshotState::NAMES,
            codeword: |s| value_of::<SnapshotState>(s).map(|v| v.0.into()),
        }),
        (ty, "state") if ty == BkeyType::subvolume.0 => Some(EnumField {
            names:    SubvolumeState::NAMES,
            codeword: |s| value_of::<SubvolumeState>(s).map(|v| v.0.into()),
        }),
        _ => None,
    }
}

/// An integer: decimal, 0x hex, or negative (two's complement).
pub fn parse_int(s: &str) -> Option<u64> {
    if let Some(h) = s.strip_prefix("0x") {
        u64::from_str_radix(h, 16).ok()
    } else if s.starts_with('-') {
        s.parse::<i64>().ok().map(|v| v as u64)
    } else {
        s.parse::<u64>().ok()
    }
}

pub(crate) fn parse_val<'p>(type_: u8, field: &'p str, val: &'p str) -> Result<u64, SetError<'p>> {
    if let Some(v) = parse_int(val) {
        return Ok(v);
    }

    let e = field_enum(type_, field);
    e.and_then(|e| (e.codeword)(val))
        .ok_or(SetError::BadValue { field, val, valid: e.map(|e| e.names) })
}

fn write<'p>(buf: &mut [u8], field: &'p str, target: &FieldRef, v: u64)
    -> Result<(), SetError<'p>>
{
    typeinfo::write_scalar(buf, target, v).map_err(|err| SetError::Access { field, err })
}

impl TransBkey<'_, '_> {
    /// Made an error key, saying @err if the filesystem's version allows it:
    pub fn set_error(&mut self, fs: &Fs, err: ErrorKeyReason) {
        if fs.request_incompat_feature(
            MetadataVersion::extented_key_type_error).is_ok() {
            let mut e = BkeyI::<Error>::new_at(self.k());
            e.v.err = err.into();
            self.reassemble(BkeySC::<Error>::from(&e).into()).unwrap_or_else(|e| panic!("an error key: {e}"));
        } else {
            let k = self.k_mut();
            k.set_key_type(BkeyType::error);
            k.set_val_bytes(0);
        }
    }
}

/// A key to set() fields of: Unvalidated - what's written needn't validate,
/// and may be meant not to - in room for any key's u64s.
pub type SetKey = DstRoomIn<AnyKey<Unvalidated>, [u64; u8::MAX as usize]>;

#[cstruct_macros::incoherent]
impl SetKey {
    /// A copy of @k.
    pub fn of(k: BkeySC<'_>) -> Self {
        let mut s = SetKey::default();
        copy_key(s.storage_mut(), k.k, k.val_bytes());
        s
    }

    /// A new key of type @ty at @pos, its value @val_bytes of zeroes, to the
    /// u64.
    pub fn new(ty: BkeyType, pos: Bpos, val_bytes: usize) -> Self {
        let mut s = SetKey::default();
        s.k.set_key_type(ty);
        s.k.p = pos.into();
        s.k.set_val_bytes(val_bytes.next_multiple_of(size_of::<u64>()));
        s
    }

    /// @field, to @val: a value grown to reach the field, or an inode repacked.
    pub fn set<'p>(&mut self, fs: &Fs, field: &'p str, val: &'p str)
        -> Result<(), SetError<'p>>
    {
        if field.starts_with("ptrs[") {
            self.set_ptr_field(fs, field, val)
        } else if let Some(k) = BkeySC::from(&**self).arm::<inode::Inodes>() {
            let u = inode::unpack(fs, k);
            self.set_inode(u, field, val)
        } else if self.k.type_ as u32 == BkeyType::dirent.0 {
            dirent::set_field(self, fs, field, val)
        } else {
            self.set_fixed(field, val)
        }
    }

    /// By the stored struct's field names: an inode isn't repacked, so what the
    /// packer recomputes (has_inode_opts) can be set wrong. For an inode, only
    /// bch_inode_v3's fixed fields.
    pub fn set_raw<'p>(&mut self, fs: &Fs, field: &'p str, val: &'p str) -> Result<(), SetError<'p>> {
        if field.starts_with("ptrs[") {
            self.set_ptr_field(fs, field, val)
        } else {
            self.set_fixed(field, val)
        }
    }

    /// ptrs[N].field: pointer N's, in place.
    fn set_ptr_field<'p>(&mut self, fs: &Fs, field: &'p str, val: &'p str) -> Result<(), SetError<'p>> {
        let type_ = self.k.type_;
        let (idx, sub) = field.strip_prefix("ptrs[").and_then(|f| f.split_once("]."))
            .ok_or(ResolveError::BadSyntax { at: field })?;
        let idx: usize = idx.parse().map_err(|_| ResolveError::BadSyntax { at: idx })?;
        let v = parse_val(type_, sub, val)?;

        let mut k = BkeyS::from(&mut **self).arm::<Ptrs>().ok_or(SetError::Unsupported { type_ })?;
        let n = k.ptrs(fs).count();
        let ptr = k.ptrs_mut(fs).nth(idx).ok_or(ResolveError::IndexOutOfBounds { field: "ptrs", idx, n })?;
        ptr.set_field(sub, v)
    }

    /// In place; also dirent::set_field()'s fallback.
    pub(crate) fn set_fixed<'p>(&mut self, field: &'p str, val: &'p str) -> Result<(), SetError<'p>> {
        let type_ = self.k.type_;
        let info = self.k.key_type().info().ok_or(SetError::Unsupported { type_ })?;
        let target = typeinfo::resolve_with_bits(info, field)?;
        let v = parse_val(type_, field, val)?;

        // grown to reach the field, if it doesn't
        let need_val_u64s = (target.offset + target.len).div_ceil(8);
        if self.k.val_bytes() < need_val_u64s * size_of::<u64>() {
            self.set_val_u64s(need_val_u64s)?;
        }

        write(BkeyS::from(&mut **self).into_val_bytes_mut(), field, &target, v)
    }

    /// Set @field of inode @u, unpacked from this key, and pack it back.
    fn set_inode<'p>(&mut self, mut u: InodeUnpacked, field: &'p str, val: &'p str)
        -> Result<(), SetError<'p>>
    {
        let target = typeinfo::resolve_with_bits(
            <InodeUnpacked as TypeInfo>::INFO, field)?;
        let v = parse_val(self.k.type_, field, val)?;

        let u_bytes = unsafe {
            core::slice::from_raw_parts_mut(&mut u as *mut _ as *mut u8,
                                            size_of::<InodeUnpacked>())
        };
        write(u_bytes, field, &target, v)?;

        let mut packed = inode::pack(&u);
        packed.k.p = self.k.p;

        // The packed key, header first - within the buffer pack() sized for it:
        let packed_u64s = <&BkeyP>::from(&*packed).as_slice();
        self.storage_mut()[..packed_u64s.len()].copy_from_slice(packed_u64s);
        Ok(())
    }
}
