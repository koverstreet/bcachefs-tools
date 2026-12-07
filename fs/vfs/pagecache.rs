// SPDX-License-Identifier: GPL-2.0

//! bcachefs's state for a folio of the page cache - each sector's allocation
//! state and replicas - and what reads and sets it: made, set from the btree
//! and from a read, marked by walks over the page cache, read by its seeks,
//! and freed by the aops. Reserving and dirtying are folio_reservation.rs's.

#![allow(non_camel_case_types)]

use core::cmp::{max, min};
use core::borrow::Borrow;
use core::ffi::c_void;
use core::ops::{ControlFlow, Range};
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering::Relaxed};
use pin_init::init;

use cstruct_macros::{bitfield, stable_enum, vtable, BitfieldMembers, Fields, MaybeZeroable, TypeInfo};
use kernel::page::PAGE_SHIFT;
use nestify::nest;

use crate::btree::{bkey::{pos, BkeySC}, iter::{BtreeIter, BtreeIterFlags}};
use crate::c;
use self::FolioSectorState as SectorState;
use crate::data::{durability::BkeyVDurability, extents::{Allocation, BkeyVExtents}, reflink_format::ReflinkV};
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, BkeyType};
use crate::fs::Fs;
use crate::new_lock;
use crate::snapshots::subvolume;
use crate::locking::{Locked, MemallocFlags, SpinLockIrq};
use crate::data_structures::{dst_array::DstArray, inline_vec::InlineVec};
use crate::types::CStatic;
use crate::util::alloc::{AllocError, KBox};
use crate::util::errno::Errno;
use crate::util::thin::ThinBox;
use crate::util::refcount::SharedHold;
use crate::os::folio::{AddressSpaceOps, AopsVTable, FolioPrivate, FolioRef, FolioWriteback, FsMapping, VfsWriter, Wbc};
use crate::os::kernel::PAGE_SECTORS_SHIFT;

use super::{buffered, writeback};
use super::buffered_write::{self, WriteBegun};
use super::folio::{Folio, FolioGuard, FolioLocked, FolioSpan, FolioStateGuard, HeldFolio, LockedFolio, Mapping,
                   Readahead};
use super::folio_reservation::FolioReservation;
use super::inode::InodeInfo;
use sum_refinements::Form;

#[stable_enum(closed)]
#[repr(u32)]
pub enum FolioSectorState {
    unallocated,
    reserved,
    dirty,
    dirty_reserved,
    allocated,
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
        /*
         * FIXME: a FolioSectorState, once buffered.c is Rust: C can't
         * have it as one - an enum bitfield takes the enum's alignment, and
         * would make this 4 bytes, not 2.
         */
        pub state: u8,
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

#[cstruct_macros::incoherent]
impl Mapping {
    /// The folios over [@start, @end), contiguous from @start, as
    /// __filemap_get_folio() finds them with @fgp_flags - made, with FGP_CREAT,
    /// only in the first megabyte: at least one, or why there's none.
    pub fn get_contig_folios(self, start: u64, end: u64, mut fgp_flags: c::fgf_t, gfp: c::gfp_t)
        -> Result<ContigFolios, BchError>
    {
        let mut fs = InlineVec::new();
        let mut pos = start;
        let mut ret: Result<(), BchError> = Ok(());

        while pos < end {
            if pos >= start + (1 << 20) {
                fgp_flags &= !c::FGP_CREAT;
            }

            if let Err(e) = fs.reserve(1) {
                ret = Err(e.into());
                break;
            }

            let Ok(folio) = self.get_folio(pos >> PAGE_SHIFT, fgp_flags, gfp) else { break };

            assert!(fs.is_empty() || folio.pos() == pos);

            pos = folio.end_pos();
            fs.push(folio).expect("a folio, room reserved for it");
        }

        if fs.is_empty() {
            ret?;
            if fgp_flags & c::FGP_CREAT != 0 {
                return Err(BchError::from(Errno::ENOMEM));
            }
        }
        Ok(ContigFolios { folios: fs, pos: start, end: end.min(pos) })
    }
}

/// Locked folios, each starting where the one before ends, over [pos, end):
/// only the first starts before pos, only the last ends past end - and none,
/// once pos == end.
pub struct ContigFolios {
    folios: InlineVec<LockedFolio, 8>,
    pos:    u64,
    end:    u64,
}

impl ContigFolios {
    pub fn pos(&self) -> u64 {
        self.pos
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn folios(&self) -> &[LockedFolio] {
        &self.folios
    }

    pub fn last(&self) -> &Folio {
        &self.folios[self.folios.len() - 1]
    }

    /// The first folio, if [pos, end) starts partway into it.
    pub fn head(&self) -> Option<&FolioLocked> {
        self.folios.first().map(|f| &**f).filter(|f| f.pos() != self.pos)
    }

    /// The last folio, if [pos, end) ends partway into it.
    pub fn tail(&self) -> Option<&FolioLocked> {
        self.folios.last().map(|f| &**f).filter(|f| f.end_pos() != self.end)
    }

    /// Each folio's part of [pos, end).
    pub fn spans(&self) -> impl Iterator<Item = FolioSpan<'_>> + '_ {
        self.folios.iter().map(|f| FolioSpan::new(f, self.pos, self.end))
    }

    pub fn flush_dcache(&self) {
        for f in self.folios.iter() {
            f.flush_dcache();
        }
    }

    /// Cut to end at @end, the folios past it dropped.
    pub fn truncate(&mut self, end: u64) {
        debug_assert!(end >= self.pos);
        self.end = self.end.min(end);
        let nr = self.folios.partition_point(|f| f.pos() < self.end);
        self.folios.truncate(nr);
    }
}

impl FolioSector {
    pub(crate) fn state(&self) -> SectorState {
        SectorState::from_bits(self.state.into())
    }

    pub(crate) fn set_state(&mut self, state: SectorState) {
        self.state = state as u8;
    }

    /// Whether it has data: dirty, or written.
    pub(crate) fn has_data(&self) -> bool {
        self.state >= SectorState::dirty as u8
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

#[cstruct_macros::incoherent]
impl FolioLocked {
    /// Its bcachefs state brought up to date with the btree.
    pub fn update_state(&self, inode: &InodeInfo) -> Result<(), BchError> {
        inode.read_folio_state(&[self])
    }
}

#[cstruct_macros::incoherent]
impl Folio {
    /* file offset (to folio offset) to FolioSector index */
    fn sector_index(&self, pos: u64) -> usize {
        assert!(pos >= self.pos() && pos < self.end_pos());
        ((pos - self.pos()) >> 9) as usize
    }

    /// The sectors of [@start, @end), in sectors, that are this folio's, as
    /// indices of its sectors.
    fn sector_range(&self, start: u64, end: u64) -> Range<usize> {
        let (folio_start, folio_end) = (self.sector(), self.end_sector());
        let (start, end) = (max(start, folio_start), min(end, folio_end));

        assert!(start <= end, "sectors {start}..{end} outside folio {folio_start}..{folio_end}");
        (start - folio_start) as usize..(end - folio_start) as usize
    }
}

/// The sectors of [@offset, @offset + @len), in bytes, rounded out to whole
/// blocks.
pub(super) fn blocks_out(fs: &Fs, offset: usize, len: usize) -> Range<usize> {
    let block_bytes = fs.block_bytes() as usize;
    offset / block_bytes * block_bytes >> 9..(offset + len).next_multiple_of(block_bytes) >> 9
}

/// As blocks_out(), rounded in: only the whole blocks.
pub(super) fn blocks_in(fs: &Fs, offset: usize, len: usize) -> Range<usize> {
    let block_bytes = fs.block_bytes() as usize;
    offset.next_multiple_of(block_bytes) >> 9..(offset + len) / block_bytes * block_bytes >> 9
}

impl SectorState {
    fn of_key(fs: &Fs, k: BkeySC<'_>) -> Self {
        if k.extent_is_reservation(fs) {
            SectorState::reserved
        } else if k.is::<Allocation>() {
            SectorState::allocated
        } else {
            SectorState::unallocated
        }
    }
}

impl InodeInfo {
    /* XXX: this should not be open coded */
    pub fn data_replicas(&self) -> u32 {
        match self.ei_inode.bi_data_replicas.get() {
            0 => u32::from(self.fs().opts.data_replicas.get()),
            r => u32::from(r) - 1,
        }
    }

    /*
     * Initialize FolioSectors state (allocated/unallocated, nr_replicas) from the
     * extents btree:
     */
    pub fn read_folio_state<F: Borrow<FolioLocked>>(&self, folios: &[F]) -> Result<(), BchError> {
        let fs = self.fs();
        let folio = <F as Borrow<FolioLocked>>::borrow;
        let offset = folio(&folios[0]).sector();
        let mut need_set = false;

        for f in folios.iter().map(folio) {
            if f.create_private().is_none() {
                return Err(Errcode::ENOMEM_read_folio_state_private.into());
            }

            if f.pos()     >= self.ei_reserved.ei_reserved_start.get() &&
               f.end_pos() <= self.ei_reserved.ei_reserved_end.get() &&
               !f.lock_state().state_uptodate {
                let mut r = self.ei_reserved.lock();
                let (reserved, range) = r.parts();

                if f.pos()     >= range.ei_reserved_start.get() &&
                   f.end_pos() <= range.ei_reserved_end.get() {
                    f.lock_state().set_sectors(0..f.nr_sectors(), reserved.ei_reserved_replicas.into(),
                                          SectorState::from_bits(reserved.ei_reserved_state.into()));
                    range.ei_reserved_start.set(f.end_pos());
                }
            }

            need_set |= !f.lock_state().state_uptodate;
        }

        if !need_set {
            return Ok(());
        }

        /* The extents past the folios, while they're alike: what InodeReserved caches */
        struct Run {
            end:      u64,
            replicas: u32,
            state:    SectorState,
            keys:     u32,
        }

        let inum = self.inum();
        let mut unset = folios.iter().map(folio).peekable();
        let mut run: Option<Run> = None;

        let flags = BtreeIterFlags::SLOTS | BtreeIterFlags::TRIM;
        let trans = crate::btree_trans!(fs);
        let mut iter = BtreeIter::new(&trans, Btree::extents, pos(inum.inum, offset), flags);
        subvolume::for_each_in_subvolume_max(&trans, &mut iter, pos(inum.inum, u64::MAX), inum.subvol, flags,
                                             |_, _, k| {
            let nr_ptrs = u32::from(k.durability_safe(fs).nr_overwritable);
            let state = SectorState::of_key(fs, k);

            while let Some(&folio) = unset.peek() {
                let sectors = folio.sector_range(k.k.start_offset(), k.k.p.offset);

                let mut s = folio.lock_state();
                if !s.state_uptodate {
                    s.set_sectors(sectors, nr_ptrs, state);
                }

                if k.k.p.offset < folio.end_sector() {
                    break;
                }
                unset.next();
            }

            if unset.peek().is_none() {
                let r = run.get_or_insert(Run { end: 0, replicas: nr_ptrs, state, keys: 0 });
                if r.replicas != nr_ptrs || r.state != state || r.keys > 16 {
                    return Ok(ControlFlow::Break(()));
                }

                r.end = k.k.p.offset << 9;
                r.keys += 1;
            }
            Ok(ControlFlow::Continue(()))
        })?;

        /* Build up in locals, publish once: see InodeReserved */
        if let Some(run) = run {
            let mut r = self.ei_reserved.lock();
            let (reserved, range) = r.parts();
            range.ei_reserved_start.set(folio(folios.last().expect("folios to set")).end_pos());
            range.ei_reserved_end.set(run.end);
            reserved.ei_reserved_replicas = run.replicas as u8;
            reserved.ei_reserved_state = run.state as u8;
        }

        Ok(())
    }
}

/// Sectors @sectors of @folios, set as @k has them.
pub fn folios_state_set<'f>(fs: &Fs, folios: impl Iterator<Item = &'f Folio>, sectors: Range<u64>,
                            k: BkeySC<'_>) {
    let nr_ptrs = if k.is::<ReflinkV>() {
        0
    } else {
        u32::from(k.durability_safe(fs).nr_overwritable)
    };
    let state = SectorState::of_key(fs, k);

    for folio in folios {
        let (start, end) = (sectors.start.max(folio.sector()), sectors.end.min(folio.end_sector()));
        if start < end {
            let base = folio.sector();
            folio.lock_state().set_sectors((start - base) as usize..(end - base) as usize, nr_ptrs, state);
        }
    }
}

/// @f locked: EAGAIN if @nonblock and that would wait.
fn lock_or_eagain<'a>(f: &'a FolioRef<'_, InodeInfo>, nonblock: bool) -> Result<FolioGuard<'a>, BchError> {
    if nonblock { f.try_lock().ok_or_else(|| Errcode::EAGAIN_folio_lock_nonblock.into()) } else { Ok(f.lock()) }
}

#[cstruct_macros::incoherent]
impl Mapping {
    /// Its folios' sectors from @start to @end, in sectors, marked
    /// unallocated.
    pub fn mark_unallocated(self, start: u64, end: u64) {
        if end <= start {
            return;
        }

        self.for_each_folio(start >> PAGE_SECTORS_SHIFT, (end - 1) >> PAGE_SECTORS_SHIFT, |f| {
            let folio = f.lock();
            let sectors = folio.sector_range(start, end);

            if let Some(mut s) = folio.lock_state_if_any() {
                for x in &mut s.sectors()[sectors] {
                    x.bits.set_nr_replicas(0);
                }
            }
        });
    }

    /// Its folios' sectors from @start to @end, in sectors, marked reserved,
    /// @start advanced past those done. EAGAIN if @nonblock and it would have
    /// to wait on a folio lock.
    pub fn mark_reserved(self, start: &mut u64, end: u64, nonblock: bool) -> Result<(), BchError> {
        if end <= *start {
            return Ok(());
        }

        let inode = self.inode();
        let mut i_sectors_delta = 0;

        let ret = self.walk_folios(*start >> PAGE_SECTORS_SHIFT, (end - 1) >> PAGE_SECTORS_SHIFT, |f| {
            let folio = lock_or_eagain(&f, nonblock)?;

            if let Some(mut s) = folio.lock_state_if_any() {
                for x in &mut s.sectors()[folio.sector_range(*start, end)] {
                    i_sectors_delta -= i64::from(x.state() == SectorState::dirty);
                    x.set_state(x.state().reserve());
                }
            }

            *start = min(end, folio.end_sector());
            Ok(ControlFlow::<()>::Continue(()))
        });

        inode.i_sectors_acct(None, i_sectors_delta);
        ret.map(|_| ())
    }
}

impl FolioStateGuard<'_> {
    fn set_sectors(&mut self, sectors: Range<usize>, nr_ptrs: u32, state: SectorState) {
        assert!(sectors.start < self.sectors().len());
        let uptodate = sectors.end == self.sectors().len();

        for x in &mut self.sectors()[sectors] {
            x.bits.set_nr_replicas(nr_ptrs as u8);
            x.set_state(state);
        }

        if uptodate {
            self.state_uptodate = true;
        }
    }
}

#[cstruct_macros::incoherent]
impl HeldFolio<'_> {
    fn release_state(self) {
        let mapping = self.mapping().expect("a folio in the page cache");
        let inode = mapping.inode();

        inode.undirty_folio(FolioSpan::whole(&self));

        debug_assert!(self.locked());
        self.free_private();
    }
}

impl FsMapping for InodeInfo {
    fn aops() -> &'static CStatic<c::address_space_operations, InodeInfo> {
        &INODE_AOPS
    }
}

#[vtable]
impl AddressSpaceOps for InodeInfo {
    type Error = BchError;
    type FsData = WriteBegun;
    type Private = FolioSectors;

    fn read_folio(_file: *mut c::file, folio: FolioGuard<'_>) -> Result<(), BchError> {
        let mapping = folio.mapping().expect("a folio to read, in its mapping");
        folio.read_single(mapping, false)
    }

    fn readahead(ra: Readahead<'_>) {
        buffered::readahead(ra)
    }

    fn writepages(mapping: Mapping, wbc: Wbc) -> i32 {
        writeback::writepages(mapping, wbc)
    }

    fn dirty_folio(mapping: Mapping, folio: &Folio) -> bool {
        // the PTE lock's: what's under it mustn't sleep
        let _noreclaim = MemallocFlags::noreclaim();
        let inode = mapping.inode();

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
        let file_size = inode.vfs().size();
        if folio.pos() >= file_size {
            return false;
        }

        let dirty_bytes = (min(folio.end_pos(), file_size) - folio.pos()).next_multiple_of(inode.fs().block_bytes()) as usize;

        let mut res = FolioReservation::new(inode);
        let span = FolioSpan { folio, offset: 0, len: dirty_bytes };
        res.add_nofail(span).expect("a nofail folio reservation");
        res.dirty(span)
    }

    fn write_begin(_w: VfsWriter, mapping: Mapping, pos: c::loff_t, len: u32,
                   foliop: &mut *mut c::folio, fsdata: &mut *mut c_void) -> Result<(), BchError> {
        *fsdata = core::ptr::null_mut();
        // 'static for WriteBegun's guards: the VFS holds the inode from here
        // to write_end(), which they're given back to
        let inode = unsafe { &*core::ptr::from_ref(mapping.inode()) };
        let (folio, begun) = buffered_write::write_begin(inode, mapping, pos as u64, len as usize)?;
        *foliop = folio.into_raw();
        *fsdata = KBox::into_raw(begun).cast();
        Ok(())
    }

    fn write_end(_w: VfsWriter, mapping: Mapping, pos: c::loff_t, len: u32, copied: u32,
                 folio: LockedFolio, begun: KBox<WriteBegun>) -> i32 {
        buffered_write::write_end(mapping.inode(), folio, begun, pos as u64, len as usize, copied as usize)
            as i32
    }

    fn invalidate_folio(folio: HeldFolio<'_>, offset: usize, len: usize) {
        if offset == 0 && len >= folio.size() {
            folio.release_state();
        }
    }

    fn release_folio(folio: HeldFolio<'_>, _gfp: c::gfp_t) -> bool {
        if folio.dirty() || folio.writeback() {
            return false;
        }

        folio.release_state();
        true
    }
}

/// An inode's mapping's operations, as NewInode::init() sets them.
pub(crate) static INODE_AOPS: CStatic<c::address_space_operations, InodeInfo> = AopsVTable::<InodeInfo>::STATIC;

/* fseek: */

#[cstruct_macros::incoherent]
impl Folio {
    fn data_offset(&self, pos: u64, min_replicas: u32) -> Option<u64> {
        let mut s = self.lock_state_if_any()?;
        let start = self.sector_index(pos);

        s.sectors()[start..].iter()
            .position(|x| x.has_data() && x.replicas() >= min_replicas)
            .map(|i| ((start + i) << 9) as u64)
    }
}

#[cstruct_macros::incoherent]
impl Mapping {
    /// The first data in [@start, @end), or @end: dirty sectors of at least
    /// @min_replicas replicas, reserved ones counted. EAGAIN if @nonblock and
    /// it would have to wait on a folio lock.
    pub fn seek_data(self, start: u64, end: u64, min_replicas: u32, nonblock: bool) -> Result<u64, BchError> {
        let found = self.walk_folios(start >> PAGE_SHIFT, end >> PAGE_SHIFT, |f| {
            let folio = lock_or_eagain(&f, nonblock)?;

            Ok::<_, BchError>(match folio.data_offset(max(folio.pos(), start), min_replicas) {
                Some(offset) => ControlFlow::Break(min(max(folio.pos() + offset, start), end)),
                None         => ControlFlow::Continue(()),
            })
        })?;

        Ok(found.unwrap_or(end))
    }

    /*
     * Search for a hole in a folio: whether there's one at @offset - none if
     * the folio is filled with data, @offset moved past it. A folio not in the
     * page cache is a hole. EAGAIN if @nonblock and it would wait.
     */
    fn folio_hole(self, offset: &mut u64, min_replicas: u32, nonblock: bool) -> Result<bool, BchError> {
        let fgp = c::FGP_LOCK | if nonblock { c::FGP_NOWAIT } else { 0 };
        let folio = match self.get_folio(*offset >> PAGE_SHIFT, fgp, 0) {
            Ok(f) => f,
            Err(Errno::ENOENT) => return Ok(true),
            Err(e) => return Err(e.into()),
        };

        let Some(mut s) = folio.lock_state_if_any() else { return Ok(true) };
        let start = folio.sector_index(*offset);

        match s.sectors()[start..].iter().position(|x| !x.has_data() || x.replicas() < min_replicas) {
            Some(i) => {
                *offset = max(*offset, folio.pos() + ((start + i) << 9) as u64);
                Ok(true)
            }
            None => {
                *offset = folio.end_pos();
                Ok(false)
            }
        }
    }

    /// The first hole in [@start, @end), or @end - as seek_data() has data.
    pub fn seek_hole(self, start: u64, end: u64, min_replicas: u32, nonblock: bool) -> Result<u64, BchError> {
        let mut offset = start;

        while offset < end && !self.folio_hole(&mut offset, min_replicas, nonblock)? {}

        Ok(min(offset, end))
    }

    /// The hole [@start, @end), in sectors, shrunk to where the page cache
    /// has no data: its start past the data at the front, its end at the next.
    /// EAGAIN if @nonblock and it would have to wait on a folio lock.
    pub fn clamp_data_hole(self, start: &mut u64, end: &mut u64, min_replicas: u32, nonblock: bool)
        -> Result<(), BchError>
    {
        *start = self.seek_hole(*start << 9, *end << 9, min_replicas, nonblock)? >> 9;

        if *start == *end {
            return Ok(());
        }

        *end = self.seek_data(*start << 9, *end << 9, min_replicas, nonblock)? >> 9;
        Ok(())
    }
}
