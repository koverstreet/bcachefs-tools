// SPDX-License-Identifier: GPL-2.0

//! Inodes, what was inode.c: the on-disk formats and the unpacked form
//! everything else works with; lookups and writes; validate and to_text;
//! inode number allocation; the trigger; deleting inodes, from the VFS and at
//! recovery; and starting new ones.
//!
//! An inode is a key at (0, inum, snapshot) in the inodes btree, in one of
//! three versions. v1 packs its fields in its own big-endian encoding - or,
//! with INODEv1_NEW_VARINT, as varints; v2 as varints, with a journal_seq and
//! a 64 bit flags field; v3 moves size, sectors and version into fixed
//! fields, and the mode into the flags field. pack() writes only v3, so the
//! older versions go as their inodes are rewritten.
//!
//! Unpacking doesn't fail. The unpacked inode starts zeroed; a field that
//! doesn't decode is reported, and it and the fields after it stay zero,
//! with recovery passes scheduled for the fields a zero can't be left in.
//! The report is the key and what did unpack - never the value's to_text,
//! which unpacks it again.
//!
//! The flags field is more than flags: from bit 20 it holds the str_hash
//! type and the number of packed fields, and in v3 where they start and the
//! mode. Unpacked, bi_flags is the flags and the str_hash type, where the
//! packed versions have them. BCH_INODE_has_inode_opts is
//! pack()'s to maintain, from the option fields. With CONFIG_BCACHEFS_DEBUG,
//! pack() checks what it wrote unpacks back: the inode number, hash seed,
//! mode, sizes, version and every packed field.
//!
//! C calls in through the bch2_* exports, which keep C's signatures.
//! inode_opts.c - option inheritance and propagation - is still C, called
//! from here.

#![allow(non_camel_case_types)]

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, AnyVal, BkeyI, BkeyS,
    BkeySC, In, KeyWords, POS_MIN, SPOS_MAX, BkeyOps};
use crate::data_structures::dst_room::{collect, DstInit};
use sum_refinements::sum_refinement;
use crate::data_structures::dst_room::DstRoomIn;
use crate::os::{unicode::UnicodeMap, kernel::random_u64};
use crate::util::vstructs::{InPlace, Unsized, Unvalidated, Validated};
use crate::c;
use crate::util::errno::Errno;
use crate::data::reconcile::format::ExtentReconcile;
use crate::posix::dirent_format::DType;
use crate::posix::inode_format::{BLOCKDEV_INODE_MAX, Inode, InodeAllocCursor, InodeGeneration,
    InodeOptId, InodeV2, InodeV3, INODEv3_FIELDS_START_INITIAL, InodeFlags, BCH_INODE_FIELDS_v3};
use crate::opts::{InodeIoOpts, InodeOpts};
use crate::posix::logged_ops_format::LoggedOpsInum;
use crate::posix::dev::dev_t;
use crate::posix::mode::{umode_t, S_ISGID};
use crate::snapshots::{format::SubvolumeState, subvolume, subvolume::SubvolInum};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::{Fs, FsFlag};
use crate::posix::dirent::{self, DirentTarget};
use crate::posix::namei;
use crate::{message, ratelimit, trans_inconsistent, 
    fs_inconsistent, fsck_err, fsck_err_on, bkey_fsck_err_on, prt};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::util::{varint, Printbuf, ToText};
use core::mem::{offset_of, align_of, size_of};
use crate::btree::trigger::TriggerOp;
use crate::init::progress::Progress;
use crate::btree::iter::{
    BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags,
    TransAttempt, TransBkey, UpdateTriggerFlags,
};
use crate::btree::trans::TransGuard;
use crate::init::error::{id, BkeyValidate};
use crate::posix::inode_opts::InodeOpt;
use crate::util::refcount::TryRefcount;
use crate::posix::str_hash;
use crate::util::alloc::Vec;
use core::ops::ControlFlow;
use core::ffi::CStr;
use cstruct_macros::{bitfield, BitfieldMembers, MaybeZeroable, TypeInfo};
use crate::types::{Biased, IntRepr, Le64};
use crate::util::projections::Volatile;
use crate::format::{BkeyType, Bpos, Btree, MetadataVersion, SbFeature, Deleted, StrHashKind,
    Whiteout};

#[allow(non_camel_case_types)]
pub type u96 = u64;

// An inode field list, BCH_INODE_FIELDS_v2 or _v3, for m!: `places`, as
// m! { name (place) = bits, .. }, the way C uses them - each user defines its
// own m, as C code defines its own x() - a field's place in InodeUnpacked its
// name, an option's in its io_opts or opts; `typed`, as m! { [pre] (name, Type) .. },
// the fields with a type of their own.
macro_rules! inode_fields {
    (@ $k:ident $m:ident $pre:tt [$($t:tt)*] [$($p:tt)*] ($name:ident, $bits:tt, $s:ident.$o:ident) $($rest:tt)*) => {
        inode_fields! { @ $k $m $pre [$($t)*] [$($p)* $name ($s.$o) = $bits,] $($rest)* }
    };
    (@ $k:ident $m:ident $pre:tt [$($t:tt)*] [$($p:tt)*] ($name:ident, $bits:tt $(, $($ty:tt)+)?) $($rest:tt)*) => {
        inode_fields! { @ $k $m $pre [$($t)* $(($name, $($ty)+))?] [$($p)* $name ($name) = $bits,] $($rest)* }
    };
    (@ typed $m:ident [$($pre:tt)*] [$($t:tt)*] $p:tt) => { $m! { [$($pre)*] $($t)* } };
    (@ places $m:ident $pre:tt $t:tt [$($p:tt)*]) => { $m! { $($p)* } };
    ([$k:ident $m:ident $pre:tt] $($e:tt),* $(,)?) => { inode_fields! { @ $k $m $pre [] [] $($e)* } };
}

macro_rules! __bch_inode_unpacked {
    ([$($(#[$m:meta])* pub $f:ident: $ft:ty),* $(,)?] $(($_name:tt, $($_ty:tt)+))*) => { ::paste::paste! {
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, MaybeZeroable, TypeInfo, BitfieldMembers)]
        pub struct InodeUnpacked {
            $($(#[$m])* pub $f: $ft,)*
            $(pub $_name: $($_ty)+,)*
        }

        /// A bch_inode_unpacked shared - a VFS inode's ei_inode: written by
        /// one writer at a time, read without a lock, field by field - and
        /// laid out as it is, so C has it as one.
        #[repr(C)]
        #[derive(MaybeZeroable, TypeInfo, BitfieldMembers)]
        pub struct VolatileInodeUnpacked {
            $($(#[$m])* pub $f: Volatile<$ft>,)*
            $(pub $_name: Volatile<$($_ty)+>,)*
        }

        impl VolatileInodeUnpacked {
            /// Each field as it is: not all of them as of one moment, if
            /// it's written meanwhile.
            pub fn get(&self) -> InodeUnpacked {
                InodeUnpacked {
                    $($f: self.$f.get(),)*
                    $($_name: self.$_name.get(),)*
                }
            }

            /// By its one writer.
            pub fn set(&self, v: &InodeUnpacked) {
                $(self.$f.set(v.$f);)*
                $(self.$_name.set(v.$_name);)*
            }
        }

        const _: () = {
            assert!(size_of::<VolatileInodeUnpacked>() == size_of::<InodeUnpacked>());
            assert!(align_of::<VolatileInodeUnpacked>() == align_of::<InodeUnpacked>());
            $(assert!(offset_of!(VolatileInodeUnpacked, $f) == offset_of!(InodeUnpacked, $f));)*
            $(assert!(offset_of!(VolatileInodeUnpacked, $_name) == offset_of!(InodeUnpacked, $_name));)*
        };
    } };
}
BCH_INODE_FIELDS_v3!(inode_fields [typed __bch_inode_unpacked [
    pub bi_inum: u64,
    pub bi_snapshot: u32,
    pub bi_journal_seq: u64,
    pub bi_hash_seed: Le64,
    pub bi_size: u64,
    pub bi_sectors: u64,
    pub bi_version: u64,
    #[members]
    pub bi_flags: InodeUnpackedBiFlags,
    pub bi_mode: umode_t,
    pub io_opts: InodeIoOpts,
    pub opts: InodeOpts,
]]);

#[bitfield(u32)]
pub struct InodeUnpackedBiFlags {
    #[bits(20)]
    flags:    InodeFlags,
    #[bits(4)]
    str_hash: StrHashKind,
    __:       u8,
}

macro_rules! __V3_FIELDS_MAX_BYTES {
    ($(($_name:tt, $_bits:tt $(, $($_ty:tt)+)?)),* $(,)?) => {
        #[allow(non_upper_case_globals)]
        const V3_FIELDS_MAX_BYTES: usize = 0 + (0 $(+ 8 + (($_bits) as usize) / 8)*);
    };
}
BCH_INODE_FIELDS_v3!(__V3_FIELDS_MAX_BYTES);

#[allow(unused_macros)]
macro_rules! inode_fields_v2 { ($m:ident) => { crate::posix::inode_format::BCH_INODE_FIELDS_v2!(inode_fields [places $m []]) }; }
#[allow(unused_macros)]
macro_rules! inode_fields_v3 { ($m:ident) => { crate::posix::inode_format::BCH_INODE_FIELDS_v3!(inode_fields [places $m []]) }; }

// ── Packing ──────────────────────────────────────────────────────────────

/// Where an inode_v3's packed fields start, in its value - past the fixed
/// fields. Unpack reads them from here, not from INODEv3_FIELDS_START, as C
/// always has: the validate check on that field is all it's used for.
const V3_FIELDS_OFFSET: usize = <InodeV3<Validated> as Unsized>::TAIL;

/// The packed fields an inode's value ends with, decoded into @u: the first
/// @nr_fields, in inode_fields_v3!() order if @v3, else inode_fields_v2!(),
/// the rest left as they are. @decode reads one field, of so many bits, from
/// the start of a slice: its value and length. Err(the field number) at a
/// field that doesn't decode, or is too big for its bits or its field in @u.
#[allow(unused_assignments)]
fn unpack_fields(
    u:         &mut InodeUnpacked,
    v3:        bool,
    mut in_:   &[u8],
    nr_fields: usize,
    decode:    impl Fn(&[u8], u32) -> Option<(u128, usize)>,
) -> Result<(), usize> {
    let mut fieldnr = 0;

    macro_rules! fields {
        ($($name:ident ($($place:tt)+) = $bits:literal,)*) => {$(
            if fieldnr == nr_fields {
                return Ok(());
            }
            let (v, len) = decode(in_, $bits).ok_or(fieldnr)?;
            if v >> $bits != 0 {
                return Err(fieldnr);
            }
            u.$($place)+ = v.try_into().ok().and_then(IntRepr::try_from_bits).ok_or(fieldnr)?;
            in_ = &in_[len..];
            fieldnr += 1;
        )*};
    }

    if v3 {
        inode_fields_v3!(fields);
    } else {
        inode_fields_v2!(fields);
    }

    // XXX: signal if there were more fields than expected?
    Ok(())
}

/// One field as v2 and v3 pack them: a varint - two, low half first, for a
/// field wider than 64 bits.
fn varint_field(in_: &[u8], bits: u32) -> Option<(u128, usize)> {
    let (lo, mut len) = varint::decode(in_)?;
    let mut hi = 0;

    if bits > 64 {
        let (v, n) = varint::decode(&in_[len..])?;
        hi = v;
        len += n;
    }

    Some(((hi as u128) << 64 | lo as u128, len))
}

/// The original packing's field lengths, indexed by the first byte's leading
/// zeros.
const V1_FIELD_BYTES: [usize; 8] = [1, 2, 3, 4, 6, 8, 10, 13];

/// One field as the original packing has it: big endian, its length given by
/// the first byte's highest set bit - which isn't part of the value.
fn v1_field(in_: &[u8], _bits: u32) -> Option<(u128, usize)> {
    let first = *in_.first()?;
    if first == 0 {
        return None;
    }

    let lz = first.leading_zeros() as usize;
    let len = V1_FIELD_BYTES[lz];

    let mut be = [0u8; 16];
    be[16 - len..].copy_from_slice(in_.get(..len)?);
    be[16 - len] ^= 0x80 >> lz;

    Some((u128::from_be_bytes(be), len))
}

/// Unpack @k, reporting nothing: Err(what did unpack, and the field it
/// stopped at) if a field doesn't - it, and the fields after it, are left
/// zero.
// result_large_err: Ok is the same bch_inode_unpacked, so boxing Err would
// shrink nothing
#[allow(clippy::type_complexity, clippy::result_large_err)]
fn try_unpack(k: BkeySC<'_, Inodes<Unvalidated>>)
    -> Result<InodeUnpacked, (InodeUnpacked, usize)>
{
    let mut u = InodeUnpacked {
        bi_inum:     k.k.p.offset,
        bi_snapshot: k.k.p.snapshot,
        ..Default::default()
    };

    let val = k.val_bytes();
    let fields_at = |offset: usize| val.get(offset..).unwrap_or_default();

    let ret = match k.typed() {
        InodesTyped::inode_v3(i) => {
            let v = i.v();
            u.bi_journal_seq = v.bi_journal_seq.get();
            u.bi_hash_seed   = v.bi_hash_seed;
            u.set_flags(v.flags());
            u.set_str_hash(v.str_hash());
            u.bi_sectors     = v.bi_sectors.get();
            u.bi_size        = v.bi_size.get();
            u.bi_version     = v.bi_version.get();
            u.bi_mode        = umode_t(v.bi_flags.mode());

            unpack_fields(&mut u, true, fields_at(V3_FIELDS_OFFSET), v.nr_fields() as usize, varint_field)
        }
        InodesTyped::inode_v2(i) => {
            let v = i.v();
            u.bi_journal_seq = v.bi_journal_seq.get();
            u.bi_hash_seed   = v.bi_hash_seed;
            u.set_flags(v.flags());
            u.set_str_hash(v.str_hash());
            u.bi_mode        = umode_t(v.bi_mode.get());

            unpack_fields(&mut u, false, fields_at(<InodeV2<Validated> as Unsized>::TAIL),
                          v.nr_fields() as usize, varint_field)
        }
        InodesTyped::inode(i) => {
            let v = i.v();
            u.bi_hash_seed   = v.bi_hash_seed;
            u.set_flags(v.flags());
            u.set_str_hash(v.str_hash());
            u.bi_mode        = umode_t(v.bi_mode.get());

            let in_ = fields_at(<Inode<Validated> as Unsized>::TAIL);
            let nr_fields = v.nr_fields() as usize;

            if v.new_varint() {
                unpack_fields(&mut u, false, in_, nr_fields, varint_field)
            } else {
                unpack_fields(&mut u, false, in_, nr_fields, v1_field)
            }
        }
    };

    match ret {
        Ok(())       => Ok(u),
        Err(fieldnr) => Err((u, fieldnr)),
    }
}

/// Report that @k's packed fields stopped decoding at @fieldnr - @u has what
/// did - and schedule the recovery passes that check fields that can't be
/// left zero. Most can: zero is legal (bi_dir, bi_depth), or loses only
/// behaviour (timestamps, options). Printed only if a pass is newly
/// scheduled.
///
/// Not the value's to_text: an inode's unpacks it, and would fail here again.
#[cold]
fn unpack_error(fs: &Fs, k: BkeySC<'_, Inodes<Unvalidated>>, u: &InodeUnpacked,
                fieldnr: usize) {
    macro_rules! names {
        ($($name:ident $_place:tt = $bits:literal,)*) => { &[$(stringify!($name),)*] };
    }
    let names: &[&str] = if matches!(k.typed(), InodesTyped::inode_v3(_)) {
        inode_fields_v3!(names)
    } else {
        inode_fields_v2!(names)
    };

    let passes = [
        ("bi_nlink",         RecoveryPass::check_nlinks),
        ("bi_subvol",        RecoveryPass::check_subvols),
        ("bi_parent_subvol", RecoveryPass::check_subvolume_structure),
        // Dirent hashes depend on it - v2 doesn't have it:
        ("bi_casefold",      RecoveryPass::check_dirents),
    ];

    let mut msg = fs.log().msg();
    msg.set_suppressed(true);
    prt!(&mut msg, "inode unpack error at field {fieldnr} ({}) in {}\n", names[fieldnr], k.k);
    u.to_text(&mut msg);

    crate::init::error::count_fsck_err(fs, id::inode_unpack_error, &mut msg);

    for (field, pass) in passes {
        if names.iter().position(|n| *n == field).is_some_and(|i| fieldnr <= i) {
            // As C: unpack has no error to return.
            let _ = passes::run_explicit(fs, &mut msg, pass, RunRecoveryPassFlags::empty());
        }
    }
}

/// Unpack @k. A field that doesn't decode is reported, and left zero with the
/// fields after it.
// not inlined: the unpacked inode would be in the frame its lookup runs under
#[inline(never)]
pub fn unpack<'k>(fs: &Fs, k: impl Into<BkeySC<'k, Inodes<Unvalidated>>>) -> InodeUnpacked {
    let k = k.into();
    try_unpack(k).unwrap_or_else(|(u, fieldnr)| {
        unpack_error(fs, k, &u, fieldnr);
        u
    })
}

/// Room for an inode_v3 key: its fixed part, then every field at its biggest.
const INODE_ROOM_U64S: usize = (size_of::<BkeyI<InodeV3>>() + V3_FIELDS_MAX_BYTES).div_ceil(size_of::<u64>());

/// What pack() made, as an inode.
#[cfg(any(test, CONFIG_BCACHEFS_DEBUG))]
fn packed_sc(k: &BkeyI) -> BkeySC<'_, Inodes> {
    BkeySC::from(k).arm::<Inodes>().expect("pack() makes an inode")
}

impl InodeV3 {
    /// An inode_v3's value: @inode packed. It ends at the last nonzero field,
    /// and has_inode_opts is recomputed - packing is what maintains it.
    pub fn new(inode: &InodeUnpacked) -> impl DstInit<In<Self, Validated>> + '_ {
        let mut fields = [0u8; V3_FIELDS_MAX_BYTES];

        let (mut len, mut nr) = (0, 0);
        let (mut used_len, mut used_nr) = (0, 0);

        macro_rules! fields {
            ($($name:ident ($($place:tt)+) = $bits:literal,)*) => {$(
                let v: u64 = inode.$($place)+.into_bits().into();
                len += varint::encode(&mut fields[len..], v);
                if $bits > 64 {
                    len += varint::encode(&mut fields[len..], 0);
                }
                nr += 1;

                if v != 0 {
                    used_len = len;
                    used_nr  = nr;
                }
            )*};
        }
        inode_fields_v3!(fields);

        let mut flags = inode.flags();
        flags.set(InodeFlags::has_inode_opts, inode.has_opts());

        let mut v = InodeV3::default();
        v.bi_journal_seq = inode.bi_journal_seq.into();
        v.bi_hash_seed   = inode.bi_hash_seed;
        v.set_flags(flags);
        v.set_str_hash(inode.str_hash());
        v.bi_sectors     = inode.bi_sectors.into();
        v.bi_size        = inode.bi_size.into();
        v.bi_version     = inode.bi_version.into();
        v.set_mode(inode.bi_mode.0);
        v.set_fields_start((V3_FIELDS_OFFSET / 8) as u8);
        // Trailing zero fields are left off; what they encoded to is
        // zeroes, as the value's last u64 is padded with
        v.set_nr_fields(used_nr);

        collect(v.repr, fields.into_iter().take(used_len))
    }
}

/// @inode packed, as an inode_v3 key at snapshot 0 - the caller's to set.
pub fn pack(inode: &InodeUnpacked) -> DstRoomIn<BkeyI, KeyWords<INODE_ROOM_U64S>> {
    let out = DstRoomIn::from_key(BkeyI::new(pos(0, inode.bi_inum), InodeV3::new(inode)));

    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    {
        let u = try_unpack(packed_sc(&out).into())
            .unwrap_or_else(|(_, fieldnr)| panic!("packed inode doesn't unpack, at field {fieldnr}"));

        macro_rules! check {
            ($($($place:ident).+),*) => {$(
                assert_eq!(u.$($place).+, inode.$($place).+, concat!("packed inode's ", stringify!($($place).+)));
            )*};
        }
        check!(bi_inum, bi_hash_seed, bi_sectors, bi_size, bi_version, bi_mode);

        macro_rules! fields {
            ($($name:ident ($($place:ident).+) = $bits:literal,)*) => { check!($($($place).+),*); };
        }
        inode_fields_v3!(fields);
    }

    out
}

// ── Reading keys, without unpacking ──────────────────────────────────────

/// An inode's value, of any version, in any state: what makes its key type
/// one of Inodes' - an inode, of any version - and what every version has,
/// read without unpacking it, in whichever form it's held. A key armed to it
/// is a BkeySC<'_, Inodes>, BkeyS<'_, Inodes>, &BkeyI<Inodes>.
#[sum_refinement(AnyVal => Inodes)]
pub trait InodeVal<'a> {
    fn mode(self) -> umode_t;

    /// As bkey_inode_flags().
    fn flags(self) -> InodeFlags;
}

/// InodeVal, written without unpacking.
#[sum_refinement(AnyVal)]
pub trait InodeValMut<'a> {
    /// As bkey_inode_flags_set().
    fn set_flags(self, f: InodeFlags);
}

impl<'a, S: InPlace> InodeVal<'a> for &'a Inode<S> {
    fn mode(self) -> umode_t { umode_t(self.bi_mode.get()) }
    fn flags(self) -> InodeFlags { self.bi_flags.flags() }
}

impl<'a, S: InPlace> InodeVal<'a> for &'a InodeV2<S> {
    fn mode(self) -> umode_t { umode_t(self.bi_mode.get()) }
    fn flags(self) -> InodeFlags { self.bi_flags.flags() }
}

impl<'a, S: InPlace> InodeVal<'a> for &'a InodeV3<S> {
    fn mode(self) -> umode_t { umode_t(self.bi_flags.mode()) }
    fn flags(self) -> InodeFlags { self.bi_flags.flags() }
}

impl<'a, S: InPlace> InodeValMut<'a> for &'a mut Inode<S> {
    fn set_flags(self, f: InodeFlags) { self.bi_flags.set_flags(f) }
}

impl<'a, S: InPlace> InodeValMut<'a> for &'a mut InodeV2<S> {
    fn set_flags(self, f: InodeFlags) { self.bi_flags.set_flags(f) }
}

impl<'a, S: InPlace> InodeValMut<'a> for &'a mut InodeV3<S> {
    fn set_flags(self, f: InodeFlags) { self.bi_flags.set_flags(f) }
}

// ── Lookups and writes ───────────────────────────────────────────────────

/// The inode at @iter's position: ENOENT_inode if there isn't one.
fn peek_slot<'t>(t: &TransAttempt<'t>, iter: &mut BtreeIter<'t>)
    -> Result<InodeUnpacked, BchError>
{
    let k = iter.peek_slot(t)?.expect("a slot always has a key");
    let Some(k) = k.arm::<Inodes>() else {
        return Err(t.fs().err(Errcode::ENOENT_inode));
    };
    Ok(unpack(t.fs(), k))
}

/// Peek inode @inum as seen in @snapshot, through @iter: ENOENT_inode if it
/// isn't there. With @warn - C passes its __func__ - an error is logged,
/// naming it.
fn peek_snapshot<'a>(
    t:        &'a TransAttempt<'_>,
    iter:     &mut BtreeIter<'a>,
    inum:     SubvolInum,
    snapshot: u32,
    flags:    BtreeIterFlags,
    warn:     Option<&CStr>,
) -> Result<InodeUnpacked, BchError> {
    *iter = BtreeIter::new(t, Btree::inodes, spos(0, inum.inum, snapshot),
                           flags | BtreeIterFlags::CACHED);
    let ret = peek_slot(t, iter);

    match warn {
        Some(warn) => t.fs().log().err_msg(ret, message!("{}: looking up inum {}:{}:",
                                                         warn.to_str().unwrap_or("?"), inum.subvol, inum.inum)),
        None       => ret,
    }
}

/// As peek_snapshot(), in @inum's subvolume's snapshot.
pub(crate) fn peek_warn<'a>(
    t:     &'a TransAttempt<'_>,
    iter:  &mut BtreeIter<'a>,
    inum:  SubvolInum,
    flags: BtreeIterFlags,
    warn:  Option<&CStr>,
) -> Result<InodeUnpacked, BchError> {
    // C passes @warn on as the bool saying whether to warn:
    let snapshot = match warn {
        Some(_) => subvolume::lookup_live(t, inum.subvol)?.snapshot(),
        None    => subvolume::find_live(t, inum.subvol)?.snapshot(),
    };
    peek_snapshot(t, iter, inum, snapshot, flags, warn)
}

/// Peek inode @inum through @iter - for updating it through @iter.
/// ENOENT_inode if it isn't there.
pub fn peek<'a>(
    t:     &'a TransAttempt<'_>,
    iter:  &mut BtreeIter<'a>,
    inum:  SubvolInum,
    flags: BtreeIterFlags,
) -> Result<InodeUnpacked, BchError> {
    peek_warn(t, iter, inum, flags, None)
}

/// peek(), into @out: an inode its caller has room for, as namei's do.
pub fn peek_into<'a>(
    t:     &'a TransAttempt<'_>,
    iter:  &mut BtreeIter<'a>,
    inum:  SubvolInum,
    flags: BtreeIterFlags,
    out:   &mut InodeUnpacked,
) -> Result<(), BchError> {
    let found = peek(t, iter, inum, flags);
    found.as_ref()?; // not found?, which copies it: rust-lang/rust#42047
    *out = found.unwrap();
    Ok(())
}

/// peek_into(), as seen in @snapshot, without the warning.
pub fn peek_snapshot_into<'a>(
    t:        &'a TransAttempt<'_>,
    iter:     &mut BtreeIter<'a>,
    inum:     SubvolInum,
    snapshot: u32,
    flags:    BtreeIterFlags,
    out:      &mut InodeUnpacked,
) -> Result<(), BchError> {
    let found = peek_snapshot(t, iter, inum, snapshot, flags, None);
    found.as_ref()?; // not found?, which copies it: rust-lang/rust#42047
    *out = found.unwrap();
    Ok(())
}

/// Inode @inum as seen in @snapshot: ENOENT_inode if there's no inode there.
/// In the caller's transaction attempt.
pub fn find_by_inum_snapshot(
    t:        &TransAttempt<'_>,
    inum:     u64,
    snapshot: u32,
    flags:    BtreeIterFlags,
) -> Result<InodeUnpacked, BchError> {
    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, snapshot), flags);
    peek_slot(t, &mut iter)
}

/// Inode @inum, in its subvolume, as seen in @snapshot: an error logged,
/// naming @warn, if it isn't there. In
/// the caller's transaction attempt.
pub fn find_by_inum_in_snapshot(
    t:        &TransAttempt<'_>,
    inum:     SubvolInum,
    snapshot: u32,
    warn:     Option<&CStr>,
) -> Result<InodeUnpacked, BchError> {
    let mut iter = BtreeIter::uninit(t.trans());
    peek_snapshot(t, &mut iter, inum, snapshot, BtreeIterFlags::empty(), warn)
}

/// The inode @inum, in a transaction. An error is logged, naming @warn - pass
/// here!(), as C passes __func__. In the caller's transaction attempt.
pub fn find_by_inum_trans(
    t:    &TransAttempt<'_>,
    inum: SubvolInum,
    warn: &CStr,
) -> Result<InodeUnpacked, BchError> {
    let mut iter = BtreeIter::uninit(t.trans());
    peek_warn(t, &mut iter, inum, BtreeIterFlags::empty(), Some(warn))
}

/// find_by_inum_trans(), logging nothing.
pub fn find_by_inum_nowarn_trans(t: &TransAttempt<'_>, inum: SubvolInum)
    -> Result<InodeUnpacked, BchError>
{
    let mut iter = BtreeIter::uninit(t.trans());
    peek_warn(t, &mut iter, inum, BtreeIterFlags::empty(), None)
}

/// The inode @inum, in its own transaction.
pub fn find_by_inum(fs: &Fs, inum: SubvolInum) -> Result<InodeUnpacked, BchError> {
    let trans = crate::btree_trans!(fs);
    trans.lockrestart_do(|t| find_by_inum_trans(t, inum, c"find_by_inum"))
}

/// The oldest version of @inum that a key in @snapshot sees - the version all
/// the others take their hash info from. In the caller's transaction attempt.
///
/// Ancestors have higher snapshot IDs: walking up from @snapshot, the last
/// version that's an ancestor is the oldest. The first is the nearest -
/// @snapshot's own, if it has one.
pub fn find_oldest_snapshot(
    t:        &TransAttempt<'_>,
    inum:     u64,
    snapshot: u32,
) -> Result<InodeUnpacked, BchError> {
    let fs = t.fs();
    let mut root = None;

    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, snapshot),
                                  BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_norestart(t, |_, k| Ok(
        if k.k.p.offset != inum {
            ControlFlow::Break(())
        } else {
            if let Some(k) = k.arm::<Inodes>()
                .filter(|k| crate::snapshots::snapshot::is_ancestor(t, snapshot, k.k.p.snapshot)) {
                root = Some(unpack(fs, k));
            }
            ControlFlow::Continue(())
        }))?;

    root.ok_or_else(|| fs.err(Errcode::ENOENT_inode))
}

/// Any surviving version of @inum, in any snapshot - ancestor, descendant or
/// sibling. In the caller's transaction attempt.
///
/// Only for recovering the fields that are snapshot-invariant by
/// construction, i.e. hash info: every version of an inode must agree on
/// bi_hash_seed and the str_hash type, which is what
/// str_hash::repair_inode_hash_info() enforces. Anything that needs the
/// authoritative version wants find_oldest_snapshot() instead - a
/// descendant's other fields are not a valid stand-in for an ancestor's.
pub fn find_any_snapshot(t: &TransAttempt<'_>, inum: u64)
    -> Result<InodeUnpacked, BchError>
{
    let fs = t.fs();

    let mut iter = BtreeIter::new(t, Btree::inodes, pos(0, inum),
                                  BtreeIterFlags::ALL_SNAPSHOTS);
    let found = iter.find_max_norestart(t, spos(0, inum, u32::MAX), |_, k| Ok(k.is::<Inodes>()))?;
    let Some(k) = found.and_then(|k| k.arm::<Inodes>()) else {
        return fs.throw(Errcode::ENOENT_inode);
    };
    Ok(unpack(fs, k))
}

/// @inode packed, in transaction memory - at no snapshot, which is for the
/// caller to set: as pack().
fn pack_trans<'a, 't>(t: &'a TransAttempt<'t>, inode: &InodeUnpacked)
    -> Result<TransBkey<'a, 't>, BchError>
{
    t.bkey_copy(&*pack(inode))
}

/// Queue writing @inode back through @iter, which peeked it, with @flags.
pub fn write_flags<'t>(
    t:     &TransAttempt<'t>,
    iter:  &mut BtreeIter<'t>,
    inode: &mut InodeUnpacked,
    flags: UpdateTriggerFlags,
) -> Result<(), BchError> {
    let mut k = pack_trans(t, inode)?;
    k.k_mut().p.snapshot = iter.snapshot();
    t.update(iter, k, flags)
}

/// Queue writing @inode back through @iter, which peeked it.
pub fn write<'t>(
    t:     &TransAttempt<'t>,
    iter:  &mut BtreeIter<'t>,
    inode: &mut InodeUnpacked,
) -> Result<(), BchError> {
    write_flags(t, iter, inode, UpdateTriggerFlags::empty())
}

/// Queue writing back @inode, at its own snapshot, for fsck repair - the
/// caller commits.
pub fn fsck_write(t: &TransAttempt<'_>, inode: &mut InodeUnpacked)
    -> Result<(), BchError>
{
    let mut k = pack_trans(t, inode)?;
    k.k_mut().p.snapshot = inode.bi_snapshot;
    t.insert_with(Btree::inodes, k, BtreeIterFlags::CACHED,
                  UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

/// As fsck_write(), committed.
pub fn fsck_write_inode(trans: &BtreeTrans<'_>, inode: &mut InodeUnpacked)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    fs.log().err_fn(trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| fsck_write(t, inode)))
}

/// Write @inode, in its own commit, through the key cache, at snapshot
/// U32_MAX - the root snapshot a new filesystem starts with: for copying a
/// tree in at format time.
pub fn write_cached(fs: &Fs, inode: &InodeUnpacked) -> Result<(), BchError> {
    let mut packed = pack(inode);
    packed.k.p.snapshot = u32::MAX;
    fs.btree_insert(
        Btree::inodes,
        &*packed,
        None,
        CommitFlags::empty(),
        BtreeIterFlags::CACHED,
    )
}

/// @k, an inode of any version, as an inode_v3 - at no snapshot, as packing
/// leaves it - in transaction memory. ENOENT if it isn't an inode.
// not inlined: its unpacked inode would be a slot of every data write's index update
#[inline(never)]
pub fn to_v3<'a, 't>(t: &'a TransAttempt<'t>, k: &BkeyI) -> Result<TransBkey<'a, 't>, BchError> {
    let Some(k) = BkeySC::from(k).arm::<Inodes>() else {
        return t.fs().throw(Errcode::ENOENT_inode_to_v3_not_inode);
    };
    pack_trans(t, &unpack(t.fs(), k))
}

// ── Validate, to_text ────────────────────────────────────────────────────

/// What every inode version is validated for: its position - inode 0, and
/// above the block device range.
fn validate_pos(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    bkey_fsck_err_on!(v, v.k.k.p.inode != 0, inode_pos_inode_nonzero,
                      "nonzero k.p.inode")?;

    bkey_fsck_err_on!(v, v.k.k.p.offset < BLOCKDEV_INODE_MAX as u64,
                      inode_pos_blockdev_range, "fs inode in blockdev range")
}

/// A str_hash type that isn't one.
fn validate_str_hash(v: &BkeyValidate<'_, '_>, str_hash: StrHashKind) -> Result<(), BchError> {
    let (str_hash, nr) = (str_hash.0, StrHashKind::NR);
    bkey_fsck_err_on!(v, str_hash >= nr, inode_str_hash_invalid,
                      "invalid str hash type ({str_hash} >= {nr})")
}

#[cold]
fn inode_to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, Inodes<Unvalidated>>) {
    // with no filesystem - show-super's sb_clean - nothing to report a bad one to
    let inode = match fs {
        Some(fs) => unpack(fs, k),
        None     => try_unpack(k).unwrap_or_else(|(u, _)| u),
    };
    fields_to_text(out, &inode)
}

impl BkeyOps for Inode {
    fn validate(v: &BkeyValidate<'_, '_, Inode<Unvalidated>>) -> Result<(), BchError> {
        validate_str_hash(&v.into(), v.k.v().str_hash())?;
        validate_pos(&v.into())
    }

    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, Inode<Unvalidated>>) {
        inode_to_text(out, fs, k.into())
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::inode_v3);
}

impl BkeyOps for InodeV2 {
    fn validate(v: &BkeyValidate<'_, '_, InodeV2<Unvalidated>>) -> Result<(), BchError> {
        validate_str_hash(&v.into(), v.k.v().str_hash())?;
        validate_pos(&v.into())
    }

    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, InodeV2<Unvalidated>>) {
        inode_to_text(out, fs, k.into())
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::inode_v3);
}

/// The fields start past the fixed ones, within the value.
impl BkeyOps for InodeV3 {
    fn validate(v: &BkeyValidate<'_, '_, InodeV3<Unvalidated>>) -> Result<(), BchError> {
        let i = v.k.v();
        let start = i.fields_start() as u64;
        let min = INODEv3_FIELDS_START_INITIAL as u64;
        let max = v.k.k.u64s as u64 - crate::btree::bkey::BKEY_U64S as u64;

        bkey_fsck_err_on!(v, start < min || start > max, inode_v3_fields_start_bad,
                          "invalid fields_start (got {start}, min {min} max {max})")?;

        validate_str_hash(&v.into(), i.str_hash())?;
        validate_pos(&v.into())
    }

    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, InodeV3<Unvalidated>>) {
        inode_to_text(out, fs, k.into())
    }

    const TRIGGER: Option<BkeyType> = Some(BkeyType::inode_v3);

    fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        self::trigger(t, op)
    }
}

impl BkeyOps for InodeGeneration {
    fn validate(v: &BkeyValidate<'_, '_, InodeGeneration<Unvalidated>>) -> Result<(), BchError> {
        bkey_fsck_err_on!(v, v.k.k.p.inode != 0, inode_pos_inode_nonzero,
                          "nonzero k.p.inode")
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, InodeGeneration<Unvalidated>>) {
        let generation = k.v().bi_generation.get();
        write!(out, "generation: {generation}");
    }
}

/// @inode's fields, a line each, after a newline.
fn fields_to_text(out: &mut Printbuf, inode: &InodeUnpacked) {
    out.newline();

    writeln!(out, "mode={:o} ({})", inode.bi_mode, inode.bi_mode.d_type());

    write!(out, "flags=");
    inode.flags().to_text(out);
    writeln!(out, "({:x})", inode.bi_flags.into_bits());

    writeln!(out, "journal_seq={}", inode.bi_journal_seq);
    writeln!(out, "hash_seed={:x}", inode.bi_hash_seed);
    prt!(out, "hash_type={}\n", inode.str_hash());
    writeln!(out, "bi_size={}", inode.bi_size);
    writeln!(out, "bi_sectors={}", inode.bi_sectors);
    writeln!(out, "bi_version={}", inode.bi_version);

    macro_rules! field {
        ($($name:ident ($($place:tt)+) = $bits:literal,)*) => {
            $(writeln!(out, concat!(stringify!($name), "={}"), inode.$($place)+.into_bits());)*
        };
    }
    inode_fields_v3!(field);
}

impl ToText for InodeUnpacked {
    /// By number and snapshot, then its fields.
    fn to_text(&self, out: &mut Printbuf) {
        write!(out, "inum: {}:{} ", self.bi_inum, self.bi_snapshot);
        let mut out = out.indent(2);
        fields_to_text(&mut out, self);
    }
}

// ── Inode number allocation ──────────────────────────────────────────────
//
// Inode numbers are handed out from cursors, in the logged_ops btree at
// LOGGED_OPS_INUM_inode_cursors: cursor 0 for inodes below 2^31 - for
// inodes_32bit - and with shard_inode_numbers_bits, one per shard above
// that, so allocators in different threads don't contend on one cursor. A
// cursor that reaches the end of its range wraps, bumping its generation,
// which new inodes take - so a reused inode number gets a new generation.

/// Give each inode number shard a CPU, spread across the online CPUs, NUMA
/// nodes first - for the scheduler to keep a shard's allocations together.
/// Kernel only.
pub fn shard_cpu_init(fs: &Fs) {
    #[cfg(kernel)]
    {
        use crate::os::kernel::{cpumask_local_spread, nr_cpu_ids};
        use core::sync::atomic::Ordering::Relaxed;

        let bits = fs.opts().shard_inode_numbers_bits.get() as u32;
        if bits == 0 {
            return;
        }

        let shard_cpu = &fs.inode_shard_cpu;
        let nr_shards = 1usize << bits;
        // The option's range, up to 8 bits, keeps it within inode_shard_cpu[]:
        assert!(nr_shards <= shard_cpu.len(), "{nr_shards} inode number shards");

        for (shard, cpu) in shard_cpu[..nr_shards].iter().enumerate() {
            let c = cpumask_local_spread(shard as u32);
            cpu.store(if c < nr_cpu_ids() { c as u16 } else { 0 }, Relaxed);
        }
    }
    #[cfg(not(kernel))]
    let _ = fs;
}

/// The default for shard_inode_numbers_bits, when it isn't set.
///
/// Scales with @nr_cpus - doubled, for oversubscribed threads - capped so the
/// shard boundaries' btree nodes (four sharded btrees, a node per shard) stay
/// under 1% of the filesystem, and at 8, what the option and
/// inode_shard_cpu[] allow. One function for both the format-time default
/// and the kernel's rewrite of a legacy 0.
pub fn shard_bits_default(nr_cpus: u32, fs_size: u64, btree_node_bytes: u64) -> u32 {
    let cpu_bits = (nr_cpus.max(1) as u64 * 2).next_power_of_two().ilog2();

    // 2^bits * 4 * btree_node_bytes <= fs_size / 100
    //   =>  2^bits <= fs_size / (400 * btree_node_bytes)
    let denom = btree_node_bytes.wrapping_mul(400);
    let size_bits = if denom != 0 && fs_size >= denom { (fs_size / denom).ilog2() } else { 0 };

    cpu_bits.min(size_bits).min(8)
}

/// The inode numbers cursor @idx hands out: [min, max).
fn cursor_range(fs: &Fs, idx: u64) -> (u64, u64) {
    if idx == 0 {
        (BLOCKDEV_INODE_MAX as u64, i32::MAX as u64)
    } else {
        let shard = idx - 1;
        let bits = 63 - fs.opts().shard_inode_numbers_bits.get() as u32;

        ((shard << bits).max(i32::MAX as u64 + 1),
         (shard << bits) | !(u64::MAX << bits))
    }
}

/// The cursor to allocate from - below 2^31 with @is_32bit, otherwise this
/// thread's shard's - updated to its current shard bits, and to its range:
/// wrapped, a new generation, if it's at the end - not yet queued, with the
/// iterator to queue it at. Its range, too.
fn alloc_cursor_get<'a, 't>(t: &'a TransAttempt<'t>, is_32bit: bool)
    -> Result<(BtreeIter<'a>, TransBkey<'a, 't, InodeAllocCursor>, u64, u64), BchError>
{
    let fs = t.fs();
    let idx = if is_32bit { 0 } else { 1 + fs.inode_shard_idx() };
    let (min, max) = cursor_range(fs, idx);

    let cursor_pos = pos(LoggedOpsInum::LOGGED_OPS_INUM_inode_cursors.0 as u64, idx);

    let mut iter = BtreeIter::new(t, Btree::logged_ops, cursor_pos,
                                  BtreeIterFlags::INTENT | BtreeIterFlags::CACHED);
    let mut cursor = match iter.peek_slot_typed::<InodeAllocCursor>(t).found()? {
        Some(cursor) => t.bkey_make_mut_noupdate(cursor)?,
        // No cursor there yet:
        None => t.bkey_reassemble(BkeySC::<InodeAllocCursor>::from(&BkeyI::at(cursor_pos)))?,
    };

    let v = cursor.v_mut();
    v.bits = fs.opts().shard_inode_numbers_bits.get();

    if v.idx.get() < min {
        v.idx = min.into();
    }

    if v.idx.get() >= max {
        v.idx = min.into();
        v.generation = v.generation.get().wrapping_add(1).into();
    }

    Ok((iter, cursor, min, max))
}

/// Give @inode a free inode number in @snapshot, below 2^31 with @is_32bit,
/// and its generation, and leave @iter there, for creating it.
///
/// Free is no key, or an inode_generation key - left by a deleted inode -
/// visible in @snapshot; the new inode takes the higher of its generation
/// and the cursor's. From the cursor to the end of its range, then from the
/// start of it, once, in a new generation; ENOSPC_inode_create if it's full.
pub fn create<'a>(
    t:        &'a TransAttempt<'_>,
    iter:     &mut BtreeIter<'a>,
    inode:    &mut InodeUnpacked,
    snapshot: u32,
    is_32bit: bool,
) -> Result<(), BchError> {
    let fs = t.fs();
    let (cursor_iter, mut cursor_k, min, max) = alloc_cursor_get(t, is_32bit)?;
    let cursor = cursor_k.v_mut();

    let mut start = cursor.idx.get();
    let mut inum = start;

    *iter = BtreeIter::new(t, Btree::inodes, pos(0, inum),
                           BtreeIterFlags::ALL_SNAPSHOTS | BtreeIterFlags::INTENT);
    loop {
        while inum < max {
            // Free, and if so the generation a deleted inode left:
            let free = match iter.peek_max(t, spos(0, inum, u32::MAX))? {
                None => Some(0),
                Some(k) if k.is::<InodeGeneration>() &&
                           crate::snapshots::snapshot::is_ancestor(t, snapshot, k.k.p.snapshot) =>
                    Some((k.arm::<InodeGeneration>().expect("a generation").v().bi_generation).get()),
                Some(_) => None,
            };

            if let Some(generation) = free {
                inode.bi_inum       = inum;
                inode.bi_generation = cursor.generation.get().max(generation);
                cursor.idx          = (inum + 1).into();

                iter.set_pos(spos(0, inum, snapshot));
                iter.traverse(t)?;
                return t.update(&cursor_iter, cursor_k, UpdateTriggerFlags::empty());
            }

            inum += 1;
            iter.set_pos(pos(0, inum));
        }

        if start == min {
            return Err(fs.err(Errcode::ENOSPC_inode_create));
        }

        // Retry from start
        start = min;
        inum = min;
        iter.set_pos(pos(0, inum));
        cursor.generation = cursor.generation.get().wrapping_add(1).into();
    }
}

impl BkeyOps for InodeAllocCursor {
    fn validate(v: &BkeyValidate<'_, '_, InodeAllocCursor<Unvalidated>>) -> Result<(), BchError> {
        bkey_fsck_err_on!(v, v.k.k.p.inode != LoggedOpsInum::LOGGED_OPS_INUM_inode_cursors.0 as u64,
                          inode_alloc_cursor_inode_bad, "k.p.inode bad")
    }

    /// The cursor, and the range it hands out.
    #[cold]
    fn to_text(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, InodeAllocCursor<Unvalidated>>) {
        let v = k.v();
        let idx = v.idx.get();

        // the range is the filesystem's options'
        if let Some(fs) = fs {
            let (min, max) = cursor_range(fs, k.k.p.offset);
            write!(out, "min {min} max {max} consumed {} ", idx.wrapping_sub(min));
        }
        write!(out, "idx {idx} generation {}", v.generation.get());
    }
}

// ── Versions in other snapshots, and the trigger ─────────────────────────
//
// An inode has a version in each snapshot it was changed in. The oldest
// version a snapshot sees is its "parent"; BCH_INODE_has_child_snapshot,
// on a version, says some descendant snapshot has its own. The trigger
// keeps that flag, the inode count, and the deleted_inodes btree - an
// entry for every unlinked inode that no descendant still has - up to date.

/// An unlinked inode that no descendant snapshot has a version of: one to
/// delete. As bkey_is_unlinked_inode().
pub(crate) fn to_delete(flags: InodeFlags) -> bool {
    flags.contains(InodeFlags::unlinked) && !flags.contains(InodeFlags::has_child_snapshot)
}

/// The version of the inode at @p that @p's snapshot inherited - the oldest
/// ancestor's - through @iter, left at it; None if there's none. Skips
/// non-inode keys, going on up from each.
fn snapshot_parent<'i, 'a>(
    t:     &'a TransAttempt<'_>,
    iter:  &'i mut BtreeIter<'a>,
    mut p: Bpos,
) -> Result<Option<BkeySC<'i, Inodes>>, BchError> {
    loop {
        *iter = BtreeIter::new(t, Btree::inodes, p.successor(),
                               BtreeIterFlags::ALL_SNAPSHOTS);

        let snapshot = p.snapshot();
        let Some(k) = iter.find_max_norestart(t, spos(p.inode, p.offset, u32::MAX), |_, k| {
            Ok(crate::snapshots::snapshot::is_ancestor(t, snapshot, k.k.p.snapshot))
        })? else {
            return Ok(None);
        };

        p = k.k.p.into();
        if let Some(k) = k.arm::<Inodes>() {
            // Polonius: @iter isn't touched again.
            return Ok(Some(unsafe { crate::btree::iter::polonius_key(k) }));
        }
    }
}

/// Whether the inode at @pos has versions in descendant snapshots - only
/// looked for if @pos's snapshot has any. In the caller's transaction
/// attempt.
pub fn has_child_snapshots(t: &TransAttempt<'_>, p: Bpos) -> Result<bool, BchError> {
    // As C: if leafness can't be told, look.
    if let Ok(true) = t.fs().snapshots.is_leaf(p.snapshot()) {
        return Ok(false);
    }

    let mut iter = BtreeIter::new(t, Btree::inodes, pos(0, p.offset),
                                  BtreeIterFlags::ALL_SNAPSHOTS);
    let found = iter.find_max_norestart(t, p.predecessor(), |_, k| {
        Ok(crate::snapshots::snapshot::is_ancestor(t, k.k.p.snapshot, p.snapshot()) &&
           k.is::<Inodes>())
    })?;
    Ok(found.is_some())
}

/// Sets has_child_snapshot on @k, an inode being written in this snapshot for
/// the first time, to whether this snapshot's descendants have versions of it.
/// @k is a copy of the version it inherited, whose flag is about that
/// version's snapshot, not this one.
fn set_has_child_snapshot(t: &TransAttempt<'_>, k: BkeyS<'_, Inodes>) -> Result<(), BchError> {
    let have_child = has_child_snapshots(t, k.k.p.into())?;

    let mut f = k.as_sc().flags();
    if have_child != f.contains(InodeFlags::has_child_snapshot) {
        f.set(InodeFlags::has_child_snapshot, have_child);
        k.set_flags(f);
    }
    Ok(())
}

/// The inode at @p was made or deleted: the version it inherited, in an
/// ancestor, has a child snapshot version - or with @have_child false, may
/// no longer. As update_parent_inode_has_children().
fn update_parent_has_children(t: &TransAttempt<'_>, p: Bpos, have_child: bool)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::uninit(t.trans());
    let Some(k) = snapshot_parent(t, &mut iter, p)? else { return Ok(()) };

    if !have_child && has_child_snapshots(t, k.k.p.into())? {
        return Ok(());
    }

    let mut f = k.flags();
    if have_child != f.contains(InodeFlags::has_child_snapshot) {
        // As bkey_make_mut(): a copy, queued as the update.
        let mut u = t.bkey_make_mut_noupdate(k)?;
        f.set(InodeFlags::has_child_snapshot, have_child);
        u.as_s().set_flags(f);
        t.update(&iter, u, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    }
    Ok(())
}

/// The inode keys' trigger.
///
///  - Atomic, on insert: the inode's journal seq, for fsync, raised to the
///    one it's committed in.
///  - Transactional or gc: the inode count goes up or down.
///  - Transactional, in this order:
///    1. a version first written in this snapshot gets its own
///       has_child_snapshot;
///    2. from the final old and new keys, the inode goes on the deleted_inodes
///       list if it's now unlinked and not kept by a descendant, at a leaf
///       snapshot, and comes off it when that's no longer true;
///    3. an inode made or deleted in a snapshot with a parent updates
///       has_child_snapshot on the version it inherited.
pub fn trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    let fs = t.fs();

    if op.flags.contains(UpdateTriggerFlags::ATOMIC) &&
       op.flags.contains(UpdateTriggerFlags::INSERT) {
        let seq = t.journal_res_seq();
        assert!(seq != 0, "atomic trigger without a journal reservation");
        let p = op.new.k().p;
        fs.inode_cache.journal_seq_update(fs, p.offset, p.snapshot, seq);
    }

    let nr = op.new.is::<Inodes>() as i64 - op.old.is::<Inodes>() as i64;
    if op.flags.intersects(UpdateTriggerFlags::TRANSACTIONAL | UpdateTriggerFlags::GC) && nr != 0 {
        crate::alloc::accounting::add(t, crate::alloc::accounting::NrInodes {}, crate::alloc::accounting::NrInodesCounters { nr },
                               op.flags.contains(UpdateTriggerFlags::GC))?;
    }

    if op.flags.contains(UpdateTriggerFlags::TRANSACTIONAL) {
        // An inode first written in this snapshot is a copy of the version it
        // inherited, has_child_snapshot included. Make the flag its own first:
        // whether it goes on the deleted_inodes list, below, depends on it.
        // Otherwise unlinking a file whose inherited version has a child
        // snapshot leaves it off the list
        if nr > 0 {
            set_has_child_snapshot(t, op.new.as_s().arm::<Inodes>().expect("an inode made"))?;
        }

        let leaf = fs.snapshots.is_leaf(op.new.k().p.snapshot).unwrap_or(true);
        let on_list = |k: BkeySC<'_>| leaf && k.arm::<Inodes>().is_some_and(|k| to_delete(k.flags()));
        let (was, is) = (on_list(op.old), on_list(op.new.as_sc()));
        if was != is {
            t.bit_mod_buffered(Btree::deleted_inodes, op.new.k().p.into(), is)?;
        }

        // Creating or deleting an inode at this snapshot ID, with maybe an
        // inode in a parent snapshot ID: we might need to set or clear the
        // has_child_snapshot flag on the parent - an update of its own, whose
        // trigger updates its place on the deleted_inodes list.
        if nr != 0 && fs.snapshots.parent(op.new.k().p.snapshot).is_some() {
            update_parent_has_children(t, op.new.k().p.into(), nr > 0)?;
        }
    }

    Ok(())
}

// ── Deleting inodes ──────────────────────────────────────────────────────
//
// The VFS deletes an inode it's done with through rm(); delete_dead_inodes()
// deletes those on the deleted_inodes list, at recovery. Either way,
// versions in ancestor snapshots go too, once nothing else sees them.

/// What's done with an inode on the deleted_inodes list.
enum DeadInode {
    Keep,
    Delete,
    /// It's the root of a subvolume still unlinked: the subvolume's deletion
    /// didn't finish.
    DeleteSubvolume(u32),
}

/// Whether inode @p may be deleted, unpacking it into @inode: an error, as
/// to why not, if not. As may_delete_deleted_inode().
///
/// From the deleted_inodes sweep - @from_deleted_inodes - a list entry for
/// an inode that shouldn't be on it is an fsck error, and comes off; Keep
/// then, and for an inode left on a clean filesystem that fsck says to leave.
/// A has_child_snapshot flag found missing is set: from rm(), that's
/// committed, and an error.
fn may_delete_deleted_inode(
    t:                   &TransAttempt<'_>,
    p:                   Bpos,
    inode:               &mut InodeUnpacked,
    from_deleted_inodes: bool,
) -> Result<DeadInode, BchError> {

    let fs = t.fs();
    let delete = || t.bit_mod_buffered(Btree::deleted_inodes, p, false).map(|_| DeadInode::Keep);

    if from_deleted_inodes && !fs.snapshots.is_leaf(p.snapshot()).unwrap_or(true) {
        return delete();
    }

    let mut iter = BtreeIter::new(t, Btree::inodes, p, BtreeIterFlags::CACHED);
    let k = iter.peek_slot(t)?.expect("a slot always has a key");
    let k_pos = Bpos::from(k.k.p);

    let k = k.arm::<Inodes>();
    if fsck_err_on!(t, from_deleted_inodes && k.is_none(), deleted_inode_missing,
                    "nonexistent inode {}:{} in deleted_inodes btree", p.offset, p.snapshot())? {
        return delete();
    }
    let Some(k) = k else {
        return Err(fs.err(Errcode::ENOENT_inode));
    };

    *inode = unpack(fs, k);

    // Subvolume roots are deleted by the subvolume deletion path, never the
    // inode reaper (see is_subvolume_root()): unlinking a subvolume puts its
    // root on the list, and the snapshot sweep deleting the root takes it
    // off. A subvolume still unlinked here was never deleted - the delete
    // worker's list is in memory - so it's deleted now:
    if inode.is_subvolume_root() {
        if !from_deleted_inodes {
            return Err(fs.err(Errcode::inode_is_subvolume_root));
        }
        return Ok(if subvolume::is_unlinked(t, inode.bi_subvol)? {
            DeadInode::DeleteSubvolume(inode.bi_subvol)
        } else {
            DeadInode::Keep
        });
    }

    if inode.is_dir() {
        let ret = dirent::empty_dir_snapshot(t, p.offset, 0, p.snapshot());
        let not_empty = matches!(&ret, Err(e) if e.matches(Errno::ENOTEMPTY));
        if fsck_err_on!(t, from_deleted_inodes && not_empty, deleted_inode_is_dir,
                        "non empty directory {}:{} in deleted_inodes btree",
                        p.offset, p.snapshot())? {
            return delete();
        }
        ret?;
    }

    let not_unlinked = (!inode.flag(InodeFlags::unlinked))
        .then(|| fs.err(Errcode::inode_not_unlinked));
    if fsck_err_on!(t, from_deleted_inodes && not_unlinked.is_some(), deleted_inode_not_unlinked,
                    "non-deleted inode {}:{} in deleted_inodes btree", p.offset, p.snapshot())? {
        return delete();
    }
    if let Some(e) = not_unlinked {
        return Err(e);
    }

    let has_child = inode.flag(InodeFlags::has_child_snapshot)
        .then(|| fs.err(Errcode::inode_has_child_snapshot));
    if fsck_err_on!(t, from_deleted_inodes && has_child.is_some(),
                    deleted_inode_has_child_snapshots,
                    "inode with child snapshots {}:{} in deleted_inodes btree",
                    p.offset, p.snapshot())? {
        return delete();
    }
    if let Some(e) = has_child {
        return Err(e);
    }

    if has_child_snapshots(t, k_pos)? {
        if fsck_err!(t, inode_has_child_snapshots_wrong,
                     "inode has_child_snapshots flag wrong (should be set)\n{}", inode)? {
            inode.set_flag(InodeFlags::has_child_snapshot, true);
            fsck_write(t, inode)?;
        }

        if !from_deleted_inodes {
            t.commit(None, CommitFlags::NO_ENOSPC)?;
            return Err(fs.err(Errcode::inode_has_child_snapshot));
        }

        return delete();
    }

    if from_deleted_inodes {
        // Don't warn about deleted inodes from tmpdirs; those are supposed
        // to get deleted every mount.
        if fs.flags.get(FsFlag::clean_recovery) &&
           !inode.tmpdir() &&
           !fsck_err!(t, deleted_inode_but_clean,
                      "filesystem marked as clean but have deleted inode {}:{}",
                      p.offset, p.snapshot())? {
            return Ok(DeadInode::Keep);
        }

        return Ok(DeadInode::Delete);
    }

    Ok(DeadInode::Keep)
}

/// may_delete_deleted_inode(), for inode @inum: as may_delete_deleted_inum().
fn may_delete_deleted_inum(t: &TransAttempt<'_>, inum: SubvolInum,
                           inode: &mut InodeUnpacked) -> Result<DeadInode, BchError> {
    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    may_delete_deleted_inode(t, spos(0, inum.inum, snapshot), inode, false)
}

/// Delete inode @inum's keys in @btree, a commit each. An extent is deleted
/// whole.
fn delete_keys(trans: &TransGuard<'_>, inum: SubvolInum, btree: Btree)
    -> Result<(), BchError>
{
    let fs = trans.fs();

    // Deleting a compressed extent that straddles a snapshot boundary splits
    // it, and the commit charges the split's extra_disk_res to our disk
    // reservation - so pass one in, or that charge dereferences a NULL
    // disk_reservation.
    let res = crate::alloc::capacity::DiskReservation::new(fs);

    let mut iter = BtreeIter::new(trans, btree, pos(inum.inum, 0),
                                  BtreeIterFlags::INTENT | BtreeIterFlags::TRIM);

    subvolume::for_each_in_subvolume_max_commit(trans, &mut iter, pos(inum.inum, u64::MAX), inum.subvol,
                                                BtreeIterFlags::empty(), Some(&res), CommitFlags::NO_ENOSPC,
                                                |t, iter, k| {
        let mut delete = t.alloc_dst(BkeyI::new(iter.pos(), Deleted::default()))?;
        if iter.is_extents() {
            delete.k_mut().resize(k.k.size);
        }
        t.update(iter, delete, UpdateTriggerFlags::empty())
    })
}

/// Delete the inode @inum's key, and its damage record; its snapshot. It not
/// being there is an inconsistency.
fn rm_trans(t: &TransAttempt<'_>, inum: SubvolInum) -> Result<u32, BchError> {
    let fs = t.fs();
    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();

    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum.inum, snapshot),
                                  BtreeIterFlags::INTENT | BtreeIterFlags::CACHED);
    let is_inode = iter.peek_slot(t)?.expect("a slot always has a key").is::<Inodes>();

    if !is_inode {
        fs_inconsistent!(fs, "inode {}:{} not found when deleting", inum.inum, snapshot);
        return Err(fs.err(Errcode::ENOENT_inode));
    }

    t.delete_at(&iter, UpdateTriggerFlags::empty())?;
    crate::init::damage::delete(t, inum.inum, snapshot)?;
    Ok(snapshot)
}

/// Delete inode @inum, which the VFS is done with - its keys, then it, then
/// the versions in ancestor snapshots nothing else sees. The VFS asking for
/// an inode that may not be deleted is a bug, logged with the inode, and
/// counted.
pub fn rm(fs: &Fs, inum: SubvolInum) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);

    let mut inode = InodeUnpacked::default();
    let mut ret = trans.lockrestart_do(|t| may_delete_deleted_inum(t, inum, &mut inode));

    // Its subvolume is being deleted: the snapshot sweep takes its keys
    if matches!(&ret, Err(e) if e.matches(Errcode::ESTALE_subvolume_revoked)) {
        return Ok(());
    }

    if matches!(&ret, Err(e) if !e.matches(Errno::EIO) && !e.matches(Errno::EROFS)) {
        let mut buf = Printbuf::new();
        writeln!(buf, "VFS incorrectly tried to delete inode");
        {
            let mut buf = buf.indent(2);
            // For the message: not finding the path isn't an error.
            let _ = trans.lockrestart_do(|t| crate::posix::namei::inum_to_path(t, inum, &mut buf));
            buf.newline();
            inode.to_text(&mut buf);
        }

        ret = fs.log().err_msg(ret, message!("{}", buf));
        crate::init::error::sb_error_count(fs, id::vfs_bad_inode_rm);
    }
    ret?;

    // If this was a directory, there shouldn't be any real dirents left -
    // but there could be whiteouts (from hash collisions) that we should
    // delete:
    //
    // XXX: the dirent code ideally would delete whiteouts when they're no
    // longer needed
    delete_keys(&trans, inum, if !inode.is_dir() {
        Btree::extents
    } else {
        Btree::dirents
    })?;
    delete_keys(&trans, inum, Btree::xattrs)?;

    let mut snapshot = 0;
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        snapshot = rm_trans(t, inum)?;
        Ok(())
    })?;

    delete_ancestor_snapshot_inodes(&trans, spos(0, inum.inum, snapshot))
}

/// Breadth-first search. Closure returns a list of child nodes to append to
/// the queue.
fn bfs<T: Copy>(roots: impl IntoIterator<Item = T>,
                mut children: impl FnMut(T) -> Result<Vec<T>, BchError>)
    -> Result<Vec<T>, BchError>
{
    let mut queue = Vec::try_from_iter(roots)?;
    let mut next = 0;
    while let Some(&node) = queue.get(next) {
        next += 1;
        queue.extend(children(node)?)?;
    }
    Ok(queue)
}

/// Collect every directory in a tmpdir subtree, breadth-first. Each directory
/// is listed in its own transaction.
fn collect_dirs_in_tmpdir(
    trans:     &BtreeTrans<'_>,
    snapshot:  u32,
    root_inum: u64,
) -> Result<Vec<u64>, BchError> {
    bfs([root_inum], |inum| {
        trans.lockrestart_do(|t| {
            let mut dirs = Vec::new();
            let mut iter = BtreeIter::new(t, Btree::dirents, spos(inum, 0, snapshot),
                                          BtreeIterFlags::PREFETCH);

            iter.for_each_max_norestart(t, pos(inum, u64::MAX), |_, k| {
                if let Some(inum) = dirent::Dirent::new(k)
                    .filter(|d| d.d_type() == DType::dir)
                    .map(|d| d.v().d_inum())
                {
                    dirs.push(inum)?;
                }
                Ok(())
            })?;
            Ok(dirs)
        })
    })
}

/// Unlink every entry in a tmpdir. Its subdirectories are already empty from
/// the reverse BFS in unlink_tmpdir_in_subvol(). Removes subvolumes as well.
fn unlink_tmpdir_contents(
    t:        &TransAttempt<'_>,
    dir:      SubvolInum,
    snapshot: u32,
) -> Result<(), BchError> {
    let mut dir_iter = BtreeIter::uninit(t.trans());
    let mut dir_inode = peek_snapshot(t, &mut dir_iter, dir, snapshot,
                                      BtreeIterFlags::INTENT, None)?;
    let dir_hash = str_hash::hash_info_init(t.fs(), &dir_inode)?;

    let mut dirent_iter = BtreeIter::new(t, Btree::dirents, spos(dir.inum, 0, snapshot),
                                         BtreeIterFlags::PREFETCH | BtreeIterFlags::INTENT);

    while let Some(k) = dirent_iter.peek_max(t, pos(dir.inum, u64::MAX))? {
        passes::cancelled(t.fs())?;
        let Some(d) = dirent::Dirent::new(k) else {
            dirent_iter.advance();
            continue;
        };

        let Some(child_inum) = dirent::read_target(t, dir, d)? else {
            dirent_iter.advance();
            continue;
        };
        let deleting_subvol = d.d_type() == DType::subvol;

        let child_snapshot = if deleting_subvol {
            subvolume::lookup_live(t, child_inum.subvol)?.snapshot()
        } else {
            snapshot
        };

        let mut inode_iter = BtreeIter::uninit(t.trans());
        let mut child_inode = peek_snapshot(t, &mut inode_iter, child_inum, child_snapshot,
                                            BtreeIterFlags::INTENT, None)?;

        namei::__unlink_trans(t, &mut dir_iter, &mut dir_inode, &dir_hash,
                              &mut dirent_iter, child_inum, &mut inode_iter,
                              &mut child_inode, deleting_subvol, snapshot)?;

        t.commit_lazy_if_full(CommitFlags::NO_ENOSPC)?;
        dirent_iter.advance();
    }

    Ok(())
}

/// Unlink the tmpdir at @tmpdir_inum in this subvolume. The tmpdir option is
/// stored per snapshot version, and the ones that have it set are unlinked
/// here.
fn unlink_tmpdir_in_subvol(
    trans:       &BtreeTrans<'_>,
    subvol:      u32,
    snapshot:    u32,
    tmpdir_inum: u64,
) -> Result<(), BchError> {
    let inum = SubvolInum { subvol, inum: tmpdir_inum };

    let Some(root) = trans.lockrestart_do(|t| {
        find_by_inum_in_snapshot(t, inum, snapshot, None).found()
    })? else {
        return Ok(());    // not visible in this subvolume
    };

    if !root.is_dir() || !root.tmpdir() {
        return Ok(());    // Not a tmpdir in this subvolume's snapshot.
    }

    let dirs = collect_dirs_in_tmpdir(trans, snapshot, tmpdir_inum)?;

    // Reverse BFS order: __unlink_trans() requires directories to be empty before
    // they can be unlinked. With a reverse BFS, we can start at the leaves and delete
    // as we go backwards/upwards.
    for &dir_inum in dirs.iter().rev() {
        passes::cancelled(trans.fs())?;
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            unlink_tmpdir_contents(t, SubvolInum { subvol, inum: dir_inum }, snapshot)
        })?;
    }

    Ok(())
}

fn collect_tmpdir_roots(trans: &BtreeTrans<'_>) -> Result<Vec<u64>, BchError> {
    struct Tmpdir {
        inum:   u64,
        // None represents a subvolume root.
        parent: Option<u64>,
    }

    let fs = trans.fs();
    let mut tmpdirs: Vec<Tmpdir> = Vec::new();

    // An inode number is the same across all snapshots, so if we come across a tmpdir once,
    // we can record it and skip its occurences in other snapshots
    let mut iter = BtreeIter::new(trans, Btree::inodes, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each(trans, |_, _, key| {
        let Some(inode_key) = key.arm::<Inodes>() else { return Ok(()) };

        let inode_number = inode_key.k.p.offset;

        // Already recorded this tmpdir from an earlier snapshot.
        if !inode_key.mode().is_dir() ||
           tmpdirs.last().is_some_and(|t| t.inum == inode_number) {
            return Ok(());
        }

        let inode = unpack(fs, inode_key);
        if inode.tmpdir() {
            tmpdirs.push(Tmpdir {
                inum:   inode_number,
                parent: (inode.bi_dir != 0 && !inode.is_subvolume_root())
                        .then_some(inode.bi_dir),
            })?;
        }
        Ok(())
    })?;

    let mut roots = Vec::new();
    for tmpdir in tmpdirs.iter() {
        let parent_is_tmpdir = tmpdir.parent.is_some_and(|parent|
            tmpdirs.binary_search_by_key(&parent, |tmpdir| tmpdir.inum).is_ok());
        if !parent_is_tmpdir {
            roots.push(tmpdir.inum)?;
        }
    }
    Ok(roots)
}

#[derive(Clone, Copy)]
struct LiveSubvol {
    id:       u32,
    snapshot: u32,
    ro:       bool,
}

/// Returns live subvolumes, bottom-up (children first, and then parents).
/// We need to do a bottom-up traversal because we can't do a recursive subvolume
/// delete yet. We need to go through every subvolume to see if they have any tmpdirs in
/// them that need to be deleted because collect_tmpdir_roots() gives us the list of
/// tmpdirs we need to delete but not in the subvolumes they exist in.
fn live_subvols_children_first(trans: &BtreeTrans<'_>) -> Result<Vec<LiveSubvol>, BchError> {
    let mut live_subvols: Vec<LiveSubvol> = Vec::new();

    let mut iter = BtreeIter::new(trans, Btree::subvolumes, POS_MIN, BtreeIterFlags::PREFETCH);
    iter.for_each(trans, |_, _, k| {
        let Some(s) = subvolume::val(k) else { return Ok(()) };

        if s.state_compat() == SubvolumeState::live {
            live_subvols.push(LiveSubvol {
                id:       k.k.p.offset as u32,
                snapshot: s.snapshot(),
                ro:       s.ro(),
            })?;
        }
        Ok(())
    })?;

    let mut children: Vec<(u32, LiveSubvol)> = Vec::new();
    let mut has_parent: Vec<bool> = Vec::try_from_iter(live_subvols.iter().map(|_| false))?;

    let mut iter = BtreeIter::new(trans, Btree::subvolume_children, POS_MIN,
                                  BtreeIterFlags::PREFETCH);
    iter.for_each(trans, |_, _, k| {
        let (parent, child) = (k.k.p.inode as u32, k.k.p.offset as u32);

        let Ok(child_idx) = live_subvols.binary_search_by_key(&child, |subvol| subvol.id) else {
            return Ok(());    // not live here
        };

        if parent != child && !has_parent[child_idx] &&
           live_subvols.binary_search_by_key(&parent, |subvol| subvol.id).is_ok() {
            has_parent[child_idx] = true;
            children.push((parent, live_subvols[child_idx]))?;
        }
        Ok(())
    })?;

    let live_subvol_roots: Vec<LiveSubvol> =
        Vec::try_from_iter(live_subvols.iter().zip(&has_parent)
            .filter_map(|(subvol, &has_parent)| (!has_parent).then_some(*subvol)))?;

    let mut post_order_subvols = bfs(live_subvol_roots, |subvol| {
        let start = children.partition_point(|&(parent, _)| parent < subvol.id);
        Ok(Vec::try_from_iter(children[start..].iter()
            .take_while(|&&(parent, _)| parent == subvol.id)
            .map(|&(_, child)| child))?)
    })?;
    post_order_subvols.reverse();

    Ok(post_order_subvols)
}

/// Entry point for unlinking tmpdirs. This function unlinks them
/// and leaves it to a later pass to clean up the remaining inodes.
/// Anything inside a tmpdir is wiped.
fn unlink_tmpdirs(fs: &Fs) -> Result<(), BchError> {
    // No need to run this pass if the feature isn't turned on
    if !fs.feature(SbFeature::tmpdir) {
        return Ok(());
    }

    // Don't unlink tmpdirs on read-only mounts
    let Some(_write) = fs.writes.tryget_live() else { return Ok(()) };

    let trans = crate::btree_trans!(fs);
    // Earlier passes may have queued inode or dirent updates this pass reads.
    trans.write_buffer_flush_sync()?;

    let tmpdir_inode_numbers = collect_tmpdir_roots(&trans)?;

    if tmpdir_inode_numbers.is_empty() {
        return Ok(());
    }

    for subvol in live_subvols_children_first(&trans)? {
        if subvol.ro {
            continue;
        }

        passes::cancelled(fs)?;
        for &inode_number in tmpdir_inode_numbers.iter() {
            unlink_tmpdir_in_subvol(&trans, subvol.id, subvol.snapshot, inode_number)?;
        }
    }

    Ok(())
}

crate::recovery_pass!(unlink_tmpdirs => unlink_tmpdirs);

/// Delete inode @inum in @snapshot and its contents there - each content
/// btree's in its own loop - then the inode, and its damage record. If
/// content couldn't all be deleted, the inode is whited out instead - so the
/// ancestor's version doesn't resurface here, and deletion or fsck can still
/// find this position - and the error returned.
fn __rm_snapshot(trans: &BtreeTrans<'_>, inum: u64, snapshot: u32) -> Result<(), BchError> {
    let fs = trans.fs();
    let mut ret = Ok(());

    for btree in [Btree::extents, Btree::dirents, Btree::xattrs] {
        let r = match trans.delete_range(btree, spos(inum, 0, snapshot), spos(inum, u64::MAX, snapshot),
                                         UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE) {
            // handled restarts are an FYI - the range was fully deleted:
            Err(e) if e.is_restart() => Ok(()),
            r => r,
        };
        if ret.is_ok() {
            ret = r;
        }
    }

    if ret.is_ok() {
        return trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            t.delete(Btree::inodes, spos(0, inum, snapshot),
                     UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
            crate::init::damage::delete(t, inum, snapshot)
        });
    }

    // Content left behind: whiteout the inode key instead of deleting it, so
    // the ancestor's version doesn't resurface here and the deletion
    // scan/fsck can still find this position:
    let ret = fs.log().err_msg(ret, message!(
        "deleting content of inode {inum}:{snapshot}, leaving whiteout"));

    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
        let whiteout = t.alloc_dst(BkeyI::new(spos(0, inum, snapshot), Whiteout::default()))?;
        t.insert(Btree::inodes, whiteout, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
        crate::init::damage::delete(t, inum, snapshot)
    })?;
    ret
}

/// After deleting an inode, there may be versions in older snapshots that
/// should also be deleted - if they're not referenced by sibling snapshots
/// and not open in other subvolumes: as delete_ancestor_snapshot_inodes().
fn delete_ancestor_snapshot_inodes(trans: &BtreeTrans<'_>, mut p: Bpos) -> Result<(), BchError> {
    loop {
        let parent = trans.lockrestart_do(|t| {
            let mut iter = BtreeIter::uninit(t.trans());
            Ok(snapshot_parent(t, &mut iter, p)?.map(|k| (Bpos::from(k.k.p), to_delete(k.flags()))))
        })?;

        let Some((parent, true)) = parent else { return Ok(()) };

        p = parent;
        if trans.lockrestart_do(|t| crate::posix::inode_cache::or_descendents_is_open(t, p))? {
            return Ok(());
        }

        __rm_snapshot(trans, p.offset, p.snapshot())?;
    }
}

/// Delete inode @inum in @snapshot, its contents, and the ancestors' versions
/// nothing else sees - committing as it goes, in iterations of its own. From
/// inside an attempt, through TransAttempt::close(), which returns the
/// transaction_restart_nested C's returned itself.
pub fn rm_snapshot(trans: &BtreeTrans<'_>, inum: u64, snapshot: u32) -> Result<(), BchError> {
    __rm_snapshot(trans, inum, snapshot)?;
    delete_ancestor_snapshot_inodes(trans, spos(0, inum, snapshot))
}

/// Delete the inodes on the deleted_inodes list that may be deleted, a
/// recovery pass.
///
/// If check_inodes ran, unlinked inodes will have already been cleaned up
/// but the write buffer will be out of sync; therefore we always need a
/// write buffer flush.
///
/// Each entry is decided on, and what that queued committed, in an attempt of
/// its own; a deletion - rm_snapshot(), attempts of its own - runs after it,
/// and the walk goes on, not back: the list entry is still there until the
/// write buffer is flushed, so going back would find it again. C's loop said
/// this with a continue in the body of for_each_btree_key_commit(), which
/// skips the commit and goes on to the next key.
fn delete_dead_inodes(fs: &Fs) -> Result<(), BchError> {
    if !fs.flags.get(FsFlag::rw) {
        if has_deleted_inodes(fs)? {
            fs.log().info(message!("read-only: unlinked inodes left for a read-write mount to delete"));
        }
        return Ok(());
    }

    let trans = crate::btree_trans!(fs);
    trans.write_buffer_flush_sync()?;

    let flags = BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS;
    let mut iter = BtreeIter::new(&trans, Btree::deleted_inodes, POS_MIN, flags);

    loop {
        let next = trans.lockrestart_do(|t| {
            let Some(k) = iter.peek_max_type(t, SPOS_MAX, flags)? else { return Ok(None) };
            let p = Bpos::from(k.k.p);

            let mut inode = InodeUnpacked::default();
            let dead = may_delete_deleted_inode(t, p, &mut inode, true)?;

            // may_delete_deleted_inode() can have queued updates - an fsck
            // error's log entry - which rm_snapshot()'s begins would drop
            t.commit(None, CommitFlags::NO_ENOSPC)?;
            Ok(Some((p, dead)))
        })?;

        let Some((p, dead)) = next else { return Ok(()) };
        let ret = match dead {
            DeadInode::Keep => Ok(()),
            DeadInode::Delete => {
                ratelimit!(fs.log()).verbose(message!(
                    "deleting unlinked inode {}:{}", p.offset, p.snapshot()));
                rm_snapshot(&trans, p.offset, p.snapshot())
            }
            DeadInode::DeleteSubvolume(subvol) => {
                ratelimit!(fs.log()).info(message!(
                    "deleting subvolume {subvol}, unlinked before shutdown"));
                subvolume::set_deleted(&trans, subvol)
            }
        };
        match ret {
            Err(e) if e.is_restart() => continue,
            r => r?,
        }

        if !iter.advance() {
            return Ok(());
        }
    }
}

pub(crate) fn has_deleted_inodes(fs: &Fs) -> Result<bool, BchError> {
    let trans = crate::btree_trans!(fs);
    let mut iter = BtreeIter::new(&trans, Btree::deleted_inodes, POS_MIN, BtreeIterFlags::ALL_SNAPSHOTS);
    trans.lockrestart_do(|t| Ok(iter.peek_max_type(t, SPOS_MAX, BtreeIterFlags::ALL_SNAPSHOTS)?.is_some()))
}

crate::recovery_pass!(delete_dead_inodes => delete_dead_inodes);

/// Delete the inode_generation keys in the inodes btree, a recovery pass.
fn kill_i_generation_keys(fs: &Fs) -> Result<(), BchError> {
    let progress = Progress::recovery(fs, c"kill_i_generation_keys",
                                      &[Btree::inodes], &[]);
    let trans = crate::btree_trans!(fs);

    let mut iter = BtreeIter::new(&trans, Btree::inodes, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
        progress.update(t, iter)?;
        if k.is::<InodeGeneration>() {
            t.delete_at(iter, UpdateTriggerFlags::empty())?;
        }
        Ok(())
    })
}

crate::recovery_pass!(kill_i_generation_keys => kill_i_generation_keys);

// ── New inodes ───────────────────────────────────────────────────────────
//
// In two steps: init_early(), what doesn't depend on the parent directory -
// the VFS's create does it before its transaction - then init_late(), what
// does, once the transaction has read the parent (namei::create_trans()).

/// A new inode's uid and gid as stored: already mapped through any idmap.
#[derive(Clone, Copy)]
pub struct Owner {
    uid: c::uid_t,
    gid: c::gid_t,
}

impl Owner {
    /// For what the filesystem makes itself: the root directory, lost+found.
    pub const ROOT: Owner = Owner { uid: 0, gid: 0 };

    /// Nothing checks these ids are mapped, so VFS code doesn't call this: a
    /// caller's owner comes from the op adapters or Caller::new_owner(). It's
    /// public for the tools. The fix is a constructor that takes a token only
    /// os/ can make.
    pub const fn stored(uid: c::uid_t, gid: c::gid_t) -> Self {
        Owner { uid, gid }
    }
}

/// Start a new inode: zeroed, but for its hash type - per the str_hash
/// option - and a random hash seed.
pub fn init_early(fs: &Fs, inode: &mut InodeUnpacked) {
    *inode = InodeUnpacked::default();
    inode.set_str_hash(crate::posix::str_hash::new_inode_type(fs));
    inode.bi_hash_seed = random_u64().into();
}

/// Finish a new inode, made at @now, in directory @parent: it inherits
/// @parent's inode options, and from a setgid @parent its group - and setgid
/// itself, for a directory. Only a directory is casefolded; if it is, it has
/// a case insensitive directory below it - itself.
pub fn init_late(
    fs:     &Fs,
    inode:  &mut InodeUnpacked,
    now:    u64,
    owner:  Owner,
    mode:   umode_t,
    rdev:   dev_t,
    parent: Option<&InodeUnpacked>,
) {
    inode.bi_mode  = mode;
    inode.bi_uid   = owner.uid;
    inode.bi_gid   = owner.gid;
    inode.bi_dev   = rdev.to_disk();
    inode.bi_atime = now;
    inode.bi_mtime = now;
    inode.bi_ctime = now;
    inode.bi_otime = now;

    if let Some(parent) = parent {
        if parent.bi_mode & S_ISGID != umode_t(0) {
            inode.bi_gid = parent.bi_gid;
            if inode.is_dir() {
                inode.bi_mode |= S_ISGID;
            }
        }

        inode.io_opts = parent.io_opts;
        inode.opts = parent.opts;
    }

    if !inode.is_dir() {
        inode.opts.casefold = Biased::NONE;
    }

    if inode.casefold(fs) {
        inode.set_flag(InodeFlags::has_case_insensitive, true);
    }
}

/// A new inode, made now: init_early(), then init_late().
pub fn init(
    fs:     &Fs,
    owner:  Owner,
    mode:   umode_t,
    rdev:   dev_t,
    parent: Option<&InodeUnpacked>,
) -> InodeUnpacked {
    let mut inode = InodeUnpacked::default();
    init_early(fs, &mut inode);
    init_late(fs, &mut inode, fs.current_time(), owner, mode, rdev, parent);
    inode
}

// ── Options and casefolding ──────────────────────────────────────────────

/// The unicode map directory @inode's names are casefolded with, if it's
/// casefolded: for its bch_hash_info.
pub fn cf_encoding<'f>(fs: &'f Fs, inode: &InodeUnpacked) -> Option<&'f UnicodeMap> {
    fs.cf_encoding.as_ref().filter(|_| inode.casefold(fs))
}

/// Set casefolding on directory @inode, @inum, to @v: it has to be empty -
/// its dirents would need rehashing - and the filesystem able to casefold,
/// which marks the filesystem as using it.
pub fn set_casefold(
    t:     &TransAttempt<'_>,
    inum:  SubvolInum,
    inode: &mut InodeUnpacked,
    v:     bool,
) -> Result<(), BchError> {
    let fs = t.fs();

    if let Err(e) = fs.casefold_enabled() {
        ratelimit!(fs.log()).err(message!("Cannot enable casefolding: {e}"));
        return Err(e);
    }

    // Not supported on individual files.
    if !inode.is_dir() {
        return Err(fs.err(Errcode::casefold_opt_is_dir_only));
    }

    dirent::empty_dir_trans(t, inum)?;
    fs.request_incompat_feature(
        MetadataVersion::casefolding)?;

    fs.check_set_feature(SbFeature::casefolding);

    inode.opts.casefold = Biased::new(Some(v)).expect("a bool fits its field");
    InodeOpt::of(InodeOptId::casefold).set_own(inode, true);

    namei::maybe_propagate_has_case_insensitive(t, inum, inode)
}

pub fn set_tmpdir(
    t:     &TransAttempt<'_>,
    inum:  SubvolInum,
    inode: &mut InodeUnpacked,
    v:     bool,
) -> Result<(), BchError> {
    let fs = t.fs();

    if !inode.is_dir() {
        return Err(fs.err(Errcode::tmpdir_opt_is_dir_only));
    }

    if inode.tmpdir() && !v {
        dirent::empty_dir_trans(t, inum)?;
    }

    fs.request_incompat_feature(MetadataVersion::tmpdir)?;
    fs.check_set_feature(SbFeature::tmpdir);

    Ok(())
}

/// @inode's reconcile options - the ones reconcile moves its data to match,
/// and for each whether @inode set it or inherited it. An option too big for
/// its field in ExtentReconcile - only a corrupt inode's - is warned
/// about and truncated, as C's bitfield assignments truncate: the write it's
/// read for goes ahead, the one that corrects it too.
pub fn reconcile_opts_get(fs: &Fs, inode: &InodeUnpacked) -> ExtentReconcile {
    let opts = crate::posix::inode_opts::get_inode(fs, &inode.io_opts);

    for (name, v) in ExtentReconcile::too_big(&opts) {
        fs.log().warn(message!(
            "inode {}: io option {name} = {v} doesn't fit in ExtentReconcile, truncated",
            inode.bi_inum));
    }
    ExtentReconcile::from_io_opts(&opts)
}

// ── The unpacked inode ───────────────────────────────────────────────────

impl InodeUnpacked {
    /// The link count as the VFS counts it - bi_nlink leaves out the links
    /// every inode has, two for a directory - and 0 if it's unlinked.
    pub fn nlink(&self) -> u32 {
        if self.flag(InodeFlags::unlinked) {
            0
        } else {
            self.bi_nlink.wrapping_add(self.nlink_bias())
        }
    }

    /// Set the link count, as nlink() counts it; 0 marks the inode unlinked.
    pub fn set_nlink(&mut self, nlink: u32) {
        if nlink != 0 {
            self.bi_nlink = nlink.wrapping_sub(self.nlink_bias());
            self.set_flag(InodeFlags::unlinked, false);
        } else {
            self.bi_nlink = 0;
            self.set_flag(InodeFlags::unlinked, true);
        }
    }

    /// Whether it's casefolded - set on it, or the filesystem's option.
    pub fn casefold(&self, fs: &Fs) -> bool {
        self.opts.casefold.get().unwrap_or_else(|| fs.opts().casefold.get())
    }

    pub fn tmpdir(&self) -> bool {
        self.opts.tmpdir.get().unwrap_or(false)
    }

    /// The links bi_nlink leaves out: as nlink_bias().
    fn nlink_bias(&self) -> u32 {
        if self.is_dir() { 2 } else { 1 }
    }

    /// Whether flag @f (BCH_INODE_*) is set.
    pub fn flag(&self, f: InodeFlags) -> bool {
        self.flags().contains(f)
    }

    pub fn set_flag(&mut self, f: InodeFlags, v: bool) {
        self.update_flags(|mut flags| { flags.set(f, v); flags })
    }

    /// Whether it records the dirent naming it (bi_dir, bi_dir_offset).
    pub fn has_backpointer(&self) -> bool {
        self.bi_dir != 0 || self.bi_dir_offset != 0
    }

    /// Forget the dirent naming this inode: the backpointer is the pair
    /// (bi_dir, bi_dir_offset), cleared together or not at all.
    pub fn clear_backpointer(&mut self) {
        self.bi_dir        = 0;
        self.bi_dir_offset = 0;
    }

    pub fn is_dir(&self) -> bool {
        self.bi_mode.is_dir()
    }

    /// The device a device inode is.
    pub fn rdev(&self) -> dev_t {
        dev_t::from_disk(self.bi_dev)
    }

    /// Whether it's a subvolume's root: deleting it is subvolume deletion's
    /// job.
    pub fn is_subvolume_root(&self) -> bool {
        self.bi_subvol != 0
    }

    /// The dirent type naming it: as inode_d_type().
    pub fn d_type(&self) -> DType {
        if self.bi_subvol != 0 {
            DType::subvol
        } else {
            self.bi_mode.d_type()
        }
    }

    /// What a dirent naming it points at: a subvolume root by subvolume,
    /// linked from its parent subvolume; anything else by inode number.
    pub fn dirent_target(&self) -> DirentTarget {
        if self.bi_subvol != 0 {
            DirentTarget::Subvol { child: self.bi_subvol, parent: self.bi_parent_subvol }
        } else {
            DirentTarget::Inode { inum: self.bi_inum, d_type: self.bi_mode.d_type() }
        }
    }

    /// Whether it counts towards its parent's link count: a directory, but not
    /// a subvolume root, which is named by a DT_SUBVOL dirent: as
    /// is_subdir_for_nlink().
    pub fn is_subdir_for_nlink(&self) -> bool {
        self.is_dir() && self.bi_subvol == 0
    }

    /// Whether any per-inode option is set - what BCH_INODE_has_inode_opts
    /// records.
    pub fn has_opts(&self) -> bool {
        self.io_opts != InodeIoOpts::default() || self.opts != InodeOpts::default()
    }
}

/// The most links an inode can have, as the VFS counts them.
const LINK_MAX: u32 = u32::MAX;

/// One more link to @inode - or none less, for an unlinked inode coming back.
/// too_many_links at LINK_MAX.
pub fn nlink_inc(t: &TransAttempt<'_>, inode: &mut InodeUnpacked)
    -> Result<(), BchError>
{
    if inode.flag(InodeFlags::unlinked) {
        inode.set_flag(InodeFlags::unlinked, false);
    } else {
        if inode.bi_nlink == LINK_MAX - inode.nlink_bias() {
            return Err(BchError::from(Errcode::too_many_links));
        }
        nlink_add(t, inode, 1)?;
    }
    Ok(())
}

/// @inode's raw link count moved by @delta - a directory's subdirectory count,
/// or a link the caller accounts for itself - held at 0 or the maximum instead
/// of wrapping. A count that would wrap is already wrong, read that way off
/// disk, and the arithmetic must not panic on it: report it, and schedule the
/// pass that recounts it - check_dirents for a directory, check_nlinks
/// otherwise. In fsck, if that pass has already run, scheduling it returns the
/// error that rewinds recovery to it, for the caller to pass up.
pub fn nlink_add(t: &TransAttempt<'_>, inode: &mut InodeUnpacked, delta: i32)
    -> Result<(), BchError>
{
    match inode.bi_nlink.checked_add_signed(delta) {
        Some(n) => {
            inode.bi_nlink = n;
            Ok(())
        }
        None => nlink_out_of_range(t, inode, delta),
    }
}

#[cold]
fn nlink_out_of_range(t: &TransAttempt<'_>, inode: &mut InodeUnpacked, delta: i32)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let old = inode.bi_nlink;
    inode.bi_nlink = if delta < 0 { 0 } else { u32::MAX };

    let (err, pass) = if inode.is_dir() {
        (id::inode_dir_wrong_nlink, RecoveryPass::check_dirents)
    } else {
        (id::inode_wrong_nlink, RecoveryPass::check_nlinks)
    };

    let mut msg = fs.log().msg();
    writeln!(msg, "inode {}:{} link count {old} {delta:+} out of range, held at {}",
             inode.bi_inum, inode.bi_snapshot, inode.bi_nlink);
    let log = crate::init::error::count_fsck_err(fs, err, &mut msg);
    msg.set_suppressed(!log);

    passes::run_explicit(fs, &mut msg, pass, RunRecoveryPassFlags::empty())
}

/// One link fewer to @inode - unlinked, when it had none left, as a directory
/// always has: its count is of its subdirectories, not its names. An unlinked
/// inode losing a link is a transaction inconsistency, and changes nothing.
pub fn nlink_dec(t: &TransAttempt<'_>, inode: &mut InodeUnpacked) {
    let unlinked = inode.flag(InodeFlags::unlinked);

    if unlinked && inode.bi_nlink != 0 {
        trans_inconsistent!(t, "inode {} unlinked but link count nonzero", inode.bi_inum);
        return;
    }

    if unlinked {
        trans_inconsistent!(t, "inode {} link count underflow", inode.bi_inum);
        return;
    }

    if inode.bi_nlink != 0 && !inode.is_dir() {
        inode.bi_nlink -= 1;
    } else {
        inode.set_nlink(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::{bkey::BKEY_U64S, bkey_methods::SetKey};

    fn sample() -> InodeUnpacked {
        InodeUnpacked {
            bi_inum:      4096,
            bi_hash_seed: 0x0123_4567_89ab_cdef.into(),
            bi_size:      12345,
            bi_mode:      umode_t(0o100644),
            bi_atime:     0x1234_5678_9abc,
            bi_ctime:     7,
            bi_uid:       1000,
            bi_nlink:     3,
            bi_dir:       4097,
            opts:         InodeOpts { casefold: Biased::new(Some(false)).unwrap(), ..Default::default() },
            ..Default::default()
        }
    }

    /// @u packed, to damage: an Unvalidated copy.
    fn damageable(u: &InodeUnpacked) -> SetKey {
        SetKey::from_key(&*pack(u))
    }

    /// Its inode_v3's fixed fields.
    fn v3_mut(k: &mut SetKey) -> &mut InodeV3<Unvalidated> {
        &mut (&mut **k).arm::<InodeV3>().expect("pack() makes an inode_v3").v
    }

    /// Set the key's value to @fields_bytes of packed fields, @nr_fields of
    /// them.
    fn set_fields_len(k: &mut SetKey, fields_bytes: usize, nr_fields: u8) {
        v3_mut(k).set_nr_fields(nr_fields);
        k.k.u64s = (BKEY_U64S + (V3_FIELDS_OFFSET + fields_bytes).div_ceil(8)) as u8;
    }

    fn try_unpack_damaged(k: &SetKey) -> Result<InodeUnpacked, (InodeUnpacked, usize)> {
        try_unpack(BkeySC::from(&**k).arm::<Inodes>().expect("pack() makes an inode"))
    }

    #[test]
    fn pack_unpack_round_trip() {
        let u = sample();
        let packed = pack(&u);
        let v = try_unpack(packed_sc(&packed).into()).expect("unpacks");

        assert_eq!(v.bi_inum, u.bi_inum);
        assert_eq!(v.bi_hash_seed, u.bi_hash_seed);
        assert_eq!(v.bi_size, u.bi_size);
        assert_eq!(v.bi_mode, u.bi_mode);
        assert_eq!(v.bi_atime, u.bi_atime);
        assert_eq!(v.bi_uid, u.bi_uid);
        assert_eq!(v.bi_nlink, u.bi_nlink);
        assert_eq!(v.bi_dir, u.bi_dir);
        assert_eq!(v.io_opts, u.io_opts);
        assert_eq!(v.opts, u.opts);
        // An option field is set - bi_casefold - so pack sets has_inode_opts:
        assert!(v.flag(InodeFlags::has_inode_opts));
    }

    /// A value cut off at a field: Err at that field, the fields before it
    /// decoded, it and the rest zero, the fixed fields intact.
    #[test]
    fn unpack_truncated_field() {
        let u = sample();
        let mut packed = damageable(&u);

        // bi_atime: 45 bits, a 7 byte varint, then the high half's 1 byte -
        // so the first u64 of fields holds exactly field 0:
        let nr_fields = v3_mut(&mut packed).nr_fields();
        set_fields_len(&mut packed, 8, nr_fields);

        let (v, fieldnr) = try_unpack_damaged(&packed).expect_err("a truncated value doesn't unpack");

        assert_eq!(fieldnr, 1);
        assert_eq!(v.bi_atime, u.bi_atime);
        assert_eq!(v.bi_ctime, 0);
        assert_eq!(v.bi_uid, 0);
        assert_eq!(v.bi_nlink, 0);
        assert_eq!(v.bi_inum, u.bi_inum);
        assert_eq!(v.bi_size, u.bi_size);
        assert_eq!(v.bi_mode, u.bi_mode);
    }

    /// A field whose value doesn't fit it: Err at that field.
    #[test]
    fn unpack_field_too_big() {
        let mut packed = damageable(&InodeUnpacked { bi_inum: 4096, ..Default::default() });

        // The four 96 bit timestamps, zero: two bytes each. Then bi_uid,
        // 32 bits, given 2^40:
        let mut fields = [0u8; 8 + varint::MAX_BYTES];
        let len = 8 + varint::encode(&mut fields[8..], 1 << 40);
        set_fields_len(&mut packed, len, 5);
        BkeyS::from(&mut *packed).into_val_bytes_mut()[V3_FIELDS_OFFSET..][..len].copy_from_slice(&fields[..len]);

        let (v, fieldnr) = try_unpack_damaged(&packed).expect_err("an oversized field doesn't unpack");
        assert_eq!(fieldnr, 4);
        assert_eq!(v.bi_uid, 0);
    }

    #[test]
    fn v1_field_encodings() {
        // One byte: high bit the marker, the rest the value.
        assert_eq!(v1_field(&[0x85], 32), Some((5, 1)));
        // Two bytes: the second highest bit is the marker.
        assert_eq!(v1_field(&[0x41, 0x02], 32), Some((0x0102, 2)));
        // Zero first byte: no marker.
        assert_eq!(v1_field(&[0x00, 0x01], 32), None);
        // A two byte field with one byte left.
        assert_eq!(v1_field(&[0x41], 32), None);
        assert_eq!(v1_field(&[], 32), None);
    }
}
