// SPDX-License-Identifier: GPL-2.0

//! The page cache's folios, typed by InodeInfo, whose address space
//! operations they have - os::folio's folios and page cache - and what
//! bcachefs adds to them. Their bcachefs state is folio_state.rs's.

use crate::posix::inode_info::InodeInfo;
use crate::errcode::BchError;
use crate::util::errno::Errno;
use crate::os::folio;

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
