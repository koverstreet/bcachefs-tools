// SPDX-License-Identifier: GPL-2.0

//! A bio to a device, holding the device's io ref for its IO - and a nocow
//! write's, the lock on the bucket it writes, or an append's, its extent's
//! number in its write's batch and the zone it's to: given to its IO by
//! BioBox::submit_gathered(), its end all in its endio - its latency, its
//! result accounted against the device, the bucket unlocked - and its failure
//! put to its gather there; an append's, where it landed, which the block
//! layer leaves in bi_sector - outside the zone it was sent to, it failed.

use core::pin::Pin;
use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering::Relaxed};

use cstruct_macros::MaybeZeroable;
use pin_init::{pin_data, pin_init, PinInit};

use crate::c;
use crate::sb::{members_format::MemberErrorType, members::BlockDev};
use crate::data_structures::array_vec::ArrayVec;
use crate::util::{gather::{Fold, NewAcc}, rcu_pending::RcuRealloc, Printbuf};
use crate::data::write::BatchDone;
use crate::data::write_replicas::{Landed, ReplicaDone};
use crate::os::kernel::{READ, WRITE};
use crate::os::time::{Instant, Local};
use crate::data::ptrs::dev_to_text;
use crate::errcode::{blk_status_to_bch_err, BchError, Errcode};
use crate::fs::Fs;
use crate::btree::bkey::pos;
use crate::data::nocow_locking::NocowKind;
use crate::os::bio::{AtEnd, Bio, BioOwns, BlkStatus, Data, Gathered, HoldsDev};
use crate::os::blkdev::BlockDevice;

fn is_write(op: u32) -> bool {
    op == c::req_op_REQ_OP_WRITE || op == c::req_op_REQ_OP_ZONE_APPEND
}

#[derive(Clone, Copy)]
pub enum Holding {
    Nothing,
    Nocow(u64),
    Append { extent: u16, zone: u64 },
}

#[pin_data]
#[repr(C)]
#[derive(cstruct_macros::RcuHead)]
pub struct DevBio<B: BioOwns = Data> {
    /* the bio's, from its submit till its end */
    ca:          Option<BlockDev>,
    submit_time: Instant<Local>,
    /* a write with data, not FUA, which the device may hold in its cache */
    unflushed:   bool,
    holding:     Holding,

    #[pin]
    #[rcu_head]
    pub bio:     Bio<B>,
}

crate::has_bio!(DevBio<B>, bio, owns B where B: BioOwns);

// as reusable as its bio: nothing else of it is read under RCU
unsafe impl<B: BioOwns + Send> RcuRealloc for DevBio<B> {
    type Claim<'a> = () where Self: 'a;

    fn try_claim(&self) -> Option<()> {
        Some(())
    }
}

impl<B: BioOwns> DevBio<B> {
    /// Made around @bio, where its bioset or its owner has it, for no device
    /// yet.
    pub fn new<E>(bio: impl PinInit<Bio<B>, E>) -> impl PinInit<Self, E> {
        Self::holding(Holding::Nothing, bio)
    }

    pub fn holding<E>(holding: Holding, bio: impl PinInit<Bio<B>, E>) -> impl PinInit<Self, E> {
        pin_init!(Self { ca: None, submit_time: pin_init::zeroed(), unflushed: false, holding, bio <- bio }? E)
    }

    /// Its end, in its endio: its latency and its result accounted against
    /// its device, and its nocow bucket unlocked - the device, and its
    /// status, for what else its owner looks at there.
    pub fn end(self: Pin<&mut Self>) -> (&BlockDev, c::blk_status_t) {
        self.at_end();
        let this = self.project();
        let ca = this.ca.as_ref().expect("a DevBio's end, with no device: it wasn't submitted");
        let status = this.bio.raw().bi_status;
        // by the op, not the ref's kind: a btree node write holds a read ref
        let ty = if is_write(this.bio.op()) { MemberErrorType::write } else { MemberErrorType::read };
        ca.account_io_status(ty, this.bio.status().err());
        if *this.unflushed {
            ca.write_unflushed();
        }
        if let Holding::Nocow(bucket) = core::mem::replace(this.holding, Holding::Nothing) {
            ca.fs().nocow_locks.unlock_bucket(pos(ca.dev_idx.into(), bucket), NocowKind::Update);
        }
        (ca, status)
    }
}

/// Its submit's io ref, from now - its bvecs and position set: held till the
/// bio's done.
impl<B: BioOwns> HoldsDev for DevBio<B> {
    type Dev = BlockDev;

    fn hold(self: Pin<&mut Self>, ca: BlockDev) {
        let this = self.project();
        *this.unflushed = is_write(this.bio.op()) && this.bio.raw().bi_iter.bi_size != 0 &&
            this.bio.opf() & c::REQ_FUA == 0;
        *this.submit_time = Instant::now();
        *this.ca = Some(ca);
    }

    fn release(self: Pin<&mut Self>) -> Option<BlockDev> {
        self.project().ca.take()
    }

    fn bdev(&self) -> &BlockDevice {
        self.ca.as_ref().expect("a DevBio's device, before it's submitted").bdev()
    }
}

/// Gathered alone - a flush's: its end is all of it.
impl<B: BioOwns> Gathered<()> for DevBio<B> {
    fn done(self: Pin<&mut Self>, _: Result<(), BlkStatus>) {
        self.end();
    }
}

/// The devices a gather of DevBios failed on, each with its first failure's
/// status: the first N.
#[derive(Default)]
pub struct DevErrs<const N: usize>(pub ArrayVec<(u8, c::blk_status_t), N>);

impl<const N: usize> DevErrs<N> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn failed(&self) -> impl Iterator<Item = (u8, c::blk_status_t)> + '_ {
        self.0.iter().copied()
    }

    pub fn contains(&self, dev: u8) -> bool {
        self.0.iter().any(|&(d, _)| d == dev)
    }

    pub fn errs(&self) -> impl Iterator<Item = (u8, BchError)> + '_ {
        self.failed().map(|(dev, status)| (dev, Self::err(status)))
    }

    fn err(status: c::blk_status_t) -> BchError {
        BchError::from(blk_status_to_bch_err(status))
    }

    /// The first failure that's the request's, not its device's.
    pub fn request_err(&self) -> Option<BchError> {
        self.errs().map(|(_, e)| e).find(|e| !e.matches(Errcode::blockdev_io_error))
    }

    /// Whether every device that failed had been removed.
    pub fn all_dev_removed(&self) -> bool {
        self.0.iter().all(|&(_, status)| Self::err(status).matches(Errcode::BLK_STS_REMOVED))
    }

    /// A line per device: its name, and its error.
    pub fn to_text(&self, out: &mut Printbuf, fs: &Fs) {
        let mut out = out.indent(2);
        for &(dev, status) in &self.0 {
            dev_to_text(&mut out, fs, dev);
            write!(out, " io: {}", Self::err(status));
            out.newline();
        }
    }
}

/// How many have failed, and each one's device and status, packed: zeroed,
/// none.
#[derive(MaybeZeroable)]
pub struct DevErrsAcc<const N: usize> {
    nr:   AtomicUsize,
    errs: [AtomicU16; N],
}

impl<const N: usize> Fold for DevErrs<N> {
    type Item = Option<(u8, c::blk_status_t)>;
    type Acc = DevErrsAcc<N>;

    fn fold(acc: &Self::Acc, v: Self::Item) {
        if let Some((dev, status)) = v {
            if let Some(e) = acc.errs.get(acc.nr.fetch_add(1, Relaxed)) {
                e.store(u16::from(dev) << 8 | u16::from(status), Relaxed);
            }
        }
    }

    fn result(acc: &Self::Acc) -> Self {
        let n = acc.nr.load(Relaxed).min(N);
        let mut errs = DevErrs::default();
        for (dev, status) in acc.errs[..n].iter().map(|e| e.load(Relaxed)).map(|e| ((e >> 8) as u8, e as u8)) {
            if !errs.contains(dev) {
                errs.0.push((dev, status));
            }
        }
        errs
    }
}

impl<const N: usize> NewAcc for DevErrs<N> {
    fn acc() -> impl PinInit<Self::Acc> {
        pin_init::init_zeroed()
    }
}

/// Gathered with others, its failure put: its device and status, if it
/// failed.
impl<B: BioOwns, const N: usize> Gathered<DevErrs<N>> for DevBio<B> {
    fn done(self: Pin<&mut Self>, _: Result<(), BlkStatus>) -> Option<(u8, c::blk_status_t)> {
        let (ca, status) = self.end();
        (status != 0).then_some((ca.dev_idx, status))
    }
}

impl<B: BioOwns> Gathered<BatchDone<'_>> for DevBio<B> {
    fn done(self: Pin<&mut Self>, _: Result<(), BlkStatus>) -> ReplicaDone {
        let (holding, sector) = (self.holding, self.bio.raw().bi_iter.bi_sector);
        let (ca, status) = self.end();
        match (status, holding) {
            (0, Holding::Append { extent, zone }) if ca.sector_to_bucket(sector) == ca.sector_to_bucket(zone) =>
                ReplicaDone::Landed(Landed { dev: ca.dev_idx, extent, sector }),
            (0, Holding::Append { .. }) => ReplicaDone::Failed(ca.dev_idx, c::BLK_STS_IOERR),
            (0, _) => ReplicaDone::Written,
            (s, _) => ReplicaDone::Failed(ca.dev_idx, s),
        }
    }
}

impl<B: BioOwns> AtEnd for DevBio<B> {
    fn at_end(&self) {
        if let Some(ca) = &self.ca {
            let rw = if is_write(self.bio.op()) { WRITE } else { READ };
            ca.io_latency_acct(self.submit_time, rw);
        }
    }
}
