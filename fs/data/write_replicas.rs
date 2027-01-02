// SPDX-License-Identifier: GPL-2.0

//! A write's replicas, written: a clone of the write's bvecs for each of its
//! key's pointers - a data write's, each of its write point's buckets - from
//! the device's set, given to its IO - each clone's end its own, in its
//! endio, what it came to put to the write's Gather: whether it failed, and a
//! data write's appends, where each Landed - and what failed returned, once
//! all are done.
//!
//! What's in flight frees itself, so a clone's set is waited on whatever the
//! write has in flight.

use crate::btree::{bkey::prelude::*, bkey::{pos, BkeyI, BkeySC}};
use crate::c;
use crate::errcode::{status::BLK_STS_REMOVED, BchError};
use crate::init::dev::AtomicDevsMask;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::dev_bio::{DevBio, DevErrs, Holding};
use crate::data::nocow_locking::NocowKind;
use crate::data::ptrs::Ptrs;
use crate::data_structures::array_vec::ArrayVec;
use crate::format::{DataType, BKEY_PTRS_MAX};
use crate::fs::{Dev, Fs};
use crate::locking::MemallocFlags;
use crate::os::kernel::WRITE;
use crate::sb::members::{BlockDev, DevIoRef, IoRefIdx, DevReadRefKind};
use crate::os::bio::{Bio, BioOwner, BioRange, BioSet, Cloned, Data, Gathered, HasBio, Remapped};
use crate::util::gather::{Fold, Gather, GatherWait, Scope};
use crate::util::task::{waiter, Resume, Resumed};
use cstruct_macros::args_stored_once;
use pin_init::stack_pin_init;

const PTRS: usize = BKEY_PTRS_MAX as usize;

#[derive(Clone, Copy)]
pub enum Dest {
    At(u64),
    Append { zone: u64, extent: u16 },
}

#[derive(Clone, Copy)]
pub struct Replica {
    pub dev:  u8,
    pub dest: Dest,
}

/// What writes' replicas came to - one key's, or each extent's of a data
/// write's pass: the devices that failed, with their errors.
///
/// Failures past a key's pointers' worth aren't kept: a key's - a btree
/// node's - can't have more, nor a cow pass's, whose devices are its open
/// buckets'; a nocow pass's can, but it fails the whole write on any.
pub type ReplicaErrs = DevErrs<PTRS>;

#[derive(Clone, Copy)]
pub struct Landed {
    pub dev:    u8,
    pub extent: u16,
    pub sector: u64,
}

pub enum ReplicaDone {
    Written,
    Failed(u8, c::blk_status_t),
    Landed(Landed),
}

impl From<(u8, c::blk_status_t)> for ReplicaDone {
    fn from((dev, status): (u8, c::blk_status_t)) -> Self {
        ReplicaDone::Failed(dev, status)
    }
}

/// A write's replicas in flight, each a clone of what it writes - borrowed
/// for 's - from its device's set, put to its Gather at its end.
pub(crate) struct InFlight<'s, F: Fold = ReplicaErrs> {
    fs:        &'s Fs,
    /* the set a device's clones are from, and what they're written as */
    clones:    CloneSet,
    ty:        DataType,
    opf:       u32,
    ioprio:    u16,
    done:      Scope<'s, F, waiter::Async>,
    /* nocow writes: devices written without FUA, whose caches need a flush */
    unflushed: Option<&'s AtomicDevsMask>,
}

#[derive(Clone, Copy)]
pub(crate) enum CloneSet {
    Write,
    Journal,
}

impl CloneSet {
    fn of(self, ca: &Dev) -> &BioSet<DevBio> {
        match self {
            CloneSet::Write   => &ca.write_clones,
            CloneSet::Journal => &ca.journal.bio_set,
        }
    }
}

/// An io ref for each of a key's pointers, in order - room for @N, as many
/// as the key can have.
pub(crate) type IoRefs<R, const N: usize = PTRS> = ArrayVec<DevIoRef<R>, N>;

/// The io refs a write's replicas are submitted with, each of R's: a btree
/// node write's a read ref, a data write's or the journal's a write ref.
pub(crate) enum Refs<R: IoRefIdx, const N: usize = PTRS> {
    /// Each device's, got for the write
    Get,
    /// The caller's
    Given(IoRefs<R, N>),
    /// A nocow write's: its buckets, locked, unlocked as each replica's done
    Nocow(IoRefs<R, N>),
}

impl<'s> InFlight<'s> {
    pub(crate) fn new(fs: &'s Fs, done: &'s Gather<ReplicaErrs, waiter::Async>, ty: DataType, opf: u32, ioprio: u16)
        -> Self
    {
        Self::folding(fs, done, ty, opf, ioprio)
    }

    /// Its clones from the set @clones picks: a journal write's.
    pub(crate) fn with(fs: &'s Fs, done: &'s Gather<ReplicaErrs, waiter::Async>, clones: CloneSet,
                ty: DataType, opf: u32, ioprio: u16) -> Self {
        InFlight { fs, clones, ty, opf, ioprio, done: Scope::new(done), unflushed: None }
    }
}

impl<'s, F: Fold> InFlight<'s, F>
where
    for<'b> DevBio<Cloned<'b>>: Gathered<F>,
    F::Item: From<(u8, c::blk_status_t)>,
{
    /// new(), what its replicas come to put to @done's F.
    pub(crate) fn folding(fs: &'s Fs, done: &'s Gather<F, waiter::Async>, ty: DataType, opf: u32, ioprio: u16)
        -> Self
    {
        InFlight { fs, clones: CloneSet::Write, ty, opf, ioprio, done: Scope::new(done), unflushed: None }
    }

    pub(crate) fn noting_unflushed(self, devs: &'s AtomicDevsMask) -> Self {
        InFlight { unflushed: Some(devs), ..self }
    }

    /// @range - @k's data - written to each device of @k's pointers, those to
    /// an invalid device aside, with @refs. For nocow, bkey_get_dev_iorefs
    /// would have bailed if it hit an invalid ptr, so its refs line up with
    /// these.
    pub(crate) fn submit<R: IoRefIdx, const N: usize>(&self, range: BioRange<'s>, k: &BkeyI, refs: Refs<R, N>)
    where
        DevIoRef<R>: Into<BlockDev>,
    {
        let ptrs = BkeySC::from(k).arm::<Ptrs>().expect("writing a key with no pointers");
        let replicas = ptrs.ptrs(self.fs).filter(|p| u32::from(p.dev()) != MEMBER_INVALID)
            .map(|p| Replica { dev: p.dev(), dest: Dest::At(p.offset()) });
        self.submit_replicas(range, replicas, refs)
    }

    pub(crate) fn submit_replicas<R: IoRefIdx, const N: usize>(&self, range: BioRange<'s>,
                                                               replicas: impl IntoIterator<Item = Replica>,
                                                               refs: Refs<R, N>)
    where
        DevIoRef<R>: Into<BlockDev>,
    {
        let Self { fs, ty, opf, .. } = *self;
        assert!(!fs.opts().nochanges.get(), "writing with nochanges");
        let mut replicas = replicas.into_iter().peekable();
        assert!(replicas.peek().is_some(), "writing with no devices");

        let nocow = matches!(refs, Refs::Nocow(_));
        let mut given = match refs {
            Refs::Get => None,
            Refs::Given(cas) | Refs::Nocow(cas) => Some(cas.into_iter()),
        };

        for r in replicas {
            let ca = match &mut given {
                None      => fs.dev_get_ioref::<R>(r.dev.into()),
                Some(cas) => Some(cas.next().expect("a write's io refs, one per pointer")),
            };
            let Some(ca) = ca else {
                self.done.get().put((r.dev, BLK_STS_REMOVED).into());
                continue;
            };
            ca.io_done_add(WRITE, ty, (range.len() >> 9).into());
            let (opf, start, holding) = match r.dest {
                Dest::At(sector) if nocow => (opf, sector, Holding::Nocow(ca.sector_to_bucket(sector))),
                Dest::At(sector) => (opf, sector, Holding::Nothing),
                Dest::Append { zone, extent } => {
                    assert!(!nocow, "a nocow write to a sequential zone");
                    ((opf & !((1 << c::REQ_OP_BITS) - 1)) | c::req_op_REQ_OP_ZONE_APPEND, zone,
                     Holding::Append { extent, zone })
                }
            };
            if !matches!(ty, DataType::btree | DataType::journal) && fs.opts().no_data_io.get() {
                if let Holding::Nocow(bucket) = holding {
                    fs.nocow_locks.unlock_bucket(pos(r.dev.into(), bucket), NocowKind::Update);
                }
                continue;
            }
            if let Some(devs) = self.unflushed && nocow && opf & c::REQ_FUA == 0 {
                devs.set_aliased(r.dev.into(), true);
            }

            let _noio = MemallocFlags::noio();
            let mut n = self.clones.of(&ca)
                .alloc_as::<_, BchError, _>(0, opf, |_| DevBio::holding(holding, Ok(Bio::of(range, opf))))
                .expect("a replica's clone: its set waits for one");
            if self.ioprio != 0 {
                n.as_mut().bio_mut().set_ioprio(self.ioprio);
            }
            n.submit_gathered(ca.into(), start, self.done.get());
        }
    }

    /// Every replica done, resumed @at: what they came to.
    pub(crate) fn wait<'w>(&'w self, at: Resume<'w>) -> Resumed<'w, GatherWait<'w, F, u32>> {
        self.done.wait(at)
    }
}

/// @bio's buffer - an owner's write bio, remapped to it for the IO - written
/// to each device of @k's pointers: the replicas that failed, once all are
/// done, resumed @at.
#[args_stored_once]
pub async fn write_replicas<O: BioOwner<Owns = Data>>(fs: &Fs, bio: Remapped<'_, O, &[u8]>, ty: DataType,
                                                     k: &BkeyI, at: Resume<'_>) -> ReplicaErrs {
    /* the replicas' clones borrow the mapping, and are done with it here */
    let mut bio = bio;
    let (head, range) = bio.split();
    stack_pin_init!(let done = Gather::new());
    let io = InFlight::new(fs, &done, ty, head.opf(), 0);
    /*
     * XXX: btree writes should be using io_ref[WRITE], but we aren't retrying
     * failed btree writes yet (due to device removal/ro):
     */
    io.submit(range, k, Refs::<DevReadRefKind>::Get);
    io.wait(at).await
}
