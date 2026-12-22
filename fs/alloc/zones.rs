// SPDX-License-Identifier: GPL-2.0

/* DOC_LATEX(zoned-devices)
 * Zoned devices --- host-managed SMR hard drives, zoned SSDs --- are used
 * directly, with no translation layer in the drive: a bucket is a zone. The
 * bucket size defaults to the zone size, and has to be it. A zoned device has
 * no backup superblock at its end, which is usually a sequential zone, and no
 * superblock may be in one.
 *
 * A conventional zone is an ordinary bucket. A sequential zone can be written
 * only at its write pointer, from empty, so it's written by zone append: the
 * device places the data and returns where it went, and the extent's pointers
 * get their offsets from that when the write completes. Anything written at
 * an offset chosen beforehand --- btree nodes, journal entries, erasure coded
 * stripes, superblocks --- can't go there: sequential zones hold user data
 * only, and a zoned device's \texttt{data\_allowed} has to be user data alone,
 * so a filesystem with zoned devices needs one that isn't for its metadata.
 *
 * Nothing on a sequential zone is written in place. A \texttt{nocow} write to
 * data on one is copy-on-write; unwritten extents are never allocated on a
 * zoned device, and \texttt{fallocate} to a target with a sequential zone
 * makes a reservation instead. An append can't be split, so an extent written
 * to a sequential zone is no bigger than one append to the device takes.
 *
 * A zone is emptied by a zone reset, which is its discard: a bucket on a
 * sequential zone is reset when it's discarded, whatever the \texttt{discard}
 * option says. Which zones are empty isn't tracked, and after a crash or a
 * failed write a free bucket's zone may not be, so a zone is checked before
 * its first write and reset if it needs it. Once a write to a zone fails, the
 * block layer no longer knows its write pointer: nothing more is written to
 * it until it's reset. Sequential zones aren't allocated from until journal
 * replay is done, which may yet index data in a bucket that looks free, and
 * the userspace tools don't write them.
 *
 * Sequential zones whose capacity is less than their size aren't supported.
 * The zone layout isn't stored on disk --- the device owns it, and it's read
 * at mount --- and is shown in sysfs, in each device's \texttt{zones}.
 */

//! A zoned device's zones, read from its report at attach - all of them, as
//! a resize can't grow a device past its zones.
//!
//! The geometry is sparse: conventional zones, then sequential ones. A
//! ZoneRun is one run of zones alike, from its start bucket up to the next
//! run's; a device's runs are an eytzinger tree, looked up by bucket, and a
//! device with no sequential zone has none.
//!
//! AppendLimit is what one append to a device takes, in bytes and in
//! segments: fit() is how much of a range written in place, bounce() of a
//! buffer of bounce pages.
//!
//! An append's pointer, till it lands, holds as its offset its extent's
//! number in its write's batch, which can't be mistaken for a sector: bucket
//! 0 is always a superblock's. Its replica's result is where it Landed, which
//! the batch's Gather sets in the batch's keys as it lands: the extent's
//! keys' data back to back from there. A failed append's pointers go with the
//! rest of its replica's.
//!
//! An open bucket on a sequential zone is SEQ; ZONE_READY once its zone is
//! checked empty before the first write, under its write point's lock;
//! FAILED once a write to it fails - set without that lock, and spent when
//! its write point is next made up.

use crate::alloc::disk_groups::Target;
use crate::c;
use crate::data_structures::eytzinger::Eytzinger0;
use crate::errcode::{BchError, Errcode};
use crate::format::{DataType, DataTypes, SbLayout};
use crate::fs::{Dev, Fs, StateLockWrite};
use crate::locking::Guard as _;
use crate::util::alloc::Vec;
use crate::util::rcu::{read_lock, RcuArray};
use crate::os::bio::{pages, BioRange};
use crate::os::blkdev::{self, BlockDevice};
use crate::sb::members::{DevWriteRefKind, MemberCpu};
use crate::util::Printbuf;
use crate::util::errno::Errno;
use crate::{prt, sb_err_on};

#[derive(Clone, Copy, PartialEq, Eq, zerocopy_derive::FromZeros)]
pub struct ZoneRun {
    pub start: u64,
    pub seq:   bool,
}

pub type ZoneRuns = RcuArray<ZoneRun>;

#[derive(Clone, Copy)]
pub struct AppendLimit {
    pub sectors:  u32,
    pub segments: u32,
}

impl AppendLimit {
    pub fn min(self, o: Self) -> Self {
        AppendLimit { sectors: self.sectors.min(o.sectors), segments: self.segments.min(o.segments) }
    }

    fn bytes(&self) -> u32 {
        self.sectors.min(u32::MAX >> 9) << 9
    }

    pub fn fit(&self, data: BioRange<'_>, block_bytes: u32) -> u32 {
        let n = data.first_segments_len(self.segments).min(self.bytes());
        n - n % block_bytes
    }

    pub fn bounce(&self, block_bytes: u32) -> u32 {
        let n = self.bytes().min(pages::max_size(self.segments.min(c::BIO_MAX_VECS) as u16) as u32);
        n - n % block_bytes
    }
}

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

pub(crate) fn zones_attach(fs: &Fs, state: &StateLockWrite<'_>, ca: &Dev, bdev: &BlockDevice, mi: &MemberCpu,
                           layout: &SbLayout, err: &mut Printbuf) -> Result<(), BchError> {
    let ret = zones_attach_read(fs, ca, bdev, mi, layout, err);
    let runs = ret.as_deref().unwrap_or(&[]);
    state.writer_of(&ca.zones).rebuild(runs.len(), |t| t.copy_from_slice(runs))
        .or_else(|_| fs.throw(Errcode::ENOMEM_dev_zones))?;
    ca.zoned.set(!runs.is_empty());
    ret.map(|_| ())
}

fn zones_attach_read(fs: &Fs, ca: &Dev, bdev: &BlockDevice, mi: &MemberCpu, layout: &SbLayout,
                     err: &mut Printbuf) -> Result<Vec<ZoneRun>, BchError> {
    if blkdev::zone_sectors(bdev).is_none() {
        return Ok(Vec::new());
    }
    let bucket_sectors = u64::from(mi.bucket_size);
    let nbuckets = blkdev::capacity(bdev) / bucket_sectors;
    let runs = zones_read(Zones::new(0, |s, b| blkdev::report_zones(bdev, s, b)), bucket_sectors, nbuckets, err)?;
    zones_check(&runs, bucket_sectors, nbuckets, mi.data_allowed, layout, err)?;
    if runs.is_empty() {
        return Ok(runs);
    }

    let append = AppendLimit { sectors: blkdev::max_zone_append_sectors(bdev), segments: blkdev::max_segments(bdev) };
    if cfg!(kernel) && append.bounce(fs.block_bytes() as u32) == 0 {
        prt!(err, "a zoned device's appends take less than a block: {} sectors, {} segments\n",
             append.sectors, append.segments);
        return Err(Errcode::dev_zones_invalid.into());
    }
    ca.zone_append_sectors.set(append.sectors);
    ca.zone_append_segments.set(append.segments);

    Ok(runs)
}

impl Dev {
    pub fn is_zoned(&self) -> bool {
        self.zoned.get()
    }

    pub fn zone_is_seq(&self, b: u64) -> bool {
        self.zoned.get() && self.zones.with(|runs| run_of(runs, b).is_some_and(|r| r.seq))
    }

    pub fn zone_append(&self) -> AppendLimit {
        AppendLimit { sectors: self.zone_append_sectors.get(), segments: self.zone_append_segments.get() }
    }

    pub fn zone_make_empty(&self, b: u64) -> Result<(), BchError> {
        let Some(ca) = self.fs().dev_get_ioref::<DevWriteRefKind>(u32::from(self.dev_idx)) else {
            return Err(Errcode::device_offline.into());
        };
        let sector = self.bucket_to_sector(b);
        let mut z = Vec::with_capacity(1).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
        blkdev::report_zones(ca.bdev(), sector, &mut z)?;
        if z.first().is_none_or(|z| u32::from(z.cond) != c::blk_zone_cond_BLK_ZONE_COND_EMPTY) {
            blkdev::zone_reset(ca.bdev(), sector)?;
        }
        Ok(())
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
        prt!(out, "append_sectors\t{}\nappend_segments\t{}\n",
             self.zone_append_sectors.get(), self.zone_append_segments.get());
    }
}

impl Fs {
    pub fn target_has_sequential_zones(&self, target: Target) -> bool {
        let devs = self.target_rw_devs(DataType::user, target);
        self.devs_rcu_in(devs.iter_ones(), &read_lock()).any(Dev::is_zoned)
    }
}
