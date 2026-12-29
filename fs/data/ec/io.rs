// SPDX-License-Identifier: GPL-2.0

//! Stripe block IO, and what reads stripes: the read path's reconstruct, and
//! scrub.
//!
//! A round of block IO - the blocks a read or write does together - is a
//! BlockIo. It borrows the buffer's blocks apart and lends each bio its piece
//! of one, and is waited on, in a task or synchronously, before the buffer's
//! had back: a read borrows the buffer &mut, a write &, so everything a write
//! writes is in the buffer before it begins. A bio's endio doesn't touch the
//! buffer: its block's error goes into the round's Gather, and the wait hands
//! them back.

use crate::init::passes::{RecoveryPass, RunRecoveryPassFlags};
use crate::btree::bkey::{pos, BkeySC, BkeyV};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags};
use crate::c;
use crate::data::ec::format::Stripe;
use crate::data::extents::{ExtentPtrDecoded, ReadFlags};
use crate::data::extents_format::ExtentPtr;
use crate::sb::members_format::MemberErrorType;
use crate::data::ptrs::{BkeyVPtrs, Ptrs};
use crate::util::alloc::KBox;
use crate::data::ec::buf::{block_checksum, errs_only_dev_offline, errs_to_text, validate, Blocks, MemWait,
                           StripeBuf, POST, PRE};
use crate::data::ec::stripe::{ptr_matches_stripe, shape, StripeBlockMask, MAX_BLOCKS};
use crate::errcode::{AtomicError, Errcode, BchError};
use crate::fs::Fs;
use crate::init::error::{count_fsck_err, id};
use crate::init::passes;
use crate::data::dev_bio::DevBio;
use crate::sb::members::{BlockDev, DevIoRef, IoRefIdx, DevReadRefKind, DevWriteRefKind};
use crate::os::bio::{buf_bio_bytes, buf_nr_bvecs, Bio, BlkStatus, Buffer, Gathered, HoldsDev, MapBuf};
use crate::os::blkdev::BlockDevice;
use crate::util::gather::{Fold, Gather, NewAcc, Scope};
use crate::os::kernel::WRITE;
use crate::util::rcu::read_lock;
use crate::util::rcu_pending::RcuRealloc;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Resume, WaitSync, Waiter};
use crate::os::workqueue::Queue;
use crate::util::vstructs::Validated;
use crate::util::Printbuf;
use crate::{ratelimit, prt};
use core::pin::Pin;
use cstruct_macros::args_stored_once;
use pin_init::{pin_data, pin_init, stack_pin_init, PinInit};
use crate::format::{Bpos, Btree, DataType, Csum, CsumType};

#[derive(Clone, Copy, Default)]
pub struct BlockErrs([Option<BchError>; MAX_BLOCKS]);

impl Fold for BlockErrs {
    type Item = Self;
    type Acc = [AtomicError; MAX_BLOCKS];

    fn fold(acc: &Self::Acc, v: Self) {
        for (a, e) in acc.iter().zip(v.0) {
            if e.is_some() {
                a.store(e);
            }
        }
    }

    fn result(acc: &Self::Acc) -> Self {
        BlockErrs(core::array::from_fn(|i| acc[i].load()))
    }
}

impl NewAcc for BlockErrs {
    fn acc() -> impl PinInit<Self::Acc> {
        core::array::from_fn::<_, MAX_BLOCKS, _>(|_| AtomicError::new())
    }
}

impl BlockErrs {
    fn or(self, other: Self) -> Self {
        BlockErrs(core::array::from_fn(|i| self.0[i].or(other.0[i])))
    }

    /// Each block's last error, as C's endio left it.
    pub(crate) fn record(self, buf: &mut StripeBuf) {
        for (i, e) in self.0.into_iter().enumerate() {
            if e.is_some() {
                buf.err[PRE][i] = e;
            }
        }
    }
}

/// &mut [u8] to be read into, & to be written from: which way a round goes is
/// which it borrows.
pub(crate) trait RoundBuf: MapBuf + Sized + Send {
    type Rw: IoRefIdx;

    fn split_at(self, mid: usize) -> (Self, Self);
}

impl RoundBuf for &mut [u8] {
    type Rw = DevReadRefKind;

    fn split_at(self, mid: usize) -> (Self, Self) {
        self.split_at_mut(mid)
    }
}

impl RoundBuf for &[u8] {
    type Rw = DevWriteRefKind;

    fn split_at(self, mid: usize) -> (Self, Self) {
        <[u8]>::split_at(self, mid)
    }
}

#[pin_data]
#[repr(C)]
#[derive(cstruct_macros::RcuHead)]
pub struct EcBio<M: MapBuf> {
    /// For the endio's staleness check
    ptr: ExtentPtr,
    idx: u8,
    #[pin]
    #[rcu_head]
    dev: DevBio<Buffer<M>>,
}

crate::has_bio!(EcBio<M>, dev.bio, owns Buffer<M> where M: MapBuf);

// as reusable as its bio: nothing else of it is read under RCU
unsafe impl<M: MapBuf + Send> RcuRealloc for EcBio<M> {
    type Claim<'a> = () where Self: 'a;

    fn try_claim(&self) -> Option<()> {
        Some(())
    }
}

impl<M: MapBuf> HoldsDev for EcBio<M> {
    type Dev = BlockDev;

    fn hold(self: Pin<&mut Self>, ca: BlockDev) {
        self.project().dev.hold(ca)
    }

    fn release(self: Pin<&mut Self>) -> Option<BlockDev> {
        self.project().dev.release()
    }

    fn bdev(&self) -> &BlockDevice {
        self.dev.bdev()
    }
}

impl<M: MapBuf> Gathered<BlockErrs> for EcBio<M> {
    fn done(self: Pin<&mut Self>, status: Result<(), BlkStatus>) -> BlockErrs {
        let this = self.project();
        let (ca, _) = this.dev.end();
        let e = match status {
            Err(e) => Some(e.into()),
            Ok(()) if ca.dev_ptr_stale(this.ptr, &read_lock()) => Some(ca.fs().err(Errcode::stripe_read_ptr_stale)),
            Ok(()) => None,
        };
        let mut errs = BlockErrs::default();
        errs.0[usize::from(*this.idx)] = e;
        errs
    }
}

pub(crate) struct BlockIo<'a, M: RoundBuf, Wt: Waiter> {
    /// Its drop asserts it was waited on
    done:   Scope<'a, BlockErrs, Wt>,
    fs:     &'a Fs,
    blocks: Blocks<M>,
    /// Device offline or pointer stale at submit
    errs:   BlockErrs,
}

impl<'a, Wt: Waiter> BlockIo<'a, &'a mut [u8], Wt> {
    pub(crate) fn read(fs: &'a Fs, buf: &'a mut StripeBuf, done: &'a Gather<BlockErrs, Wt>) -> Self {
        Self::new(fs, buf.blocks_apart_mut(), done)
    }
}

impl<'a, Wt: Waiter> BlockIo<'a, &'a [u8], Wt> {
    pub(crate) fn write(fs: &'a Fs, buf: &'a StripeBuf, done: &'a Gather<BlockErrs, Wt>) -> Self {
        Self::new(fs, buf.blocks_apart(), done)
    }
}

impl<'a, M: RoundBuf + 'a, Wt: Waiter> BlockIo<'a, M, Wt>
where
    DevIoRef<M::Rw>: Into<BlockDev>,
{
    fn new(fs: &'a Fs, blocks: Blocks<M>, done: &'a Gather<BlockErrs, Wt>) -> Self {
        Self { done: Scope::new(done), fs, blocks, errs: BlockErrs::default() }
    }

    pub(crate) fn submit(&mut self, s: BkeySC<'_, Stripe<Validated>>, idx: usize) {
        let (offset, size) = (self.blocks.offset, self.blocks.size);
        self.submit_range(s, idx, offset, size)
    }

    /// Once per block per round. A device offline or a pointer stale is the
    /// block's error at once.
    pub(crate) fn submit_range(&mut self, s: BkeySC<'_, Stripe<Validated>>, idx: usize,
                               sector_offset: u32, sectors: u32) {
        let this = self;
        let fs = this.fs;
        let sh = shape(s);
        let (offset, size) = (this.blocks.offset, this.blocks.size);
        assert_eq!(sh.nr_blocks, this.blocks.nr_blocks, "a stripe buffer, handed a stripe of another width");
        let block = this.blocks.blocks[idx].take()
            .unwrap_or_else(|| panic!("IO to block {idx} of a stripe buffer without it, or twice in a round"));
        assert!(sector_offset >= offset && sector_offset + sectors <= offset + size,
                "IO to {sector_offset}+{sectors} of a stripe buffer of {offset}+{size}");

        let ptr = s.v().block_ptrs()[idx];
        let data_type = if (idx as u32) < sh.nr_data { DataType::user }
                        else { DataType::parity };

        let Some(ca) = fs.dev_get_ioref::<M::Rw>(ptr.dev().into()) else {
            this.errs.0[idx] = Some(fs.err(Errcode::stripe_read_device_offline));
            return;
        };
        if ca.dev_ptr_stale(&ptr, &read_lock()) {
            this.errs.0[idx] = Some(fs.err(Errcode::stripe_read_ptr_stale));
            return;
        }
        ca.io_done_add(M::Rw::RW, data_type, sectors.into());

        let opf = if M::Rw::RW == WRITE { c::req_op_REQ_OP_WRITE } else { c::req_op_REQ_OP_READ };
        let bytes = (sectors as usize) << 9;
        let start = ((sector_offset - offset) as usize) << 9;
        let (mut rest, _) = block.split_at(start).1.split_at(bytes);
        let set = &fs.ec.block_bioset;

        let mut done = 0;
        while done < bytes {
            // @start is a block's, not a page's: where each bio starts in its
            // page says how much it maps
            let (p, len) = rest.as_raw();
            let b = buf_bio_bytes(p, len);
            let nr_vecs = buf_nr_bvecs(p, b);
            let (chunk, tail) = rest.split_at(b);
            rest = tail;
            let bio = set.alloc_as::<EcBio<M>, BchError, _>(nr_vecs as u16, opf, |at| pin_init!(EcBio {
                ptr,
                idx: idx as u8,
                dev <- DevBio::new(at.init_from(|bio| Ok::<_, BchError>(Buffer::fill(bio, chunk)))),
            }? BchError)).expect("a bio from the stripe bioset's mempool");

            bio.submit_gathered(ca.clone().into(), ptr.offset() + u64::from(sector_offset) + (done >> 9) as u64,
                                this.done.get());
            done += b;
        }
    }
}

impl<M: RoundBuf> WaitSync for &mut BlockIo<'_, M, waiter::Sync> {
    type Output = BlockErrs;

    fn wait_sync(self, how: Sleep) -> BlockErrs {
        self.done.wait_sync(how).or(self.errs)
    }
}

impl<M: RoundBuf> BlockIo<'_, M, waiter::Async> {
    pub(crate) async fn wait(&mut self, at: Resume<'_>) -> BlockErrs {
        self.done.wait(at).await.or(self.errs)
    }
}

pub(crate) fn read_sync(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &mut StripeBuf, blocks: StripeBlockMask) {
    let errs = {
        stack_pin_init!(let done = Gather::new());
        let mut io = BlockIo::<_, waiter::Sync>::read(fs, buf, &done);
        for i in (blocks & shape(s).blocks()).iter_ones() {
            io.submit(s, i);
        }
        io.wait_sync(Sleep::IDLE)
    };
    errs.record(buf);
}

/// Sectors in granules that don't match or couldn't be read, the first
/// mismatch's checksums - expected, got - and the first read's error.
pub struct Scrubbed {
    pub bad_sectors: u64,
    pub mismatch:    Option<(Csum, Csum)>,
    pub read_err:    Option<BchError>,
}

/// Against the stripe's checksums, a granule at a time: parity, and data no
/// extent references any more, are still inputs to reconstruct, and nothing
/// else ever reads them. A granule that can't be read is counted, as one that
/// doesn't match is; a stale pointer is an error - the stripe was deleted or
/// reused under us - as is the device going offline.
pub fn scrub_block(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, block: usize) -> Result<Scrubbed, BchError> {
    let sh = shape(s);
    let mut ret = Scrubbed { bad_sectors: 0, mismatch: None, read_err: None };
    if sh.csum_type == CsumType::none {
        return Ok(ret);
    }
    let granularity = 1u32 << sh.csum_granularity_bits;

    let one: StripeBlockMask = [block].into_iter().collect();
    let mut buf = StripeBuf::new(fs, s, one, 0, granularity.min(sh.sectors), MemWait::Never)?;
    for offset in (0..sh.sectors).step_by(granularity as usize) {
        buf.slide(s, offset);
        read_sync(fs, s, &mut buf, one);

        if let Some(e) = buf.err[PRE][block] {
            if e.matches(Errcode::stripe_read_ptr_stale) || e.matches(Errcode::stripe_read_device_offline) {
                return Err(e);
            }
            ret.read_err.get_or_insert(e);
            ret.bad_sectors += u64::from(buf.size);
            continue;
        }

        let want = s.v().csums().ok_or_else(|| fs.err(Errcode::stripe_unknown_csum_type))?
            .get(block as u32, offset >> sh.csum_granularity_bits);
        let got = block_checksum(s, &buf, block as u32, offset);
        if want != got {
            ret.mismatch.get_or_insert((want, got));
            ret.bad_sectors += u64::from(buf.size);
        }
    }

    if ret.mismatch.is_some() {
        if let Some(ca) = fs.dev_get(s.v().block_ptrs()[block].dev().into()) {
            ca.io_error(MemberErrorType::checksum);
        }
    }
    Ok(ret)
}

/// @pick's extent reconstructed from the rest of its stripe into @bio, its
/// block having failed. What went wrong into @msg, for the read's error.
///
/// Staleness is checked under the locks the stripe was read with, the extent
/// still pointing into it in the same transaction: a live stripe pointing into
/// a reused bucket is an allocator inconsistency, open or not. After the IO,
/// validate() checks again, and there only an open stripe's stale pointer is
/// one: the key may have been deleted while the IO was in flight.
#[args_stored_once]
pub(crate) async fn read_extent(fs: &Fs, btree: Btree, data_pos: Bpos, bio: &mut Bio,
                                pick: &ExtentPtrDecoded, flags: ReadFlags, msg: &mut Printbuf)
    -> Result<(), BchError>
{
    let iter = c::bvec_iter { bi_sector: pick.ptr.offset(), ..bio.raw().bi_iter };
    let (key, mut buf, block) = reconstruct_start(fs, btree, data_pos, iter, pick, flags, msg)?;
    let errs = {
        stack_pin_init!(let done = Gather::new());
        let mut io = BlockIo::<_, waiter::Async>::read(fs, &mut buf, &done);
        {
            let s = BkeySC::from(&key).arm::<Stripe>().expect("a stripe, as looked up");
            for i in shape(s).blocks().iter_ones() {
                io.submit(s, i);
            }
        }
        io.wait(Resume::queue(Queue::system_dfl())).await
    };
    errs.record(&mut buf);
    reconstruct_finish(fs, &key, &mut buf, block, bio, iter, flags, msg)
}

fn reconstruct_start(fs: &Fs, btree: Btree, data_pos: Bpos, iter: c::bvec_iter,
                     pick: &ExtentPtrDecoded, flags: ReadFlags, msg: &mut Printbuf)
    -> Result<(BkeyBuf, KBox<StripeBuf>, usize), BchError>
{
    let ec = pick.ec.expect("reconstructing a read of an extent with no stripe");
    let found = {
        let trans = crate::btree_trans!(fs);
        trans.lockrestart_do(|t| {
            let mut iter = BtreeIter::new(t, btree, data_pos, BtreeIterFlags::empty());
            // @pick may have been moved to the part of the extent read: matched
            // by where its data starts, as narrow_crcs does
            let data_offset = data_pos.offset - u64::from(pick.crc.offset);
            let extent = iter.peek_slot(t)?;
            if !extent.is_some_and(|k| k.arm::<Ptrs>().is_some_and(|kp| kp.matches_ptr(fs, &pick.ptr, data_offset))) {
                return Ok(None);
            }

            let mut iter = BtreeIter::new(t, Btree::stripes, pos(0, ec.idx()), BtreeIterFlags::SLOTS);
            let Some(s) = iter.peek_slot(t)?.expect("a slot always has a key").arm::<Stripe>() else {
                return Ok(Some(None));
            };
            let key = BkeyBuf::from_key(s.as_sc());
            let mut stale = StripeBlockMask::default();
            let rcu = read_lock();
            for (i, p) in s.v().block_ptrs().iter().enumerate() {
                if fs.dev_rcu(p.dev().into(), &rcu).is_some_and(|ca| ca.dev_ptr_stale(p, &rcu)) {
                    stale.set(i, true);
                }
            }
            Ok(Some(Some((key, stale))))
        })
    };
    let (key, stale) = match found {
        Ok(Some(Some(found))) => found,
        Ok(None) => return Err(crate::data::read::stale(fs, flags)),
        _ => {
            prt!(msg, "error looking up stripe\n");
            return fs.throw(Errcode::stripe_reconstruct);
        }
    };

    let s = BkeySC::from(&key).arm::<Stripe>().expect("a stripe, as looked up");
    if !ptr_matches_stripe(s, ec, &pick.ptr) {
        prt!(msg, "pointer doesn't match stripe\n{}\n", s.to_text(fs));
        return fs.throw(Errcode::stripe_reconstruct);
    }

    let block = usize::from(ec.block());
    let sectors = iter.bi_size >> 9;
    let offset = (iter.bi_sector - s.v().block_ptrs()[block].offset()) as u32;
    if offset + sectors > u32::from(s.v().sectors.get()) {
        prt!(msg, "read is bigger than stripe\n{}\n", s.to_text(fs));
        return fs.throw(Errcode::stripe_reconstruct);
    }

    if stale.any() {
        let mut m = ratelimit!(fs.log()).msg();
        prt!(&mut m, "Stripe with stale pointer(s):\n{}", s.to_text(fs));
        count_fsck_err(fs, id::stale_dirty_ptr, &mut m);
        let _ = passes::run_explicit(fs, &mut m, RecoveryPass::check_allocations,
                                     RunRecoveryPassFlags::empty());
    }

    let Ok(mut buf) = StripeBuf::new(fs, s, shape(s).blocks(), offset, sectors, MemWait::Never) else {
        prt!(msg, "error allocating stripe data buffers\n{}\n", s.to_text(fs));
        return fs.throw(Errcode::stripe_reconstruct_enomem);
    };
    buf.stale = stale;
    Ok((key, buf, block))
}

fn reconstruct_finish(fs: &Fs, key: &BkeyBuf, buf: &mut StripeBuf, block: usize, bio: &mut Bio,
                      iter: c::bvec_iter, flags: ReadFlags, msg: &mut Printbuf) -> Result<(), BchError> {
    let s = BkeySC::from(key).arm::<Stripe>().expect("a stripe, as looked up");
    let (sectors, offset) = (iter.bi_size >> 9, (iter.bi_sector - s.v().block_ptrs()[block].offset()) as u32);

    // stale: the stripe was deleted or replaced and the extent has changed -
    // retried, as a direct read of a stale pointer is
    let ret = validate(fs, s, buf, false, shape(s).blocks());
    if ret.is_err_and(|e| e == BchError::from(Errcode::stripe_reconstruct_stale_race)) {
        return Err(crate::data::read::stale(fs, flags));
    }

    if ret.is_ok() {
        let from = ((offset - buf.offset) as usize) << 9;
        let src = &buf.block(block)[from..from + ((sectors as usize) << 9)];
        bio.range().copy_from(src);
    }

    if ret.is_ok() && errs_only_dev_offline(buf) {
        return Ok(());
    }

    errs_to_text(msg, fs, s, buf, false, shape(s).blocks());

    if buf.nr_failed(PRE) != 0 || buf.nr_failed(POST) != 0 {
        match ret {
            Err(e) => prt!(msg, "error: {e}\n"),
            Ok(()) => prt!(msg, "successful reconstruct\n"),
        }
    }
    ret
}
