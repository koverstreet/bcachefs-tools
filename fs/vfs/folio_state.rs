// SPDX-License-Identifier: GPL-2.0

//! A page cache folio's bcachefs state - FolioSectors, vfs/pagecache.c's: each
//! sector's allocation state and replicas, the disk reservation it holds for
//! writeback, and what a read and writeback of the folio share. Callers see it
//! through lock_state() and FolioStateGuard; how it's stored is this file's.
//!
//! A folio's state is created on it before it's read into, and
//! partially_uptodate is the read's to keep; the rest is under the state's
//! lock, lock_state()'s.

#![allow(non_camel_case_types)]

use core::ops::{Deref, DerefMut, Range};
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering::Relaxed};
use pin_init::init;

use cstruct_macros::{bitfield, stable_enum, BitfieldMembers, Fields, MaybeZeroable, TypeInfo};
use nestify::nest;

use crate::btree::bkey::BkeySC;
use self::FolioSectorState as SectorState;
use crate::data::extents::{Allocation, BkeyVExtents};
use crate::fs::Fs;
use crate::new_lock;
use crate::locking::{Exclusive, Held, Locked, SpinLockIrq};
use crate::data_structures::dst_array::DstArray;
use crate::util::alloc::AllocError;
use crate::util::thin::ThinBox;
use crate::util::refcount::SharedHold;
use crate::os::folio::{FolioPrivate, FolioWriteback};

use super::folio::{Folio, FolioGuard, ReadPart};
use crate::posix::inode_info::InodeInfo;
use sum_refinements::Form;

#[stable_enum(closed)]
#[repr(u8)]
pub enum FolioSectorState {
    unallocated,
    reserved,
    dirty,
    dirty_reserved,
    allocated,
}

impl Default for FolioSectorState {
    fn default() -> Self {
        Self::unallocated
    }
}

impl FolioSectorState {
    pub fn dirty(self) -> Self {
        match self {
            Self::unallocated => Self::dirty,
            Self::reserved    => Self::dirty_reserved,
            s                 => s,
        }
    }

    pub fn undirty(self) -> Self {
        match self {
            Self::dirty          => Self::unallocated,
            Self::dirty_reserved => Self::reserved,
            s                    => s,
        }
    }

    pub fn reserve(self) -> Self {
        match self {
            Self::unallocated => Self::reserved,
            Self::dirty       => Self::dirty_reserved,
            s                 => s,
        }
    }
}

nest! {
    #[repr(C)]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers, TypeInfo)]
    pub struct FolioSector {
        #[members]
        #>[bitfield(u8)]
        pub bits: pub struct FolioSectorBits {
            /* Uncompressed, fully allocated replicas (or on disk reservation): */
            nr_replicas:       u4,
            /* Owns PAGE_SECTORS * replicas_reserved sized in memory reservation: */
            replicas_reserved: u4,
        },
        pub state: SectorState,
    }
}

/*
 * Worst-case bytes for a per-folio FolioSector snapshot: a folio can be up
 * to MAX_PAGECACHE_ORDER pages, each contributing PAGE_SECTORS sector entries.
 * Used to size the writepage_buf_pool reserve.
 */
pub const WRITEPAGE_BUF_BYTES: usize =
    ((crate::os::kernel::PAGE_SIZE >> 9) << crate::c::MAX_PAGECACHE_ORDER) * core::mem::size_of::<FolioSector>();

/// A folio's sector state, under its FolioSectors' lock: written by writeback
/// completion with the folio unlocked, so the folio lock doesn't cover it.
/// The head of its sectors, a sector of the folio each.
#[derive(MaybeZeroable, TypeInfo)]
pub struct FolioState {
    /* are the sectors up to date with the btree? says nothing about the data */
    pub state_uptodate: bool,
    /* the count the sectors' replicas_reserved is charged at, and released at */
    pub replicas_reserved_at: u8,
    /*
     * A foreground reservation fell back: writeback shouldn't insist on the
     * inode's count - see Folio::reserve_writeback().
     */
    pub reserved_degraded: bool,
}

/// A folio's bcachefs state: what's published, its holds and its read's,
/// then its sectors', under the lock - as long as the folio, a sector each.
pub type FolioSectors = Locked<SpinLockIrq, DstArray<FolioState, FolioSector, u32>, FolioShared>;

/// What of a folio's state is read and written with its lock not held.
#[derive(Fields)]
pub struct FolioShared {
    pub writeback: SharedHold<FolioWriteback<InodeInfo>>,
    pub reads: SharedHold<FolioGuard<'static>>,
    /* the read's window handed out all of the folio from read_from on */
    pub read_covered: AtomicBool,
    pub read_failed: AtomicBool,
    /*
     * The data: sectors [0, partially_uptodate) are read but the folio
     * isn't uptodate. One offset suffices because reads start at the front
     * of the folio; 0 means nothing partial. Set by a read's window as it
     * stops inside the folio; cleared by the read's last count if it failed,
     * or read the rest.
     */
    pub partially_uptodate: AtomicU16,
}

// holds and atomics: itself to anyone and to its lock's holder
crate::publish_itself!(FolioShared);

impl FolioSector {
    /// Whether it has data: dirty, or written.
    pub(crate) fn has_data(&self) -> bool {
        self.state >= SectorState::dirty
    }

    pub(super) fn replicas(&self) -> u32 {
        u32::from(self.bits.nr_replicas()) + u32::from(self.bits.replicas_reserved())
    }

    pub(super) fn replicas_to_reserve(&self, nr_replicas: u32) -> u32 {
        nr_replicas.saturating_sub(self.replicas())
    }
}

impl FolioPrivate for FolioSectors {
    fn alloc(size: usize) -> Option<ThinBox<Self>> {
        let shared = FolioShared {
            writeback:          SharedHold::new(),
            reads:              SharedHold::new(),
            read_covered:       AtomicBool::new(false),
            read_failed:        AtomicBool::new(false),
            partially_uptodate: AtomicU16::new(0),
        };
        let state = init!(FolioState { state_uptodate: false, replicas_reserved_at: 0, reserved_degraded: false }? AllocError);
        ThinBox::pin_init(size >> 9, new_lock!(<- DstArray::new(state), shared, "FolioSectors")).ok()
    }

    /// Uptodate if the window covered it and no extent's read of it failed.
    fn read_ended(&self) -> bool {
        let failed = self.read_failed.swap(false, Relaxed);
        let uptodate = self.read_covered.swap(false, Relaxed) && !failed;
        /* what partially_uptodate says was read may be what failed: */
        if uptodate || failed {
            self.partially_uptodate.store(0, Relaxed);
        }
        uptodate
    }
}

impl SectorState {
    pub(super) fn of_key(fs: &Fs, k: BkeySC<'_>) -> Self {
        if k.extent_is_reservation(fs) {
            SectorState::reserved
        } else if k.is::<Allocation>() {
            SectorState::allocated
        } else {
            SectorState::unallocated
        }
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

    /// An extent's read of part of it failed: its read ends not uptodate.
    pub fn read_failed(&self) {
        self.private().expect("a folio read with no FolioSectors").read_failed.store(true, Relaxed);
    }
}

#[cstruct_macros::incoherent]
impl ReadPart {
    /// The window handed out all of it, from read_from on.
    pub fn covered(&self) {
        self.private().expect("a folio read with no FolioSectors").read_covered.store(true, Relaxed);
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

    pub(super) fn set_sectors(&mut self, sectors: Range<usize>, nr_ptrs: u32, state: SectorState) {
        assert!(sectors.start < self.sectors().len());
        let uptodate = sectors.end == self.sectors().len();

        for x in &mut self.sectors()[sectors] {
            x.bits.set_nr_replicas(nr_ptrs as u8);
            x.state = state;
        }

        if uptodate {
            self.state_uptodate = true;
        }
    }

    /*
     * Raise the count the folio's reservation is held at, carrying what it holds
     * across. The inode's count can change under dirty folios, so whatever charges
     * next has to land in the slot the rest is already in.
     */
    pub(super) fn raise_reserved_at(&mut self, fs: &Fs, nr_replicas: u32) {
        let at = u32::from(self.replicas_reserved_at);
        if nr_replicas <= at {
            return;
        }

        let reserved = self.sectors().iter().map(|s| u64::from(s.bits.replicas_reserved())).sum();
        fs.reserved_move_slot(reserved, at, nr_replicas);
        self.replicas_reserved_at = nr_replicas as u8;
    }

    pub(super) fn sectors_short(&mut self, sectors: Range<usize>, nr_replicas: u32) -> bool {
        self.sectors()[sectors].iter().any(|s| s.replicas_to_reserve(nr_replicas) != 0)
    }

    pub(super) fn sectors_unallocated(&mut self, sectors: Range<usize>) -> u64 {
        self.sectors()[sectors].iter().filter(|s| s.state == SectorState::unallocated).count() as u64
    }
}
