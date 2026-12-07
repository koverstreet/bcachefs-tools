// SPDX-License-Identifier: GPL-2.0

use crate::posix::{dirent_format, inode};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, AnyVal, BkeyI, BkeyS, BkeySC, BkeyVal, In, MutBkey, SPOS_MAX};
use sum_refinements::SumRefinement;
use crate::btree::trans::TransBox;
use crate::btree::update::UpdateKey;
use crate::posix::dirent_format::DirentName;
use crate::util::thin::ThinMut;
use crate::btree::iter::{
    polonius_key, BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, TransBkey, UpdateTriggerFlags,
};
use crate::posix::inode_format::InodeFlags;
use crate::posix::inode::InodeUnpacked;
use crate::snapshots::{subvolume::SubvolInum, snapshot, subvolume};
use crate::posix::check::{self, SnapshotsSeen};
use crate::posix::dirent::{self, Dirent, DirentTarget, Dirents};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::os::{checksum::{Checksum, Crc32c, Crc64}, unicode::UnicodeMap};
// a glob: userspace's are RustCrypto's, called through their traits
use crate::os::crypto::*;
use crate::util::vstructs::{plain_bytes, plain_bytes_mut, SelfSized, Validated};
use crate::util::os_str::OsStrExt;
use crate::util::siphash::{SipHash24, SIPHASH_KEY};
use crate::util::Printbuf;
use crate::{fsck_err, fsck_err_on, inode_fsck_err, prt};
use cstruct_macros::stable_enum;
use cstruct_macros::MaybeZeroable;
use crate::format::{Bpos, Btree, SbFeature, Deleted, HashWhiteout, StrHashKind,
    StrHashOpt};

#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable)]
pub struct HashInfo<'f> {
    pub inum_snapshot: u32,
    pub type_: StrHashKind,
    pub is_31bit: bool,
    pub cf_encoding: Option<&'f UnicodeMap>,
    /*
     * For crc32 or crc64 string hashes the first key value of
     * the siphash_key (k0) is used as the key.
     */
    pub siphash_key: SIPHASH_KEY,
}

/// A btree that's a hash table keyed by name: dirents, xattrs. The keys passed
/// to these are valid - from the btree, or built to be inserted.
pub trait HashTable {
    /// A name, or for xattrs a name and type.
    type Key<'k>: ?Sized;

    /// The type of the table's keys - a TableKey, as arm() narrows one.
    type Val: ?Sized + SumRefinement<AnyVal, Of: MutBkey<Mut = TableVal<Self>> + BkeyVal<State = Validated>> + 'static;

    const BTREE: Btree;

    fn hash_key(info: &HashInfo<'_>, key: &Self::Key<'_>) -> u64;

    fn hash_bkey(info: &HashInfo<'_>, k: TableKey<'_, Self>) -> u64;

    fn matches(k: TableKey<'_, Self>, key: &Self::Key<'_>) -> bool;

    fn same_name(a: TableKey<'_, Self>, b: TableKey<'_, Self>) -> bool;

    /// Whether @k is in the table as subvolume @inum.subvol sees it.
    fn is_visible(_inum: SubvolInum, _k: TableKey<'_, Self>) -> bool {
        true
    }
}

/// The value of a key of @T's.
pub type TableVal<T> = In<<T as HashTable>::Val, Validated>;

/// A key of @T's.
pub type TableKey<'k, T> = BkeySC<'k, TableVal<T>>;

/// The name hash, as it's running: what @info's type hashes with. crc32c and
/// crc64 are keyed with the first word of the siphash key, hashed first.
enum StrHash {
    Crc32c(Crc32c),
    Crc64(Crc64),
    SipHash(SipHash24),
}

impl StrHash {
    fn new(info: &HashInfo<'_>) -> Self {
        use crate::format::StrHashKind as T;

        let k0 = info.siphash_key.k0.get().to_le_bytes();

        match info.type_ {
            T::crc32c => Self::Crc32c(Crc32c::new(!0).chain_update(&k0)),
            T::crc64  => Self::Crc64(Crc64::new(!0).chain_update(&k0)),
            T::siphash_old | T::siphash => {
                let k = &info.siphash_key;
                Self::SipHash(SipHash24::new(k.k0.get(), k.k1.get()))
            }
            t => panic!("HashInfo: str_hash type {} isn't one", t.0),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Crc32c(crc) => crc.update(data),
            Self::Crc64(crc) => crc.update(data),
            Self::SipHash(h) => h.update(data),
        }
    }

    /// The hash: 63 bits, other than crc32c's 32.
    fn end(self) -> u64 {
        match self {
            Self::Crc32c(crc) => crc.finalize() as u64,
            Self::Crc64(crc) => crc.finalize() >> 1,
            Self::SipHash(h) => h.end() >> 1,
        }
    }
}

/// @parts, one after another, hashed under @info. With @maybe_31bit, the hash
/// is cut to fit a directory with 31 bit offsets.
pub fn hash_parts(info: &HashInfo<'_>, parts: &[&[u8]], maybe_31bit: bool) -> u64 {
    let mut h = StrHash::new(info);
    for p in parts {
        h.update(p);
    }
    h.end() & if maybe_31bit && info.is_31bit { i32::MAX as u64 } else { u64::MAX }
}

// ── The hash table operations ────────────────────────────────────────────
//
// A key's slot is where its name hashes to, or the first after it, probing
// past collisions and whiteouts: a hole ends a probe sequence, which is why
// deleting leaves a whiteout when a later key in the sequence would be cut
// off.

/// @k, if it's one of @T's keys, visible to subvolume @inum.subvol - all of
/// them are, with no inode number.
fn visible_key<T: HashTable>(inum: SubvolInum, k: BkeySC<'_>) -> Option<TableKey<'_, T>> {
    k.arm::<T::Val>().filter(|&k| inum.inum == 0 || T::is_visible(inum, k))
}

/// In inode @inum as seen in @snapshot: the key found, through @iter, or
/// ENOENT_str_hash_lookup.
pub fn lookup_in_snapshot<'i, 'a, T: HashTable>(
    t:         &'a TransAttempt<'_>,
    iter:      &'i mut BtreeIter<'a>,
    hash_info: &HashInfo<'_>,
    inum:      SubvolInum,
    key:       &T::Key<'_>,
    flags:     BtreeIterFlags,
    snapshot:  u32,
) -> Result<TableKey<'i, T>, BchError> {
    let flags = BtreeIterFlags::SLOTS | flags;
    *iter = BtreeIter::new(t, T::BTREE.0,
                           spos(inum.inum, T::hash_key(hash_info, key), snapshot), flags);

    // The key, or a hole: the end of its probe sequence
    let found = iter.find_max_norestart(t, pos(inum.inum, u64::MAX), |_, k| Ok(
        match visible_key::<T>(inum, k) {
            Some(k) => T::matches(k, key),
            None    => !k.k.key_type().is_hash_whiteout(),
        }))?;

    found.and_then(|k| visible_key::<T>(inum, k))
        .ok_or_else(|| t.fs().err(Errcode::ENOENT_str_hash_lookup))
}

/// In subvolume and inode @inum: the key found, through @iter, or
/// ENOENT_str_hash_lookup.
pub fn lookup<'i, 'a, T: HashTable>(
    t:         &'a TransAttempt<'_>,
    iter:      &'i mut BtreeIter<'a>,
    hash_info: &HashInfo<'_>,
    inum:      SubvolInum,
    key:       &T::Key<'_>,
    flags:     BtreeIterFlags,
) -> Result<TableKey<'i, T>, BchError> {
    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    lookup_in_snapshot::<T>(t, iter, hash_info, inum, key, flags, snapshot)
}

/// Point @iter at the slot @key would be inserted at, in subvolume and inode
/// @inum - the first that holds no visible key. ENOSPC_str_hash_create if the
/// table is full.
pub fn hole<'a, T: HashTable>(
    t:         &'a TransAttempt<'_>,
    iter:      &mut BtreeIter<'a>,
    hash_info: &HashInfo<'_>,
    inum:      SubvolInum,
    key:       &T::Key<'_>,
) -> Result<(), BchError> {
    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    let flags = BtreeIterFlags::SLOTS | BtreeIterFlags::INTENT;
    *iter = BtreeIter::new(t, T::BTREE.0,
                           spos(inum.inum, T::hash_key(hash_info, key), snapshot), flags);

    match iter.find_max_norestart(t, pos(inum.inum, u64::MAX),
                                  |_, k| Ok(visible_key::<T>(inum, k).is_none()))? {
        Some(_) => Ok(()),
        None    => Err(t.fs().err(Errcode::ENOSPC_str_hash_create)),
    }
}

/// Whether deleting the key at @start needs a whiteout left in its place: a
/// later key in the same probe sequence would be cut off without one.
pub fn needs_whiteout<'t, T: HashTable>(
    t:         &TransAttempt<'t>,
    hash_info: &HashInfo<'_>,
    start:     &BtreeIter<'t>,
) -> Result<bool, BchError> {
    let mut iter = start.copy();
    iter.set_flags(BtreeIterFlags::SLOTS);
    iter.advance();

    // A key that hashes at or before @start, or the end of the sequence
    let found = iter.find_max_norestart(t, SPOS_MAX, |_, k| Ok(
        match k.arm::<T::Val>() {
            Some(k) => T::hash_bkey(hash_info, k) <= start.pos().offset,
            None    => !k.k.key_type().is_hash_whiteout(),
        }))?;

    Ok(found.is_some_and(|k| k.is::<T::Val>()))
}

/// What a set does about a key of the same name. Both, as xattrs'
/// XATTR_CREATE | XATTR_REPLACE may be: an error either way.
#[stable_enum(closed)]
#[mask(SetFlags: u8)]
#[repr(u8)]
pub enum SetFlag {
    /// There mustn't be one: it's returned, and nothing inserted.
    MUST_CREATE = 0,
    /// There must be one, to replace.
    MUST_REPLACE = 1,
}

/// Where @insert goes, in inode @inum as seen in @snapshot: None, with @iter
/// at its slot and @insert's position set, for the caller to queue it there.
/// With SetFlags::MUST_CREATE, a key of the same name already there is
/// returned instead, through @iter; with MUST_REPLACE, there must be one.
fn slot_in_snapshot<'i, 'a, 't, T: HashTable>(
    t:            &'a TransAttempt<'t>,
    iter:         &'i mut BtreeIter<'a>,
    hash_info:    &HashInfo<'_>,
    inum:         SubvolInum,
    snapshot:     u32,
    insert:       BkeyS<'_, TableVal<T>>,
    set_flags:    SetFlags,
) -> Result<Option<TableKey<'i, T>>, BchError> {
    let fs = t.fs();
    let peek_flags = BtreeIterFlags::SLOTS | BtreeIterFlags::INTENT;
    let must_create  = set_flags.contains(SetFlags::MUST_CREATE);
    let must_replace = set_flags.contains(SetFlags::MUST_REPLACE);

    let inode = insert.k.p.inode;
    let insert_k = insert.as_sc();
    *iter = BtreeIter::new(t, T::BTREE.0, spos(inode, T::hash_bkey(hash_info, insert_k), snapshot),
                           peek_flags);

    // The first slot the key could go in, if there's no key of its name:
    let mut slot: Option<BtreeIter<'a>> = None;

    // A key of its name, or a hole: the end of its probe sequence
    let found = iter.find_max_norestart(t, pos(inode, u64::MAX), |iter, k| Ok(
        match visible_key::<T>(inum, k) {
            Some(k) => T::same_name(k, insert_k),     // else a hash collision
            None    => {
                if slot.is_none() && !must_replace {
                    slot = Some(iter.copy());
                }
                !k.k.key_type().is_hash_whiteout()
            }
        }))?;

    let Some(k) = found else {
        return Err(fs.err(Errcode::ENOSPC_str_hash_create));
    };

    if let Some(k) = visible_key::<T>(inum, k) {
        if must_create {
            // XXX polonius: returned here, @iter used below
            return Ok(Some(unsafe { polonius_key(k) }));
        }
    } else if must_replace {
        return Err(fs.err(Errcode::ENOENT_str_hash_set_must_replace));
    } else if let Some(slot) = slot.as_mut() {
        core::mem::swap(iter, slot);
    }

    insert.k.p = iter.pos().into();
    Ok(None)
}

/// In inode @inum as seen in @snapshot: where it went. EEXIST_str_hash_set if
/// its name is taken.
pub fn set_in_snapshot<'a, 't, T: HashTable>(
    t:            &'a TransAttempt<'t>,
    hash_info:    &HashInfo<'_>,
    inum:         SubvolInum,
    snapshot:     u32,
    mut insert:   ThinMut<'a, BkeyI<TableVal<T>>>,
    set_flags:    SetFlags,
    update_flags: UpdateTriggerFlags,
) -> Result<Bpos, BchError>
where
    BkeyI<TableVal<T>>: SelfSized,
    ThinMut<'a, BkeyI<TableVal<T>>>: Into<UpdateKey<'a>>,
{
    let mut iter = BtreeIter::uninit(t.trans());
    if slot_in_snapshot::<T>(t, &mut iter, hash_info, inum, snapshot, BkeyS::from(&mut *insert),
                             set_flags)?.is_some() {
        return Err(t.fs().err(Errcode::EEXIST_str_hash_set));
    }
    let p = insert.k.p.into();
    t.update(&iter, insert, update_flags)?;
    Ok(p)
}

/// In subvolume and inode @inum: where it went. EEXIST_str_hash_set if its
/// name is taken.
pub fn set<'a, 't, T: HashTable>(
    t:            &'a TransAttempt<'t>,
    hash_info:    &HashInfo<'_>,
    inum:         SubvolInum,
    mut insert:   ThinMut<'a, BkeyI<TableVal<T>>>,
    set_flags:    SetFlags,
    update_flags: UpdateTriggerFlags,
) -> Result<Bpos, BchError>
where
    BkeyI<TableVal<T>>: SelfSized,
    ThinMut<'a, BkeyI<TableVal<T>>>: Into<UpdateKey<'a>>,
{
    insert.k.p.inode = inum.inum;

    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    set_in_snapshot::<T>(t, hash_info, inum, snapshot, insert, set_flags, update_flags)
}

/// Leaves a whiteout if a later key in the same probe sequence needs one.
pub fn delete_at<'t, T: HashTable>(
    t:         &TransAttempt<'t>,
    hash_info: &HashInfo<'_>,
    iter:      &mut BtreeIter<'t>,
    flags:     UpdateTriggerFlags,
) -> Result<(), BchError> {
    let k = deletion(t, iter.pos(), needs_whiteout::<T>(t, hash_info, iter)?)?;
    t.update(iter, k, flags)
}

/// A key deleting @pos: a whiteout, if a later key in its probe sequence needs
/// one - @whiteout - else a deletion.
pub fn deletion<'a>(t: &'a TransAttempt<'_>, pos: Bpos, whiteout: bool)
    -> Result<ThinMut<'a, BkeyI>, BchError>
{
    Ok(if whiteout {
        t.alloc_dst(BkeyI::new(pos, HashWhiteout::default()))?.into_any()
    } else {
        t.alloc_dst(BkeyI::new(pos, Deleted::default()))?.into_any()
    })
}

/// In subvolume and inode @inum. ENOENT_str_hash_lookup if it isn't there.
pub fn delete<T: HashTable>(
    t:         &TransAttempt<'_>,
    hash_info: &HashInfo<'_>,
    inum:      SubvolInum,
    key:       &T::Key<'_>,
) -> Result<(), BchError> {
    let mut iter = BtreeIter::uninit(t.trans());
    lookup::<T>(t, &mut iter, hash_info, inum, key, BtreeIterFlags::INTENT)?;
    delete_at::<T>(t, hash_info, &mut iter, UpdateTriggerFlags::empty())
}

/// The hash type a new inode's dirents and xattrs get, from the str_hash
/// option. A value that isn't an option is a bug.
pub fn new_inode_type(fs: &Fs) -> StrHashKind {
    match fs.opts().str_hash() {
        StrHashOpt::crc32c  => StrHashKind::crc32c,
        StrHashOpt::crc64   => StrHashKind::crc64,
        StrHashOpt::siphash => {
            if fs.feature(SbFeature::new_siphash) {
                StrHashKind::siphash
            } else {
                StrHashKind::siphash_old
            }
        }
        o => panic!("str_hash option {} isn't one", o.0),
    }
}

/// Without hash_info_init()'s check that casefolding is enabled: for comparing
/// hash info, not hashing with it.
pub fn hash_info_init_unchecked<'f>(fs: &'f Fs, inode: &InodeUnpacked) -> HashInfo<'f> {
    let mut info = HashInfo {
        inum_snapshot: inode.bi_snapshot,
        type_:         inode.str_hash(),
        is_31bit:      inode.flag(InodeFlags::dirent_offset_31bit),
        cf_encoding:   inode::cf_encoding(fs, inode),
        siphash_key:   SIPHASH_KEY { k0: inode.bi_hash_seed, ..Default::default() },
    };

    // siphash_old's key is the first 16 bytes of the seed's sha256
    if info.type_ == StrHashKind::siphash_old {
        let digest = Sha256::digest(plain_bytes(&inode.bi_hash_seed));
        let key = plain_bytes_mut(&mut info.siphash_key);
        key.copy_from_slice(&digest[..key.len()]);
    }
    info
}

/// Field by field: memcmp() would compare padding.
impl PartialEq for HashInfo<'_> {
    fn eq(&self, other: &Self) -> bool {
        let map = |i: &Self| i.cf_encoding.map(core::ptr::from_ref);

        self.inum_snapshot == other.inum_snapshot &&
        self.type_         == other.type_ &&
        self.is_31bit      == other.is_31bit &&
        map(self)          == map(other) &&
        self.siphash_key   == other.siphash_key
    }
}

/// @inode's string hash: its type and seed, and if it's a casefolded
/// directory, the unicode map to fold names with - which the filesystem has to
/// have.
pub fn hash_info_init<'f>(
    fs:    &'f Fs,
    inode: &InodeUnpacked,
) -> Result<HashInfo<'f>, BchError> {
    if inode.casefold(fs) && fs.cf_encoding.as_ref().is_none() {
        return fs.throw(Errcode::casefold_dir_but_disabled);
    }
    Ok(hash_info_init_unchecked(fs, inode))
}

/// Check that @k is where its hash says it should be, repairing it if not. @s,
/// for the btrees whose keys are walked with all snapshots in fsck, gives the
/// snapshot visibility for repairs; a repair that moves a key to before @k's
/// position sets @updated_before_k_pos.
///
/// A mismatched @hash_info - an inode version whose hash seed or type differs
/// from its snapshot root's - is repaired and committed, and returned as a
/// restart: whatever the caller has cached about the inode is stale then.
pub fn check_key<T: HashTable>(
    t:                   &TransAttempt<'_>,
    s:                   Option<&mut SnapshotsSeen>,
    hash_info:           &mut HashInfo<'_>,
    k:                   BkeySC<'_>,
    updated_before_k_pos: &mut bool,
) -> Result<(), BchError> {
    // `bcachefs dump --sanitize` scrubs dirent names in place without
    // updating their hash positions, so every dirent looks misplaced and
    // same-length names collide: on such an image the names are meaningless,
    // and nothing is checked or "repaired".
    if T::BTREE == Btree::dirents && t.fs().dirents_sanitized() {
        return Ok(());
    }

    let Some(k) = needs_check::<T>(hash_info, k) else {
        return Ok(());
    };

    let s = match s {
        Some(s) => Seen::Walk(s),
        None    => Seen::Lazy(None),
    };
    let mut r = Repair { s, hash_info, updated_before_k_pos };
    r.check_key::<T>(t, k)
}

/// The cheap test, before walking anything: @k, if it's @T's and not at the
/// offset it hashes to, or for a dirent, not casefolded as its directory is.
fn needs_check<'k, T: HashTable>(hash_info: &HashInfo<'_>, k: BkeySC<'k>)
    -> Option<TableKey<'k, T>>
{
    let k = k.arm::<T::Val>()?;
    let miscased = k.arm::<dirent_format::Dirent>().map(|k| k.v())
        .is_some_and(|d| (d.d_casefold()) == hash_info.cf_encoding.is_none());

    (T::hash_bkey(hash_info, k) != k.k.p.offset || miscased).then_some(k)
}

// ── fsck: repairing hash table keys ──────────────────────────────────────
//
// check_key() above is the dirents_sanitized guard and the cheap "is this key
// where it hashes to" test. Everything past that test - a key that isn't
// where its hash says, or has a duplicate ahead of it in its probe sequence -
// is here.

/// Every version of an inode has the same hash seed and type: make
/// @bad_inode's match @snapshot_root's.
pub fn repair_inode_hash_info(
    t:             &TransAttempt<'_>,
    bad_inode:     &mut InodeUnpacked,
    snapshot_root: &InodeUnpacked,
) -> Result<(), BchError> {
    assert_eq!(bad_inode.bi_inum, snapshot_root.bi_inum);
    assert!(snapshot::is_ancestor(t, bad_inode.bi_snapshot, snapshot_root.bi_snapshot));

    if !fsck_err!(t, inode_snapshot_mismatch,
                  "inum {}: inode hash info in snapshots {}, {} mismatch\n{} {:x}\n{} {:x}\n\
                   setting the version in snapshot {} to the snapshot root's",
                  snapshot_root.bi_inum, bad_inode.bi_snapshot, snapshot_root.bi_snapshot,
                  bad_inode.str_hash(), bad_inode.bi_hash_seed,
                  snapshot_root.str_hash(), snapshot_root.bi_hash_seed,
                  bad_inode.bi_snapshot)? {
        return Ok(());
    }

    bad_inode.bi_hash_seed = snapshot_root.bi_hash_seed;
    bad_inode.set_str_hash(snapshot_root.str_hash());

    inode::fsck_write(t, bad_inode)?;
    t.commit_lazy(None, CommitFlags::NO_ENOSPC)
}

/// Whether dirent @d points at something that exists, as seen from its
/// snapshot: a subvolume, or an inode.
fn dirent_has_target(t: &TransAttempt<'_>, d: BkeySC<'_>) -> Result<bool, BchError> {
    match Dirent::new(d).expect("a dirent").target() {
        DirentTarget::Subvol { child, .. } =>
            Ok(subvolume::find_not_deleted(t, child).found()?.is_some()),
        DirentTarget::Inode { inum, .. } => {
            let mut iter = BtreeIter::new(t, Btree::inodes,
                                          spos(0, inum, d.k.p.snapshot), BtreeIterFlags::empty());
            Ok(iter.peek_slot(t)?.expect("a slot always has a key").is::<inode::Inodes>())
        }
    }
}

/// Of two keys with the same name in one probe sequence - @k, being checked,
/// and @dup, ahead of it - which one to delete.
enum DupResolution {
    DeleteK,
    DeleteDup,
    /// Both are valid dirents: rename @k out of the way, then delete it.
    RenameK,
}

fn hash_pick_winner<T: HashTable>(t: &TransAttempt<'_>, k: TableKey<'_, T>, dup: TableKey<'_, T>)
    -> Result<DupResolution, BchError>
{
    use DupResolution::*;

    Ok(if k.val_bytes() == dup.val_bytes() {
        // The same key twice: delete the second, which is at the wrong offset
        DeleteK
    } else if k.k.p.snapshot != dup.k.p.snapshot {
        // Delete the older key from the newer snapshot
        if k.k.p.snapshot < dup.k.p.snapshot { DeleteDup } else { DeleteK }
    } else if T::BTREE != Btree::dirents || !dirent_has_target(t, k.untyped())? {
        DeleteK
    } else if !dirent_has_target(t, dup.untyped())? {
        DeleteDup
    } else {
        RenameK
    })
}

/// Snapshot visibility at the key's position.
enum Seen<'r> {
    /// The walk's.
    Walk(&'r mut SnapshotsSeen),
    /// Out of a walk - from readdir - the snapshots that overwrote the key,
    /// worked out on first use.
    Lazy(Option<SnapshotsSeen>),
}

impl Seen<'_> {
    fn get(&mut self, t: &TransAttempt<'_>, btree: Btree, pos: Bpos)
        -> Result<&mut SnapshotsSeen, BchError>
    {
        match self {
            Seen::Walk(s) => Ok(s),
            Seen::Lazy(s) => {
                if s.is_none() {
                    *s = Some(SnapshotsSeen::overwrites(t, btree, pos)?);
                }
                Ok(s.as_mut().expect("just computed"))
            }
        }
    }
}

/// What the repairs for one key share.
struct Repair<'r, 'f> {
    s:                    Seen<'r>,
    hash_info:            &'r mut HashInfo<'f>,
    updated_before_k_pos: &'r mut bool,
}

impl Repair<'_, '_> {
    /// @new, at @pos, may be a dirent that moved: point its inodes at it.
    fn update_backpointers<T: HashTable>(
        &mut self,
        t:   &TransAttempt<'_>,
        pos: Bpos,
        new: &BkeyI,
    ) -> Result<(), BchError> {
        let s = self.s.get(t, T::BTREE, pos)?;
        check::fsck_update_backpointers(t, s, new)
    }

    /// All versions of an inode must have the same hash seed and type: check
    /// the hash info in use is the snapshot root's, before repairing with it.
    fn check_hash_info(&mut self, t: &TransAttempt<'_>, inum: u64) -> Result<(), BchError> {
        let fs = t.fs();
        let hash_info = &*self.hash_info;

        let snapshot_root = inode::find_oldest_snapshot(t, inum, hash_info.inum_snapshot)?;
        let hash_root = hash_info_init_unchecked(fs, &snapshot_root);

        if hash_info.type_ == hash_root.type_ && hash_info.siphash_key == hash_root.siphash_key {
            return Ok(());
        }

        let mut bad_inode = inode::find_by_inum_snapshot(t, inum, hash_info.inum_snapshot,
                                                         BtreeIterFlags::empty())?;
        assert!(*hash_info == hash_info_init_unchecked(fs, &bad_inode),
                "hash info in use doesn't match inode {inum}:{}", hash_info.inum_snapshot);

        repair_inode_hash_info(t, &mut bad_inode, &snapshot_root)
    }

    /// Give dirent @old a new name, "<name>.fsck_renamed-<n>", in the same
    /// directory and snapshot - to keep both of two valid dirents with the
    /// same name.
    fn rename_dirent(&mut self, t: &TransAttempt<'_>, old: BkeySC<'_>)
        -> Result<(), BchError>
    {
        let fs = t.fs();
        let old_d = Dirent::new(old).expect("a dirent");
        let old_name = old_d.name();
        let dir = SubvolInum { subvol: 0, inum: old.k.p.inode };

        // each name's dirent in turn, in one room grown to the longest - in a
        // casefolded directory each name casefolded into one buffer
        let mut room = TransBkey::new_in(BkeyI::new(old.k.p.into(), Deleted::default()), t.allocator())?;
        let mut cf_buf = match self.hash_info.cf_encoding {
            Some(_) => Some(TransBox::leak(t.alloc_slice::<u8>(dirent::CASEFOLD_MAX)?)),
            None    => None,
        };

        // printed only if every name is taken, with a sample of the dirents
        // already at the fsck_renamed-N names
        let mut msg = fs.log().msg();
        msg.set_suppressed(true);
        write!(msg, "couldn't rename dirent to resolve hash collision: all 1000 \"");
        msg.write_bytes(old_name.as_bytes());
        prt!(&mut msg, ".fsck_renamed-N\" names in dir inum {} snapshot {} are taken\n\
                        renaming:\n  {}\ncollided with:",
             { old.k.p.inode }, { old.k.p.snapshot }, old.to_text(fs));

        let mut msg = msg.indent(2);
        for i in 0..1000 {
            let mut name = Printbuf::new();
            name.write_bytes(old_name.as_bytes());
            write!(name, ".fsck_renamed-{i}");
            let name = name.as_os_str();

            let names = match (self.hash_info.cf_encoding, cf_buf.as_deref_mut()) {
                (Some(map), Some(buf)) =>
                    DirentName::Casefolded { name, cf: dirent::casefold_into(fs, map, name, buf)? },
                _ => DirentName::Plain(name),
            };
            let v = dirent_format::Dirent::new(old_d.target(), names)?;
            room.set(BkeyI::new(old.k.p.into(), v))?;
            let new = BkeyS::from(&mut room).arm::<dirent_format::Dirent>().expect("a dirent, as just made");

            let mut iter = BtreeIter::uninit(t.trans());
            match slot_in_snapshot::<Dirents>(t, &mut iter, self.hash_info, dir,
                                              old.k.p.snapshot, new,
                                              SetFlags::MUST_CREATE)? {
                None => {
                    *self.updated_before_k_pos |= room.k().p < old.k.p;
                    self.update_backpointers::<Dirents>(t, old.k.p.into(), room.as_ref())?;
                    return t.update(&iter, room, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE);
                }
                // name taken - record a sample of the dirents that hold them
                Some(dup) if i < 10 => prt!(msg, "\n{}", dup.to_text(fs)),
                Some(_) => {}
            }
        }
        msg.set_suppressed(false);
        Err(fs.err(Errcode::EEXIST_str_hash_set))
    }

    /// @k and @dup, ahead of it in its probe sequence, have the same name:
    /// delete one, or rename @k out of the way.
    fn dup_entries<T: HashTable>(
        &mut self,
        t:   &TransAttempt<'_>,
        k:   TableKey<'_, T>,
        dup: TableKey<'_, T>,
    ) -> Result<(), BchError> {
        let fs = t.fs();

        let res = hash_pick_winner::<T>(t, k, dup)?;
        let rename = matches!(res, DupResolution::RenameK);

        if !inode_fsck_err!(t, k.k.p.into(), hash_table_key_duplicate,
                            "duplicate hash table keys{}\n{}\n{}",
                            if rename { ", both point to valid inodes" } else { "" },
                            k.to_text(fs), dup.to_text(fs))? {
            return Ok(());
        }

        if rename {
            self.rename_dirent(t, k.untyped())?;
        }

        // @dup was found by a lookup from @k's snapshot, so if they're in
        // different snapshots @k is the descendant: delete the loser at @k's
        // snapshot. @dup losing, that whiteouts the ancestor's entry in @k's
        // view without touching the ancestor's own.
        let loser = if matches!(res, DupResolution::DeleteDup) { dup.k.p } else { k.k.p };

        let mut iter = BtreeIter::new(t, T::BTREE,
                                      spos(loser.inode, loser.offset, k.k.p.snapshot),
                                      BtreeIterFlags::SLOTS);
        iter.traverse(t)?;
        delete_at::<T>(t, self.hash_info, &mut iter, UpdateTriggerFlags::empty())?;
        t.commit_lazy(None, CommitFlags::NO_ENOSPC)
    }

    /// Put @k in its proper location - unless a key of the same name is
    /// there, or with @dup, already known to be ahead of it: then resolve the
    /// duplicate.
    fn repair_key<T: HashTable>(
        &mut self,
        t:   &TransAttempt<'_>,
        k:   TableKey<'_, T>,
        dup: Option<TableKey<'_, T>>,
    ) -> Result<(), BchError> {
        let btree = T::BTREE;

        if let Some(dup) = dup {
            return self.dup_entries::<T>(t, k, dup);
        }

        let mut new = t.bkey_make_mut_noupdate(k)?;
        let mut iter = BtreeIter::uninit(t.trans());
        let dir = SubvolInum { subvol: 0, inum: k.k.p.inode };

        if let Some(dup) = slot_in_snapshot::<T>(t, &mut iter, self.hash_info, dir,
                                                 k.k.p.snapshot, new.as_s(),
                                                 SetFlags::MUST_CREATE)? {
            return self.dup_entries::<T>(t, k, dup);
        }
        let new_pos = Bpos::from(new.k().p);
        let k_pos = Bpos::from(k.k.p);
        self.update_backpointers::<T>(t, k_pos, new.as_ref())?;
        t.update(&iter, new, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;

        *self.updated_before_k_pos |= new_pos < k_pos;

        t.insert_snapshot_whiteouts(btree, k_pos, new_pos)?;

        let mut k_iter = BtreeIter::new(t, btree, k_pos, BtreeIterFlags::SLOTS);
        k_iter.traverse(t)?;
        delete_at::<T>(t, self.hash_info, &mut k_iter, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;

        t.commit_lazy(None, CommitFlags::NO_ENOSPC)
    }

    /// @k can't be found by lookup - it's before the slot @hash it hashes
    /// to, or there's a hole in between: move it.
    fn bad_hash<T: HashTable>(&mut self, t: &TransAttempt<'_>, k: TableKey<'_, T>, hash: u64)
        -> Result<(), BchError>
    {
        self.check_hash_info(t, k.k.p.inode)?;

        if fsck_err!(t, hash_table_key_wrong_offset,
                     "hash table key at wrong offset: should be at {hash}\n{}",
                     k.to_text(t.fs()))? {
            return self.repair_key::<T>(t, k, None);
        }
        Ok(())
    }

    /// A dirent's casefolding has to match its directory's: if it doesn't,
    /// recreate it with the directory's, and return str_hash_key_repaired - @k
    /// is gone.
    fn check_dirent(&mut self, t: &TransAttempt<'_>, k: BkeySC<'_>) -> Result<(), BchError> {
        let fs = t.fs();
        let d = Dirent::new(k).expect("a dirent");

        if !fsck_err_on!(t, (d.v().d_casefold()) == self.hash_info.cf_encoding.is_none(),
                         dirent_casefold_mismatch,
                         "dirent casefold does not match dir casefold\n{}", k.to_text(fs))? {
            return Ok(());
        }

        let mut new = dirent::create_key(t, self.hash_info, k.k.p.inode, d.name(), None, d.target())?;
        new.k.p.snapshot = k.k.p.snapshot;

        let mut iter = BtreeIter::new(t, Btree::dirents, k.k.p.into(), BtreeIterFlags::SLOTS);
        delete_at::<Dirents>(t, self.hash_info, &mut iter,
                             UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;

        self.repair_key::<Dirents>(t, (&*new).as_sc(), None)?;
        Err(fs.err(Errcode::str_hash_key_repaired))
    }

    /// The rest of check_key(), for a key not at the offset it hashes to:
    /// walk its probe sequence for an empty slot or a duplicate.
    fn check_key<T: HashTable>(&mut self, t: &TransAttempt<'_>, hash_k: TableKey<'_, T>)
        -> Result<(), BchError>
    {
        let hash = T::hash_bkey(self.hash_info, hash_k);
        if hash_k.k.p.offset < hash {
            return self.bad_hash::<T>(t, hash_k, hash);
        }

        // Probing from the slot it hashes to: itself, a duplicate - a key with
        // the same name - or a hole, which lookups would stop at
        let mut iter = BtreeIter::new(t, T::BTREE.0,
                                      spos(hash_k.k.p.inode, hash, hash_k.k.p.snapshot),
                                      BtreeIterFlags::SLOTS);
        let found = iter.find_max_norestart(t, SPOS_MAX, |_, k| Ok(
            k.k.p == hash_k.k.p ||
            k.arm::<T::Val>().is_some_and(|k| T::same_name(k, hash_k)) ||
            k.k.key_type().is_deleted()))?;

        match found {
            Some(k) if k.k.p == hash_k.k.p => {}
            Some(hole) if hole.k.key_type().is_deleted() => return self.bad_hash::<T>(t, hash_k, hash),
            Some(dup) => {
                let dup = dup.arm::<T::Val>().expect("a key of the same name");
                // A repair of the hash info commits, and restarts: past this,
                // nothing's been committed and @dup is still good
                self.check_hash_info(t, hash_k.k.p.inode)?;
                self.repair_key::<T>(t, hash_k, Some(dup))?;
            }
            None => {}
        }

        if hash_k.is::<dirent_format::Dirent>() {
            self.check_dirent(t, hash_k.untyped())?;
        }
        Ok(())
    }
}
