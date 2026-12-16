// SPDX-License-Identifier: GPL-2.0

//! QCOW2 sparse image format — writer and reader.
//!
//! Used by `bcachefs dump` to create sparse metadata images and
//! `bcachefs undump` to convert them back to raw device images.

use std::ops::Range;
use std::os::fd::BorrowedFd;

use anyhow::{anyhow, Result};
use bcachefs_kernel::os::blkdev;
use crate::util::{ranges_sort_merge, read_exact_at, write_all_at};

// ---- Ranges helpers ----

pub type Ranges = Vec<Range<u64>>;

pub fn range_add(ranges: &mut Ranges, offset: u64, size: u64) {
    ranges.push(offset..offset + size);
}

fn ranges_roundup(ranges: &mut Ranges, block_size: u64) {
    for r in ranges.iter_mut() {
        r.start = r.start / block_size * block_size;
        r.end = r.end.next_multiple_of(block_size);
    }
}

pub fn ranges_sort(ranges: &mut Ranges) {
    ranges.sort_by_key(|r| r.start);
}

// ---- qcow2 format constants ----

const QCOW_MAGIC: u32 = (b'Q' as u32) << 24 | (b'F' as u32) << 16 | (b'I' as u32) << 8 | 0xfb;
const QCOW_VERSION: u32 = 2;
const QCOW_OFLAG_COPIED: u64 = 1 << 63;
const QCOW_MAX_L1_BYTES: u64 = 32 << 20;

// Header field offsets and sizes (all big-endian on disk):
//   magic:                  u32   @ 0
//   version:                u32   @ 4
//   backing_file_offset:    u64   @ 8
//   backing_file_size:      u32   @ 16
//   block_bits:             u32   @ 20
//   size:                   u64   @ 24
//   crypt_method:           u32   @ 32
//   l1_size:                u32   @ 36
//   l1_table_offset:        u64   @ 40
//   refcount_table_offset:  u64   @ 48
//   refcount_table_blocks:  u32   @ 56
//   nb_snapshots:           u32   @ 60
//   snapshots_offset:       u64   @ 64
const QCOW2_HDR_BYTES: usize = 72;

fn encode_header(buf: &mut [u8], magic: u32, version: u32, block_bits: u32,
                 size: u64, l1_size: u32, l1_table_offset: u64,
                 refcount_table_offset: u64, refcount_table_blocks: u32) {
    buf[0..4].copy_from_slice(&magic.to_be_bytes());
    buf[4..8].copy_from_slice(&version.to_be_bytes());
    buf[8..16].copy_from_slice(&0u64.to_be_bytes());       // backing_file_offset
    buf[16..20].copy_from_slice(&0u32.to_be_bytes());       // backing_file_size
    buf[20..24].copy_from_slice(&block_bits.to_be_bytes());
    buf[24..32].copy_from_slice(&size.to_be_bytes());
    buf[32..36].copy_from_slice(&0u32.to_be_bytes());       // crypt_method
    buf[36..40].copy_from_slice(&l1_size.to_be_bytes());
    buf[40..48].copy_from_slice(&l1_table_offset.to_be_bytes());
    buf[48..56].copy_from_slice(&refcount_table_offset.to_be_bytes());
    buf[56..60].copy_from_slice(&refcount_table_blocks.to_be_bytes());
    buf[60..64].copy_from_slice(&0u32.to_be_bytes());       // nb_snapshots
    buf[64..72].copy_from_slice(&0u64.to_be_bytes());       // snapshots_offset
}

fn read_be_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_be_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(buf[off..off + 8].try_into().unwrap())
}

// ---- Qcow2Image ----

fn l1_entries(image_size: u64, block_size: u32) -> u64 {
    image_size.div_ceil(block_size as u64 * (block_size as u64 / 8))
}

/// The smallest from @block_size up that qemu opens: undump writes whole
/// clusters, so a bigger one overwrites more of an existing file's data.
pub fn cluster_size(image_size: u64, block_size: u32) -> u32 {
    std::iter::successors(Some(block_size), |b| b.checked_mul(2))
        .find(|&b| l1_entries(image_size, b) * 8 <= QCOW_MAX_L1_BYTES)
        .expect("2G clusters map any u64 size")
}

pub struct Qcow2Image<'fd> {
    infd:       BorrowedFd<'fd>,
    outfd:      BorrowedFd<'fd>,
    image_size: u64,
    block_size: u32,
    l1_table:   Vec<u64>,
    l1_index:   Option<u32>,
    l2_table:   Vec<u64>,
    offset:     u64,
}

impl<'fd> Qcow2Image<'fd> {
    pub fn new(infd: BorrowedFd<'fd>, outfd: BorrowedFd<'fd>, block_size: u32) -> Result<Self> {
        assert!(block_size.is_power_of_two());

        let image_size = blkdev::size(infd)?;
        let block_size = cluster_size(image_size, block_size);
        let l2_size = block_size as u64 / 8;
        let l1_size = l1_entries(image_size, block_size) as usize;

        Ok(Qcow2Image {
            infd,
            outfd,
            image_size,
            block_size,
            l1_table:   vec![0u64; l1_size],
            l1_index:   None,
            l2_table:   vec![0u64; l2_size as usize],
            offset:     (QCOW2_HDR_BYTES as u64).next_multiple_of(block_size as u64),
        })
    }

    /// Borrowed fd of the input device, for callers that need to read
    /// directly (e.g. sanitize path).
    pub fn infd(&self) -> BorrowedFd<'_> {
        self.infd
    }

    fn write_raw(&mut self, buf: &[u8]) -> Result<()> {
        assert!(buf.len() as u64 % self.block_size as u64 == 0);
        write_all_at(self.outfd, buf, self.offset)?;
        self.offset += buf.len() as u64;
        Ok(())
    }

    fn flush_l2(&mut self) -> Result<()> {
        if let Some(idx) = self.l1_index.take() {
            let mut buf = vec![0u8; self.block_size as usize];
            for (i, &entry) in self.l2_table.iter().enumerate() {
                buf[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_be_bytes());
            }

            match self.l1_table[idx as usize] & !QCOW_OFLAG_COPIED {
                0 => {
                    self.l1_table[idx as usize] = self.offset | QCOW_OFLAG_COPIED;
                    self.write_raw(&buf)?;
                }
                offset => write_all_at(self.outfd, &buf, offset)?,
            }
        }
        Ok(())
    }

    /// The L2 table for @idx made the current one: as it was last flushed, if
    /// it was, for callers don't write in offset order.
    fn load_l2(&mut self, idx: u32) -> Result<()> {
        self.flush_l2()?;

        let mut buf = vec![0u8; self.block_size as usize];
        let offset = self.l1_table[idx as usize] & !QCOW_OFLAG_COPIED;
        if offset != 0 {
            read_exact_at(self.outfd, &mut buf, offset)?;
        }
        for (i, entry) in self.l2_table.iter_mut().enumerate() {
            *entry = read_be_u64(&buf, i * 8);
        }
        self.l1_index = Some(idx);
        Ok(())
    }

    fn add_l2(&mut self, src_blk: u64, dst_offset: u64) -> Result<()> {
        let l2_size = self.block_size as u64 / 8;
        let l1_index = (src_blk / l2_size) as u32;
        let l2_index = (src_blk % l2_size) as usize;

        if self.l1_index != Some(l1_index) {
            self.load_l2(l1_index)?;
        }

        self.l2_table[l2_index] = dst_offset | QCOW_OFLAG_COPIED;
        Ok(())
    }

    /// Write a buffer to the image, mapping src_offset blocks to the
    /// output position. buf.len() must be a multiple of block_size.
    pub fn write_buf(&mut self, buf: &[u8], src_offset: u64) -> Result<()> {
        let dst_offset = self.offset;
        self.write_raw(buf)?;

        let bs = self.block_size as u64;
        let nblocks = buf.len() as u64 / bs;
        for i in 0..nblocks {
            self.add_l2((src_offset + i * bs) / bs, dst_offset + i * bs)?;
        }
        Ok(())
    }

    /// Write ranges read from the input device to the image.
    /// Rounds up and merges the ranges in place.
    pub fn write_ranges(&mut self, ranges: &mut Ranges) -> Result<()> {
        ranges_roundup(ranges, self.block_size as u64);
        ranges_sort_merge(ranges);

        let bs = self.block_size as usize;
        let mut buf = vec![0u8; bs];

        for r in ranges.iter() {
            let mut src_offset = r.start;
            while src_offset < r.end {
                read_exact_at(self.infd, &mut buf, src_offset)?;
                self.write_buf(&buf, src_offset)?;
                src_offset += bs as u64;
            }
        }
        Ok(())
    }

    /// A refcount of 1 for every cluster written, and the refcounts' own:
    /// the table's offset, and its length in clusters.
    fn write_refcounts(&mut self) -> Result<(u64, u32)> {
        let bs = self.block_size as u64;
        let per_block = bs / 2;
        let used = self.offset / bs;

        let (mut blocks, mut table) = (0, 0);
        while blocks * per_block < used + blocks + table || table * bs < blocks * 8 {
            blocks = (used + blocks + table).div_ceil(per_block);
            table = (blocks * 8).div_ceil(bs);
        }
        let total = used + blocks + table;

        let table_offset = self.offset;
        let blocks_offset = table_offset + table * bs;
        let mut buf: Vec<u8> = (0..blocks).flat_map(|i| (blocks_offset + i * bs).to_be_bytes()).collect();
        buf.resize((table * bs) as usize, 0);
        self.write_raw(&buf)?;

        for i in 0..blocks {
            let nr = per_block.min(total - i * per_block) as usize;
            let mut buf = 1u16.to_be_bytes().repeat(nr);
            buf.resize(bs as usize, 0);
            self.write_raw(&buf)?;
        }
        Ok((table_offset, table as u32))
    }

    /// Finalize the image: flush pending L2 entries, write L1 table, refcounts
    /// and header. Consumes self.
    pub fn finish(mut self) -> Result<()> {
        self.flush_l2()?;

        // Write L1 table (big-endian)
        let l1_offset = self.offset;
        let l1_bytes: Vec<u8> = self.l1_table.iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        self.offset += (l1_bytes.len() as u64).next_multiple_of(self.block_size as u64);
        write_all_at(self.outfd, &l1_bytes, l1_offset)?;

        let (refcount_offset, refcount_clusters) = self.write_refcounts()?;

        // Write header
        let mut header_buf = vec![0u8; self.block_size as usize];
        encode_header(
            &mut header_buf,
            QCOW_MAGIC,
            QCOW_VERSION,
            self.block_size.trailing_zeros(),
            self.image_size,
            self.l1_table.len() as u32,
            l1_offset,
            refcount_offset,
            refcount_clusters,
        );
        write_all_at(self.outfd, &header_buf, 0)?;

        Ok(())
    }
}

/// Convert a qcow2 image back to a raw device image.
pub fn qcow2_to_raw(infd: BorrowedFd<'_>, outfd: BorrowedFd<'_>) -> Result<()> {
    let mut hdr_buf = [0u8; QCOW2_HDR_BYTES];
    read_exact_at(infd, &mut hdr_buf, 0)?;

    let magic = read_be_u32(&hdr_buf, 0);
    let version = read_be_u32(&hdr_buf, 4);
    if magic != QCOW_MAGIC {
        return Err(anyhow!("not a qcow2 image"));
    }
    if version != QCOW_VERSION {
        return Err(anyhow!("incorrect qcow2 version"));
    }

    let size = read_be_u64(&hdr_buf, 24);
    rustix::fs::ftruncate(outfd, size)?;

    let block_size = 1u32 << read_be_u32(&hdr_buf, 20);
    let l1_size = read_be_u32(&hdr_buf, 36) as usize;
    let l2_size = block_size as usize / 8;

    // Read L1 table
    let l1_offset = read_be_u64(&hdr_buf, 40);
    let mut l1_buf = vec![0u8; l1_size * 8];
    read_exact_at(infd, &mut l1_buf, l1_offset)?;

    let mut l2_buf = vec![0u8; block_size as usize];
    let mut data_buf = vec![0u8; block_size as usize];

    for i in 0..l1_size {
        let l1_entry = read_be_u64(&l1_buf, i * 8);
        if l1_entry == 0 {
            continue;
        }

        read_exact_at(infd, &mut l2_buf, l1_entry & !QCOW_OFLAG_COPIED)?;

        for j in 0..l2_size {
            let l2_entry = read_be_u64(&l2_buf, j * 8);
            let src_offset = l2_entry & !QCOW_OFLAG_COPIED;
            if src_offset == 0 {
                continue;
            }

            let dst_offset = (i as u64 * l2_size as u64 + j as u64) * block_size as u64;
            read_exact_at(infd, &mut data_buf, src_offset)?;
            write_all_at(outfd, &data_buf, dst_offset)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{ftruncate, memfd_create, MemfdFlags};
    use std::os::fd::{AsFd, OwnedFd};

    fn file(size: u64) -> OwnedFd {
        let fd = memfd_create(c"qcow2-test", MemfdFlags::CLOEXEC).unwrap();
        ftruncate(&fd, size).unwrap();
        fd
    }

    /// Each of @writes - offset and length - dumped from a device of @size, in
    /// that order, then undumped: the device's data there, zeroes elsewhere.
    fn round_trip(size: u64, block_size: u32, writes: &[(u64, usize)]) {
        let (dev, img, raw) = (file(size), file(0), file(0));
        let data = |offset: u64, len: usize| -> Vec<u8> {
            (offset..offset + len as u64).map(|i| (i / 512 % 251) as u8 + 1).collect()
        };

        let mut q = Qcow2Image::new(dev.as_fd(), img.as_fd(), block_size).unwrap();
        for &(offset, len) in writes {
            write_all_at(dev.as_fd(), &data(offset, len), offset).unwrap();
            q.write_ranges(&mut vec![offset..offset + len as u64]).unwrap();
        }
        q.finish().unwrap();
        qcow2_to_raw(img.as_fd(), raw.as_fd()).unwrap();

        for &(offset, len) in writes {
            let mut got = vec![0u8; len];
            read_exact_at(raw.as_fd(), &mut got, offset).unwrap();
            assert!(got == data(offset, len), "{len} bytes at {offset:#x} differ after the round trip");
        }
    }

    #[test]
    fn writes_out_of_order_keep_earlier_mappings() {
        round_trip(8 << 20, 4096, &[(0x10000, 8192), (5 << 20, 4096), (0x80000, 4096)]);
    }

    #[test]
    fn clusters_grow_only_past_qemus_l1_limit() {
        assert_eq!(cluster_size(128 << 30, 512), 512);
        assert_eq!(cluster_size((128 << 30) + 1, 512), 1024);
        assert_eq!(cluster_size(8 << 40, 4096), 4096);
        assert_eq!(cluster_size((8 << 40) + 1, 4096), 8192);
    }

    #[test]
    fn grown_clusters_round_trip() {
        let size = 235 << 30;
        round_trip(size, 512, &[(3584, 512), (1 << 20, 4096), (size - 4096, 4096), (4096, 512)]);
    }

    /// Every cluster of the file has a refcount of 1, and none past its end.
    #[test]
    fn refcounts_cover_the_file() {
        // at 512, a refcount block covers 256 clusters: on both sides of each
        for clusters in (1..40).chain(230..270).chain(16300..16400) {
            let (dev, img) = (file(64 << 20), file(0));
            let mut q = Qcow2Image::new(dev.as_fd(), img.as_fd(), 512).unwrap();
            q.write_buf(&vec![1u8; clusters * 512], 0).unwrap();
            q.finish().unwrap();

            let len = blkdev::size(img.as_fd()).unwrap();
            let mut f = vec![0u8; len as usize];
            read_exact_at(img.as_fd(), &mut f, 0).unwrap();

            let table = read_be_u64(&f, 48) as usize;
            let counts: Vec<u16> = (0..read_be_u32(&f, 56) as usize * 64)
                .map(|i| read_be_u64(&f, table + i * 8) as usize)
                .take_while(|&block| block != 0)
                .flat_map(|block| f[block..block + 512].chunks(2))
                .map(|c| u16::from_be_bytes(c.try_into().unwrap()))
                .collect();

            let nr = (len / 512) as usize;
            assert!(counts[..nr].iter().all(|&c| c == 1), "{clusters} clusters: one has no refcount");
            assert!(counts[nr..].iter().all(|&c| c == 0), "{clusters} clusters: a refcount past the end");
        }
    }
}
