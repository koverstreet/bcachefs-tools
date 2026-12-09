// SPDX-License-Identifier: GPL-2.0

//! Reconcile scans: work the work btrees can't find - every extent, the
//! metadata, a device's, an inode's, the stripes, the pending extents -
//! requested by option and device changes, and done by the reconcile thread.
//!
//! A requested scan is a cookie: a KEY_TYPE_cookie in BTREE_ID_reconcile_scan,
//! at the scan's cookie_pos(), its value a generation. Requesting bumps it.
//! The thread reads it - a ScanCookie - does the scan, then complete()s it:
//! deletes it only if the generation hasn't moved, so a scan requested again
//! meanwhile, for a change the pass may have missed, is done again.
//!
//! Positions are pos(0, n): fs 0, metadata 1, pending 2, stripes 3, a device
//! 32 + its index, an inode its number, BCACHEFS_ROOT_INO up. Nonzero inodes
//! are reconcile's btree node backpointers. One of 4..31 is a scan type this
//! version doesn't know - a newer one's - and is done as an fs scan, which
//! covers anything narrower: a downgrade loses no scan.

use crate::alloc::{backpointers::{backpointer_get_key, BpScanIter}, capacity::DiskReservation};
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeyI, BkeySC, POS_MIN};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeLevels,
                         CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::btree::trans::TransGuard;
use crate::btree::write_buffer::{WbFlush, WbMaybeFlush};
use crate::data::ec::format::Stripe;
use crate::btree::bbpos::Bbpos;
use crate::data::reconcile::format::{RECONCILE_SCAN_COOKIE_device, RECONCILE_SCAN_COOKIE_fs,
    RECONCILE_SCAN_COOKIE_metadata, RECONCILE_SCAN_COOKIE_pending, RECONCILE_SCAN_COOKIE_stripes};
use crate::data::reconcile::trigger::{PerSnapshotIoOpts, SetNeedsReconcileCtx};
use crate::data::reconcile::work::ReconcileScan;
use crate::data::reflink_format::ReflinkP;
use crate::data_structures::{array_vec::ArrayVec, cuckoo::{Cuckoo, Private}};
use crate::opts::InodeOpts;
use crate::posix::inode_format::BCACHEFS_ROOT_INO;
use crate::data::ec::stripe::WidenCache;
use crate::data::ec::repair::stripe_raise_to;
use crate::data::ptrs::{BkeyVPtrs, Ptrs};
use crate::data::moving::{key_sectors, MovingCtxt};
use crate::data::reconcile::needs_reconcile::update_reconcile_opts;
use crate::errcode::{BchError, Errcode};
use crate::posix::namei::inum_snapshot_to_path;
use crate::fs::Fs;
use crate::posix::inode_opts::get_io_opts;
use crate::debug::trace::events;
use crate::util::{siphash::SipHash13Key, Printbuf};
use crate::{message, SPOS_MAX};
use core::ops::Range;
use crate::format::{Bpos, Btree, Backpointer, BTREE_MAX_DEPTH, Cookie, MetadataVersion};

impl ReconcileScan {
    /// Its cookie's offset in its position: the encoding.
    fn cookie(&self) -> u64 {
        match *self {
            Self::Fs       => RECONCILE_SCAN_COOKIE_fs.into(),
            Self::Metadata => RECONCILE_SCAN_COOKIE_metadata.into(),
            Self::Pending  => RECONCILE_SCAN_COOKIE_pending.into(),
            Self::Stripes  => RECONCILE_SCAN_COOKIE_stripes.into(),
            Self::Device(d) => u64::from(RECONCILE_SCAN_COOKIE_device + d),
            Self::Inum(i)  => i,
        }
    }

    /// Where its cookie is, in BTREE_ID_reconcile_scan.
    pub fn cookie_pos(&self) -> Bpos {
        pos(0, self.cookie())
    }

    /// The scan whose cookie is @cookie - None for a type this version
    /// doesn't know.
    pub fn from_cookie(cookie: u64) -> Option<Self> {
        Some(match cookie {
            v if v >= BCACHEFS_ROOT_INO.into() => Self::Inum(v),
            v if v >= RECONCILE_SCAN_COOKIE_device.into() =>
                Self::Device((v - u64::from(RECONCILE_SCAN_COOKIE_device)) as u32),
            v if v == RECONCILE_SCAN_COOKIE_pending.into()  => Self::Pending,
            v if v == RECONCILE_SCAN_COOKIE_stripes.into()  => Self::Stripes,
            v if v == RECONCILE_SCAN_COOKIE_metadata.into() => Self::Metadata,
            v if v == RECONCILE_SCAN_COOKIE_fs.into()       => Self::Fs,
            _ => return None,
        })
    }

    /// The scan whose cookie is @cookie: one of a type this version doesn't
    /// know, reported, is an fs scan - see the top of the file.
    fn at_cookie(fs: &Fs, cookie: u64) -> Self {
        Self::from_cookie(cookie).unwrap_or_else(|| {
            fs.log().err(message!("unknown reconcile scan cookie {cookie}"));
            Self::Fs
        })
    }

    /// Its type, and which device - by name - or inode - by path, looked up
    /// in a transaction of its own.
    pub fn to_text(&self, out: &mut Printbuf, fs: &Fs) {
        match *self {
            Self::Fs       => write!(out, "fs"),
            Self::Metadata => write!(out, "metadata"),
            Self::Pending  => write!(out, "pending"),
            Self::Stripes  => write!(out, "stripes"),
            Self::Device(d) => {
                write!(out, "device: ");
                fs.member_name_to_text(out, d);
            }
            Self::Inum(i) => {
                write!(out, "inum: ");
                let trans = crate::btree_trans!(fs);
                let _ = trans.lockrestart_do(|t| {
                    let restore = out.state_save();
                    inum_snapshot_to_path(t, i, 0, out).inspect_err(|_| out.state_restore(restore))
                });
            }
        }
    }
}

impl TransAttempt<'_, '_> {
    /// Request @scan: its cookie's generation bumped, queued in the attempt.
    pub fn request_scan(&self, scan: ReconcileScan) -> Result<(), BchError> {
        let p = scan.cookie_pos();
        let mut iter = BtreeIter::new(self, Btree::reconcile_scan, p, BtreeIterFlags::INTENT);
        let k = iter.peek_slot(self)?.expect("a slot");

        let mut n = BkeyI::<Cookie>::at(p);
        n.v.cookie = (cookie_generation(k) + 1).into();
        let n = self.bkey_copy(n.as_ref())?;
        self.update(&iter, n, UpdateTriggerFlags::empty())
    }

    /// Whether @scan is requested: its cookie's there.
    pub fn scan_requested(&self, scan: ReconcileScan) -> Result<bool, BchError> {
        let mut iter = BtreeIter::new(self, Btree::reconcile_scan, scan.cookie_pos(), BtreeIterFlags::empty());
        Ok(iter.peek_slot(self)?.expect("a slot").is::<Cookie>())
    }
}

impl Fs {
    /// Request @scan, committed - and kick reconcile, if @wakeup.
    pub fn request_scan(&self, scan: ReconcileScan, wakeup: bool) -> Result<(), BchError> {
        let trans = crate::btree_trans!(self);
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| t.request_scan(scan))?;
        if wakeup {
            self.reconcile_wakeup();
        }
        Ok(())
    }
}

/// A cookie's generation: 0 for none.
fn cookie_generation(k: BkeySC<'_>) -> u64 {
    k.arm::<Cookie>().map_or(0, |c| c.v().cookie.get())
}

/// A requested scan as the reconcile thread found it: its cookie, at the
/// generation it was then.
#[derive(Clone, Copy)]
pub struct ScanCookie {
    pub scan:   ReconcileScan,
    pos:        Bpos,
    generation: u64,
}

impl ScanCookie {
    /// Cookie key @k's - None for a key that isn't one.
    pub fn from_key(fs: &Fs, k: BkeySC<'_>) -> Option<Self> {
        let generation = k.arm::<Cookie>()?.v().cookie.get();
        Some(ScanCookie { scan: ReconcileScan::at_cookie(fs, k.k.p.offset), pos: k.k.p, generation })
    }

    /// The scan's done: delete its cookie, unless it's been requested again
    /// since - whether it was.
    pub fn complete(self, trans: &TransGuard<'_>) -> Result<bool, BchError> {
        let fs = trans.fs();
        let mut now = 0;
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| {
            let mut iter = BtreeIter::new(t, Btree::reconcile_scan, self.pos, BtreeIterFlags::INTENT);
            now = cookie_generation(iter.peek_slot(t)?.expect("a slot"));
            if now == self.generation {
                t.delete_at(&iter, UpdateTriggerFlags::empty())?;
            }
            Ok(())
        })?;

        let deleted = now == self.generation;
        /* an inum scan's text is its path, looked up in a btree_trans of its own */
        trans.unlock();
        fs.event_inc_trace(events::reconcile_clear_scan, |out| {
            self.scan.to_text(out, fs);
            write!(out, "\nscan started with cookie {} now have {}\n", self.generation, now);
            write!(out, "{}deleting scan cookie\n", if deleted { "" } else { "not " });
        });
        Ok(deleted)
    }
}

// ── Option changes in flight ─────────────────────────────────────────────
//
// An option change brackets itself with requests - pre and post - so writers'
// triggers re-derive their keys' reconcile state as the new option lands. A
// pass that scans while the change is half applied must not complete the
// cookie: on the error path nothing requests it again. So pre registers the
// cookie, then requests it, and the reconcile thread doesn't start a scan
// whose cookie is registered; a pass that started before can't complete it
// either, the request having moved its generation. The registrations are the
// change's, dropped when it's done (OptChange).
//
// One change at a time - each holds opt_change_lock - so they're the cookies
// of that one, OPT_CHANGE_SCANS_MAX at most; one cookie twice, from a
// change that requests it for two options, is two.

/// The most scans one option change requests.
const OPT_CHANGE_SCANS_MAX: usize = 4;

/// The scans the option change in progress has requested, by cookie.
pub type OptChangeScans = ArrayVec<u64, OPT_CHANGE_SCANS_MAX>;

impl Fs {
    /// An option change is about to change what @scan covers: registered,
    /// then requested, so writers re-derive against the new option as it
    /// lands.
    pub fn opt_change_scan_pre(&self, scan: ReconcileScan) -> Result<(), BchError> {
        self.opt_change_lock.assert_held();
        {
            let mut s = self.reconcile.opt_change_scans.lock();
            assert!(!s.is_full(), "an option change requesting more than {OPT_CHANGE_SCANS_MAX} scans");
            s.push(scan.cookie());
        }
        let trans = crate::btree_trans!(self);
        trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| t.request_scan(scan))
    }

    /// The option change has landed: @scan requested again, now against the
    /// new option, and reconcile kicked - even if the request failed. Its
    /// registration is dropped with the change, not here.
    pub fn opt_change_scan_post(&self, scan: ReconcileScan) -> Result<(), BchError> {
        let trans = crate::btree_trans!(self);
        let ret = trans.commit_do(None, CommitFlags::NO_ENOSPC, |t| t.request_scan(scan));
        self.reconcile_wakeup();
        ret
    }

    /// The option change is done, landed or not: OptChange's drop.
    pub fn opt_change_scans_done(&self) {
        self.reconcile.opt_change_scans.lock().clear();
    }

    /// Whether the option change in progress has requested the scan of
    /// @cookie: the reconcile thread doesn't start it.
    pub fn scan_in_flight(&self, cookie: u64) -> bool {
        self.reconcile.opt_change_scans.lock().contains(&cookie)
    }
}

// ── Doing them ───────────────────────────────────────────────────────────
//
// A scan brings each key it covers in line with its options -
// update_reconcile_opts(), which queues the work the key now needs - in an
// attempt per key, committed. It stops (reconcile_scan_stop) if the thread's
// told to or reconcile's been disabled, its cookie left for the next pass to
// start again.
//
// Each scan counts what it saw in the scan stats, and sets their position as
// it goes, for the moving contexts' listing - the pass made them the
// context's.

const NO_ENOSPC: CommitFlags = CommitFlags::NO_ENOSPC;

fn stop(fs: &Fs) -> Result<(), BchError> {
    if fs.reconcile.thread.should_stop() || !fs.reconcile_enabled() {
        return Err(Errcode::reconcile_scan_stop.into());
    }
    Ok(())
}

impl ScanCookie {
    /// Do the scan, then complete it - not a pending scan, which the pass
    /// completes after its pending phases. The sectors it saw, plus one, so a
    /// pass that made work for the next doesn't wait - none if it didn't run.
    ///
    /// Not a scan the option change in progress has requested: now it would
    /// see the change half applied, and could complete the cookie - so not
    /// until it's settled, and opt_change_scan_post()'s wakeup brings the
    /// thread back.
    pub fn run<'f>(self, ctxt: &MovingCtxt<'f>, s: &mut PerSnapshotIoOpts, last_flushed: &mut WbMaybeFlush)
        -> Result<u64, BchError>
    {
        use crate::data::reconcile::work::ReconcileScan as S;
        let fs: &'f Fs = ctxt.trans().fs();

        if fs.scan_in_flight(self.pos.offset) {
            return Ok(0);
        }

        let stats = &fs.reconcile.scan_stats;
        stats.reset();
        ctxt.set_stats(stats);

        let scan = &self.scan;
        let raise = &mut StripesRaise::new(last_flushed);
        match *scan {
            S::Fs        => scan_fs(ctxt, scan, s, raise, false)?,
            S::Metadata  => scan_fs(ctxt, scan, s, raise, true)?,
            S::Device(d) => scan_device(ctxt, scan, d, raise.last_flushed)?,
            S::Stripes   => scan_stripes(ctxt)?,
            S::Inum(i)   => scan_btree(ctxt, scan, s, raise, Btree::extents, 0..1, pos(i, 0), pos(i, u64::MAX))?,
            S::Pending   => {}
        }

        if *scan != S::Pending {
            self.complete(ctxt.trans())?;
        }
        Ok(stats.sectors_seen() + 1)
    }
}

/// Every btree's node pointers, and with @metadata unset the extents' and
/// reflink btrees' leaves.
fn scan_fs(ctxt: &MovingCtxt<'_>, scan: &ReconcileScan, s: &mut PerSnapshotIoOpts,
           raise: &mut StripesRaise<'_>, metadata: bool) -> Result<(), BchError>
{
    let fs = ctxt.trans().fs();
    fs.reconcile.progress.init_masks(fs, None, if metadata { crate::Btrees::empty() } else { crate::Btrees::FULL }, crate::Btrees::FULL);

    for btree in 0..fs.btree_id_nr_alive() {
        if fs.btree_id_root(btree).is_none() {
            continue;
        }
        let btree = Btree(btree);
        let leaves = !metadata && (btree == Btree::extents || btree == Btree::reflink);
        scan_btree(ctxt, scan, s, raise, btree, u32::from(!leaves)..BTREE_MAX_DEPTH, POS_MIN, SPOS_MAX)?;
    }
    Ok(())
}

/// @btree's keys at @levels, from @start to @end. An inode's - a scan of the
/// extents from a nonzero inode - follows its reflink pointers that may
/// update options, to the indirect extents they share.
fn scan_btree(ctxt: &MovingCtxt<'_>, scan: &ReconcileScan, s: &mut PerSnapshotIoOpts,
              raise: &mut StripesRaise<'_>, btree: Btree, levels: Range<u32>, start: Bpos, end: Bpos)
    -> Result<(), BchError>
{
    let trans = ctxt.trans();
    let fs = trans.fs();
    let res = DiskReservation::new(fs);

    BtreeLevels { btree, levels, start, end }.for_each_commit(trans, Some(&res), NO_ENOSPC, |t, iter, level, k| {
        ctxt.stats().walked(iter, key_sectors(fs, k));
        fs.reconcile.progress.update(t, iter)?;
        res.put();
        stop(fs)?;

        let opts = get_io_opts(t, Some(&mut *s), k)?;
        if level == 0 {
            raise.mark(t, &opts, k)?;
        }
        update_opts(t, Some(&mut *s), &opts, iter, level, k, scan)?;

        if let Some(refs) = k.arm::<ReflinkP>()
            .filter(|p| start.inode != 0 && p.v().may_update_options())
            .map(|p| p.refd()) {
            t.ignore_restarts(|trans| scan_indirect(trans, scan, &res, refs, s, raise, &opts))?;
        }
        Ok(())
    })
}

/// The indirect extents a reflink pointer holds references on, @refs, given
/// @opts - its inode's: do_reconcile_scan_indirect().
fn scan_indirect(trans: &TransGuard<'_>, scan: &ReconcileScan, res: &DiskReservation<&Fs>, refs: Range<u64>,
                 s: &mut PerSnapshotIoOpts, raise: &mut StripesRaise<'_>, opts: &InodeOpts)
    -> Result<(), BchError>
{
    let mut iter = BtreeIter::new(trans, Btree::reflink, pos(0, refs.start),
                                  BtreeIterFlags::INTENT | BtreeIterFlags::NOT_EXTENTS);
    iter.for_each_commit(trans, Some(res), NO_ENOSPC, |t, iter, k| {
        if k.k.start_pos() >= pos(0, refs.end) {
            return Err(Errcode::fc_break.into());
        }
        res.put();
        raise.mark(t, opts, k)?;
        update_opts(t, Some(&mut *s), opts, iter, 0, k, scan)
    })
}

/// Device @dev's data, through its backpointers: what a change to its state
/// or durability changes.
fn scan_device(ctxt: &MovingCtxt<'_>, scan: &ReconcileScan, dev: u32, last_flushed: &mut WbMaybeFlush)
    -> Result<(), BchError>
{
    let trans = ctxt.trans();
    let fs = trans.fs();
    let mut bps = BpScanIter::new(Btree::backpointers, pos(dev.into(), 0), None);

    bps.for_each(trans, pos(dev.into(), u64::MAX), last_flushed.borrow(), |t, bp, last_flushed| {
        ctxt.stats().set_pos(Bbpos { btree: Btree::backpointers, pos: bp.k.p });
        stop(fs)?;
        scan_bp(t, scan, bp, last_flushed)?;
        t.commit(Some(&DiskReservation::new(fs)), NO_ENOSPC)
    })
}

/// What backpointer @bp points to - not an erasure coded extent: it's
/// handled at its stripe.
fn scan_bp(t: &TransAttempt<'_, '_>, scan: &ReconcileScan, bp: BkeySC<'_, Backpointer>,
           last_flushed: WbFlush<'_>) -> Result<(), BchError>
{
    if bp.v().erasure_coded() {
        return Ok(());
    }

    let fs = t.fs();
    let level = bp.v().level.into();
    let mut iter = BtreeIter::uninit(t.trans());
    let Some((iter, k)) = backpointer_get_key(t, bp, &mut iter, BtreeIterFlags::INTENT, last_flushed)? else {
        return Ok(());
    };

    fs.reconcile.scan_stats.add_sectors_seen(key_sectors(fs, k));
    let opts = get_io_opts(t, None, k)?;
    update_opts(t, None, &opts, iter, level, k, scan)
}

/// The stripes' can_widen, against the RW members their disk labels have
/// now - what a device's state changing changes.
fn scan_stripes(ctxt: &MovingCtxt<'_>) -> Result<(), BchError> {
    let trans = ctxt.trans();
    let fs = trans.fs();
    let mut cache = WidenCache::new();
    fs.reconcile.progress.init_masks(fs, None, Btree::stripes.into(), crate::Btrees::empty());

    let mut iter = BtreeIter::new(trans, Btree::stripes, POS_MIN, BtreeIterFlags::PREFETCH);
    iter.for_each_commit(trans, None, NO_ENOSPC, |t, iter, k| {
        ctxt.stats().walked(iter, fs.btree_sectors().into());
        fs.reconcile.progress.update(t, iter)?;
        stop(fs)?;

        let Some(s) = k.arm::<Stripe>() else { return Ok(()) };
        let want = cache.can_widen(fs, s.v())?;
        if s.v().can_widen() != want {
            t.bkey_make_mut(iter, s, UpdateTriggerFlags::empty(),
                            |u| Ok(u.v_mut().bits.set_can_widen(want)))?;
        }
        Ok(())
    })
}

/// A scan's marking of stripes to raise: the stripes it found mixed - not all
/// their extents wanting more - so each is walked once a scan, and the
/// reconcile thread's write buffer flushes.
struct StripesRaise<'a> {
    mixed:        Cuckoo<u64, SipHash13Key, 2, Private>,
    last_flushed: &'a mut WbMaybeFlush,
}

impl<'a> StripesRaise<'a> {
    fn new(last_flushed: &'a mut WbMaybeFlush) -> Self {
        StripesRaise { mixed: Default::default(), last_flushed }
    }

    /// @k's stripes with less redundancy than @opts want: one whose extents
    /// all want more is marked to be raised - Stripe's needs_raise - which
    /// makes up the extents' shortfall. In @k's attempt, as a spent one would
    /// skip @k's own update.
    fn mark(&mut self, t: &TransAttempt<'_, '_>, opts: &InodeOpts, k: BkeySC<'_>) -> Result<(), BchError> {
        let fs = t.fs();
        let Some(kp) = k.arm::<Ptrs>().filter(|_| opts.erasure_code != 0) else { return Ok(()) };
        let want = u32::from(opts.data_replicas).saturating_sub(1);

        for d in kp.ptrs_decoded(fs).filter(|d| d.p.has_ec && u32::from(d.p.ec.redundancy()) < want) {
            let idx = d.p.ec.idx();
            if self.mixed.contains(&idx) {
                continue;
            }
            let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, idx), BtreeIterFlags::INTENT);
            let (iter, st) = iter.peek_slot_shared(t)?;
            let Some(st) = st.arm::<Stripe>().filter(|st| st.v().needs_raise() == 0) else { continue };

            // needs_raise is 1.40's
            if stripe_raise_to(t, st, self.last_flushed.borrow())?.is_some() &&
               fs.request_incompat_feature(MetadataVersion::inline_data_csum).is_ok() {
                t.bkey_make_mut(iter, st, UpdateTriggerFlags::empty(), |n| n.set_needs_raise(t, true))?;
            } else {
                // not remembered, for no memory: walked again
                let _ = self.mixed.insert(idx);
            }
        }
        Ok(())
    }
}

/// update_reconcile_opts(), for a scan: traced as the scan's.
fn update_opts(t: &TransAttempt<'_, '_>, s: Option<&mut PerSnapshotIoOpts>, opts: &InodeOpts,
               iter: &BtreeIter<'_>, level: u32, k: BkeySC<'_>, scan: &ReconcileScan) -> Result<(), BchError>
{
    let fs = t.fs();
    let sectors = if level == 0 { k.k.size.into() } else { fs.btree_sectors().into() };
    let msg = |out: &mut Printbuf| write!(out, "{}", k.to_text(fs));

    use crate::data::reconcile::work::ReconcileScan as S;
    match scan {
        S::Fs        => fs.event_add_trace(events::reconcile_scan_fs, sectors, msg),
        S::Metadata  => fs.event_add_trace(events::reconcile_scan_metadata, sectors, msg),
        S::Pending   => fs.event_add_trace(events::reconcile_scan_pending, sectors, msg),
        S::Stripes   => fs.event_add_trace(events::reconcile_scan_stripes, sectors, msg),
        S::Device(_) => fs.event_add_trace(events::reconcile_scan_device, sectors, msg),
        S::Inum(_)   => fs.event_add_trace(events::reconcile_scan_inum, sectors, msg),
    }

    update_reconcile_opts(t, s, opts, iter, level, k, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change)
}

// The set_fs_needs_reconcile recovery pass, once, upgrading from
// rebalance_work: an fs scan, which gives every extent its reconcile state.
crate::recovery_pass!(set_fs_needs_reconcile => |fs: &Fs| fs.request_scan(ReconcileScan::Fs, true));
