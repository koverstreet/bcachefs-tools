// SPDX-License-Identifier: GPL-2.0

//! A bio to a device, holding the device's io ref for its IO - and a nocow
//! write's, the lock on the bucket it writes: given to its IO by
//! BioBox::submit_gathered(), its end all in its endio - its latency, its
//! result accounted against the device, the bucket unlocked - and its failure
//! put to its gather there.

use core::pin::Pin;
use core::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering::Relaxed};

use pin_init::{pin_data, pin_init, PinInit};

use crate::c;
use crate::sb::{members_format::MemberErrorType, members::BlockDev};
use crate::data_structures::array_vec::ArrayVec;
use crate::util::{alloc::{arc_new, Arc, Vec}, gather::Fold, rcu_pending::RcuRealloc, Printbuf};
use crate::os::kernel::{local_clock, READ, WRITE};
use crate::data::ptrs::{dev_to_text, IoFailures};
use crate::errcode::{blk_status_to_bch_err, BchError, Errcode};
use crate::fs::Fs;
use crate::btree::bkey::pos;
use crate::data::nocow_locking::NocowKind;
use crate::os::bio::{AtEnd, Bio, BioOwns, BlkStatus, Data, Gathered, HoldsDev};
use crate::os::blkdev::BlockDevice;

/// Whether @op counts as a write in the device's accounting. A zone
/// append does.
fn is_write(op: u32) -> bool {
    op == c::req_op_REQ_OP_WRITE || op == c::req_op_REQ_OP_ZONE_APPEND
}

/// Where a zone append landed. The device picks the sector and reports it
/// in the bio's bi_sector as the bio ends. Kept for the write to read once
/// the append is done; the value is stored in the bio's endio.
///
/// The keys it is the data of have 0 for their pointers to it, until the
/// write fills in where each one's data went: the append's landing, and the
/// key's place in the append. Nothing is predicted of where the device puts
/// it.
pub struct Landing {
    pub dev:       u8,
    /// Its zone: it must land inside it
    pub zone:      core::ops::Range<u64>,
    /// Its length in sectors
    pub sectors:   u64,
    /// The batch's key that the first of @starts is in
    pub first_key: usize,
    /// Where each key's data is in the append, in sectors from its start
    pub starts:    Vec<u32>,
    landed:        AtomicU64,
}

impl Landing {
    const NOT_YET: u64 = u64::MAX;

    fn new(dev: u8, zone: core::ops::Range<u64>, sectors: u64, first_key: usize, starts: Vec<u32>) -> Self {
        assert!(!starts.is_empty(), "a landing with no keys in it");
        Landing { dev, zone, sectors, first_key, starts, landed: AtomicU64::new(Self::NOT_YET) }
    }

    /// Where batch key @i's data is in the append, if it is one of its keys.
    fn start_for_key(&self, i: usize) -> Option<u64> {
        self.starts.get(i.checked_sub(self.first_key)?).map(|&s| u64::from(s))
    }

    /// Where it landed. None if it failed or isn't done yet.
    pub fn landed(&self) -> Option<u64> {
        Some(self.landed.load(Relaxed)).filter(|&l| l != Self::NOT_YET)
    }

    /// Whether it landed in its zone, all of it: one bio is one append, and
    /// an append cannot cross its zone's end. Checked anyway: two compares,
    /// and it catches a landing stamped with the wrong zone.
    pub fn in_zone(&self) -> bool {
        self.landed().is_some_and(|l| self.zone.start <= l && l + self.sectors <= self.zone.end)
    }

    /// Where batch key @key_idx's pointer on @dev goes, if this is that
    /// append's landing and it landed in its zone.
    fn offset_for(&self, key_idx: usize, dev: u8) -> Option<u64> {
        (self.dev == dev && self.in_zone())
            .then(|| self.landed().zip(self.start_for_key(key_idx)).map(|(l, s)| l + s))
            .flatten()
    }
}

/// The landings of a write's appends, in submit order.
pub struct Landings(Vec<Arc<Landing>>);

impl Landings {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Landing>> {
        self.0.iter()
    }

    /// Make a landing for an append, recording it: None if memory ran out.
    pub fn push(&mut self, dev: u8, zone: core::ops::Range<u64>, sectors: u64, first_key: usize,
                starts: &[u32]) -> Option<Arc<Landing>> {
        let mut v = Vec::new();
        v.extend_from_slice(starts).ok()?;
        let landing = arc_new(Landing::new(dev, zone, sectors, first_key, v)).ok()?;
        self.0.push(Arc::clone(&landing)).ok()?;
        Some(landing)
    }

    /// Where key @key_idx's pointer on @dev goes, if its append landed in
    /// its zone.
    pub fn offset_for(&self, key_idx: usize, dev: u8) -> Option<u64> {
        self.0.iter().find_map(|l| l.offset_for(key_idx, dev))
    }
}

impl Default for Landings {
    fn default() -> Self {
        Self::new()
    }
}

#[pin_data]
#[repr(C)]
#[derive(cstruct_macros::RcuHead)]
pub struct DevBio<B: BioOwns = Data> {
    /* the bio's, from its submit till its end */
    ca:          Option<BlockDev>,
    submit_time: u64,
    /* a write with data, not FUA, which the device may hold in its cache */
    unflushed:   bool,
    nocow:       Option<u64>,
    /* an append's landing, stored in its endio */
    landing:     Option<Arc<Landing>>,

    #[pin]
    #[rcu_head]
    pub bio:     Bio<B>,
}

crate::has_bio!(DevBio<B>, bio, owns B where B: BioOwns);

// as reusable as its bio: nothing else of it is read under RCU
unsafe impl<B: BioOwns> RcuRealloc for DevBio<B> {
    type Claim<'a> = () where Self: 'a;

    fn try_claim(&self) -> Option<()> {
        Some(())
    }
}

impl<B: BioOwns> DevBio<B> {
    /// Made around @bio, where its bioset or its owner has it, for no device
    /// yet.
    pub fn new<E>(bio: impl PinInit<Bio<B>, E>) -> impl PinInit<Self, E> {
        Self::holding(None, None, bio)
    }

    /// A nocow write's, holding @nocow's lock - a bucket of the device it's
    /// submitted to - till its end; or an append's, with its landing
    /// in @landing.
    pub fn holding<E>(nocow: Option<u64>, landing: Option<Arc<Landing>>, bio: impl PinInit<Bio<B>, E>)
        -> impl PinInit<Self, E>
    {
        pin_init!(Self { ca: None, submit_time: 0, unflushed: false, nocow, landing, bio <- bio }? E)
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
        ca.account_io_result(ty, status == 0);
        if *this.unflushed {
            ca.write_unflushed();
        }
        // on completion the block layer reports the append's sector in bi_sector
        if let (0, Some(landing)) = (status, this.landing.take()) {
            landing.landed.store(this.bio.raw().bi_iter.bi_sector, Relaxed);
        }
        if let Some(bucket) = this.nocow.take() {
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
        *this.submit_time = local_clock();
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

/// The devices a gather of DevBios failed on, and their status: the first N.
#[derive(Default)]
pub struct DevErrs<const N: usize>(pub ArrayVec<(u8, c::blk_status_t), N>);

impl<const N: usize> DevErrs<N> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn failed(&self) -> impl Iterator<Item = (u8, c::blk_status_t)> + '_ {
        self.0.iter().copied()
    }

    pub fn failures(&self, fs: &Fs) -> IoFailures {
        let mut failed = IoFailures::default();
        for (dev, status) in self.failed() {
            failed.set_blk_status(fs, dev.into(), status);
        }
        failed
    }

    fn err(status: c::blk_status_t) -> BchError {
        BchError::from(blk_status_to_bch_err(status))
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

impl<const N: usize> Fold for DevErrs<N> {
    type Item = Option<(u8, c::blk_status_t)>;
    /// How many have failed, and each one's device and status, packed
    type Acc = (AtomicUsize, [AtomicU16; N]);

    fn acc() -> impl PinInit<Self::Acc> {
        (AtomicUsize::new(0), core::array::from_fn(|_| AtomicU16::new(0)))
    }

    fn fold(acc: &Self::Acc, v: Self::Item) {
        if let Some((dev, status)) = v {
            if let Some(e) = acc.1.get(acc.0.fetch_add(1, Relaxed)) {
                e.store(u16::from(dev) << 8 | u16::from(status), Relaxed);
            }
        }
    }

    fn result(acc: &Self::Acc) -> Self {
        let n = acc.0.load(Relaxed).min(N);
        DevErrs(acc.1[..n].iter().map(|e| e.load(Relaxed)).map(|e| ((e >> 8) as u8, e as u8)).collect())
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

impl<B: BioOwns> AtEnd for DevBio<B> {
    fn at_end(&self) {
        if let Some(ca) = &self.ca {
            let rw = if is_write(self.bio.op()) { WRITE } else { READ };
            ca.io_latency_acct(self.submit_time, rw);
        }
    }
}
