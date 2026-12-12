// SPDX-License-Identifier: GPL-2.0

//! Snapshot deletion.
//!
//! Snapshot trees:
//!
//! A node in a snapshot tree references keys with that snapshot ID, and all
//! keys with ancestor snapshot IDs not overwritten by a descendent snapshot.
//!
//! When a subvolume is deleted, we now have dead and redundant snapshot nodes
//! that must be cleaned up.
//!
//! - Dead:
//!
//!   A snapshot node with no children, and without a subvolume pointing to it,
//!   is unreferenced and can be deleted
//!
//! - Redundant:
//!
//!   Interior snapshot nodes (nodes with children) are only referenced by their
//!   child snapshot nodes. An interior node with only one child is redundant;
//!   we can clean it up by moving all non-overwritten keys to the child
//!   snapshot and removing it from the snapshot tree.
//!
//! Snapshot node states:
//!
//! - WILL_DELETE: this doesn't need to be a separate state bit. Indicates a
//!   leaf node that's no longer referenced by a subvolume
//!   (bch_snapshot.subvol == 0), so it's pending deletion
//!
//! - NO_KEYS: We can't remove interior nodes from the snapshot tree at
//!   runtime, because that can require changing bch_snapshot.depth on
//!   arbitrarily many children, and we can't do that atomically.
//!
//!   So instead, at runtime we'll do the heavy lifting of removing all keys
//!   that reference that snapshot ID, leave it in a half dead state, and the
//!   next time we start up we'll remove it from the snapshot tree.
//!
//!   Technically, we could, because the codepaths where this matters use the
//!   RCU-protected snapshot table - but there's a lot of work that has to be
//!   done for deleting interior snapshot nodes; parent/child pointers need to
//!   be updated, skiplists need to be adjusted, and if we get any of this
//!   wrong things can and will go horrifically wrong.
//!
//!   But if we defer it until recovery, when we're not yet running
//!   multithreaded, we can also run the check_snapshots recovery pass
//!   afterwards, for extra safety.
//!
//! - DELETED (snapshot_deletion_v2): a tombstone that keeps its pointers, so
//!   node_undelete() can splice it back in for repair. Legacy keys have state
//!   0, which matches nothing - use state_compat().
//!
//! A run:
//!
//! 1. Collect: one walk of the snapshots btree in id order, so children
//!    before parents. Dead subtrees accumulate bottom up; a redundant node's
//!    live child is the end of its collapse chain (no_keys nodes are tracked
//!    for this), so keys move in one hop. The walk commits per key, so
//!    collection must be idempotent. A live child that isn't a descendant
//!    is damaged topology: schedule check_snapshots and stop. A will_delete
//!    leaf's subvolume must be a tombstone pointing back - looked up raw, as
//!    get() reports a tombstone as ENOENT. With no backref, check_subvols
//!    must have run, as the version can't tell a legacy leaf from
//!    corruption.
//!
//! 2. Sweep: a dying node's keys move to its live child unless the child has
//!    its own key there, whiteouts included; a leaf's are deleted. Damage
//!    keys merge. v2 finds keys through the inodes btree - content at
//!    snapshot X implies an inode at X - so inodes go last, and before they
//!    do, accounting must show no content left: if it does, that's a
//!    superblock error and v1 rescans the btrees accounting names; if v1
//!    finds nothing, the count is wrong, and we refuse. Before
//!    per_dev_fragmentation_lru, accounting only counts sectors. v1 does
//!    inodes last too: fsck assumes it.
//!
//!    Updates race the sweep. Splitting a dying node's key, or an ancestor's
//!    key it hides, writes keys to the node that can land behind the cursor -
//!    but the split key stays ahead, and only the sweep removes a dying node's
//!    keys. So v2 sweeps each inum until a pass finds nothing. Still open:
//!    __rm_snapshot() of an ancestor version writes to the node with nothing
//!    left ahead.
//!
//! 3. Delete the leaves, mark the interiors no_keys.
//!
//! Refusals - check_no_data(): the sweep left something accounted to the
//! node; check_deletable(): everything else - are decided before anything is
//! committed, as nodes go one commit at a time. A refusal schedules repair
//! and isn't an error: the pass returns Ok, and deletion runs again after the
//! repair. cannot_rewind_recovery is fine: the passes were persisted.
//!
//! node_delete() doesn't touch accounting: it's derived from the keys, so
//! nonzero at that point is a bug. A leaf's subvolume stays a tombstone, its
//! ID never reused.
//!
//! node_undelete() reattaches below the nearest descendant still in the tree
//! (ids descend, so the walk terminates), taking back the parent's slot if it
//! still holds that descendant; with nothing below, it relinks to a live
//! parent. A childless root is just set live.
//!
//! no_keys nodes are deleted at mount (delete_dead_interior_snapshots()),
//! after check_snapshots, which also repairs depths if a crash interrupted
//! the depth rewrite; it can change node states, so the list is collected
//! again after it. Refusals come before that rewrite: it commits
//! children's depth and skip[] for the tree without the deleted nodes.
//! snapshots_read() schedules deletion for single-child interior nodes;
//! mark_snapshot() only does for will_delete.
//!
//! Locking: runs are serialized by run_lock. The node lists sysfs shows are
//! published under an RwSem, held for read across the btree work - so it's
//! never taken for write with btree locks held: the walk unlocks first.
//!
//! Open: if we have an unlinked inode in an internal snapshot node, and the
//! inode really has been deleted in all child snapshots, how does this get
//! cleaned up? First there is the problem of how keys that have been
//! overwritten in all child snapshots get deleted (unimplemented?), but
//! inodes may perhaps be special? Also: unlinked inode in internal snapshot
//! appears to not be getting deleted correctly if inode doesn't exist in leaf
//! snapshots. Solution: for a key in an interior snapshot node that needs
//! work to be done that requires it to be mutated, iterate over all
//! descendent leaf nodes and copy that key to snapshot leaf nodes, where we
//! can mutate it.

use core::cmp::Reverse;
use core::fmt;
use core::num::Wrapping;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::data_structures::sort::insertion_sort;
use crate::alloc::capacity::DiskReservation;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, spos, AnyValTyped, BkeySC, POS_MAX, POS_MIN};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt, TransBkey,
    UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::util::errno::Errno;
use crate::data_structures::eytzinger::Eytzinger1;
use crate::errcode::{BchError, Errcode, Found};
use crate::format::{BkeyType, Bpos, Btree, Btrees, MetadataVersion};
use crate::fs::Fs;
use crate::init::damage;
use crate::init::error::{fsck_err_report, id};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::bcachefs_ioctl::ProgressUnit;
use crate::init::progress::ProgressIndicator;
use crate::locking::{Locked, RwSem};
use crate::os::kernel::random_u64_below;
use crate::snapshots::check_snapshots;
use crate::snapshots::format::{Snapshot, SnapshotState, SnapshotTree, Subvolume, SubvolumeState};
use crate::snapshots::snapshot::{self, add_nodup, edit_node, edit_node_opt, get_node};
use crate::util::{alloc::Vec, log::LogMsg, Printbuf};
use crate::{fs_inconsistent, fsck_err, message, new_lock, prt, trans_inconsistent};
use pin_init::{pin_data, pin_init, PinInit};

crate::module_param! {
    pub(crate) static snapshot_delete_bail_before_inodes: bool = false;
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    perm = 0o644, desc = "Cancel snapshot deletion before the inode keys are deleted";
}

#[derive(Clone, Copy, Default)]
struct DyingNode {
    id:         u32,
    live_child: u32,
}

impl fmt::Display for DyingNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}->{}", self.id, self.live_child)
    }
}

fn live_child_of(l: &[DyingNode], id: u32) -> Option<u32> {
    l.iter().find(|i| i.id == id).map(|i| i.live_child)
}

#[derive(Default)]
struct DeleteNodes {
    deleting_from_trees: Vec<u32>,
    delete_leaves:       Vec<u32>,
    delete_interior:     Vec<DyingNode>,
}

#[pin_data]
pub struct SnapshotDelete {
    #[pin]
    nodes:    Locked<RwSem, Option<DeleteNodes>>,
    version:  AtomicU32,
    progress: ProgressIndicator,
}

impl SnapshotDelete {
    pub(crate) fn init() -> impl PinInit<Self> {
        pin_init!(Self {
            nodes    <- new_lock!(None),
            version:  AtomicU32::new(0),
            progress: ::pin_init::Zeroable::zeroed(),
        })
    }

    fn start_sweep(&self, fs: &Fs, msg: &'static core::ffi::CStr, btrees: Btrees, version: u32) {
        self.progress.init_mask(fs, msg, btrees, Btrees::empty());
        self.progress.set_silent();
        self.version.store(version, Ordering::Relaxed);
    }
}

struct Run<'r> {
    nodes:   &'r DeleteNodes,
    no_keys: &'r [DyingNode],
    dying:   &'r [DyingNode],
}

fn list_to_text<T: fmt::Display>(out: &mut Printbuf, name: &str, l: &[T], limit: usize) {
    let _ = write!(out, "{name}");
    for i in l.iter().take(limit) {
        let _ = write!(out, " {i}");
    }
    if l.len() > limit {
        let _ = write!(out, " (many)");
    }
    let _ = writeln!(out);
}

#[cold]
fn nodes_to_text(out: &mut Printbuf, nodes: Option<&DeleteNodes>, full: bool) {
    let limit = if full { usize::MAX } else { 10 };
    let empty = DeleteNodes::default();
    let d = nodes.unwrap_or(&empty);

    list_to_text(out, "deleting from trees", &d.deleting_from_trees, limit);
    list_to_text(out, "deleting leaves",     &d.delete_leaves,       limit);
    list_to_text(out, "interior",            &d.delete_interior,     limit);
}

impl Fs {
    #[cold]
    pub fn snapshot_delete_status_to_text(&self, out: &mut Printbuf) {
        let d = &self.snapshots.delete;

        let nodes = d.nodes.read();
        let Some(nodes) = nodes.as_ref() else {
            let _ = write!(out, "(not running)");
            return;
        };

        let _ = writeln!(out, "Snapshot deletion v{}", d.version.load(Ordering::Relaxed));
        prt!(out, "Progress: {}\n", d.progress);
        nodes_to_text(out, Some(nodes), false);
    }
}

fn raw_state(v: &Snapshot) -> SnapshotState {
    SnapshotState(v.state().get())
}

fn only_child(v: &Snapshot) -> Option<u32> {
    match v.children() {
        [c, 0] | [0, c] if c != 0 => Some(c),
        _                         => None,
    }
}

pub fn node_set_will_delete(t: &TransAttempt<'_>, id: u32) -> Result<(), BchError> {
    edit_node(t, id, |s| {
        if raw_state(s.v()) != SnapshotState::live {
            return Ok(());
        }

        s.v_mut().set_state(SnapshotState::will_delete);
        Ok(())
    })
}

fn schedule_content_passes(fs: &Fs, msg: &mut Printbuf, btrees: Btrees) -> Result<(), BchError> {
    let mut ret = Ok(());

    for (btree, pass) in [(Btree::extents, RecoveryPass::check_extents),
                          (Btree::inodes,  RecoveryPass::check_inodes),
                          (Btree::dirents, RecoveryPass::check_dirents),
                          (Btree::xattrs,  RecoveryPass::check_xattrs)] {
        if btrees.has(btree) {
            let r = passes::run_explicit(fs, msg, pass, RunRecoveryPassFlags::empty());
            if r.is_err() {
                ret = r;
            }
        }
    }
    ret
}

fn ok_if_cannot_rewind(ret: Result<(), BchError>) -> Result<(), BchError> {
    match ret {
        Err(e) if e.matches(Errcode::cannot_rewind_recovery) => Ok(()),
        r => r,
    }
}

fn check_no_data(t: &TransAttempt<'_>, id: u32, op: &str, run: Option<&Run<'_>>)
    -> Result<(), BchError>
{
    let fs = t.fs();

    let acct = fs.snapshots.accounting(id);
    if acct.is_empty() {
        return Ok(());
    }

    let s = get_node(t, id)?;

    let live_child = run.and_then(|r| live_child_of(&r.nodes.delete_interior, id)
                                      .or_else(|| live_child_of(r.no_keys, id)));

    let shape = if s.v().children()[0] == 0 {
        "leaf"
    } else if live_child.is_some() {
        "redundant interior"
    } else {
        "interior"
    };

    let mut msg = Printbuf::new();
    let _ = writeln!(msg, "{op} snapshot node {id} ({shape}) still has {} keys / {} sectors accounted to it - refusing, to prevent data loss; scheduling repair:{acct}",
                     acct.keys(), acct.sectors());
    prt!(&mut msg, "  {}\n", (&s).to_text(fs));

    let mut ret = passes::run_explicit(fs, &mut msg, RecoveryPass::check_allocations,
                                       RunRecoveryPassFlags::empty());

    let r = schedule_content_passes(fs, &mut msg, acct.btrees());
    if r.is_err() {
        ret = r;
    }

    fsck_err_report(fs, id::snapshot_deleted_but_has_data, &msg);

    ok_if_cannot_rewind(ret)?;
    fs.throw(Errcode::EINVAL_snapshot_delete_with_data)
}

struct RunSummary<'a> {
    fs:    &'a Fs,
    nodes: &'a DeleteNodes,
}

impl fmt::Display for RunSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self.nodes;
        let ids = d.delete_leaves.iter().copied().chain(d.delete_interior.iter().map(|i| i.id));
        let (keys, sectors) = ids.map(|id| self.fs.snapshots.accounting(id))
            .fold((Wrapping(0), Wrapping(0)), |(k, s), a| (k + a.keys(), s + a.sectors()));

        write!(f, "deleting {} leaf and {} interior snapshot nodes: {keys} keys, {sectors} sectors",
               d.delete_leaves.len(), d.delete_interior.len())
    }
}

fn note_leftover_content(fs: &Fs, id: u32, msg: &mut Printbuf, bad_btrees: &mut Btrees) {
    let acct = fs.snapshots.accounting(id);

    let btrees = acct.btrees() - Btree::inodes;
    if btrees.is_empty() {
        return;
    }

    if bad_btrees.is_empty() {
        let _ = write!(msg, "content still accounted to dying snapshots - refusing to \
                             delete their inode keys, which is how the deletion scan finds \
                             these keys at all:");
    }

    *bad_btrees |= btrees;
    let _ = write!(msg, "\n  snapshot {id}:{acct}");
}

fn leftover_content_btrees(fs: &Fs, nodes: &DeleteNodes, msg: &mut Printbuf) -> Btrees {
    let mut bad_btrees = Btrees::empty();

    for &i in nodes.delete_leaves.iter() {
        note_leftover_content(fs, i, msg, &mut bad_btrees);
    }
    for i in nodes.delete_interior.iter() {
        note_leftover_content(fs, i.id, msg, &mut bad_btrees);
    }
    bad_btrees
}

fn node_set_no_keys(t: &TransAttempt<'_>, id: u32, run: &Run<'_>) -> Result<(), BchError> {
    check_no_data(t, id, "set_no_keys", Some(run))?;

    edit_node(t, id, |s| Ok(s.v_mut().set_state(SnapshotState::no_keys)))
}

fn check_deletable(t: &TransAttempt<'_>, id: u32, delete_interior: bool, run: Option<&Run<'_>>)
    -> Result<(), BchError>
{
    let fs = t.fs();

    check_no_data(t, id, if delete_interior { "interior delete" } else { "leaf delete" }, run)?;

    let s = get_node(t, id)?;
    let v = s.v();

    if raw_state(v) == SnapshotState::deleted {
        trans_inconsistent!(t, "deleting snapshot node {id}: already in state deleted");
        return fs.throw(Errcode::EINVAL_snapshot_delete_already_deleted);
    }

    if v.children()[1] != 0 {
        return fs.throw(Errcode::EINVAL_snapshot_delete_has_two_children);
    }

    if v.subvol() != 0 {
        let subvol: Subvolume = t.bkey_get_val(Btree::subvolumes, pos(0, v.subvol() as u64),
                                               BtreeIterFlags::CACHED)?;

        if v.children()[0] != 0 ||
           (subvol.state().get() != SubvolumeState::deleted.0 &&
            fs.version_upgrade_complete() >=
            MetadataVersion::per_dev_fragmentation_lru) {
            let mut msg = fs.log().msg();
            let _ = writeln!(msg, "deleting node with bad subvolume pointer:");
            prt!(&mut msg, "{}", (&s).to_text(fs));
            return fs.throw(Errcode::EINVAL_snapshot_delete_bad_subvol);
        }
    }

    if v.children()[0] != 0 && !delete_interior {
        return fs.throw(Errcode::EINVAL_snapshot_delete_interior_at_runtime);
    }

    Ok(())
}

#[cold]
fn log_refusal_tree(trans: &TransGuard<'_>, ret: &Result<(), BchError>, id: u32, run: Option<&Run<'_>>) {
    let fs = trans.fs();
    let Err(e) = ret else { return };

    let mut msg = if *e == Errcode::EINVAL_snapshot_delete_has_two_children.into() {
        let mut msg = fs.log().msg();
        let _ = writeln!(msg, "deleting node with two children:");
        msg
    } else if *e == Errcode::EINVAL_snapshot_delete_interior_at_runtime.into() {
        let mut msg = fs.log().msg();
        let _ = writeln!(msg, "deleting interior node {id} with child {} at runtime:",
                         fs.snapshots.first_child(id));
        msg
    } else {
        return;
    };

    let _ = snapshot::tree_keys_to_text(&mut msg, trans, id);
    nodes_to_text(&mut msg, run.map(|r| r.nodes), true);
}

fn node_delete(t: &TransAttempt<'_>, id: u32) -> Result<(), BchError> {
    let fs = t.fs();

    let s = get_node(t, id)?;

    let parent_id = s.v().parent();
    let child_id  = s.v().children()[0];

    if parent_id != 0 {
        edit_node(t, parent_id, |parent| {
            let Some(i) = parent.v().children().iter().position(|&c| c == id) else {
                fs_inconsistent!(fs, "snapshot {parent_id} missing child pointer to {id}");
                return fs.throw(Errcode::ENOENT_snapshot);
            };

            parent.v_mut().children[i] = child_id.into();
            parent.v_mut().normalize_children();
            Ok(())
        })?;
    }

    if child_id != 0 {
        edit_node(t, child_id, |child| Ok(child.v_mut().parent = parent_id.into()))?;
    }

    if parent_id == 0 {
        let tree = pos(0, s.v().tree() as u64);
        if child_id != 0 {
            t.bkey_get_mut::<SnapshotTree, _>(Btree::snapshot_trees, tree, BtreeIterFlags::empty(),
                                              UpdateTriggerFlags::empty(),
                                              |s_t| Ok(s_t.v_mut().root_snapshot = child_id.into()))?;
        } else {
            t.bkey_get_val::<SnapshotTree>(Btree::snapshot_trees, tree, BtreeIterFlags::empty())?;
            t.delete(Btree::snapshot_trees, tree, UpdateTriggerFlags::empty())?;
        }
    }

    if fs.request_incompat_feature(
            MetadataVersion::snapshot_deletion_v2).is_ok() {
        edit_node(t, id, |s| {
            let v = s.v_mut();
            v.subvol = 0u32.into();
            v.depth  = 0u32.into();
            v.skip   = [0u32.into(); 3];
            v.set_state(SnapshotState::deleted);
            Ok(())
        })?;
    } else {
        t.delete(Btree::snapshots, pos(0, id as u64), UpdateTriggerFlags::empty())?;
    }

    Ok(())
}

fn in_tree(v: &Snapshot) -> bool {
    v.state_compat() != SnapshotState::deleted
}

fn relink_target(t: &TransAttempt<'_>, mut child_id: u32) -> Result<u32, BchError> {
    while child_id != 0 {
        let Some(child) = snapshot::lookup_key(t, child_id).found()? else { break };

        if in_tree(child.v()) {
            return Ok(child_id);
        }

        let next = child.v().children()[0];
        if next >= child_id {
            break;
        }
        child_id = next;
    }
    Ok(0)
}

fn cannot_undelete<T>(fs: &Fs, msg: &mut LogMsg<'_>, why: &str) -> Result<T, BchError> {
    let _ = write!(msg, "cannot undelete: {why}");
    fs.throw(Errcode::fsck_repair_unimplemented)
}

pub fn node_undelete<'t>(t: &TransAttempt<'t>, u: &mut TransBkey<'_, 't, Snapshot, impl KeyCursor>)
    -> Result<(), BchError>
{
    let fs = t.fs();
    let id = u.k().p.offset as u32;

    let mut msg = fs.log().msg();
    prt!(&mut msg, "{}\n", u.to_text(fs));

    if u.v().children()[1] != 0 {
        fs.log().err(message!("cannot undelete a node with two children"));
        return fs.throw(Errcode::fsck_repair_unimplemented);
    }

    let child_id = relink_target(t, u.v().children()[0])?;

    if child_id == 0 {
        let parent_id = u.v().parent();
        if parent_id != 0 {
            let relinked = edit_node_opt(t, parent_id, |parent| {
                if !in_tree(parent.v()) {
                    return cannot_undelete(fs, &mut msg, "parent is itself deleted");
                }

                let pc = parent.v().children();
                if !pc.contains(&id) {
                    let Some(i) = pc.iter().position(|&c| c == 0) else {
                        return cannot_undelete(fs, &mut msg, "parent's child slots are full");
                    };

                    parent.v_mut().children[i] = id.into();
                    parent.v_mut().normalize_children();
                }
                Ok(())
            })?;
            if relinked.is_none() {
                return cannot_undelete(fs, &mut msg, "parent no longer exists");
            }
        }

        u.v_mut().set_state(SnapshotState::live);
        return Ok(());
    }

    let child = edit_node_opt(t, child_id, |child| {
        prt!(&mut msg, "attaching to child  {}\n", child.to_text(fs));

        let parent_id = child.v().parent();
        if parent_id != 0 && parent_id <= id {
            return cannot_undelete(fs, &mut msg, "parent of child < node to undelete");
        }

        child.v_mut().parent = id.into();
        Ok((parent_id, child.v().tree))
    })?;
    let Some((parent_id, tree)) = child else {
        fs.log().err(message!("cannot undelete: child no longer exists"));
        return fs.throw(Errcode::fsck_repair_unimplemented);
    };

    if parent_id != 0 {
        let relinked = edit_node_opt(t, parent_id, |parent| {
            prt!(&mut msg, "attaching to parent {}\n", parent.to_text(fs));

            if !in_tree(parent.v()) {
                return cannot_undelete(fs, &mut msg, "parent is itself deleted");
            }

            if let Some(i) = parent.v().children().iter().position(|&c| c == child_id) {
                parent.v_mut().children[i] = id.into();
                parent.v_mut().normalize_children();
            }
            Ok(())
        })?;
        if relinked.is_none() {
            return cannot_undelete(fs, &mut msg, "parent no longer exists");
        }
    } else if tree.get() != 0 {
        let r = t.bkey_get_mut::<SnapshotTree, _>(
                Btree::snapshot_trees, pos(0, tree.get() as u64),
                BtreeIterFlags::empty(), UpdateTriggerFlags::empty(), |s_t| {
            if s_t.v().root_snapshot.get() == child_id {
                s_t.v_mut().root_snapshot = id.into();
                prt!(&mut msg, "updated tree {}\n", s_t.to_text(fs));
            }
            Ok(())
        });
        r.found()?;
    }

    let v = u.v_mut();
    v.parent = parent_id.into();
    v.tree   = tree;
    v.set_state(SnapshotState::live);

    v.depth = fs.snapshots.child_depth(parent_id).into();
    let mut skip: [u32; 3] = core::array::from_fn(|_| fs.snapshots.skiplist_get(parent_id));
    insertion_sort(&mut skip);
    v.skip = skip.map(Into::into);

    Ok(())
}

fn dying_node<'r>(run: &Run<'r>, id: u32) -> Option<&'r DyingNode> {
    let ret = Eytzinger1::find_by(run.dying, |d| d.id.cmp(&id)).map(|i| &run.dying[i]);

    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    match ret {
        None => {
            assert!(!run.nodes.delete_leaves.contains(&id));
            assert!(live_child_of(&run.nodes.delete_interior, id).is_none());
        }
        Some(d) if d.live_child == 0 => assert!(run.nodes.delete_leaves.contains(&id)),
        Some(d) => assert!(live_child_of(&run.nodes.delete_interior, id) == Some(d.live_child)),
    }

    ret
}

pub fn delete_dead_key<'a, 't>(
    t:          &'a TransAttempt<'t>,
    iter:       &BtreeIter<'a>,
    k:          BkeySC<'_>,
    live_child: u32,
) -> Result<(), BchError> {
    let fs = t.fs();
    let btree = iter.btree();

    if live_child != 0 &&
       (btree != Btree::damage || damage::inode_after_collapse(t, k.k.p.offset, k.k.p.snapshot, live_child)?) {
        assert!(fs.snapshots.exists(live_child), "migrating to missing snapshot {live_child}");

        let dst = Bpos::from(k.k.p).with_snapshot(live_child);

        let mut dst_iter = BtreeIter::new(t, btree, dst,
                                          BtreeIterFlags::ALL_SNAPSHOTS | BtreeIterFlags::INTENT);
        let damage = BkeyType::damage;

        match dst_iter.peek_slot(t)? {
            Some(dst_k) if btree == Btree::damage &&
                           k.k.key_type() == damage && dst_k.k.key_type() == damage => {
                let new = damage::keys_merge(t, dst, dst_k, k)?;
                t.update(&dst_iter, new, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
            }
            Some(dst_k) if !dst_k.k.key_type().is_deleted() => {}
            _ => {
                let mut new = t.bkey_make_mut_noupdate(k)?;
                new.k_mut().p = dst.into();
                t.update(&dst_iter, new, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
            }
        }
    }

    t.delete_at(iter, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)
}

fn sweep_key<'a>(t: &'a TransAttempt<'_>, iter: &BtreeIter<'a>, k: BkeySC<'_>, run: &Run<'_>)
    -> Result<bool, BchError>
{
    let fs = t.fs();

    if !fs.snapshots.exists(k.k.p.snapshot) &&
       check_snapshots::check_key_has_snapshot(t, Some(iter), k)? {
        t.commit_lazy(None, CommitFlags::NO_ENOSPC)?;
        return Ok(false);
    }

    let Some(dying) = dying_node(run, k.k.p.snapshot) else {
        return Ok(false);
    };

    delete_dead_key(t, iter, k, dying.live_child)?;
    Ok(true)
}

fn delete_dead_snapshot_keys_v1_btree(trans: &TransGuard<'_>, btree: Btree, run: &Run<'_>)
    -> Result<(), BchError>
{
    let fs = trans.fs();
    let d = &fs.snapshots.delete;
    let res = DiskReservation::new(fs);

    let mut iter = BtreeIter::new(trans, btree, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_commit(trans, Some(&res), CommitFlags::NO_ENOSPC, |t, iter, k| {
        let _ = d.progress.update(t, iter);

        res.put();
        sweep_key(t, iter, k, run).map(drop)
    })
}

fn delete_dead_snapshot_keys_v1(trans: &TransGuard<'_>, run: &Run<'_>) -> Result<(), BchError> {
    let fs = trans.fs();

    fs.snapshots.delete.start_sweep(fs, c"sweeping dead keys, full scan",
                                    crate::BTREE_HAS_SNAPSHOTS_MASK, 1);

    let inodes = Btree::inodes;
    for btree in crate::BTREE_HAS_SNAPSHOTS_MASK - inodes {
        delete_dead_snapshot_keys_v1_btree(trans, btree, run)?;
    }

    delete_dead_snapshot_keys_v1_btree(trans, inodes, run)
}

fn delete_dead_snapshot_keys_range(
    trans: &TransGuard<'_>,
    res:   &DiskReservation<&Fs>,
    btree: Btree,
    start: Bpos,
    end:   Bpos,
    run:   &Run<'_>,
) -> Result<bool, BchError> {
    let flags = BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS;
    let mut iter = BtreeIter::new(trans, btree, start, flags);
    let mut swept = false;
    iter.for_each_max_commit(trans, end, flags, Some(res), CommitFlags::NO_ENOSPC, |t, iter, k| {
        res.put();
        swept |= sweep_key(t, iter, k, run)?;
        Ok(())
    })?;
    Ok(swept)
}

fn delete_dead_snapshot_keys_inum(trans: &TransGuard<'_>, res: &DiskReservation<&Fs>, inum: u64, run: &Run<'_>)
    -> Result<bool, BchError>
{
    let (start, end) = (pos(inum, 0), pos(inum, u64::MAX));
    let mut swept = false;

    for btree in [Btree::extents, Btree::dirents, Btree::xattrs] {
        swept |= delete_dead_snapshot_keys_range(trans, res, btree, start, end, run)?;
    }
    swept |= delete_dead_snapshot_keys_range(trans, res, Btree::damage,
                                             pos(0, inum), spos(0, inum, u32::MAX), run)?;
    Ok(swept)
}

fn delete_dead_snapshot_keys_v2(trans: &TransGuard<'_>, run: &Run<'_>) -> Result<(), BchError> {
    let fs = trans.fs();
    let d = &fs.snapshots.delete;
    let res = DiskReservation::new(fs);

    d.start_sweep(fs, c"sweeping dead keys", Btrees::inodes, 2);

    let mut iter = BtreeIter::new(trans, Btree::inodes, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);

    loop {
        let p = trans.lockrestart_do(|t| {
            let p = iter.peek(t)?.map(|k| k.k.p);
            if p.is_some() {
                let _ = d.progress.update(t, &iter);
            }
            Ok(p)
        })?;
        let Some(p) = p else { break };

        if dying_node(run, p.snapshot).is_some() {
            while delete_dead_snapshot_keys_inum(trans, &res, p.offset, run)? {}

            iter.set_pos(pos(0, p.offset + 1));
        } else {
            iter.advance();
        }
    }

    let mut msg = Printbuf::new();
    let mut bad_btrees = leftover_content_btrees(fs, run.nodes, &mut msg);

    if !bad_btrees.is_empty() {
        let _ = write!(msg, "\nfalling back to the v1 scan");
        fsck_err_report(fs, id::snapshot_deleted_but_has_data, &msg);

        d.start_sweep(fs, c"sweeping dead keys, full scan", bad_btrees, 1);

        for btree in bad_btrees {
            delete_dead_snapshot_keys_v1_btree(trans, btree, run)?;
        }

        msg = Printbuf::new();
        bad_btrees = leftover_content_btrees(fs, run.nodes, &mut msg);
    }

    if !bad_btrees.is_empty() {
        let ret = passes::run_explicit(fs, &mut msg, RecoveryPass::check_allocations,
                                       RunRecoveryPassFlags::empty());

        fs.log().err(message!("{}", msg.as_str()));

        ok_if_cannot_rewind(ret)?;
        return fs.throw(Errcode::EINVAL_snapshot_delete_with_data);
    }

    if snapshot_delete_bail_before_inodes.get() {
        fs.log().notice(message!(
            "delete_dead_snapshot_keys_v2: cancelling before inode deletion (module param)"));
        return fs.throw(Errcode::snapshot_delete_cancelled);
    }

    d.start_sweep(fs, c"deleting dead inodes", Btrees::inodes, 2);

    let mut iter = BtreeIter::new(trans, Btree::inodes, POS_MIN,
                                  BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
    iter.for_each_commit(trans, Some(&res), CommitFlags::NO_ENOSPC, |t, iter, k| {
        let _ = d.progress.update(t, iter);

        res.put();
        sweep_key(t, iter, k, run).map(drop)
    })
}

#[derive(Default)]
struct Collection {
    nodes:   DeleteNodes,
    no_keys: Vec<DyingNode>,
}

fn should_delete_leaf(t: &TransAttempt<'_>, k: BkeySC<'_>, v: &Snapshot)
    -> Result<bool, BchError>
{
    let fs = t.fs();

    let mut buf = Printbuf::new();
    prt!(&mut buf, "{}", k.to_text(fs));

    match raw_state(v) {
        SnapshotState::live => Ok(false),
        SnapshotState::will_delete if v.subvol() == 0 => {
            passes::require(fs, &mut buf, RecoveryPass::check_subvols)?;
            Ok(true)
        }
        SnapshotState::will_delete => {
            let subvol: Subvolume = t.bkey_get_val(Btree::subvolumes,
                                                   pos(0, v.subvol() as u64),
                                                   BtreeIterFlags::CACHED)?;

            if subvol.state().get() != SubvolumeState::deleted.0 {
                fs_inconsistent!(fs, "snapshot marked for deletion but subvolume not marked for deletion\n{}",
                                 buf.as_str());
                return Ok(false);
            }

            if subvol.snapshot() as u64 != k.k.p.offset {
                fs_inconsistent!(fs, "snapshot marked for deletion but subvolume does not point back\n{}",
                                 buf.as_str());
                return Ok(false);
            }
            Ok(true)
        }
        SnapshotState::no_keys => {
            fsck_err!(t, snapshot_no_keys_childless,
                      "childless no_keys snapshot node, deleting:\n{}", buf.as_str())
        }
        _ => {
            fs_inconsistent!(fs, "snapshot leaf in invalid state\n{}", buf.as_str());
            Ok(false)
        }
    }
}

fn collect_node(t: &TransAttempt<'_>, k: BkeySC<'_>, coll: &mut Collection)
    -> Result<(), BchError>
{
    let Some(v) = snapshot::val(k) else { return Ok(()) };
    let fs = t.fs();
    let id = k.k.p.offset as u32;

    if raw_state(&v) == SnapshotState::deleted {
        return Ok(());
    }

    if v.children()[0] == 0 && !should_delete_leaf(t, k, &v)? {
        return Ok(());
    }

    let (mut live_child, mut nr_live_children) = (0, 0);

    for child in v.children() {
        if child != 0 && !coll.nodes.delete_leaves.contains(&child) {
            nr_live_children += 1;

            live_child = live_child_of(&coll.nodes.delete_interior, child)
                .or_else(|| live_child_of(&coll.no_keys, child))
                .unwrap_or(child);
        }
    }

    if nr_live_children == 2 {
        return Ok(());
    }

    if live_child != 0 &&
       (live_child == id ||
        !fs.snapshots.exists(live_child) ||
        !snapshot::is_ancestor(t, live_child, id)) {
        let mut msg = fs.log().msg();

        let _ = writeln!(msg, "snapshot deletion found damaged topology (resolved live child {live_child}):");
        prt!(&mut msg, "{}", k.to_text(fs));

        passes::run_explicit(fs, &mut msg, RecoveryPass::check_snapshots,
                             RunRecoveryPassFlags::empty())?;
        return fs.throw(Errcode::EINVAL_snapshot_delete_bad_topology);
    }

    let no_keys = raw_state(&v) == SnapshotState::no_keys;

    if !no_keys {
        add_nodup(&mut coll.nodes.deleting_from_trees, fs.snapshots.tree(id))?;
    }

    if nr_live_children == 0 {
        add_nodup(&mut coll.nodes.delete_leaves, id)?;
    } else {
        let n = DyingNode { id, live_child };

        let list = if !no_keys { &mut coll.nodes.delete_interior } else { &mut coll.no_keys };
        if live_child_of(list, n.id).is_none() {
            list.push(n)?;
        }
    }

    Ok(())
}

struct SplicedNode {
    id:            u32,
    deleted:       bool,
    new_parent:    u32,
    deleted_above: u32,
}

fn find_spliced(nodes: &[SplicedNode], id: u32) -> Option<&SplicedNode> {
    nodes.binary_search_by_key(&Reverse(id), |n| Reverse(n.id)).ok().map(|i| &nodes[i])
}

fn spliced_tree(trans: &TransGuard<'_>, delete: &[DyingNode]) -> Result<Vec<SplicedNode>, BchError> {
    let mut nodes = Vec::new();
    let mut iter = BtreeIter::new(trans, Btree::snapshots, POS_MAX, BtreeIterFlags::empty());
    iter.for_each_reverse(trans, POS_MIN, |_, _, k| {
        let Some(v) = snapshot::val(k).filter(in_tree) else { return Ok(()) };
        let id = k.k.p.offset as u32;

        let (new_parent, deleted_above) = match find_spliced(&nodes, v.parent()) {
            Some(p) if p.deleted => (p.new_parent, p.deleted_above + 1),
            Some(p)              => (p.id, p.deleted_above),
            None                 => (0, 0),
        };
        nodes.push(SplicedNode {
            id,
            deleted: delete.binary_search_by_key(&id, |n| n.id).is_ok(),
            new_parent,
            deleted_above,
        })?;
        Ok(())
    })?;
    Ok(nodes)
}

fn nth_surviving_ancestor(nodes: &[SplicedNode], n: &SplicedNode, hops: u32) -> u32 {
    let mut a = n.new_parent;
    for _ in 0..hops {
        a = find_spliced(nodes, a).map_or(0, |a| a.new_parent);
    }
    a
}

fn fix_child_of_deleted_snapshot(
    t:       &TransAttempt<'_>,
    iter:    &BtreeIter<'_>,
    k:       BkeySC<'_>,
    spliced: &[SplicedNode],
) -> Result<(), BchError> {
    let id = k.k.p.offset as u32;

    let AnyValTyped::snapshot(k) = k.typed() else { return Ok(()) };

    let Some(n) = find_spliced(spliced, id) else { return Ok(()) };
    if n.deleted || n.deleted_above == 0 {
        return Ok(());
    }

    let mut s = t.bkey_make_mut_noupdate(k)?;

    let v = s.v_mut();
    let depth = v.depth.get().wrapping_sub(n.deleted_above);
    v.depth = depth.into();

    if depth == 0 {
        v.skip = [0u32.into(); 3];
    } else {
        let mut skip = v.skip.map(|s| s.get());
        for s in &mut skip {
            if find_spliced(spliced, *s).is_some_and(|target| target.deleted) {
                let hops = if depth > 1 {
                    random_u64_below((depth - 1) as u64) as u32
                } else {
                    0
                };
                *s = nth_surviving_ancestor(spliced, n, hops);
            }
        }
        insertion_sort(&mut skip);
        v.skip = skip.map(Into::into);
    }

    t.update(iter, s, UpdateTriggerFlags::empty())
}

fn delete_dead_snapshots_locked(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);
    let d = &fs.snapshots.delete;

    let mut coll = Collection::default();
    let mut iter = BtreeIter::new(&trans, Btree::snapshots, POS_MIN, BtreeIterFlags::empty());
    iter.for_each_commit(&trans, None, CommitFlags::empty(), |t, _, k| {
        collect_node(t, k, &mut coll)
    })?;

    if coll.nodes.delete_leaves.is_empty() && coll.nodes.delete_interior.is_empty() {
        return Ok(());
    }

    let mut dying = Vec::new();
    dying.push(DyingNode::default())?;
    dying.extend_from_slice(&coll.nodes.delete_interior)?;
    dying.extend(coll.nodes.delete_leaves.iter().map(|&id| DyingNode { id, live_child: 0 }))?;
    Eytzinger1::sort_by(&mut dying, |l, r| l.id.cmp(&r.id));

    trans.unlock();
    *d.nodes.write() = Some(coll.nodes);
    let nodes = d.nodes.read();
    let run = Run {
        nodes:   nodes.as_ref().expect("just published"),
        no_keys: &coll.no_keys,
        dying:   &dying,
    };

    let data = RunSummary { fs, nodes: run.nodes };

    let mut buf = Printbuf::new();
    nodes_to_text(&mut buf, Some(run.nodes), false);
    prt!(&mut buf, "{data}");
    trans.commit_do(None, CommitFlags::empty(), |t| t.log_msg(&mut buf))?;

    fs.log().verbose(message!("{data}"));

    if fs.request_incompat_feature(
            MetadataVersion::snapshot_deletion_v2).is_ok() {
        delete_dead_snapshot_keys_v2(&trans, &run)?;
    } else {
        delete_dead_snapshot_keys_v1(&trans, &run)?;
    }

    for &i in run.nodes.delete_leaves.iter() {
        trans.lockrestart_do(|t| check_no_data(t, i, "leaf delete", Some(&run)))?;
    }

    for i in run.nodes.delete_interior.iter() {
        trans.lockrestart_do(|t| check_no_data(t, i.id, "set_no_keys", Some(&run)))?;
    }

    let nr = run.nodes.delete_leaves.len() + run.nodes.delete_interior.len();
    d.progress.init_count(Some(c"deleting snapshot nodes"), ProgressUnit::keys, nr as u64);
    d.progress.set_silent();

    for &i in run.nodes.delete_leaves.iter() {
        let ret = trans.commit_do(None, CommitFlags::empty(), |t| {
            check_deletable(t, i, false, Some(&run))?;
            node_delete(t, i)
        });
        log_refusal_tree(&trans, &ret, i, Some(&run));
        ret?;
        d.progress.update_count(fs);
    }

    for i in run.nodes.delete_interior.iter() {
        trans.commit_do(None, CommitFlags::empty(), |t| node_set_no_keys(t, i.id, &run))?;
        d.progress.update_count(fs);
    }

    Ok(())
}

fn ok_if_refused(ret: Result<(), BchError>) -> Result<(), BchError> {
    match ret {
        Err(e) if e == Errcode::EINVAL_snapshot_delete_with_data.into() ||
                  e == Errcode::EINVAL_snapshot_delete_bad_topology.into() => Ok(()),
        r => r,
    }
}

pub fn delete_dead_snapshots_forced(fs: &Fs) -> Result<(), BchError> {
    let d = &fs.snapshots.delete;

    passes::assert_run_lock_held(fs);

    d.progress.reset();

    let ret = ok_if_refused(delete_dead_snapshots_locked(fs));

    *d.nodes.write() = None;

    passes::set_no_ratelimit(fs, RecoveryPass::check_snapshots);

    ret
}

fn delete_dead_snapshots(fs: &Fs) -> Result<(), BchError> {
    if !fs.opts().auto_snapshot_deletion.get() {
        return Ok(());
    }

    delete_dead_snapshots_forced(fs)
}

crate::recovery_pass!(delete_dead_snapshots => delete_dead_snapshots);

fn push_if_dead_interior(k: BkeySC<'_>, delete: &mut Vec<DyingNode>) -> Result<(), BchError> {
    let Some(v) = snapshot::val(k) else { return Ok(()) };

    if raw_state(&v) != SnapshotState::no_keys {
        return Ok(());
    }
    let Some(child) = only_child(&v) else { return Ok(()) };

    let live_child = live_child_of(delete, child).unwrap_or(child);
    delete.push(DyingNode { id: k.k.p.offset as u32, live_child })?;
    Ok(())
}

fn collect_dead_interior_snapshots(trans: &TransGuard<'_>) -> Result<Vec<DyingNode>, BchError> {
    let mut delete = Vec::new();
    let mut iter = BtreeIter::new(trans, Btree::snapshots, POS_MIN, BtreeIterFlags::empty());
    iter.for_each(trans, |_, _, k| push_if_dead_interior(k, &mut delete))?;
    Ok(delete)
}

fn delete_dead_interior_snapshots(fs: &Fs) -> Result<(), BchError> {
    let trans = crate::btree_trans!(fs);

    let mut delete = collect_dead_interior_snapshots(&trans)?;

    if !delete.is_empty() {
        {
            let mut msg = fs.log().msg().notice();

            let _ = writeln!(msg, "Deleting interior snapshot nodes forces check_snapshots:");
            passes::run_explicit(fs, &mut msg, RecoveryPass::check_snapshots,
                                 RunRecoveryPassFlags::empty())?;
        }

        check_snapshots::check_snapshots_trans(&trans)?;

        delete = collect_dead_interior_snapshots(&trans)?;
    }

    if !delete.is_empty() {
        for i in delete.iter() {
            let ret = trans.lockrestart_do(|t| check_deletable(t, i.id, true, None));
            log_refusal_tree(&trans, &ret, i.id, None);
            ret?;
        }

        let spliced = spliced_tree(&trans, &delete)?;

        let mut iter = BtreeIter::new(&trans, Btree::snapshots, POS_MIN, BtreeIterFlags::INTENT);
        iter.for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
            fix_child_of_deleted_snapshot(t, iter, k, &spliced)
        })?;

        for i in delete.iter() {
            let ret = trans.commit_do(None, CommitFlags::empty(), |t| node_delete(t, i.id));
            if !ret.is_err_and(|e| e.matches(Errno::EROFS)) {
                let _ = fs.log().err_msg(ret, message!("deleting snapshot {}", i.id));
            }
            ret?;
        }
    }

    Ok(())
}

fn delete_dead_interior_snapshots_pass(fs: &Fs) -> Result<(), BchError> {
    if !fs.opts().auto_snapshot_deletion.get() {
        return Ok(());
    }

    ok_if_refused(delete_dead_interior_snapshots(fs))
}

crate::recovery_pass!(delete_dead_interior_snapshots => delete_dead_interior_snapshots_pass);

pub(crate) fn check_snapshot_needs_deletion(t: &TransAttempt<'_>, k: BkeySC<'_>, nr_empty_interior: &mut u32) {
    let Some(v) = snapshot::val(k) else { return };

    let needs_delete = match v.state_compat() {
        SnapshotState::deleted     => false,
        SnapshotState::no_keys     => { *nr_empty_interior += 1; false }
        SnapshotState::will_delete => true,
        _                                                 => only_child(&v).is_some(),
    };

    if needs_delete {
        let mut buf = Printbuf::new();
        let _ = passes::run_explicit(t.fs(), &mut buf, RecoveryPass::delete_dead_snapshots,
                                     RunRecoveryPassFlags::ephemeral);
    }
}
