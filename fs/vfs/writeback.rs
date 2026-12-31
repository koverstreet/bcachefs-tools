// SPDX-License-Identifier: GPL-2.0

//! Buffered writeback: buffered.c's writepages. A writeback walk's dirty
//! sectors, gathered into ios - a bvec table's worth of contiguous sectors at one
//! replica count each. Each io is made in the box of a task of its own, from a
//! pool of the module's, its folios added there, then its task started - its
//! write awaited there, and its folios' writeback ended. Its bvecs grow as
//! folios are added, without waiting for memory: where they can't, the io
//! goes out and a new one, its inline bvecs room enough, takes the folio.
//! A folio's sector states are copied out under its lock to the walk's
//! SectorsCopy: on the stack for a folio of up to 64K, the pool's buffer once
//! the walk meets a bigger one.
//!
//! A sync of one inode - an fsync's - is waited for by its caller, so its
//! ios' tasks are the caller's: spawned Spawn::Leased on a CallerQueue in
//! writepages()' frame, run there and not on workers woken for each step -
//! each holding a lease on it till it's done, so its leases are its ios in
//! flight. They progress only while it runs them, so where writepages() would
//! block with some in flight, it runs them instead: throttled, on its own
//! leases, not the filesystem's count, and for an io's box, the pool's wait.
//!
//! A folio is written from itself, not a copy - writeback_stable, its writers
//! waiting for its writeback - unless its write bounces anyway (encrypted, or
//! nothing to checksum or compress), the inode is mapped writable, the folio
//! may be pinned for DMA (a pin writes without page_mkwrite), or buffered
//! writes keep finding their folios under writeback: ei_writeback_hits, an
//! EWMA (weight 1/16, 1024 a hit), at a quarter or more. A mapping made after
//! the decision writes through page_mkwrite, which waits. No writer waits
//! holding a folio lock: the walk writing the folio may be waiting for that
//! lock, the folio's io not yet submitted.
//!
//! A failed write is EIO on its mapping and on the superblock, for syncfs() -
//! but a revoked subvolume's is ESTALE, on its mapping alone: its data's being
//! thrown away, and another subvolume's syncfs mustn't fail for it.
//!
//! Its sectors past those its index update committed aren't on disk, though
//! writeback marked them allocated as it sent them. So an io keeps what its
//! sectors held before - hole, reservation or extent - as runs, a bvec each
//! of one, and a failed write's go back to that - dirty, if the folio state
//! says it's been dirtied since, so the newer data is written. Under the folio
//! lock, as a writer's reservation is taken from the states it holds them at -
//! tried: truncate locks a folio, then waits on its writeback, which ends after
//! this. A folio whose lock is held keeps its sectors allocated.

use core::pin::Pin;
use crate::c;
use crate::btree::bkey::pos;
use crate::util::errno::Errno;
use crate::alloc::{foreground::{OPEN_BUCKETS_COUNT, Watermark}, write_point::WritePointSpecifier};
use crate::opts::IoOpts;
use crate::util::time_stats::TimeStat;
use crate::posix::inode_info::{InodeInfo, InodeInfoFlag};
use crate::vfs::folio_state::{FolioSector, FolioSectorState as SectorState};
use crate::data::in_flight::Limit;
use crate::debug::params as debug_params;
use crate::alloc::capacity::{DiskReservation, DiskReserved};
use crate::data::write::{write, WriteData, WriteFlags, WriteFor, WriteArgs, Written};
use crate::format::CsumType;
use crate::util::ewma_add;
use core::sync::atomic::Ordering::Relaxed;
use crate::errcode::{BchError, Errcode};
use crate::fs::{Fs, WriteRef};
use crate::locking::MemallocFlags;
use crate::util::alloc::{AllocError, Box};
use crate::os::blkdev::plugged;
use crate::os::bio::{BioRange, BioVecs, Bvec, BvecMempool, Holds};
use crate::util::mempool::Mempool;
use crate::util::rcu_pending::RcuPool;
use crate::data_structures::array_vec::ArrayVec;
use crate::util::refcount::TryRefcount;
use crate::util::task::{CallerQueue, Exclusive, Resume, Spawn, TaskPool, TaskSlot};
use crate::util::alloc::flags;
use core::cell::Cell;
use crate::os::kernel::unlikely;
use crate::os::time::Instant;
use crate::os::module::{Quiesced, ThisModule};
use crate::util::late::{Late, ModuleInit};
use crate::os::workqueue::Queue;
use crate::util::sleep::Sleep;
use crate::os::folio::Wbc;
use super::folio::{FolioGuard, FolioSpan, Mapping};
use crate::vfs::folio::Writeback;
use cstruct_macros::in_place;
use pin_init::{pin_data, pin_init, stack_pin_init};

/// Its op's made as it's submitted, of what it's gathered: the home of its
/// task's box, made in the box, the task started on it once it's gathered.
#[pin_data]
struct Io {
    mapping:     Mapping,
    opts:        IoOpts,
    nr_replicas: u32,
    write_point: WritePointSpecifier,
    /* its folios' reservations, at one count */
    res:         DiskReserved,
    new_i_size:  u64,
    /* its folios' dirty sectors, in i_sectors already: off what its write adds */
    i_sectors_delta: i64,
    /* what it's counted as in the filesystem's writeback_in_flight, once started */
    in_flight_sectors: u32,
    /* where the io starts on disk, and the wbc's request flags */
    sector:      u64,
    req_flags:   u32,
    stable:      bool,
    pages:       BioVecs<Holds<Writeback>>,
    len:         u32,
    before:      ArrayVec<Before, BEFORE_RUNS>,
}

#[derive(Clone, Copy)]
struct Before {
    sectors: u16,
    state:   SectorState,
}

const BEFORE_RUNS: usize = 16;

const _: () = assert!((crate::os::kernel::PAGE_SIZE >> 9) << c::MAX_PAGECACHE_ORDER <= u16::MAX as usize,
                      "a folio's sectors in one writeback run");

impl Before {
    fn merged(&self, sectors: u16, state: SectorState) -> Option<u16> {
        (self.state == state).then(|| self.sectors.checked_add(sectors)).flatten()
    }
}

impl Io {
    fn before_room(&self, sectors: u16, state: SectorState) -> bool {
        !self.before.is_full() || self.before.last().is_some_and(|l| l.merged(sectors, state).is_some())
    }

    fn add_before(&mut self, sectors: u16, state: SectorState) {
        if let Some(last) = self.before.last_mut() && let Some(merged) = last.merged(sectors, state) {
            last.sectors = merged;
        } else {
            self.before.push(Before { sectors, state });
        }
    }

    fn unwritten(&self, indexed: u32) -> i64 {
        let mut runs = self.before.iter().copied();
        let mut run = runs.next();
        let (mut at, mut i_sectors) = (0u32, 0);

        for v in self.pages.iter() {
            let folio = v.folio();
            let locked = folio.try_lock();
            let (mut f, mut left) = (v.offset() >> 9, v.len() >> 9);

            while left > 0 {
                let r = run.as_mut().expect("a writepage io's runs: as many sectors as its bvecs");
                let n = left.min(r.sectors.into());
                let skip = indexed.saturating_sub(at).min(n);

                if locked.is_some() && skip < n {
                    i_sectors += folio.unwritten(f + skip as usize..f + n as usize, r.state);
                }
                (at, f, left, r.sectors) = (at + n, f + n as usize, left - n, r.sectors - n as u16);
                if r.sectors == 0 {
                    run = runs.next();
                }
            }
        }
        i_sectors
    }
}

type Pool = TaskPool<Io, WritepageFut<'static>>;
type Slot = TaskSlot<'static, Io, WritepageFut<'static>, &'static Pool, Exclusive>;

static WRITEPAGES: Late<Pool, ModuleInit> = ::pin_init::zeroed();
static WRITEPAGE_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    WRITEPAGES.init(m, || RcuPool::rcu(4))?;
    Ok(WRITEPAGE_BVECS.init(m, || BvecMempool::new(4))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    WRITEPAGE_BVECS.exit(q);
    WRITEPAGES.exit(q);
}

struct WritepageState<'s> {
    io:     Option<Slot>,
    opts:   IoOpts,
    stable: bool,
    /* a sync of one inode's run queue: its ios in flight its leases */
    sync:   Option<&'s CallerQueue>,
}

/// A sync's ios run till one in flight is done, or none are.
fn sync_run_one(q: &CallerQueue) {
    let ios = q.leases();
    let Ok(()) = q.run_until(Sleep::UNINTERRUPTIBLE, || {
        let now = q.leases();
        (now == 0 || now < ios).then_some(())
    });
}

impl Io {
    fn range(&self) -> BioRange<'_> {
        BioRange::all(&self.pages).take(self.len).erase()
    }

    fn push(&mut self, v: Bvec<Writeback>) -> Result<(), AllocError> {
        let len = v.len();
        self.pages.reserve(1)?;
        self.pages.push(v).expect("a bvec, reserved");
        self.len += len;
        Ok(())
    }
}

const WRITEBACK_HITS_BOUNCE: u64 = 256;

impl InodeInfo {
    pub(super) fn write_found_writeback(&self, hit: bool) {
        let hits = ewma_add(self.ei_writeback_hits.load(Relaxed), if hit { 1024 } else { 0 }, 4);
        self.ei_writeback_hits.store(hits, Relaxed);
    }
}

/// Every sector of each of the io's folios left with no replicas.
fn folios_clear_replicas(io: &Io) {
    for v in io.pages.iter() {
        v.folio().clear_replicas(..);
    }
}

fn set_writeback_error(mapping: Mapping, e: &BchError) {
    if e.matches(Errcode::ESTALE_subvolume_revoked) {
        mapping.set_wb_err(Errno::ESTALE.to_errno())
    } else {
        mapping.set_error(Errno::EIO.to_errno())
    }
}

fn writepage_io_done(io: &mut Io, written: Written) {
    let mapping = io.mapping;
    let inode = mapping.inode();
    let i_sectors_delta = io.i_sectors_delta + written.i_sectors_delta;

    if let Err(e) = &written.ret {
        inode.ei_flags.set(InodeInfoFlag::EI_INODE_ERROR, true);
        set_writeback_error(mapping, e);
        inode.i_sectors_acct(None, io.unwritten(written.sectors));
    }

    if written.ret.is_err() || written.inline {
        folios_clear_replicas(io);
    }

    /*
     * racing with fallocate can cause us to add fewer sectors than
     * expected - but we shouldn't add more sectors than expected:
     */
    crate::warn_once!(i_sectors_delta > 0, inode.fs(),
        "writeback added {i_sectors_delta} sectors to inode {}: its dirty sectors {}, the write's {} \
         ({} sectors at {}, inline {}, {:?})",
        inode.inum().inum, io.i_sectors_delta, written.i_sectors_delta,
        written.sectors, io.sector, written.inline, written.ret);

    /*
     * (error (due to going RO) halfway through a page can screw that up
     * slightly)
     * XXX wtf?
       BUG_ON(io->op.op.i_sectors_delta >= PAGE_SECTORS);
     */

    /*
     * The writeback flag is effectively our ref on the inode -
     * fixup i_blocks before calling folio_end_writeback:
     */
    inode.i_sectors_acct(None, i_sectors_delta);

    io.pages.clear();
    io.len = 0;

    let fs = inode.fs();
    fs.vfs.writeback_in_flight.done(io.in_flight_sectors);
    fs.vfs.writeback_done.wake();
}

#[in_place(WritepageFut, Start)]
async fn writepage_task<'h>(io: &'h mut Io, write_ref: WriteRef) {
    let inode = io.mapping.inode();
    let op = &mut WriteArgs {
        subvol:      inode.inum().subvol,
        pos:         pos(inode.inum().inum, io.sector),
        target:      io.opts.foreground_target,
        write_point: io.write_point,
        new_i_size:  io.new_i_size,
        req_flags:   io.req_flags,
        ..WriteArgs::new(&write_ref, io.opts)
    };
    op.bits.set_nr_replicas(io.nr_replicas as u8);
    if io.stable {
        op.set(WriteFlags::pages_stable);
    }

    let mut res = DiskReservation { c: write_ref, r: core::mem::take(&mut io.res) };
    let written = write(op, &mut res, WriteData::Vecs(io.range()), WriteFor::Inode(&inode.ei_devs_need_flush),
                        Resume::queue(Queue::system_dfl()))
        .await;
    writepage_io_done(io, written);
}

fn writepage_do_io(w: &mut WritepageState) {
    let mut slot = w.io.take().expect("writepage_do_io() with no io");
    let io = Pin::into_inner(slot.home());
    let mapping = io.mapping;
    let fs = mapping.inode().fs();

    // in flight from here, as writepage_io_done() counts it done either way
    io.in_flight_sectors = io.len >> 9;
    fs.vfs.writeback_in_flight.start(io.in_flight_sectors);

    let Some(write) = fs.writes.tryget() else {
        io.res.put(fs);
        let ret = Err(fs.err(Errcode::erofs_no_writes_data_write));
        return writepage_io_done(io, Written { ret, sectors: 0, i_sectors_delta: 0, inline: false });
    };

    slot.start(w.sync.map_or(Spawn::Inline, |q| Spawn::Leased(q.lend())), fs.tasks(), Start(write));
    if let Some(q) = w.sync {
        q.run_ready();
    }
}

/*
 * Get a writepage io and add @page to it - appending to an existing one if
 * possible, else allocating a new one:
 */
// not inlined: making the io would be in writepages()' frame, under every io it starts
#[inline(never)]
fn writepage_io_alloc(wbc: &Wbc, w: &mut WritepageState, mapping: Mapping,
                      sector: u64, nr_replicas: u32, res_nr_replicas: u32, stable: bool) {
    let inode = mapping.inode();

    // by reference: pin_init!() would hold a copy
    let opts = &w.opts;
    let mut io = loop {
        let ours = w.sync.filter(|q| q.leases() != 0);
        let nowait = ours.map(|_| MemallocFlags::for_gfp(flags::NOWAIT));
        let io = Slot::exclusive_in::<_, BchError>(&*WRITEPAGES, pin_init!(Io {
            mapping,
            opts:        *opts,
            nr_replicas,
            write_point: WritePointSpecifier::hashed(inode.ei_last_dirtied.get() as usize),
            res:         DiskReserved { sectors: Cell::new(0), nr_replicas: Cell::new(res_nr_replicas) },
            new_i_size:  u64::MAX,
            i_sectors_delta: 0,
            in_flight_sectors: 0,
            sector,
            req_flags:   wbc.write_flags(),
            stable,
            pages:       BioVecs::<Holds<Writeback>>::new_in(WRITEPAGE_BVECS.alloc()),
            len:         0,
            before:      ArrayVec::new(),
        }));
        drop(nowait);
        match (io, ours) {
            (Ok(io), _)       => break io,
            (Err(_), Some(q)) => sync_run_one(q),
            (Err(e), None)    => panic!("a writepage io's box: its pool waits for an element: {e}"),
        }
    };
    w.io = Some(io);
}

fn throttle_writes(fs: &Fs, sync: Option<&CallerQueue>) {
    if debug_params::writeback_throttle_disabled() {
        return;
    }

    let reserved = OPEN_BUCKETS_COUNT -
        (OPEN_BUCKETS_COUNT - crate::alloc::foreground::open_buckets_reserved(Watermark::normal)) / 2;
    let limit = Limit::writeback(fs);

    loop {
        let open_buckets_seen = fs.allocator.open_buckets_events.snapshot();
        let journal_seen = fs.journal.async_wait.snapshot();
        let in_flight_seen = fs.vfs.writeback_done.snapshot();
        let open_buckets_low = unlikely(u32::from(fs.allocator.freelist_lock.open_buckets_nr_free.get()) <= reserved);
        let journal_low = Watermark::normal < fs.journal.watermark() && fs.journal.error().is_ok();

        let (stat, events, seen) = if open_buckets_low {
            (TimeStat::blocked_writeback_open_buckets, &fs.allocator.open_buckets_events, open_buckets_seen)
        } else if journal_low {
            (TimeStat::blocked_writeback_journal, &fs.journal.async_wait, journal_seen)
        } else if sync.map_or(!fs.vfs.writeback_in_flight.under(limit), |q| !limit.ios_under(q.leases())) {
            (TimeStat::blocked_writeback_in_flight, &fs.vfs.writeback_done, in_flight_seen)
        } else {
            break;
        };

        let start = Instant::now();
        match sync.filter(|q| q.leases() != 0) {
            Some(q) => sync_run_one(q),
            None    => { let Ok(()) = events.wait(seen, Sleep::UNINTERRUPTIBLE); }
        }
        fs.time(stat).update(start);
    }
}

fn writepage(folio: FolioGuard<'_>, wbc: &Wbc, w: &mut WritepageState, tmp: &mut SectorsCopy<'_>) {
    let mapping = folio.mapping().expect("a folio in writeback with no mapping");
    let inode = mapping.inode();
    let fs = inode.fs();
    let i_size = inode.v.size();

    debug_assert!(folio.uptodate(), "writing back a folio that isn't uptodate");

    // dirty with no sector state: all of it's written - see dirty_stateless()
    if folio.create_private(fs.block_bytes() as usize).is_none() {
        // nothing to redirty it with: it fails as a write would
        mapping.set_error(Errno::EIO.to_errno());
        let mut msg = crate::ratelimit!(fs.log()).msg();
        write!(msg, "inode {}: no memory for the sector state of dirty folio at {}, not written",
               inode.inum().inum, folio.pos());
        return;
    }
    inode.dirty_stateless(&folio);

    'do_io: {
        /* Is the folio fully inside i_size? */
        if folio.end_pos() <= i_size {
            break 'do_io;
        }

        /* Is the folio fully outside i_size? (truncate in progress) */
        if folio.pos() >= i_size {
            inode.undirty_folio(FolioSpan::whole(&folio));
            return;
        }

        /*
         * The folio straddles i_size.  It must be zeroed out on each and every
         * writepage invocation because it may be mmapped.  "A file is mapped
         * in multiples of the folio size.  For a file that is not a multiple of
         * the  folio size, the remaining memory is zeroed when mapped, and
         * writes to that region are not written out to the file."
         */
        let f_offset = (i_size - folio.pos()) as usize;
        folio.zero_segment(f_offset, folio.size());

        inode.undirty_folio(FolioSpan::new(&folio, i_size, folio.end_pos()));
    }

    let f_sectors = folio.nr_sectors();

    /*
     * Things get really hairy with errors during writeback:
     */
    folio.reserve_writeback(inode).expect("writeback's disk reservation can't fail");

    /* Before unlocking the page, get copy of reservations: */
    let tmp = tmp.room(f_sectors);
    let stable = w.stable && !folio.maybe_dma_pinned();
    let (nr_replicas_this_write, res_nr_replicas) = folio.mark_written(w.opts.compression.compresses(), stable, tmp);

    let folio = folio.start_writeback();

    let mut offset = 0;
    for run in tmp.chunk_by(|a, b| a.has_data() == b.has_data() && a.state.undirty() == b.state.undirty()) {
        let start = offset;
        offset += run.len();
        if !run[0].has_data() {
            continue;
        }

        let sector = folio.sector() + start as u64;

        /*
         * One io's reservation is charged at one count, so a folio in
         * another slot starts a new io, as a differing width does.
         */
        if let Some(io) = w.io.as_ref() {
            if io.nr_replicas != nr_replicas_this_write ||
               io.res.nr_replicas.get() != res_nr_replicas ||
               io.stable != stable ||
               io.pages.len() >= c::BIO_MAX_VECS as usize ||
               io.len > u32::MAX - (run.len() << 9) as u32 ||
               io.sector + u64::from(io.len >> 9) != sector ||
               !io.before_room(run.len() as u16, run[0].state.undirty()) {
                writepage_do_io(w);
            }
        }

        if w.io.is_none() {
            writepage_io_alloc(wbc, w, mapping, sector, nr_replicas_this_write, res_nr_replicas, stable);
        }

        let bvec = || Bvec::new(folio.share(), start << 9, run.len() << 9);
        let pushed = {
            let _nowait = MemallocFlags::for_gfp(flags::NOWAIT);
            Pin::into_inner(w.io.as_mut().expect("an io, just made").home()).push(bvec())
        };
        if pushed.is_err() {
            writepage_do_io(w);
            writepage_io_alloc(wbc, w, mapping, sector, nr_replicas_this_write, res_nr_replicas, stable);
            Pin::into_inner(w.io.as_mut().expect("an io, just made").home()).push(bvec())
                .expect("a new writepage io's inline bvecs: room for one");
        }

        let io = Pin::into_inner(w.io.as_mut().expect("an io, just made").home());
        assert!(io.mapping == mapping, "a writepage io of another inode");

        io.res.sectors.set(io.res.sectors.get() +
                           run.iter().map(|x| u64::from(x.bits.replicas_reserved())).sum::<u64>());
        io.i_sectors_delta -= run.iter().filter(|x| x.state == SectorState::dirty).count() as i64;
        io.add_before(run.len() as u16, run[0].state.undirty());
        io.new_i_size = i_size;
    }

    drop(folio);
}

const SECTORS_INLINE: usize = 128;

struct SectorsCopy<'p> {
    inline: [FolioSector; SECTORS_INLINE],
    big:    Option<Box<[FolioSector], &'p Mempool<[FolioSector]>>>,
    pool:   &'p Mempool<[FolioSector]>,
}

impl<'p> SectorsCopy<'p> {
    fn new(pool: &'p Mempool<[FolioSector]>) -> Self {
        SectorsCopy { inline: [FolioSector::default(); SECTORS_INLINE], big: None, pool }
    }

    fn room(&mut self, n: usize) -> &mut [FolioSector] {
        if n <= SECTORS_INLINE {
            return &mut self.inline[..n];
        }
        let pool = self.pool;
        let big = self.big.get_or_insert_with(|| {
            let _noio = MemallocFlags::noio();
            Box::try_zeroed_slice_in(pool.element_size() / size_of::<FolioSector>(), pool)
                .expect("a pool's allocation: it waits for an element")
        });
        &mut big[..n]
    }
}

pub(super) fn writepages(mapping: Mapping, wbc: Wbc) -> i32 {
    let inode = mapping.inode();
    let fs = inode.fs();
    let mut tmp = SectorsCopy::new(&fs.vfs.writepage_buf_pool);
    stack_pin_init!(let runq = CallerQueue::init());
    let opts = inode.io_opts();
    let csum = fs.data_checksum_type(&opts, None);
    let mut w = WritepageState {
        io:     None,
        opts,
        stable: !csum.is_encryption() &&
                (csum != CsumType::none || opts.compression.compresses()) &&
                inode.ei_writeback_hits.load(Relaxed) < WRITEBACK_HITS_BOUNCE &&
                !mapping.writably_mapped(),
        sync:   wbc.syncs_one_inode().then_some(&*runq),
    };

    let ret = plugged(|| {
        let mut ret = 0;

        loop {
            throttle_writes(fs, w.sync);
            let Some(folio) = wbc.next(mapping, &mut ret) else { break };
            writepage(folio, &wbc, &mut w, &mut tmp);
        }

        if w.io.is_some() {
            writepage_do_io(&mut w);
        }
        ret
    });

    ret
}
