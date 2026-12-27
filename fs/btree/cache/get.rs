// SPDX-License-Identifier: GPL-2.0

use core::sync::atomic::Ordering::{Acquire, Relaxed};
use crate::btree::bkey::{bkey_val_to_text, BkeyI, BkeySC, BkeyV};
use sum_refinements::Form;
use crate::btree::cache::{btree_id_level_to_text, btree_ptr_hash_val, cached_node, OwnedNode};
use crate::btree::iter::{BtreeIterFlags, BtreeTrans};
use crate::btree::locking::BtreeNodeLockedType;
use crate::btree::node::{BtreeNode, BtreeWriteType};
use crate::btree::path::{LockedNode, NodePtr, PathIdx, Paths};
use crate::btree::read::{btree_node_wait_on_read, btree_node_wait_on_write};
use crate::btree::write::{node_write, BtreeWriteFlags};
use crate::data::extents_format::BtreePtrV2;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{BkeyType, Bpos, Btree, DiskBpos, Level};
use crate::fs::Fs;
use crate::init::passes::RecoveryPass;
use crate::locking::six::{SixHold, SixLockType::{self, SIX_LOCK_read}};
use crate::os::kernel::{likely, prefetch, race_fault, unlikely};
use crate::prt;
use crate::types::L1_CACHE_BYTES;

fn btree_node_mem_ptr<'f>(fs: &'f Fs, k: BkeySC<'_>) -> Option<&'f BtreeNode> {
    let p = k.arm::<BtreePtrV2>()?;
    let mem_ptr = p.v().mem_ptr.get() as *const BtreeNode;
    (!mem_ptr.is_null()).then(|| unsafe { cached_node(fs, mem_ptr) })
}

#[derive(Clone, Copy)]
pub(crate) struct ChildPtr<'f> {
    node:     Option<&'f BtreeNode>,
    hash_val: u64,
    min:      Option<DiskBpos>,
    max:      DiskBpos,
}

impl<'f> ChildPtr<'f> {
    #[inline(always)]
    pub(crate) fn of(fs: &'f Fs, k: BkeySC<'_>) -> Self {
        ChildPtr {
            node:     btree_node_mem_ptr(fs, k),
            hash_val: btree_ptr_hash_val(k),
            min:      k.arm::<BtreePtrV2>().map(|p| p.v().min_key),
            max:      k.k.p,
        }
    }

    pub(crate) fn covers(&self, pos: Bpos) -> bool {
        pos <= self.max && self.min.is_none_or(|min| pos >= min)
    }
}

#[cold]
#[inline(never)]
pub(crate) fn btree_bad_header(fs: &Fs, b: LockedNode<'_, BtreeNode>) {
    if fs.recovery.runner.pass_done.get() < RecoveryPass::check_allocations {
        return;
    }

    let contents = b.contents();
    let data = contents.data();
    let mut msg = fs.log().msg();
    prt!(msg, "cached btree node header doesn't match expected (memory corruption?)\nexpected: ");
    btree_id_level_to_text(&mut msg, b.c.btree(), b.c.level.get().into());
    prt!(msg, "\nptr: ");
    bkey_val_to_text(&mut msg, Some(fs), BkeySC::from(b.key()));

    prt!(msg, "\ngot: ");
    btree_id_level_to_text(&mut msg, data.btree_id(), data.level() as u32);
    prt!(msg, "\nmin {}", data.min_key);
    prt!(msg, "\nmax {}", data.max_key);

    fs.topology_error(&mut msg);
}

/// Whether @b's header is what @child, the pointer it was reached by, says.
#[inline(always)]
pub(crate) fn btree_check_header(b: LockedNode<'_, BtreeNode>, child: &ChildPtr<'_>) -> bool {
    let contents = b.contents();
    let data = contents.data();

    b.c.btree() == data.btree_id() &&
        b.c.level.get() == data.level() &&
        data.max_key == child.max &&
        child.min.is_none_or(|min| data.min_key == min)
}

#[inline(always)]
fn prefetch_aux(b: LockedNode<'_, BtreeNode>) {
    let contents = b.contents();
    let aux = contents.bufs.aux().as_ptr();
    prefetch(aux);

    for t in contents.sets() {
        let p = aux.wrapping_add(t.aux_data_offset as usize).cast::<u8>();

        prefetch(p.wrapping_add(L1_CACHE_BYTES * 0));
        prefetch(p.wrapping_add(L1_CACHE_BYTES * 1));
        prefetch(p.wrapping_add(L1_CACHE_BYTES * 2));
    }
}

impl BtreeTrans<'_> {
    #[cold]
    #[inline(never)]
    pub(crate) fn btree_node_reused(&self, paths: &Paths<'_>, idx: PathIdx) -> BchError {
        self.fs().event_inc_trace(events::trans_restart_btree_node_reused, |out| {
            prt!(out, "{}\n", self.fn_name());
            paths[idx].to_text(out, idx);
        });
        self.restart(Errcode::transaction_restart_lock_node_reused)
    }

    #[inline(never)]
    fn btree_node_mem_ptr_set(&self, paths: &mut Paths<'_>, idx: PathIdx, plevel: Level, b: &BtreeNode) {
        let locked = paths[idx].locked(plevel);

        if !self.node_relock(paths, idx, plevel) {
            return;
        }

        {
            let path = &paths[idx];
            let parent = path.locked_btree_node(plevel).expect("a level just relocked");
            let keys = parent.keys(parent.contents());
            let k = keys.key_at(path.l[plevel].iter.peek_all().expect("a path's key, in its parent"));
            ebug_assert!(k.key_type() == BkeyType::btree_ptr_v2);

            // mem_ptr: the value's first field
            let mem_ptr = k.val(&keys.contents().format).as_ptr().cast_mut();
            unsafe { mem_ptr.write_volatile(core::ptr::from_ref(b) as u64) };
        }

        if !locked {
            self.node_unlock(paths, idx, plevel);
        }
    }

    #[inline(never)]
    fn btree_node_get_slowpath(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level,
                               lock_type: SixLockType, flags: BtreeIterFlags)
        -> Result<(&BtreeNode, SixHold<'_>), BchError>
    {
        let fs = self.fs();
        let parent = level.parent().expect("a node got through its parent");

        if !self.node_relock(paths, idx, parent) {
            return Err(self.btree_node_reused(paths, idx));
        }

        let down = self.down_key(paths, idx, parent);
        let k: &BkeyI = &down;
        let hash_val = btree_ptr_hash_val(BkeySC::from(k));

        let (b, held) = 'retry: loop {
            let (b, mut held) = match fs.btree_cache_find(k) {
                None => {
                    if unlikely(flags.contains(BtreeIterFlags::NOFILL)) {
                        return Err(fs.err(Errcode::no_btree_node_nofill));
                    }

                    /*
                     * We must have the parent locked to call bch2_btree_node_fill(),
                     * else we could read in a btree node from disk that's been
                     * freed:
                     */
                    let btree = paths[idx].btree_id();
                    match self.btree_node_fill(paths, Some(idx), k, btree, level, lock_type, true)? {
                        /* We raced and found the btree node in the cache */
                        None => continue 'retry,
                        Some(got) => got,
                    }
                }
                Some(b) => {
                    if paths[idx].locked_type(parent) == BtreeNodeLockedType::BTREE_NODE_READ_LOCKED {
                        self.node_unlock(paths, idx, parent);
                    }

                    self.locking_hash_val.set(hash_val);
                    self.locking_root_id.set(Btree(u32::MAX));
                    let held = match self.node_lock(paths, idx, &b.c, level, lock_type) {
                        Err(e) if e.matches(Errcode::transaction_restart) => return Err(e),
                        r => r,
                    };

                    if unlikely(held.as_ref().is_err_and(|e| *e == Errcode::no_btree_node_reused.into()) ||
                                b.hash_val() != hash_val ||
                                b.c.level() != level ||
                                race_fault()) {
                        drop(held);
                        if self.node_relock(paths, idx, parent) {
                            continue 'retry;
                        }

                        return Err(self.btree_node_reused(paths, idx));
                    }

                    let held = held.expect("btree_node_lock(): a lock, a restart, or the node reused");

                    b.mark_accessed();
                    (b, held)
                }
            };

            if unlikely(b.flags.read_in_flight(Acquire)) {
                let seq = b.c.lock.six().seq.get();

                drop(held);
                self.unlock_from(paths, crate::ret_ip!());

                btree_node_wait_on_read(self, paths, b);

                self.relock_from(paths)?;
                self.path_relock(paths, idx)?;

                /*
                 * should_be_locked is not set on this path yet, so we need to
                 * relock it specifically:
                 */
                let Some(relocked) = b.c.lock.relock_as(lock_type, seq) else { continue 'retry };
                held = relocked;
            }

            break (b, held);
        };

        if paths[idx].locked_type(parent) == BtreeNodeLockedType::BTREE_NODE_READ_LOCKED {
            self.node_unlock(paths, idx, parent);
        }

        if unlikely(b.flags.read_error(Relaxed)) {
            if flags.contains(BtreeIterFlags::READ_ERRORS) {
                return Ok((b, held));
            }

            drop(held);
            return Err(Errcode::btree_node_read_err_cached.into());
        }

        let locked = LockedNode::of_hold(b, &held);
        prefetch_aux(locked);

        ebug_assert!(b.c.btree() == paths[idx].btree_id());
        ebug_assert!(locked.contents().data().level() == level.get());

        if unlikely(!btree_node_mem_ptr(fs, BkeySC::from(k)).is_some_and(|p| core::ptr::eq(p, b))) &&
            likely(!self.journal_replay_not_finished() && k.is::<BtreePtrV2>()) {
            self.btree_node_mem_ptr_set(paths, idx, parent, b);
        }

        Ok((b, held))
    }

    /**
     * bch2_btree_node_get - find a btree node in the cache and lock it, reading it
     * in from disk if necessary.
     *
     * @trans:	btree transaction object
     * @path:	btree_path being traversed
     * @child:	pointer to btree node (generally KEY_TYPE_btree_ptr_v2)
     * @level:	level of btree node being looked up (0 == leaf node)
     * @lock_type:	SIX_LOCK_read or SIX_LOCK_intent
     * @trace_ip:	ip of caller of btree iterator code (i.e. caller of bch2_btree_iter_peek())
     *
     * The btree node will have either a read or a write lock held, depending on
     * the @write parameter.
     *
     * Returns: btree node or ERR_PTR()
     */
    #[inline(always)]
    pub(crate) fn btree_node_get<'s>(&'s self, paths: &mut Paths<'_>, idx: PathIdx, child: &ChildPtr<'s>,
                                     level: Level, lock_type: SixLockType, flags: BtreeIterFlags)
        -> Result<(&'s BtreeNode, SixHold<'s>), BchError>
    {
        let parent = level.parent().expect("a node got through its parent");
        ebug_assert!(Some(parent) == paths[idx].level());

        let b = child.node;
        if let Some(b) = b {
            prefetch(&b.c.lock);
        }

        /*
         * Check b->hash_val _before_ calling btree_node_lock() - this might not
         * be the node we want anymore, and trying to lock the wrong node could
         * cause an unneccessary transaction restart:
         */
        let hash_val = child.hash_val;
        let Some(b) = b.filter(|b| likely(b.hash_val() == hash_val)) else {
            return self.btree_node_get_slowpath(paths, idx, level, lock_type, flags);
        };

        if paths[idx].locked_type(parent) == BtreeNodeLockedType::BTREE_NODE_READ_LOCKED {
            self.node_unlock(paths, idx, parent);
        }

        self.locking_hash_val.set(hash_val);
        self.locking_root_id.set(Btree(u32::MAX));
        let held = match self.node_lock(paths, idx, &b.c, level, lock_type) {
            Ok(held) => held,
            Err(e) if e == Errcode::no_btree_node_reused.into() =>
                return self.btree_node_get_slowpath(paths, idx, level, lock_type, flags),
            Err(e) => return Err(e),
        };

        let f = b.flags.load(Acquire);
        if unlikely(b.hash_val() != hash_val ||
                    b.c.level() != level ||
                    race_fault() ||
                    f.read_in_flight() ||
                    f.read_error()) {
            drop(held);
            return self.btree_node_get_slowpath(paths, idx, level, lock_type, flags);
        }

        b.mark_accessed();

        let locked = LockedNode::of_hold(b, &held);
        prefetch_aux(locked);

        ebug_assert!(b.c.btree() == paths[idx].btree_id());
        ebug_assert!(locked.contents().data().level() == level.get());

        Ok((b, held))
    }

    pub(crate) fn btree_node_prefetch(&self, paths: &mut Paths<'_>, path: Option<PathIdx>, k: &BkeyI, btree: Btree,
                                      level: Level) -> Result<(), BchError> {
        let fs = self.fs();

        assert!(path.is_none_or(|p| paths[p].locked(level.parent())), "prefetching from an unlocked node");

        if fs.btree_cache_find(k).is_some() {
            return Ok(());
        }

        // dropped: unlocked
        match self.btree_node_fill(paths, path, k, btree, level, SIX_LOCK_read, false) {
            Err(e) if e.matches(Errcode::transaction_restart) => Err(e),
            _ => Ok(()),
        }
    }

    /// The node path @idx has at @level, out of the cache - written first, if
    /// it's dirty - and out of the path: topology repair's, for a node it's
    /// taking out of the btree. Waiting on its IO drops the transaction's
    /// locks: a restart, if they can't be had back.
    pub(crate) fn node_evict(&self, paths: &mut Paths<'_>, idx: PathIdx, level: Level) -> Result<(), BchError> {
        let fs = self.fs();

        self.path_upgrade(paths, idx, usize::from(level) + 1, crate::ret_ip!())?;

        let b = loop {
            let b = paths[idx].cached_btree_node(fs, level).expect("an upgraded path holds its level");
            let f = b.flags.load(Acquire);

            assert!(!f.permanent(), "evicting a btree root");

            if f.dirty() {
                self.node_lock_write(paths, idx, level)?;
                let held = paths[idx].locked_btree_node(level).expect("a write locked path's node");
                node_write(self, held, BtreeWriteType::cache_reclaim, BtreeWriteFlags::empty());
                self.node_unlock_write(paths, idx, level);
            } else if !f.read_in_flight() && !f.write_in_flight() {
                break b;
            }

            /* not allowed to wait on io with btree locks held: */
            self.unlock_from(paths, crate::ret_ip!());
            btree_node_wait_on_read(self, paths, b);
            btree_node_wait_on_write(self, paths, b);
            self.relock_from(paths)?;
        };

        self.node_lock_write(paths, idx, level)?;

        let (_, held) = paths[idx].take_level(level).expect("a level just write locked");
        {
            let mut lists = fs.btree.cache.lock.lock();
            OwnedNode::take(fs, &mut lists, b, held).free(fs, &mut lists);
        }
        paths[idx].set_node(level, NodePtr::err(Errcode::no_btree_node_drop.into()));
        self.node_forget(paths, b);
        Ok(())
    }
}
