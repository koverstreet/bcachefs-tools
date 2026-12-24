// SPDX-License-Identifier: GPL-2.0

//! /sys/kernel/debug/bcachefs/<fs>/: each file a DebugFile (os/debugfs.rs).
//!
//! The btree walks don't start until BCH_FS_may_go_rw: until then journal
//! replay is changing the journal keys' gap buffer, which iteration reads.
//! They unlock before each flush: copy_to_user() can fault, and the fault
//! path takes mmap_lock, then snapshots.create_lock in page_mkwrite - which
//! the buffered write path takes before btree locks.

use core::convert::Infallible;
use core::ffi::CStr;
use core::ops::ControlFlow;
use core::sync::atomic::Ordering::Relaxed;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::SPOS_MAX;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeNodeIter};
use crate::btree::node::BtreeNode;
use crate::btree::trans::transaction_fn;
use crate::data_structures::eytzinger::Eytzinger0;
use crate::debug::async_objs;
use crate::errcode::BchError;
use crate::util::errno::Errno;
use crate::format::{BTREE_MAX_DEPTH, Bpos, Btree};
use crate::fs::{Fs, FsFlag};
use crate::init::error::damaged_path_to_text;
use crate::os::{debugfs::{DebugDir, DebugFile, DebugOut, DebugRoot, Dir}, module::ModuleExit};
use crate::util::{names, place::Contained, rcu, task::{TaskList, TASKS}, Printbuf};
use crate::{btree_trans, prt};
use cstruct_macros::{placed, Init, MaybeZeroable};
use pin_init::pin_data;

#[placed(Fs.btree_debug[], index = id: u32)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, Init)]
pub struct BtreeDebug {}

fn may_iterate(fs: &Fs) -> bool {
    fs.flags.get(FsFlag::may_go_rw)
}

/* btrees/<btree>/ */

impl BtreeDebug {
    /// The filesystem it's one of the btree_debug[] of.
    fn fs(&self) -> &Fs {
        self.container()
    }
}

enum Keys {}

impl DebugFile for Keys {
    type Obj = BtreeDebug;

    async fn show(bd: &BtreeDebug, out: &mut DebugOut) -> Result<(), Errno> {
        let fs = bd.fs();
        if !may_iterate(fs) {
            return Ok(());
        }

        let mut from = Bpos::default();
        out.print_each(|out| {
            let trans = btree_trans!(fs);
            let mut iter = BtreeIter::new(&*trans, bd.id.get(), from,
                                          BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
            iter.for_each(&trans, |t, iter, k| {
                prt!(out, "{}\n", k.to_text(fs));
                t.unlock();
                from = iter.pos().successor();
                Ok(out.try_flush()?.map_break(|()| true))
            }).map_err(Into::into)
        }).await
    }
}

/// formats: each node's format and key counts, level by level, from the
/// leaves up.
enum Formats {}

impl DebugFile for Formats {
    type Obj = BtreeDebug;

    async fn show(bd: &BtreeDebug, out: &mut DebugOut) -> Result<(), Errno> {
        let fs = bd.fs();
        if !may_iterate(fs) {
            return Ok(());
        }

        let mut level = 0;
        let mut from = Bpos::default();
        out.print_each(|out| {
            let trans = btree_trans!(fs);
            while level < BTREE_MAX_DEPTH {
                let mut iter = BtreeNodeIter::new(&*trans, bd.id.get(), from, 0, level,
                                                  BtreeIterFlags::empty());
                loop {
                    let step = trans.lockrestart_do(|t| {
                        let end = {
                            let Some(n) = iter.peek(t)? else { return Ok(None) };
                            let b = n.node();
                            prt!(out, "{}", b.to_text(fs));
                            Bpos::from(b.key().k.p)
                        };
                        from = if end != SPOS_MAX { end.successor() } else { end };

                        // C's drop_locks_do(): the next level's iterator is made
                        // from this trans, and needs it locked
                        trans.unlock();
                        let flow = out.try_flush()?;
                        trans.relock()?;
                        Ok(Some((end, flow)))
                    })?;

                    let Some((end, flow)) = step else { break };
                    if flow.is_break() {
                        return Ok(true);
                    }
                    if end == SPOS_MAX {
                        break;
                    }
                    iter.iter().set_pos(end.successor());
                }

                level += 1;
                from = Bpos::default();
            }
            Ok(false)
        }).await
    }
}

/// bfloat-failed: for each key, where the bset search tree's lookup of it
/// failed - after each node, the first time it's reached.
enum BfloatFailed {}

impl DebugFile for BfloatFailed {
    type Obj = BtreeDebug;

    async fn show(bd: &BtreeDebug, out: &mut DebugOut) -> Result<(), Errno> {
        let fs = bd.fs();
        if !may_iterate(fs) {
            return Ok(());
        }

        let mut from = Bpos::default();
        let mut prev_node = Bpos::default();
        out.print_each(|out| {
            let trans = btree_trans!(fs);
            let mut iter = BtreeIter::new(&*trans, bd.id.get(), from,
                                          BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS);
            iter.for_each(&trans, |t, iter, _k| {
                if let Some(mut l) = iter.node(t) {
                    let b = l.node();
                    let end = Bpos::from(b.key().k.p);
                    if end > prev_node {
                        prt!(out, "{}", b.to_text(fs));
                        prev_node = end;
                    }
                    l.bfloat_to_text(out);
                }

                t.unlock();
                from = iter.pos().successor();
                Ok(out.try_flush()?.map_break(|()| true))
            }).map_err(Into::into)
        }).await
    }
}

/* The filesystem's */

enum CachedBtreeNodes {}

fn cached_btree_node_to_text(out: &mut Printbuf, fs: &Fs, b: &BtreeNode) {
    if out.nr_tabstops() == 0 {
        out.tabstop_push(36);
    }

    prt!(out, "{:016x} ", core::ptr::from_ref(b) as usize);
    prt!(out, "btree={} level={}", b.c.btree(), b.c.level.get());
    prt!(out, "\n");

    let mut out = out.indent(2);

    prt!(out, "{}\n", (&*b.key_peek()).to_text(fs));

    prt!(out, "flags:\t{}\n", b.flags);

    prt!(out, "pcpu read locks:\t{}\n",     b.c.lock.six().readers.allocated() as u32);
    prt!(out, "written:\t{}\n",             b.written.get());
    prt!(out, "writes blocked:\t{}\n",      u32::from(b.flags.write_blocked(Relaxed)));
    prt!(out, "will make reachable:\t{:x}\n", b.will_make_reachable.raw());

    for w in &b.writes {
        prt!(out, "journal pin {:016x}:\t{}\n", core::ptr::from_ref(w) as usize, w.seq());
    }
}

impl DebugFile for CachedBtreeNodes {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        /* the slot in bc->nodes to go on from */
        let mut idx = 0;
        out.print_each(|out| {
            let rcu = rcu::read_lock();
            let next = fs.btree.cache.nodes.items_from(idx, &rcu).find(|(_, b)| b.hash_val() != 0);
            let Some((i, b)) = next else { return Ok(false) };

            cached_btree_node_to_text(out, fs, b);
            idx = i + 1;
            Ok(true)
        }).await
    }
}

/// The transactions holding the SRCU lock btree nodes are freed under - the
/// others have nothing locked to show. The cursor is the last one's address.
enum BtreeTransactions {}

impl DebugFile for BtreeTransactions {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        let mut cursor = 0;
        out.print_each(|out| {
            let _srcu = fs.btree.trans.barrier.read_lock();
            let mut full = false;

            fs.for_each_trans_from(&mut cursor, |t| t.srcu_held(), |t| {
                prt!(out, "{}", t);
                prt!(out, "backtrace:\n");
                t.backtrace_to_text(&mut out.indent(2));
                prt!(out, "\n");

                // its ref goes before the flush: that can fault, and wait
                drop(t);
                let flow = out.try_flush()?;
                full = flow.is_break();
                Ok::<_, BchError>(flow)
            })?;
            Ok(full)
        }).await
    }
}

enum JournalPins {}

impl DebugFile for JournalPins {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        let mut seq = 0;
        out.print_each(|out| {
            let done = fs.journal.seq_pins_to_text(out, &mut seq, None);
            seq += 1;
            Ok(!done)
        }).await
    }
}

/// By transaction_fn() index; 0, "(unknown)", is skipped.
enum TransactionStats {}

impl DebugFile for TransactionStats {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        let mut idx = 1;
        while let Some(name) = transaction_fn(idx) {
            out.write_bytes(name.as_bytes());
            prt!(out, ":\n");
            transaction_stats_to_text(&mut out.indent(2), fs, idx);
            idx += 1;
            out.flush().await?;
        }
        Ok(())
    }
}

fn transaction_stats_to_text(out: &mut Printbuf, fs: &Fs, idx: usize) {
    let s = &fs.btree.trans.stats[idx];
    let locked = s.lock.lock();

    prt!(out, "Max mem used: {}\n", s.lock.max_mem.get());
    crate::btree::trans::kmalloc_trace_to_text(&mut out.indent(2), &locked.trans_kmalloc_trace);
    prt!(out, "Mem prealloc: {}\n", s.lock.mem_prealloc.get());
    let counts = fs.btree.trans.mem_counts.at(idx).sum();
    prt!(out.indent(2), "fit in half: {}, didn't: {}, restarts for room: {}, transactions between them: {}\n",
         counts.fit_half, counts.over_half, s.mem_restarts.load(Relaxed), locked.mem_restart_avg / 8);

    let t = &fs.btree.trans;
    prt!(out, "Transaction duration:\n");
    prt!(out.indent(2), "{}", t.duration.get(idx));

    if cfg!(CONFIG_BCACHEFS_LOCK_TIME_STATS) {
        prt!(out, "Lock hold times:\n");
        prt!(out.indent(2), "{}", t.lock_hold_times.get(idx));

        prt!(out, "Lock wait times:\n");
        prt!(out.indent(2), "{}", t.lock_wait_times.get(idx));
    }

    if !locked.max_paths_text.as_bytes().is_empty() {
        prt!(out, "Maximum allocated btree paths ({}):\n", s.lock.nr_max_paths.get());
        out.indent(2).write_bytes(locked.max_paths_text.as_bytes());
    }

    prt!(out, "\n");
}

enum BtreeNodeScan {}

impl DebugFile for BtreeNodeScan {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        let mut next = 0;
        out.print_each(|out| {
            let nodes = fs.btree.node_scan.lock();
            if next >= nodes.len() {
                return Ok(false);
            }

            // the nodes are kept in eytzinger order, for searching
            nodes[Eytzinger0::<usize>::of(&nodes).from_inorder(next)].to_text(out, fs);
            next += 1;
            Ok(true)
        }).await
    }
}

/// fsck_damaged_paths: the full list of paths fsck found damage on - the
/// end-of-fsck summary prints only the first FSCK_DAMAGED_PATHS_PRINT, which
/// isn't enough when triaging a badly damaged filesystem. Interim, until the
/// damage btree lands.
enum FsckDamagedPaths {}

impl DebugFile for FsckDamagedPaths {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        if !may_iterate(fs) {
            return Ok(());
        }

        let mut next = 0;
        out.print_each(|out| {
            let trans = btree_trans!(fs);
            loop {
                // Copied under the lock, resolved outside it: resolving takes
                // btree locks, and fsck's error paths take the errors lock under those
                let entry = fs.errors.state.lock().damaged_paths.get(next).cloned();
                let Some(entry) = entry else {
                    return Ok(false);
                };

                damaged_path_to_text(out, &trans, &entry);
                next += 1;

                // Before the flush: it relocks, via lockrestart_do()
                trans.unlock();
                if out.try_flush()?.is_break() {
                    return Ok(true);
                }
            }
        }).await
    }
}

/* Printed whole, bch2_simple_print()'s */

enum BtreeUpdates {}

impl DebugFile for BtreeUpdates {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        fs.btree_updates_to_text(out);
        Ok(())
    }
}

enum WritePoints {}

impl DebugFile for WritePoints {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        fs.write_points_to_text(out);
        Ok(())
    }
}

/// Not sysfs, which cuts a file off at a page: a few stripes, when it's many
/// stripes stuck that we're after.
enum NewStripes {}

impl DebugFile for NewStripes {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        fs.new_stripes_to_text(out);
        Ok(())
    }
}

enum BtreeDeadlock {}

impl DebugFile for BtreeDeadlock {
    type Obj = Fs;

    async fn show(fs: &Fs, out: &mut DebugOut) -> Result<(), Errno> {
        let mut cursor = 0;
        let Ok(()) = fs.for_each_trans_from(&mut cursor, |_| true, |t| {
            let found = t.check_for_deadlock(out);
            drop(t);
            Ok::<_, Infallible>(if found { ControlFlow::Break(()) } else { ControlFlow::Continue(()) })
        });
        Ok(())
    }
}

pub(crate) enum Tasks {}

impl DebugFile for Tasks {
    type Obj = TaskList;

    async fn show(tasks: &TaskList, out: &mut DebugOut) -> Result<(), Errno> {
        let mut next = 0;
        out.print_each(|out| {
            let rcu = rcu::read_lock();
            let Some((idx, task)) = tasks.items_from(next, &rcu).next() else { return Ok(false) };
            task.to_text(out);
            next = idx + 1;
            Ok(true)
        }).await
    }
}

/// noio_unfailable: each call stack that made an allocation the page
/// allocator can't fail without __GFP_IO, with how many it made - see
/// os/linux_kernel/unfailable.rs.
#[cfg(all(kernel, CONFIG_BCACHEFS_DEBUG))]
enum NoioUnfailable {}

#[cfg(all(kernel, CONFIG_BCACHEFS_DEBUG))]
impl DebugFile for NoioUnfailable {
    type Obj = ();

    async fn show(_: &(), out: &mut DebugOut) -> Result<(), Errno> {
        use crate::os::unfailable::{dropped, site, SITES};

        prt!(out, "{} more, their stacks not kept\n", dropped());
        let mut next = 0;
        out.print_each(|out| {
            let Some((i, (count, frames))) = (next..SITES).find_map(|i| site(i).map(|s| (i, s))) else {
                return Ok(false);
            };
            prt!(out, "{count}\n");
            for &addr in frames.iter().take_while(|&&addr| addr != 0) {
                prt!(out, "  ");
                crate::util::backtrace::prt_symbol(out, addr);
                prt!(out, "\n");
            }
            next = i + 1;
            Ok(true)
        }).await
    }
}

/* Creating and removing them */

/// /sys/kernel/debug/bcachefs/, if debugfs is up.
static DEBUG_ROOT: DebugRoot = DebugRoot::new();

/// bcachefs/<fs>/: its files are of the filesystem, or what's placed in it,
/// which outlive them - it's a field of the filesystem's that drops before
/// the rest, and debug_exit() removes it before that, as the filesystem stops.
#[placed(Fs.fs_debug_dir)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct FsDebugDir {
    #[init(DebugDir::new())]
    dir: DebugDir,
}

/// A directory of the filesystem's, to make its files in.
#[derive(Clone, Copy)]
pub(crate) struct FsDir<'a> {
    dir: Dir<'a>,
    fs:  &'a Fs,
}

impl FsDebugDir {
    fn make(&self, name: &CStr) -> Option<FsDir<'_>> {
        Some(FsDir { dir: self.dir.init(&DEBUG_ROOT, name)?, fs: self.container() })
    }
}

impl<'a> FsDir<'a> {
    pub(crate) fn subdir(self, name: &CStr) -> Option<Self> {
        Some(FsDir { dir: self.dir.subdir(name)?, fs: self.fs })
    }

    /// A file of the filesystem's.
    pub(crate) fn file<F: DebugFile<Obj = Fs>>(self, name: &CStr) {
        unsafe { self.dir.file::<F>(name, self.fs) }
    }

    /// A file of @obj, placed in the filesystem - this one, checked.
    pub(crate) fn file_of<F: DebugFile>(self, name: &CStr, obj: &F::Obj)
    where
        F::Obj: Contained<Parent = Fs>,
    {
        assert!(core::ptr::eq(obj.container(), self.fs), "a debugfs file of another filesystem's");
        unsafe { self.dir.file::<F>(name, obj) }
    }
}

pub fn debug_exit(fs: &Fs) {
    fs.fs_debug_dir.dir.exit();
}

/// bcachefs/<fs>/: named by the external UUID if the filesystem has ever had
/// more than one device, by its one device otherwise.
pub fn debug_init(fs: &Fs) {
    let mut name = Printbuf::new();
    if fs.sb.multi_device.get() {
        prt!(&mut name, "{}", fs.sb.user_uuid());
    } else {
        name.write_bytes(fs.name().to_bytes());
    }
    if name.allocation_failure() {
        return;
    }

    let Some(dir) = fs.fs_debug_dir.make(name.as_c_str()) else { return };

    dir.file::<CachedBtreeNodes>(c"cached_btree_nodes");
    dir.file::<BtreeTransactions>(c"btree_transactions");
    dir.file::<JournalPins>(c"journal_pins");
    dir.file::<BtreeUpdates>(c"btree_updates");
    dir.file::<TransactionStats>(c"btree_transaction_stats");
    dir.file::<BtreeDeadlock>(c"btree_deadlock");
    dir.file::<BtreeNodeScan>(c"btree_node_scan");
    dir.file::<FsckDamagedPaths>(c"fsck_damaged_paths");
    dir.file::<WritePoints>(c"write_points");
    dir.file::<NewStripes>(c"new_stripes");

    async_objs::debugfs_init(fs, dir);

    if let Some(btrees) = dir.subdir(c"btrees") {
        static NAMES: &[&CStr] = &crate::cstr_names!(Btree);
        for bd in fs.btree_debug.iter() {
            let name = names::index_of(Btree::from_bits(bd.id.get())).map_or(c"(unknown)", |i| NAMES[i]);
            let Some(dir) = btrees.subdir(name) else { continue };

            dir.file_of::<Keys>(c"keys", bd);
            dir.file_of::<Formats>(c"formats", bd);
            dir.file_of::<BfloatFailed>(c"bfloat-failed", bd);
        }
    }
}

pub fn debug_module_exit(m: &ModuleExit) {
    DEBUG_ROOT.exit(m)
}

pub fn debug_module_init() {
    DEBUG_ROOT.init(c"bcachefs");
    DEBUG_ROOT.file::<Tasks>(c"tasks", &TASKS);
    #[cfg(all(kernel, CONFIG_BCACHEFS_DEBUG))]
    DEBUG_ROOT.file::<NoioUnfailable>(c"noio_unfailable", &());
}
