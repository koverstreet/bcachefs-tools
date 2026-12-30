// SPDX-License-Identifier: GPL-2.0

//! Scrub: a node's replica read back on its own, checked against its key, and
//! the node rewritten from another if it's bad. The journal's scrub and
//! check_data read replicas this way too.

use core::sync::atomic::Ordering::Relaxed;
use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{AnyVal, BkeySC};
use crate::btree::bkey_buf::BtreeKeyBuf;
use crate::os::kernel::READ;
use crate::btree::cache::{btree_pos_to_text, btree_ptr_hash_val, Bounce};
use crate::btree::iter::{BtreeIter, BtreeIterFlags, BtreeNodeIter, CommitFlags, TransAttempt};
use crate::btree::read::{BsetHolder, NodePtr};
use crate::c;
use crate::util::errno::Errno;
use crate::data::checksum::csum_err_msg;
use crate::data::extents::ReadFlags;
use crate::data::extents_format::BtreePtrV2;
use crate::data::inline_data::{Inline, InlineDataRef};
use crate::data::moving::Moving;
use crate::data::ptrs::{BkeyVPtrs, BkeyVRead, PtrBits, Ptrs};
use crate::data::update::dev_ptr_bit;
use crate::data_structures::array_vec::ArrayVec;
use crate::bcachefs_ioctl::ScrubCounter;
use crate::errcode::{BchError, Errcode};
use crate::format::{BtreeNodeFirstEntry, BKEY_PTRS_MAX, BTREE_MAX_DEPTH, Btree, BtreeNodeEntry};
use crate::fs::{Dev, Fs, WriteRef};
use crate::os::{bio::{Bio, BioBox, BioSubmit, Buffer}, workqueue::Queue};
use crate::prt;
use crate::sb::members::{DevIoRef, DevReadRefKind};
use crate::util::task::{waiter, Resumable, Resume, Spawn};
use crate::util::vstructs::{cast_plain, Head, Unvalidated};
use sum_refinements::SumRefinement;
use crate::util::{refcount::TryRefcount, Printbuf};

fn replica_bset<H: BsetHolder + ?Sized>(fs: &Fs, buf: &[u8], written: usize, end: usize,
                                        err: &mut Printbuf) -> Option<usize> {
    let offset = written << 9;
    let sectors = H::sectors_of(&buf[offset..], fs.block_bits());

    if written + sectors > end {
        prt!(err, "bset past end of btree node (offset {written} len {sectors} but written {end})");
        return None;
    }

    let n = H::of(&buf[offset..(written + sectors) << 9]);
    let ty = n.bset().csum_type();
    if ty.valid(fs) {
        let (stored, csum) = (n.csum(), n.checksum(fs, offset as u32));
        if stored != csum {
            csum_err_msg(err, ty, stored, csum);
            return None;
        }
    }

    Some(sectors)
}

pub fn node_replica_good(fs: &Fs, k: BkeySC<'_>, buf: &[u8], err: &mut Printbuf) -> bool {
    let p = NodePtr::new(fs, k);
    // A corrupt key's sectors_written can't take the walk past the buffer
    let end = p.end.min(buf.len() >> 9);

    let bn = cast_plain::<Head<BtreeNodeFirstEntry>>(buf).expect("a btree node's worth of buffer");
    if bn.magic.get() != fs.bset_magic() {
        prt!(err, "bad magic: want {:x}, got {:x}", fs.bset_magic(), bn.magic.get());
        return false;
    }

    if let Some(seq) = p.seq.filter(|&seq| bn.keys.seq.get() != seq) {
        prt!(err, "wrong btree node: seq {:x}, want {seq:x}", bn.keys.seq.get());
        return false;
    }

    let mut written = 0;
    while written < end {
        let sectors = if written == 0 {
            replica_bset::<BtreeNodeFirstEntry<Unvalidated>>(fs, buf, written, end, err)
        } else if BtreeNodeEntry::<Unvalidated>::head(&buf[written << 9..]).seq != bn.keys.seq {
            break;
        } else {
            replica_bset::<BtreeNodeEntry<Unvalidated>>(fs, buf, written, end, err)
        };
        let Some(sectors) = sectors else { return false };

        written += sectors;
    }

    if p.written != 0 && written < p.written {
        prt!(err, "btree node data missing: expected {} sectors, found {written}", p.written);
        return false;
    }

    true
}

pub type Replicas<T> = ArrayVec<T, { BKEY_PTRS_MAX as usize }>;

pub struct ReplicaRead<'f> {
    fs:                &'f Fs,
    pub(super) ca:     DevIoRef<DevReadRefKind>,
    pub(super) sector: u64,
    pub(super) bio:    BioBox<Bio<Buffer<Bounce<'f>>>>,
    pub ptr_bit:       PtrBits,
}

impl<'f> ReplicaRead<'f> {
    pub fn new(fs: &'f Fs, k: BkeySC<'_>, dev: u32) -> Result<Option<Self>, BchError> {
        let pick = k.pick_read_device(fs, None, dev, ReadFlags::hard_require_read_device)?;
        let Some(pick) = pick else { return Ok(None) };
        let ptr_bit = dev_ptr_bit(fs, k, pick.ptr.dev().into());

        let ca = fs.dev_get_ioref::<DevReadRefKind>(pick.ptr.dev().into())
            .ok_or_else(|| fs.err(Errcode::device_offline))?;

        let bytes = fs.opts.btree_node_size.get() as usize;
        let buf = Bounce::new(fs, bytes);
        let bio = BioBox::<Bio<Buffer<_>>>::new::<BchError, _>(
            Buffer::nr_vecs(&buf), c::req_op_REQ_OP_READ, |b| b.init_from(|bio| Ok(Buffer::fill(bio, buf))))?;

        Ok(Some(Self { fs, ca, sector: pick.ptr.offset(), bio, ptr_bit }))
    }

    pub fn good(&self, read: Result<(), BchError>, key: &BtreeKeyBuf, action: &str) -> bool {
        let (fs, k) = (self.fs, key.key());
        let mut err = Printbuf::new();
        let good = match read {
            Ok(()) => node_replica_good(fs, k, self.bio.buf(), &mut err),
            Err(e) => {
                prt!(&mut err, "read error: {e}");
                false
            }
        };

        if !good {
            let ca: &Dev = &self.ca;
            let mut msg = Printbuf::new();
            prt!(&mut msg, "btree node scrub: bad replica on {ca}{action}:\n");
            btree_pos_to_text(&mut msg, fs, key.btree, key.level, k);
            prt!(&mut msg, "\n{}", err.as_str());
            crate::ratelimit!(fs.log()).err(crate::message!("{}", msg.as_str()));
        }
        good
    }
}

/// All submitted before any is awaited: awaiting each in turn would read them
/// one at a time.
pub async fn read_replicas(reads: &mut [ReplicaRead<'_>], q: &Queue) -> Replicas<Result<(), BchError>> {
    let waiter = waiter::Async::current().await;
    let mut submitted = Replicas::new();
    for r in reads.iter_mut() {
        submitted.push(r.bio.submit(r.ca.bdev(), r.sector, waiter));
    }

    let mut ret = Replicas::new();
    for s in submitted {
        ret.push(s.resume_on(Resume::queue(q)).await.map_err(|e| e.into()));
    }
    ret
}

/// A node rewritten from a bset that failed its checksum gets good checksums
/// over whatever its keys held, on every replica: so the inline data is
/// checked against its own checksums, and what fails is lost.
fn inline_data_bad(fs: &Fs, key: &BtreeKeyBuf) -> u64 {
    let k = key.key();
    let Some(min_key) = k.arm::<BtreePtrV2>().map(|v2| v2.v().min_key) else { return 0 };

    let trans = crate::btree_trans!(fs);
    let (mut bad, mut seen) = (0u64, None);
    let ret = BtreeIter::new(&trans, key.btree, min_key.into(), BtreeIterFlags::ALL_SNAPSHOTS)
        .for_each_max(&trans, k.k.p.into(), |_, _, k| {
            // a restart runs a key again
            if seen >= Some(k.k.p) {
                return Ok(());
            }
            seen = Some(k.k.p);

            let Some(Err(e)) = InlineDataRef::of(k).map(|d| d.verify()) else { return Ok(()) };
            bad += u64::from(k.k.size);

            let mut msg = Printbuf::new();
            prt!(&mut msg, "btree node scrub: inline data doesn't match its checksum, and there's no \
                            other copy of it:\n  ");
            e.to_text(&mut msg);
            prt!(&mut msg, "\n  {}", k.to_text(fs));
            crate::ratelimit!(fs.log()).err(crate::message!("{}", msg.as_str()));
            Ok(())
        });
    if let Err(e) = ret {
        crate::ratelimit!(fs.log()).err(crate::message!(
            "btree node scrub: checking inline data: {}", e));
    }
    bad
}

/// Whether @key's node, if it's in the cache, was read from a replica that
/// checked out - not with its damage worked around. None if it isn't cached.
fn cached_node_verified(t: &TransAttempt<'_>, key: &BtreeKeyBuf) -> Result<Option<bool>, BchError> {
    let k = key.key();
    let mut iter = BtreeNodeIter::new(t, key.btree, k.k.p.into(), BTREE_MAX_DEPTH, key.level - 1,
                                      BtreeIterFlags::NOFILL);
    match iter.peek(t) {
        Ok(Some(l)) if btree_ptr_hash_val(l.key()) == btree_ptr_hash_val(k) =>
            Ok(Some(!l.node().flags.need_rewrite_error(Relaxed))),
        Ok(_) => Ok(None),
        Err(e) if e.matches(Errcode::no_btree_node_nofill) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether a replica of @key's node on a device other than @dev checks out.
async fn other_replica_good(fs: &Fs, key: &BtreeKeyBuf, dev: u32) -> bool {
    let mut reads = Replicas::new();
    if let Some(kp) = key.key().arm::<Ptrs>() {
        for d in kp.ptrs(fs).map(|p| u32::from(p.dev())).filter(|&d| d != dev) {
            if let Ok(Some(r)) = ReplicaRead::new(fs, key.key(), d) {
                reads.push(r);
            }
        }
    }
    let read = read_replicas(&mut reads, &fs.btree.read_complete_wq).await;
    reads.iter().zip(read).any(|(r, read)| r.good(read, key, ""))
}

async fn rewrite_if_bad(fs: &Fs, key: BtreeKeyBuf, dev: u32) -> Option<(ScrubCounter, u64)> {
    let mut r = match ReplicaRead::new(fs, key.key(), dev) {
        Ok(Some(r)) => r,
        Ok(None) => return None,
        Err(e) => {
            crate::ratelimit!(fs.log()).err(crate::message!(
                "btree node scrub: reading replica on dev {dev}: {}", e));
            return None;
        }
    };
    let read = read_replicas(core::slice::from_mut(&mut r), &fs.btree.read_complete_wq).await[0];
    let good = r.good(read, &key, ", rewriting node");
    drop(r);

    // a bad node's inline data is the node's: rewritten with it, and counted as it
    if good {
        let inline = key.level == 1 && key.btree.key_types().into_bits() & <Inline as SumRefinement<AnyVal>>::TAGS != 0;
        let bad = if inline { inline_data_bad(fs, &key) } else { 0 };
        return (bad != 0).then_some((ScrubCounter::inline_data_lost, bad));
    }

    // decided before the rewrite: a read that finds the node damaged rewrites
    // it too, and may get there first
    let cached = crate::btree_trans!(fs).lockrestart_do(|t| cached_node_verified(t, &key));
    let good_copy = match cached {
        Ok(Some(verified)) => verified,
        _                  => other_replica_good(fs, &key, dev).await,
    };

    let trans = crate::btree_trans!(fs);
    let ret = trans.commit_do(None, CommitFlags::empty(), |t| {
        t.btree_node_rewrite_key(key.btree, key.level - 1, key.key(), CommitFlags::empty())
    });

    if let Some(e) = ret.err().filter(|e| !e.matches(Errno::ENOENT) && !e.matches(Errno::EROFS)) {
        crate::ratelimit!(fs.log()).err(crate::message!(
            "btree node scrub: error rewriting node: {}", e));
    }

    let c = match ret {
        _ if !good_copy                     => ScrubCounter::btree_node_unverified,
        Ok(())                              => ScrubCounter::btree_node_repaired,
        // the node was rewritten since, its bad replica with it
        Err(e) if e.matches(Errno::ENOENT)  => return None,
        Err(_)                              => ScrubCounter::btree_node_rewrite_failed,
    };
    Some((c, fs.btree_sectors().into()))
}

pub fn btree_node_scrub(m: &Moving<'_>, btree: Btree, level: u32, k: BkeySC<'_>, dev: u32)
    -> Result<(), BchError>
{
    // A v1 pointer carries nothing to check a replica against
    if !k.is::<BtreePtrV2>() {
        return Ok(());
    }

    let fs = m.trans().fs();
    let write = fs.writes.tryget().ok_or_else(|| fs.err(Errcode::erofs_no_writes_btree_node_scrub))?;
    let key = BtreeKeyBuf::new(btree, level, k);
    let io = m.io_start(READ, fs.btree_sectors());

    Ok(write.spawn(|fs| Spawn::Queue(&fs.btree.read_complete_wq), async move |w: &WriteRef| {
        if let Some((c, sectors)) = rewrite_if_bad(w, key, dev).await {
            io.stats().scrub_found(c, sectors);
        }
    })?)
}
