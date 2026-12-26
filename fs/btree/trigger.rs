// SPDX-License-Identifier: GPL-2.0

use core::ptr::NonNull;

use crate::alloc::buckets::trigger_snapshot_nr_keys;
use crate::btree::bbpos::Blbpos;
use crate::btree::bkey::{bkey_to_text, AnyVal, BKEY_U64S, BkeyI, BkeyOps, BkeySC};
use crate::btree::check_allocations::{GcPhase, GcPos};
use crate::btree::iter::{KeyInPlace, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::btree::journal_overlay;
use crate::btree::path::Paths;
use crate::btree::update::{peek_slot_exact, BtreeInsertEntry};
use crate::data_structures::dst_room::DstRoomIn;
use crate::errcode::BchError;
use crate::format::{Bkey, BkeyType, BkeyType_arms, Bpos, Btree, Deleted};
use crate::prt;
use crate::util::{vstructs::Align8, Printbuf};

/// What a key type's trigger is called with. @new is mutable: an atomic
/// trigger can edit the key going in, in place.
///
/// XXX: TriggerOp ought to be generic over its key type V, @new a V::Mut -
/// grown to MutBkey::MIN_BYTES before any trigger runs, as
/// bkey_make_mut_noupdate()'s copy is, the fields an older value lacks
/// zeroed - so a trigger only ever edits fields in place. Today one can grow the key:
/// get_mutable_new() moves the queued update to a bigger buffer
/// mid-commit, and refuses in the atomic phase. That isn't necessarily safe,
/// and a trigger shouldn't have to.
pub struct TriggerOp<'a, 't> {
    pub btree: Btree,
    pub level: u32,
    pub old:   BkeySC<'a>,
    /// The key going in, and its room.
    pub new:   TransBkey<'a, 't, AnyVal, KeyInPlace<'a>>,
    pub flags: UpdateTriggerFlags,
}

impl<'a, 't> TriggerOp<'a, 't> {
    /// @old overwritten by @new, at @level of @btree.
    pub(crate) fn new(btree: Btree, level: u32, old: BkeySC<'a>, new: TransBkey<'a, 't, AnyVal, KeyInPlace<'a>>,
                      flags: UpdateTriggerFlags) -> Self {
        TriggerOp { btree, level, old, new, flags }
    }

    /// @new with room for @needed_u64s, to edit: in place, if it has the
    /// room. An insert's.
    pub fn new_with_room(&mut self, t: &TransAttempt<'_>, needed_u64s: u32)
        -> Result<TransBkey<'_, 't, AnyVal, KeyInPlace<'_>>, BchError>
    {
        assert!(self.flags.contains(UpdateTriggerFlags::INSERT), "growing the key of a trigger that isn't an insert's");

        if needed_u64s > self.new.buf_u64s() {
            self.grow(t, needed_u64s)?;
        }
        Ok(self.new.reborrow())
    }

    /// The queued update moved to a buffer with @needed_u64s of room,
    /// and @new repointed there. Not in the
    /// atomic phase.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, t: &TransAttempt<'_>, needed_u64s: u32) -> Result<(), BchError> {
        assert!(!self.flags.contains(UpdateTriggerFlags::ATOMIC), "growing a trigger's key in the atomic phase");

        let k = t.update_grow(self.btree, self.level, self.new.k().p.into(), needed_u64s)?;
        // SAFETY: the update's key now, @needed_u64s long, the trigger's to
        // edit while the attempt runs
        self.new = unsafe { TransBkey::from_raw_room(t, k, needed_u64s) };
        Ok(())
    }

    /// Run @f on the key going out, as an overwrite, then on the key coming
    /// in, as an insert - each that isn't a deletion: as C's
    /// trigger_run_overwrite_then_insert().
    pub fn run_overwrite_then_insert<F>(&self, mut f: F) -> Result<(), BchError>
    where
        F: FnMut(BkeySC<'_>, UpdateTriggerFlags) -> Result<(), BchError>,
    {
        if !self.old.k.key_type().is_deleted() {
            f(self.old, self.flags - UpdateTriggerFlags::INSERT)?;
        }
        if !self.new.k().key_type().is_deleted() {
            f(BkeySC::from(&self.new), self.flags - UpdateTriggerFlags::OVERWRITE)?;
        }
        Ok(())
    }
}

macro_rules! key_triggers {
    ($(($name:ident, $nr:literal, $ty:ty)),* $(,)?) => {
        const TRIGGERS: [Option<BkeyType>; BkeyType::NR as usize] = {
            let mut t = [None; BkeyType::NR as usize];
            $(t[$nr] = <$ty as BkeyOps>::TRIGGER;)*
            t
        };

        const _: () = {
            let mut i = 0;
            while i < TRIGGERS.len() {
                if let Some(ty) = TRIGGERS[i] {
                    assert!(matches!(TRIGGERS[ty.0 as usize], Some(own) if own.0 == ty.0),
                            "a TRIGGER naming a type whose TRIGGER isn't itself");
                }
                i += 1;
            }
        };

        fn type_trigger(k: BkeySC<'_>) -> Option<BkeyType> {
            TRIGGERS.get(usize::from(k.k.type_)).copied().flatten()
        }

        fn run_trigger(t: &TransAttempt<'_>, trigger: Option<BkeyType>, op: &mut TriggerOp<'_, '_>)
            -> Result<(), BchError>
        {
            match trigger {
                $(Some(BkeyType::$name) => <$ty as BkeyOps>::trigger(t, op),)*
                _ => Ok(()),
            }
        }
    };
}
BkeyType_arms!(key_triggers);

/// @op's key's trigger - the old key's type's, the new key's if it's a
/// deletion - then its snapshot's count of keys.
pub(crate) fn key_trigger(t: &TransAttempt<'_>, op: &mut TriggerOp<'_, '_>) -> Result<(), BchError> {
    let trigger = match op.old.k.key_type().is_deleted() {
        true  => type_trigger(BkeySC::from(&op.new)),
        false => type_trigger(op.old),
    };
    run_trigger(t, trigger, op)?;

    /*
     * Gate matches the trans-commit dispatch: only snapshotted btrees get
     * per-snapshot key counts. Snapshot-field btrees (reconcile_pending)
     * carry a snapshot in their bpos but must not be counted.
     */
    if op.btree.has_snapshots() {
        trigger_snapshot_nr_keys(t, op)?;
    }
    Ok(())
}

/// verify_update_old_key(): @i's old key is the one at its position - the
/// btree's, or before replay's done, the journal's. Debug builds only.
pub(crate) fn verify_update_old_key(t: &TransAttempt<'_>, paths: &Paths<'_>, i: &BtreeInsertEntry) {
    if !cfg!(CONFIG_BCACHEFS_DEBUG) || i.bits.key_cache_flushing() {
        return;
    }

    let mut u = Bkey::new();
    let mut v = peek_slot_exact(&paths[i.path], &mut u);
    let mut k = &u;

    if let Some(jk) = t.journal_keys() {
        let at = Blbpos { btree: i.bits.btree_id(), level: i.bits.level().into(), pos: i.key().k.p.into() };
        if let Some(j) = journal_overlay::peek_slot(jk, at) {
            k = &j.k;
            v = NonNull::from(&j.v).cast();
        }
    }

    // when updating btree ptrs, mem_ptr may change underneath us, unlocked
    if !k.fields_eq(&i.old_k) || v != i.old_v {
        let mut out = Printbuf::new();
        prt!(&mut out, "updated cached old key doesn't match\ncached: ");
        bkey_to_text(&mut out, &i.old_k);
        prt!(&mut out, " {:p}\nreal:   ", i.old_v);
        bkey_to_text(&mut out, k);
        prt!(&mut out, " {:p}", v);
        panic!("{out}");
    }
}

/// @i's update, as its triggers take it: @old_k is the entry's old key, copied
/// out - a trigger can queue updates, and move the entry.
///
/// # Safety
/// @i is queued: its key is the triggers' to edit while the commit runs, and
/// its old value stays where it is while @t is borrowed.
unsafe fn update_op<'a, 't>(t: &'a TransAttempt<'t>, i: &BtreeInsertEntry, old_k: &'a Bkey,
                            flags: UpdateTriggerFlags) -> TriggerOp<'a, 't> {
    TriggerOp {
        btree: i.bits.btree_id(),
        level: i.bits.level().into(),
        old:   unsafe { BkeySC::from_parts(old_k, i.old_v) },
        new:   unsafe { TransBkey::from_raw_room(t, i.key_ptr(), i.key_buf_u64s()) },
        flags,
    }
}

/// A deletion at @p: an op's new key, where it has none.
pub(crate) fn deleted_room(p: Bpos) -> DstRoomIn<BkeyI, [Align8; BKEY_U64S]> {
    let mut room = DstRoomIn::<BkeyI, [Align8; BKEY_U64S]>::default();
    room.k.p = p.into();
    room
}

/// @k's transactional triggers for its deletion, at @level in @btree.
pub(crate) fn key_delete_trigger(t: &TransAttempt<'_>, btree: Btree, level: u32, k: &BkeyI)
    -> Result<(), BchError>
{
    let mut deleted = deleted_room(k.k.p.into());
    let mut op = TriggerOp::new(btree, level, BkeySC::from(k), TransBkey::from_cursor(deleted.room_mut()),
                                UpdateTriggerFlags::OVERWRITE | UpdateTriggerFlags::TRANSACTIONAL);
    key_trigger(t, &mut op)
}

/// run_one_mem_trigger(): @i's triggers in the atomic phase, or gc's, with
/// @flags - its snapshot's count of keys first, from its old key to its new,
/// then its key type's trigger, once, with both keys, where the old and new
/// types share one.
fn run_one_mem_trigger(t: &TransAttempt<'_>, paths: &Paths<'_>, i: &BtreeInsertEntry,
                       flags: UpdateTriggerFlags) -> Result<(), BchError>
{
    verify_update_old_key(t, paths, i);

    let p = Bpos::from(i.key().k.p);
    let (no_old, mut no_new) =(BkeyI::<Deleted>::at(p), deleted_room(p));
    let old_k = i.old_k;
    let mut op = unsafe { update_op(t, i, &old_k, flags) };
    let old = op.old;
    let (old_trigger, new_trigger) = (type_trigger(old), type_trigger(BkeySC::from(&op.new)));

    // a net count, old to new: before the split below rewrites @op
    if op.btree.has_snapshots() {
        trigger_snapshot_nr_keys(t, &op)?;
    }

    if old_trigger.is_some() && old_trigger == new_trigger {
        op.flags = flags | UpdateTriggerFlags::INSERT | UpdateTriggerFlags::OVERWRITE;
        return run_trigger(t, old_trigger, &mut op);
    }

    if new_trigger.is_some() {
        op.flags = flags | UpdateTriggerFlags::INSERT;
        op.old   = BkeySC::from(no_old.as_ref());
        run_trigger(t, new_trigger, &mut op)?;
    }

    if old_trigger.is_some() {
        op.flags = flags | UpdateTriggerFlags::OVERWRITE;
        op.old   = old;
        op.new   = TransBkey::from_cursor(no_new.room_mut());
        run_trigger(t, old_trigger, &mut op)?;
    }
    Ok(())
}

/// run_one_trans_trigger(): the next of @i's transactional triggers not run -
/// both at once where the old and new types share one, else the overwrite,
/// then the insert - then its snapshot's count of keys. A trigger can queue
/// more updates, so it's handed copies, and the path table's lent across it.
fn run_one_trans_trigger(t: &TransAttempt<'_>, paths: &mut Paths<'_>, idx: usize) -> Result<(), BchError> {
    verify_update_old_key(t, paths, &paths.updates()[idx]);

    let i = paths.update_mut(idx);
    let mut deleted = deleted_room(i.key().k.p.into());
    let old_k = i.old_k;
    let mut flags = i.flags | UpdateTriggerFlags::TRANSACTIONAL;
    let mut op = unsafe { update_op(t, i, &old_k, flags) };
    let (old_trigger, new_trigger) = (type_trigger(op.old), type_trigger(BkeySC::from(&op.new)));

    let mut trigger = old_trigger;
    if !i.bits.insert_trigger_run() && !i.bits.overwrite_trigger_run() &&
       old_trigger == new_trigger {
        i.bits.set_overwrite_trigger_run(true);
        i.bits.set_insert_trigger_run(true);
        flags |= UpdateTriggerFlags::INSERT | UpdateTriggerFlags::OVERWRITE;
    } else if !i.bits.overwrite_trigger_run() {
        i.bits.set_overwrite_trigger_run(true);
        flags |= UpdateTriggerFlags::OVERWRITE;
        op.new = TransBkey::from_cursor(deleted.room_mut());
    } else if !i.bits.insert_trigger_run() {
        i.bits.set_insert_trigger_run(true);
        flags |= UpdateTriggerFlags::INSERT;
        op.old = BkeySC::from(&*deleted);
        trigger = new_trigger;
    }
    op.flags = flags;

    paths.lend(|| {
        run_trigger(t, trigger, &mut op)?;
        if op.btree.has_snapshots() {
            trigger_snapshot_nr_keys(t, &op)?;
        }
        Ok(())
    })
}

fn trans_triggers_run(i: &BtreeInsertEntry) -> bool {
    i.flags.contains(UpdateTriggerFlags::NORUN) ||
        !i.has_trans_triggers() ||
        (i.bits.insert_trigger_run() && i.bits.overwrite_trigger_run())
}

/// The commit's transactional triggers - its updates', and those of the
/// updates they queue.
#[inline(never)]
pub(crate) fn run_trans_triggers(t: &TransAttempt<'_>, paths: &mut Paths<'_>) -> Result<(), BchError> {
    let mut sort_id_start = 0;

    while sort_id_start < paths.updates().len() {
        let sort_id = paths.updates()[sort_id_start].sort_order;
        let mut idx;

        /*
         * For a given btree, this algorithm runs insert triggers before
         * overwrite triggers: this is so that when extents are being
         * moved (e.g. by FALLOCATE_FL_INSERT_RANGE), we don't drop
         * references before they are re-added.
         *
         * Running triggers will append more updates to the list of
         * updates as we're walking it:
         */
        loop {
            let mut trans_trigger_run = false;

            idx = sort_id_start;
            while idx < paths.updates().len() {
                /*
                 * By index each time, as C's loops do: a trigger queues more,
                 * and a path it allocates can move them all, to a bigger array.
                 */
                let i = &paths.updates()[idx];
                let (sort_order, run) = (i.sort_order, trans_triggers_run(i));
                if sort_order > sort_id {
                    break;
                }

                if sort_order < sort_id {
                    sort_id_start = idx;
                } else if !run {
                    run_one_trans_trigger(t, paths, idx)?;
                    trans_trigger_run = true;
                }
                idx += 1;
            }

            if !trans_trigger_run {
                break;
            }
        }

        sort_id_start = idx;
    }

    if cfg!(CONFIG_BCACHEFS_DEBUG) {
        let updates = paths.updates();
        for (idx, i) in updates.iter().enumerate() {
            assert!(trans_triggers_run(i), "update {idx} of {}: transactional triggers not run", updates.len());
        }
    }
    Ok(())
}

/// The commit's atomic triggers, then gc's, if it's running: those for the
/// updates its walk has passed. In the atomic phase, which has @paths.
pub(crate) fn run_mem_triggers(t: &TransAttempt<'_>, paths: &Paths<'_>) -> Result<(), BchError> {
    for i in paths.updates() {
        let flags = i.flags;

        if i.has_atomic_triggers() && !flags.contains(UpdateTriggerFlags::NORUN) {
            run_one_mem_trigger(t, paths, i, flags | UpdateTriggerFlags::ATOMIC)?;
        }
    }

    if t.fs().gc.phase() != GcPhase::not_running {
        run_gc_triggers(t, paths)?;
    }
    Ok(())
}

#[cold]
fn run_gc_triggers(t: &TransAttempt<'_>, paths: &Paths<'_>) -> Result<(), BchError> {
    let gc = &t.fs().gc;

    for i in paths.updates() {
        let flags = i.flags;

        if i.has_triggers() && !flags.contains(UpdateTriggerFlags::NORUN) &&
           gc.visited(GcPos::in_btree(i.bits.btree_id(), i.bits.level().into(), i.key().k.p.into())) {
            run_one_mem_trigger(t, paths, i, flags | UpdateTriggerFlags::GC)?;
        }
    }
    Ok(())
}
