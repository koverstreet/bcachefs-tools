// SPDX-License-Identifier: GPL-2.0

//! Reading a btree node: its replicas tried in turn, and what's read checked,
//! decrypted and sorted down to one bset - read_done().
//!
//! A read owns its node's contents while read_in_flight is set: the cache's
//! fill, or btree_root_read(), sets it with the node write locked - making a
//! ReadInFlightNode - and whoever locks the node after waits on the bit before
//! touching its contents (btree_node_wait_on_read()). Dropping the guard
//! clears it and wakes them.
//!
//! node_read() picks a replica and starts the read's task, read_task(), in a
//! box from the module's pool, NODE_READS, its bio's bvecs inline: freed a
//! grace period after the task's done, when the filesystem may be gone - and a
//! pool, so node reads make progress under memory pressure. With a device to
//! read from, the task starts inline, its first IO submitted by the caller;
//! with none, on read_complete_wq, where the failure is reported. A sync read
//! runs in its caller's thread, start to finish - leased a CallerQueue, which
//! the caller runs till it's done - as C's did, after submit_bio_wait(): its
//! caller may be freezable, and read_complete_wq is frozen while a freeze
//! waits for it.
//!
//! The task's state is a NodeRead; what's failed is in its home, beside the
//! bio, made there zeroed - a few hundred bytes, never on the stack a sync
//! read runs deep in. Each attempt maps the bio onto the node's buffer as it
//! is then - read_done() may have swapped it for its sort's -
//! submits, and resumes on read_complete_wq for read_done(); a failure marks
//! the replica failed, and the next is picked. What every attempt found is
//! reported once, after the IO, in one message. The node goes last, its drop
//! the wake: btree_flush_all_reads() waits on read_in_flight, and after it the
//! filesystem may go - the task comes off its list after that, which the
//! filesystem's teardown waits for too.
//!
//! read_done() is node scan's as well, for the nodes it finds: the node its
//! own, and no failures to record.

use core::mem::offset_of;
use core::ops::{ControlFlow, Deref, Range};
use core::pin::Pin;
use core::ptr;
use core::sync::atomic::Ordering::{Relaxed, Release};
use crate::btree::async_ops::AsyncBtreeOp;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{bkey_val_to_text, BadU64s, BkeyI, BkeySC, POS_MIN, SPOS_MAX, ValidateFlags};
use crate::btree::cache::{btree_id_level_to_text, Bounce, BtreeNodeCacheState, OwnedNode};
use crate::btree::node::sort::{build_aux_trees, SortRuns};
use crate::btree::node::{BtreeNode, BtreeNodeFlags, NodeContents, NodeMeta};
use crate::btree::path::Paths;
use crate::btree::scrub::ReplicaRead;
use crate::btree::trans::BtreeTrans;
use crate::btree::validate::{btree_err_on, btree_node_bkey_val_validate, validate_bset,
    validate_bset_keys, ErrAt, NodeIo, NodeValidate};
use crate::c;
use crate::data::checksum::{csum_err_msg, csum_vstruct, CHACHA_BLOCK_SIZE, NONCE_BTREE};
use crate::data::extents::{ExtentPtrDecoded, ReadFlags};
use crate::data::extents_format::BtreePtrV2;
use crate::data::ptrs::{BkeyVRead, IoFailures};
use crate::debug::{params::{btree_node_merging_disabled, inject_invalid_keys}, trace::events};
use crate::errcode::{blk_status_to_bch_err, status::BLK_STS_REMOVED, BchError, Errcode};
use crate::format::{BtreeNodeFirstEntry, Bkey, Bset, BsetHead, Btree, BtreeFlags, BtreeNodeEntry,
    Bversion, Csum, DataType, Level, Nonce};
use crate::fs::{Dev, Fs};
use crate::init::damage::note_lost_extents;
use crate::init::error::id;
use crate::init::passes::RecoveryPass;
use crate::init::recovery::btree_lost_data;
use crate::locking::{six::{SixHold, SixLockType::SIX_LOCK_write}, MemallocFlags};
use crate::os::bio::{Bio, BioOwner, BioSubmit, BvecMempool};
use crate::os::kernel::{mem_alloc_profiling_enabled, PAGE_SIZE, READ};
use crate::os::time::{Instant, Local};
#[cfg(CONFIG_BCACHEFS_DEBUG)]
use crate::os::kernel::{random_u64, random_u64_below};
use crate::os::module::{Quiesced, ThisModule};
use crate::sb::errors::FsckFlags;
use crate::sb::members::{DevIoRef, DevReadRefKind};
use crate::sb::members_format::MemberErrorType;
use crate::types::{Le32, Le64};
use crate::util::backref::BackRef;
use crate::util::late::{Late, ModuleInit};
use crate::util::log::LogLevel;
use crate::util::rcu_pending::RcuPool;
use crate::util::task::{waiter, CallerQueue, Resumable, Resume, Spawn, TaskPool, TaskSlot};
use crate::util::thin::ThinRef;
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::{cast_plain, cast_plain_mut, from_bytes, from_bytes_mut, plain_bytes_mut, EntryWalk,
    Head, Plain, Unsized, Unvalidated, UnvalidatedWalk, VStruct};
use crate::util::{Msg, Printbuf};
use crate::{fs_fatal_error, prt, ratelimit};
use cstruct_macros::in_place;
use pin_init::{pin_data, pin_init, stack_pin_init};

pub struct ReadInFlightNode {
    node: BackRef<BtreeNode>,
}

impl ReadInFlightNode {
    /// A read of @node, a node in the cache, by @held: its write lock, under
    /// which read_in_flight is set. Whoever locks it after waits on the bit
    /// before touching its contents, and the cache frees no node with it set,
    /// nor exits with one.
    pub fn new(node: &BtreeNode, held: &SixHold<'_>) -> Self {
        assert!(held.ty() == SIX_LOCK_write && ptr::eq(held.lock(), &*node.c.lock),
                "a node's read without its write lock");
        node.flags.set_read_in_flight(true, Relaxed);
        ReadInFlightNode { node: unsafe { BackRef::new(node) } }
    }

    /// new(), for a node the caller owns, write locked, and nothing else can
    /// find or free - while @f runs, which its read can't outlive.
    pub(crate) fn with_owned<R>(node: &mut OwnedNode, f: impl FnOnce(&mut Self) -> R) -> R {
        node.flags.set_read_in_flight(true, Relaxed);
        f(&mut ReadInFlightNode { node: unsafe { BackRef::new(&**node) } })
    }

    pub fn contents(&self) -> &NodeContents {
        unsafe { self.node.contents.protected() }
    }

    pub fn key(&self) -> &BkeyI {
        self.node.key(self.contents())
    }

    pub fn parts(&mut self) -> (&BtreeNode, &mut NodeContents) {
        let b = &*self.node;
        (b, unsafe { b.contents.protected_mut() })
    }
}

impl Deref for ReadInFlightNode {
    type Target = BtreeNode;

    fn deref(&self) -> &BtreeNode {
        &self.node
    }
}

impl Drop for ReadInFlightNode {
    fn drop(&mut self) {
        let b = &*self.node;
        b.flags.set_read_in_flight(false, Release);
        b.flags.wake();
    }
}

#[pin_data]
#[repr(C)]
struct NodeReadBio {
    #[pin]
    bio:    Bio,
    failed: IoFailures,
}
crate::has_bio!(NodeReadBio, bio);

/// The module's, not the filesystem's: a box is freed a grace period after its
/// read, when the filesystem may be gone. A mempool: node reads must make
/// progress under memory pressure.
static NODE_READS: Late<TaskPool<NodeReadBio, NodeReadFut<'static>>, ModuleInit> = ::pin_init::zeroed();
static NODE_READ_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    NODE_READS.init(m, || RcuPool::rcu(1))?;
    Ok(NODE_READ_BVECS.init(m, || BvecMempool::new(1))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    NODE_READ_BVECS.exit(q);
    NODE_READS.exit(q)
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
crate::module_param! {
    pub(crate) static btree_read_corrupt_ratio: u32 = 0;
    perm = 0o644, desc = "";
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
crate::module_param! {
    pub(crate) static btree_read_corrupt_device: i32 = 0;
    perm = 0o644, desc = "";
}

#[cfg(CONFIG_BCACHEFS_DEBUG)]
fn maybe_corrupt(buf: &mut [u8], dev: i32) {
    let (corrupt_dev, ratio) = (btree_read_corrupt_device.get(), btree_read_corrupt_ratio.get());
    if (corrupt_dev == dev || corrupt_dev < 0) && ratio != 0 && random_u64_below(ratio.into()) == 0 {
        let at = random_u64_below((buf.len() / 8) as u64) as usize * 8;
        buf[at..at + 8].copy_from_slice(&random_u64().to_ne_bytes());
    }
}

struct NodeRead<'r> {
    fs:         &'r Fs,
    io:         Pin<&'r mut NodeReadBio>,
    ca:         Option<DevIoRef<DevReadRefKind>>,
    pick:       ExtentPtrDecoded,
    start_time: Instant<Local>,
    /* dropped last: that's the wake, after which the filesystem may go */
    node:       ReadInFlightNode,
}

impl NodeRead<'_> {
    async fn attempt(&mut self, waiter: waiter::Async) -> Result<(), BchError> {
        let fs = self.fs;
        let Some(ca) = &self.ca else { return Err(fs.err(blk_status_to_bch_err(BLK_STS_REMOVED))) };

        self.io.reset(c::req_op_REQ_OP_READ | c::REQ_SYNC | c::REQ_META);
        /* read_done() may have swapped the node's buffer for its sort's */
        let buf = plain_bytes_mut(self.node.parts().1.bufs.data_mut());
        let resume = Resume::queue(&fs.btree.read_complete_wq);
        let status = self.io.remap_read(buf).expect("a node's buffer, into a bio with a bvec for each of its pages")
            .submit(ca.bdev(), self.pick.ptr.offset(), waiter).resume_on(resume).await;
        #[cfg(CONFIG_BCACHEFS_DEBUG)]
        if status.is_ok() {
            maybe_corrupt(buf, self.pick.ptr.dev() as i32);
        }
        ca.account_io_completion(MemberErrorType::read, self.start_time, status.err());
        status.map_err(|e| fs.err(e))
    }

    fn next_replica(&mut self) -> bool {
        let fs = self.fs;
        let k = BkeySC::from(self.node.key());
        let Ok(Some(pick)) = k.pick_read_device(fs, Some(&self.io.failed), 0, ReadFlags::empty()) else {
            return false;
        };
        self.pick = pick;
        self.ca = fs.dev_get_ioref::<DevReadRefKind>(pick.ptr.dev().into());
        true
    }

    async fn read(&mut self, err: &mut Printbuf) -> Result<(), BchError> {
        let waiter = waiter::Async::current().await;
        loop {
            self.start_time = Instant::now();
            let ret = match self.attempt(waiter).await {
                Ok(()) => {
                    let ca = self.ca.as_ref().expect("a read that completed, from a device it had a ref on");
                    read_done(self.fs, ca, &mut self.node, Some(self.io.as_mut().project().failed), err)
                }
                Err(e) => {
                    self.io.as_mut().project().failed.mark(&self.pick, e);
                    Err(e)
                }
            };
            if ret.is_ok() || !self.next_replica() {
                return ret;
            }
        }
    }

    fn report(&self, ret: Result<(), BchError>, err: &Printbuf) {
        let (fs, b) = (self.fs, &*self.node);
        let btree = b.c.btree();

        let mut msg = fs.log().msg();
        prt!(&mut msg, "btree node read error at btree {}\n", b.pos_to_text(fs));
        msg.write_bytes_indented(err.as_bytes());
        self.io.failed.to_text(&mut msg, fs);

        /*
         * only print retry success if we read from a replica with no errors
         */
        if let Err(err) = ret {
            /*
             * Initialize buf.suppress before btree_lost_data(); that will
             * clear it if it did any work (scheduling recovery passes,
             * marking superblock
             */
            msg.ratelimit(&fs.btree.read_errors_hard);

            b.flags.set_read_error(true, Relaxed);
            let _ = btree_lost_data(fs, &mut msg, btree);
            note_lost_extents(fs, btree, self.node.key().into());
            prt!(&mut msg, "error {}\n", err);
        } else if !self.io.failed.is_empty() {
            /* Separate ratelimit states for soft vs. hard errors */
            msg.ratelimit(&fs.btree.read_errors_soft);

            let dev = self.pick.ptr.dev().into();
            let used = self.io.failed.dev(dev).is_some();
            let used_err = |code| self.io.failed.dev_err(dev).is_some_and(|err| err.matches(code));

            if !used {
                prt!(&mut msg, "retry success");
            } else if used_err(Errcode::btree_node_validate_err_csum) {
                prt!(&mut msg, "checksum error, no good replica: read as is, contents unverified");
            } else {
                prt!(&mut msg, "repair success");
            }

            if (!self.io.failed.is_empty() || b.flags.need_rewrite(Relaxed)) &&
               fs.recovery.runner.current_pass.get() != RecoveryPass::scan_for_btree_nodes {
                prt!(&mut msg, " (rewriting node)");
                fs.async_btree_op(b, self.node.contents(), AsyncBtreeOp::Rewrite);
            }

            msg.newline();

            /* the replica we're using lost keys: the btree lost data */
            if used && used_err(Errcode::btree_node_validate_err_keys_lost) {
                let _ = btree_lost_data(fs, &mut msg, btree);
            }
        } else {
            msg.set_suppressed(true);
        }

        msg.set_level(if ret.is_err() { LogLevel::ERR } else { LogLevel::NOTICE });
    }

    fn maybe_merge(&self) {
        let (fs, contents) = (self.fs, self.node.contents());
        if !btree_node_merging_disabled() &&
           (contents.data().min_key != POS_MIN || self.node.key().k.p != SPOS_MAX) &&
           contents.nr.live_u64s < fs.btree.foreground_merge_threshold / 2 {
            /* Ensure very empty btree nodes get merged, in case they're
             * being read but never written to - but with a very low
             * threshold, or __bch2_foreground_maybe_merge() will
             * recursively kick off more merge attempts as it reads sibling
             * nodes:
             */
            fs.async_btree_op(&self.node, contents, AsyncBtreeOp::MergeNoRead);
        }
    }
}

pub(super) struct NodePtr {
    /// 0: a v1 pointer doesn't say
    pub(super) written: usize,
    pub(super) end:     usize,
    pub(super) seq:     Option<u64>,
    range_updated:      bool,
}

impl NodePtr {
    pub(super) fn new(fs: &Fs, k: BkeySC<'_>) -> Self {
        let v2 = k.arm::<BtreePtrV2>();
        let v2 = v2.as_ref().map(|v2| v2.v());
        let written = v2.map_or(0, |v2| v2.sectors_written.get() as usize);
        Self {
            written,
            end:           if written != 0 { written } else { fs.btree_sectors() as usize },
            seq:           v2.map(|v2| v2.seq.get()),
            range_updated: v2.is_some_and(|v2| v2.range_updated()),
        }
    }
}

enum BsetRead {
    End,
    Blacklisted,
    Keys { at: Range<usize>, journal_seq: u64 },
}

const NODE_BYTES: usize = size_of::<Head<BtreeNodeFirstEntry>>();
const FITS: &str = "a bset inside the node, checked against its end";

impl BsetHead {
    pub fn nonce(&self, offset: u32) -> Nonce {
        let seq = self.seq.get();
        Nonce {
            d: [
                Le32::new(offset),
                Le32::new(seq as u32),
                Le32::new((seq >> 32) as u32),
                Le32::new(self.journal_seq.get() as u32 ^ NONCE_BTREE),
            ],
        }
    }
}

pub trait BsetHolder: Unsized + Plain + VStruct {
    const BSET: usize;
    const KEYS: usize = Self::BSET + size_of::<Head<Bset>>();

    fn node(&mut self) -> Option<&mut BtreeNodeFirstEntry<Unvalidated>> {
        None
    }

    fn crypt(&mut self, fs: &Fs, offset: u32) -> Result<(), BchError>;

    fn bset(&self) -> &Bset<Unvalidated>;

    fn bset_mut(&mut self) -> &mut Bset<Unvalidated>;

    fn csum(&self) -> Csum;

    fn set_csum(&mut self, csum: Csum);

    fn checksum(&self, fs: &Fs, offset: u32) -> Csum {
        let i = self.bset();
        csum_vstruct(Some(fs), i.csum_type(), i.nonce(offset), self)
    }

    fn head(bytes: &[u8]) -> &Head<Bset> {
        cast_plain(&bytes[Self::BSET..]).expect("a bset header, in its node's buffer")
    }

    fn head_mut(bytes: &mut [u8]) -> &mut Head<Bset> {
        cast_plain_mut(&mut bytes[Self::BSET..]).expect("a bset header, in its node's buffer")
    }

    /// As its bset's header says, before the bytes are known to hold it: its
    /// keys, and all of it before them.
    fn sectors_of(bytes: &[u8], block_bits: u32) -> usize {
        (Self::KEYS + Self::head(bytes).u64s() * size_of::<u64>()).next_multiple_of(512 << block_bits) >> 9
    }

    fn of(bytes: &[u8]) -> &Self {
        from_bytes(bytes).expect(FITS)
    }

    fn of_mut(bytes: &mut [u8]) -> &mut Self {
        from_bytes_mut(bytes).expect(FITS)
    }
}

impl BsetHolder for BtreeNodeFirstEntry<Unvalidated> {
    const BSET: usize = offset_of!(Head<BtreeNodeFirstEntry>, keys);

    fn node(&mut self) -> Option<&mut BtreeNodeFirstEntry<Unvalidated>> {
        Some(self)
    }

    fn bset(&self) -> &Bset<Unvalidated> {
        &self.keys
    }

    fn bset_mut(&mut self) -> &mut Bset<Unvalidated> {
        &mut self.keys
    }

    fn csum(&self) -> Csum {
        self.csum
    }

    fn set_csum(&mut self, csum: Csum) {
        self.csum = csum;
    }

    fn crypt(&mut self, fs: &Fs, offset: u32) -> Result<(), BchError> {
        let (ty, nonce) = (self.keys.csum_type(), self.keys.nonce(offset));
        let (flags, keys) = (offset_of!(Head<BtreeNodeFirstEntry>, flags), Self::BSET);
        let bytes = self.as_bytes_mut();

        fs.encrypt(ty, nonce, &mut bytes[flags..keys])?;
        let nonce = nonce + ((keys - flags) as u32).next_multiple_of(CHACHA_BLOCK_SIZE);
        fs.encrypt(ty, nonce, &mut bytes[Self::KEYS..])
    }
}

impl BsetHolder for BtreeNodeEntry<Unvalidated> {
    const BSET: usize = offset_of!(Head<BtreeNodeEntry>, keys);

    fn bset(&self) -> &Bset<Unvalidated> {
        &self.keys
    }

    fn bset_mut(&mut self) -> &mut Bset<Unvalidated> {
        &mut self.keys
    }

    fn csum(&self) -> Csum {
        self.csum
    }

    fn set_csum(&mut self, csum: Csum) {
        self.csum = csum;
    }

    fn crypt(&mut self, fs: &Fs, offset: u32) -> Result<(), BchError> {
        let (ty, nonce) = (self.keys.csum_type(), self.keys.nonce(offset));
        fs.encrypt(ty, nonce, &mut self.as_bytes_mut()[Self::KEYS..])
    }
}

pub(crate) fn node_header(buf: &[u8]) -> Head<BtreeNodeFirstEntry> {
    *cast_plain(buf).expect(FITS)
}

fn node_header_to_text(out: &mut Printbuf, bn: &Head<BtreeNodeFirstEntry>) {
    btree_id_level_to_text(out, bn.btree_id(), bn.level() as u32);
    prt!(out, " seq {:x} {}\n", bn.keys.seq.get(), bn.seq());
    prt!(out, "min: {}\n", bn.min_key);
    prt!(out, "max: {}", bn.max_key);
}

fn bset_ondisk_to_text<H: BsetHolder + ?Sized>(out: &mut Printbuf, fs: &Fs, contents: &NodeContents,
                                               bytes: &mut [u8], offset: usize) -> Option<usize> {
    let ty = H::head(bytes).csum_type();
    if !ty.valid(fs) {
        prt!(out, "unknown checksum type at offset {}: {}\n", offset, ty);
        return None;
    }

    let sectors = H::sectors_of(bytes, fs.block_bits());
    let Some(bytes) = bytes.get_mut(..sectors << 9) else {
        prt!(out, "bset at offset {} past the end of the node\n", offset);
        return None;
    };
    let n = H::of_mut(bytes);

    if n.csum() != n.checksum(fs, (offset << 9) as u32) {
        prt!(out, "invalid checksum\n");
        return None;
    }

    let _ = n.crypt(fs, (offset << 9) as u32);

    let i = n.bset_mut();
    prt!(out, "  offset {} version {}, journal seq {}\n", offset, i.version.get(), i.journal_seq.get());

    let mut out = out.indent(2);
    let mut keys = i.start.iter();
    for k in keys.by_ref() {
        let mut u = Bkey::default();
        match k.disassemble(contents, &mut u) {
            Ok(sc) => bkey_val_to_text(&mut out, Some(fs), sc),
            Err(BadU64s) => prt!(out, "bad u64s {}", k.u64s()),
        }
        out.newline();
    }
    if let Some(e) = keys.error() {
        prt!(out, "key at byte {}: {e}\n", keys.offset());
    }

    Some(sectors)
}

#[cold]
pub fn node_ondisk_to_text(out: &mut Printbuf, fs: &Fs, b: &BtreeNode, contents: &NodeContents) {
    let k = BkeySC::from(b.key(contents));

    let dev = match k.pick_read_device(fs, None, 0, ReadFlags::empty()) {
        Ok(Some(pick)) => pick.ptr.dev().into(),
        _ => {
            prt!(out, "error getting device to read from: invalid device\n");
            return;
        }
    };
    let Ok(Some(mut r)) = ReplicaRead::new(fs, k, dev) else {
        prt!(out, "error getting device to read from: not online\n");
        return;
    };

    if let Err(e) = r.bio.submit_wait(r.ca.bdev(), r.sector).map_err(BchError::from) {
        prt!(out, "IO error reading btree node: {e}\n");
        return;
    }

    let buf = r.bio.as_mut().get_mut().buf_mut();
    let node_seq = node_header(buf).keys.seq;
    let mut offset = 0;

    while offset < fs.btree_sectors() as usize {
        let bytes = &mut buf[offset << 9..];
        let sectors = if offset == 0 {
            bset_ondisk_to_text::<BtreeNodeFirstEntry<Unvalidated>>(out, fs, contents, bytes, offset)
        } else if BtreeNodeEntry::<Unvalidated>::head(bytes).seq != node_seq {
            break;
        } else {
            bset_ondisk_to_text::<BtreeNodeEntry<Unvalidated>>(out, fs, contents, bytes, offset)
        };
        let Some(sectors) = sectors else { return };

        offset += sectors;
    }
}

/*
 * When btree topology repair changes the start or end of a node, that might
 * mean we have to drop keys that are no longer inside the node:
 */
#[cold]
pub fn drop_keys_outside_node(b: &BtreeNode, contents: &mut NodeContents) {
    let (min_key, max_key) = (contents.data().min_key.into(), contents.data().max_key.into());

    for set in 0..contents.sets().len() {
        b.set_mut(contents, set).drop_keys_outside(min_key, max_key);
    }

    /*
     * Always rebuild search trees: eytzinger search tree nodes directly
     * depend on the values of min/max key:
     */
    contents.set_no_aux_tree(0);
    build_aux_trees(b, contents);
    contents.nr = b.keys(contents).btree_node_count_keys();

    let _ = b.for_each_key(contents, |k| {
        assert!(k.k.p >= min_key, "key {} before its node's min {min_key}", k.k.p);
        assert!(k.k.p <= max_key, "key {} past its node's max {max_key}", k.k.p);
        ControlFlow::Continue(())
    });
}

#[inline(never)]
fn read_bset<H: BsetHolder + ?Sized>(v: &mut NodeValidate<'_>, contents: &mut NodeMeta, p: &NodePtr,
                                     buf: &mut [u8]) -> Result<BsetRead, BchError>
{
    let (fs, b) = (v.fs, v.b);
    let written = b.written.get() as usize;
    let first = written == 0;
    let offset = written << 9;
    let header = node_header(buf);
    let node_seq = header.keys.seq;
    let bytes = &mut buf[offset..];
    let i = *H::head(bytes);

    if !first && i.seq != node_seq {
        return Ok(BsetRead::End);
    }

    let ty = i.csum_type();
    let good_csum_type = ty.valid(fs);

    btree_err_on!(v, !good_csum_type,
                  if ty.is_encryption() { FsckFlags::empty() } else { FsckFlags::CAN_FIX },
                  ErrAt::bset(&i),
                  id::bset_unknown_csum,
                  "unknown checksum type {}", i.csum_type())?;

    let sectors = H::sectors_of(bytes, fs.block_bits());

    if btree_err_on!(v, written + sectors > p.end,
                     FsckFlags::CAN_FIX,
                     ErrAt::bset(&i),
                     id::bset_past_end_of_btree_node,
                     "bset past end of btree node (offset {} len {} but written {})",
                     written, sectors, p.end)? {
        H::head_mut(bytes).set_u64s(0);
        v.keys_lost();
    }

    let mut n = H::of_mut(bytes);

    if good_csum_type {
        let (stored, csum) = (n.csum(), n.checksum(fs, offset as u32));
        let csum_bad = stored != csum;
        if csum_bad {
            v.csum_bad();
        }

        btree_err_on!(v, csum_bad,
                      FsckFlags::CAN_FIX,
                      ErrAt::bset(n.bset()),
                      id::bset_bad_csum,
                      "{}", Msg(|out: &mut Printbuf| csum_err_msg(out, ty, stored, csum)))?;

        if let Err(err) = n.crypt(fs, offset as u32) {
            fs_fatal_error!(fs, "decrypting btree node: {}", err);
            return Err(err);
        }
    }

    if let Some(bn) = n.node() {
        let bn: &Head<BtreeNodeFirstEntry> = bn;

        match p.seq {
            Some(seq) => btree_err_on!(v, bn.keys.seq.get() != seq,
                                       FsckFlags::empty(),
                                       ErrAt::NODE,
                                       id::btree_node_bad_seq,
                                       "got wrong btree node: got\n{}",
                                       Msg(|out: &mut Printbuf| node_header_to_text(&mut out.indent(2), bn)))?,
            None      => btree_err_on!(v, bn.keys.seq.get() == 0,
                                       FsckFlags::empty(),
                                       ErrAt::NODE,
                                       id::btree_node_bad_seq,
                                       "bad btree header: seq 0\n{}",
                                       Msg(|out: &mut Printbuf| node_header_to_text(out, bn)))?,
        };

        btree_err_on!(v, b.c.level.get() == 0 &&
                         b.c.btree().flags().contains(BtreeFlags::extents) &&
                         !bn.new_extent_overwrite(),
                      FsckFlags::empty(),
                      ErrAt::NODE,
                      id::btree_node_unsupported_version,
                      "btree node does not have NEW_EXTENT_OVERWRITE set")?;
    }

    /*
     * The bset code addresses keys by u16 offsets from b->data, and a
     * 512k node's end is one past the last: no bset may end there
     */
    let keys_at = (offset + H::KEYS) / 8;

    if btree_err_on!(v, keys_at + n.bset().u64s() == u16::MAX as usize + 1,
                     FsckFlags::CAN_FIX,
                     ErrAt::bset(n.bset()),
                     id::bset_past_end_of_btree_node,
                     "bset ends at the end of the btree node, u64 {}: past the last u16 offset",
                     u16::MAX as u32 + 1)? {
        n.bset_mut().truncate(0);
        n = H::of_mut(bytes);
        v.keys_lost();
    }

    validate_bset(v, contents, n, written as u32)?;

    if let Some(bn) = n.node() {
        contents.set_format(bn.format);
    }

    /* the first bset's header, as validate_bset() left it; the rest, the first's */
    let range = n.node().map_or(header.min_key.into()..=header.max_key.into(), |bn| bn.min_key.into()..=bn.max_key.into());
    validate_bset_keys(v, contents, range, n.bset_mut(), H::KEYS)?;

    let i = n.bset_mut();
    i.set_big_endian(cfg!(target_endian = "big"));

    let seq = i.journal_seq.get();
    let blacklisted = fs.journal_seq_is_blacklisted(seq, true);

    btree_err_on!(v, blacklisted && first,
                  FsckFlags::CAN_FIX,
                  ErrAt::bset(i),
                  id::first_bset_blacklisted_journal_seq,
                  "first btree node bset has blacklisted journal seq ({})",
                  seq)?;

    btree_err_on!(v, blacklisted && p.written != 0,
                  FsckFlags::CAN_FIX,
                  ErrAt::bset(i),
                  id::bset_blacklisted_journal_seq,
                  "found blacklisted bset (journal seq {}) in btree node at offset {}-{}/{}",
                  seq, written, written + sectors, p.written)?;

    b.written.set((written + sectors).min(fs.btree_sectors() as usize) as u16);

    if blacklisted && !first {
        return Ok(BsetRead::Blacklisted);
    }

    Ok(BsetRead::Keys { at: keys_at..keys_at + i.u64s(), journal_seq: seq })
}

fn read_done_end(v: &mut NodeValidate<'_>, p: &NodePtr, buf: &[u8]) -> Result<(), BchError> {
    let (fs, b) = (v.fs, v.b);

    if p.written != 0 {
        if btree_err_on!(v, (b.written.get() as usize) < p.written,
                         FsckFlags::CAN_FIX,
                         ErrAt::NODE,
                         id::btree_node_data_missing,
                         "btree node data missing: expected {} sectors, found {}",
                         p.written, b.written.get())? {
            v.keys_lost();
        }
    } else {
        let data_seq = node_header(buf).keys.seq;
        let mut bne = (b.written.get() as usize) << 9;

        while bne < b.buf_bytes() {
            let e = *cast_plain::<Head<BtreeNodeEntry>>(&buf[bne..]).expect(FITS);

            if btree_err_on!(v, e.keys.seq == data_seq &&
                                !fs.journal_seq_is_blacklisted(e.keys.journal_seq.get(), true),
                             FsckFlags::CAN_FIX,
                             ErrAt::NODE,
                             id::btree_node_bset_after_end,
                             "found bset signature after last bset")? {
                v.keys_lost();
            }
            bne += fs.block_bytes() as usize;
        }
    }

    Ok(())
}

fn sort_bsets(fs: &Fs, b: &BtreeNode, contents: &mut NodeContents, runs: &mut SortRuns<'_>, journal_seq: u64) {
    let mut sorted = Bounce::new(fs, b.buf_bytes());

    let (u64s, nr) = runs.key_sort_fix_overlapping(&b.keys(contents), &mut sorted.u64s()[NODE_BYTES / 8..]);
    contents.nr = nr;
    sorted.u64s()[NODE_BYTES / 8 + nr.live_u64s as usize..].fill(0);

    contents.data_mut().keys.set_u64s(u64s);
    *cast_plain_mut::<Head<BtreeNodeFirstEntry>>(sorted.as_bytes_mut()).expect(FITS) = **contents.data();

    if !mem_alloc_profiling_enabled() {
        sorted.swap(b, contents);
    } else {
        let end = NODE_BYTES / 8 + u64s;
        contents.bufs.data_mut()[..end].copy_from_slice(&sorted.u64s()[..end]);
    }

    contents.clear_sets();
    b.flags.set_nr_written_bsets(1, Relaxed);
    let set = contents.push_set((offset_of!(Head<BtreeNodeFirstEntry>, keys) / 8) as u16);
    contents.set_bset_end(set);

    let i = &mut contents.data_mut().keys;
    i.journal_seq = Le64::new(journal_seq);
    let bset_u64s = i.u64s();

    assert!(contents.nr.live_u64s as usize == bset_u64s,
            "btree node read: {} live u64s sorted, its bset {}", contents.nr.live_u64s, bset_u64s);
}

fn validate_vals(v: &mut NodeValidate<'_>, contents: &mut NodeContents) -> Result<(), BchError> {
    let (fs, b) = (v.fs, v.b);
    let NodeContents { meta, bufs } = contents;
    let n = BtreeNodeFirstEntry::<Unvalidated>::from_bytes_mut(plain_bytes_mut(bufs.data_mut())).expect(FITS);
    let mut i = n.bset_mut();
    let mut at = 0;

    while at < i.u64s() * 8 {
        let drop_key = {
            let mut tmp = Bkey::default();
            let u = i.disassemble(meta, at, &mut tmp).expect("a key, its u64s checked as its bset was read");

            match btree_node_bkey_val_validate(fs, b, u, ValidateFlags::empty()) {
                Err(err) if err == BchError::from(Errcode::fsck_delete_bkey) => true,
                _ if inject_invalid_keys() && u.k.bversion == Bversion::MAX => true,
                Err(err) => {
                    v.replica_failed();
                    return Err(err);
                }
                Ok(()) => false,
            }
        };
        let k = i.start.at_mut(at).expect("a key, its u64s checked as its bset was read");

        if drop_key {
            meta.nr.account_key_drop(0, ThinRef::from(&*k));

            let bytes = k.bytes();
            i = i.remove(at, bytes);
            b.flags.set_need_rewrite(true, Relaxed);
            b.flags.set_need_rewrite_error(true, Relaxed);
            v.keys_lost();
            continue;
        }

        if let Some(p) = k.arm_mut::<BtreePtrV2>(meta) {
            p.mem_ptr.set(0);
        }

        at += k.bytes();
    }

    contents.set_bset_end(0);
    Ok(())
}

fn node_read_done(v: &mut NodeValidate<'_>, contents: &mut NodeContents) -> Result<(), BchError> {
    let (fs, b) = (v.fs, v.b);
    let p = NodePtr::new(fs, b.key(contents).into());

    /* We might get called multiple times on read retry: */
    b.written.set(0);

    let mut runs = SortRuns::new(fs);
    let NodeContents { meta, bufs } = contents;
    let buf = plain_bytes_mut(bufs.data_mut());

    let magic = node_header(buf).magic.get();
    btree_err_on!(v, magic != fs.bset_magic(),
                  FsckFlags::empty(),
                  ErrAt::NODE,
                  id::btree_node_bad_magic,
                  "bad magic: want {:x}, got {:x}",
                  fs.bset_magic(), magic)?;

    let mut max_journal_seq = 0;
    while (b.written.get() as usize) < p.end {
        let read = if b.written.get() == 0 {
            read_bset::<BtreeNodeFirstEntry<Unvalidated>>(v, meta, &p, buf)?
        } else {
            read_bset::<BtreeNodeEntry<Unvalidated>>(v, meta, &p, buf)?
        };
        match read {
            BsetRead::End                      => break,
            BsetRead::Blacklisted              => {}
            BsetRead::Keys { at, journal_seq } => {
                runs.add(at);
                max_journal_seq = max_journal_seq.max(journal_seq);
            }
        }
    }

    read_done_end(v, &p, buf)?;
    sort_bsets(fs, b, contents, &mut runs, max_journal_seq);
    validate_vals(v, contents)?;

    build_aux_trees(b, contents);

    b.reset_sib_u64s(contents);

    if p.range_updated {
        drop_keys_outside_node(b, contents);
    }

    if p.written == 0 {
        b.flags.set_need_rewrite(true, Relaxed);
        b.flags.set_need_rewrite_ptr_written_zero(true, Relaxed);
    }

    Ok(())
}

pub fn read_done(fs: &Fs, ca: &Dev, node: &mut ReadInFlightNode, failed: Option<&mut IoFailures>,
                 err_msg: &mut Printbuf) -> Result<(), BchError> {
    let (b, contents) = node.parts();
    fs.time(TimeStat::btree_node_read_done)
        .time(|| node_read_done(&mut NodeValidate { fs, b, io: NodeIo::Read { ca, failed, err_msg } }, contents))
}

#[in_place(NodeReadFut, Start)]
async fn read_task<'h>(home: Pin<&'h mut NodeReadBio>, fs: &'h BackRef<Fs>, node: ReadInFlightNode,
                       pick: ExtentPtrDecoded, ca: Option<DevIoRef<DevReadRefKind>>) {
    let fs = &**fs;
    let mut r = NodeRead {
        fs,
        io: home,
        ca,
        pick,
        start_time: Instant::now(),
        node,
    };

    let mut err = Printbuf::new();
    let ret = r.read(&mut err).await;
    r.report(ret, &err);

    fs.time(TimeStat::btree_node_read).update(r.start_time);
    if ret.is_ok() {
        r.maybe_merge();
    }
}

#[cold]
#[inline(never)]
fn read_no_device(fs: &Fs, node: ReadInFlightNode) {
    let b = &*node;
    let btree = b.c.btree();
    let mut msg = ratelimit!(fs.log()).msg();

    prt!(&mut msg, "btree node read error: no device to read from\n at {}\n", b.pos_to_text(fs));
    let _ = btree_lost_data(fs, &mut msg, btree);
    note_lost_extents(fs, btree, node.key().into());

    if fs.recovery.runner.passes_complete.get().has(RecoveryPass::check_topology) {
        fs.emergency_read_only(&mut msg);
    }

    b.flags.set_read_error(true, Relaxed);
    drop(node);
}

pub fn node_read(trans: &BtreeTrans<'_>, node: ReadInFlightNode, sync: bool) {
    let fs = trans.fs();
    /* for a sync read's wait, after the read has the node */
    let b = unsafe { BackRef::new(&*node) };

    fs.event_inc_trace(events::btree_node_read, |out| prt!(out, "{}", b.pos_to_text(fs)));

    let Ok(Some(pick)) = BkeySC::from(node.key()).pick_read_device(fs, None, 0, ReadFlags::empty()) else {
        return read_no_device(fs, node);
    };

    let ca = fs.dev_get_ioref::<DevReadRefKind>(pick.ptr.dev().into());
    let bytes = b.buf_bytes();

    if let Some(ca) = &ca {
        ca.io_done_add(READ, DataType::btree, (bytes >> 9) as u64);

        /*
         * Callers drop btree locks before reading a node but not srcu
         * (bch2_trans_unlock(), not unlock_long()), so the read happens
         * under the srcu read lock and submit_bio() can block for an
         * unbounded time on a congested device. Flag it so
         * bch2_trans_unlock_long() doesn't report legitimate IO as a
         * stuck codepath; cleared on the next relock/trans_begin().
         */
        trans.set_srcu_io_submitted(true);
    }

    let slot = {
        let _noio = MemallocFlags::noio();
        /*
         * Not buf_nr_bvecs(): a retry maps the bio onto the buffer read_done()
         * swapped in, which may be vmalloc where this one is direct mapped
         */
        TaskSlot::exclusive_bio_in(&*NODE_READS, &NODE_READ_BVECS, bytes.div_ceil(PAGE_SIZE) as u16,
                                   c::req_op_REQ_OP_READ | c::REQ_SYNC | c::REQ_META,
                                   |bio| pin_init!(NodeReadBio {
                                       bio <- bio.init::<BchError, _>(),
                                       failed <- pin_init::init_zeroed(),
                                   }? BchError))
    }.expect("a node read's box: its pool waits for an element");

    let fs_ref = unsafe { BackRef::new(fs) };
    if sync {
        stack_pin_init!(let runq = CallerQueue::init());
        slot.start_held(fs_ref, |_| Spawn::Leased(runq.lend()), fs.tasks(), Start(node, pick, ca));
    } else {
        let inline = ca.is_some();
        slot.start_held(fs_ref, |fs| if inline { Spawn::Inline } else { Spawn::Queue(&fs.btree.read_complete_wq) },
                        fs.tasks(), Start(node, pick, ca));
    }
}

impl Fs {
    pub fn btree_root_read(&self, id: Btree, k: &BkeyI, level: Level) -> Result<(), BchError> {
        let trans = crate::btree_trans!(self);

        trans.btree_cache_cannibalize_lock();

        let b = trans.btree_node_mem_alloc(&mut trans.paths(), level != Level::LEAF);
        trans.btree_cache_cannibalize_unlock();

        let mut n = b.unwrap_or_else(|e| panic!("allocating a btree root's node: {e}"));
        n.locked().set_key(k);
        n.set_id(id, level);
        let (b, held) = n.hash(self, BtreeNodeCacheState::CLEAN)
            .unwrap_or_else(|e| panic!("hashing a btree root's node: {e}")).into_held(self);

        let read = ReadInFlightNode::new(b, &held);

        /* we can't pass the trans to read_done() for fsck errors, so it must be unlocked */
        trans.unlock();
        node_read(&trans, read, true);

        let ret = if b.flags.read_error(Relaxed) {
            let _ = self.btree_node_transition_state(None, b, BtreeNodeCacheState::FREEABLE);
            Err(self.err(Errcode::btree_node_read_error))
        } else {
            self.btree_set_root_for_read(b);
            Ok(())
        };

        drop(held);
        ret
    }
}

pub fn btree_node_wait_on_read(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, b: &BtreeNode) {
    trans.start_queued_writes();
    trans.wait_on_node_flag(paths, b, BtreeNodeFlags::read_in_flight);
}

pub fn btree_node_wait_on_write(trans: &BtreeTrans<'_>, paths: &mut Paths<'_>, b: &BtreeNode) {
    trans.start_queued_writes();
    trans.wait_on_node_flag(paths, b, BtreeNodeFlags::write_in_flight);
}
