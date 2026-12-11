// SPDX-License-Identifier: GPL-2.0

//! A page cache folio's bcachefs state - FolioSectors, vfs/pagecache.c's; the
//! folios, the page cache and its operations are os::folio's, typed by
//! InodeInfo, whose address space operations they have.
//!
//! A folio's state is created on it before it's read into, and
//! partially_uptodate is the read's to keep; the rest is under the state's
//! lock, lock_state()'s.

use crate::posix::inode_info::InodeInfo;
use crate::vfs::pagecache::{FolioSectors, FolioSector, FolioState};
use crate::errcode::BchError;
use crate::util::errno::Errno;
use crate::locking::{Exclusive, Held};
use crate::os::folio;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::Ordering::Relaxed;

pub type Folio = folio::Folio<InodeInfo>;
pub type FolioGuard<'a> = folio::FolioGuard<'a, InodeInfo>;
pub type FolioLocked = folio::FolioLocked<InodeInfo>;
pub type FolioSpan<'a> = folio::FolioSpan<'a, InodeInfo>;
pub type HeldFolio<'a> = folio::HeldFolio<'a, InodeInfo>;
pub type LockedFolio = folio::LockedFolio<InodeInfo>;
pub type Mapping = folio::Mapping<InodeInfo>;
pub type Readahead<'a> = folio::Readahead<'a, InodeInfo>;

#[cstruct_macros::incoherent]
impl FolioLocked {
    /// Its data read in, @mapping's, before this returns - and with @extend,
    /// the read extended as readahead's are.
    pub fn read_single(&self, mapping: Mapping, extend: bool) -> Result<(), BchError> {
        super::buffered::read_single_folio(self, mapping, extend)
    }
}

#[cstruct_macros::incoherent]
impl Folio {
    /// Panics if it has no bcachefs state.
    pub fn partially_uptodate(&self) -> u16 {
        self.private().expect("a folio's FolioSectors").partially_uptodate.load(Relaxed)
    }

    pub fn set_partially_uptodate(&self, sectors: u16) {
        self.private().expect("a folio's FolioSectors").partially_uptodate.store(sectors, Relaxed)
    }

    /// Its bcachefs state, locked, if it has any.
    pub fn lock_state_if_any(&self) -> Option<FolioStateGuard<'_>> {
        Some(FolioStateGuard(self.private()?.lock()))
    }

    /// Its bcachefs state, locked: its caller made it first. Panics if it
    /// has none.
    pub fn lock_state(&self) -> FolioStateGuard<'_> {
        self.lock_state_if_any().expect("a folio's FolioSectors")
    }
}

/// A folio's bcachefs state, its lock held.
pub struct FolioStateGuard<'a>(Held<'a, FolioSectors, Exclusive>);

impl Deref for FolioStateGuard<'_> {
    type Target = FolioState;

    fn deref(&self) -> &FolioState {
        self.0.head()
    }
}

impl DerefMut for FolioStateGuard<'_> {
    fn deref_mut(&mut self) -> &mut FolioState {
        self.0.head_mut()
    }
}

impl FolioStateGuard<'_> {
    /// Its sectors, a sector of the folio each.
    pub fn sectors(&mut self) -> &mut [FolioSector] {
        &mut self.0.elems
    }
}

/// A count on a folio's writeback - which keeps it in the page cache, as a
/// lock does: start_writeback()'s, and one for each io it's added to,
/// share()'s. Its writeback is ended when the last is dropped.
pub type Writeback = folio::HoldRef<InodeInfo, folio::FolioWriteback<InodeInfo>>;

/// A count on a folio's read: start_read()'s, and one for each extent's bio
/// it's in, share()'s. The last ends the read - uptodate if the window
/// covered it and no extent's read of it failed - and unlocks it, unless its
/// lock is its caller's, start_read_lent()'s.
pub type ReadPart = folio::HoldRef<InodeInfo, FolioGuard<'static>>;

#[cstruct_macros::incoherent]
impl ReadPart {
    /// The window handed out all of it, from read_from on.
    pub fn covered(&self) {
        self.private().expect("a folio read with no FolioSectors").read_covered.store(true, Relaxed);
    }
}

#[cstruct_macros::incoherent]
impl Folio {
    /// An extent's read of part of it failed: its read ends not uptodate.
    pub fn read_failed(&self) {
        self.private().expect("a folio read with no FolioSectors").read_failed.store(true, Relaxed);
    }
}

#[cstruct_macros::incoherent]
impl Mapping {
    /// Its pages from @start to @end, inclusive, written and dropped:
    /// pagecache_block must be held.
    pub fn write_invalidate_range(self, start: u64, end: u64) -> Result<(), BchError> {
        /*
         * XXX: the way this is currently implemented, we can spin if a process
         * is continually redirtying a specific page
         */
        loop {
            if self.is_empty() {
                return Ok(());
            }

            self.write_and_wait_range(start, end)?;

            if self.is_empty() {
                return Ok(());
            }

            match self.invalidate_range(start, end) {
                Err(Errno::EBUSY) => {}
                r => return Ok(r?),
            }
        }
    }
}
