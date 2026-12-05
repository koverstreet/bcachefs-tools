// SPDX-License-Identifier: GPL-2.0

//! Replicas: which sets of devices hold which type of data, so the filesystem
//! knows what it can still read with devices missing.
//!
//! An entry is a data type, nr_required - how many of its devices a read
//! needs, 0 for erasure coded - and its devices, sorted: ReplicasEntryV1. The
//! superblock lists them back to back in the replicas section, or, when every
//! nr_required is 1, in replicas_v0, which older versions read and which has
//! no nr_required. SbEntry is an entry from either.
//!
//! Entries are built in room for BKEY_PTRS_MAX devices: ReplicasPadded, or a
//! disk_accounting_pos's. A key's entry is its uncached pointers' devices - a
//! stripe pointer makes it erasure coded - or a stripe's blocks.
//!
//! Data can be read unless more of its devices are missing than the force
//! flags allow: degraded is short of all, lost short of nr_required. The
//! filesystem can write if journal, btree and user data each have a rw device
//! online; with a device leaving rw, only if none also drops below its
//! configured replicas, or what it has now if that's fewer, unless forced.
//!
//! ReplicasCpu, fs.replicas, is the superblock's entries in eytzinger order,
//! each zero padded to the biggest and compared as bytes; a search's bytes
//! include nr_devs, so it never matches a longer entry. Past
//! no_sb_user_data_replicas, user data entries are neither kept nor marked.
//!
//! Lock order: sb_lock, mark_lock - replicas_gc_accounted() changes accounting
//! and entries together - then the table's. write_super() takes the table's
//! for read, so it's never held across one. An edit that leaves the
//! superblock out of date writes it: no room is an error, a failed write the
//! superblock code's - emergency read-only, or errors=continue.
//!
//! How long an entry lives is in its Slot; refs and taken change under the
//! table's read lock, dead_at under its write lock.
//!
//!  - Journal entries are refcounted: a ref per journal write holding one,
//!    put by reclaim, and the last put kills the entry. At mount journal_read()
//!    refs those it finds, and replicas_gc_reffed() drops the rest: journal
//!    since reclaimed, which would refuse reads forever.
//!
//!  - An accounting key's entry is added as the key goes into a journal write,
//!    replicas_intake(), and written to the superblock before the flush write
//!    that makes the key durable - but for the clean->dirty entry's, which the
//!    superblock write after it carries. It dies, replicas_kill_dead(), once a
//!    write buffer flush has left its accounting at zero, nothing newer has
//!    been taken in, and the journal is durable through that flush. Newer is
//!    by version, not seq: the open journal entry is taken in a piece at a
//!    time. Intakes hold the write buffer, so there's one at a time.
//!
//!  - Others, marked by mark_replicas(), live until replicas_gc_accounted()
//!    finds no accounting for them - not one intake took a key in for, whose
//!    counter can be zero with the key still on its way to the btree.

use core::fmt;
use core::mem::offset_of;
use core::sync::atomic::{AtomicI32, Ordering};
use crate::data_structures::sort::insertion_sort;
use crate::alloc::accounting::{replicas_entry, CounterSet, DiskAccountingPos, ReplicasCounters};
use crate::alloc::accounting_mem::{self, bversion_journal_seq};
use crate::alloc::replicas_format::{ReplicasEntryV0, ReplicasEntryV1, SbFieldReplicas,
    SbFieldReplicasV0};
use crate::bcachefs_ioctl::ForceIf;
use crate::btree::bkey::{BkeySC, BkeyV, ValidateFlags};
use crate::btree::write_buffer::Intake;
use sum_refinements::Form;
use crate::data::{ec::format::Stripe, ptrs::{BkeyVPtrs, BtreePtrs, Ptrs}};
use crate::data_structures::{array_vec::ArrayVec, dst_room::{collect, CopyOf, DstInit, DstRoomIn}, enum_array::EnumArray, eytzinger::Eytzinger0,
    strided::StridedBuf};
use crate::errcode::{BchError, Errcode};
use crate::format::{BKEY_PTRS_MAX, Bversion, DataType, DataTypes, MetadataVersion, Sb, SbFieldType};
use crate::fs::{Fs, FsFlag, SbLockGuard};
use crate::init::{dev::{DevsList, DevsMask}, passes::RecoveryPass};
use crate::os::kernel::{cold_path, likely};
use crate::sb::io::{SbFieldOps, SbResize, SbSection, SbState};
use crate::sb::members::member_exists;
use crate::sb::members_format::MEMBER_INVALID;
use crate::util::alloc::{flags, AllocError, AllocGfp, Global, Vec};
use crate::util::rcu::read_lock;
use crate::util::vstructs::{ArmRef, Head, State, Unvalidated, Validated};
use crate::util::{Printbuf, ToText};
use cstruct_macros::stable_enum;

#[stable_enum(closed)]
#[repr(u32)]
pub enum WriteCheck {
    BCH_WRITE_CHECK_start,
    BCH_WRITE_CHECK_dev_leaving_rw,
}

type Entry = ReplicasEntryV1<Validated>;

const DEVS: usize = offset_of!(Head<ReplicasEntryV1>, devs);
const ENTRY_BYTES: usize = DEVS + BKEY_PTRS_MAX as usize;

pub type ReplicasPadded = DstRoomIn<Entry, [u8; ENTRY_BYTES]>;

const SECTION_HEAD: usize = size_of::<Head<SbFieldReplicas>>();
const _: () = assert!(SECTION_HEAD == size_of::<Head<SbFieldReplicasV0>>());

#[derive(Clone, Copy)]
pub struct SbEntry<'a> {
    pub data_type:   DataType,
    pub nr_required: Option<u8>,
    pub devs:        &'a [u8],
}

impl<'a, S: State> From<&'a ReplicasEntryV1<S>> for SbEntry<'a> {
    fn from(e: &'a ReplicasEntryV1<S>) -> Self {
        SbEntry { data_type: e.data_type.get(), nr_required: Some(e.nr_required), devs: &e.devs }
    }
}

impl<'a, S: State> From<&'a ReplicasEntryV0<S>> for SbEntry<'a> {
    fn from(e: &'a ReplicasEntryV0<S>) -> Self {
        SbEntry { data_type: e.data_type.get(), nr_required: None, devs: &e.devs }
    }
}

impl SbEntry<'_> {
    pub(crate) fn to_text(&self, out: &mut Printbuf) {
        self.data_type.to_text(out);
        match self.nr_required {
            Some(r) => write!(out, ": {r}/{} [", self.devs.len()),
            None    => write!(out, ": {} [", self.devs.len()),
        };
        out.join(" ", self.devs, |out, d| write!(out, "{d}"));
        write!(out, "]");
    }

    pub(crate) fn validate(&self, dev_ok: impl Fn(u8) -> bool, err: &mut Printbuf) -> Result<(), BchError> {
        let invalid = |err: &mut Printbuf, msg: fmt::Arguments<'_>| {
            write!(err, "{msg} in entry ");
            self.to_text(err);
            Err(Errcode::invalid_replicas_entry.into())
        };

        if self.devs.is_empty() {
            return invalid(err, format_args!("no devices"));
        }
        if self.nr_required.is_some_and(|r| r > 1 && usize::from(r) >= self.devs.len()) {
            return invalid(err, format_args!("bad nr_required"));
        }
        for &d in self.devs {
            if u32::from(d) != MEMBER_INVALID && !dev_ok(d) {
                return invalid(err, format_args!("invalid device {d}"));
            }
        }
        Ok(())
    }
}

impl ToText for Entry {
    fn to_text(&self, out: &mut Printbuf) {
        SbEntry::from(self).to_text(out)
    }
}
crate::display_via_to_text!(Entry);

impl Entry {
    pub(crate) fn validate(&self, dev_ok: impl Fn(u8) -> bool, err: &mut Printbuf) -> Result<(), BchError> {
        SbEntry::from(self).validate(dev_ok, err)
    }

    pub(crate) fn accounting_pos(&self, data_type: DataType) -> DiskAccountingPos {
        replicas_acct(data_type, self.nr_required, &self.devs)
    }
}

fn entry_head(data_type: DataType, nr_required: u8, devs: &[u8]) -> Head<Entry> {
    let mut h = Head::<Entry>::default();
    h.data_type.set(data_type);
    h.nr_devs     = devs.len() as u8;
    h.nr_required = nr_required;
    h
}

fn entry(data_type: DataType, nr_required: u8, devs: &[u8]) -> impl DstInit<Entry> {
    let mut sorted = [0; ENTRY_BYTES];
    sorted[..devs.len()].copy_from_slice(devs);
    insertion_sort(&mut sorted[..devs.len()]);
    collect::<Entry, _, _>(entry_head(data_type, nr_required, devs), sorted.into_iter().take(devs.len()))
}

fn padded(data_type: DataType, nr_required: u8, devs: &[u8]) -> ReplicasPadded {
    DstRoomIn::new_with([0; ENTRY_BYTES], entry(data_type, nr_required, devs))
        .unwrap_or_else(|e| panic!("a replicas entry of {} devices: {e}", devs.len()))
}

pub(crate) fn bkey_to_replicas(fs: &Fs, k: BkeySC<'_>) -> ReplicasPadded {
    type D = DataType;

    let mut devs = ArrayVec::<u8, { BKEY_PTRS_MAX as usize }>::new();
    let (data_type, nr_required) = if let Some(s) = k.arm::<Stripe>() {
        devs.extend(s.v().block_ptrs().iter().map(|p| p.dev()));
        (D::parity, s.v().nr_data() as u8)
    } else if let Some(kp) = k.arm::<Ptrs>() {
        let mut nr_required = 1;
        for p in kp.ptrs_decoded(fs) {
            if p.ptr.cached() {
                continue;
            }
            if p.p.ec.is_some() {
                nr_required = 0;
            } else {
                devs.push(p.ptr.dev());
            }
        }
        (if k.is::<BtreePtrs>() { D::btree } else { D::user }, nr_required)
    } else {
        return ReplicasPadded::default();
    };

    padded(data_type, nr_required, &devs)
}

pub fn replicas_acct(data_type: DataType, nr_required: u8, devs: &[u8]) -> DiskAccountingPos {
    try_replicas_acct(data_type, nr_required, devs).expect("a key's devices fit an accounting position")
}

pub(crate) fn try_replicas_acct(data_type: DataType, nr_required: u8, devs: &[u8])
    -> Option<DiskAccountingPos>
{
    DiskAccountingPos::from_arm_tailed(entry_head(data_type, nr_required, devs), devs).ok()
}

pub(crate) struct DevlistEntry(ReplicasPadded);

impl DevlistEntry {
    pub(crate) fn new(data_type: DataType, devs: DevsList) -> Self {
        assert!(data_type.0 != 0 &&
                data_type != DataType::sb &&
                data_type.known().is_some(),
                "replicas entry of data type {}", data_type.0);

        DevlistEntry(padded(data_type, 1, devs.as_slice()))
    }
}

impl PartialEq for DevlistEntry {
    /* Zeroed, then filled in: bytewise is bch2_replicas_entry_eq() */
    fn eq(&self, other: &Self) -> bool {
        self.0.elems() == other.0.elems()
    }
}

impl core::ops::Deref for DevlistEntry {
    type Target = Entry;

    fn deref(&self) -> &Entry {
        &self.0
    }
}

impl<S: SbState> Sb<S> {
    pub fn replicas_entries(&self) -> impl Iterator<Item = SbEntry<'_>> {
        let v1 = S::field::<SbFieldReplicas>(self);
        let v0 = v1.is_none().then(|| S::field::<SbFieldReplicasV0>(self)).flatten();
        v1.into_iter().flat_map(|f| f.start.iter().map(SbEntry::from))
            .chain(v0.into_iter().flat_map(|f| f.start.iter().map(SbEntry::from)))
    }

    pub fn has_journal(&self) -> bool {
        self.replicas_entries().any(|e| u32::from(e.data_type) == DataType::journal.0)
    }

    pub fn dev_has_data(&self, dev: u32) -> DataTypes {
        self.replicas_entries()
            .filter(|e| e.data_type.0 < 32 && e.devs.iter().any(|&d| u32::from(d) == dev))
            .fold(DataTypes::empty(), |m, e| m | e.data_type)
    }
}

pub(crate) fn can_read_with_devs(e: &Entry, devs: &DevsMask, flags: ForceIf, err: Option<&mut Printbuf>)
    -> bool
{
    type D = DataType;

    if e.data_type == D::cached {
        return true;
    }

    let invalid = e.devs.iter().filter(|&&d| u32::from(d) == MEMBER_INVALID).count();
    let online = e.devs.iter()
        .filter(|&&d| u32::from(d) != MEMBER_INVALID && devs[usize::from(d)])
        .count();

    if invalid == e.devs.len() {
        return true;
    }

    let metadata = e.data_type.get() < D::user;
    let mut dflags = ForceIf::empty();
    if online < usize::from(e.nr_required) {
        dflags |= if metadata { ForceIf::METADATA_LOST } else { ForceIf::DATA_LOST };
    }
    if online + invalid < e.devs.len() {
        dflags |= if metadata { ForceIf::METADATA_DEGRADED } else { ForceIf::DATA_DEGRADED };
    }

    if !flags.contains(dflags) {
        if let Some(err) = err {
            write!(err, "insufficient devices online ({online}) for replicas entry ");
            e.to_text(err);
            err.newline();
        }
        return false;
    }
    true
}

pub(crate) fn can_write_with_devs(fs: &Fs, devs: &DevsMask, check: WriteCheck,
                                  flags: ForceIf, err: &mut Printbuf) -> bool {
    type D = DataType;

    let mut have = EnumArray::<D, u32>::default();
    let mut online = have;

    let rcu = read_lock();
    for ca in fs.devs_rcu_in(fs.allocator.rw_devs[D::free].iter_ones(), &rcu) {
        let durability = u32::from(ca.mi.durability());
        if durability == 0 {
            continue;
        }

        let is_online = devs[usize::from(ca.dev_idx)];
        for (t, h) in have.iter_mut() {
            if ca.mi.data_allowed().contains(t.into()) {
                *h += durability;
                online[t] += durability * is_online as u32;
            }
        }
    }
    drop(rcu);

    for (t, name) in [(D::journal, "journal"), (D::btree, "btree"), (D::user, "user data")] {
        if online[t] == 0 {
            write!(err, "No rw {name} devices online\n");
            return false;
        }
    }

    if check == WriteCheck::BCH_WRITE_CHECK_start {
        return true;
    }

    let opts = fs.opts();
    let journal_replicas = match opts.journal_replicas.get() {
        0 => opts.metadata_replicas.get(),
        r => r,
    };
    let want = |t: D, force: ForceIf, name: &str, replicas: u8, err: &mut Printbuf| {
        if !flags.intersects(force) && online[t] < have[t] && online[t] < u32::from(replicas) {
            write!(err, "Insufficient rw {name} devices ({} < {replicas}) online\n", online[t]);
            return false;
        }
        true
    };

    want(D::journal, ForceIf::METADATA_DEGRADED, "journal", journal_replicas, err) &&
    want(D::btree, ForceIf::METADATA_DEGRADED, "btree", opts.metadata_replicas.get(), err) &&
    want(D::user, ForceIf::DATA_DEGRADED, "user data", opts.data_replicas.get(), err)
}

mod taken {
    use core::fmt;
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
    use crate::btree::write_buffer::Intake;
    use crate::format::Bversion;

    #[derive(Default)]
    pub(super) struct Taken {
        hi: AtomicU32,
        lo: AtomicU64,
    }

    impl Taken {
        pub(super) fn advance(&self, v: Bversion, _intake: &Intake<'_>) {
            if v > (Bversion { hi: self.hi.load(Relaxed), lo: self.lo.load(Relaxed) }) {
                self.hi.store(v.hi, Relaxed);
                self.lo.store(v.lo, Relaxed);
            }
        }

        pub(super) fn get(&mut self) -> Bversion {
            Bversion { hi: *self.hi.get_mut(), lo: *self.lo.get_mut() }
        }
    }

    impl fmt::Display for Taken {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let v = Bversion { hi: self.hi.load(Relaxed), lo: self.lo.load(Relaxed) };
            write!(f, "{}:{}", super::bversion_journal_seq(v), v.lo as u32)
        }
    }
}
use taken::Taken;

#[derive(Default)]
struct Slot {
    refs:    AtomicI32,
    taken:   Taken,
    dead_at: Option<Bversion>,
}

impl Slot {
    fn durable_dead_at(&self, durable: u64) -> Option<Bversion> {
        self.dead_at.filter(|&d| bversion_journal_seq(d) <= durable)
    }

    fn dead(&mut self, durable: u64) -> bool {
        self.durable_dead_at(durable).is_some_and(|d| self.taken.get() <= d)
    }
}

pub struct ReplicasCpu {
    entries:   StridedBuf<Entry>,
    slots:     Vec<Slot>,
    unwritten: bool,
}

impl ReplicasCpu {
    pub const fn new() -> Self {
        ReplicasCpu { entries: StridedBuf::new(), slots: Vec::new(), unwritten: false }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn entry(&self, i: usize) -> &Entry {
        self.entries.slot(i)
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        (0..self.len()).map(|i| self.entry(i))
    }

    fn with_slots(&self) -> impl Iterator<Item = (&Entry, &Slot)> {
        self.entries().zip(self.slots.iter())
    }

    fn from_entries<'a, I: Iterator<Item = SbEntry<'a>>>(walk: impl Fn() -> I, keep: impl Fn(DataType) -> bool)
        -> Result<Self, AllocError>
    {
        let kept = || walk().filter(|e| keep(e.data_type));
        let (nr, stride) = (kept().count(), kept().map(|e| DEVS + e.devs.len()).max().unwrap_or(0));
        let mut r = ReplicasCpu { entries: StridedBuf::with_capacity(nr, stride)?, slots: Vec::with_capacity(nr)?,
                                  unwritten: false };

        for e in kept() {
            r.entries.push(entry(e.data_type, e.nr_required.unwrap_or(1), e.devs))?;
            r.slots.push(Slot::default())?;
        }
        r.sort();
        Ok(r)
    }

    fn sort(&mut self) {
        Eytzinger0::<usize>::new(self.len()).sort(self, Self::cmp_slots, Self::swap);
    }

    fn cmp_slots(&self, i: usize, j: usize) -> core::cmp::Ordering {
        self.entries.slot_bytes(i).cmp(self.entries.slot_bytes(j))
    }

    fn swap(&mut self, i: usize, j: usize) {
        self.entries.swap(i, j);
        self.slots.swap(i, j);
    }

    fn cmp(&self, i: usize, want: &[u8]) -> core::cmp::Ordering {
        let n = want.len().min(self.entries.stride());
        self.entries.slot_bytes(i)[..n].cmp(&want[..n])
    }

    fn find(&self, e: &Entry) -> Option<usize> {
        verify_entry(e);
        Eytzinger0::<usize>::new(self.len()).find(|i| self.cmp(i, e.as_bytes()))
    }

    fn add(&mut self, e: &Entry) -> usize {
        if let Some(i) = self.find(e) {
            return i;
        }

        // nofail: intake adds an entry the journal write it's in can't go without
        let mut entries = self.entries.restrided(self.entries.stride().max(e.as_bytes().len()), 1);
        self.slots.push_in(Slot::default(), Global.with_flags(flags::NOFAIL)).expect("replicas slots past isize::MAX");
        entries.push(CopyOf(e)).expect("room restrided() made");
        self.entries = entries;
        self.unwritten = true;
        Eytzinger0::<usize>::new(self.len()).insert_last(self, Self::cmp_slots, Self::swap)
    }

    fn retain(&mut self, mut keep: impl FnMut(&Entry, &mut Slot) -> bool) {
        let mut dst = 0;
        for i in 0..self.len() {
            if keep(self.entries.slot(i), &mut self.slots[i]) {
                self.entries.copy(i, dst);
                self.slots.swap(i, dst);
                dst += 1;
            }
        }

        if dst != self.len() {
            self.entries.truncate(dst);
            self.slots.truncate(dst);
            self.unwritten = true;
            self.sort();
        }
    }

    fn remove(&mut self, i: usize) {
        let last = self.len() - 1;
        self.entries.copy(last, i);
        self.slots.swap(i, last);
        self.entries.truncate(last);
        self.slots.truncate(last);
        self.unwritten = true;
        self.sort();
    }

    /// False if there's no room.
    fn to_sb(&self, sb: &mut (impl SbResize + ?Sized)) -> bool {
        fn section<'a, F: SbSection<Arm: 'a> + ?Sized>(sb: &'a mut (impl SbResize + ?Sized), bytes: usize,
                                                     other: SbFieldType) -> Option<&'a mut F::Arm> {
            sb.field_resize::<F>((SECTION_HEAD + bytes).div_ceil(size_of::<u64>()) as u32)?;
            sb.field_delete(other);
            Some(sb.field_mut::<F>().expect("just resized"))
        }

        let what = "a replicas section sized for its entries";
        if self.entries().any(|e| e.nr_required != 1) {
            let bytes = self.entries().map(|e| e.as_bytes().len()).sum();
            let Some(f) = section::<SbFieldReplicas>(sb, bytes, SbFieldType::replicas_v0) else { return false };
            f.start.rewrite(|w| self.entries().try_for_each(|e| w.push(CopyOf(e)))).expect(what);
        } else {
            // v0's entries are v1's without nr_required
            let bytes = self.entries().map(|e| e.as_bytes().len() - 1).sum();
            let Some(f) = section::<SbFieldReplicasV0>(sb, bytes, SbFieldType::replicas) else { return false };
            f.start.rewrite(|w| self.entries().try_for_each(|e| {
                let mut h = Head::<ReplicasEntryV0>::default();
                h.data_type.set(e.data_type.get());
                h.nr_devs = e.devs.len() as u8;
                w.push(collect(h, e.devs.iter().copied()))
            })).expect(what);
        }
        true
    }

    /// Whether it wrote: only if the table's ahead of the superblock.
    fn write_sb(&mut self, fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<bool, BchError> {
        if !self.unwritten {
            return Ok(false);
        }
        fs.ensure(self.to_sb(&mut fs.sb_resize(sb)), Errcode::ENOSPC_sb_replicas)?;
        self.unwritten = false;
        Ok(true)
    }

    fn validate<S: SbState>(&self, sb: &Sb<S>, err: &mut Printbuf) -> Result<(), BchError> {
        let mut prev: Option<usize> = None;
        for i in Eytzinger0::<usize>::new(self.len()).iter() {
            let e = self.entry(i);
            e.validate(|d| member_exists(sb, d.into()), err)?;

            if let Some(p) = prev.filter(|&p| self.entries.slot_bytes(p) == self.entries.slot_bytes(i)) {
                write!(err, "duplicate replicas entry ");
                self.entry(p).to_text(err);
                return Err(Errcode::invalid_sb_replicas.into());
            }
            prev = Some(i);
        }
        Ok(())
    }
}

impl ToText for ReplicasCpu {
    fn to_text(&self, out: &mut Printbuf) {
        out.join(" ", self.with_slots(), |out, (e, s)| {
            let d = s.dead_at.unwrap_or_default();
            write!(out, "ref={} taken={} dead_at={}:{} ", s.refs.load(Ordering::Relaxed) as u32,
                   s.taken, bversion_journal_seq(d), d.lo as u32);
            e.to_text(out);
        });
    }
}

fn warn(fs: &Fs, msg: fmt::Arguments<'_>) {
    crate::warn_on!(true);
    fs.log().err(crate::message!("{msg}"));
}

fn verify_entry(_e: &Entry) {
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    {
        let e = _e;
        assert!(!e.devs.is_empty());
        assert!(!(e.nr_required > 1 && usize::from(e.nr_required) >= e.devs.len()));
        assert!(e.devs.windows(2).all(|w| u32::from(w[0]) == MEMBER_INVALID || w[0] < w[1]));
    }
}

fn section_validate<'a, I: Iterator<Item = SbEntry<'a>>>(sb: &Sb<Unvalidated>, walk: impl Fn() -> I,
                                                         err: &mut Printbuf) -> Result<(), BchError> {
    ReplicasCpu::from_entries(walk, |_| true)
        .map_err(|_| BchError::from(Errcode::ENOMEM_cpu_replicas))?
        .validate(sb, err)
}

fn section_to_text<'a>(out: &mut Printbuf, entries: impl Iterator<Item = SbEntry<'a>>) {
    out.join(" ", entries, |out, e| e.to_text(out));
    out.newline();
}

impl SbFieldOps for SbFieldReplicas<Validated> {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldReplicas<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        section_validate(sb, || f.start.iter().map(SbEntry::from), err)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldReplicas<Unvalidated>) {
        section_to_text(out, f.start.iter().map(SbEntry::from))
    }

    fn to_cpu(fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        assert!(!fs.flags.get(FsFlag::started), "replicas table rebuilt with refs held");

        *fs.replicas.write() = ReplicasCpu::from_entries(|| sb.sb().replicas_entries(), |t| !fs.replicas_obsolete(t))
            .map_err(|_| BchError::from(Errcode::ENOMEM_cpu_replicas))?;
        Ok(())
    }

    fn entries_end(b: &[u8]) -> Option<usize> {
        Some(SECTION_HEAD + SbFieldReplicas::<Unvalidated>::arm_ref(b)?.start.entries_len())
    }
}

impl SbFieldOps for SbFieldReplicasV0<Validated> {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldReplicasV0<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        section_validate(sb, || f.start.iter().map(SbEntry::from), err)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldReplicasV0<Unvalidated>) {
        section_to_text(out, f.start.iter().map(SbEntry::from))
    }

    fn entries_end(b: &[u8]) -> Option<usize> {
        Some(SECTION_HEAD + SbFieldReplicasV0::<Unvalidated>::arm_ref(b)?.start.entries_len())
    }
}

impl Fs {
    fn replicas_obsolete(&self, data_type: DataType) -> bool {
        data_type > DataType::btree &&
            self.sb.version_incompat.get() >= MetadataVersion::no_sb_user_data_replicas
    }

    pub fn replicas_marked(&self, e: &Entry) -> bool {
        self.replicas_obsolete(e.data_type.get()) || e.devs.is_empty() || self.replicas.read().find(e).is_some()
    }

    /// @write_super, if @edit leaves the superblock behind the table.
    fn replicas_edit(&self, write_super: fn(&Fs, &mut SbLockGuard<'_>), edit: impl FnOnce(&mut ReplicasCpu))
        -> Result<(), BchError>
    {
        let mut sb = self.sb_lock();
        let written = {
            let mut r = self.replicas.write();
            edit(&mut r);
            r.write_sb(self, &mut sb)?
        };
        if written {
            write_super(self, &mut sb);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn mark_replicas_slowpath(&self, e: &Entry, refs: i32) -> Result<(), BchError> {
        verify_entry(e);

        let mut sb = self.sb_lock();
        let written = {
            let mut r = self.replicas.write();
            let i = r.add(e);
            let written = r.write_sb(self, &mut sb)?;
            /*
             * After the write, so a failed one leaves no refs to put; under
             * the write lock it was added under: at no refs, the last put of
             * a ref another journal write took meanwhile would kill it
             */
            r.slots[i].refs.fetch_add(refs, Ordering::Relaxed);
            written
        };
        if written {
            self.write_super_replicas(&mut sb);
        }
        Ok(())
    }

    pub fn mark_replicas(&self, e: &Entry) -> Result<(), BchError> {
        if likely(self.replicas_marked(e)) { Ok(()) } else { self.mark_replicas_slowpath(e, 0) }
    }

    fn intake_entry<'p>(&self, p: &'p DiskAccountingPos<Unvalidated>) -> Option<&'p Entry> {
        replicas_entry(p).filter(|e| !self.replicas_obsolete(e.data_type.get()) && !e.devs.is_empty())
    }

    /// @walk in bpos order - its entries' byte order, the table's: it's
    /// walked alongside the table, and again, write locked, if an entry was
    /// missing.
    pub fn replicas_intake<I>(&self, intake: &Intake<'_>, walk: impl Fn() -> I)
        where I: Iterator<Item = (DiskAccountingPos<Unvalidated>, Bversion)>
    {
        let mut missing = false;
        {
            let r = self.replicas.read();
            let mut table = Eytzinger0::<usize>::new(r.len()).iter().peekable();
            for (p, v) in walk() {
                let Some(e) = self.intake_entry(&p) else { continue };
                let want = e.as_bytes();

                while table.next_if(|&i| r.cmp(i, want).is_lt()).is_some() {}
                match table.next_if(|&i| r.cmp(i, want).is_eq()) {
                    Some(i) => r.slots[i].taken.advance(v, intake),
                    None    => missing = true,
                }
            }
        }

        if likely(!missing) {
            return;
        }

        let mut r = self.replicas.write();
        for (p, v) in walk() {
            let Some(e) = self.intake_entry(&p) else { continue };
            let i = r.add(e);
            r.slots[i].taken.advance(v, intake);
        }
    }

    pub fn replicas_flushed_zero(&self, e: &Entry, v: Bversion) {
        let mut r = self.replicas.write();
        if let Some(i) = r.find(e) {
            let s = &mut r.slots[i];
            if s.taken.get() <= v {
                s.dead_at = Some(v);
            }
        }
    }

    pub fn replicas_kill_dead(&self, durable: u64) {
        if likely(!self.replicas.read().slots.iter().any(|s| s.durable_dead_at(durable).is_some())) {
            return;
        }
        if let Err(e) = self.replicas_edit(Fs::write_super_replicas, |r| r.retain(|_, s| !s.dead(durable))) {
            warn(self, format_args!("error writing the superblock without dead replicas entries: {e}"));
        }
    }

    /// The table as the btree has it now, for device removal and offline,
    /// which decide by it.
    pub fn replicas_settle(&self) -> Result<(), BchError> {
        crate::btree_trans!(self).write_buffer_flush_sync()?;
        self.journal_flush()?;
        self.replicas_kill_dead(self.journal.lock.flushed_seq_ondisk.get());
        Ok(())
    }

    pub fn replicas_write_unwritten(&self, write_super: bool) -> Result<(), BchError> {
        if likely(!self.replicas.read().unwritten) {
            return Ok(());
        }
        self.replicas_edit(if write_super { Fs::write_super_replicas } else { |_, _| {} }, |_| {})
    }

    fn refcounted(e: &Entry) -> bool {
        if e.devs.is_empty() {
            return false;
        }
        assert_eq!(e.data_type.get(), DataType::journal,
                   "a ref on replicas entry of data type {}", e.data_type.get());
        verify_entry(e);
        true
    }

    pub fn replicas_entry_get(&self, e: &Entry) -> Result<(), BchError> {
        if !Self::refcounted(e) {
            return Ok(());
        }

        let got = {
            let r = self.replicas.read();
            r.find(e).map(|i| r.slots[i].refs.fetch_add(1, Ordering::Relaxed)).is_some()
        };
        if got { Ok(()) } else { self.mark_replicas_slowpath(e, 1) }
    }

    pub fn replicas_entry_put_many(&self, e: &Entry, nr: u32) {
        if !Self::refcounted(e) {
            return;
        }

        {
            let r = self.replicas.read();
            match r.find(e).map(|i| r.slots[i].refs.fetch_sub(nr as i32, Ordering::Relaxed) - nr as i32) {
                Some(v) if v > 0 => return,
                Some(0) => {}
                _ => {
                    cold_path();
                    warn(self, format_args!("refcount error putting {e}"));
                    return;
                }
            }
        }

        let kill = |r: &mut ReplicasCpu| {
            if let Some(i) = r.find(e).filter(|&i| r.slots[i].refs.load(Ordering::Relaxed) == 0) {
                r.remove(i);
            }
        };
        if let Err(err) = self.replicas_edit(Fs::write_super_replicas, kill) {
            warn(self, format_args!("error writing the superblock without replicas entry {e}: {err}"));
        }
    }

    pub fn replicas_gc_reffed(&self) -> Result<(), BchError> {
        self.replicas_edit(Fs::write_super, |r| {
            r.retain(|e, s| e.data_type != DataType::journal || s.refs.load(Ordering::Relaxed) != 0)
        })
    }

    pub fn replicas_gc_accounted(&self) -> Result<(), BchError> {
        accounting_mem::mem_gc(self);

        let mut sb = self.sb_lock();
        let written = {
            let mark = self.mark_lock().write();
            let mut r = self.replicas.write();
            r.retain(|e, s| e.data_type == DataType::journal ||
                     s.taken.get() != Bversion::default() ||
                     accounting_mem::has_replicas(self, &mark, e));
            r.write_sb(self, &mut sb)?
        };
        if written {
            self.write_super(&mut sb);
        }
        Ok(())
    }

    pub fn can_read_fs_with_devs(&self, devs: &DevsMask, flags: ForceIf, mut err: Option<&mut Printbuf>) -> bool {
        let accounted = self.recovery.runner.pass_done.get() >= RecoveryPass::accounting_read;
        let mark = (err.is_some() && accounted).then(|| self.mark_lock().read());

        self.replicas.read().entries()
            .filter(|e| !self.replicas_obsolete(e.data_type.get()))
            .all(|e| can_read_with_devs(e, devs, flags, err.as_deref_mut()) || {
                let pos = try_replicas_acct(e.data_type.get(), e.nr_required, &e.devs);
                if let (Some(err), Some(mark), Some(pos)) = (err.as_deref_mut(), &mark, pos) {
                    let v = accounting_mem::mem_read_locked(self, mark, &pos);
                    write!(err, "  with {} sectors accounted to it\n", ReplicasCounters::from_slice(&v).sectors);
                }
                false
            })
    }

    pub(crate) fn dev_replicas_to_text(&self, out: &mut Printbuf, dev: u32) {
        let sb = self.sb_lock();
        let mark = self.mark_lock().read();

        for e in sb.sb().replicas_entries().filter(|e| e.devs.iter().any(|&d| u32::from(d) == dev)) {
            write!(out, "  superblock replicas entry ");
            e.to_text(out);
            if let Some(pos) = try_replicas_acct(e.data_type, e.nr_required.unwrap_or(1), e.devs) {
                let v = accounting_mem::mem_read_locked(self, &mark, &pos);
                write!(out, ": {} sectors accounted", ReplicasCounters::from_slice(&v).sectors);
            }
            if self.replicas_obsolete(e.data_type) {
                write!(out, " (stale: this filesystem doesn't keep user data replicas entries)");
            }
            write!(out, "\n");
        }
    }

    pub fn verify_replicas_refs_clean(&self) {
        for (e, s) in self.replicas.read().with_slots().filter(|(_, s)| s.refs.load(Ordering::Relaxed) != 0) {
            warn(self, format_args!("replicas entry ref leaked:\nref={} {e}", s.refs.load(Ordering::Relaxed) as u32));
        }
    }

    /// For an image stripped of its replicas sections.
    pub fn replicas_clear(&self) {
        *self.replicas.write() = ReplicasCpu::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::dev::SbHandle;

    const JOURNAL: DataType = DataType::journal;
    const BTREE: DataType = DataType::btree;
    const USER: DataType = DataType::user;

    fn entry(data_type: DataType, nr_required: u8, devs: &[u8]) -> ReplicasPadded {
        padded(data_type, nr_required, devs)
    }

    fn same(a: &ReplicasCpu, b: &ReplicasCpu) -> bool {
        a.len() == b.len() && a.entries().all(|e| b.find(e).is_some())
    }

    /// What's added is found, what's removed isn't, and an entry that's
    /// another's prefix isn't it; the superblock gets them back - as v0
    /// while every nr_required is 1.
    #[test]
    fn table() {
        let es = [entry(JOURNAL, 1, &[0, 1]), entry(BTREE, 1, &[2]), entry(USER, 1, &[0, 1, 2]),
                  entry(BTREE, 1, &[0, 1])];
        let mut r = ReplicasCpu::new();
        for e in &es {
            r.add(e);
        }
        assert!(es.iter().all(|e| r.find(e).is_some()));
        assert!(r.find(&entry(BTREE, 1, &[0])).is_none());

        r.remove(r.find(&es[1]).unwrap());
        assert!(r.find(&es[1]).is_none());
        assert!([&es[0], &es[2], &es[3]].iter().all(|e| r.find(e).is_some()));

        let mut sb = SbHandle::default();
        sb.sb_realloc(0).unwrap();
        let back = |sb: &SbHandle| ReplicasCpu::from_entries(|| sb.sb().replicas_entries(), |_| true).unwrap();

        assert!(r.to_sb(&mut sb));
        assert!(sb.field::<SbFieldReplicasV0>().is_some());
        assert!(same(&r, &back(&sb)));

        r.add(&entry(USER, 2, &[0, 1, 2]));
        assert!(r.to_sb(&mut sb));
        assert!(sb.field::<SbFieldReplicas>().is_some());
        assert!(sb.field::<SbFieldReplicasV0>().is_none());
        assert!(same(&r, &back(&sb)));
    }

    /// A section listing an entry twice is invalid.
    #[test]
    fn duplicate() {
        let invalid = MEMBER_INVALID as u8;
        let mut sb = SbHandle::default();
        sb.sb_realloc(0).unwrap();

        let e = entry(BTREE, 1, &[invalid]);
        let mut r = ReplicasCpu::new();
        r.add(&e);
        let mut err = Printbuf::new();
        assert!(r.validate(sb.sb(), &mut err).is_ok());

        let r = ReplicasCpu::from_entries(|| [SbEntry::from(&*e); 2].into_iter(), |_| true).unwrap();
        assert!(r.validate(sb.sb(), &mut err).unwrap_err().matches(Errcode::invalid_sb_replicas));
    }

    /// An entry cut short at a section's end - the walk stops there - is
    /// dropped at read with a warning, the rest of its u64 zeroed; at write,
    /// it's invalid.
    #[test]
    fn partial_entry() {
        type V0 = SbFieldReplicasV0;
        let validate = |write: bool| {
            let invalid = MEMBER_INVALID as u8;
            let mut sb = SbHandle::default();
            sb.sb_realloc(0).unwrap();
            let mut r = ReplicasCpu::new();
            r.add(&entry(BTREE, 1, &[invalid]));
            assert!(r.to_sb(&mut sb));

            // a u64 more: past the whole entry, 3 bytes, the start of one
            // claiming 20 devices - in a copy as read
            sb.field_resize::<V0>(2).unwrap();
            let mut s = crate::sb::io::sb_copy(&sb);
            let f = s.start.iter_mut().find(|f| f.type_.get() == SbFieldType::replicas_v0.0).unwrap();
            f.arm_mut::<SbFieldReplicasV0<Unvalidated>>().unwrap().as_bytes_mut()[SECTION_HEAD + 3..][..2]
                .copy_from_slice(&[BTREE.0 as u8, 20]);

            let flags = if write { ValidateFlags::write } else { ValidateFlags::empty() };
            let mut err = Printbuf::new();
            let ret = crate::errcode::ret_to_c(crate::sb::io::validate_section::<V0>(&mut s, flags, &mut err));
            (s, ret, err)
        };

        let (s, ret, err) = validate(false);
        assert_eq!((ret, err.as_str()), (0, "13 bytes past its last whole entry, dropped"));
        let f = Unvalidated::field::<V0>(&*s).unwrap();
        assert_eq!(f.as_bytes().len(), 8);
        assert!(f.as_bytes()[SECTION_HEAD + 3..].iter().all(|&b| b == 0));
        assert_eq!(s.replicas_entries().count(), 1);

        let (_, ret, err) = validate(true);
        assert!(ret != 0);
        assert_eq!(err.as_str(), "13 bytes past its last whole entry");
    }
}
