// SPDX-License-Identifier: GPL-2.0

//! Per-inode io path options: storage, resolution against filesystem defaults,
//! inheritance, propagation to ancestor snapshots.
//!
//! And struct InodeOpts, the io options data is written with: the
//! filesystem's, an inode's, and a key's - get_io_opts(), by what the key is,
//! the options of the inode it's in as of its snapshot for a file's data.
//!
//! BCH_INODE_OPTS(): the options an inode can set for itself and what's below
//! it. Stored with a +1 bias: 0 is unset (inherit), 1 is an explicit "none";
//! bi_fields_set says which were set on the inode itself, rather than
//! propagated from a parent. Nothing outside this file should touch
//! bi_<option> directly.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{spos, BkeyI, BkeySC, POS_MIN};
use crate::util::{vstructs::Unvalidated, Printbuf, ToText};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans, CommitFlags, CommitOpts,
                         TransAttempt, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::alloc::disk_groups_format::TargetEncoded;
use crate::data::compress::CompressionOptValue;
use crate::data::reconcile::format::{ExtentReconcile, ReconcileOpt_arms};
use crate::data::reconcile::work::ReconcileScan;
use crate::opts::{InodeOpts, Opt, OptValue, Opts, OptsGiven};
use crate::posix::inode::InodeUnpacked;
use crate::posix::inode_format::{InodeOptId, InodeOptIds, InodeOptId_arms, InodeFlags};
use crate::types::Biased;
use crate::posix::logged_ops_format::LoggedOpInodeOptPropagate;
use crate::data::ptrs::{BtreePtrs, Ptrs};
use crate::data::reconcile::trigger::{BkeyVReconcile, PerSnapshotIoOpts, SnapshotIoOptsEntry};
use crate::data::{extents::UserData, reflink::Indirect, reflink_format::ReflinkP};
use crate::errcode::{Errcode, BchError, Found};
use crate::fs::Fs;
use crate::sb::errors::FsckFlags;
use crate::snapshots::{snapshot, subvolume};
use crate::os::kernel::unlikely;
use crate::{fsck_err_flags, opts};
use crate::posix::{inode, logged_ops};
use core::ffi::CStr;
use core::ops::ControlFlow;
use cstruct_macros::MaybeZeroable;
use crate::data_structures::enum_array::ArrayEnum;
use crate::format::{Btree, Bkey, CsumOpt, SbCompat};

/*
 * What changing an inode's options leaves for after the commit: an inode
 * option change has to reach existing data (a reconcile scan) and older
 * snapshots of the inode (the propagate logged op, finished after commit).
 */
#[derive(Default, MaybeZeroable)]
pub struct InodeOptChange {
    pub reconcile_changed: bool,
    pub propagate: BkeyI<LoggedOpInodeOptPropagate>,
}

const NR: usize = InodeOptId::NR as usize;

struct Desc {
    /// The filesystem option it is
    opt:    &'static dyn Opt,
    get:    fn(&InodeUnpacked) -> Option<OptValue>,
    set:    fn(&mut InodeUnpacked, Option<OptValue>),
    /// The field, as stored: one this version knows the value of or not
    is_set: fn(&InodeUnpacked) -> bool,
    copy:   fn(&InodeUnpacked, &mut InodeUnpacked) -> bool,
}

macro_rules! descs {
    ($(($name:tt, $nr:tt, $($ty:tt)+)),* $(,)?) => { crate::paste! { [$(Desc {
        opt:    &crate::opts::opt::$name,
        get:    |inode| inode.[<bi_ $name>].get().map(OptValue::$name),
        // one its field doesn't hold is none, as one it holds that this
        // version doesn't know reads as none
        set:    |inode, v| inode.[<bi_ $name>] = match v {
            Some(OptValue::$name(v)) => Biased::new(Some(v)).unwrap_or_default(),
            None                     => Biased::NONE,
            Some(v) => panic!("inode option {}: set to option {}'s value", stringify!($name), v.opt().name()),
        },
        is_set: |inode| inode.[<bi_ $name>].is_some(),
        copy:   |src, dst| {
            let changed = dst.[<bi_ $name>] != src.[<bi_ $name>];
            dst.[<bi_ $name>] = src.[<bi_ $name>];
            changed
        },
    }),*] } };
}

/// In InodeOptId's order.
const DESCS: [Desc; NR] = InodeOptId_arms!(descs);

/// An inode option: an InodeOptId below InodeOptId::NR.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InodeOpt(InodeOptId);

impl InodeOpt {
    pub const fn of(id: InodeOptId) -> Self {
        assert!(id.known().is_some(), "not an inode option");
        InodeOpt(id)
    }

    pub fn all() -> impl Iterator<Item = InodeOpt> {
        InodeOptId::ALL.iter().map(|&i| InodeOpt(i))
    }

    /// The inode option filesystem option @opt is, if it's one.
    pub fn from_opt(opt: &dyn Opt) -> Option<InodeOpt> {
        Self::all().find(|i| i.opt().index() == opt.index())
    }

    pub fn id(self) -> InodeOptId {
        self.0
    }

    fn desc(self) -> &'static Desc {
        &DESCS[self.0]
    }

    pub fn opt(self) -> &'static dyn Opt {
        self.desc().opt
    }

    pub fn name(self) -> &'static CStr {
        Opts::C_NAMES[self.opt().index()]
    }

    /// Its value on @inode: None for not set - or one this version doesn't
    /// know, written by one that knew more.
    pub fn get(self, inode: &InodeUnpacked) -> Option<OptValue> {
        (self.desc().get)(inode)
    }

    /// Set to @v, its option's - or with None, not set.
    pub fn set(self, inode: &mut InodeUnpacked, v: Option<OptValue>) {
        (self.desc().set)(inode, v)
    }

    /// Whether @inode has a value of it, whether or not this version knows it.
    pub fn is_set(self, inode: &InodeUnpacked) -> bool {
        (self.desc().is_set)(inode)
    }

    /// @dst's set as @src's is, a value this version doesn't know as well:
    /// whether that changed it.
    pub fn copy(self, src: &InodeUnpacked, dst: &mut InodeUnpacked) -> bool {
        (self.desc().copy)(src, dst)
    }

    /// Whether it's set on @inode itself, not inherited: bi_fields_set.
    pub fn is_own(self, inode: &InodeUnpacked) -> bool {
        inode.bi_fields_set.has(self.0)
    }

    pub fn set_own(self, inode: &mut InodeUnpacked, own: bool) {
        inode.bi_fields_set.set(self.0, own);
    }
}

/// Copy the options @dst inherits from @src - everything it hasn't set for
/// itself, and casefolding only for a directory. Called when a file moves
/// between directories. Whether anything changed.
pub fn reinherit_attrs(dst: &mut InodeUnpacked, src: &InodeUnpacked) -> bool {
    let mut ret = false;

    for opt in InodeOpt::all() {
        if !dst.is_dir() && opt.id() == InodeOptId::casefold {
            continue;
        }

        if opt.is_own(dst) {
            continue;
        }

        ret |= opt.copy(src, dst);
    }

    ret
}

/// Those @inode sets - with a value this version knows.
pub fn inode_opts_to_opts(inode: &InodeUnpacked) -> OptsGiven {
    let mut ret = OptsGiven::default();

    for v in InodeOpt::all().filter_map(|opt| opt.get(inode)) {
        ret.set_value(v);
    }
    ret
}

impl InodeOpts {
    /// The options that follow from others, and what doesn't combine.
    pub fn fixups(&mut self) {
        /*
         * A derived value comes from wherever its source did: shared data's
         * options keep only what's marked as the inode's, and would lose it.
         */
        if self.background_target == TargetEncoded::NONE {
            self.background_target = self.foreground_target;
            self.set_background_target_from_inode(self.foreground_target_from_inode());
        }
        if !self.background_compression.compresses() && !self.background_compression_from_inode() {
            self.background_compression = self.compression;
            self.set_background_compression_from_inode(self.compression_from_inode());
        }
        if self.data_replicas == 1 {
            self.erasure_code = false;
        }
        if self.nocow {
            let from_inode = self.nocow_from_inode();
            self.compression = CompressionOptValue::NONE;
            self.background_compression = CompressionOptValue::NONE;
            self.data_checksum = CsumOpt::none;
            self.erasure_code = false;
            self.set_compression_from_inode(from_inode);
            self.set_background_compression_from_inode(from_inode);
            self.set_data_checksum_from_inode(from_inode);
            self.set_erasure_code_from_inode(from_inode);
        }
    }
}

/// The filesystem's io options, or for metadata its metadata options.
pub fn get_fs(fs: &Fs, metadata: bool) -> InodeOpts {
    let o = &fs.opts;
    let mut ret = InodeOpts::default();
    macro_rules! get {
        ($(($name:ident, $($rest:tt)*)),* $(,)?) => { $(ret.$name = o.$name.get().into();)* };
    }
    InodeOptId_arms!(get);
    ret.change_cookie = fs.opt_change_cookie.get();

    if metadata {
        ret.background_target = match o.metadata_target.get() {
            TargetEncoded::NONE => o.foreground_target.get(),
            t => t,
        };
        ret.data_replicas = o.metadata_replicas.get();
        ret.data_checksum = o.metadata_checksum.get();
        ret.compression = CompressionOptValue::NONE;
        ret.background_compression = CompressionOptValue::NONE;
        ret.erasure_code = false;
    } else {
        ret.fixups();
    }
    ret
}

/// Each, name=value, comma separated.
#[cold]
pub fn opts_to_text(out: &mut Printbuf, fs: &Fs, opts: &InodeOpts) {
    macro_rules! values {
        ($(($name:ident, $($rest:tt)*)),* $(,)?) => {
            [$(crate::opts::OptValue::$name(opts.$name)),*]
        };
    }
    out.join(",", InodeOptId_arms!(values), |out, v| {
        write!(out, "{}=", v.opt().name());
        v.to_text(out, Some(fs), None, opts::OptShowFlags::empty());
    });
}

/// get_inode() of the inode @k.
// not inlined: its unpacked inode would be in its callers' frames, under their lookups
#[inline(never)]
pub fn get_inode_key(fs: &Fs, k: BkeySC<'_, inode::Inodes>) -> InodeOpts {
    get_inode(fs, &inode::unpack(fs, k))
}

/// @inode's io options: its own where it sets them, the filesystem's where it
/// doesn't, and for each which.
pub fn get_inode(fs: &Fs, inode: &InodeUnpacked) -> InodeOpts {
    let mut ret = InodeOpts::default();

    macro_rules! get {
        ($(($name:tt, $nr:tt, $($ty:tt)+)),* $(,)?) => { crate::paste! { $(
            // one its type doesn't hold - a target past ten bits - is the
            // filesystem's, as below
            match inode.[<bi_ $name>].get() {
                Some(v) => {
                    ret.$name = v;
                    ret.[<set_ $name _from_inode>](true);
                }
                None => {
                    ret.$name = fs.opts.$name.get().into();
                    ret.[<set_ $name _from_inode>](false);
                }
            }
        )* } };
    }
    InodeOptId_arms!(get);

    /*
     * Forward compatibility: inodes written by newer versions may carry
     * checksum/compression types we don't know about — fall back to the
     * filesystem option for new writes. Reads are unaffected, extents
     * carry their own types. (This is why these aren't validated at
     * btree read time: that would reject valid inodes from newer
     * versions.)
     */
    if unlikely(ret.data_checksum.known().is_none()) {
        ret.data_checksum = fs.opts.data_checksum.get();
        ret.set_data_checksum_from_inode(false);
    }
    if unlikely(!ret.compression.valid()) {
        ret.compression = fs.opts.compression.get();
        ret.set_compression_from_inode(false);
    }
    if unlikely(!ret.background_compression.valid()) {
        ret.background_compression = fs.opts.background_compression.get();
        ret.set_background_compression_from_inode(false);
    }

    ret.change_cookie = fs.opt_change_cookie.get();

    ret.fixups();
    ret
}

// ── A key's io options ───────────────────────────────────────────────────

/// The io options @k's data is written with: a btree node pointer's, the
/// filesystem's metadata options; a file's data, its inode's, as of its
/// snapshot; reflinked data, the filesystem's, with those its reconcile entry
/// has from an inode; anything else, the filesystem's.
///
/// @s caches them across a scan in key order: the filesystem's, and every
/// snapshot version of the inode it's on.
pub fn get_io_opts(t: &TransAttempt<'_, '_>, s: Option<&mut PerSnapshotIoOpts>, k: BkeySC<'_>)
    -> Result<InodeOpts, BchError>
{
    enum Mode { Metadata, Reflink, User }
    let fs = t.fs();

    let mode = if k.is::<BtreePtrs>() {
        Mode::Metadata
    } else if k.is::<Indirect>() {
        Mode::Reflink
    } else if k.is::<UserData>() || k.is::<ReflinkP>() {
        if unlikely(k.k.p.snapshot == 0) {
            fs.log().err(crate::message!("user data key with snapshot == 0\n{}", k.to_text(fs)));
            crate::warn_on!(true);
            return Ok(get_fs(fs, false));
        }
        Mode::User
    } else {
        // KEY_TYPE_error?
        return Ok(get_fs(fs, false));
    };
    let metadata = matches!(mode, Mode::Metadata);
    let inum = k.k.p.inode;

    let mut opts = match s {
        None => {
            let mut opts = get_fs(fs, metadata);
            if matches!(mode, Mode::User) {
                let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, k.k.p.snapshot), BtreeIterFlags::CACHED);
                match iter.peek_slot(t) {
                    Ok(k) => if let Some(k) = k.and_then(|k| k.arm::<inode::Inodes>()) {
                        opts = get_inode_key(fs, k);
                    },
                    Err(e) if e.is_restart() => return Err(e),
                    Err(_) => {}
                }
            }
            opts
        }
        Some(s) => {
            if s.fs_io_opts.change_cookie != fs.opt_change_cookie.get() || s.metadata != metadata {
                s.fs_io_opts = get_fs(fs, metadata);
                s.metadata   = metadata;
                s.cur_inum   = 0;
                s.d.clear();
            }

            if matches!(mode, Mode::User) {
                let d = &mut s.d;

                if s.cur_inum != inum {
                    d.clear();

                    // norestart: callers - fsck repair paths - may have
                    // updates queued, which an internal trans_begin() would
                    // clobber
                    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, 0),
                                                  BtreeIterFlags::ALL_SNAPSHOTS);
                    iter.for_each_max_norestart(t, spos(0, inum, u32::MAX), |_, inode_k| {
                        if let Some(inode_k) = inode_k.arm::<inode::Inodes>() {
                            let e = SnapshotIoOptsEntry {
                                snapshot: inode_k.k.p.snapshot,
                                io_opts:  get_inode_key(fs, inode_k),
                            };
                            d.push(e)?;
                        }
                        Ok(())
                    })?;

                    s.cur_inum = inum;
                    s.inum_scan_cookie = false;
                }

                if let Some(e) = d.iter().find(|e| snapshot::is_ancestor(t, k.k.p.snapshot, e.snapshot)) {
                    return Ok(e.io_opts);
                }
            }
            s.fs_io_opts
        }
    };

    let old = k.arm::<Ptrs>().filter(|_| matches!(mode, Mode::Reflink)).and_then(|k| k.reconcile_opts(fs).copied());
    if let Some(old) = old {
        macro_rules! from_inode {
            ($(($name:tt, $nr:expr)),* $(,)?) => { crate::paste! { $(
                if old.[<$name _from_inode>]() != 0 {
                    opts.$name = old.$name();
                }
                opts.[<set_ $name _from_inode>](old.[<$name _from_inode>]() != 0);
            )* } };
        }
        ReconcileOpt_arms!(from_inode);

        // The entry was written under the fixups of its day: today's may
        // have grown, and downstream needs a combination valid under them.
        opts.fixups();

        // A checksum or compression type we don't know is an incompat
        // feature, so shouldn't have mounted - this is for a versioning
        // mistake: the filesystem's options, as get_inode() falls back to.
        if unlikely(opts.data_checksum.known().is_none()) {
            opts.data_checksum = fs.opts.data_checksum.get();
            opts.set_data_checksum_from_inode(false);
        }
        if unlikely(!opts.background_compression.valid()) {
            opts.background_compression = fs.opts.background_compression.get();
            opts.set_background_compression_from_inode(false);
        }
    }
    Ok(opts)
}

// ── Propagation to ancestor snapshots ────────────────────────────────────

/// What the inode versions off the path have set: which options, and of
/// data_replicas the most.
struct Claimed {
    set:           InodeOptIds,
    data_replicas: Option<u8>,
}

/*
 * What's set by the inode versions below @ancestor and off the path from
 * @origin_snapshot.
 *
 * A snapshot with no inode key isn't seen, deliberately: it reads @ancestor,
 * so it should follow the change.
 */
fn claimed_off_path(t: &TransAttempt<'_, '_>, inum: u64, ancestor: u32, origin_snapshot: u32)
    -> Result<Claimed, BchError>
{
    let fs = t.fs();
    let mut claimed = Claimed { set: InodeOptIds::empty(), data_replicas: None };

    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, 0), BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_max_norestart(t, spos(0, inum, u32::MAX), |_, k| {
        let snapshot = k.k.p.snapshot;

        let Some(k) = k.arm::<inode::Inodes>() else {
            return Ok(());
        };
        if snapshot == ancestor ||
           !snapshot::is_ancestor(t, snapshot, ancestor) ||
           snapshot::is_ancestor(t, origin_snapshot, snapshot) {
            return Ok(());
        }

        let inode = inode::unpack(fs, k);

        claimed.set |= InodeOpt::all().filter(|opt| opt.is_set(&inode)).map(InodeOpt::id).collect::<InodeOptIds>();
        if let Some(OptValue::data_replicas(r)) = InodeOpt::of(InodeOptId::data_replicas).get(&inode) {
            claimed.data_replicas = claimed.data_replicas.max(Some(r));
        }
        Ok(())
    })?;

    Ok(claimed)
}

/*
 * Is @snapshot the master subvolume - the one in a tree that isn't itself a
 * snapshot? check_snapshot_tree() maintains that.
 *
 * A tree need not have one: set_deleted() clears master_subvol and only fsck
 * elects a replacement. Not damage, just no tiebreak - hence ENOENT is false,
 * not an error.
 */
fn snapshot_is_master_subvol(t: &TransAttempt<'_, '_>, snapshot: u32) -> Result<bool, BchError> {
    let Some(st) = snapshot::tree_lookup(t, t.fs().snapshots.tree(snapshot)).found()? else { return Ok(false) };

    let master_subvol = st.master_subvol.get();
    if master_subvol == 0 {
        return Ok(false);
    }

    Ok(subvolume::get(t, master_subvol, false).found()?.is_some_and(|s| s.snapshot.get() == snapshot))
}

/*
 * Which branch wins: see the Principles of Operation.
 *
 * data_replicas maxes over @src and claims, not @dst - that would ratchet.
 * @dst agreeing skips the write, not the climb.
 */
fn merge_into_ancestor(
    src:           &InodeUnpacked,
    dst:           &mut InodeUnpacked,
    claimed:       &Claimed,
    src_is_master: bool,
) -> bool {
    let mut changed = false;

    for opt in InodeOpt::all() {
        if !opt.is_set(src) {
            continue;
        }

        if opt.id() == InodeOptId::data_replicas {
            let v = match (opt.get(src), claimed.data_replicas) {
                (Some(OptValue::data_replicas(r)), Some(c)) => Some(OptValue::data_replicas(r.max(c))),
                (v, _) => v,
            };
            if opt.get(dst) != v {
                opt.set(dst, v);
                changed = true;
            }
        } else if !claimed.set.has(opt.id()) || src_is_master {
            changed |= opt.copy(src, dst);
        }
    }

    changed
}

/// The inode at @iter's position, if there's one.
fn peek_inode<'k, 't>(t: &'k TransAttempt<'_, 't>, iter: &'k mut BtreeIter<'t>)
    -> Result<Option<BkeySC<'k, inode::Inodes>>, BchError>
{
    Ok(iter.peek_slot(t)?.expect("a slot always has a key").arm::<inode::Inodes>())
}

/*
 * Queue what @ancestor should take from the version at @origin_snapshot.
 *
 * Break means the whole op is moot - the source inode was unlinked - not that
 * this level had nothing to do.
 *
 * @fsck_repaired reports before writing, and says whether we did; the check
 * is then the same code as the rule.
 */
fn propagate_one(
    t:               &TransAttempt<'_, '_>,
    inum:            u64,
    origin_snapshot: u32,
    ancestor:        u32,
    fsck_repaired:   Option<&mut bool>,
) -> Result<ControlFlow<()>, BchError> {
    let mut src_iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, origin_snapshot),
                                      BtreeIterFlags::ALL_SNAPSHOTS);
    let Some(k) = peek_inode(t, &mut src_iter)? else {
        return Ok(ControlFlow::Break(()));
    };
    let src = inode::unpack(t.fs(), k);

    let mut iter = BtreeIter::new(t, Btree::inodes, spos(0, inum, ancestor),
                                  BtreeIterFlags::INTENT | BtreeIterFlags::ALL_SNAPSHOTS);
    let Some(k) = peek_inode(t, &mut iter)? else {
        return Ok(ControlFlow::Continue(()));
    };
    let mut ancestor_inode = inode::unpack(t.fs(), k);

    let claimed = claimed_off_path(t, inum, ancestor, origin_snapshot)?;
    let src_is_master = snapshot_is_master_subvol(t, origin_snapshot)?;

    if !merge_into_ancestor(&src, &mut ancestor_inode, &claimed, src_is_master) {
        return Ok(ControlFlow::Continue(()));
    }

    if let Some(repaired) = fsck_repaired {
        /*
         * Repair quietly until the compat bit says a full check has
         * run: before that the filesystem predates propagation, so
         * finding work is the upgrade, not a bug.
         */
        let mut flags = FsckFlags::CAN_FIX | FsckFlags::CAN_IGNORE;
        if !t.fs().compat(SbCompat::inode_opts_propagated) {
            flags |= FsckFlags::ERR_SILENT;
        }

        let mut buf = Printbuf::new();
        writeln!(buf, "inode options not propagated to ancestor snapshot");
        writeln!(buf, "inum {inum} set at snapshot {origin_snapshot}, ancestor {ancestor} should be:");
        ancestor_inode.to_text(&mut buf);

        if !fsck_err_flags!(t, POS_MIN, flags, inode_opts_not_propagated, "{}", buf.as_str())? {
            return Ok(ControlFlow::Continue(()));
        }

        *repaired = true;
    }

    /* in place: the normal update path would COW it down into a leaf */
    inode::write_flags(t, &mut iter, &mut ancestor_inode, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    Ok(ControlFlow::Continue(()))
}

impl crate::btree::bkey::BkeyOps for LoggedOpInodeOptPropagate {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, LoggedOpInodeOptPropagate<Unvalidated>>) {
        let op = k.v();

        write!(out, "inum={} origin={} cursor={}",
               op.inum.get(), op.origin_snapshot.get(), op.cursor_snapshot.get());
    }
}

/// A reconcile scan of @inum's data, for options it may have that its data
/// doesn't.
fn needs_scan(t: &TransAttempt<'_, '_>, inum: u64) -> Result<(), BchError> {
    t.request_scan(ReconcileScan::Inum(inum))
}

/// Climb from the op's cursor to the root, a commit per level.
pub fn resume_propagate(trans: &BtreeTrans<'_>, op_k: &mut BkeyI) -> Result<(), BchError> {
    let fs = trans.fs();
    let op = op_k.arm::<LoggedOpInodeOptPropagate>().expect("an inode_opt_propagate op");
    let inum = op.v.inum.get();
    let origin_snapshot = op.v.origin_snapshot.get();

    while let Some(ancestor) = fs.snapshots.parent(op.v.cursor_snapshot.get()) {
        /* advanced in the same commit as the work it describes */
        op.v.cursor_snapshot = ancestor.into();

        let mut done = false;
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            done = propagate_one(t, inum, origin_snapshot, ancestor, None)?.is_break();
            logged_ops::update(t, op.as_ref())
        })?;
        if done {
            break;
        }
    }

    /*
     * The "after" half of the opt change bracket, which for an inode option
     * lands here, not when setxattr returns: a scan before the ancestors
     * carry the new options would find nothing to do.
     */
    trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| needs_scan(t, inum))?;
    fs.reconcile_wakeup();
    Ok(())
}

/*
 * Goes in the caller's transaction, so the op commits with the change that
 * needs it: a crash can't leave the option set with no climb recorded.
 *
 * @op is left deleted if there's nothing above @snapshot; the caller runs
 * propagate_finish() only if it was armed.
 */
fn propagate_start(
    t:        &TransAttempt<'_, '_>,
    inum:     u64,
    snapshot: u32,
    op:       &mut BkeyI<LoggedOpInodeOptPropagate>,
) -> Result<(), BchError> {
    op.k = Bkey::new();

    if t.fs().snapshots.parent(snapshot).is_none() {
        return Ok(());
    }

    *op = BkeyI::new();
    op.v.inum            = inum.into();
    op.v.origin_snapshot = snapshot.into();
    op.v.cursor_snapshot = snapshot.into();

    logged_ops::start(t, op.as_mut())
}

/* After that transaction has committed: climb, then drop the op */
fn propagate_finish(trans: &TransGuard<'_>, op: &mut BkeyI<LoggedOpInodeOptPropagate>)
    -> Result<(), BchError>
{
    let ret = resume_propagate(trans, op.as_mut());
    logged_ops::finish(trans, op.as_ref(), ret, CommitOpts::new())
}

impl InodeOptChange {
    /// At the start of the transaction: a restart discards the logged op.
    pub fn new() -> Self {
        let mut ch = Self::default();
        ch.propagate.k = Bkey::new();
        ch
    }

    /// In the transaction, after changing @inode's options: @old is its
    /// reconcile opts from before, @snapshot the snapshot the inode is
    /// written at. If they changed, schedule the scan and start the
    /// propagate.
    pub fn record(
        &mut self,
        t:        &TransAttempt<'_, '_>,
        old:      &ExtentReconcile,
        inode:    &InodeUnpacked,
        snapshot: u32,
    ) -> Result<(), BchError> {
        let new = inode::reconcile_opts_get(t.fs(), inode);

        self.reconcile_changed = old.into_bits() != new.into_bits();
        if !self.reconcile_changed {
            return Ok(());
        }

        needs_scan(t, inode.bi_inum)?;
        /*
         * Data written before this subvolume branched off is keyed at an
         * ancestor snapshot, and takes its options from the inode version
         * there: the new options have to be pushed up to reach it.
         */
        propagate_start(t, inode.bi_inum, snapshot, &mut self.propagate)
    }

    /// After the transaction has committed: finish the propagate, if one was
    /// started, and wake reconcile, if there's a scan for it.
    pub fn finish(&mut self, trans: &TransGuard<'_>) -> Result<(), BchError> {
        let ret = if self.propagate.is::<LoggedOpInodeOptPropagate>() {
            propagate_finish(trans, &mut self.propagate)
        } else {
            Ok(())
        };

        if self.reconcile_changed {
            trans.fs().reconcile_wakeup();
        }
        ret
    }
}

/// Check that @inode's options have been pushed up to its ancestor snapshots,
/// repairing if not.
///
/// An invariant, not a one-off migration: deleting one of two disagreeing
/// branches leaves the survivor's value uncontested but never propagated, and
/// nothing re-runs the climb on snapshot deletion.
///
/// No logged op - fsck reruns from the start anyway, and a begin in its climb
/// would invalidate check_inodes()'s iterator.
pub fn check_propagated(t: &TransAttempt<'_, '_>, inode: &InodeUnpacked) -> Result<(), BchError> {
    if !inode.flag(InodeFlags::has_inode_opts) {
        return Ok(());
    }

    let mut repaired = false;
    let mut ancestor = inode.bi_snapshot;
    while let Some(a) = t.fs().snapshots.parent(ancestor) {
        ancestor = a;
        if propagate_one(t, inode.bi_inum, inode.bi_snapshot, ancestor, Some(&mut repaired))?.is_break() {
            break;
        }
    }

    /*
     * We've written keys outside the one check_inodes() handed us, at
     * snapshots it isn't iterating; commit them and restart so it resumes
     * from a consistent position.
     */
    if repaired {
        t.commit(None, CommitFlags::NO_ENOSPC)?;
        return Err(t.restart(Errcode::transaction_restart_nested));
    }

    Ok(())
}
