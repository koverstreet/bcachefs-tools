// SPDX-License-Identifier: GPL-2.0

use core::fmt;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bpos_eq, AnyKeySC, AnyVal, AnyVal_match, BKEY_U64S, BkeyS, BkeySC, BkeyVal, In,
    POS_MAX, POS_MIN, SPOS_MAX};
use crate::btree::iter::{BtreeIter, TransAttempt};
use crate::btree::trigger::TriggerOp;
use crate::debug::params::key_merging_disabled;
use crate::errcode::BchError;
use crate::format::{Bkey, BkeyType, Bpos, Btree, Cookie, Deleted, DiskBpos, Error,
    ExtentWhiteout, HashWhiteout, MetadataVersion, Set, Whiteout};
use crate::fs::{Fs, FsFlag};
use crate::init::error::BkeyValidate;
use crate::prt;
use crate::util::{vstructs::{Sections, Unvalidated}, Printbuf, ToText};
use sum_refinements::{sum_refinement, SumRefinement};
use cstruct_macros::{stable_enum, bitfield, BitfieldMembers, MaybeZeroable};
use nestify::nest;

#[stable_enum(closed)]
#[mask(ValidateFlags: u32)]
#[repr(u32)]
pub enum ValidateFlag {
    write = 0,
    commit = 1,
    silent = 2,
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
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers)]
    pub struct BkeyValidateContext {
        #[members]
        #>[bitfield(u16)]
        pub bits: pub struct BkeyValidateContextBits {
            #[bits(8)] pub from: BkeyValidateFrom,
            #[bits(8)] pub flags: ValidateFlags,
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
/// has none. Those given the key get it as their type: AnyVal_match! arms it.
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

    fn check_repair(_t: &TransAttempt<'_>, _iter: &BtreeIter<'_>, _btree: Btree, _level: u32,
                    _k: BkeySC<'_>) -> Result<(), BchError> {
        Ok(())
    }

    /// The type whose trigger its keys run: types share one, and an update
    /// from one to another of them runs it once, with both keys.
    const TRIGGER: Option<BkeyType> = None;

    /// Its trigger, if it's the type TRIGGER names.
    fn trigger(_t: &TransAttempt<'_>, _op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
        Ok(())
    }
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
        k.v().err().get().to_text(out)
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
        empty_val_validate(&v.into())
    }
}

impl BkeyOps for Set {
    fn validate(v: &BkeyValidate<'_, '_, Set<Unvalidated>>) -> Result<(), BchError> {
        empty_val_validate(&v.into())
    }

    fn merge(_fs: &Fs, l: BkeyS<'_>, r: BkeySC<'_>) -> bool {
        l.k.resize(l.k.size + r.k.size);
        true
    }
}

#[cold]
pub fn bpos_to_text(out: &mut Printbuf, p: impl BposFields) {
    if bpos_eq(&p, &POS_MIN) {
        prt!(out, "POS_MIN");
    } else if bpos_eq(&p, &POS_MAX) {
        prt!(out, "POS_MAX");
    } else if bpos_eq(&p, &SPOS_MAX) {
        prt!(out, "SPOS_MAX");
    } else {
        match p.inode() {
            u64::MAX => prt!(out, "U64_MAX:"),
            i        => prt!(out, "{i}:"),
        }
        match p.offset() {
            u64::MAX => prt!(out, "U64_MAX:"),
            o        => prt!(out, "{o}:"),
        }
        match p.snapshot() {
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

impl ToText for DiskBpos {
    fn to_text(&self, out: &mut Printbuf) {
        bpos_to_text(out, *self)
    }
}
crate::display_via_to_text!(DiskBpos);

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
pub fn val_to_text<'k>(out: &mut Printbuf, fs: Option<&Fs>, k: impl Into<AnyKeySC<'k, Unvalidated>>) {
    let k = k.into();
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

    AnyVal_match!(k.typed(), T(k) => T::to_text(out, fs, k), unknown(k) => {
        if k.k.key_type().info().is_some() {
            prt!(out, "(value too small: {} < {})", k.k.val_bytes(), k.k.key_type().min_val_size());
        }
    })
}

/// the header, and the value.
#[cold]
pub fn bkey_val_to_text<'k>(out: &mut Printbuf, fs: Option<&Fs>, k: impl Into<AnyKeySC<'k, Unvalidated>>) {
    let k = k.into();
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
/// the type's shortest, and that its sections are within it.
pub fn bkey_val_validate(v: &BkeyValidate<'_, '_>) -> Result<(), BchError> {
    if v.fs.flags.get(FsFlag::no_invalid_checks) {
        return Ok(());
    }

    AnyVal_match!(v.k.typed(), T(k) => {
                      if let Err(err) = k.v().check_sections() {
                          return Err(crate::bkey_fsck_err!(v, bkey_val_sections_bad, "{err}"));
                      }
                      T::validate(&BkeyValidate { fs: v.fs, k, from: v.from })
                  },
                  unknown(k) => crate::bkey_fsck_err_on!(v, k.k.key_type().info().is_some(), bkey_val_size_too_small,
                                                         "bad val size ({} < {})",
                                                         k.k.val_bytes(), k.k.key_type().min_val_size()))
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
#[inline(always)]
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
    if btree.is_some_and(|b| b.known().is_none()) {
        return Ok(());
    }

    let ty = k.key_type();
    let known = ty.info().is_some();
    let strict = v.from.bits.flags().contains(ValidateFlags::commit) ||
        btree.is_none() ||
        known && !v.k.is::<Generic>();
    let allowed = match btree {
        None    => BkeyType::deleted | BkeyType::btree_ptr | BkeyType::btree_ptr_v2,
        Some(b) => b.key_types(),
    };

    bkey_fsck_err_on!(v, strict && known && !allowed.has(ty),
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
        AnyVal_match!(l.as_sc().typed(), T(_) => T::merge(fs, l, r), unknown(_) => false)
}
