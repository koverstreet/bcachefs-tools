// SPDX-License-Identifier: GPL-2.0

//! TransAttempt: an attempt at a transaction, which btree work is done in.
//!
//! A transaction (BtreeTrans, owned by a TransGuard) runs as attempts, each
//! from one begin() to the next. The loops - lockrestart_do(), here, and
//! what's built on it in for_each.rs: commit_do(), the walks - begin an
//! attempt and run a step in it, and begin again if the step returns a
//! restart. Everything a step does -
//! peeking keys, queueing updates, allocating transaction memory, committing -
//! takes the &TransAttempt it runs in, and a restart is an error like any
//! other, returned to the loop.
//!
//! In this file:
//!  - TransAttempt, and TransRef: what an iterator is made from - the
//!    transaction, begun first, or an attempt.
//!  - The attempt's operations: commits; work that runs loops of its own
//!    inside the attempt (nested(), close(), close_continue(),
//!    restarts_handled()); dropping the locks to block (drop_locks_do(),
//!    allocate_dropping_locks()); transaction memory, and keys made in it;
//!    btree node helpers.
//!  - TransBkey: a key in transaction memory, in a buffer C hands over, or in
//!    any room, edited in place - what changes a key's size.
//!  - Watermark and CommitOpts: a commit's watermark and flags.
//!
//! An attempt is the transaction viewed - a &TransAttempt is a &BtreeTrans -
//! and its state is the transaction's, which has one current attempt: the
//! restart count it began at, whether it's live, whether a scope nested in it
//! ended it. A scope - a loop's AttemptScope, or the write buffer flush's -
//! ends the current attempt when it closes; closing one nested in a live
//! attempt ends that one too, which must then finish with a restart - its
//! next relock or commit returns one - or go on by restarts_handled().
//!
//! What an attempt hands out - memory, keys, iterator positions - is good
//! until the transaction next begins. A begin inside an attempt ends it: the
//! attempt must then finish with a restart, nothing borrowed from it used
//! again. That's checked only at runtime, by verify_not_restarted() and an
//! ended attempt's checks.

pub use crate::alloc::foreground::Watermark;

use core::alloc::Layout;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::NonNull;
use crate::alloc::{buckets::FsUsageBase, capacity::DiskReserved, disk_groups_format::TargetEncoded};
use crate::btree::bkey::*;
use sum_refinements::{Form, Payload, Retype};
use crate::btree::cache::btree_ptr_hash_val;
use crate::btree::commit::CommitJournal;
use crate::btree::interior::{increase_depth, node_rewrite};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeNodeIter, BtreeNodeRef, CommitFlags};
use crate::btree::journal_overlay::JournalKeys;
use crate::btree::node::insert::KeyInsert;
use crate::btree::node::iter::KeyIter;
use crate::btree::node::BtreeWriteType;
use crate::btree::path::Paths;
use crate::btree::trans::{BTREE_TRANS_MEM_MAX, BtreeTrans, TransAlloc, TransBox, TransGuard};
use crate::os::time::{Coarse, Deadline};
use crate::btree::update::UpdateKey;
use crate::util::thin::ThinMut;
use crate::btree::write::{node_write_trans, BtreeWriteFlags};
use crate::btree::write_buffer::FlushKey;
use crate::util::errno::Errno;
use crate::data::{keylist::key_set_val_u64s, write::WriteFlags};
use crate::data_structures::dst_room::{DstInit, DstRoom};
use crate::errcode::{BchError, Errcode};
use crate::format::{BKEY_U64s, BTREE_MAX_DEPTH, Bkey, BkeyType, Bpos, Btree, Deleted, Val};
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::os::kernel::unlikely;
use crate::util::alloc::{flags, Box};
use crate::util::futex::EventCount;
use crate::util::vstructs::{ArmRef, List, ListEnd, Measure, SelfSized, State, Unsized, Validated, WalkState};
use crate::util::{Printbuf, ToText};
use cstruct_macros::MaybeZeroable;

#[repr(transparent)]
pub struct TransAttempt<'t> {
    trans: BtreeTrans<'t>,
}

impl<'t> TransAttempt<'t> {
    fn end(&self) {
        self.trans.set_attempt_live(false);
    }

    /// This attempt ended, and the next begun: for a driver that holds one
    /// attempt across more than one try.
    pub(in crate::btree) fn next(&self) {
        self.trans.begin();
    }

    /// An ended attempt hands nothing out: its locks and memory are gone, or
    /// the work it ended for's.
    fn check_live(&self) {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            crate::warn_once!(!self.trans.attempt_live(), self.trans.fs(), "{}: an attempt used after it ended",
                              self.trans.fn_name());
        }
    }
}

pub(in crate::btree) struct AttemptScope<'a, 't> {
    trans:      &'a BtreeTrans<'t>,
    outer_live: bool,
}

impl<'a, 't> AttemptScope<'a, 't> {
    fn open(trans: &'a BtreeTrans<'t>) -> Self {
        // scopes open are nested calls: a handful
        invariant!(trans.attempt_scopes() < u8::MAX);
        trans.set_attempt_scopes(trans.attempt_scopes() + 1);
        AttemptScope { trans, outer_live: trans.attempt_live() }
    }
}

impl Drop for AttemptScope<'_, '_> {
    fn drop(&mut self) {
        let trans = self.trans;
        invariant!(trans.attempt_scopes() != 0);
        trans.set_attempt_scopes(trans.attempt_scopes() - 1);
        trans.set_attempt_live(false);
        trans.set_attempt_ended_nested(self.outer_live);
    }
}

/// What an iterator is made from. An iterator can't be made with the
/// transaction unlocked or in a restart: made from the transaction, it's begun
/// first if it's either; from an attempt, it's the attempt's. @'t bounds the
/// iterator by the transaction it points into.
///
/// XXX: a &BtreeTrans may be an attempt's t.trans(), and then that begin is a
/// nested one - warned of at runtime, with an attempt live, not prevented.
pub trait TransRef<'t> {
    fn trans(&self) -> &'t BtreeTrans<'t>;
}

fn begin_if_unusable(trans: &BtreeTrans<'_>) {
    crate::warn_once!(trans.attempt_live(), trans.fs(),
                      "{}: an iterator made from the transaction inside an attempt, not from the attempt",
                      trans.fn_name());

    if trans.restarted().is_some() || !trans.locked() {
        trans.begin().end();
    }
}

impl<'i, 'f> TransRef<'i> for &'i BtreeTrans<'f> {
    fn trans(&self) -> &'i BtreeTrans<'i> {
        begin_if_unusable(self);
        self
    }
}

impl<'i, 'f> TransRef<'i> for &'i TransGuard<'f> {
    fn trans(&self) -> &'i BtreeTrans<'i> {
        begin_if_unusable(self);
        self
    }
}

impl<'a, 't> TransRef<'a> for &'a TransAttempt<'t> {
    fn trans(&self) -> &'a BtreeTrans<'a> {
        self.check_live();
        &self.trans
    }
}

/// Exempts begin() from the dropped-updates warning while it lives; restores
/// the previous value when dropped, so exemptions nest.
struct TransMayDropUpdates<'a, 't> {
    trans: &'a BtreeTrans<'t>,
    old:   bool,
}

impl<'a, 't> TransMayDropUpdates<'a, 't> {
    fn new(trans: &'a BtreeTrans<'t>) -> Self {
        let old = trans.begin_may_drop_updates();
        trans.set_begin_may_drop_updates(true);
        TransMayDropUpdates { trans, old }
    }
}

impl Drop for TransMayDropUpdates<'_, '_> {
    fn drop(&mut self) {
        self.trans.set_begin_may_drop_updates(self.old);
    }
}

impl<'t> BtreeTrans<'t> {
    pub fn lockrestart_do<T, F>(&self, mut f: F) -> Result<T, BchError>
    where
        F: FnMut(&TransAttempt<'t>) -> Result<T, BchError>
    {
        let _scope = AttemptScope::open(self);
        loop {
            let t = self.begin();

            match f(t) {
                Err(e) if e.is_restart() => continue,
                Err(e) => {
                    self.attempt_failed(&mut self.paths());
                    return Err(e);
                }
                Ok(v) => {
                    t.verify_not_restarted();
                    return Ok(v);
                }
            }
        }
    }

    /// lockrestart_do(), for the btree code's own loops: each attempt begun, and @f
    /// run, under the caller's borrow of the path table - @f lends it to whatever
    /// public code it runs.
    pub(in crate::btree) fn lockrestart_do_in<T, F>(&self, paths: &mut Paths<'_>, mut f: F)
        -> Result<T, BchError>
    where
        F: FnMut(&TransAttempt<'t>, &mut Paths<'_>) -> Result<T, BchError>
    {
        let _scope = AttemptScope::open(self);
        loop {
            let t = self.begin_in(paths);

            match f(t, paths) {
                Err(e) if e.is_restart() => continue,
                Err(e) => {
                    self.attempt_failed(paths);
                    return Err(e);
                }
                Ok(v) => {
                    t.verify_not_restarted();
                    return Ok(v);
                }
            }
        }
    }

    /// An attempt that returned an error, not a restart: what it queued was
    /// never committed, and its caller is told the work didn't happen. Its
    /// updates go now - the next begin warns of any left, as an attempt that
    /// succeeded without committing them.
    fn attempt_failed(&self, paths: &mut Paths<'_>) {
        self.reset_updates(paths);
    }
}

/// Beginning an attempt is this file's: BtreeTrans::begin_raw() takes one of
/// these, which nothing outside it can make.
pub(in crate::btree) struct AttemptKey(());

impl<'f> BtreeTrans<'f> {
    fn as_attempt(&self) -> &TransAttempt<'f> {
        unsafe { &*core::ptr::from_ref(self).cast::<TransAttempt<'f>>() }
    }

    fn begin(&self) -> &TransAttempt<'f> {
        self.begin_in(&mut self.paths())
    }

    /// The next attempt: a restarted transaction's paths traversed again in
    /// it, and a restart while they are is a restart like any other - that
    /// attempt dropped, and another begun.
    #[inline(always)]
    fn begin_in(&self, paths: &mut Paths<'_>) -> &TransAttempt<'f> {
        let mut traversed = false;
        loop {
            let restarted = self.restarted().is_some();
            self.attempt_restart_count.set(self.begin_raw(paths, AttemptKey(())));
            self.set_attempt_live(true);
            self.set_attempt_ended_nested(false);
            if !restarted {
                break;
            }

            traversed = true;
            match self.path_traverse_all(self.as_attempt(), paths) {
                Err(e) if e.is_restart() && e != Errcode::transaction_restart_in_traverse_all.into() => {}
                _ => {
                    self.clear_notrace_relock_fail();
                    break;
                }
            }
        }

        if traversed {
            self.btree_cache_cannibalize_unlock();
        }
        self.mark_locked(false);
        self.verify_not_unlocked_or_in_restart();
        self.as_attempt()
    }

    /// begin(), for the write buffer flush, which keeps an attempt across keys
    /// while it holds a leaf write locked, and begins again only once it's let
    /// go: its key is its own.
    #[inline(always)]
    pub(in crate::btree) fn begin_flush(&self, _: FlushKey) -> (AttemptScope<'_, 'f>, &TransAttempt<'f>) {
        (AttemptScope::open(self), self.begin())
    }

    // use consuming version whenever possible
    /// A pending restart that won't be retried, ended, so the transaction can
    /// be put.
    #[inline(always)]
    pub(crate) fn abandon_restart(&self) {
        self.begin().end();
    }
}

impl TransGuard<'_> {
    /// Put, with a pending restart that won't be retried.
    #[inline(always)]
    pub(crate) fn abandon_restart(self) {
        BtreeTrans::abandon_restart(&self);
    }
}

/// A key to update with, ours to edit while the attempt runs: in an
/// allocation of its own in the attempt's memory, grown there - or any key
/// where it is, from_cursor(), KeyInPlace: queued, or in its buffer, never
/// moved - what won't fit is NoRoom. What changes its size is its: @C holds it, a room of its own or a
/// List's entry, and its length is the key's. Typed, its value is a whole
/// @V; untyped, any key.
pub struct TransBkey<'a, 't, V: ?Sized = AnyVal, C = Box<DstRoom<BkeyI>, TransAlloc<'a, 't>>> {
    cursor: C,
    t:    PhantomData<&'a mut TransAttempt<'t>>,
    v:    PhantomData<*const V>,
}

/// A key where it is, not to be moved: an update's, queued, a List's entry,
/// a trigger's stand-in - grown only within the room it has.
pub type KeyInPlace<'a> = &'a mut DstRoom<BkeyI>;

/// A key that won't fit, in its buffer or a key's u8 of u64s: a room's.
pub use crate::data_structures::dst_room::NoRoom;

impl<'t> TransAttempt<'t> {
    pub fn raw(&self) -> *mut BtreeTrans<'_> {
        self.check_live();
        self.trans.raw()
    }

    pub(crate) fn fs(&self) -> &'t Fs {
        self.trans.fs()
    }

    /// The journal keys, till replay's done: the transaction's ref -
    /// journal_replay_not_finished - holds them, and only begin, which ends
    /// the attempt, lets it go.
    pub(crate) fn journal_keys(&self) -> Option<&JournalKeys> {
        unlikely(self.trans.journal_replay_not_finished()).then(|| unsafe { self.fs().journal_keys_held() })
    }

    /// What the commit in progress changes usage by, as its triggers
    /// accounted it.
    pub fn fs_usage_delta(&self) -> FsUsageBase {
        self.trans.fs_usage_delta.get()
    }

    pub fn fs_usage_delta_add(&self, d: FsUsageBase) {
        self.trans.fs_usage_delta_add(d)
    }

    pub fn verify_not_restarted(&self) {
        if self.trans.attempt_live() || self.trans.attempt_ended_nested() {
            self.trans.verify_not_restarted(self.trans.attempt_restart_count.get());
        }
    }

    /// The restarts since the attempt began were a callee's, handled inside it
    /// - a read's own retries, under a data move - and this attempt goes on.
    pub fn restarts_handled(&self) {
        self.trans.attempt_restart_count.set(self.trans.restart_count());
        if self.trans.attempt_ended_nested() {
            self.trans.set_attempt_ended_nested(false);
            self.trans.set_attempt_live(true);
        }
    }

    /// The transaction's owner, for work an ended attempt runs loops in: lent,
    /// not owned - the guard it came from puts it.
    fn lend_owner(&self) -> ManuallyDrop<TransGuard<'t>> {
        ManuallyDrop::new(unsafe { TransGuard::from_raw(self.trans.raw()) })
    }

    /// Ended - by close(), close_continue() or owner_and_restart(): the loop
    /// running it must begin anew.
    pub fn is_spent(&self) -> bool {
        !self.trans.attempt_live()
    }

    /// For what a step does to the transaction itself - a nested loop - which
    /// ends this attempt. A write buffer flush is the owner's: close().
    pub fn trans(&self) -> &BtreeTrans<'t> {
        self.check_live();
        &self.trans
    }

    pub fn unlock(&self) {
        self.trans.unlock()
    }

    pub fn unlock_long(&self) {
        self.trans.unlock_long()
    }

    pub fn wait_until<T>(&self, ev: &EventCount, cond: impl FnMut() -> Option<T>) -> T {
        self.trans.wait_until(ev, cond)
    }

    pub fn wait_until_deadline<T>(&self, ev: &EventCount, cond: impl FnMut() -> Option<T>,
                                  deadline: Option<Deadline<Coarse>>) -> Option<T> {
        self.trans.wait_until_deadline(ev, cond, deadline)
    }

    #[inline(always)]
    fn ok_if_live(&self, what: &str) -> Result<(), BchError> {
        if self.trans.attempt_live() { Ok(()) } else { Err(self.ended_error(what)) }
    }

    #[cold]
    #[inline(never)]
    fn ended_error(&self, what: &str) -> BchError {
        if self.trans.attempt_ended_nested() {
            return self.trans.restart(Errcode::transaction_restart_nested);
        }
        self.trans.restarted().unwrap_or_else(|| panic!("{what} in an attempt that ended"))
    }

    #[inline(always)]
    pub fn relock(&self) -> Result<(), BchError> {
        self.ok_if_live("relock")?;
        self.trans.relock()
    }

    pub fn commit_count(&self) -> u32 {
        self.trans.commit_count()
    }

    pub fn journal_res_seq(&self) -> u64 {
        self.trans.journal_res_seq()
    }

    pub fn fn_name(&self) -> &str {
        self.trans.fn_name()
    }

    pub fn reserve_extra_journal_u64s(&self, u64s: u32) {
        self.trans.reserve_extra_journal_u64s(u64s)
    }

    /// Whether anything is queued for the next commit: key updates, journal
    /// entries or accounting.
    pub fn has_updates(&self) -> bool {
        self.trans.has_updates()
    }

    // ── The attempt's operations ─────────────────────────────────────────

    pub fn commit(
        &self,
        disk_res: Option<&DiskReserved>,
        flags:    impl Into<CommitOpts>,
    ) -> Result<(), BchError> {
        self.ok_if_live("commit")?;
        self.trans.commit_trans(self, disk_res, Default::default(), flags.into(), false, |_| ())
    }

    /// commit(), then @committed handed the updates as committed - their keys
    /// as their triggers left them - before they're reset: for what has to
    /// follow an update's key past its commit.
    pub(crate) fn commit_then<R>(
        &self,
        disk_res:  Option<&DiskReserved>,
        flags:     impl Into<CommitOpts>,
        committed: impl FnOnce(&Paths<'_>) -> R,
    ) -> Result<R, BchError> {
        self.ok_if_live("commit")?;
        self.trans.commit_trans(self, disk_res, Default::default(), flags.into(), false, committed)
    }

    /// commit(), its journal entry handed to @journal's flush and pin.
    pub(crate) fn commit_journal(
        &self,
        disk_res: Option<&DiskReserved>,
        journal:  CommitJournal<'_, '_>,
        flags:    impl Into<CommitOpts>,
    ) -> Result<(), BchError> {
        self.ok_if_live("commit")?;
        self.trans.commit_trans(self, disk_res, journal, flags.into(), false, |_| ())
    }

    /// Commit what's queued, if anything - and having committed, return
    /// transaction_restart_commit, so the caller's loop re-runs against the
    /// committed state.
    pub fn commit_lazy(&self, disk_res: Option<&DiskReserved>, flags: impl Into<CommitOpts>)
        -> Result<(), BchError>
    {
        if !self.has_updates() {
            return Ok(());
        }

        self.trans.commit_trans(self, disk_res, Default::default(), flags.into(), true, |_| ())
    }

    /// End this attempt for @f, work that runs loops of its own: commit what's
    /// queued, so @f's first begin drops nothing, run @f, and return the
    /// restart for the caller to return - `return Err(t.close(..))` - or the
    /// commit's or @f's error. Keys peeked in this attempt aren't used after.
    #[must_use]
    pub fn close<F>(&self, flags: impl Into<CommitOpts>, f: F) -> BchError
    where
        F: FnOnce(&TransGuard<'t>) -> Result<(), BchError>,
    {
        if self.has_updates() {
            if let Err(e) = self.commit(None, flags) {
                return e;
            }
        }
        self.end();
        if let Err(e) = f(&self.lend_owner()) {
            return e;
        }
        self.trans.restart(Errcode::transaction_restart_nested)
    }

    /// close(), for a walk's step that @f finishes: what it returns, @f's
    /// result, is the step's - `return t.close_continue(..)` - and the walk
    /// goes on to its next key in an attempt of its own, not this one again.
    #[must_use]
    pub fn close_continue<T, F>(&self, flags: impl Into<CommitOpts>, f: F) -> Result<T, BchError>
    where
        F: FnOnce(&TransGuard<'t>) -> Result<T, BchError>,
    {
        if self.has_updates() {
            self.commit(None, flags)?;
        }
        self.end();
        f(&self.lend_owner())
    }

    /// End this attempt for @f, work that runs loops of its own, lending it the
    /// transaction's owner - which the loops take: the restart for the caller
    /// to return - `return Err(t.owner_and_restart(..))` - or @f's error.
    /// Nothing may be queued: @f's first begin would drop it.
    #[must_use]
    pub fn owner_and_restart<F>(&self, f: F) -> BchError
    where
        F: FnOnce(&TransGuard<'t>) -> Result<(), BchError>,
    {
        assert!(!self.has_updates(), "owner_and_restart() with updates queued: @f's begin would drop them");
        self.end();

        if let Err(e) = f(&self.lend_owner()) {
            return e;
        }
        self.trans.restart(Errcode::transaction_restart_nested)
    }

    /// Commit only once the transaction's memory is getting full: for a key
    /// whose repairs are bounded only by something like snapshot count. A
    /// commit here restarts, and the re-drive has less to queue, so it
    /// converges.
    pub fn commit_lazy_if_full(&self, flags: impl Into<CommitOpts>) -> Result<(), BchError> {
        // disk_accounting_mod allocations grow by powers of 2; max / 2 is too
        // small of a limit to avoid hitting ENOMEMs
        if self.trans.mem_top_bytes() < BTREE_TRANS_MEM_MAX as usize / 4 {
            return Ok(());
        }
        self.commit_lazy(None, flags)
    }

    /// The transaction has to know: it's marked restarted and its restart_count
    /// bumped, which begin() and verify_not_restarted() go by.
    #[track_caller]
    pub fn restart(&self, error: Errcode) -> BchError {
        self.trans.restart(error)
    }

    /// Drop the btree locks for @f - to block, sleep, do IO - and take them
    /// back: relock_or_nested(). @f's error is returned with the locks still
    /// dropped. A key peeked before is good after only if this succeeds, and
    /// not inside @f at all; nothing checks either.
    pub fn drop_locks_do<T>(&self, f: impl FnOnce() -> Result<T, BchError>) -> Result<T, BchError> {
        self.unlock();
        let v = f()?;
        self.relock_or_nested()?;
        Ok(v)
    }

    /// drop_locks_do(), for the btree code's own: under the caller's borrow of
    /// the path table, passed to @f.
    pub(in crate::btree) fn drop_locks_do_in<T>(&self, paths: &mut Paths<'_>,
                                                f: impl FnOnce(&mut Paths<'_>) -> Result<T, BchError>)
        -> Result<T, BchError>
    {
        self.trans.unlock_from(paths, crate::ret_ip!());
        let v = f(paths)?;
        self.relock_or_nested_in(paths)?;
        Ok(v)
    }

    /// Retake the locks after what dropped them: a restart if they changed
    /// hands, or transaction_restart_nested, not relocked, if what dropped
    /// them ran attempts of its own.
    #[inline(always)]
    pub fn relock_or_nested(&self) -> Result<(), BchError> {
        if self.ran_attempts() {
            return Err(BchError::from(Errcode::transaction_restart_nested));
        }
        self.relock()
    }

    #[inline(always)]
    pub(in crate::btree) fn relock_or_nested_in(&self, paths: &mut Paths<'_>) -> Result<(), BchError> {
        if self.ran_attempts() {
            return Err(BchError::from(Errcode::transaction_restart_nested));
        }
        self.trans.relock_from(paths)
    }

    #[inline(always)]
    fn ran_attempts(&self) -> bool {
        !self.trans.attempt_live() || self.trans.restart_count() != self.trans.attempt_restart_count.get()
    }

    /// What @alloc makes: tried in a NORECLAIM scope with the locks held, and
    /// on ENOMEM again with them dropped. @alloc names its ENOMEM, thrown if
    /// the second try fails too; any other error is returned as is.
    pub fn allocate_dropping_locks<T>(&self, alloc: impl FnMut() -> Result<T, BchError>)
        -> Result<T, BchError>
    {
        self.allocate_dropping(&mut (), alloc, |()| self.unlock(), |()| self.relock_or_nested())
    }

    pub(in crate::btree) fn allocate_dropping_locks_in<T>(&self, paths: &mut Paths<'_>,
                                                          alloc: impl FnMut() -> Result<T, BchError>)
        -> Result<T, BchError>
    {
        self.allocate_dropping(paths, alloc, |paths| self.trans.unlock_from(paths, crate::ret_ip!()),
                               |paths| self.relock_or_nested_in(paths))
    }

    /// allocate_dropping_locks(), for what can take a while to get - megabytes:
    /// the second try lets go of SRCU too, unlock_long().
    pub fn allocate_dropping_locks_big<T>(&self, alloc: impl FnMut() -> Result<T, BchError>)
        -> Result<T, BchError>
    {
        self.allocate_dropping(&mut (), alloc, |()| self.trans.unlock_long(), |()| self.relock_or_nested())
    }

    /// @locks is what @unlock and @relock work through: the caller's borrow of
    /// the path table, or nothing, for ones that borrow it themselves - only
    /// once the first try fails.
    fn allocate_dropping<T, L>(&self, locks: &mut L, mut alloc: impl FnMut() -> Result<T, BchError>,
                               unlock: impl FnOnce(&mut L), relock: impl FnOnce(&mut L) -> Result<(), BchError>)
        -> Result<T, BchError>
    {
        let first = {
            let _nowait = MemallocFlags::for_gfp(flags::NOWAIT | flags::NOWARN);
            alloc()
        };
        match first {
            Err(e) if e.matches(Errno::ENOMEM) => {}
            r => return r,
        }
        unlock(locks);
        let v = alloc();
        relock(locks)?;
        v.map_err(|e| if e.matches(Errno::ENOMEM) { self.fs().err(e) } else { e })
    }

    /// allocate_dropping_locks(), the locks left dropped if it took the
    /// blocking try: for a caller that relocks once, after more of them.
    pub fn allocate_dropping_locks_norelock<T>(&self, mut alloc: impl FnMut() -> Result<T, BchError>)
        -> Result<T, BchError>
    {
        let first = {
            let _nowait = MemallocFlags::for_gfp(flags::NOWAIT | flags::NOWARN);
            alloc()
        };
        match first {
            Err(e) if e.matches(Errno::ENOMEM) => {}
            r => return r,
        }
        self.unlock();
        alloc()
    }

    /// Run @f in this attempt, retried on restart. If anything restarted, this
    /// attempt is over - its locks and queued updates gone - and once @f
    /// succeeds the caller gets transaction_restart_nested, for its loop to
    /// begin again. The dropped-updates warning is off while @f runs.
    ///
    /// XXX: nothing stops the caller using a key it peeked before a retry.
    pub fn nested<T, F>(&self, mut f: F) -> Result<T, BchError>
    where
        F: FnMut(&TransAttempt<'t>) -> Result<T, BchError>,
    {
        let trans = &self.trans;
        let orig_restart_count = trans.restart_count.get();
        let _may_drop = TransMayDropUpdates::new(trans);

        loop {
            match f(self) {
                Ok(v) => {
                    self.verify_not_restarted();

                    if trans.restart_count.get() != orig_restart_count {
                        return Err(Errcode::transaction_restart_nested.into());
                    }
                    return Ok(v);
                }
                Err(e) if e.is_restart() => {
                    trans.begin();
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Whether @p is in memory this attempt has allocated: a key read back
    /// from an update queued in it, rather than from a btree node.
    pub fn in_mem(&self, p: *const u8) -> bool {
        self.trans.mem_contains(p)
    }

    /// @init's T, in this attempt's memory - or the restart that grows it. Its
    /// memory's freed as the transaction next begins.
    pub fn alloc<T>(&self, init: impl ::pin_init::Init<T>) -> Result<TransBox<'_, 't, T>, BchError> {
        const { assert!(align_of::<T>() <= align_of::<u64>(), "transaction memory is u64 aligned") };

        TransBox::init_in(init, self.allocator()).map_err(|_| self.mem_restart(Layout::new::<T>()))
    }

    /// @len Us, zeroed, in this attempt's memory: alloc()'s, of a slice.
    pub fn alloc_slice<U: ::pin_init::Zeroable>(&self, len: usize) -> Result<TransBox<'_, 't, [U]>, BchError> {
        const { assert!(align_of::<U>() <= align_of::<u64>(), "transaction memory is u64 aligned") };

        let layout = Layout::array::<U>(len).map_err(|_| self.fs().err(Errcode::ENOMEM_trans_kmalloc))?;
        TransBox::try_zeroed_slice_in(len, self.allocator()).map_err(|_| self.mem_restart(layout))
    }

    pub(crate) fn allocator(&self) -> TransAlloc<'_, 't> {
        self.check_live();
        TransAlloc(&self.trans)
    }

    /// @layout didn't fit: the transaction restarted, to grow its memory.
    #[inline(never)]
    pub(crate) fn mem_restart(&self, layout: Layout) -> BchError {
        self.trans.kmalloc_grow(layout.size().next_multiple_of(size_of::<u64>()), crate::ret_ip!())
    }

    /// A room of @u64s of this attempt's memory, holding a deleted key.
    pub fn bkey_alloc(&self, u64s: u32) -> Result<TransBkey<'_, 't>, BchError> {
        let k = BkeyI::new(POS_MIN, Deleted::default());
        Ok(TransBkey { cursor: Box::with_capacity_in(k, u64s as usize * size_of::<u64>(), self.allocator())?,
                       t: PhantomData, v: PhantomData })
    }

    /// A copy of @k - any form of key, of any type - as any key's.
    pub fn bkey_copy(&self, k: impl BkeyV<Holds: ValidatedVal>) -> Result<TransBkey<'_, 't>, BchError> {
        TransBkey::new_in(k.as_sc(), self.allocator())
    }

    /// @k, copied as it is, of the type it's read as: any key, or a type an
    /// exact copy of is whole - a plain type, not a grown one, whose older
    /// values bkey_make_mut_noupdate() grows.
    pub fn bkey_reassemble<V: MutBkey<Mut = V> + ValidatedVal + ?Sized>(&self, k: BkeySC<'_, V>)
        -> Result<TransBkey<'_, 't, V>, BchError>
    {
        let dst = TransBkey::new_in(k, self.allocator())?;

        debug_assert!(dst.buf_u64s() as usize * size_of::<u64>() >= V::MIN_BYTES);
        Ok(unsafe { dst.cast() })
    }

    /// The key @init makes, of its type, in this attempt's memory - or the
    /// restart that grows it: in a room as long as @init says.
    pub fn alloc_dst<V, I>(&self, init: KeyInit<V, I>) -> Result<ThinMut<'_, BkeyI<V>>, BchError>
    where
        V: ?Sized + ValTag + Unsized,
        I: DstInit<V>,
        BkeyI<V>: SelfSized + Unsized,
    {
        let room = TransBox::<DstRoom<BkeyI<V>>>::new_in(init, self.allocator())?;
        Ok(ThinMut::from(&mut **TransBox::leak(room)))
    }

    /// A copy of @k, as long as it was, its room grown to @min_bytes: what a
    /// callee is expected to grow it to.
    pub fn bkey_reassemble_room<V: MutBkey<Mut = V> + ValidatedVal + ?Sized>(&self, k: BkeySC<'_, V>,
                                                                             min_bytes: usize)
        -> Result<TransBkey<'_, 't, V>, BchError>
    {
        self.reassemble_room(k, min_bytes)
    }

    /// bkey_reassemble_room(), of any V: the copy as long as @k, read as @k
    /// is - the caller makes it what it's read as after.
    fn reassemble_room<V: ?Sized + ValidatedVal>(&self, k: BkeySC<'_, V>, min_bytes: usize)
        -> Result<TransBkey<'_, 't, V>, BchError>
    {
        let dst: TransBkey<'_, 't> = TransBkey { cursor: Box::with_capacity_in(k, min_bytes, self.allocator())?,
                                                 t: PhantomData, v: PhantomData };
        Ok(unsafe { dst.cast::<V>() })
    }

    /// @k as a mutable copy, for an update, with at least @min_bytes: past
    /// @k's own value, zeroes, which is what those fields read as, and the key
    /// covers them, so writes there go in with the commit.
    pub(crate) fn make_mut_noupdate<V: ?Sized + ValidatedVal>(&self, k: BkeySC<'_, V>, min_bytes: usize)
        -> Result<TransBkey<'_, 't, V>, BchError>
    {
        let mut dst = self.reassemble_room(k, min_bytes)?;
        dst.k_mut().u64s = dst.buf_u64s() as u8;
        Ok(dst)
    }

    /// @k as a mutable copy, not yet an update: of the type @k is read as -
    /// any key's, as it is, or a typed key's, grown to all of its value
    /// (MutBkey).
    pub fn bkey_make_mut_noupdate<V: MutBkey + ValidatedVal + ?Sized>(&self, k: BkeySC<'_, V>)
        -> Result<TransBkey<'_, 't, V::Mut>, BchError>
    {
        let k = self.make_mut_noupdate(k, V::MIN_BYTES)?;
        Ok(unsafe { k.cast() })
    }

    /// The value of the @K at @pos in @btree, zero padded:
    /// ENOENT_bkey_type_mismatch if it isn't one.
    pub fn bkey_get_val<K: BkeyWhole>(&self, btree: Btree, pos: Bpos, flags: BtreeIterFlags)
        -> Result<K, BchError>
    {
        let mut iter = BtreeIter::new(self, btree, pos, flags);
        let k = iter.peek_slot_typed::<K>(self)?;
        Ok(K::val_copy_pad(k).expect("peek_slot_typed() checked the type"))
    }

    /// bkey_get_val(), the whole key.
    pub fn bkey_get_key<K: BkeyWhole>(&self, btree: Btree, pos: Bpos, flags: BtreeIterFlags)
        -> Result<BkeyI<K>, BchError>
    {
        let mut iter = BtreeIter::new(self, btree, pos, flags);
        let k = iter.peek_slot_typed::<K>(self)?;
        Ok(BkeyI::from_key(k).expect("peek_slot_typed() checked the type"))
    }

    pub fn btree_increase_depth<'a>(&'a self, iter: &BtreeIter<'a>) -> Result<(), BchError> {
        let trans = self.trans();
        increase_depth(self, &mut trans.paths(), iter.path, CommitOpts::new())
    }

    /// @key put in the node at @level of @btree that its position is in, as
    /// it is - a deleted key takes out what's there - and the node left dirty:
    /// no interior update, nothing journalled, the nodes below left alone.
    /// Damage for check_topology to find: kvdb's set -L and copy -L. Keys
    /// injected before the node's written share a bset.
    ///
    /// # Safety
    /// Nothing checks @key against its node's range or its neighbours': the
    /// btree is left however @key breaks it, for fsck to repair. Only for a
    /// filesystem being damaged on purpose.
    ///
    /// The caller writes the node, with btree_node_write_at(): with no
    /// journal pin, going read-only doesn't.
    pub unsafe fn btree_node_inject_key(&self, btree: Btree, level: u32, mut key: TransBkey<'_, 't>)
        -> Result<(), BchError>
    {
        let trans = self.trans();
        let fs = self.fs();

        let key_pos = Bpos::from(key.k().p);
        let mut iter = BtreeNodeIter::new(self, btree, key_pos, level + 1, level, BtreeIterFlags::INTENT);
        if iter.peek(self)?.is_none() {
            return Err(fs.err(Errcode::no_btree_node_shallow));
        }

        let idx = iter.raw.path;
        let mut paths = trans.paths();
        let lvl = paths[idx].level().expect("a node peeked, its path at it");

        trans.node_lock_write_prep(self, &mut paths.paths_and_updates(), idx, lvl)?;

        let pos = paths[idx].pos;
        let ins = {
            let mut b = paths[idx].locked_btree_node_mut(lvl).expect("a node to inject into, write locked");

            if usize::from(key.k().u64s) > b.keys_u64s_remaining(b.contents()) {
                None
            } else {
                let mut node_iter = KeyIter::default();
                node_iter.init(fs, &b.keys(b.contents()), &key_pos);

                let ins = trans.bset_insert_key(&mut b, &mut node_iter, &pos, key.as_mut());

                b.last_set_mut().bset_mut().add_journal_seq(fs.journal.lock.seq_ondisk.get());

                fs.btree_node_set_dirty(b.node());
                Some(ins)
            }
        };

        let Some(ins) = ins else {
            trans.node_unlock_write(&mut paths, idx, lvl);
            return Err(fs.err(Errcode::btree_insert_btree_node_full));
        };

        if let Some(ins) = ins.filter(KeyInsert::needs_fix) {
            trans.node_iter_fix(&mut paths, idx, lvl, ins, None);
        }
        trans.node_unlock_write(&mut paths, idx, lvl);
        Ok(())
    }

    /// The node at @level of @btree that @pos is in written, if it's dirty:
    /// btree_node_inject_key()'s, once its keys are in.
    pub fn btree_node_write_at(&self, btree: Btree, level: u32, pos: Bpos) -> Result<(), BchError> {
        let trans = self.trans();

        let mut iter = BtreeNodeIter::new(self, btree, pos, level + 1, level, BtreeIterFlags::INTENT);
        if iter.peek(self)?.is_none() {
            return Err(self.fs().err(Errcode::no_btree_node_shallow));
        }

        let idx = iter.raw.path;
        let mut paths = trans.paths();
        let level = paths[idx].level().expect("a node peeked, its path at it");
        node_write_trans(trans, &mut paths, idx, level, BtreeWriteType::interior, BtreeWriteFlags::empty());
        Ok(())
    }

    /// @node, which @iter is at, rewritten.
    pub(crate) fn btree_node_rewrite<'a>(
        &'a self,
        iter:        &mut BtreeIter<'a>,
        node:        BtreeNodeRef,
        target:      TargetEncoded,
        flags:       impl Into<CommitOpts>,
        write_flags: WriteFlags,
    ) -> Result<(), BchError> {
        let trans = self.trans();
        node_rewrite(self, &mut trans.paths(), iter, node, target, flags.into(), write_flags)
    }

    /// The node @pos's pointer at @level of @btree points to, rewritten.
    pub fn btree_node_rewrite_pos(
        &self,
        btree:       Btree,
        level:       u32,
        pos:         Bpos,
        target:      TargetEncoded,
        flags:       impl Into<CommitOpts>,
        write_flags: WriteFlags,
    ) -> Result<(), BchError> {
        assert!(level > 0, "btree_node_rewrite_pos() of a leaf");
        let mut node_iter = BtreeNodeIter::new(self, btree, pos, level + 1, level - 1, BtreeIterFlags::empty());
        let b = node_iter.peek_ref(self)?.expect("the node a btree node pointer points to");
        self.btree_node_rewrite(node_iter.iter(), b, target, flags, write_flags)
    }

    /// The node @k points to, at @level of @btree, rewritten - if @k is still
    /// its pointer; ENOENT if the node's been replaced since.
    pub fn btree_node_rewrite_key<V: ?Sized + BkeyVal>(&self, btree: Btree, level: u32, k: BkeySC<'_, V>,
                                                       flags: impl Into<CommitOpts>) -> Result<(), BchError> {
        let mut node_iter = BtreeNodeIter::new(self, btree, k.k.p.into(), BTREE_MAX_DEPTH, level, BtreeIterFlags::empty());
        let b = node_iter.peek(self)?
            .filter(|l| btree_ptr_hash_val(l.key()) == btree_ptr_hash_val(k))
            .map(|l| BtreeNodeRef::from(l.node()));
        match b {
            Some(b) => self.btree_node_rewrite(node_iter.iter(), b, TargetEncoded::NONE, flags, WriteFlags::empty()),
            None    => self.fs().throw(Errcode::ENOENT_btree_node_rewrite_key),
        }
    }
}

impl<'a, 't> TransBkey<'a, 't> {
    /// The key @init makes, in a room of @alloc's - the attempt's memory -
    /// as long as it is, grown there as it's edited: or the restart that
    /// grows the memory.
    pub fn new_in(init: impl DstInit<BkeyI>, alloc: TransAlloc<'a, 't>) -> Result<Self, BchError> {
        let cursor = Box::new_in(init, alloc)?;
        Ok(TransBkey { cursor, t: PhantomData, v: PhantomData })
    }
}

impl<'a, 't, V: ?Sized> TransBkey<'a, 't, V> {
    /// The key where it is, for the rest of the attempt: its room given up,
    /// for an update to queue - which holds it there.
    pub(crate) fn leak(self) -> TransBkey<'a, 't, V, KeyInPlace<'a>> {
        TransBkey { cursor: Box::leak(self.cursor), t: PhantomData, v: PhantomData }
    }
}

impl<'a, 't, V: ?Sized, C: KeyCursor> TransBkey<'a, 't, V, C> {
    /// Where the key is, and its room, in u64s - for an update to queue.
    pub(crate) fn as_raw(&mut self) -> (NonNull<BkeyI<Val>>, u32) {
        let u64s = self.buf_u64s();
        (NonNull::from(self.cursor.room_mut()).cast(), u64s)
    }

    pub fn as_mut_ptr(&mut self) -> *mut BkeyI<Val> {
        core::ptr::from_mut(self.cursor.room_mut()).cast()
    }

    /// The entry @init makes put in at byte @at of its key's List @list, the
    /// key as much longer: Cursor::insert_at()'s.
    pub fn insert_at<E, End, M>(&mut self, list: impl FnOnce(&mut BkeyI) -> &mut List<E, Validated, End>, at: usize,
                                m: M, init: impl DstInit<E>) -> Result<(), C::Err>
    where
        E: Unsized + ?Sized,
        Validated: WalkState<E>,
        End: ListEnd<E>,
        M: Measure<E> + Clone,
    {
        self.cursor.insert_at(list, at, m, init)
    }

    /// The entry at byte @at of its key's List @list taken out, the key as
    /// much shorter: Cursor::remove_at()'s.
    pub fn remove_at<E, End, M>(&mut self, list: impl FnOnce(&mut BkeyI) -> &mut List<E, Validated, End>, at: usize,
                                m: M)
    where
        E: ?Sized,
        Validated: WalkState<E>,
        End: ListEnd<E>,
        M: Measure<E>,
    {
        self.cursor.remove_at(list, at, m)
    }

    pub fn as_ptr(&self) -> *const BkeyI<Val> {
        core::ptr::from_ref(self.cursor.room()).cast()
    }

    /// Its room, in u64s: what it may grow to.
    pub fn buf_u64s(&self) -> u32 {
        (self.cursor.room().capacity() / size_of::<u64>()) as u32
    }

    /// The key as a @W's, unchecked: whole_unchecked(), arm(), for a @W that
    /// may be any key's.
    ///
    /// # Safety
    /// As whole_unchecked()'s, for a @W that's a BkeyWhole.
    pub(crate) unsafe fn cast<W: ?Sized>(self) -> TransBkey<'a, 't, W, C> {
        TransBkey { cursor: self.cursor, t: PhantomData, v: PhantomData }
    }

    /// The key, borrowed from this handle: to arm, or edit, where the caller
    /// keeps the key.
    pub fn reborrow(&mut self) -> TransBkey<'_, 't, V, C::Reborrow<'_>> {
        TransBkey { cursor: self.cursor.reborrow(), t: PhantomData, v: PhantomData }
    }

    pub fn k(&self) -> &Bkey {
        &self.cursor.room().k
    }

    pub fn k_mut(&mut self) -> &mut Bkey {
        &mut self.cursor.room_mut().k
    }

    /// Make it a deletion - KEY_TYPE_deleted, no value - in place, wherever
    /// it's queued. It's no longer a @V, so it's consumed.
    pub fn set_deleted(mut self) {
        let k = self.k_mut();
        k.set_key_type(BkeyType::deleted);
        k.u64s  = BKEY_U64s as u8;
    }
}

/// A key of a family - any key's, or a family's - is as long as its header
/// says, within its buffer. Not a typed whole one's: that's read as all of its
/// value, whatever its u64s.
impl<'a, 't, F: 'static, S: State, C: KeyCursor> TransBkey<'a, 't, FamilyVal<F, S>, C> {
    /// Its value made @val_u64s long, within its buffer: as its room's.
    pub fn set_val_u64s(&mut self, val_u64s: usize) -> Result<(), C::Err> {
        key_set_val_u64s(&mut self.cursor, val_u64s)
    }
}

impl<'a, 't, V: BkeyWhole, C: KeyCursor> TransBkey<'a, 't, V, C> {
    /// The key, as a @V's: all of its value there, as the typed constructors
    /// make it.
    pub fn key(&self) -> &BkeyI<V> {
        unsafe { &*self.as_ptr().cast() }
    }

    /// key(), to edit.
    pub fn key_mut(&mut self) -> &mut BkeyI<V> {
        unsafe { &mut *self.as_mut_ptr().cast() }
    }

    pub fn v(&self) -> &V {
        &self.key().v
    }

    pub fn v_mut(&mut self) -> &mut V {
        &mut self.key_mut().v
    }
}

impl<'a, 't, C: KeyCursor> TransBkey<'a, 't, AnyVal, C> {
    /// @cursor's key: one outside the attempt's memory - a trigger's stand-in
    /// for the side of an update that has none, a keylist's, a copy's - to
    /// edit where it is.
    pub(crate) fn from_cursor(cursor: C) -> Self {
        TransBkey { cursor, t: PhantomData, v: PhantomData }
    }

    /// Where it holds its key: any key's, so any key may be built there.
    pub fn cursor_mut(&mut self) -> &mut C {
        &mut self.cursor
    }
}

impl<'a, 't, C: KeyCursor> TransBkey<'a, 't, AnyVal, C> {
    /// The key replaced by the one @init makes: Cursor::set()'s.
    pub fn set(&mut self, init: impl DstInit<BkeyI>) -> Result<(), C::Err> {
        self.cursor.set(init)
    }

    /// The key as a @V's, whole, unchecked.
    ///
    /// # Safety
    /// It's of @V's type, and the buffer holds a whole BkeyI<@V>.
    pub(crate) unsafe fn whole_unchecked<V: BkeyWhole>(self) -> TransBkey<'a, 't, V, C> {
        debug_assert!(self.is::<V>());
        debug_assert!(self.buf_u64s() as usize * size_of::<u64>() >= size_of::<BkeyI<V>>());
        unsafe { self.cast() }
    }
}

impl<'a, 't> TransBkey<'a, 't, AnyVal, KeyInPlace<'a>> {
    /// A key C has with room past its own u64s - @buf_u64s long, for what
    /// grows it: in @t's memory, or a trigger's update's.
    ///
    /// # Safety
    /// @ptr is a key valid and the caller's to edit while @t's attempt runs,
    /// and @buf_u64s u64s there are its.
    pub(crate) unsafe fn from_raw_room(_t: &TransAttempt<'_>, ptr: *mut BkeyI<Val>, buf_u64s: u32) -> Self {
        let room = unsafe { DstRoom::from_raw_mut(ptr.cast(), buf_u64s as usize * size_of::<u64>()) };
        TransBkey { cursor: room, t: PhantomData, v: PhantomData }
    }
}

impl<'a, 't, V: ?Sized + ValidatedVal, C: KeyCursor> TransBkey<'a, 't, V, C> {
    /// Any key's, as it's queued: validated, as AsRef<BkeyI> reads it.
    pub fn into_any(self) -> TransBkey<'a, 't, AnyVal, C> {
        TransBkey { cursor: self.cursor, t: PhantomData, v: PhantomData }
    }
}

/// Its key, and its room: what a trigger may grow it into.
impl<'a, V: ?Sized + ValidatedVal> From<TransBkey<'a, '_, V, KeyInPlace<'a>>> for UpdateKey<'a> {
    fn from(k: TransBkey<'a, '_, V, KeyInPlace<'a>>) -> Self {
        let buf_u64s = k.buf_u64s();
        let room = k.into_any().cursor;
        UpdateKey { k: ThinMut::from(&mut **room), buf_u64s }
    }
}

impl<'a, V: ?Sized + ValidatedVal> From<TransBkey<'a, '_, V>> for UpdateKey<'a> {
    fn from(k: TransBkey<'a, '_, V>) -> Self {
        UpdateKey::from(k.leak())
    }
}

// A key in transaction memory, as a form of key like the others: types.rs'
// key_form!, and its value in place, in its room's memory.

impl<'a, V: ?Sized + BkeyVal, W: ?Sized + BkeyVal + ArmRef> Payload<'a, W> for TransBkey<'a, '_, V> {
    type Ref = &'a mut W;

    unsafe fn into_payload(self) -> &'a mut W {
        unsafe { self.leak().into_payload() }
    }
}

impl<'a, V: ?Sized + BkeyVal, W: ?Sized + BkeyVal + ArmRef> Payload<'a, W> for TransBkey<'a, '_, V, KeyInPlace<'a>> {
    type Ref = &'a mut W;

    unsafe fn into_payload(self) -> &'a mut W {
        let room = self.cursor;
        unsafe { Retype::<W>::retype(BkeyS::from(&mut **room)) }.into_v_mut()
    }
}

impl<V: ?Sized + BkeyVal + 'static, C: KeyCursor> BkeyV for TransBkey<'_, '_, V, C> {
    fn as_sc(&self) -> BkeySC<'_, V> {
        BkeySC::from(self)
    }
}

impl<V: ?Sized + BkeyVal + 'static, C: KeyCursor> BkeyVMut for TransBkey<'_, '_, V, C> {
    fn as_s(&mut self) -> BkeyS<'_, V> {
        BkeyS::from(self)
    }
}

/// The key, done with editing, to read for as long as the attempt's memory is
/// there.
impl<'a, V: ?Sized + BkeyVal> From<TransBkey<'a, '_, V>> for BkeySC<'a, V> {
    fn from(k: TransBkey<'a, '_, V>) -> Self {
        BkeySC::from(k.leak())
    }
}

impl<'a, V: ?Sized + BkeyVal> From<TransBkey<'a, '_, V, KeyInPlace<'a>>> for BkeySC<'a, V> {
    fn from(k: TransBkey<'a, '_, V, KeyInPlace<'a>>) -> Self {
        let room = k.cursor;
        let key: &'a BkeyI = room;
        unsafe { Retype::<V>::retype(BkeySC::from(key)) }
    }
}

/// The key, to read, keeping its type.
impl<'k, V: ?Sized + BkeyVal, C: KeyCursor> From<&'k TransBkey<'_, '_, V, C>> for BkeySC<'k, V> {
    fn from(k: &'k TransBkey<'_, '_, V, C>) -> Self {
        unsafe { Retype::<V>::retype(BkeySC::from(&**k.cursor.room())) }
    }
}

/// The key, to edit, keeping its type.
impl<'k, V: ?Sized + BkeyVal, C: KeyCursor> From<&'k mut TransBkey<'_, '_, V, C>> for BkeyS<'k, V> {
    fn from(k: &'k mut TransBkey<'_, '_, V, C>) -> Self {
        unsafe { Retype::<V>::retype(BkeyS::from(&mut **k.cursor.room_mut())) }
    }
}

/// The key, all of it, as long as its u64s say - a validated key's, as
/// BkeyI's AsRef. Its length is its u64s when it's taken: one that changes
/// them - grows the key, in its buffer - takes it again after.
impl<V: ?Sized + ValidatedVal, C: KeyCursor> AsRef<BkeyI> for TransBkey<'_, '_, V, C> {
    fn as_ref(&self) -> &BkeyI {
        self.cursor.room()
    }
}

impl<V: ?Sized + ValidatedVal, C: KeyCursor> AsMut<BkeyI> for TransBkey<'_, '_, V, C> {
    fn as_mut(&mut self) -> &mut BkeyI {
        self.cursor.room_mut()
    }
}

/// A commit's Watermark and CommitFlags. The commits take
/// `impl Into<CommitOpts>`, so CommitFlags alone do: a CommitOpts is only
/// needed for a watermark.
#[derive(Clone, Copy, MaybeZeroable)]
pub struct CommitOpts {
    pub watermark: Watermark,
    pub flags:     CommitFlags,
}

impl CommitOpts {
    /// The lowest watermark, stripe, as C's 0 was, and no flags.
    pub const fn new() -> Self {
        CommitOpts { watermark: Watermark::stripe, flags: CommitFlags::empty() }
    }

    pub const fn flags(self, flags: CommitFlags) -> Self {
        CommitOpts { flags: self.flags.union(flags), ..self }
    }

    pub const fn watermark(self, w: Watermark) -> Self {
        CommitOpts { watermark: w, ..self }
    }

    /// A btree update's watermark: copygc's becomes btree_copygc, and below
    /// btree, btree - btree_update_set_watermark_hipri().
    pub fn watermark_hipri(self) -> Self {
        let w = match self.watermark {
            Watermark::copygc            => Watermark::btree_copygc,
            w if w < Watermark::btree    => Watermark::btree,
            w                            => w,
        };
        self.watermark(w)
    }
}

impl Default for CommitOpts {
    fn default() -> Self {
        Self::new()
    }
}

impl From<CommitFlags> for CommitOpts {
    fn from(flags: CommitFlags) -> Self {
        CommitOpts::new().flags(flags)
    }
}

impl ToText for CommitOpts {
    fn to_text(&self, out: &mut Printbuf) {
        crate::prt!(out, "watermark={}", self.watermark);
        if !self.flags.is_empty() {
            crate::prt!(out, " {}", self.flags);
        }
    }
}

