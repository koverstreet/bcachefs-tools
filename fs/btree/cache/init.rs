// SPDX-License-Identifier: GPL-2.0

/* Filesystem init / exit */

use core::ptr::NonNull;
use core::sync::atomic::Ordering::Relaxed;
use crate::btree::cache::{node_mem_alloc, node_mem_free, BtreeCacheGuard,
    BtreeNodeCacheState as State, FsBtreeCache, OwnedNode};
use crate::btree::interior::{pending_write, UpdatesGuard};
use crate::btree::node::BtreeNode;
use crate::data_structures::list::Walk;
use crate::errcode::{BchError, Errcode};
use crate::fs::Fs;
use crate::locking::six::six_lock_counts;
use crate::locking::six::SixLockType::{SIX_LOCK_intent, SIX_LOCK_read, SIX_LOCK_write};
use crate::os::kernel::{cond_resched, LiveThread};
use crate::prt;
use crate::util::place::{Contained, PlacedDrop};
use crate::util::rcu;

/*
 * Diagnostic for the cache_exit teardown trylocks: if the trylock fails
 * something else is still holding intent or write on a node we expect to
 * be quiesced. Dump everything that might identify the holder before we
 * BUG, since there's no other forensic output for this case.
 */
#[cold]
#[inline(never)]
fn btree_cache_exit_locked_dump(fs: &Fs, lists: &BtreeCacheGuard<'_>, b: &BtreeNode, what: &str) {
    let lock = b.c.lock.six();
    let counts = six_lock_counts(lock);
    let state = b.cache_state(lists);

    let mut msg = fs.log().msg();
    prt!(msg, "{what} on {} node at cache_exit\n",
         if state == State::FREEABLE { "freeable" } else { "live" });
    prt!(msg, "btree={} level={} cache_state={} flags=0x{:x} hash_val=0x{:x}\n",
         b.c.btree_id.get(), b.c.level.get(), state as u32, b.flags.load(Relaxed).into_bits(), b.hash_val());
    prt!(msg, "lock state=0x{:x} read={} intent={} write={} (recurse intent={} write={})\n",
         lock.state.load(Relaxed),
         counts[SIX_LOCK_read],
         counts[SIX_LOCK_intent],
         counts[SIX_LOCK_write],
         lock.intent_lock_recurse.get(),
         lock.write_lock_recurse.get());

    let owner = lock.owner.get_rcu(&rcu::read_lock()).map(LiveThread::get_ref);
    match &owner {
        None        => prt!(msg, "Owner: (not recorded)\n"),
        Some(owner) => prt!(msg, "Owner: {}\n", owner.live().comm().to_str().unwrap_or("?")),
    }
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    {
        prt!(msg, "Last taken:\n");
        crate::util::backtrace::prt_backtrace(&mut msg, unsafe { &*lock.owner_stack.get() });
    }
    #[cfg(not(CONFIG_BCACHEFS_DEBUG))]
    if let Some(owner) = &owner {
        let _ = crate::util::backtrace::prt_thread_backtrace(&mut msg, owner);
    }
}

impl Fs {
    pub fn btree_cache_init(&self) -> Result<(), BchError> {
        let bc = &self.btree.cache;

        self.recalc_btree_reserve();

        for _ in 0..bc.lock.nr_reserve.get() {
            let Some(n) = node_mem_alloc(self) else {
                return self.throw(Errcode::ENOMEM_fs_btree_cache_init);
            };
            n.to_freelist(self);
        }

        bc.shrinkers_register(self)
    }

    fn btree_cache_exit_drain_node(&self, updates: &mut UpdatesGuard<'_>, lists: &mut BtreeCacheGuard<'_>,
                                   b: &BtreeNode) {
        assert!(!(b.flags.read_in_flight(Relaxed) || b.flags.write_in_flight(Relaxed)), "IO in flight on a node at cache exit");
        let Some(intent) = b.c.lock.try_lock_as(SIX_LOCK_intent) else {
            btree_cache_exit_locked_dump(self, lists, b, "intent held");
            panic!("intent held on a node at cache exit");
        };
        let Ok(held) = intent.try_write() else {
            btree_cache_exit_locked_dump(self, lists, b, "write held");
            panic!("write held on a node at cache exit");
        };

        /*
         * Dirty nodes can survive to exit on a dead journal: the going-RO
         * path's bch2_btree_cancel_all_writes() only catches nodes dirty at
         * that instant, and the window between going-RO and unmount can
         * redirty a node (btree node reads wanting a rewrite, interior
         * update teardown). With the journal dead they can never be written;
         * cancel here too. Dirty at exit with a live journal is a bug, but
         * we're freeing everything regardless — warn, don't die.
         */
        if b.flags.dirty(Relaxed) {
            crate::warn_on_once!(self.journal.error().is_ok());
            self.btree_node_clear_dirty(b);
        }
        if b.flags.prev_write_pending(Relaxed) {
            drop(pending_write(b, updates).take());
            b.flags.set_prev_write_pending(false, Relaxed);
        }

        OwnedNode::take(self, lists, b, held).free(self, lists);
        cond_resched();
    }
}

impl PlacedDrop for FsBtreeCache {
    unsafe fn placed_drop(&self) {
        let (fs, bc) = (self.container().container(), self);

        for s in bc.shrinkers.iter().rev() {
            unsafe { s.placed_drop() }
        }

        /*
         * a node's write task clears write_in_flight before
         * releasing its read lock on the node, so flush_all_writes returning
         * doesn't guarantee the lock is unheld. Drain the workqueue so the
         * walks below can rely on trylock succeeding without racing with
         * still-finishing post-write work.
         */
        if fs.btree.write_complete_wq.is_made() {
            fs.btree.write_complete_wq.drain();
        }

        /* vfree() can allocate memory: */
        {
            // ordered before the cache lock: reclaim can take that under it
            let mut updates = fs.btree.interior_updates.lock.lock();
            let mut lists = bc.lock.lock();

            for i in 0..lists.live.len() {
                let mut walk = unsafe { Walk::new(&mut lists, |l| &mut l.live[i].dirty) };
                while let Some((lists, b)) = walk.next() {
                    b.flags.set_permanent(false, Relaxed);
                    fs.btree_cache_exit_drain_node(&mut updates, lists, b);
                }

                for c in 0..2 {
                    while let Some(b) = lists.clean_first(fs, i, c) {
                        b.flags.set_permanent(false, Relaxed);
                        fs.btree_cache_exit_drain_node(&mut updates, &mut lists, b);
                    }
                    drop(core::mem::take(&mut lists.live[i].clean[c]));
                }
            }

            let mut walk = unsafe { Walk::new(&mut lists, |l| &mut l.freeable) };
            while let Some((lists, b)) = walk.next() {
                fs.btree_cache_exit_drain_node(&mut updates, lists, b);
            }

            assert!(fs.journal.error().is_err() ||
                    (bc.lock.live_nr[0].nr_dirty.get() == 0 && bc.lock.live_nr[1].nr_dirty.get() == 0),
                    "dirty nodes at cache exit, with the journal live");

            let l = &mut *lists;
            for freed in [&mut l.freed_pcpu, &mut l.freed_nonpcpu] {
                let mut cur = freed.cursor_mut();
                while let Some(b) = cur.remove_current() {
                    unsafe { node_mem_free(NonNull::from(b)) };
                }
            }

            for (id, nr) in lists.nr_by_btree.iter() {
                assert!(nr.nr_clean == 0 && nr.nr_dirty == 0,
                        "{} clean and {} dirty nodes of btree {id} at cache exit", nr.nr_clean, nr.nr_dirty);
            }
            let live = &bc.lock.live_nr;
            crate::warn_on!(live[0].nr_clean.get() != 0);
            crate::warn_on!(live[0].nr_dirty.get() != 0);
            crate::warn_on!(live[1].nr_clean.get() != 0);
            crate::warn_on!(live[1].nr_dirty.get() != 0);
            crate::warn_on!(bc.lock.nr_freeable.get() != 0);
            crate::warn_on!(bc.writes_in_flight.load(Relaxed) != 0);
            crate::warn_on!(bc.write_ios_in_flight.load(Relaxed) != 0);
            crate::warn_on!(bc.nr_unwritten.load(Relaxed) != 0);
        }

        drop(core::mem::take(&mut bc.roots.lock().roots_extra));
    }
}
