// SPDX-License-Identifier: GPL-2.0

//! The mover's walks, which find what to move: move_data_btree() walks a
//! btree's levels, and the phys walk - the evacuates, scrub - a device's
//! backpointers. Each key a predicate picks is moved by move_extent(): an
//! extent's data update (moving_update.rs), a btree node's rewrite, or a
//! scrub's read of one replica.
//!
//! A predicate (Pred) is given the key and its io options, fills in the
//! move's options and says whether to move it; with its name, for the
//! data_update_pred trace. Before it, the key's reconcile options are brought
//! up to date and committed, lazily: a commit restarts, and the key is peeked
//! again with them.
//!
//! The walks run their own attempts and don't commit: a move unlocks the
//! transaction to issue its read. They ratelimit() between keys, skip a key
//! whose update failed (data_update_fail), and stop on what going on won't
//! help: the filesystem going read-only, an IO error, the device gone.
//!
//! The phys walk resolves every backpointer it passes, moving its key or not:
//! resolving is what repairs a dangling one (backpointer_to_missing_ptr,
//! autofix). And the audit of each bucket's backpointers against its alloc
//! key, check_one_bucket_backpointer_mismatch(), run as the walk passes the
//! bucket, can only see missing backpointers once the dangling ones are gone:
//! a dangling one still counts its data_type, gen and length in the sums,
//! hiding the mismatch forever - and copygc livelocks, its is_movable
//! approving the bucket, evacuation skipping every backpointer and moving
//! nothing. A walk that finishes audits the buckets past its last
//! backpointer; one that stopped doesn't - it didn't skip them, it stopped,
//! and the audit is slow enough to be what someone who hit ctrl-C waits on.
//!
//! A stripe isn't moved: the phys walk of a scrub checks its blocks against
//! their checksums instead (ec/repair.rs's scrub_stripe_block()).

use crate::fs::{Dev, Fs};
use crate::alloc::backpointers::{backpointer_get_key, BackpointerPos};
use crate::alloc::capacity::DiskReservation;
use crate::alloc::check_backpointers::check_one_bucket_backpointer_mismatch;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{pos, BkeyI, BkeySC};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::scrub::btree_node_scrub;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeLevels, CommitFlags, CommitOpts, TransAttempt};
use crate::btree::write_buffer::WbMaybeFlush;
use crate::util::errno::Errno;
use crate::data::{ec::format::Stripe, extents_format::BtreePtrV2};

use crate::alloc::write_point::WritePointSpecifier;
use crate::bcachefs_ioctl::{DataOp, DataProgressDataTypeSpecial, IoctlData,
    IoctlDataScrub};
use crate::btree::bbpos::Bbpos;
use crate::data::extents::{ExtentPtrDecoded, ReadFlags};
use crate::data::reconcile::trigger::{PerSnapshotIoOpts, SetNeedsReconcileCtx};
use crate::opts::InodeOpts;
use crate::sb::members_format::MEMBER_INVALID;
use crate::errcode::{Errcode as err, BchError};
use crate::data::ec::repair::{scrub_stripe_block, stripe_block_to_scrub};
use crate::data::moving::{key_sectors, BucketMoves, MoveStats, Moving, MovingCtxt, MoveBucketKey};
use crate::data::moving_update;
use crate::data::ptrs::{BkeyVPtrs, BtreePtrs, Ptrs, PtrsMut};
use crate::data::reconcile::needs_reconcile::update_reconcile_opts;
use crate::data::scrub_journal::BadRef;
use crate::data::update::{fail_should_trace, is_scrub, DataUpdateOpts, DataUpdateType};
use crate::posix::inode_opts::get_io_opts;
use crate::debug::trace::events;
use crate::os::kernel::current_id;
use crate::os::kthread::Daemon;
use crate::util::Printbuf;
use crate::{message, warn_once};
use core::ops::Range;
use crate::format::{Bpos, Btree, DataType, Backpointer, CsumType};

/// What to move: of @k, in @btree, with @io_opts, the move's options filled
/// in, and whether to. In the walk's attempt, so it can look things up - an
/// error, or a restart, is the walk's.
pub type Pred<'p> = dyn FnMut(&TransAttempt<'_, '_>, Btree, BkeySC<'_>, &InodeOpts,
                              &mut DataUpdateOpts) -> Result<bool, BchError> + 'p;

// ── Moving a key ─────────────────────────────────────────────────────────

/// A btree node rewrite has no DataUpdate, whose exit traces an extent's
/// move: so a btree node's is traced here. @k is a copy - the rewrite frees
/// the node the key was in.
#[cold]
fn move_btree_node_trace(fs: &Fs, opts: &InodeOpts, data_opts: &DataUpdateOpts, k: BkeySC<'_>,
                         ret: Result<(), BchError>) {
    let sectors = fs.btree_sectors().into();
    let msg = |out: &mut Printbuf| {
        write!(out, "{}\n", k.to_text(fs));
        fs.data_update_opts_to_text(out, opts, data_opts);
    };
    match ret {
        Ok(()) => fs.event_add_trace(events::data_update, sectors, msg),
        Err(e) if fail_should_trace(data_opts.type_, e) => fs.event_add_trace(events::data_update_fail, sectors, |out| {
            msg(out);
            write!(out, "\nret:\t{e}\n");
        }),
        Err(_) => {}
    }
}

impl<'a> Moving<'a> {
    /// Start moving @k, at @iter's position in the context's transaction, as
    /// @data_opts say - returning once the read is issued: an extent's data
    /// update, a btree node's rewrite, or a scrub's read. Past this the
    /// attempt has no commit left to make: an extent's move unlocks to issue
    /// its read, @k copied first. The read retries itself - restarts in its
    /// erasure coded fallback - which aren't the attempt's.
    ///
    /// The move holds a ref on @bucket until it's done. A journal scrub's
    /// extent puts what's bad to @found.
    pub fn move_extent(
        &self,
        t:         &TransAttempt<'_, '_>,
        bucket:    Option<&BucketMoves>,
        opts:      &InodeOpts,
        data_opts: &DataUpdateOpts,
        iter:      &BtreeIter<'_>,
        level:     u32,
        k:         BkeySC<'_>,
        found:     Option<BadRef>,
    ) -> Result<(), BchError> {
        let fs = t.fs();

        if is_scrub(data_opts.type_) && !fs.dev_idx_is_online(data_opts.read_dev) {
            return fs.throw(err::device_offline);
        }

        let ret = if !k.is::<BtreePtrs>() {
            moving_update::move_extent(self.shared(), Some(self), t, bucket, iter, k, opts, data_opts, found)
        } else if !is_scrub(data_opts.type_) {
            self.move_btree_node(t, opts, data_opts, iter, level, k)
        } else if data_opts.type_ == DataUpdateType::scrub {
            btree_node_scrub(self, iter.btree(), level, k, data_opts.read_dev)
        } else {
            // scrub_no_repair: node scrub repairs, and the journal scrub
            // checks nodes itself - scrub_journal.rs - so nothing should send
            // one here
            warn_once!(true, fs, "move_extent(): a btree node with scrub_no_repair");
            fs.throw(err::invalid)
        };
        t.restarts_handled();

        match ret {
            // wait for some IO to finish, and retry
            Err(e) if e.matches(Errno::ENOMEM) => {
                self.wait_for_io();
                Err(t.restart(err::transaction_restart_nested))
            }
            r => r,
        }
    }

    fn move_btree_node(&self, t: &TransAttempt<'_, '_>, opts: &InodeOpts, data_opts: &DataUpdateOpts,
                       iter: &BtreeIter<'_>, level: u32, k: BkeySC<'_>) -> Result<(), BchError> {
        use crate::alloc::foreground::Watermark as wm;
        let fs = t.fs();

        if data_opts.type_ != DataUpdateType::copygc {
            if let Err(e) = t.can_do_data_update(opts, data_opts, k, None) {
                if !e.is_restart() {
                    move_btree_node_trace(fs, opts, data_opts, k, Err(e));
                }
                return Err(e);
            }
        }

        let node_key = BkeyBuf::from_key(k);

        let mut flags = CommitOpts::from(data_opts.commit_flags);
        if data_opts.commit_flags.bits() & wm::MASK == wm::copygc as u32 {
            flags = flags.watermark_hipri();
        }

        let ret = t.btree_node_rewrite_pos(iter.btree(), level, k.k.p, data_opts.target.into(), flags,
                                           data_opts.write_flags);

        // ENOMEM becomes a restart, retried: not an outcome
        if !matches!(&ret, Err(e) if e.is_restart() || e.matches(Errno::ENOMEM)) {
            move_btree_node_trace(fs, opts, data_opts, BkeySC::from(&node_key), ret);
        }
        ret
    }
}

/// What a walk moves with: the context, the bucket each move holds a ref on,
/// and the predicate, named for the data_update_pred trace.
struct Mover<'a, 'm, 'p> {
    moving: &'a Moving<'m>,
    bucket: Option<&'a BucketMoves>,
    name:   &'a str,
    pred:   &'a mut Pred<'p>,
}

impl Mover<'_, '_, '_> {
    /// @k moved, if it's data the predicate picks: its io options - cached
    /// across a walk in key order by @s - and reconcile options, committed
    /// first.
    fn move_key(&mut self, t: &TransAttempt<'_, '_>, mut s: Option<&mut PerSnapshotIoOpts>,
                iter: &BtreeIter<'_>, level: u32, k: BkeySC<'_>) -> Result<(), BchError> {
        if !k.is::<PtrsMut>() {
            return Ok(());
        }

        let fs = t.fs();
        let opts = get_io_opts(t, s.as_deref_mut(), k)?;
        update_reconcile_opts(t, s, &opts, iter, level, k, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_other)?;
        t.commit_lazy(Some(&DiskReservation::new(fs)), CommitFlags::NO_ENOSPC)?;

        let mut data_opts = DataUpdateOpts { read_dev: u32::MAX, ..::pin_init::zeroed() };
        let ret = (self.pred)(t, iter.btree(), k, &opts, &mut data_opts);

        fs.event_add_trace(events::data_update_pred, k.k.size.into(), |out| {
            match ret {
                Ok(m) => write!(out, "{}: {}\n", self.name, i32::from(m)),
                Err(e) => write!(out, "{}: {e}\n", self.name),
            };
            write!(out, "{}\n", k.to_text(fs));
            fs.data_update_opts_to_text(out, &opts, &data_opts);
        });

        if !ret? {
            return Ok(());
        }
        self.moving.move_extent(t, self.bucket, &opts, &data_opts, iter, level, k, None)
    }
}

// ── A btree's keys ───────────────────────────────────────────────────────

impl Moving<'_> {
    /// Start moving what @pred picks of @btree, at @levels, @start to @end -
    /// returning once the moves are issued.
    pub fn move_data_btree(&self, btree: Btree, levels: Range<u32>, start: Bpos, end: Bpos,
                           name: &str,
                           mut pred: impl FnMut(&TransAttempt<'_, '_>, Btree, BkeySC<'_>, &InodeOpts,
                                                &mut DataUpdateOpts) -> Result<bool, BchError>)
        -> Result<(), BchError>
    {
        let trans = self.trans();
        let fs = trans.fs();
        let mut s = PerSnapshotIoOpts::new(fs);
        let mut mover = Mover { moving: self, bucket: None, name, pred: &mut pred };

        self.stats().at.data_type.set(DataType::user);
        self.stats().set_pos(Bbpos { btree, pos: start });

        BtreeLevels { btree, levels, start, end }.for_each(trans, |t, iter, level, k| {
            let sectors = key_sectors(fs, k);

            match mover.move_key(t, Some(&mut s), iter, level, k) {
                Ok(()) => {}
                // failure for this key: go on
                Err(e) if e.matches(err::data_update_fail) => {}
                // a topology error, a btree node read error
                Err(e) if e.is_restart() || e.matches(Errno::EROFS) || e.matches(Errno::EIO) => return Err(e),
                Err(e) => {
                    warn_once!(!e.matches(Errno::EAGAIN), fs, "unhandled error from move_extent: {e}");
                }
            }
            self.stats().walked(iter, sectors);
            // between keys: it unlocks, and @k is done with
            self.ratelimit()
        })
    }
}

// ── A device's backpointers ──────────────────────────────────────────────

/// The backpointers a phys walk walks.
#[derive(Clone, Copy)]
enum BpWalk {
    /// A device's, in BTREE_ID_backpointers
    Dev(u32),
    /// Of block @block of stripe @idx, whose device was removed, in
    /// BTREE_ID_stripe_backpointers: their extents' pointers are
    /// MEMBER_INVALID, still holding the stripe
    EcOrphan { idx: u64, block: u32 },
}

struct PhysWalk {
    bps:            BpWalk,
    /// Sectors @start..@end
    start:          u64,
    end:            u64,
    /// Bit per data type to move
    data_types:     u32,
    /// Scrub: check the device's stripe blocks against their checksums
    verify_stripes: bool,
    /// Copygc's: the audit schedules its repair ratelimited
    copygc:         bool,
}

impl PhysWalk {
    /// Every data type, no stripe scrub, no copygc.
    fn new(bps: BpWalk, start: u64, end: u64) -> Self {
        PhysWalk { bps, start, end, data_types: !0, verify_stripes: false, copygc: false }
    }
}

/// A phys walk under way.
struct PhysWalker<'a, 'm, 'p> {
    mover:        Mover<'a, 'm, 'p>,
    w:            &'a PhysWalk,
    /// The device, for a walk of a device's backpointers: it's audited
    ca:           Option<&'a Dev>,
    last_flushed: WbMaybeFlush,
    /// Buckets below it audited
    audited:      u64,
    /// The backpointer whose stripe block was scrubbed last: the scrub closed
    /// the attempt, and the walk comes back to it
    stripe_scrubbed: Option<Bpos>,
}

impl PhysWalker<'_, '_, '_> {
    /// The buckets up to @bucket audited.
    fn audit_to(&mut self, bucket: u64) {
        let Some(ca) = self.ca else { return };
        while self.audited < bucket {
            let _ = check_one_bucket_backpointer_mismatch(self.mover.moving.trans(), ca, self.audited, self.w.copygc,
                                                          self.last_flushed.borrow());
            self.audited += 1;
        }
    }

    /// Backpointer @k's key resolved - and moved, if it's of a data type
    /// moved and the predicate picks it. An error stops the walk. Not
    /// inlined: its iterator and keys aren't needed in the frame the walk
    /// ratelimits in, running the moves' index updates.
    #[inline(never)]
    fn bp(&mut self, t: &TransAttempt<'_, '_>, k: BkeySC<'_>) -> Result<(), BchError> {
        let Some(bp) = BkeyI::<Backpointer>::from_key(k) else { return Ok(()) };
        let bp = &bp;
        let fs = t.fs();
        let moving = self.mover.moving;
        let v = &bp.v;
        let moved = self.w.data_types & (1 << v.data_type) != 0;

        moving.stats().at.offset.set(bp.k.p.offset >> fs.sb.extent_bp_shift.get());

        let mut iter = BtreeIter::uninit(t.trans());
        let Some((iter, k)) = backpointer_get_key(t, BkeySC::from(bp), &mut iter, BtreeIterFlags::empty(),
                                                  self.last_flushed.borrow())? else { return Ok(()) };

        if v.level == 0 && Btree(v.btree_id.into()) == Btree::stripes {
            let Some(ca) = self.ca.filter(|_| self.w.verify_stripes && moved) else { return Ok(()) };
            if self.stripe_scrubbed == Some(bp.k.p) {
                return Ok(());
            }
            let Some((stripe, block)) = stripe_block_to_scrub(ca, k, BkeySC::from(bp)) else { return Ok(()) };

            /*
             * The read with no attempt open: the path to the stripe would be
             * relocked after it, and the stripes btree is written as stripes
             * are made - each one a restart, and the block read again
             */
            let scrubbed = &mut self.stripe_scrubbed;
            return Err(t.close(CommitFlags::empty(), |trans| {
                let s = BkeySC::from(&stripe).arm::<Stripe>().expect("a stripe");
                let ret = scrub_stripe_block(moving, trans, ca, s, block);
                if !ret.as_ref().is_err_and(BchError::is_restart) {
                    *scrubbed = Some(bp.k.p);
                }
                ret
            }));
        }

        // not moving these: resolving them still verified them
        if !moved {
            return Ok(());
        }

        let bucket_len = { v.bucket_len };
        let ret = self.mover.move_key(t, None, iter, v.level.into(), k);
        if matches!(&ret, Err(e) if e.is_restart()) {
            return ret;
        }
        moving.stats().walked(iter, bucket_len.into());
        match ret {
            Ok(()) => Ok(()),
            // failure for this key: go on
            Err(e) if e.matches(err::data_update_fail) => Ok(()),
            Err(e) if e.matches(Errno::EAGAIN) || e.matches(Errno::EROFS) || e.matches(Errno::EIO) ||
                      e.matches(err::device_offline) => Err(e),
            Err(e) => {
                warn_once!(true, fs, "unhandled error from move_extent: {e}");
                Ok(())
            }
        }
    }
}

/// The evacuates' predicate: the pointers @kill picks moved, to the
/// background target.
fn evacuate_ptrs(t: &TransAttempt<'_, '_>, k: BkeySC<'_>, io_opts: &InodeOpts,
                 data_opts: &mut DataUpdateOpts, mut kill: impl FnMut(&ExtentPtrDecoded) -> bool)
    -> Result<bool, BchError>
{
    data_opts.target = io_opts.background_target;
    if let Some(k) = k.arm::<Ptrs>() {
        for (i, d) in k.ptrs_decoded(t.fs()).enumerate() {
            if kill(&d.p) {
                data_opts.ptrs_kill.set(i, true);
            }
        }
    }
    Ok(!data_opts.ptrs_kill.not_any())
}

impl Moving<'_> {
    fn move_data_phys(&self, bucket: Option<&BucketMoves>, w: &PhysWalk, name: &str, pred: &mut Pred<'_>)
        -> Result<(), BchError>
    {
        let trans = self.trans();
        let fs = trans.fs();

        let (bp_btree, bp_dev, ca) = match w.bps {
            // userspace might have supplied @dev
            BpWalk::Dev(dev) => (Btree::backpointers, dev.into(), fs.dev_get(dev)),
            BpWalk::EcOrphan { idx, block } =>
                (Btree::stripe_backpointers, BackpointerPos::ec_removed_dev(idx, block), None),
        };

        let end = ca.as_ref().map_or(w.end, |ca| w.end.min(ca.bucket_to_sector(ca.mi.get().nbuckets)));
        let shift = fs.sb.extent_bp_shift.get();
        let bp_end = pos(bp_dev, end << shift);

        let mut walker = PhysWalker {
            mover:        Mover { moving: self, bucket, name, pred },
            w,
            ca:           ca.as_deref(),
            last_flushed: WbMaybeFlush::new(),
            audited:      ca.as_ref().map_or(0, |ca| ca.sector_to_bucket(w.start)),
            stripe_scrubbed: None,
        };

        let mut bp_iter = BtreeIter::new(trans, bp_btree, pos(bp_dev, w.start << shift), BtreeIterFlags::empty());

        match trans.write_buffer_tryflush() {
            Err(e) if e.matches(Errno::EROFS) => return Err(e),
            r => fs.log().err_msg(r, message!("flushing btree write buffer"))?,
        }

        bp_iter.for_each_max(trans, bp_end, |t, _, k| {
            // the buckets before this backpointer's, which the audit runs
            // transactions of its own for: then the same position again
            let bucket = walker.ca.map(|ca| BackpointerPos::from_bpos(fs, k.k.p).bucket(ca).offset);
            if let Some(bucket) = bucket.filter(|&b| walker.audited < b) {
                return Err(t.close(CommitFlags::empty(), |_| {
                    walker.audit_to(bucket);
                    Ok(())
                }));
            }

            walker.bp(t, k)?;
            // between backpointers: it unlocks, and @k is done with
            self.ratelimit()
        })?;

        if let Some(ca) = walker.ca {
            walker.audit_to(ca.sector_to_bucket(end));
        }
        Ok(())
    }

    /// Start moving the data in sectors @start..@end of device @dev off it,
    /// found by backpointer - to the extents' background target - returning
    /// once the moves are issued. A stripe's block, to narrow it: the copies
    /// killed free nothing till it's rebuilt, so the moves reserve them.
    pub fn evacuate_data(&self, dev: u32, start: u64, end: u64) -> Result<(), BchError> {
        self.move_data_phys(None, &PhysWalk::new(BpWalk::Dev(dev), start, end), "evacuate_pred",
                            &mut |t, _, k, io_opts, d| {
            d.bits.set_reserve_killed(true);
            evacuate_ptrs(t, k, io_opts, d, |p| u32::from(p.ptr.dev()) == dev)
        })
    }

    /// evacuate_data(), for block @block of stripe @idx, on a device that's
    /// been removed: its extents found by their stripe_backpointers, the
    /// pointers moved those that point to the block.
    pub fn evacuate_ec_orphan(&self, idx: u64, block: u32, start: u64, end: u64) -> Result<(), BchError> {
        let w = PhysWalk::new(BpWalk::EcOrphan { idx, block }, start, end);
        // Every removed device's pointers are MEMBER_INVALID: the
        // block's are the ones whose stripe pointer is to it
        self.move_data_phys(None, &w, "evacuate_ec_orphan_pred", &mut |t, _, k, io_opts, d| {
            evacuate_ptrs(t, k, io_opts, d, |p| {
                u32::from(p.ptr.dev()) == MEMBER_INVALID && p.has_ec &&
                    p.ec.idx() == idx && u32::from(p.ec.block()) == block
            })
        })
    }

    /// Start moving everything off @key's bucket, while it's that
    /// generation, as @data_opts say: its backpointers walked, each extent's
    /// move issued - returning once the reads are. Each move holds a ref on
    /// @moves until its update is done.
    pub fn evacuate_bucket(&self, moves: &BucketMoves, key: MoveBucketKey, data_opts: DataUpdateOpts)
        -> Result<(), BchError>
    {
        let fs = self.trans().fs();
        let bucket = key.bucket;
        let generation = key.generation as i32;

        // userspace might have supplied @dev
        let Some(ca) = fs.dev_get(bucket.inode as u32) else { return Ok(()) };

        let w = PhysWalk {
            copygc: true,
            ..PhysWalk::new(BpWalk::Dev(bucket.inode as u32), ca.bucket_to_sector(bucket.offset),
                            ca.bucket_to_sector(bucket.offset + 1))
        };
        let mut name = Printbuf::new();
        write!(name, "evacuate_bucket_pred gen={generation}");
        let mut sectors = 0u32;
        let ret = self.move_data_phys(Some(moves), &w, name.as_str(),
                                      &mut |t, _, k, io_opts, d| {
            *d = data_opts;
            d.read_dev = u32::MAX;
            evacuate_ptrs(t, k, io_opts, d, |p| {
                let kill = u64::from(p.ptr.dev()) == bucket.inode &&
                    (generation < 0 || generation == i32::from(p.ptr.generation())) &&
                    p.ptr.cached() == 0;
                if kill {
                    sectors += p.crc.compressed_size;
                }
                kill
            })
        });

        fs.event_inc_trace(events::evacuate_bucket, |out| {
            write!(out, "bucket: {bucket} gen: {generation} ret {}\n", crate::errcode::display_or(ret.err(), "(No error)"));
            write!(out, "{sectors}/{} sectors\n", { ca.mi.get().bucket_size });
        });
        ret
    }
}

// ── Data jobs ────────────────────────────────────────────────────────────

/// Scrub: one replica on @arg's device read and checked - of a btree node,
/// any; of an extent, a checksummed one.
fn scrub(fs: &Fs, me: &Daemon, stats: &MoveStats, arg: IoctlDataScrub) -> Result<(), BchError> {
    let ctxt = MovingCtxt::new(fs, stats, WritePointSpecifier::hashed(current_id()), false, Some(me))?;
    stats.at.data_type.set(DataType(DataProgressDataTypeSpecial::DATA_PROGRESS_DATA_TYPE_phys.0));

    let _ = ctxt.trans().write_buffer_flush_sync();

    let dev = arg.dev;
    let w = PhysWalk {
        data_types:     arg.data_types,
        verify_stripes: true,
        ..PhysWalk::new(BpWalk::Dev(dev), 0, u64::MAX)
    };
    ctxt.move_data_phys(None, &w, "scrub_pred", &mut |t, _, k, _, data_opts| {
        if !k.is::<BtreePtrV2>() {
            if let Some(kp) = k.arm::<Ptrs>() {
                if let Some(d) = kp.ptrs_decoded(t.fs()).find(|d| u32::from(d.p.ptr.dev()) == dev) {
                    if d.p.crc.csum_type == CsumType::none {
                        return Ok(false);
                    }
                }
            }
        }

        data_opts.type_ = DataUpdateType::scrub;
        data_opts.read_dev = dev;
        data_opts.read_flags = ReadFlags::hard_require_read_device;
        Ok(true)
    })
}

/// The ioctl's data job @op, on its thread @me, counted into @stats. Scrub is
/// the only op.
pub fn data_job(fs: &Fs, me: &Daemon, stats: &MoveStats, op: &IoctlData) -> Result<(), BchError> {
    stats.reset();

    match DataOp(op.op.into()) {
        DataOp::scrub => {
            // so tests don't fail spuriously: every btree node that needs
            // repair is seen
            fs.btree_interior_updates_flush();
            scrub(fs, me, stats, op.scrub())
        }
        _ => fs.throw(err::EINVAL_data_job_op),
    }
}
