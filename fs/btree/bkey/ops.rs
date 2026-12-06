// SPDX-License-Identifier: GPL-2.0

use core::fmt;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{AnyKeyS, AnyKeySC, AnyVal, BKEY_U64S, BkeyS, BkeySC, BkeyVal, In, POS_MAX, POS_MIN, SPOS_MAX};
use crate::btree::iter::{BtreeIter, TransAttempt};
use crate::btree::trigger::Trigger;
use crate::debug::params::key_merging_disabled;
use crate::errcode::BchError;
use crate::format::{Bkey, BkeyType, Bpos, Btree, Cookie, Deleted, Error,
    ErrorKeyReason, ExtentWhiteout, HashWhiteout, MetadataVersion, Set, Whiteout};
use crate::fs::{Fs, FsFlag};
use crate::init::error::BkeyValidate;
use crate::prt;
use crate::util::{vstructs::Unvalidated, Printbuf, ToText};
use sum_refinements::{sum_refinement, SumRefinement};
use cstruct_macros::{stable_enum, bitfield, BitfieldMembers, MaybeZeroable};
use nestify::nest;

#[stable_enum(flags)]
#[repr(u32)]
pub enum ValidateFlags {
    write = 1 << 0,
    commit = 1 << 1,
    silent = 1 << 2,
}

#[stable_enum(closed)]
#[repr(u32)]
pub enum BkeyValidateFrom {
    unknown,
    superblock,
    journal,
    btree_root,
    btree_node,
    commit,
}

nest! {
    #[repr(C)]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers)]
    pub struct BkeyValidateContext {
        #[members]
        #>[bitfield(u16)]
        pub bits: pub struct BkeyValidateContextBits {
            #[bits(8)] pub from: BkeyValidateFrom,
            #[bits(8, from = ValidateFlags::from_bits_retain)] pub flags: ValidateFlags,
        },
        pub level: u8,
        pub btree: Btree,
        #[members]
        #>[bitfield(u8)]
        pub root_bits: pub struct BkeyValidateContextRootBits {
            root:  bool,
            __pad: u7,
        },
        pub journal_offset: u32,
        pub journal_seq: u64,
    }
}

/// A key type's methods, on its value's type: each a no-op where the type
/// has none. Those given the key get it as their type: ops() arms it.
pub trait BkeyOps: SumRefinement<AnyVal<Unvalidated>, Of: BkeyVal<State = Unvalidated>> {
    fn validate(_v: &BkeyValidate<'_, '_, In<Self, Unvalidated>>) -> Result<(), BchError> {
        Ok(())
    }

    /// The value, which may not have validated: printing one that didn't is
    /// the point.
    fn to_text(_out: &mut Printbuf, _fs: Option<&Fs>, _k: BkeySC<'_, In<Self, Unvalidated>>) {}

    /// Its fields byte swapped, read from a filesystem of the other endianness.
    fn swab(_fs: Option<&Fs>, _k: BkeyS<'_, In<Self, Unvalidated>>) {}

    /// @r merged into @l, which it follows - false if it can't be.
    fn merge(_fs: &Fs, _l: BkeyS<'_>, _r: BkeySC<'_>) -> bool {
        false
    }

    /// An older version's value made the current one, on read, or the other
    /// way on write.
    fn compat(_btree: Btree, _version: MetadataVersion, _big_endian: bool, _write: bool,
              _k: BkeyS<'_, In<Self, Unvalidated>>) {}

    fn check_repair(_t: &TransAttempt<'_, '_>, _iter: &BtreeIter<'_>, _btree: Btree, _level: u32,
                    _k: BkeySC<'_>) -> Result<(), BchError> {
        Ok(())
    }

    const TRIGGER: Option<&'static Trigger> = None;
}

/// A key type's BkeyOps, as its KeyType row has them.
#[derive(Clone, Copy)]
pub struct Ops {
    pub validate:     fn(&BkeyValidate<'_, '_>) -> Result<(), BchError>,
    pub to_text:      fn(&mut Printbuf, Option<&Fs>, AnyKeySC<'_, Unvalidated>),
    pub swab:         fn(Option<&Fs>, AnyKeyS<'_, Unvalidated>),
    pub merge:        fn(&Fs, BkeyS<'_>, BkeySC<'_>) -> bool,
    pub compat:       fn(Btree, MetadataVersion, bool, bool, AnyKeyS<'_, Unvalidated>),
    pub check_repair: fn(&TransAttempt<'_, '_>, &BtreeIter<'_>, Btree, u32, BkeySC<'_>) -> Result<(), BchError>,
    pub trigger:      Option<&'static Trigger>,
}

/// A value that's nothing but its key: hash_whiteout's, set's.
fn empty_val_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    let n = v.k.k.val_bytes();
    crate::bkey_fsck_err_on!(v, n != 0, bkey_val_size_nonzero,
                             "incorrect value size ({n} != 0)")
}

impl BkeyOps for Deleted {}
impl BkeyOps for Whiteout {}
impl BkeyOps for ExtentWhiteout {}

impl BkeyOps for Error {
    /// Why it's an error: none in a value from before there was a reason.
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Error<Unvalidated>>) {
        ToText::to_text(&ErrorKeyReason(k.v().err().into()), out)
    }
}

impl BkeyOps for Cookie {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, Cookie<Unvalidated>>) {
        prt!(out, "{}", k.v().cookie.get());
    }
}

impl BkeyOps for HashWhiteout {
    fn validate(v: &BkeyValidate<'_, '_, HashWhiteout<Unvalidated>>) -> Result<(), BchError> {
        empty_val_validate(&v.as_read())
    }
}

impl BkeyOps for Set {
    fn validate(v: &BkeyValidate<'_, '_, Set<Unvalidated>>) -> Result<(), BchError> {
        empty_val_validate(&v.as_read())
    }

    fn merge(_fs: &Fs, l: BkeyS<'_>, r: BkeySC<'_>) -> bool {
        l.k.resize(l.k.size + r.k.size);
        true
    }
}

#[cold]
pub fn bpos_to_text(out: &mut Printbuf, p: Bpos) {
    if p == POS_MIN {
        prt!(out, "POS_MIN");
    } else if p == POS_MAX {
        prt!(out, "POS_MAX");
    } else if p == SPOS_MAX {
        prt!(out, "SPOS_MAX");
    } else {
        match p.inode {
            u64::MAX => prt!(out, "U64_MAX:"),
            i        => prt!(out, "{i}:"),
        }
        match p.offset {
            u64::MAX => prt!(out, "U64_MAX:"),
            o        => prt!(out, "{o}:"),
        }
        match p.snapshot {
            u32::MAX => prt!(out, "U32_MAX"),
            s        => prt!(out, "{s}"),
        }
    }
}

impl ToText for Bpos {
    fn to_text(&self, out: &mut Printbuf) {
        bpos_to_text(out, *self)
    }
}
crate::display_via_to_text!(Bpos);

#[cold]
pub fn bkey_to_text(out: &mut Printbuf, k: &Bkey) {
    prt!(out, "u64s {} type ", k.u64s);
    match k.key_type().name() {
        Some(name) => prt!(out, "{name} "),
        None       => prt!(out, "{} ", k.type_),
    }
    bpos_to_text(out, k.p);
    prt!(out, " len {} ver {}", k.size, { k.bversion.lo });
}

/// The value, by its type's to_text - which may not have
/// validated: printing one that didn't is the point.
#[cold]
pub fn val_to_text<V: ?Sized + BkeyVal>(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, V>) {
    let k = k.as_read();
    /*
     * Printing a key that failed to validate is the entire point of being
     * able to print it, so val_to_text() methods run on unvalidated values
     * and can't be given a length they may not trust.
     *
     * bkey_val_u64s() is (u64s - BKEY_U64s): a __u8 against a size_t, so a
     * truncated header doesn't yield a small length, it yields a huge one.
     * bch2_bkey_val_to_text()'s "does it have a value?" test is then
     * satisfied by precisely the corruption it ought to be catching.
     */
    if usize::from(k.k.u64s) < BKEY_U64S {
        prt!(out, "(truncated key header: {} u64s)", k.k.u64s);
        return;
    }

    (k.k.key_type().ops().to_text)(out, fs, k)
}

/// the header, and the value.
#[cold]
pub fn bkey_val_to_text<V: ?Sized + BkeyVal>(out: &mut Printbuf, fs: Option<&Fs>, k: BkeySC<'_, V>) {
    let k = k.as_read();
    if usize::from(k.k.u64s) < BKEY_U64S {
        prt!(out, "(invalid, u64s {} < {})", k.k.u64s, BKEY_U64S);
        return;
    }

    bkey_to_text(out, k.k);

    if k.k.val_bytes() != 0 {
        let mut out = out.indent(2);
        prt!(out, ": ");
        val_to_text(&mut out, fs, k);
    }
}

/// The value, by its type's validate - checked first that it's as long as
/// the type's shortest.
pub fn bkey_val_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    if v.fs.flags.get(FsFlag::no_invalid_checks) {
        return Ok(());
    }

    (v.k.k.key_type().ops().validate)(v)
}

/// A node's type: an interior node's, or a leaf's btree's.
struct NodeType(Option<Btree>);

impl fmt::Display for NodeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            None    => f.write_str("internal btree node"),
            Some(b) => write!(f, "{b}"),
        }
    }
}

/// A value of a key type free to be used in more btrees than list it -
/// deleted, whiteouts, error, cookie, set: in one that doesn't, it's invalid
/// at commit, not on read. Generic's.
#[sum_refinement(AnyVal => Generic)]
pub trait GenericVal {}

/// The key's header: its type allowed in its btree, its size and position
/// what its btree's keys' are.
pub fn bkey_header_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    use crate::bkey_fsck_err_on;
    let k = v.k.k;

    if v.fs.flags.get(FsFlag::no_invalid_checks) {
        return Ok(());
    }

    bkey_fsck_err_on!(v, usize::from(k.u64s) < BKEY_U64S, bkey_u64s_too_small,
                      "u64s too small ({} < {})", k.u64s, BKEY_U64S)?;

    // a leaf's btree, None for an interior node; past the btrees this code
    // knows, nothing's known of its keys
    let btree = (v.from.level == 0).then_some(v.from.btree);
    if btree.is_some_and(|b| b.0 >= Btree::NR) {
        return Ok(());
    }

    let ty = k.key_type();
    let known = ty.info().is_some();
    let strict = v.from.bits.flags().contains(ValidateFlags::commit) ||
        btree.is_none() ||
        known && !v.k.is::<Generic>();
    let allowed = match btree {
        None    => [BkeyType::deleted, BkeyType::btree_ptr,
                    BkeyType::btree_ptr_v2].iter().fold(0, |m, t| m | 1 << t.0),
        Some(b) => b.key_types(),
    };

    bkey_fsck_err_on!(v, strict && known && allowed & (1 << k.type_) == 0,
                      bkey_invalid_type_for_btree, "invalid key type for btree {} ({})",
                      NodeType(btree), ty.name().unwrap_or("(unknown)"))?;

    if btree.is_some_and(|b| b.is_extents()) && !k.key_type().is_extent_whiteout() {
        bkey_fsck_err_on!(v, k.size == 0, bkey_extent_size_zero, "size == 0")?;
        bkey_fsck_err_on!(v, u64::from(k.size) > k.p.offset, bkey_extent_size_greater_than_offset,
                          "size greater than offset ({} > {})", k.size, { k.p.offset })?;
    } else {
        bkey_fsck_err_on!(v, k.size != 0, bkey_size_nonzero, "size != 0")?;
    }

    if let Some(b) = btree {
        if b.has_snapshots() {
            bkey_fsck_err_on!(v, k.p.snapshot == 0, bkey_snapshot_zero, "snapshot == 0")?;
        } else if !b.has_snapshot_field() {
            bkey_fsck_err_on!(v, k.p.snapshot != 0, bkey_snapshot_nonzero, "nonzero snapshot")?;
        } else {
            /*
             * btree uses snapshot field but it's not required to be
             * nonzero
             */
        }

        bkey_fsck_err_on!(v, k.p == POS_MAX, bkey_at_pos_max, "key at POS_MAX")?;
    }
    Ok(())
}

/// the header, then the value.
pub fn bkey_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    bkey_header_validate(v)?;
    bkey_val_validate(v)
}

/// @r might be merged into @l - the same type and version, @r starting where
/// @l ends.
pub fn bkey_maybe_mergable(l: &Bkey, r: &Bkey) -> bool {
    l.type_ == r.type_ && { l.bversion } == { r.bversion } && l.p == r.start_pos()
}

/// @r merged into @l, by its type's merge - if they're mergable, and the
/// result isn't too big for a key.
pub fn bkey_merge(fs: &Fs, l: BkeyS<'_>, r: BkeySC<'_>) -> bool {
    bkey_maybe_mergable(l.k, r.k) &&
        u64::from(l.k.size) + u64::from(r.k.size) <= u64::from(u32::MAX) &&
        !key_merging_disabled() &&
        (l.k.key_type().ops().merge)(fs, l, r)
}

/// Key type @T's methods. The table dispatches by type, so a key that doesn't
/// arm to T has a value too short for it: validate and to_text report that,
/// swab and compat - before validate - leave it.
///
/// XXX: dispatching through the key type union's typed() would arm the key by
/// construction, and drop the *_typed() wrappers - a future cleanup.
pub const fn ops<T: BkeyOps>() -> Ops {
    Ops {
        validate:     validate_typed::<T>,
        to_text:      to_text_typed::<T>,
        swab:         swab_typed::<T>,
        merge:        T::merge,
        compat:       compat_typed::<T>,
        check_repair: T::check_repair,
        trigger:      T::TRIGGER,
    }
}

pub const UNKNOWN_OPS: Ops = Ops {
    validate:     |_| Ok(()),
    to_text:      |_, _, _| {},
    swab:         |_, _| {},
    merge:        |_, _, _| false,
    compat:       |_, _, _, _, _| {},
    check_repair: |_, _, _, _, _| Ok(()),
    trigger:      None,
};

fn validate_typed<T: BkeyOps>(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    match v.k.arm::<T>() {
        Some(k) => T::validate(&BkeyValidate { fs: v.fs, k, from: v.from }),
        None    => crate::bkey_fsck_err_on!(v, true, bkey_val_size_too_small, "bad val size ({} < {})",
                                            v.k.k.val_bytes(), v.k.k.key_type().min_val_size()),
    }
}

fn to_text_typed<T: BkeyOps>(out: &mut Printbuf, fs: Option<&Fs>, k: AnyKeySC<'_, Unvalidated>) {
    match k.arm::<T>() {
        Some(k) => T::to_text(out, fs, k),
        None    => prt!(out, "(value too small: {} < {})", k.k.val_bytes(), k.k.key_type().min_val_size()),
    }
}

fn swab_typed<T: BkeyOps>(fs: Option<&Fs>, k: AnyKeyS<'_, Unvalidated>) {
    if let Some(k) = k.arm::<T>() {
        T::swab(fs, k)
    }
}

fn compat_typed<T: BkeyOps>(btree: Btree, version: MetadataVersion, big_endian: bool, write: bool,
                            k: AnyKeyS<'_, Unvalidated>) {
    if let Some(k) = k.arm::<T>() {
        T::compat(btree, version, big_endian, write, k)
    }
}
