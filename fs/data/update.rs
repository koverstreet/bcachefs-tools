// SPDX-License-Identifier: GPL-2.0

//! A data update reads an extent's data and writes it somewhere new - to move
//! it, add replicas, recompress or scrub it - then replaces the old pointers
//! in the extent with the new ones (update_index.rs).
//!
//! init() makes an update, and setup(), in the caller's transaction, takes
//! everything it holds: its in-flight table entry, device refs, nocow locks, a
//! disk reservation, and its buffer. exit() gives all of it back. Between them
//! the caller reads into the buffer, and read_done() decides whether there's a
//! write.
//!
//! The buffer is pages and their bvecs, no bio's: the read's bio and the
//! write's are clones of it, borrowing it - or, a promote's read, a bounce
//! lent its pages - and the write frees it, before the index update.
//!
//! The in-flight table allows one update per pointer, by its bucket and
//! backpointer, except that copygc conflicts only with copygc: promotes and
//! reconcile mustn't hold up bucket evacuation. A pointer's checked and added
//! under its bucket's lock, so two updates can't both pass the check.


use crate::data_structures::dst_room::Cursor;
use crate::alloc::capacity::DiskReservation;
use crate::alloc::foreground::{AllocWait, OpenBuckets};
use crate::alloc::disk_groups_format::TargetEncoded;
use crate::btree::bkey::{pos, BkeyI, BkeySC, BkeyV};
use crate::btree::bkey_buf::BkeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeTrans,
                         CommitFlags, TransAttempt, UpdateTriggerFlags};
use crate::c;
use crate::util::errno::Errno;
use crate::alloc::capacity::ReservationFlags;
use crate::alloc::write_point::WritePointSpecifier;
use crate::btree::iter::CommitOpts;
use crate::data::extents::{ExtentPtrDecoded, ReadFlags};
use crate::data::extents_format::{Extent, ExtentPtr};
use crate::data::write::{WriteKeys, WriteArgs, WriteFlags, WRITE_EXTENT_U64s_MAX};
use crate::opts::IoOpts;
use crate::errcode::{Errcode, BchError};
use crate::data::durability::{drop_extra_durability, drop_extra_ec_durability, extent_ptr_durability,
                               BkeyVDurability};
use crate::data::moving::{MoveStats, Moving};
use crate::data::scrub_journal::{self, Bad, BadRef};
use crate::data::nocow_locking::{self, NocowKind};
use crate::data::ptrs::{brand, BkeyVPtrs, PtrBits, Ptrs, PtrsMut};
use crate::fs::{Dev, Fs, RoRef, WriteRef};
use crate::util::alloc::{init_with, Flags};
use crate::os::{bio::{pages, Bio, BioRange, BioVecs, Cloned, Pages}, kernel::unlikely};
use crate::sb::{members::DevRef, members_format::MEMBER_INVALID};
use crate::alloc::backpointers::{extent_ptr_to_bp_pos, BackpointerPos};
use crate::data_structures::{array_vec::ArrayVec, cuckoo::CuckooMultimap};
use crate::locking::MemallocFlags;
use crate::util::rcu::read_lock;
use crate::util::{Printbuf, ToText};
use crate::{message, ratelimit, here_str, prt};
use crate::debug::trace::events;
use core::ops::Deref;
use core::sync::atomic::Ordering::Relaxed;
use cstruct_macros::{MaybeZeroable, bitfield, stable_enum, BitfieldMembers};
use self::DataUpdateType as Type;
use crate::data::read::{ReadFor, ReadDone, Rbio};
use core::sync::atomic::AtomicBool;
use nestify::nest;
use pin_init::{pin_data, pin_init, PinInit};
use crate::format::{Bpos, Btree, CompressionType, BKEY_PTRS_MAX, CsumOpt, CsumType};

#[stable_enum(closed)]
#[repr(u32)]
pub enum DataUpdateType {
    other,
    copygc,
    reconcile,
    promote,
    self_heal,
    scrub,
    scrub_no_repair,
}

/*
 * @target: where the new copy goes. Movers rewriting existing data want the
 * extent's background_target here: unset doesn't mean "no preference", it means
 * "anywhere", which drags data off its tier.
 *
 * It also decides the disk label of any erasure coded stripe the write creates
 * (bch2_ec_stripe_head_get()), and that label is stamped into the stripe on
 * disk permanently, where 0 means every device in the filesystem - so a mover
 * that leaves this unset doesn't just misplace one extent, it creates a stripe
 * that will keep widening onto devices the data was never supposed to touch.
 */
nest! {
    #[derive(Clone, Copy, MaybeZeroable, BitfieldMembers)]
    pub struct DataUpdateOpts {
        pub type_: DataUpdateType,
        pub ptrs_io_error: PtrBits,
        pub ptrs_kill: PtrBits,
        pub ptrs_kill_ec: PtrBits,
        pub extra_replicas: u8,
        pub target: TargetEncoded,
        #[members]
        #>[bitfield(u8)]
        pub bits: pub struct DataUpdateOptsBits {
            no_devs_have:      bool,
            checksum_paranoia: bool,
            /* the copies killed free nothing yet - a narrowing stripe's: reserved */
            reserve_killed:    bool,
            __pad:             u5,
        },

        pub read_dev: u32,
        pub read_flags: ReadFlags,
        pub write_flags: WriteFlags,
        pub commit_opts: CommitOpts,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InFlightPtr {
    /* its backpointer: the pieces of a split extent share a sector, not this */
    bp:     Bpos,
    copygc: bool,
}

impl InFlightPtr {
    fn conflicts(self, in_flight: &InFlightPtr) -> bool {
        in_flight.bp == self.bp && (in_flight.copygc || !self.copygc)
    }
}

/// What a data update's write reads of it, for its index update: the extent
/// it rewrites - its btree and old key - what it does to it, and what it
/// counts.
#[derive(MaybeZeroable)]
pub struct DataUpdateIndex {
    /* extent being updated: */
    pub btree_id: Btree,
    pub k: BkeyBuf,
    pub opts: DataUpdateOpts,
    pub stats: MoveStats,
}

#[pin_data]
pub struct DataUpdate {
    pub index: DataUpdateIndex,

    /* read by the in-flight listing, racily */
    pub read_done: AtomicBool,

    pub op: WriteArgs,
    pub side: UpdateSide,
    pub buf: BioVecs<Pages>,

    /* what setup() took, till exit() - or the drop of its unstarted box -
     * gives it back */
    pub(crate) held: Option<Held>,
}

/// The ref an update holds on its filesystem. Updates that write hold a write
/// ref. scrub_no_repair updates only read, and run during recovery before
/// writes are allowed, so they hold a ro ref. spawn() picks which by the
/// update's type.
#[derive(Clone)]
pub enum UpdateRef {
    Write(WriteRef),
    Read(RoRef),
}

impl Deref for UpdateRef {
    type Target = Fs;

    fn deref(&self) -> &Fs {
        match self {
            UpdateRef::Write(w) => w,
            UpdateRef::Read(r)  => r,
        }
    }
}

/// How an update holds its filesystem. Write: the disk reservation for its
/// write, which holds the write ref. Read: a ro ref; the update doesn't
/// write.
pub enum UpdateSide {
    Write(DiskReservation<WriteRef>),
    Read(RoRef),
}

impl UpdateSide {
    fn new(fs: UpdateRef) -> Self {
        match fs {
            UpdateRef::Write(w) => UpdateSide::Write(DiskReservation::new(w)),
            UpdateRef::Read(r)  => UpdateSide::Read(r),
        }
    }

    pub fn fs(&self) -> &Fs {
        match self {
            UpdateSide::Write(res) => &res.c,
            UpdateSide::Read(ro)   => ro,
        }
    }

    /// A new ref, for code that needs the filesystem while the update is
    /// borrowed mutably.
    pub(crate) fn fs_ref(&self) -> UpdateRef {
        match self {
            UpdateSide::Write(res) => UpdateRef::Write(res.c.clone()),
            UpdateSide::Read(ro)   => UpdateRef::Read(ro.clone()),
        }
    }

    pub fn res(&self) -> Option<&DiskReservation<WriteRef>> {
        match self {
            UpdateSide::Write(res) => Some(res),
            UpdateSide::Read(_)    => None,
        }
    }
}

/// The read failed only because the extent changed under it - the key was
/// gone on retry, or the bucket's gen moved - so no data was lost.
pub fn read_err_benign(e: BchError) -> bool {
    e.matches(Errcode::data_read_key_overwritten) ||
        e.matches(Errcode::data_read_ptr_stale_race)
}

/// Whether a failure is traced as a data_update_fail event. Routine failures
/// aren't: in-flight collisions, space_coming, blocked and would_block, and
/// no_rw_devs for reconcile and promote, which wait on the pending list.
/// ec_alloc_failed waits there too, but its transient subtypes and
/// ec_alloc_failed_pending_race don't, and are traced.
pub fn fail_should_trace(type_: Type, e: BchError) -> bool {
    let parks = matches!(type_, Type::reconcile | Type::promote) &&
        e.matches(Errcode::data_update_fail_no_rw_devs);

    !(e.matches(Errcode::data_update_fail_in_flight) ||
      e.matches(Errcode::data_update_fail_space_coming) ||
      e.matches(Errcode::data_update_fail_would_block) ||
      e.matches(Errcode::operation_blocked) ||
      (e.matches(Errcode::ec_alloc_failed) &&
       !e.matches(Errcode::ec_alloc_failed_transient)) ||
      parks)
}

// ── In flight ────────────────────────────────────────────────────────────

/// Keyed by where the data is, not the key, so updates of snapshots sharing
/// an extent conflict too.
pub(crate) type InFlightTable = CuckooMultimap<Bpos, InFlightPtr, 2>;

impl Fs {
    /// @bp: the data's backpointer, on @ca.
    pub fn data_update_in_flight(&self, ca: &Dev, bp: Bpos, type_: Type) -> bool {
        let new = InFlightPtr { bp, copygc: type_ == Type::copygc };
        self.update_table.with(&BackpointerPos::from_bpos(self, bp).bucket(ca),
                               |in_flight| in_flight.iter().any(|p| new.conflicts(p)))
    }

    /// A removed device has no buckets: a stripe block on one is keyed as
    /// stripe_backpointers key it.
    pub fn in_flight_bucket(&self, ptr: &ExtentPtr, stripe: Option<(u64, u32)>) -> Option<Bpos> {
        if u32::from(ptr.dev()) == MEMBER_INVALID {
            return stripe.map(|(idx, block)| pos(BackpointerPos::ec_removed_dev(idx, block), 0));
        }
        self.dev_rcu(ptr.dev().into(), &read_lock()).map(|ca| ca.ptr_bucket_pos(ptr))
    }
}

pub(crate) struct InFlight {
    fs:   UpdateRef,
    ptrs: ArrayVec<(Bpos, InFlightPtr), { BKEY_PTRS_MAX as usize }>,
}

impl InFlight {
    fn new(fs: UpdateRef) -> Self {
        InFlight { fs, ptrs: ArrayVec::new() }
    }

    /// @k's pointers added, where it is - it's as big as BKEY_PTRS_MAX of
    /// them, not to be moved. A pointer the table has no room for goes
    /// untracked.
    fn add(&mut self, k: BkeySC<'_, Ptrs>, type_: Type) -> Result<(), BchError> {
        let copygc = type_ == Type::copygc;
        let InFlight { fs, ptrs } = self;
        let fs: &Fs = fs;
        let _noreclaim = MemallocFlags::noreclaim();

        for d in k.ptrs_decoded(fs) {
            let stripe = d.p.ec.map(|ec| (ec.idx(), ec.block().into()));
            let Some(bucket) = fs.in_flight_bucket(&d.p.ptr, stripe) else { continue };
            let new = InFlightPtr { bp: extent_ptr_to_bp_pos(fs, k.into(), &d.p), copygc };
            match fs.update_table.add_unless(bucket, new, |p| new.conflicts(p)) {
                Ok(true)  => ptrs.push((bucket, new)),
                Ok(false) => {
                    fs.event_inc(events::data_update_in_flight);
                    return fs.throw(Errcode::data_update_fail_in_flight);
                }
                Err(_) => {}
            }
        }
        Ok(())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        for (bucket, p) in &self.ptrs {
            self.fs.update_table.remove(bucket, p);
        }
    }
}

/// What an update holds from setup() to exit(), released as it's dropped, in
/// no order that matters: its in-flight entries, its nocow locks, a ref on
/// each pointer's device - what the nocow locks were worked out from, not
/// c->devs[], which a device removal may clear while the ref pins the device.
pub(crate) struct Held {
    in_flight: Option<InFlight>,
    nocow:     Option<nocow_locking::Locked<UpdateRef>>,
    devs:      [Option<DevRef>; BKEY_PTRS_MAX as usize],
}

// ── To text ──────────────────────────────────────────────────────────────

pub(crate) fn ptr_bits_to_text(out: &mut Printbuf, bits: PtrBits, name: &str) {
    if bits.any() {
        prt!(out, "{name} ptrs:\t");
        bits.to_text(out);
        out.newline();
    }
}

impl Fs {
    #[cold]
    pub fn data_update_opts_to_text(&self, out: &mut Printbuf, io_opts: &IoOpts,
                                    data_opts: &DataUpdateOpts) {
        if out.nr_tabstops() == 0 {
            out.tabstop_push(20);
        }

        prt!(out, "{}", data_opts.type_.name());
        out.newline();

        ptr_bits_to_text(out, data_opts.ptrs_io_error, "io error");
        ptr_bits_to_text(out, data_opts.ptrs_kill, "kill");
        ptr_bits_to_text(out, data_opts.ptrs_kill_ec, "kill ec");

        prt!(out, "target:\t");
        self.target_to_text(out, data_opts.target.into());
        out.newline();

        prt!(out, "extra replicas:\t{}", data_opts.extra_replicas);
        out.newline();

        // an unset read_dev is -1
        prt!(out, "read_dev:\t{}\n", data_opts.read_dev as i32);
        prt!(out, "checksum_paranoia:\t{}\n", u8::from(data_opts.bits.checksum_paranoia()));

        prt!(out, "io path options:\t");
        crate::posix::inode_opts::opts_to_text(out, self, io_opts);
        out.newline();
    }
}


impl DataUpdateIndex {
    /// The update, @op its write.
    #[cold]
    pub(crate) fn to_text(&self, out: &mut Printbuf, fs: &Fs, op: &WriteArgs) {
        fs.data_update_opts_to_text(out, &op.opts, &self.opts);
        out.newline();

        prt!(out, "old key:\t{}", BkeySC::from(self.k.as_ref()).to_text(fs));
        out.newline();

        prt!(out, "write: ");
        crate::data::write::__write_op_to_text(out, fs, op);
    }
}

impl DataUpdateIndex {
    /// The update, @op its write, traced as @ret says it ended.
    fn trace(&self, fs: &Fs, op: &WriteArgs, ret: Result<(), BchError>) {
        let size = u64::from(BkeySC::from(self.k.as_ref()).k.size);
        let msg = |out: &mut Printbuf| {
            self.to_text(out, fs, op);
            if let Err(e) = ret {
                prt!(out, "\nret:\t{e}\n");
            }
        };
        match ret {
            Ok(()) => fs.event_add_trace(events::data_update, size, msg),
            Err(e) if e.matches(Errcode::data_update_done) => fs.event_add_trace(events::data_update_no_io, size, msg),
            Err(e) if fail_should_trace(self.opts.type_, e) => fs.event_add_trace(events::data_update_fail, size, msg),
            Err(_) => {}
        }
    }
}

impl ToText for DataUpdate {
    #[cold]
    fn to_text(&self, out: &mut Printbuf) {
        self.index.to_text(out, self.fs(), &self.op);
    }
}

#[cold]
pub fn data_update_inflight_to_text(out: &mut Printbuf, m: &DataUpdate) {
    let fs = m.fs();
    prt!(out, "{}", BkeySC::from(m.index.k.as_ref()).to_text(fs));
    out.newline();

    let mut out = out.indent(2);
    fs.data_update_opts_to_text(&mut out, &m.op.opts, &m.index.opts);

    if !m.read_done.load(Relaxed) {
        // its read's rbio is on the rbio list
        prt!(out, "reading\n");
    } else {
        prt!(out, "write:\n");
        let mut out = out.indent(2);
        crate::data::write::__write_op_to_text(&mut out, fs, &m.op);
    }
}

// ── init, read_done, exit ────────────────────────────────────────────────

/// IOPRIO_PRIO_VALUE(IOPRIO_CLASS_IDLE, 0): background IO yields to everyone else's.
pub(crate) const IOPRIO_IDLE: u16 = 3 << 13;

/// Both scrub types read to check, and must never rewrite what they're checking.
pub(crate) fn is_scrub(t: Type) -> bool {
    matches!(t, Type::scrub | Type::scrub_no_repair)
}

impl DataUpdateOpts {
    /// A checksummed extent with unchecksummed pointers: we mustn't apply the
    /// existing checksum to unchecksummed data, or lose the ability to tell
    /// that replicas differ. So read from the replica being rewritten, and
    /// rewrite only that one.
    fn checksummed_and_non_checksummed_handling(&mut self, fs: &Fs, k: BkeySC<'_>) {
        let Some(kp) = k.arm::<Ptrs>() else { return };

        let paranoia = self.bits.checksum_paranoia() || kp.ptrs_decoded(fs).any(|d| d.p.crc.csum_type == CsumType::none);
        self.bits.set_checksum_paranoia(paranoia);
        if !paranoia {
            return;
        }

        let kill = self.ptrs_kill;
        let mut rewrites = kp.ptrs(fs).enumerate()
            .filter(|(i, ptr)| kill[*i] && !ptr.cached());
        if let Some((_, ptr)) = rewrites.next() {
            self.read_dev = ptr.dev().into();
        }
        for (i, _) in rewrites {
            self.ptrs_kill.set(i, false);
        }
    }
}

pub(crate) fn dev_ptr_bit(fs: &Fs, k: BkeySC<'_>, dev: u32) -> PtrBits {
    k.arm::<Ptrs>().map(|k| brand(k, |k| k.of_dev(fs, dev).bits())).unwrap_or_default()
}

fn put_found(found: Option<&BadRef>, bad: Bad) {
    if let Some(r) = found {
        r.get().put(bad);
    }
}

/// For an update with nothing to write: drops @k's killed pointers and extra
/// cached pointers, and commits.
fn extent_drop_ptrs(t: &TransAttempt<'_>, iter: &BtreeIter<'_>, k: BkeySC<'_>,
                    io_opts: &IoOpts, data_opts: &DataUpdateOpts) -> Result<(), BchError> {
    let fs = t.fs();
    // an extents btree update always wants a reservation passed in
    let res = DiskReservation::new(fs);
    let mut n = t.bkey_make_mut_noupdate(k)?;

    if let Some(kp) = n.reborrow().arm::<PtrsMut>() {
        brand(kp, |mut kp| -> Result<(), BchError> {
            if !data_opts.ptrs_kill_ec.not_any() {
                let m = kp.assume(fs, data_opts.ptrs_kill_ec);
                drop_extra_ec_durability(t, io_opts, &mut kp, m)?;
            }
            if !data_opts.ptrs_kill.not_any() {
                let m = kp.assume(fs, data_opts.ptrs_kill);
                drop_extra_durability(t, io_opts, kp, m, false)?;
            }
            Ok(())
        })?;
    }

    // An extent left with no pointers is normalized into what it should be -
    // KEY_TYPE_error, or a discard for a cached one
    if let Some(mut kp) = n.reborrow().arm::<Ptrs>() {
        kp.drop_extra_cached_ptrs(fs, io_opts);
    }

    // We're not inserting through an extent iterator - an all_snapshots
    // iterator isn't one - so a deletion takes the plain key deletion path,
    // not the extent overwrite path
    if n.k().key_type().is_deleted() && !iter.iter_flags().contains(BtreeIterFlags::IS_EXTENTS) {
        n.k_mut().size = 0;
    }

    t.relock()?;
    t.update(iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;
    t.commit(Some(&res), CommitFlags::NO_ENOSPC)
}

impl DataUpdate {
    pub(crate) fn fs(&self) -> &Fs {
        self.side.fs()
    }

    fn key(&self) -> BkeySC<'_> {
        BkeySC::from(self.index.k.as_ref())
    }

    /// An unwritten extent has no data to move: unwritten space is allocated
    /// at the destination a piece at a time, each piece's index update done as
    /// it's allocated. Runs transactions of its own. Out of line: a piece's
    /// keylist isn't needed in the frame every update's setup runs in.
    #[cold]
    #[inline(never)]
    fn update_unwritten_extent(trans: &BtreeTrans<'_>, index: &DataUpdateIndex, op: &WriteArgs,
                               res: &DiskReservation<WriteRef>)
        -> Result<(), BchError>
    {
        let fs = trans.fs();

        let mut pos = op.pos;
        let end = BkeySC::from(index.k.as_ref()).k.p;
        while pos < end {
            let ours = BkeySC::from(index.k.as_ref());
            if !trans.lockrestart_do(|t| {
                let mut iter = BtreeIter::new(t, index.btree_id, pos, BtreeIterFlags::SLOTS);
                let k = iter.peek_slot(t)?.expect("a slot always has a key");
                Ok(crate::data::ptrs::extents_match(fs, k, ours))
            })? {
                break;
            }

            let r = trans.lockrestart_do(|t| {
                let nr = op.bits.nr_replicas().into();
                let mut req = t.alloc_request(op.target, false, Some(&op.devs_have), nr, nr,
                                              op.bits.watermark(),
                                              op.flags | WriteFlags::no_zoned_devs, AllocWait::Sync(None))?;
                match t.alloc_sectors(&mut req, op.write_point) {
                    Err(e) if e.matches(Errcode::operation_blocked) => {
                        t.wait_on_allocator(&mut req, e)?;
                        Err(e)
                    }
                    r => r,
                }
            });
            let wp = match r {
                Ok(wp) => wp,
                Err(e) if e.matches(Errcode::operation_blocked) => continue,
                Err(e) => {
                    if !e.is_restart() {
                        ratelimit!(fs.log()).err(message!(
                            "{}: error allocating for an unwritten extent: {e}",
                            here_str!()));
                    }
                    return Err(e);
                }
            };
            let (mut keys, mut buckets) = (WriteKeys::new(), OpenBuckets::default());
            keys.reserve(WRITE_EXTENT_U64s_MAX)?;
            let (ptrs, sectors) = wp.unwritten_ptrs((end.offset - pos.offset) as u32, &mut buckets);
            keys.push_mut(BkeyI::new(pos, Extent::new(ptrs.iter().map(Into::into)))).k.resize(sectors);
            pos.offset += u64::from(sectors);

            let r = crate::data::update_index::index_update(trans, op, res, &mut keys, index);
            buckets.into_iter().for_each(|i| i.put(fs));
            r?;
        }
        Ok(())
    }

    /// The update of @k, holding @fs (in its reservation, if it's a write
    /// ref): readied by setup(), in its place.
    pub(crate) fn init(wp: WritePointSpecifier, io_opts: &IoOpts, data_opts: DataUpdateOpts,
                       btree_id: Btree, k: BkeySC<'_>, fs: UpdateRef) -> impl PinInit<Self, BchError>
    {
        pin_init!(DataUpdate {
            index: DataUpdateIndex {
                btree_id,
                k:    BkeyBuf::from_key(k),
                opts: data_opts,
                stats: MoveStats::default(),
            },
            read_done:     AtomicBool::new(false),
            op <- WriteArgs::init(&fs, *io_opts),
            _: {
                op.pos = index.k.as_ref().k().start_pos();
                op.version = index.k.as_ref().k().bversion;
                op.target = data_opts.target;
                op.write_point = wp;
                use crate::data::write::WriteFlags as w;
                op.set(w::pages_stable | w::pages_owned | w::data_encoded | w::update | data_opts.write_flags);
                op.ioprio = IOPRIO_IDLE;
                /*
                 * Internal moves can be issued FUA, making the journal's cache
                 * flush a no-op for them. Off by default: the per-write FUA
                 * regresses background-move throughput, and the journal flushes
                 * every device on commit regardless, so durability is unchanged.
                 */
                op.req_flags = c::REQ_SYNC | c::REQ_IDLE |
                    if fs.opts().move_writes_fua.get() { c::REQ_FUA } else { 0 };
                op.bits.set_compression_opt(io_opts.background_compression);
                op.bits.set_watermark(data_opts.write_watermark());
            },
            side: UpdateSide::new(fs),
            buf: pages::none(),
            held: None,
        }? BchError)
    }

    /// The update readied, in @t's attempt - @iter points at its key, and a
    /// promote has none: its checks, what it holds till exit() taken, and
    /// its buffer made, last, once there's a read. On error everything taken
    /// has been given back, and data_update_done_* means there's nothing to
    /// read.
    pub(crate) fn setup(&mut self, t: &TransAttempt<'_>, iter: Option<&BtreeIter<'_>>,
                        moving: Option<&Moving<'_>>, io_opts: &IoOpts) -> Result<(), BchError> {
        let r = self.check(t, iter, io_opts).and_then(|unwritten| self.hold(t, moving, unwritten));
        if let Err(e) = r {
            self.held = None;
            if !e.is_restart() {
                self.index.trace(self.side.fs(), &self.op, Err(e));
            }
            if let Some(res) = self.side.res() {
                res.put();
            }
        }
        r
    }

    /// Its read's rbio, of the extent's start: a clone of its buffer.
    pub(crate) fn read_rbio(&self) -> impl PinInit<Rbio<Cloned<'_>>, BchError> + '_ {
        let read_for = if self.index.opts.type_ == Type::scrub {
            ReadFor::BCH_READ_FOR_scrub
        } else {
            ReadFor::BCH_READ_FOR_update
        };
        Rbio::update(self.op.opts, read_for, init_with(move || {
            let mut bio = Bio::of(BioRange::all(&self.buf), c::req_op_REQ_OP_READ);
            bio.set_sector(self.key().k.start_offset());
            bio.set_ioprio(IOPRIO_IDLE);
            bio
        }))
    }

    /// The update's checks: its pointers walked, their durability looked up,
    /// what it writes, and whether it can. Whether its extent's unwritten.
    // not inlined: its locals would stay in setup()'s frame, under hold()'s
    // index update of an unwritten extent and that update's whole commit
    #[inline(never)]
    fn check(&mut self, t: &TransAttempt<'_>, iter: Option<&BtreeIter<'_>>, io_opts: &IoOpts)
        -> Result<bool, BchError>
    {
        let fs = t.fs();
        let DataUpdate { index, op, side, .. } = self;
        let type_ = index.opts.type_;
        let k = BkeySC::from(index.k.as_ref());

        let snapshot = k.k.p.snapshot;
        if type_ != Type::scrub_no_repair && snapshot != 0 && unlikely(!fs.snapshots.exists(snapshot)) {
            let r = match crate::snapshots::check_snapshots::check_key_has_snapshot(t, iter, k) {
                Ok(false) => Ok(()),
                // the key was deleted
                Ok(true) => t.commit(side.res().map(|res| &res.r), CommitFlags::NO_ENOSPC)
                    .and_then(|()| fs.throw(Errcode::data_update_fail_no_snapshot)),
                Err(e) => Err(e),
            };
            // can't repair yet, waiting on other recovery passes
            r.map_err(|e| if e.matches(Errcode::recovery_will_run) {
                fs.err(Errcode::data_update_fail_no_snapshot)
            } else {
                e
            })?;
        }

        if !index.opts.ptrs_kill.not_any() && op.opts.data_checksum != CsumOpt::none {
            index.opts.checksummed_and_non_checksummed_handling(fs, k);
        }

        let mut unwritten = false;
        let mut keeping = 0u32;
        let mut unfreed = 0u32;
        if let Some(kp) = k.arm::<Ptrs>() {
            // not a for: into_iter() would move the iterator, 160 bytes, to a
            // second slot of the frame its durability is looked up under
            let mut ptrs = kp.ptrs_decoded(fs).enumerate();
            while let Some((i, d)) = ptrs.next() {
                let p = &d.p;
                if index.opts.ptrs_kill[i] {
                    unfreed += u32::from(!p.ptr.cached() &&
                        (index.opts.bits.reserve_killed() || !fs.dev_in_capacity(p.ptr.dev().into(), &read_lock())));
                } else {
                    keeping += if index.opts.ptrs_kill_ec[i] {
                        fs.dev_durability(p.ptr.dev().into(), &read_lock())
                    } else {
                        extent_ptr_durability(t, p)?
                    };
                    if !index.opts.bits.no_devs_have() && !p.ptr.cached() && !op.devs_have.contains(&p.ptr.dev()) {
                        op.devs_have.push(p.ptr.dev());
                    }
                }

                let csum = p.crc.csum_type.get();
                if csum.is_encryption() {
                    op.nonce = (u32::from(p.crc.nonce) + u32::from(p.crc.offset)) as u16;
                    if !op.bits.csum_type().is_encryption() {
                        op.bits.set_csum_type(fs.data_checksum_type(&op.opts, Some(csum)));
                    }
                }

                if p.crc.compression_type == CompressionType::incompressible {
                    op.bits.set_incompressible(true);
                }

                unwritten |= p.ptr.unwritten();
            }
        }

        // the reservation's first charge: init() made it empty
        let replicas = u32::from(index.opts.extra_replicas) + unfreed;
        if replicas != 0 && let Some(res) = side.res() {
            res.add(k.k.size.into(), replicas, ReservationFlags::empty())?;
        }

        if !is_scrub(type_) {
            // A move that only relocates keeps its old pointers if the write
            // comes up short, so a short write isn't degraded; one restoring
            // lost durability needs every copy it asks for
            let d = k.durability(t)?;
            if d.online >= io_opts.data_replicas {
                op.set(WriteFlags::replicas_best_effort);
            }

            // Short of data_replicas, don't rereplicate up to it unless
            // extra_replicas asks: rereplicating is an explicit operation, so
            // users don't get an unexpected ENOSPC. The unfreed copies reserved
            // replace killed ones, already counted here
            let mut nr = (i32::from(io_opts.data_replicas) - keeping as i32).max(0) as u32 +
                side.res().map_or(0, |res| res.nr_replicas.get()).saturating_sub(unfreed);
            if keeping == 0 {
                nr = nr.max(1);
                op.clear(WriteFlags::cached);
            }
            op.bits.set_nr_replicas(nr as u8);

            // A self-heal from the read path - no @iter - that kills only
            // pointers without durability, a cached copy that failed its
            // checksum, has nothing to write either; but those pointers still
            // have to go. It runs, and read_done() drops them, through
            // index_update_nowrite()
            let drop_only = nr == 0 && iter.is_none() && type_ == Type::self_heal;

            // No new replicas needed: the settings changed since it was
            // written
            if nr == 0 && !drop_only {
                // without @iter, it's a promote
                if let Some(iter) = iter {
                    extent_drop_ptrs(t, iter, k, io_opts, &index.opts)?;
                }
                return fs.throw(Errcode::data_update_done_no_writes_needed);
            }

            // Check that the write can allocate, rather than failing in
            // write() after a useless read: alloc_nowait (promotes), a
            // full or offline target, too little durability on it. Not for a
            // drop: it doesn't write.
            if type_ != Type::copygc && !drop_only {
                fs.data_update_write_feasible(io_opts, &index.opts, &op.devs_have, k, None)?;
            }
        } else if unwritten {
            return fs.throw(Errcode::data_update_done_unwritten);
        }
        Ok(unwritten)
    }

    /// What the update holds till exit() taken - its place in c->update_table,
    /// a ref on each pointer's device, its nocow locks - then, unlocked, its
    /// buffer made.
    // not inlined: its frame would be check()'s, under its durability lookups
    #[inline(never)]
    fn hold(&mut self, t: &TransAttempt<'_>, moving: Option<&Moving<'_>>,
            unwritten: bool) -> Result<(), BchError>
    {
        let fs = t.fs();
        let DataUpdate { index, op, side, buf, held, .. } = self;
        let held = held.insert(Held { in_flight: None, nocow: None, devs: Default::default() });
        let type_ = index.opts.type_;
        let k = BkeySC::from(index.k.as_ref());

        if !is_scrub(type_) && let Some(kp) = k.arm::<Ptrs>() {
            match t.allocate_dropping_locks(|| {
                Ok(fs.update_table.make_room()?)
            }) {
                Err(e) if !e.matches(Errno::ENOMEM) => return Err(e),
                _ => {}
            }
            held.in_flight.insert(InFlight::new(side.fs_ref())).add(kp, type_)?;
        }

        if let Some(kp) = k.arm::<Ptrs>() {
            for (i, ptr) in kp.ptrs(fs).enumerate() {
                // the error is a missing device's repair being scheduled
                held.devs[i] = fs.dev_bkey_tryget(k, ptr.dev().into()).ok().flatten();
            }
        }

        if fs.opts().nocow_enabled.get() {
            let devs = &held.devs;
            let side = &*side;
            let fs_ref = || side.fs_ref();
            held.nocow = Some(match nocow_locking::bkey_trylock(fs, k, devs, NocowKind::Copy, fs_ref) {
                Some(l) => l,
                None => {
                    let Some(moving) = moving else {
                        // a promote mustn't block, or they'd pile up; a task
                        // on a moving context's run queue can't
                        return fs.throw(Errcode::nocow_lock_blocked);
                    };
                    // @t's transaction is the mover's own here. Wait for the
                    // locks, or until nothing we have in flight could release
                    // them - then block for them with the transaction unlocked
                    let locked = moving.wait_until(|| nocow_locking::bkey_trylock(fs, k, devs, NocowKind::Copy, fs_ref)
                        .map(Some)
                        .or_else(|| moving.shared().updates_idle().then_some(None)));
                    locked.unwrap_or_else(|| {
                        t.unlock();
                        nocow_locking::bkey_lock(fs, Some(t), k, devs, NocowKind::Copy, fs_ref)
                    })
                }
            });
        }

        // a scrub of an unwritten extent returned in check()
        if unwritten && let Some(res) = side.res() {
            return Err(t.close(CommitFlags::empty(), |trans| Self::update_unwritten_extent(trans, index, op, res)));
        }

        t.unlock();

        let block_size = u32::from(fs.opts().block_size.get());
        // what the biggest replica reads to
        let buf_bytes = k.arm::<Ptrs>()
            .and_then(|kp| kp.ptrs_decoded(fs).map(|d| d.p.crc.uncompressed_size << 9).max())
            .unwrap_or(0)
            .next_multiple_of(block_size);
        *buf = pages::alloc(block_size, buf_bytes as usize, Flags::empty())?;
        Ok(())
    }

    /// A failed read's error, recorded where the data is: at btree_id, not
    /// the read path's read_pos, which for an indirect extent is a reflink
    /// position. A scrub that can't repair queues it for the journal scrub,
    /// which can't commit - see scrub_journal::queue() - and puts it to
    /// @found.
    #[cold]
    #[inline(never)]
    fn read_err_record(&self, e: BchError, pick: Option<&ExtentPtrDecoded>, found: Option<&BadRef>) {
        if read_err_benign(e) {
            return;
        }
        let fs = self.fs();
        if self.index.opts.type_ == Type::scrub_no_repair {
            let bit = pick.map(|p| dev_ptr_bit(fs, self.key(), p.ptr.dev().into())).unwrap_or_default();
            put_found(found, scrub_journal::queue(fs, self.index.btree_id, 0, self.key(), bit, Some(e)));
        } else {
            let err = crate::data::read::data_read_sb_err(e);
            let (btree, pos) = (self.index.btree_id, Bpos::from(self.key().k.p));
            let r = fs.trans_commit_do(None, CommitFlags::NO_ENOSPC,
                                       |t| crate::init::damage::record_key(t, btree, pos, err));
            if let Err(e) = r {
                if !e.is_restart() {
                    ratelimit!(fs.log()).err(message!(
                        "{}: error recording a data update's read error: {e}",
                        here_str!()));
                }
            }
        }
    }

    /// The pointers ptrs_io_error names, that failed to read, killed - their
    /// durability made up by the write. False if that leaves nothing to
    /// write: the index update done without one.
    #[cold]
    #[inline(never)]
    fn ptrs_io_error_kill(&mut self) -> Result<bool, BchError> {
        let fs_ref = self.side.fs_ref();
        let fs: &Fs = &fs_ref;
        let trans = crate::btree_trans!(fs);
        let k = BkeySC::from(self.index.k.as_ref());
        if let Some(kp) = k.arm::<Ptrs>() {
            let mut nr = u32::from(self.op.bits.nr_replicas());
            for (i, d) in kp.ptrs_decoded(fs).enumerate() {
                if self.index.opts.ptrs_io_error[i] && !self.index.opts.ptrs_kill[i] {
                    if let Ok(dur) = trans.lockrestart_do(|t| extent_ptr_durability(t, &d.p)) {
                        nr += dur;
                    }
                    self.index.opts.ptrs_kill.set(i, true);
                    self.op.devs_have.retain(|x| *x != d.p.ptr.dev());
                }
            }
            self.op.bits.set_nr_replicas(nr as u8);
        }

        if self.op.bits.nr_replicas() == 0 {
            return crate::data::update_index::index_update_nowrite(&trans, self).map(|()| false);
        }
        Ok(true)
    }

    /// Takes @read into the update - the pointers that failed, the extent if
    /// it was poisoned - and says whether there's a write for write() to
    /// issue, of what it read, by its replica's crc. There isn't for a failed
    /// read, a scrub with nothing to repair, or IO errors that leave nothing
    /// to write: then what's returned is the update's result. A journal
    /// scrub's update puts what it finds bad to @found.
    pub fn read_done(&mut self, read: ReadDone, found: Option<&BadRef>) -> Result<bool, BchError> {
        let fs_ref = self.side.fs_ref();
        let fs: &Fs = &fs_ref;
        let ReadDone { mut ret, pick, ptrs_io_error, poisoned } = read;
        let mut crc = pick.map(|p| p.crc);
        let type_ = self.index.opts.type_;

        self.index.opts.ptrs_io_error |= ptrs_io_error;
        if let Some(k) = poisoned.as_deref() {
            // XXX: a poisoned key that's outgrown the inline room moves to the
            // heap while the in-flight listing may be reading it, racily: a
            // torn read of the room can follow a half-written pointer
            self.index.k.set(BkeySC::from(k)).unwrap_or_else(|e| panic!("a key, in a BkeyBuf: {e}"));
        }

        // before the bitrot fixup below, which clears ret
        if let Err(e) = ret {
            self.read_err_record(e, pick.as_ref(), found);
        }

        // A bitrotted extent gets a new checksum so it can be moved; its
        // poison bit keeps reads of it returning errors
        if unlikely(ret == Err(Errcode::data_read_csum_err.into()) &&
                    self.key().arm::<Ptrs>().is_some_and(|k| k.poisoned(fs))) {
            if let Some(crc) = &mut crc {
                let nonce = crate::data::ptrs::extent_nonce(self.key().k.bversion, crc);
                let data = BioRange::all(&self.buf).take(crc.compressed_size << 9);
                crc.csum = fs.checksum_range(crc.csum_type.get(), nonce, data);
                ret = Ok(());
            }
        }

        ret?;
        let crc = crc.expect("a data update's read that succeeded, of no replica");

        if type_ == Type::scrub_no_repair {
            if !self.index.opts.ptrs_io_error.not_any() {
                put_found(found, scrub_journal::queue(fs, self.index.btree_id, 0, self.key(),
                                                      self.index.opts.ptrs_io_error, None));
            }
            return Ok(false);
        }

        if type_ == Type::scrub && self.index.opts.ptrs_io_error.not_any() {
            return Ok(false);
        }

        if unlikely(!self.index.opts.ptrs_io_error.not_any()) && !self.ptrs_io_error_kill()? {
            return Ok(false);
        }

        assert!(!self.buf.is_empty(), "a data update's write without its buffer");

        self.op.crc = crc;
        Ok(true)
    }

    /// Gives back what setup() took: what it holds, the reservation and the
    /// buffer, if the write hasn't. A mover's place in its context's updates
    /// is the mover's to give back, after.
    pub(crate) fn exit(&mut self, ret: Result<(), BchError>) {
        self.index.trace(self.side.fs(), &self.op, ret);
        self.held = None;
        if let Some(res) = self.side.res() {
            res.put();
        }
        self.buf.clear();
    }
}

