// SPDX-License-Identifier: GPL-2.0

//! A zoned device's zones, read from its report at attach - all of them, as a
//! resize can't grow a device past its zones. On a zoned device a bucket is a
//! zone.
//!
//! The geometry - whether a zone is sequential, written only by append - is
//! sparse: it comes in runs, conventional zones, then the sequential ones. A
//! ZoneRun is one, from its start bucket up to the next run's; a device's
//! runs are an eytzinger tree, looked up by bucket. A device that isn't zoned
//! has none. A sequential zone's capacity, the sectors of it that can be
//! written, has to be its size.
//!
//! A sequential zone is written only at its write pointer, from empty, by zone
//! append: the device puts the data there and says where. So it holds user
//! data only - btree nodes, journal entries, stripe blocks and superblocks are
//! written at offsets they name - and nothing on it is written in place: no
//! nocow, no unwritten extents (fallocate reserves instead). Userspace writes
//! none. An append can't be split, so a write to one is bounced into a bio made
//! to fit: the device's append limit, what its queue's segments hold of bounce
//! bvecs, in whole blocks.
//!
//! Which zones are empty isn't kept: a free bucket's zone usually is, reset as
//! the bucket was discarded (alloc/discard.rs, whatever the discard option
//! says) - but not always: a crash, or an open bucket closed with what was
//! written to it never indexed (a write that failed, a data move that raced),
//! leaves a free bucket on a written zone. So a newly opened bucket's zone is
//! checked before its first write, under its write point's lock, and reset if
//! it isn't empty; the reset ahead of time is so that this rarely waits for
//! one. None is opened till journal replay is done, which may yet index data
//! in a bucket that looks free.
//!
//! A failed write leaves the zone's write pointer unknown to the block layer,
//! which fails every write to it after: its open bucket is FAILED - set
//! without the write point's lock - and spent when its write point is next
//! made up.
//!
//! None of it is stored on disk: the device owns it, and a stored copy could
//! go stale.

use crate::c;
use crate::data_structures::eytzinger::Eytzinger0;
use crate::errcode::{BchError, Errcode};
use crate::format::{DataType, DataTypes, SbLayout};
use crate::fs::{Dev, StateLockWrite};
use crate::locking::Guard as _;
use crate::util::alloc::Vec;
use crate::util::rcu::{read_lock, RcuArray};
use crate::os::blkdev::{self, BlockDevice};
use crate::sb::members::MemberCpu;
use crate::util::Printbuf;
use crate::util::errno::Errno;
use crate::{prt, sb_err_on};

#[derive(Clone, Copy, PartialEq, Eq, zerocopy_derive::FromZeros)]
pub struct ZoneRun {
    pub start: u64,
    pub seq:   bool,
}

pub type ZoneRuns = RcuArray<ZoneRun>;

fn run_of(runs: &[ZoneRun], b: u64) -> Option<ZoneRun> {
    Eytzinger0::find_le_by(runs, |r| r.start.cmp(&b)).map(|i| runs[i])
}

pub struct Zones<R> {
    report: R,
    sector: Option<u64>,
    batch:  Vec<c::blk_zone>,
    next:   usize,
}

impl<R: FnMut(u64, &mut Vec<c::blk_zone>) -> Result<(), Errno>> Zones<R> {
    pub fn new(sector: u64, report: R) -> Self {
        Zones { report, sector: Some(sector), batch: Vec::new(), next: 0 }
    }
}

impl<R: FnMut(u64, &mut Vec<c::blk_zone>) -> Result<(), Errno>> Iterator for Zones<R> {
    type Item = Result<c::blk_zone, Errno>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next == self.batch.len() {
            let sector = self.sector.take()?;
            self.next = 0;
            self.batch.clear();
            if self.batch.capacity() == 0 {
                match Vec::with_capacity(64) {
                    Ok(b)  => self.batch = b,
                    Err(_) => return Some(Err(Errno::ENOMEM)),
                }
            }
            if let Err(e) = (self.report)(sector, &mut self.batch) {
                self.batch.clear();
                return Some(Err(e));
            }
            self.sector = self.batch.last().map(|l| l.start + l.len);
        }
        let z = *self.batch.get(self.next)?;
        self.next += 1;
        Some(Ok(z))
    }
}

pub fn zones_read(zones: impl Iterator<Item = Result<c::blk_zone, Errno>>, bucket_sectors: u64, nbuckets: u64,
                  err: &mut Printbuf) -> Result<Vec<ZoneRun>, BchError>
{
    let mut runs = Vec::<ZoneRun>::new();

    for z in zones {
        let z = z.or_else(|e| {
            prt!(err, "reading the zones of a device: {e}\n");
            Err(Errcode::dev_zones_invalid)
        })?;
        let b = z.start / bucket_sectors;
        if b >= nbuckets {
            break;
        }

        sb_err_on!(err, z.len != bucket_sectors, dev_zones_invalid,
                   "zone {b} is {} sectors and a bucket {bucket_sectors}: on a zoned device the zones are buckets, \
                    so the bucket size has to be the zone size\n", z.len)?;

        let seq = u32::from(z.type_) == c::blk_zone_type_BLK_ZONE_TYPE_SEQWRITE_REQ;
        sb_err_on!(err, seq && z.capacity != z.len, dev_zones_invalid,
                   "zone {b} has a capacity of {} sectors, not its size of {}\n", z.capacity, z.len)?;

        if runs.last().is_none_or(|l| l.seq != seq) {
            runs.push(ZoneRun { start: b, seq }).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
        }
    }

    if !runs.iter().any(|r| r.seq) {
        return Ok(Vec::new());
    }
    Eytzinger0::sort_by(&mut runs, |l, r| l.start.cmp(&r.start));
    Ok(runs)
}

pub fn zones_check(runs: &[ZoneRun], bucket_sectors: u64, nbuckets: u64, data_allowed: DataTypes,
                   layout: &SbLayout, err: &mut Printbuf) -> Result<(), BchError> {
    if runs.is_empty() {
        return Ok(());
    }

    let size = 1u64 << layout.sb_max_size_bits;
    for offset in layout.sb_offset[..usize::from(layout.nr_superblocks)].iter().map(|o| o.get()) {
        let (first, last) = (offset / bucket_sectors, (offset + size - 1) / bucket_sectors);
        if let Some(b) = (first..=last).filter(|&b| b < nbuckets).find(|&b| run_of(runs, b).is_some_and(|r| r.seq)) {
            prt!(err, "the superblock at sector {offset} is in sequential zone {b}\n");
            return Err(Errcode::dev_zones_invalid.into());
        }
    }
    if [DataType::journal, DataType::btree].into_iter().any(|t| data_allowed.contains(t.into())) {
        prt!(err, "a zoned device holds user data only: its data_allowed has to be user\n");
        return Err(Errcode::dev_zones_invalid.into());
    }
    Ok(())
}

pub(crate) fn zones_attach(state: &StateLockWrite<'_>, ca: &Dev, bdev: &BlockDevice, mi: &MemberCpu,
                           layout: &SbLayout, err: &mut Printbuf) -> Result<(), BchError> {
    let ret = zones_attach_read(bdev, mi, layout, err);
    let runs = ret.as_deref().unwrap_or(&[]);
    state.writer_of(&ca.zones).rebuild(runs.len(), |t| t.copy_from_slice(runs))
        .or_else(|_| ca.fs().throw(Errcode::ENOMEM_dev_zones))?;
    ca.zoned.set(!runs.is_empty());
    ret.map(|_| ())
}

fn zones_attach_read(bdev: &BlockDevice, mi: &MemberCpu, layout: &SbLayout, err: &mut Printbuf)
    -> Result<Vec<ZoneRun>, BchError>
{
    if blkdev::zone_sectors(bdev).is_none() {
        return Ok(Vec::new());
    }
    let bucket_sectors = u64::from(mi.bucket_size);
    let nbuckets = blkdev::capacity(bdev) / bucket_sectors;
    let runs = zones_read(Zones::new(0, |s, b| blkdev::report_zones(bdev, s, b)), bucket_sectors, nbuckets, err)?;
    zones_check(&runs, bucket_sectors, nbuckets, mi.data_allowed, layout, err)?;
    Ok(runs)
}

impl Dev {
    pub fn is_zoned(&self) -> bool {
        self.zoned.get()
    }

    pub fn zone_is_seq(&self, b: u64) -> bool {
        self.zoned.get() && self.zones.with(|runs| run_of(runs, b).is_some_and(|r| r.seq))
    }

    pub fn zones_to_text(&self, out: &mut Printbuf) {
        let rcu = read_lock();
        let runs = self.zones.read(&rcu);
        let nbuckets = self.mi.get().nbuckets;
        let tree = Eytzinger0::of(runs);
        let end = |i| tree.next(i).map_or(nbuckets, |n| runs[n].start);

        let seq: u64 = tree.iter().filter(|&i| runs[i].seq).map(|i| end(i) - runs[i].start).sum();
        prt!(out, "sequential\t{seq}\nnbuckets\t{nbuckets}\n");
        for i in tree.iter() {
            prt!(out, "{}-{}\t{}\n", runs[i].start, end(i), if runs[i].seq { "sequential" } else { "conventional" });
        }
    }
}
