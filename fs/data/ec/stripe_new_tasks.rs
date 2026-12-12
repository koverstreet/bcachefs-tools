// SPDX-License-Identifier: GPL-2.0

//! A stripe being made's task: it folds each new data block into the parity
//! as it's written, and a reused stripe's carried blocks once its subtask has
//! read them; then it creates the stripe and tears it down. See stripe_new.rs.

use crate::alloc::{capacity::{DiskReservation, DiskReserved}, foreground::Watermark};
use crate::btree::bkey::{BkeyI, BkeySC, BkeyV};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, CommitOpts, TransAttempt,
                         UpdateTriggerFlags};
use crate::util::errno::Errno;
use crate::data::ec::format::Stripe;
use crate::data::reconcile::trigger::SetNeedsReconcileCtx;
use crate::posix::{logged_ops_format::LoggedOpStripeUpdate, inode_opts, logged_ops};
use crate::data::ec::buf::{blocks_good, generate_block_checksums, generate_checksums,
                           validate_msg, MemWait, StripeBuf, POST, PRE};
use crate::data::ec::delete::stripe_delete;
use crate::data::ec::io::BlockIo;
use crate::util::refcount::TryRefcount;
use crate::util::gather::{Gather, Scope};
use crate::data::ec::repair::record_lost_blocks;
use crate::data::ec::stripe::{shape, StripeBlockMask, StripeKey, MAX_BLOCKS};
use crate::data::ec::stripe_new::{new_stripes_take, Internal, Slot, StripeBlock, StripeNew};
use crate::data::ec::stripe_new_reuse::{OldBuf, Reuse};
use crate::data::ec::update::{create_watermark, stripe_update_extents};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::debug::trace::events;
use crate::sb::{errors::SbErrorId, members::{DevIoRef, DevWriteRefKind}};
use crate::util::alloc::{Global, KBox};
use crate::util::rcu::read_lock;
use crate::util::task::{waiter, OwnerDone, Resume, Spawn, UninitSlot};
use crate::util::vstructs::Validated;
use crate::{message, btree_trans, fs_inconsistent, prt};
use crate::data_structures::array_vec::ArrayVec;
use core::ptr::NonNull;
use core::sync::atomic::Ordering::SeqCst;
use pin_init::{init, init_zeroed, stack_pin_init, Init};
use crate::format::Btree;
use cstruct_macros::args_stored_once;

#[args_stored_once]
pub(crate) async fn stripe_task(fs: &Fs, s: &StripeNew) {
    let at = Resume::queue(&fs.ec.stripe_create_wq);
    stack_pin_init!(let w = Working::new());
    let w = w.get_mut();

    // None if the stripe was cancelled before it was made
    w.parity = s.lock().parity_buf.take();

    // A reused stripe's carried blocks are read by a subtask, so the new data
    // blocks are folded in as they're written rather than after that read
    stack_pin_init!(let old = Gather::<(), waiter::Async>::new());
    let old = Scope::new(&old);
    if w.parity.is_some() && s.lock().reuse.as_ref().is_some_and(|r| r.buf.is_some()) {
        let started = UninitSlot::new(Global).map(|slot| slot.no_home()
            .start_in(&old, Spawn::Queue(&fs.ec.stripe_create_wq), fs.tasks(), move || old_stripe_io(fs, s)));
        if started.is_err() {
            old_stripe_io(fs, s).await;
        }
    }

    loop {
        let seen = s.progress.snapshot();
        let in_flight = s.in_flight();
        carried_fold(s, w);
        while let Some(i) = next_written(s, w, in_flight) {
            zip_block(fs, s, w, i, at).await;
        }
        if in_flight {
            break;
        }
        s.progress.wait_async(seen, at).await;
    }
    old.wait(at).await;
    carried_fold(s, w);
    s.in_flight.wait(at).await;

    // written, and everything folded into the parity: held to the limit from
    // here - see buf.rs
    if let Some(parity) = &mut w.parity {
        parity.charge_to(&fs.ec.stripe_buf_mem);
    }

    // Not tryget(): going read-only puts full stripes' last buckets after
    // c->writes is drained, and its ec_flush() waits for them
    let _w = fs.writes.tryget_live();

    let ret = create(fs, s, w, at).await;
    create_done(fs, s, ret);
    unsafe { teardown(s) };
}

/// The old stripe's subtask: reads the carried blocks, reconstructing them if
/// it must, puts each in its slot of the new stripe, writes the moving ones to
/// their new buckets, and hands them to the task in Internal.carried. A failed
/// read cancels the stripe: the reuse is abandoned.
#[args_stored_once]
async fn old_stripe_io(fs: &Fs, s: &StripeNew) {
    let at = Resume::queue(&fs.ec.stripe_create_wq);
    stack_pin_init!(let new_stripe = StripeKey::empty());
    let new_stripe = new_stripe.get_mut();

    // block i of the new stripe: the old stripe's block, and whether it moves
    let (mut reuse, carried, required) = {
        let mut i = s.lock();
        new_stripe.copy_from(&i.new_stripe);
        let carried: ArrayVec<(u8, bool), MAX_BLOCKS> =
            i.blocks.iter().map_while(|b| Some((b.old()?, b.moving()))).collect();
        (i.reuse.take(), carried, i.old_blocks())
    };

    let r = reuse.as_deref_mut().expect("a stripe it reuses");
    let ret: Result<_, BchError> = async {
        let mut old = match r.buf.take().expect("the old stripe's buffer") {
            OldBuf::ToRead(mut buf) => {
                old_stripe_read(fs, &r.stripe, &mut buf, required, at).await?;
                buf
            }
            OldBuf::Read(buf) => buf,
        };

        let mut buf = {
            let v = new_stripe.stripe();
            StripeBuf::new(fs, v, StripeBlockMask::ZERO, 0, v.v().sectors.get().into(), MemWait::Never)?
        };
        for (i, &(j, moving)) in carried.iter().enumerate() {
            old.move_block(usize::from(j), &mut buf, i);
            if moving {
                let sectors = buf.size;
                write_block(fs, s, new_stripe, &mut buf, i, 0, sectors, "moving a block", at).await;
            }
        }
        Ok(buf)
    }.await;

    {
        let mut i = s.lock();
        i.reuse = reuse;
        match ret {
            Ok(buf) => i.carried = Some(buf),
            Err(e)  => s.err.set_first(e),
        }
    }
    s.progress.wake();
}

/// The carried blocks the old stripe's subtask has handed over, if it has,
/// folded into the parity.
fn carried_fold(s: &StripeNew, w: &mut Working) {
    let Some(mut carried) = s.lock().carried.take() else { return };
    if s.err.load().is_some() {
        return;
    }
    let Working { new_stripe, parity, .. } = w;
    let parity = parity.as_mut().expect("the parity: the subtask's started with it, create takes it");

    new_stripe.copy_from(&s.lock().new_stripe);
    for i in 0..MAX_BLOCKS {
        if carried.has(i) {
            carried.move_block(i, parity, i);
            fold_in(s, new_stripe, parity, i);
        }
    }
}

/// Only @required - the carried blocks - is read, unless one of them is bad:
/// then the rest, to reconstruct it. Blocks that can't be are recorded as
/// lost: the old stripe stays as it is, and nothing else finds the loss until
/// those files are read.
#[args_stored_once]
async fn old_stripe_read(fs: &Fs, old: &StripeKey, buf: &mut StripeBuf, required: StripeBlockMask, at: Resume<'_>)
    -> Result<(), BchError>
{
    let all = shape(old.stripe()).blocks();

    let errs = {
        stack_pin_init!(let done = Gather::new());
        let mut io = BlockIo::<_, waiter::Async>::read(fs, buf, &done);
        for i in required.iter_ones() {
            io.submit(old.stripe(), i);
        }
        io.wait(at).await
    };
    errs.record(buf);

    if !blocks_good(old.stripe(), buf, required) {
        for i in (all & !required).iter_ones() {
            buf.alloc_block(fs, i, MemWait::Building)?;
        }
        let errs = {
            stack_pin_init!(let done = Gather::new());
            let mut io = BlockIo::<_, waiter::Async>::read(fs, buf, &done);
            for i in (all & !required).iter_ones() {
                io.submit(old.stripe(), i);
            }
            io.wait(at).await
        };
        errs.record(buf);

        if let Err(err) = validate_msg(fs, old.stripe(), buf, true, required, c"ec_old_stripe_read_done") {
            // Too many failures to reconstruct, or blocks still bad after it.
            // Only as read is the buffer evidence of what's on disk - a block
            // fails on one bad granule; after a reconstruct it's the output
            let as_read = err == BchError::from(Errcode::stripe_reconstruct_insufficient_blocks);
            let lost = buf.failed_mask(if as_read { PRE } else { POST }) & required;
            record_lost_blocks(&btree_trans!(fs), old.stripe(), lost, SbErrorId::stripe_reconstruct_failed,
                               false, Some(&*buf).filter(|_| as_read));
            return Err(err);
        }
    }
    Ok(())
}

/// The next data block not yet folded in whose bucket its last writer has
/// closed - or with @all, any.
fn next_written(s: &StripeNew, w: &Working, all: bool) -> Option<usize> {
    let i = s.lock();
    if s.err.load().is_some() || w.parity.is_none() {
        return None;
    }

    (0..i.nr_data() as usize).find(|&j| !w.zipped[j] && match &i.blocks[j] {
        Slot::Bucket(StripeBlock::Claimed(ob)) => all || ob.pin.load(SeqCst) == 0,
        Slot::Bucket(StripeBlock::Pinned(_))   => all,
        _ => false,
    })
}

/// Data block @i folded into the parity and freed, the rest of its bucket
/// zeroed first.
#[args_stored_once]
async fn zip_block(fs: &Fs, s: &StripeNew, w: &mut Working, i: usize, at: Resume<'_>) {
    let Working { new_stripe, parity, zipped, .. } = w;
    let parity = parity.as_mut().expect("the parity, checked by next_written()");
    zipped.set(i, true);

    let (dev, sectors_free) = {
        let mut l = s.lock();
        let l = &mut *l;
        new_stripe.copy_from(&l.new_stripe);
        let b = l.blocks[i].bucket().expect("a new data block's bucket");
        let buf = l.new_buf.as_mut().expect("a new stripe's buffer");
        if buf.has(i) {
            buf.move_block(i, parity, i);
        }
        (u32::from(b.id().dev()), b.sectors_free.get())
    };

    // no writer claimed it; the task mustn't wait on memory
    if let Err(e) = parity.alloc_block(fs, i, MemWait::Building) {
        s.err.set_first(e);
        return;
    }

    if sectors_free != 0 {
        let offset = {
            let rcu = read_lock();
            let ca = fs.dev_rcu(dev, &rcu).expect("an open bucket's device");
            u32::from(ca.mi.bucket_size()) - sectors_free
        };
        let start = (offset as usize) << 9;
        parity.block_mut(i)[start..start + ((sectors_free as usize) << 9)].fill(0);
        write_block(fs, s, new_stripe, parity, i, offset, sectors_free, "zeroing the rest of a data bucket", at).await;
    }

    fold_in(s, new_stripe, parity, i);
}

/// Block @i of @buf, @sectors from @offset, written to its bucket. An error
/// cancels the stripe.
#[allow(clippy::too_many_arguments)]
#[args_stored_once]
async fn write_block(fs: &Fs, s: &StripeNew, new_stripe: &StripeKey, buf: &mut StripeBuf, i: usize,
                     offset: u32, sectors: u32, what: &str, at: Resume<'_>) {
    let errs = {
        stack_pin_init!(let done = Gather::new());
        let mut io = BlockIo::<_, waiter::Async>::write(fs, buf, &done);
        io.submit_range(new_stripe.stripe(), i, offset, sectors);
        io.wait(at).await
    };
    errs.record(buf);
    if buf.failed_mask(PRE).any() {
        fs.log().err(message!("error creating stripe: error {what}"));
        s.err.set_first(fs.err(Errcode::ec_block_write));
    }
}

/// Data block @i, in the parity's buffer, folded into the parity and freed,
/// its checksums into the stripe's key.
fn fold_in(s: &StripeNew, new_stripe: &StripeKey, parity: &mut StripeBuf, i: usize) {
    parity.fold_block(new_stripe.stripe(), i);
    generate_block_checksums(&mut s.lock().new_stripe, parity, i);
    parity.free_block(i);
}

fn stripe_has_removing_dev(fs: &Fs, v: &Stripe<Validated>) -> bool {
    let rcu = read_lock();
    v.block_ptrs().iter().any(|p| fs.dev_rcu(p.dev().into(), &rcu).is_some_and(|ca| ca.removing()))
}

fn stripe_key_update(t: &TransAttempt<'_>, k: BkeySC<'_, Stripe<Validated>>) -> Result<(), BchError> {
    let fs = t.fs();
    let mut new = t.bkey_make_mut_noupdate(k)?;

    let opts = inode_opts::get_fs(fs, false);
    new.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_foreground, 0)?;

    let mut iter = BtreeIter::new(t, Btree::stripes, k.k.p.into(), BtreeIterFlags::INTENT);
    let old = iter.peek_slot(t)?.expect("a slot always has a key");
    if old.k.type_ != 0 {
        fs_inconsistent!(fs, "error creating stripe: got existing key\n{}", old.to_text(fs));
        return fs.throw(Errcode::EINVAL_ec_stripe_create_existing_key);
    }
    t.update(&iter, new, UpdateTriggerFlags::empty())
}

/// What the task works on, out from under the stripe's lock across its awaits.
struct Working {
    new_stripe:      StripeKey,
    parity:          Option<KBox<StripeBuf>>,
    /// The new data blocks folded in
    zipped:          StripeBlockMask,
    reuse:           Option<KBox<Reuse>>,
    res:             DiskReserved,
    old_block_map:   ArrayVec<u8, MAX_BLOCKS>,
    watermark:       Watermark,
}

impl Working {
    fn new() -> impl Init<Self> {
        init!(Working {
            new_stripe      <- StripeKey::empty(),
            parity:         None,
            zipped:         StripeBlockMask::ZERO,
            reuse:          None,
            res:            DiskReserved::default(),
            old_block_map:  ArrayVec::new(),
            watermark       <- init_zeroed(),
        })
    }

    fn take(&mut self, i: &mut Internal) {
        self.new_stripe.copy_from(&i.new_stripe);
        self.old_block_map   = i.old_block_map();
        self.watermark       = i.watermark;
        self.swap(i);
    }

    fn put_back(&mut self, i: &mut Internal) {
        i.new_stripe.copy_from(&self.new_stripe);
        self.swap(i);
    }

    fn swap(&mut self, i: &mut Internal) {
        core::mem::swap(&mut self.reuse, &mut i.reuse);
        core::mem::swap(&mut self.res, &mut i.res);
    }
}

#[args_stored_once]
async fn create(fs: &Fs, s: &StripeNew, w: &mut Working, at: Resume<'_>) -> Result<(), BchError> {
    // cancelled: a writer's IO failed, its head gave up on it, or the old
    // stripe couldn't be read
    if let Some(e) = s.err.load() {
        if !e.matches(Errno::EROFS) {
            fs.log().err(message!("error creating stripe: {e}"));
        }
        return Err(e);
    }
    assert!(s.lock().allocated, "creating stripe {}, not allocated", s.idx.load(SeqCst));

    w.take(&mut s.lock());
    let ret = create_taken(fs, w, at).await;
    w.put_back(&mut s.lock());
    ret
}

#[args_stored_once]
async fn create_taken(fs: &Fs, w: &mut Working, at: Resume<'_>) -> Result<(), BchError> {
    // Write refs on the blocks we write: not the old stripe's, which the fold
    // moved if it had to, and whose devices may be read-only or offline and
    // still hold them. Device removal is fenced by ->removing, not by these
    // refs.
    let mut cas: ArrayVec<DevIoRef<DevWriteRefKind>, MAX_BLOCKS> = ArrayVec::new();
    for ptr in &w.new_stripe.stripe().v().block_ptrs()[w.old_block_map.len()..] {
        let Some(ca) = fs.dev_get_ioref::<DevWriteRefKind>(ptr.dev().into()) else {
            return fs.throw(Errcode::stripe_create_device_offline);
        };
        cas.push(ca);
    }

    // dev_remove() sets ->removing before its data drop, then flushes
    // outstanding creates: what mustn't commit is a reused stripe's pointer
    // to it, after the removal walk has passed it.
    if stripe_has_removing_dev(fs, w.new_stripe.stripe().v()) {
        return fs.throw(Errcode::stripe_create_device_removing);
    }

    let (nr_data, nr_blocks) = {
        let v = w.new_stripe.stripe().v();
        (v.nr_data() as usize, usize::from(v.nr_blocks))
    };
    let Working { new_stripe, parity, reuse, old_block_map, watermark, res, .. } = w;

    // every data block's folded in: what's left is the parity
    let buf = parity.as_mut().expect("a new stripe's parity");
    generate_checksums(new_stripe, buf);

    let errs = {
        stack_pin_init!(let done = Gather::new());
        let mut io = BlockIo::<_, waiter::Async>::write(fs, buf, &done);
        for i in nr_data..nr_blocks {
            io.submit(new_stripe.stripe(), i);
        }
        io.wait(at).await
    };
    errs.record(buf);

    if buf.failed_mask(PRE).any() {
        fs.log().err(message!("error creating stripe: error writing redundancy buckets"));
        return fs.throw(Errcode::ec_block_write);
    }

    // Nothing past here reads it, and updating every extent can take a while
    *parity = None;

    let new = new_stripe.stripe();
    let old_idx = reuse.as_ref().map_or(0, |r| r.stripe.idx());
    let new_idx = new_stripe.idx();

    let mut op = BkeyI::<LoggedOpStripeUpdate>::blank();
    op.v.old_idx       = old_idx.into();
    op.v.new_idx       = new_idx.into();
    op.v.old_blocks_nr = old_block_map.len() as u8;
    op.v.old_block_map[..old_block_map.len()].copy_from_slice(old_block_map);

    let watermark = create_watermark(*watermark);
    let opts = CommitOpts::new().watermark(watermark).flags(CommitFlags::NO_CHECK_RW | CommitFlags::NO_ENOSPC);

    let res = DiskReservation { c: fs, r: core::mem::take(res) };
    fs.trans_commit_do(Some(&res), opts, |t| {
        stripe_key_update(t, new)?;
        logged_ops::start(t, op.as_mut())
    })?;

    let trans = btree_trans!(fs);
    let map = &old_block_map[..];
    let old = match reuse {
        Some(r) if !map.is_empty() => r.stripe.stripe(),
        _ => new,
    };
    let ret = stripe_update_extents(&trans, old, new, map, watermark);
    logged_ops::finish(&trans, op.as_ref(), ret, CommitOpts::new().watermark(watermark))?;

    // the trigger and the delete worker skip open stripes, and ours may have
    // emptied while we held them
    trans.commit_do(None, opts, |t| {
        if old_idx != 0 && old_idx != new_idx {
            stripe_delete(t, old_idx, true)?;
        }
        stripe_delete(t, new_idx, true)
    })
}

fn create_done(fs: &Fs, s: &StripeNew, ret: Result<(), BchError>) {
    let i = s.lock();
    let new = i.new_stripe.stripe();
    match ret {
        Err(e) => {
            s.err.set_first(e);
            fs.event_inc_trace(events::stripe_create_fail, |out| {
                prt!(out, "error {e}\n{}", new.to_text(fs));
            });
        }
        Ok(()) if i.reuse.is_some() => fs.event_inc_trace(events::stripe_reuse, |out| {
            let ov = i.reuse.as_ref().expect("just seen").stripe.stripe();
            prt!(out, "Reused {}/{} data blocks\n", i.old_block_map().len(), ov.v().nr_data());
            prt!(out, "\nOld: {}", ov.to_text(fs));
            prt!(out, "\nNew: {}", new.to_text(fs));
        }),
        Ok(()) => fs.event_inc_trace(events::stripe_create, |out| {
            prt!(out, "\n{}", new.to_text(fs));
        }),
    }
}

/// # Safety
/// It's in flight: every writer's io ref put, so nothing else has it.
unsafe fn teardown(s: &StripeNew) {
    s.release();
}

/// A stripe's task finishing: takes the stripe off the filesystem's list and
/// drops it.
pub(crate) struct StripeDone;

impl OwnerDone<StripeNew> for StripeDone {
    unsafe fn done(s: NonNull<StripeNew>) {
        // the filesystem outlives the stripe's box: see stripe_new.rs
        let fs: *const Fs = &**unsafe { s.as_ref() }.fs_ref();
        let fs = unsafe { &*fs };
        drop(new_stripes_take(fs, s));
        fs.ec.new_stripes_changed.wake();
    }
}
