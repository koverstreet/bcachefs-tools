// SPDX-License-Identifier: GPL-2.0

//! A write's replicas, written: a clone of the write's bvecs for each of its
//! key's pointers, from the device's set, given to its IO - each clone's end
//! its own, in its endio, what it came to put to the write's Gather - and
//! what failed returned, once all are done.
//!
//! What's in flight frees itself, so a clone's set is waited on whatever the
//! write has in flight.

use crate::alloc::foreground::{Dest, Replica};
use crate::btree::{bkey::prelude::*, bkey::{pos, BkeyI, BkeySC}};
use crate::c;
use crate::data::extents_format::ExtentPtr;
use crate::data::write::WriteFor;
use crate::errcode::{status::BLK_STS_REMOVED, BchError};
use crate::init::dev::AtomicDevsMask;
use crate::sb::members_format::MEMBER_INVALID;
use crate::data::dev_bio::{DevBio, DevErrs};
use crate::data::nocow_locking::NocowKind;
use crate::data::ptrs::Ptrs;
use crate::data_structures::array_vec::ArrayVec;
use crate::format::{DataType, BKEY_PTRS_MAX};
use crate::fs::{Dev, Fs};
use crate::locking::MemallocFlags;
use crate::os::kernel::WRITE;
use crate::sb::members::{BlockDev, DevIoRef, IoRefIdx, DevReadRefKind};
use crate::os::bio::{Bio, BioOwner, BioRange, BioSet, Data, HasBio, Remapped};
use crate::util::gather::{Gather, GatherWait, Scope};
use crate::util::task::{waiter, Resume, Resumed};
use cstruct_macros::args_stored_once;
use pin_init::stack_pin_init;

const PTRS: usize = BKEY_PTRS_MAX as usize;

/// @k's pointers, those to an invalid device aside: the devices its data is
/// written to. For nocow, bkey_get_dev_iorefs would have bailed if it hit an
/// invalid ptr, so its refs line up with these.
fn key_replicas(fs: &Fs, k: &BkeyI) -> ArrayVec<Replica, PTRS> {
    key_devs(fs, k).iter().map(|p| Replica { dev: p.dev(), dest: Dest::At(p.offset()) }).collect()
}

fn key_devs(fs: &Fs, k: &BkeyI) -> ArrayVec<ExtentPtr, PTRS> {
    let ptrs = BkeySC::from(k).arm::<Ptrs>().expect("writing a key with no pointers");
    ptrs.ptrs(fs).filter(|p| u32::from(p.dev()) != MEMBER_INVALID).copied().collect()
}

/// What writes' replicas came to - one key's, or each extent's of a data
/// write's pass: the devices that failed, with their errors.
///
/// Failures past a key's pointers' worth aren't kept: a key's - a btree
/// node's - can't have more, nor a cow pass's, whose devices are its open
/// buckets'; a nocow pass's can, but it fails the whole write on any.
pub type ReplicaErrs = DevErrs<PTRS>;

/// A write's replicas in flight, each a clone of what it writes - borrowed
/// for 's - from its device's set, put to its Gather at its end.
pub(crate) struct InFlight<'s> {
    fs:        &'s Fs,
    /* the set a device's clones are from, and what they're written as */
    clones:    fn(&Dev) -> &BioSet<DevBio>,
    ty:        DataType,
    opf:       u32,
    ioprio:    u16,
    done:      Scope<'s, ReplicaErrs, waiter::Async>,
    /* devices of nocow replicas, not FUA, the device may hold in its cache */
    unflushed: AtomicDevsMask,
}

/// An io ref for each of a key's pointers, in order.
pub(crate) type IoRefs<R> = ArrayVec<DevIoRef<R>, PTRS>;

/// The io refs a write's replicas are submitted with, each of R's: a btree
/// node write's a read ref, a data write's or the journal's a write ref.
pub(crate) enum Refs<R: IoRefIdx> {
    /// Each device's, got for the write
    Get,
    /// The caller's
    Given(IoRefs<R>),
    /// A nocow write's: its buckets, locked, unlocked as each replica's done
    Nocow(IoRefs<R>),
}

impl<'s> InFlight<'s> {
    pub fn new(fs: &'s Fs, done: &'s Gather<ReplicaErrs, waiter::Async>, ty: DataType, opf: u32, ioprio: u16)
        -> Self
    {
        Self::with(fs, done, |ca| &ca.write_clones, ty, opf, ioprio)
    }

    /// Its clones from the set @clones picks: a journal write's.
    pub fn with(fs: &'s Fs, done: &'s Gather<ReplicaErrs, waiter::Async>, clones: fn(&Dev) -> &BioSet<DevBio>,
                ty: DataType, opf: u32, ioprio: u16) -> Self {
        InFlight { fs, clones, ty, opf, ioprio, done: Scope::new(done), unflushed: AtomicDevsMask::ZERO }
    }

    /// @range - @k's data - written to each device of @k's pointers, at their
    /// offsets, with @refs.
    pub fn submit<R: IoRefIdx>(&self, range: BioRange<'s>, k: &BkeyI, refs: Refs<R>)
    where
        DevIoRef<R>: Into<BlockDev>,
    {
        self.submit_extent(range, &key_replicas(self.fs, k), refs)
    }

    /// @range written to each of @replicas, with @refs.
    pub fn submit_extent<R: IoRefIdx>(&self, range: BioRange<'s>, replicas: &[Replica], refs: Refs<R>)
    where
        DevIoRef<R>: Into<BlockDev>,
    {
        let Self { fs, ty, opf, .. } = *self;
        assert!(!fs.opts().nochanges.get(), "writing with nochanges");
        assert!(!replicas.is_empty(), "writing with no devices");

        let nocow = matches!(refs, Refs::Nocow(_));
        let mut given = match refs {
            Refs::Get => None,
            Refs::Given(cas) | Refs::Nocow(cas) => Some(cas.into_iter()),
        };

        for r in replicas {
            let Dest::At(sector) = r.dest;
            let ca = match &mut given {
                None      => fs.dev_get_ioref::<R>(r.dev.into()),
                Some(cas) => Some(cas.next().expect("a write's io refs, one per pointer")),
            };
            let Some(ca) = ca else {
                self.done.get().put(Some((r.dev, BLK_STS_REMOVED)));
                continue;
            };
            ca.io_done_add(WRITE, ty, (range.len() >> 9).into());
            let nocow = nocow.then(|| ca.sector_to_bucket(sector));
            if !matches!(ty, DataType::btree | DataType::journal) && fs.opts().no_data_io.get() {
                if let Some(bucket) = nocow {
                    fs.nocow_locks.unlock_bucket(pos(r.dev.into(), bucket), NocowKind::Update);
                }
                continue;
            }
            if nocow.is_some() && opf & c::REQ_FUA == 0 {
                self.unflushed.set_aliased(r.dev.into(), true);
            }

            let _noio = MemallocFlags::noio();
            let mut n = (self.clones)(&ca)
                .alloc_as::<_, BchError, _>(0, opf, |_| DevBio::holding_nocow(nocow, Ok(Bio::of(range, opf))))
                .expect("a replica's clone: its set waits for one");
            if self.ioprio != 0 {
                n.as_mut().bio_mut().set_ioprio(self.ioprio);
            }
            n.submit_gathered(ca.into(), sector, self.done.get());
        }
    }

    /// Every replica done, resumed @at: what they came to.
    pub fn wait<'w>(&'w self, at: Resume<'w>) -> Resumed<'w, GatherWait<'w, ReplicaErrs, u32>> {
        self.done.wait(at)
    }

    /// Its unflushed devices marked on @of's inode, for its fsync: once its
    /// replicas are done.
    pub fn mark_unflushed(&self, of: WriteFor<'_>) {
        if let WriteFor::Inode(devs_need_flush) = of {
            for dev in self.unflushed.load_values().iter_ones() {
                devs_need_flush.set_aliased(dev, true);
            }
        }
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
    io.submit::<DevReadRefKind>(range, k, Refs::Get);
    io.wait(at).await
}
