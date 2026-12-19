// SPDX-License-Identifier: GPL-2.0

use core::ptr::NonNull;
use core::sync::atomic::Ordering::Relaxed;
use crate::btree::bbpos::Blbpos;
use crate::btree::bkey::{bkey_val_to_text, BkeySC};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, TransAttempt};
use crate::btree::journal_overlay::peek_max;
use crate::btree::key_cache::{key_buf, LockedEntry, BkeyCachedFlag,
    BkeyCached, BkeyCachedKey};
use crate::btree::path::{NodePtr, PathIdx, Paths};
use crate::btree::trans::BtreeTrans;
use crate::util::errno::Errno;
use crate::data_structures::cuckoo::Entry;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::Level;
use crate::locking::six::{SixHold, SixLockType::SIX_LOCK_read};
use crate::prt;

impl BtreeTrans<'_> {
    fn btree_path_cached_set(&self, paths: &mut Paths<'_>, idx: PathIdx, ck: &BkeyCached, held: SixHold<'_>) {
        paths[idx].put_level(Level::LEAF, &ck.c, held);
        paths[idx].lock_taken(Level::LEAF);
    }

    /// @ck's key buffer - an entry reused, with a smaller one - replaced with one
    /// of @key_u64s. Cold, as C's unlikely().
    #[cold]
    #[inline(never)]
    fn key_cache_key_grow(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, ck_path: PathIdx,
                          ck: &mut LockedEntry<'_>, key_u64s: usize) -> Result<(), BchError>
    {
        let fs = self.fs();

        let new_k = match t.allocate_dropping_locks_in(paths, || {
            key_buf(key_u64s).ok_or(BchError::from(Errcode::ENOMEM_btree_key_cache_fill))
        }) {
            Ok(new_k) => new_k,
            Err(e) if e.matches(Errno::ENOMEM) => {
                crate::ratelimit!(fs.log()).err(crate::message!(
                    "error allocating memory for key cache key, btree {} u64s {}",
                    paths[ck_path].btree_id(), key_u64s));
                return fs.throw(Errcode::ENOMEM_btree_key_cache_fill);
            }
            Err(e) => return Err(e),
        };

        ck.contents_mut().k = Some(new_k);
        Ok(())
    }

    /// Whether it made one: false if it raced with another fill. Not inlined:
    /// its allocations and table insert would sit in btree_key_cache_fill()'s
    /// frame under the peek, which can read a node.
    #[inline(never)]
    fn btree_key_cache_create(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, path: PathIdx,
                              ck_path: PathIdx, k: BkeySC<'_>) -> Result<bool, BchError>
    {
        let fs = self.fs();
        let bc = &fs.btree.key_cache;
        let (btree, pos) = { let p = &paths[ck_path]; (p.btree_id(), p.pos) };

        /* Slack for varint::decode_fast(), which reads up to 7 bytes past the end: */
        let key_u64s = usize::from(k.k.u64s) + 1;

        /*
         * Allocate some extra space so that the transaction commit path is less
         * likely to have to reallocate, since that requires a transaction
         * restart:
         */
        let key_u64s = (key_u64s * 3 / 2).min(256).next_power_of_two();

        let srcu;
        let mut ck = match self.bkey_cached_alloc(t, paths, btree, key_u64s)? {
            Some(got) => got,
            None => {
                srcu = fs.btree.trans.barrier.read_lock();
                match bc.bkey_cached_reuse(&srcu) {
                    Some(got) => got,
                    None => {
                        crate::ratelimit!(fs.log()).err(crate::message!(
                            "error allocating memory for key cache item, btree {btree}"));
                        return fs.throw(Errcode::ENOMEM_btree_key_cache_create);
                    }
                }
            }
        };
        /*
         * Either way, ck is returned with intent+write held: bkey_cached_alloc
         * claims them via try_claim for reclaimed entries and trylocks the fresh
         * lock for newly allocated entries; bkey_cached_reuse takes them via
         * bkey_cached_lock_for_evict.
         */

        ck.c.level.set(0);
        ck.c.btree_id.set(btree.0 as u8);
        ck.key.set(BkeyCachedKey { btree_id: btree.0, pos: pos.into() });
        // never dirty: eviction, which freed or reuses it, leaves dirty ones be
        ck.flags.set(BkeyCachedFlag::accessed, true);
        ck.flags.set(BkeyCachedFlag::immediate_flush, false);

        let ret = self.btree_key_cache_insert(t, paths, path, ck_path, &mut ck, k, key_u64s);

        if let Ok(true) = ret {
            bc.nr_keys.fetch_add(1, Relaxed);
            let (ck, held) = ck.into_parts();
            let intent = held.downgrade();

            let lock_want = paths[ck_path].lock_want_six(Level::LEAF);
            let held = if lock_want == SIX_LOCK_read { intent.downgrade() } else { intent };
            self.btree_path_cached_set(paths, ck_path, ck, held);
            return Ok(true);
        }

        ck.ck.node().listed.unlist();
        bc.bkey_cached_free(self, ck);

        ret
    }

    /// @ck, a new entry, given @k - grown to @key_u64s first, if it has less
    /// room - and inserted in the table under @path's node's write lock:
    /// whether it went in, false if another fill raced it. Out of line: its
    /// values would be spilled in btree_key_cache_create()'s frame, under the
    /// allocation that calls.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn btree_key_cache_insert(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, path: PathIdx, ck_path: PathIdx,
                              ck: &mut LockedEntry<'_>, k: BkeySC<'_>, key_u64s: usize) -> Result<bool, BchError>
    {
        let fs = self.fs();
        let bc = &fs.btree.key_cache;

        if key_u64s > ck.contents().key_room() {
            self.key_cache_key_grow(t, paths, ck_path, ck, key_u64s)?;
        }

        t.allocate_dropping_locks_in(paths, || bc.bkey_cached_keys_add(ck))?;
        /* not grown, it may still fit - or an eviction makes room, below */
        match t.allocate_dropping_locks_in(paths, || {
            bc.table.make_room().map_err(|_| BchError::from(Errcode::ENOMEM_btree_key_cache_insert))
        }) {
            Err(e) if e.matches(Errcode::ENOMEM_btree_key_cache_insert) => {}
            r => r?,
        }

        ck.contents_mut().set_key(k);

        let key = ck.key.get();
        let level = paths[path].level().expect("a key cache fill's btree path, at its node");
        loop {
            self.node_lock_write(paths, path, level)?;
            let ret = bc.table.try_insert_new(unsafe { Entry::new(NonNull::from(&**ck)) });
            self.node_unlock_write(paths, path, level);

            match ret {
                Ok(inserted) => return Ok(inserted),
                Err(grow) => t.drop_locks_do_in(paths, |_| {
                    if grow().is_ok() || bc.evict_for(self, &key) {
                        Ok(())
                    } else {
                        Err(fs.err(Errcode::ENOMEM_btree_key_cache_insert))
                    }
                })?,
            }
        }
    }

    /// Whether the path has its entry: false if another fill raced it in.
    #[inline(never)]
    fn btree_key_cache_fill(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, ck_path: PathIdx,
                            flags: BtreeIterFlags) -> Result<bool, BchError>
    {
        /* traverse unlocked it, or ended in a restart: the new entry's hold is ck's till it's set */
        ebug_assert!(!paths[ck_path].locked(Level::LEAF));

        if flags.contains(BtreeIterFlags::CACHED_NOFILL) {
            paths[ck_path].set_node(Level::LEAF, NodePtr::null());
            return Ok(true);
        }

        let fs = self.fs();
        let (btree, pos) = { let p = &paths[ck_path]; (p.btree_id(), p.pos) };

        let mut iter = BtreeIter::init_in(self, paths, btree, pos,
                                          BtreeIterFlags::INTENT |
                                          BtreeIterFlags::NOFILTER_WHITEOUTS |
                                          BtreeIterFlags::KEY_CACHE_FILL |
                                          BtreeIterFlags::CACHED_NOFILL, 0);
        iter.clear_flags(BtreeIterFlags::WITH_JOURNAL);
        let ret = (|| {
            let (iter_ref, mut k) = iter.peek_with(t, paths, |iter, t, paths| iter.peek_slot_in(t, paths))?
                .expect("a slot always has a key");

            let mut needs_immediate_flush = k.k.key_type().is_deleted();

            if let Some(jk) = t.journal_keys() {
                let mut idx = 0;
                if let Some(j_k) = peek_max(jk, Blbpos { btree, level: 0, pos }, pos, &mut idx) {
                    k = BkeySC::from(j_k);
                    needs_immediate_flush |= k.k.key_type().is_deleted();
                }
            }

            /* Recheck after btree lookup, before allocating: */
            let created = self.btree_key_cache_find(btree, pos).is_none();
            if created {
                if !self.btree_key_cache_create(t, paths, iter_ref.path, ck_path, k)? {
                    return Ok(false);
                }

                if needs_immediate_flush {
                    paths[ck_path].locked_key_cached().expect("a key cache entry, just created")
                        .flags.set(BkeyCachedFlag::immediate_flush, true);
                }

                fs.event_inc_trace(events::btree_key_cache_fill, |out| {
                    prt!(out, "{}\n", self.fn_name());
                    bkey_val_to_text(out, Some(fs), k);
                });
            }

            /* We're not likely to need this iterator again: */
            iter.set_dontneed_in(paths);
            Ok(created)
        })();
        iter.exit_in(paths);
        ret
    }

    /// Whether it found one.
    #[inline]
    fn btree_path_traverse_cached_fast(&self, paths: &mut Paths<'_>, idx: PathIdx) -> Result<bool, BchError> {
        loop {
            let (btree, pos) = (paths[idx].btree_id(), paths[idx].pos);
            let Some(ck) = self.btree_key_cache_find(btree, pos) else { return Ok(false) };

            ebug_assert!(ck.c.cached);

            let lock_want = paths[idx].lock_want_six(Level::LEAF);

            let held = self.node_lock(paths, idx, &ck.c, Level::LEAF, lock_want)?;

            if ck.key.get() != (BkeyCachedKey { btree_id: btree.0, pos: pos.into() }) {
                drop(held);
                continue;
            }

            if !ck.accessed() {
                ck.flags.set(BkeyCachedFlag::accessed, true);
            }

            self.btree_path_cached_set(paths, idx, ck, held);
            return Ok(true);
        }
    }

    pub(crate) fn btree_path_traverse_cached(&self, t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: PathIdx,
                                             flags: BtreeIterFlags) -> Result<(), BchError>
    {
        ebug_assert!(paths[idx].level() == Some(Level::LEAF));

        let ret = loop {
            match self.btree_path_traverse_cached_fast(paths, idx) {
                Ok(true)  => break Ok(()),
                Ok(false) => match self.btree_key_cache_fill(t, paths, idx, flags) {
                    Ok(true)  => break Ok(()),
                    Ok(false) => continue,
                    Err(e)    => break Err(e),
                },
                Err(e)    => break Err(e),
            }
        };

        match ret {
            Err(e) if !e.matches(Errcode::transaction_restart) => {
                self.node_unlock(paths, idx, Level::LEAF);
                paths[idx].set_node(Level::LEAF, NodePtr::err(e));
            }
            Ok(()) if !flags.contains(BtreeIterFlags::CACHED_NOFILL) => {
                assert!(paths[idx].locked(Level::LEAF), "a cached path traversed with no lock");
            }
            _ => {}
        }

        ret
    }
}
