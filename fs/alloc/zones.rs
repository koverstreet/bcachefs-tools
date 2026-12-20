// SPDX-License-Identifier: GPL-2.0

//! A zoned device's zones, read from its report at attach: which buckets
//! are sequential zones (a bucket is a zone), and which of those are empty.
//! Kept as two bitmaps in memory, one bit per bucket, read again at every
//! attach. Nothing is stored on disk: the device owns the state, and a
//! stored copy could go stale.
//!
//! A read-only or offline zone is never empty, so it needs no state. A
//! device with no sequential zone has no bitmaps.
//!
//! A bucket on a sequential zone is written by appends, which land where the
//! device puts them, not where the key says: the write fixes the pointers up
//! once they have (data/write.rs, write_land_ptrs()). It moves every pointer to
//! that device in the keys of the append, which are right only if a key has
//! one non-cached pointer to a device - as the replicas of a write are, each
//! on a device of its own.

use cstruct_macros::stable_enum;
use crate::errcode::{BchError, Errcode};
use crate::format::{DataType, SbLayout};
use crate::fs::{Dev, Fs};
use crate::util::rcu::read_lock;
use crate::os::blkdev::{self, BlockDevice};
use crate::sb::members::{DevReadRefKind, MemberCpu};
use crate::util::Printbuf;
use crate::{message, prt, sb_err_on};

/// A zone's type, as the block layer numbers them.
#[stable_enum(open)]
#[repr(u32)]
pub enum ZoneType {
    conventional = 1,
    seq_required = 2,
}

/// A zone's condition, as the block layer numbers them.
#[stable_enum(open)]
#[repr(u32)]
pub enum ZoneCond {
    not_wp = 0,
    empty  = 1,
}

/// One zone of a report: start, length and capacity in sectors, and its
/// type and condition.
#[derive(Clone, Copy, Debug)]
pub struct Zone {
    pub start:    u64,
    pub len:      u64,
    pub capacity: u64,
    pub ty:       ZoneType,
    pub cond:     ZoneCond,
}

/// @ca's zones, read from @bdev's report if it is zoned and has a sequential
/// one. The report is checked against @mi's bucket size (a zone must be a
/// bucket) and the superblocks of @layout.
pub(crate) fn zones_attach(fs: &Fs, ca: &Dev, bdev: &BlockDevice, mi: &MemberCpu, layout: &SbLayout,
                           err: &mut Printbuf) -> Result<(), BchError> {
    ca.zone_seq.free();
    ca.zone_empty.free();

    let Some(zone_sectors) = blkdev::zone_sectors(bdev) else { return Ok(()) };

    sb_err_on!(err, zone_sectors != u64::from(mi.bucket_size), dev_zones_invalid,
               "a zoned device has zones of {zone_sectors} sectors, and its buckets are {}\n", mi.bucket_size)?;

    let bucket_sectors = u64::from(mi.bucket_size);
    let ret = blkdev::report_zones(bdev, |z| {
        let b = z.start / bucket_sectors;
        if z.ty == ZoneType::seq_required && b < mi.nbuckets {
            sb_err_on!(err, z.capacity != z.len, dev_zones_invalid,
                       "zone {b} has a capacity of {} sectors, not its size of {}\n", z.capacity, z.len)?;
            ca.zone_seq.put(ca, b, true).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
            // userspace has no zone append and writes no zone: all zones are non-empty
            if z.cond == ZoneCond::empty && cfg!(kernel) {
                ca.zone_empty.put(ca, b, true).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
            }
        }
        Ok(())
    });

    let ret = match ret {
        Ok(ret) => ret,
        Err(e) => {
            prt!(err, "reading the zones of a device: {e}\n");
            Err(Errcode::dev_zones_invalid.into())
        }
    };
    if ret.is_err() || !ca.is_zoned() {
        ca.zone_seq.free();
        ca.zone_empty.free();
        return ret;
    }

    // superblocks are written in place, and a sequential zone cannot
    // support that
    let size = 1u64 << layout.sb_max_size_bits;
    for offset in layout.sb_offset[..usize::from(layout.nr_superblocks)].iter().map(|o| o.get()) {
        let (first, last) = (offset / bucket_sectors, (offset + size - 1) / bucket_sectors);
        if let Some(b) = (first..=last).filter(|&b| b < mi.nbuckets).find(|&b| ca.zone_seq.test(b)) {
            prt!(err, "the superblock at sector {offset} is in sequential zone {b}\n");
            ca.zone_seq.free();
            ca.zone_empty.free();
            return Err(Errcode::dev_zones_invalid.into());
        }
    }
    // a bucket on a sequential zone is only ever data: a btree node or the journal is written
    // at an offset it names, which an append doesn't keep
    if [DataType::journal, DataType::btree].into_iter().any(|t| mi.data_allowed.contains(t.into())) {
        prt!(err, "a zoned device holds user data only: its data_allowed has to be user\n");
        ca.zone_seq.free();
        ca.zone_empty.free();
        return Err(Errcode::dev_zones_invalid.into());
    }

    // a write is a whole number of blocks
    let append = blkdev::max_zone_append_sectors(bdev);
    let append = append - append % fs.block_sectors();
    if cfg!(kernel) && append == 0 {
        prt!(err, "a zoned device's max_zone_append_sectors is 0\n");
        ca.zone_seq.free();
        ca.zone_empty.free();
        return Err(Errcode::dev_zones_invalid.into());
    }
    ca.zone_append_sectors.set(append);
    ca.zone_max_segments.set(blkdev::max_segments(bdev));

    Ok(())
}

impl Dev {
    /// Whether it has a sequential zone.
    pub fn is_zoned(&self) -> bool {
        self.zone_seq.nr() != 0
    }

    /// Whether bucket @b is a sequential zone; no if it isn't zoned.
    pub fn zone_is_seq(&self, b: u64) -> bool {
        self.zone_seq.test(b)
    }

    /// Whether bucket @b's zone is empty. Only sequential zones can be.
    pub fn zone_is_empty(&self, b: u64) -> bool {
        self.zone_empty.test(b)
    }

    /// Bucket @b's zone is empty, or not.
    pub fn zone_set_empty(&self, b: u64, empty: bool) {
        self.zone_empty.put(self, b, empty).expect("allocating the zone bitmap");
    }

    /// @old_nbuckets..@new_nbuckets resized: the zone bitmaps grown to
    /// @new_nbuckets, and the zones of the new buckets read from the device.
    /// A shrink only shrinks the bitmaps.
    pub fn zones_resize(&self, old_nbuckets: u64, new_nbuckets: u64) -> Result<(), BchError> {
        self.zone_seq.resize(self, new_nbuckets).or_else(|_| self.fs().throw(Errcode::ENOMEM_dev_zones))?;
        self.zone_empty.resize(self, new_nbuckets).or_else(|_| self.fs().throw(Errcode::ENOMEM_dev_zones))?;
        if new_nbuckets <= old_nbuckets {
            return Ok(());
        }

        let Some(ca) = self.fs().dev_get_ioref::<DevReadRefKind>(u32::from(self.dev_idx)) else {
            return Err(Errcode::dev_zones_invalid.into());
        };
        let mut err = Printbuf::new();
        let bucket_sectors = u64::from(self.mi.bucket_size());
        let ret = blkdev::report_zones(ca.bdev(), |z| -> Result<(), BchError> {
            let b = z.start / bucket_sectors;
            if z.ty == ZoneType::seq_required && (old_nbuckets..new_nbuckets).contains(&b) {
                sb_err_on!(&mut err, z.capacity != z.len, dev_zones_invalid,
                           "zone {b} has a capacity of {} sectors, not its size of {}\n", z.capacity, z.len)?;
                self.zone_seq.put(self, b, true).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
                // userspace has no zone append and writes no zone: all zones are non-empty
                if z.cond == ZoneCond::empty && cfg!(kernel) {
                    self.zone_empty.put(self, b, true).map_err(|_| BchError::from(Errcode::ENOMEM_dev_zones))?;
                }
            }
            Ok(())
        });
        match ret {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => {
                prt!(&mut err, "reading the zones of a device: {e}\n");
                self.log().err(message!("{}", err.as_str()));
                Err(Errcode::dev_zones_invalid.into())
            }
        }
    }

    pub fn zones_to_text(&self, out: &mut Printbuf) {
        prt!(out, "sequential\t{}\nempty\t{}\nnbuckets\t{}\nappend_sectors\t{}\n",
             self.zone_seq.nr(), self.zone_empty.nr(), self.mi.get().nbuckets, self.zone_append_sectors.get());
    }
}

impl Fs {
    /// Whether any writable device has a sequential zone.
    pub fn has_sequential_zones(&self) -> bool {
        self.rw_devs_rcu(&read_lock()).any(Dev::is_zoned)
    }
}
