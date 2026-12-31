// SPDX-License-Identifier: GPL-2.0

//! A page cache folio's bcachefs state: each sector's allocation state and
//! replicas, the disk reservation it holds for writeback, and the read and
//! writeback hold counts. Callers see only Folio's operations - queries, and
//! transitions over a range of sectors; how it's stored is private to this file.
//!
//! It lives in folio->private, in one of two forms, fixed when it's created:
//! - Inline, for a folio of exactly one block: the word is the state, tagged
//!   in bit 0. Ranges are always in whole blocks, so a one-block folio's
//!   sectors are always alike - one run - and a transition is a cmpxchg on
//!   the word.
//! - FolioSectors, for anything bigger: the word points to it, and a
//!   transition runs under its lock.
//! A transition may be retried if its cmpxchg races, so it only computes; its
//! side effects - reservation moved, i_sectors changed - are applied from what
//! it returns, afterwards.
//!
//! Operations walk sectors as runs: a range of identical sectors. A per-sector
//! count or charge is multiplied by the run's length.
//!
//! A sector in state dirty (dirty, with nothing on disk or reserved) is counted
//! in the inode's i_sectors; transitions return the change.
//!
//! The sectors' reservation is charged at replicas_reserved_at, and a
//! DiskReserved moving reservation to or from them must be in the same slot.
//! The inode's replica count can change while folios are dirty, so whichever is
//! lower is raised first.
//!
//! A hold - a read's folio lock, or writeback - is a count plus whether the
//! count owns the hold; os/folio's HoldRef recreates the hold from the folio.
//! An inline folio is in at most one io of each kind, so its counts are at most
//! two.
//!
//! writeback_stable: its writeback writes from the folio, not a copy, so its
//! data mustn't change till writeback ends - set by writepage, meaningless
//! once the folio's no longer under writeback. dirtied_since_writeback: its
//! sectors have been dirtied since writeback last sent them - a failed write's
//! are dirty again, not just unwritten, if so.
//!
//! A folio's state is created before it's read into, and partially_uptodate is
//! the read path's to maintain.

#![allow(non_camel_case_types)]

use core::cmp::{max, min};
use core::ops::{Bound::{Excluded, Included, Unbounded}, Range, RangeBounds};
use core::ffi::c_void;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering::{AcqRel, Acquire, Relaxed}};
use core::{mem, slice};
use pin_init::{init, Zeroable};

use cstruct_macros::{bitfield, stable_enum, BitfieldMembers, MaybeZeroable, TypeInfo};
use nestify::nest;

use crate::alloc::capacity::DiskReserved;
use crate::btree::bkey::BkeySC;
use self::FolioSectorState as SectorState;
use crate::data::extents::{Allocation, BkeyVExtents};
use crate::fs::Fs;
use crate::new_lock;
use crate::locking::{Locked, SpinLockIrq};
use crate::data_structures::dst_array::DstArray;
use crate::util::alloc::AllocError;
use crate::util::thin::{ThinBox, ThinRef};
use crate::os::folio::{FolioPrivate, HoldKind};

use super::folio::{Folio, ReadPart};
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

/// All of a folio's state but its sectors.
#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
pub struct FolioState {
    /* are the sectors up to date with the btree? says nothing about the data */
    state_uptodate: bool,
    /* the count the sectors' replicas_reserved is charged at, and released at */
    replicas_reserved_at: u8,
    /*
     * A foreground reservation fell back: writeback shouldn't insist on the
     * inode's count - see Folio::reserve_writeback().
     */
    reserved_degraded: bool,
    reads: Hold,
    writeback: Hold,
    /* the read's window handed out all of the folio from read_from on */
    read_covered: bool,
    read_failed: bool,
    writeback_stable: bool,
    dirtied_since_writeback: bool,
    /*
     * The data: sectors [0, partially_uptodate) are read but the folio
     * isn't uptodate. One offset suffices because reads start at the front
     * of the folio; 0 means nothing partial. Set by a read's window as it
     * stops inside the folio; cleared by the read's last count if it failed,
     * or read the rest.
     */
    partially_uptodate: u16,
}

#[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
struct Hold {
    count: u16,
    owned: bool,
}

impl Hold {
    fn start(&mut self, owned: bool) {
        assert!(self.count == 0, "a folio's hold started again with {} counts held", self.count);
        *self = Hold { count: 1, owned };
    }

    fn get(&mut self) {
        self.count += 1;
    }

    fn put(&mut self) -> Option<bool> {
        self.count = self.count.checked_sub(1).expect("a folio's hold put with no counts held");
        (self.count == 0).then_some(self.owned)
    }
}

pub type FolioSectors = Locked<SpinLockIrq, DstArray<FolioState, FolioSector, u32>>;

/* tag: set; a FolioSectors' address, 8-aligned, has it clear */
#[bitfield(u32)]
struct Inline {
    tag:               bool,
    #[bits(8)] bits:   FolioSectorBits,
    #[bits(3)] state:  SectorState,
    reserved_at:       u4,
    uptodate:          bool,
    degraded:          bool,
    #[bits(3)] reads:  InlineHold,
    #[bits(3)] writeback: InlineHold,
    read_covered:      bool,
    read_failed:       bool,
    writeback_stable:  bool,
    dirtied_since_writeback: bool,
    __pad:             u4,
}

const _: () = assert!(Inline::new().with_tag(true).into_bits() == 1, "an inline folio state's tag, bit 0");

#[bitfield(u8)]
struct InlineHold {
    count: u2,
    owned: bool,
    __pad: u5,
}

impl Inline {
    fn of(word: *mut c_void) -> Option<Self> {
        let w = Inline::from_bits(word.addr() as u32);
        w.tag().then_some(w)
    }

    fn word(self) -> *mut c_void {
        ptr::without_provenance_mut(self.into_bits() as usize)
    }

    fn decode(self) -> (FolioState, FolioSector) {
        let hold = |h: InlineHold| Hold { count: h.count().into(), owned: h.owned() };
        (FolioState {
            state_uptodate:       self.uptodate(),
            replicas_reserved_at: self.reserved_at(),
            reserved_degraded:    self.degraded(),
            reads:                hold(self.reads()),
            writeback:            hold(self.writeback()),
            read_covered:         self.read_covered(),
            read_failed:          self.read_failed(),
            writeback_stable:     self.writeback_stable(),
            dirtied_since_writeback: self.dirtied_since_writeback(),
            partially_uptodate:   0,
        }, FolioSector { bits: self.bits(), state: self.state() })
    }

    fn encode(head: FolioState, x: FolioSector) -> Self {
        assert!(head.partially_uptodate == 0, "a one-block folio read {} sectors in part", head.partially_uptodate);
        let hold = |h: Hold| {
            assert!(h.count < 4, "a one-block folio's hold with {} counts held", h.count);
            InlineHold::new().with_count(h.count as u8).with_owned(h.owned)
        };
        Inline::new()
            .with_tag(true)
            .with_uptodate(head.state_uptodate)
            .with_reserved_at(head.replicas_reserved_at)
            .with_degraded(head.reserved_degraded)
            .with_reads(hold(head.reads))
            .with_writeback(hold(head.writeback))
            .with_read_covered(head.read_covered)
            .with_read_failed(head.read_failed)
            .with_writeback_stable(head.writeback_stable)
            .with_dirtied_since_writeback(head.dirtied_since_writeback)
            .with_bits(x.bits)
            .with_state(x.state)
    }
}

struct Sectors<'a> {
    each: &'a mut [FolioSector],
    run:  usize,
}

impl Sectors<'_> {
    fn len(&self) -> usize {
        self.each.len() * self.run
    }

    fn span(&self, sectors: impl RangeBounds<usize>) -> Range<usize> {
        let start = match sectors.start_bound() { Included(&i) => i, Excluded(&i) => i + 1, Unbounded => 0 };
        let end   = match sectors.end_bound()   { Included(&i) => i + 1, Excluded(&i) => i, Unbounded => self.len() };
        start..max(start, end)
    }

    fn runs(&self, sectors: impl RangeBounds<usize>) -> impl Iterator<Item = (Range<usize>, FolioSector)> + '_ {
        let (span, run) = (self.span(sectors), self.run);
        let first = span.start / run;
        let end = if span.is_empty() { first } else { span.end.div_ceil(run) };
        self.each[first..end].iter().zip(first..)
            .map(move |(&x, i)| (max(i * run, span.start)..min((i + 1) * run, span.end), x))
    }

    fn runs_mut(&mut self, sectors: impl RangeBounds<usize>) -> impl Iterator<Item = (Range<usize>, &mut FolioSector)> + '_ {
        let (span, run) = (self.span(sectors), self.run);
        assert!(span.is_empty() || (span.start % run == 0 && span.end % run == 0),
                "sectors {span:?} of runs of {run}, in part");
        let first = span.start / run;
        self.each[first..span.end / run].iter_mut().zip(first..).map(move |(x, i)| (i * run..(i + 1) * run, x))
    }
}

/* what it held, and at: the caller moves it */
fn raise_reserved_at(head: &mut FolioState, s: &Sectors<'_>, nr_replicas: u32) -> (u64, u32) {
    let at = u32::from(head.replicas_reserved_at);
    if nr_replicas <= at {
        return (0, at);
    }
    head.replicas_reserved_at = nr_replicas as u8;
    (s.runs(..).map(|(run, x)| run.len() as u64 * u64::from(x.bits.replicas_reserved())).sum(), at)
}

impl FolioSector {
    /// Whether it has data: dirty, or written.
    pub(crate) fn has_data(&self) -> bool {
        self.state >= SectorState::dirty
    }

    fn replicas(&self) -> u32 {
        u32::from(self.bits.nr_replicas()) + u32::from(self.bits.replicas_reserved())
    }

    fn replicas_to_reserve(&self, nr_replicas: u32) -> u32 {
        nr_replicas.saturating_sub(self.replicas())
    }

    fn set_state(&mut self, state: SectorState) -> i64 {
        let i_sectors = i64::from(state == SectorState::dirty) - i64::from(self.state == SectorState::dirty);
        self.state = state;
        i_sectors
    }
}

impl FolioPrivate<InodeInfo> for FolioSectors {
    fn alloc(size: usize, block_bytes: usize) -> Option<NonNull<c_void>> {
        if size == block_bytes {
            return NonNull::new(Inline::encode(FolioState::default(), FolioSector::default()).word());
        }
        let state = init!(FolioState { ..Zeroable::init_zeroed() }? AllocError);
        let b = ThinBox::<Self>::pin_init(size >> 9, new_lock!(<- DstArray::new(state), (), "FolioSectors")).ok()?;
        Some(ThinBox::into_raw(b).cast())
    }

    unsafe fn free(word: NonNull<c_void>) {
        if Inline::of(word.as_ptr()).is_none() {
            drop(unsafe { ThinBox::<Self>::from_raw(word.cast()) })
        }
    }

    /// Uptodate if the window covered it and no extent's read of it failed.
    fn read_ended(folio: &Folio) -> bool {
        folio.with_state(|head, _| {
            let failed = mem::take(&mut head.read_failed);
            let uptodate = mem::take(&mut head.read_covered) && !failed;
            /* what partially_uptodate says was read may be what failed: */
            if uptodate || failed {
                head.partially_uptodate = 0;
            }
            uptodate
        })
    }

    fn hold_start(folio: &Folio, hold: HoldKind, owned: bool) {
        folio.with_state(|head, _| head.hold(hold).start(owned))
    }

    fn hold_get(folio: &Folio, hold: HoldKind) {
        folio.with_state(|head, _| head.hold(hold).get())
    }

    fn hold_put(folio: &Folio, hold: HoldKind) -> Option<bool> {
        folio.with_state(|head, _| head.hold(hold).put())
    }
}

impl FolioState {
    fn hold(&mut self, hold: HoldKind) -> &mut Hold {
        match hold {
            HoldKind::Read      => &mut self.reads,
            HoldKind::Writeback => &mut self.writeback,
        }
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
    fn with_state<R>(&self, f: impl FnMut(&mut FolioState, &mut Sectors<'_>) -> R) -> R {
        self.with_state_if_any(f).expect("a folio's FolioSectors")
    }

    /* inline, written only if @f changed it */
    fn with_state_if_any<R>(&self, mut f: impl FnMut(&mut FolioState, &mut Sectors<'_>) -> R) -> Option<R> {
        let word = self.private()?;
        let p = word.load(Relaxed);
        if Inline::of(p).is_none() {
            let mut s = unsafe { ThinRef::<FolioSectors>::from_raw(NonNull::new(p)?.cast()) }.get().lock();
            let (head, each) = s.parts_mut();
            return Some(f(head, &mut Sectors { each, run: 1 }));
        }

        let mut ret = None;
        let _ = word.fetch_update(AcqRel, Acquire, |p| {
            let old = Inline::of(p).expect("an inline folio state");
            let (mut head, mut x) = old.decode();
            ret = Some(f(&mut head, &mut Sectors { each: slice::from_mut(&mut x), run: self.nr_sectors() }));
            let new = Inline::encode(head, x);
            (new.into_bits() != old.into_bits()).then(|| new.word())
        });
        ret
    }

    pub fn partially_uptodate(&self) -> u16 {
        self.with_state(|head, _| head.partially_uptodate)
    }

    pub fn set_partially_uptodate(&self, sectors: u16) {
        self.with_state(|head, _| head.partially_uptodate = sectors)
    }

    /// An extent's read of part of it failed: its read ends not uptodate.
    pub fn read_failed(&self) {
        self.with_state(|head, _| head.read_failed = true)
    }

    pub fn state_uptodate(&self) -> bool {
        self.with_state(|head, _| head.state_uptodate)
    }

    pub fn mark_state_uptodate(&self) {
        self.with_state(|head, _| head.state_uptodate = true)
    }

    pub fn reserved_degraded(&self) -> bool {
        self.with_state(|head, _| head.reserved_degraded)
    }

    pub fn under_stable_writeback(&self) -> bool {
        self.writeback() && self.with_state_if_any(|head, _| head.writeback_stable).unwrap_or(false)
    }

    pub fn set_sectors(&self, sectors: Range<usize>, nr_ptrs: u32, state: SectorState) {
        self.with_state(|head, s| {
            assert!(sectors.start < s.len());
            if sectors.end == s.len() {
                head.state_uptodate = true;
            }

            for (_, x) in s.runs_mut(sectors.clone()) {
                x.bits.set_nr_replicas(nr_ptrs as u8);
                x.state = state;
            }
        })
    }

    pub fn sector_has_data(&self, i: usize) -> bool {
        self.with_state(|_, s| s.runs(i..=i).any(|(_, x)| x.has_data()))
    }

    pub fn sectors_short(&self, sectors: impl RangeBounds<usize> + Clone, nr_replicas: u32) -> bool {
        self.with_state(|_, s| s.runs(sectors.clone()).any(|(_, x)| x.replicas_to_reserve(nr_replicas) != 0))
    }

    pub fn sectors_unallocated(&self, sectors: Range<usize>) -> u64 {
        self.with_state(|_, s| {
            s.runs(sectors.clone())
                .filter(|(_, x)| x.state == SectorState::unallocated)
                .map(|(run, _)| run.len() as u64).sum()
        })
    }

    pub fn first_data(&self, from: usize, min_replicas: u32) -> Option<usize> {
        self.with_state_if_any(|_, s| {
            s.runs(from..)
                .find(|(_, x)| x.has_data() && x.replicas() >= min_replicas)
                .map(|(run, _)| run.start)
        }).flatten()
    }

    /// A folio with no state is a hole: @from.
    pub fn first_hole(&self, from: usize, min_replicas: u32) -> Option<usize> {
        self.with_state_if_any(|_, s| {
            s.runs(from..)
                .find(|(_, x)| !x.has_data() || x.replicas() < min_replicas)
                .map(|(run, _)| run.start)
        }).unwrap_or(Some(from))
    }

    /// Each sector reserved up to @res's count, out of @res.
    pub fn dirty_sectors(&self, fs: &Fs, sectors: Range<usize>, res: &DiskReserved, degraded: bool) -> i64 {
        let (nr_replicas, budget) = (res.nr_replicas.get(), res.sectors.get());

        let ((moved, from), at, spent, i_sectors) = self.with_state(|head, s| {
            assert!(head.state_uptodate);
            let moved = raise_reserved_at(head, s, nr_replicas);
            head.reserved_degraded |= degraded;
            head.dirtied_since_writeback = true;

            let (mut spent, mut i_sectors) = (0, 0);
            for (run, x) in s.runs_mut(sectors.clone()) {
                let n = run.len() as u64;
                /*
                 * This can happen if we race with the error path in
                 * bch2_writepage_io_done() - an even share of what's left,
                 * and reserve_writeback() tops up what's short:
                 */
                let replicas = min(u64::from(x.replicas_to_reserve(nr_replicas)), (budget - spent) / n);

                x.bits.set_replicas_reserved(x.bits.replicas_reserved() + replicas as u8);
                spent += n * replicas;
                i_sectors += n as i64 * x.set_state(x.state.dirty());
            }
            (moved, u32::from(head.replicas_reserved_at), spent, i_sectors)
        });

        fs.reserved_move_slot(moved, from, at);
        res.set_nr_replicas(fs, at);
        res.sectors.set(budget - spent);
        i_sectors
    }

    /// Only what each lacks: reserved copies stay until the sector is written,
    /// so topping up clean sectors would pile them up.
    pub fn top_up_sectors(&self, fs: &Fs, granted: u32, res: &DiskReserved) {
        let ((moved, from), at, spent) = self.with_state(|head, s| {
            let moved = raise_reserved_at(head, s, granted);
            let spent: u64 = s.runs_mut(..).map(|(run, x)| {
                let r = x.replicas_to_reserve(granted);
                x.bits.set_replicas_reserved(x.bits.replicas_reserved() + r as u8);
                run.len() as u64 * u64::from(r)
            }).sum();
            (moved, u32::from(head.replicas_reserved_at), spent)
        });

        fs.reserved_move_slot(moved, from, at);
        res.set_nr_replicas(fs, at);
        res.sectors.set(res.sectors.get() - spent);
    }

    pub fn undirty_sectors(&self, sectors: Range<usize>, res: &DiskReserved) -> i64 {
        let Some((at, released, i_sectors)) = self.with_state_if_any(|head, s| {
            let (mut released, mut i_sectors) = (0, 0);
            for (run, x) in s.runs_mut(sectors.clone()) {
                let n = run.len() as u64;
                released += n * u64::from(x.bits.replicas_reserved());
                x.bits.set_replicas_reserved(0);
                i_sectors += n as i64 * x.set_state(x.state.undirty());
            }
            (u32::from(head.replicas_reserved_at), released, i_sectors)
        }) else { return 0 };

        /* release at the count the folio's sectors were charged at */
        res.nr_replicas.set(at);
        res.sectors.set(res.sectors.get() + released);
        i_sectors
    }

    pub fn mark_reserved(&self, sectors: Range<usize>) -> i64 {
        self.with_state_if_any(|_, s| {
            s.runs_mut(sectors.clone()).map(|(run, x)| run.len() as i64 * x.set_state(x.state.reserve())).sum()
        }).unwrap_or(0)
    }

    pub fn clear_replicas(&self, sectors: impl RangeBounds<usize> + Clone) {
        self.with_state_if_any(|_, s| {
            for (_, x) in s.runs_mut(sectors.clone()) {
                x.bits.set_nr_replicas(0);
            }
        });
    }

    pub fn unwritten(&self, sectors: Range<usize>, before: SectorState) -> i64 {
        self.with_state_if_any(|head, s| {
            let state = if head.dirtied_since_writeback { before.dirty() } else { before };
            s.runs_mut(sectors.clone())
                .filter(|(_, x)| x.state == SectorState::allocated)
                .map(|(run, x)| run.len() as i64 * x.set_state(state))
                .sum()
        }).unwrap_or(0)
    }

    pub fn unallocate_sectors(&self, sectors: Range<usize>) -> i64 {
        self.with_state_if_any(|_, s| {
            s.runs_mut(sectors.clone()).map(|(run, x)| {
                x.bits.set_nr_replicas(0);
                run.len() as i64 * x.set_state(SectorState::unallocated)
            }).sum()
        }).unwrap_or(0)
    }

    /// Copies the sectors to @snapshot, then marks those with data allocated,
    /// at the fewest replicas any of them has - or none, if @compressed.
    /// Returns those replicas, and the count the reservation was charged at.
    pub fn mark_written(&self, compressed: bool, stable: bool, snapshot: &mut [FolioSector]) -> (u32, u32) {
        self.with_state(|head, s| {
            head.writeback_stable = stable;
            head.dirtied_since_writeback = false;
            for (run, x) in s.runs(..) {
                snapshot[run].fill(x);
            }
            let nr_replicas = snapshot.iter().filter(|x| x.has_data()).map(|x| x.replicas()).min().unwrap_or(u32::MAX);

            for (_, x) in s.runs_mut(..).filter(|(_, x)| x.has_data()) {
                x.bits.set_nr_replicas(if compressed { 0 } else { nr_replicas as u8 });
                x.bits.set_replicas_reserved(0);
                x.state = SectorState::allocated;
            }

            head.reserved_degraded = false;
            (nr_replicas, u32::from(head.replicas_reserved_at))
        })
    }
}

#[cstruct_macros::incoherent]
impl ReadPart {
    /// The window handed out all of it, from read_from on.
    pub fn covered(&self) {
        self.with_state(|head, _| head.read_covered = true)
    }
}
