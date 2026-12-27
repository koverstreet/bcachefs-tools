// SPDX-License-Identifier: GPL-2.0

//! Reserving for writing folios back, and dirtying them: a folio's sectors
//! each hold the disk reservation for the copies writeback will write, at
//! the count its FolioSectors's replicas_reserved_at says, and a write's
//! FolioReservation the disk space and quota it hands them as it dirties
//! them.

use core::cmp::min;

use crate::alloc::capacity::{DiskReservation, ReservationFlags};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;

use super::folio::{Folio, FolioSpan};
use crate::os::folio::FsMapping;
use crate::posix::inode_info::InodeInfo;
use crate::posix::io::QuotaReservation;
use super::pagecache::{blocks_in, blocks_out};

#[cstruct_macros::incoherent]
impl Folio {
    /*
     * Every sector at the inode's count, not just the copies each lacks: writeback
     * rewrites every copy, and a reservation's count is the placement question it
     * asks. What sectors already hold is over-reserved, and goes back when
     * @disk_res is put.
     *
     * This can't fail: it's the backstop for overwrite credit lost since the
     * folio was dirtied (snapshots, reflink, EC, compression). But if a
     * foreground reservation already fell back, that was a decision - retry the
     * normal way, which falls back too, and only insist if that fails.
     */
    pub fn reserve_writeback(&self, inode: &InodeInfo) -> Result<(), BchError> {
        let fs = inode.fs();
        let nr_replicas = inode.data_replicas();
        let sectors = self.nr_sectors();

        debug_assert!(self.state_uptodate());
        if !self.sectors_short(.., nr_replicas) {
            return Ok(());
        }

        let nofail = ReservationFlags::nofail;
        let disk_res = DiskReservation::new(fs);
        disk_res.add(sectors as u64, nr_replicas, if self.reserved_degraded() { ReservationFlags::empty() } else { nofail })
            .or_else(|_| disk_res.add(sectors as u64, nr_replicas, nofail))?;

        /* what we can place, before it's raised to the folio's slot: */
        self.top_up_sectors(fs, disk_res.nr_replicas.get(), &disk_res);
        Ok(())
    }
}

/// How FolioReservation::reserve() gets its disk space: all of it or
/// nothing, as much as there is, or all of it regardless - the quota then
/// not checked either.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reserve {
    Whole,
    Partial,
    Nofail,
}

/// A write's reservation for the folios it dirties: disk space for its
/// sectors at the inode's replicas, and quota for those it allocates - put
/// when it's dropped.
pub struct FolioReservation<'i> {
    disk:     DiskReservation<&'i Fs>,
    quota:    QuotaReservation<'i>,
    /* @disk fell back to fewer replicas than the inode asks for */
    degraded: bool,
}

impl<'i> FolioReservation<'i> {
    pub fn new(inode: &'i InodeInfo) -> Self {
        let disk = DiskReservation::new(inode.fs());
        disk.nr_replicas.set(inode.data_replicas());
        FolioReservation { disk, quota: inode.quota_reservation(), degraded: false }
    }

    /*
     * If the reservation fell back, @res drops to the count we got: the folio is
     * charged at @res's count, and the rest of this write shouldn't ask again.
     */
    fn reserve(&mut self, span: FolioSpan, mode: Reserve) -> Result<usize, BchError> {
        let FolioSpan { folio, offset, len } = span;
        let fs = self.disk.c;
        let mut sectors = blocks_out(fs, offset, len);
        let mut reserved = len;
        let nr_replicas = self.disk.nr_replicas.get();

        let disk_res = DiskReservation::new(fs);

        assert!(folio.state_uptodate());
        if folio.sectors_short(sectors.clone(), nr_replicas) {
            disk_res.add(sectors.len() as u64, nr_replicas, match mode {
                Reserve::Whole   => ReservationFlags::empty(),
                Reserve::Partial => ReservationFlags::partial,
                Reserve::Nofail  => ReservationFlags::nofail,
            })?;

            let got = (disk_res.sectors.get() / u64::from(disk_res.nr_replicas.get())) as usize;
            if got < sectors.len() {
                /*
                 * Make sure to get a reservation that's aligned to the
                 * filesystem blocksize:
                 */
                let block_bytes = fs.block_bytes() as usize;
                let reserved_offset = ((sectors.start + got) << 9) / block_bytes * block_bytes;
                reserved = reserved_offset.clamp(offset, offset + len) - offset;

                if reserved == 0 {
                    return fs.throw(Errcode::ENOSPC_disk_reservation);
                }

                sectors.end = blocks_out(fs, offset, reserved).end;
            }

            if disk_res.nr_replicas.get() < nr_replicas {
                self.disk.move_slot(fs, disk_res.nr_replicas.get());
                self.degraded = true;
            }
        }

        let quota_sectors = folio.sectors_unallocated(sectors);
        if quota_sectors != 0 {
            /* FIXME: for Nofail, we'll need to make sure this won't fail with -ENOMEM */
            self.quota.add(quota_sectors, mode != Reserve::Nofail)?;
        }

        self.disk.merge(fs, disk_res);
        Ok(reserved)
    }

    pub fn add(&mut self, span: FolioSpan) -> Result<(), BchError> {
        self.reserve(span, Reserve::Whole).map(drop)
    }

    /// As much of @span as there's space for, in whole blocks: how much.
    pub fn add_partial(&mut self, span: FolioSpan) -> Result<usize, BchError> {
        self.reserve(span, Reserve::Partial)
    }

    pub(super) fn add_nofail(&mut self, span: FolioSpan) -> Result<(), BchError> {
        self.reserve(span, Reserve::Nofail).map(drop)
    }

    /// The reservation's sectors moved into @span's folio, and @span dirtied:
    /// whether the folio wasn't dirty before.
    pub fn dirty(&mut self, span: FolioSpan) -> bool {
        let FolioSpan { folio, offset, len } = span;
        let inode = self.quota.inode();
        let fs = inode.fs();

        /*
         * We'll get called by the mm code when propagating the dirty bit from
         * the PTE to the folio, and address_space_operations.dirty_folio
         * doesn't know the difference between a page and a folio.
         *
         * Potentially a nasty performance bug, we'll be dirtying more than
         * we're supposed to.
         *
         * We may also legitimately be dirtying folios above i_size: truncate_setsize()
         * drops i_size before truncate_pagecache() runs, and folios pinned by
         * gup (e.g. DIO read destinations into an mmap'd region of this file)
         * stay attached to the address_space until the pin drops. The VFS
         * truncate path documents this in truncate_cleanup_folio() and handles
         * it via folio_cancel_dirty() ordering; __bch2_writepage cleans up the
         * sectors_dirty bits we set here.
         */

        let sectors = blocks_out(fs, offset, len);
        debug_assert!(sectors.end <= u32::MAX as usize);

        let dirty_sectors = folio.dirty_sectors(fs, sectors, &self.disk, self.degraded);
        inode.i_sectors_acct(Some(&mut *self.quota), dirty_sectors);

        if !folio.dirty() { inode.mapping().dirty_folio(folio) } else { false }
    }
}

impl InodeInfo {
    pub fn undirty_folio(&self, span: FolioSpan) {
        let FolioSpan { folio, offset, len } = span;
        let fs = self.fs();
        let disk_res = DiskReservation::new(fs);
        let dirty_sectors = folio.undirty_sectors(blocks_in(fs, offset, len), &disk_res);
        self.i_sectors_acct(None, dirty_sectors);
    }

    /// @folio dirtied as far as i_size, in whole blocks, reserved for: whether
    /// it wasn't dirty before.
    pub(crate) fn dirty_to_eof(&self, folio: &Folio) -> bool {
        /*
         * Folios above i_size are expected here rather than a curiosity:
         * truncate_setsize() drops i_size before truncate_pagecache() runs, so
         * there's a window where the mapping still holds folios past the new
         * end, and a folio pinned by gup stays attached to the address_space
         * until the pin drops. FolioReservation::dirty() has the longer version.
         *
         * A folio entirely past i_size has nothing to reserve or account for, so
         * drop it; one straddling i_size is clamped by the min() below and only
         * the part still within the file gets dirtied.
         */
        let file_size = self.vfs().size();
        if folio.pos() >= file_size {
            return false;
        }

        let dirty_bytes = (min(folio.end_pos(), file_size) - folio.pos()).next_multiple_of(self.fs().block_bytes()) as usize;

        let mut res = FolioReservation::new(self);
        let span = FolioSpan { folio, offset: 0, len: dirty_bytes };
        res.add_nofail(span).expect("a nofail folio reservation");
        res.dirty(span)
    }

    /// @folio, its private data made, dirty or about to be: if it has no
    /// sector state, all of it's dirty. The kernel frees a clean folio's state
    /// to split it, and what a rebuild from the btree gives can be stale - the
    /// ei_reserved cache, past writes it hasn't seen - so what in it is dirty,
    /// or on disk, isn't known. Whether it had none.
    pub(crate) fn dirty_stateless(&self, folio: &Folio) -> bool {
        if folio.state_uptodate() {
            return false;
        }
        folio.mark_state_uptodate();
        self.dirty_to_eof(folio);
        true
    }
}
