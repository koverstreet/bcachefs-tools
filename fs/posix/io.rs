// SPDX-License-Identifier: GPL-2.0

//! The data path's shared half, in both builds: i_blocks and the quota it's
//! charged to - reserved before a write, what it allocated accounted after -
//! fsync's journal flush, and a write whose data is in hand, not the VFS's
//! pages: write_buf(), at a block boundary, raising i_size no further than
//! its buffer reaches. read_and_wait() and write_and_wait() run a buffer's IO
//! as a task and wait for it: FUSE's, and the tools'. And truncate's btree
//! half, truncate_extents(): block granular, zeroing the rest of the last
//! block the caller's, and the sectors it frees given back to i_blocks and
//! the quota.

use core::ops::{Deref, DerefMut};
use core::sync::atomic::Ordering;

use crate::alloc::{capacity::{DiskReservation, ReservationFlags}, write_point::WritePointSpecifier};
use crate::btree::bkey::pos;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, TransAttempt};
use crate::c;
use crate::data::{extents::ReadFlags, io_misc, read::{self, Rbio}};
use crate::data::write::{self, WriteArgs, WriteData, WriteFlags as w, WriteFor, Written};
use crate::errcode::{BchError, Errcode};
use crate::init::error::{count_fsck_err, id};
use crate::fs::{Fs, WriteRef};
use crate::os::bio::{BioBox, BioSubmit, Buffer, IoBuf, MapBuf, MappedBuf};
use crate::os::kernel::current_id;
use crate::os::workqueue::Queue;
use crate::posix::{inode, inode::InodeUnpacked, inode_opts};
use crate::posix::inode_info::{InodeInfo, InodeInfoFlag, InodeQuota, QuotaRes, Vfs};
use crate::posix::quota::{self, QuotaAcctMode, QuotaWarnings};
use crate::snapshots::subvolume::SubvolInum;
use crate::util::refcount::TryRefcount;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, Join, Resume, WaitSync};
use crate::{fsck_err_on, prt};

/// i_blocks gone below 0 - @blocks, less @sectors - and clamped there.
#[must_use = "an underflow is logged, once ei_quota is unlocked"]
pub(crate) struct IBlocksUnderflow {
    blocks:  u64,
    sectors: i64,
}

/// i_blocks and quota reservations, under ei_quota_lock: the _locked() forms
/// take it as @q. A spinlock - a folio's dirtying charges the quota, and
/// mustn't sleep - so what's found under it that would is done after: quota
/// warnings by a QuotaWarnings made first, an underflow's log by the caller.
impl InodeInfo {
    /// i_blocks changed by @sectors, and the quota charged - from @quota_res
    /// for an allocation it reserved.
    pub(crate) fn i_sectors_acct_locked(&self, q: &mut InodeQuota, quota_res: Option<&mut QuotaRes>,
                                        mut sectors: i64, w: &mut QuotaWarnings<'_>)
        -> Option<IBlocksUnderflow>
    {
        let blocks = q.ei_blocks;
        let underflow = ((blocks as i64) + sectors < 0).then(|| {
            let u = IBlocksUnderflow { blocks, sectors };
            sectors = -(blocks as i64);
            u
        });

        q.ei_blocks = blocks.wrapping_add_signed(sectors);
        self.v.set_blocks(q.ei_blocks);

        if !cfg!(CONFIG_BCACHEFS_QUOTA) || self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
            return underflow;
        }

        match quota_res {
            Some(res) if sectors > 0 => {
                let sectors = sectors as u64;
                assert!(sectors <= res.sectors && sectors <= q.ei_quota_reserved,
                        "i_sectors_acct: {sectors} sectors from a quota reservation of {}, {} reserved",
                        res.sectors, q.ei_quota_reserved);

                res.sectors -= sectors;
                q.ei_quota_reserved -= sectors;
            }
            _ => {
                let _ = quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, sectors,
                                    QuotaAcctMode::WARN, w);
            }
        }
        underflow
    }

    pub fn i_sectors_acct(&self, quota_res: Option<&mut QuotaRes>, sectors: i64) {
        if sectors != 0 {
            let w = &mut QuotaWarnings::new(self.fs());
            let underflow = self.i_sectors_acct_locked(&mut self.ei_quota.lock(), quota_res, sectors, w);
            if let Some(u) = underflow {
                self.i_blocks_underflow(u);
            }
        }
    }

    /// An underflow i_sectors_acct_locked() clamped, logged with ei_quota
    /// unlocked: an fsck error's count takes a mutex.
    #[cold]
    #[inline(never)]
    pub(crate) fn i_blocks_underflow(&self, IBlocksUnderflow { blocks, sectors }: IBlocksUnderflow) {
        let fs = self.fs();
        let inum = self.inum();
        let mut msg = fs.log().msg();
        prt!(&mut msg, "subvol {} inode {} i_blocks underflow: {} + {} < 0 (ondisk {})",
             inum.subvol, inum.inum, blocks, sectors, self.inode().bi_sectors as i64);

        let log = count_fsck_err(fs, id::vfs_inode_i_blocks_underflow, &mut msg);
        msg.set_suppressed(!log);
    }

    pub(crate) fn quota_reservation_add(&self, res: &mut QuotaRes, sectors: u64, check_enospc: bool)
        -> Result<(), BchError>
    {
        if !cfg!(CONFIG_BCACHEFS_QUOTA) || self.ei_flags.get(InodeInfoFlag::EI_INODE_SNAPSHOT) {
            return Ok(());
        }

        let w = &mut QuotaWarnings::new(self.fs());
        let mut q = self.ei_quota.lock();
        let mode = if check_enospc {
            QuotaAcctMode::PREALLOC
        } else {
            QuotaAcctMode::NOCHECK
        };
        quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, sectors as i64, mode, w)?;

        q.ei_quota_reserved += sectors;
        res.sectors += sectors;
        Ok(())
    }

    fn quota_reservation_put_locked(&self, q: &mut InodeQuota, res: &mut QuotaRes,
                                    w: &mut QuotaWarnings<'_>) {
        if !cfg!(CONFIG_BCACHEFS_QUOTA) {
            return;
        }

        assert!(res.sectors <= q.ei_quota_reserved,
                "quota_reservation_put: a reservation of {} sectors, {} reserved",
                res.sectors, q.ei_quota_reserved);

        let _ = quota::acct(self.fs(), q.ei_qid, quota::Q_SPC, -(res.sectors as i64),
                            QuotaAcctMode::PREALLOC, w);
        q.ei_quota_reserved -= res.sectors;
        res.sectors = 0;
    }

    pub(crate) fn quota_reservation_put(&self, res: &mut QuotaRes) {
        if cfg!(CONFIG_BCACHEFS_QUOTA) && res.sectors != 0 {
            let w = &mut QuotaWarnings::new(self.fs());
            self.quota_reservation_put_locked(&mut self.ei_quota.lock(), res, w);
        }
    }

    /// i_sectors_acct() from @res, and what's left of it put, under one hold
    /// of the quota lock: a DIO write's, as each of its bios is written.
    pub(crate) fn i_sectors_acct_put(&self, res: &mut QuotaRes, sectors: i64) {
        let w = &mut QuotaWarnings::new(self.fs());
        let underflow = {
            let mut q = self.ei_quota.lock();
            let underflow = self.i_sectors_acct_locked(&mut q, Some(&mut *res), sectors, w);
            self.quota_reservation_put_locked(&mut q, res, w);
            underflow
        };
        if let Some(u) = underflow {
            self.i_blocks_underflow(u);
        }
    }

    /// An empty quota reservation of @self's: added to, and put when dropped.
    pub fn quota_reservation(&self) -> QuotaReservation<'_> {
        QuotaReservation { inode: self, res: QuotaRes::default() }
    }
}

pub struct QuotaReservation<'i> {
    inode: &'i InodeInfo,
    res:   QuotaRes,
}

impl<'i> QuotaReservation<'i> {
    pub fn inode(&self) -> &'i InodeInfo {
        self.inode
    }

    pub fn add(&mut self, sectors: u64, check_enospc: bool) -> Result<(), BchError> {
        self.inode.quota_reservation_add(&mut self.res, sectors, check_enospc)
    }
}

impl Deref for QuotaReservation<'_> {
    type Target = QuotaRes;

    fn deref(&self) -> &QuotaRes {
        &self.res
    }
}

impl DerefMut for QuotaReservation<'_> {
    fn deref_mut(&mut self) -> &mut QuotaRes {
        &mut self.res
    }
}

impl Drop for QuotaReservation<'_> {
    fn drop(&mut self) {
        self.inode.quota_reservation_put(&mut self.res)
    }
}

impl InodeInfo {
    pub(crate) fn journal_seq_update(&self, seq: u64) {
        // The sequence only increases. A stale load can at worst cost
        // an extra fetch_max when writes complete out of order.
        if seq > self.ei_journal_seq.load(Ordering::Relaxed) {
            self.ei_journal_seq.fetch_max(seq, Ordering::Relaxed);
        }
    }

    // The insert trigger stamps the btree inode after the VFS copy
    // was taken. Plain overwrites record their sequence in memory only.
    pub fn flush_journal(&self, flushed_seq: &mut u64) -> Result<bool, BchError> {
        let fs = self.fs();
        *flushed_seq = 0;

        if fs.opts.journal_flush_disabled.get() {
            return Ok(false);
        }

        let Some(_write) = fs.writes.tryget() else {
            return fs.throw(Errcode::erofs_no_writes_inode_flush);
        };

        fs.trans_commit_do(None, CommitFlags::empty(), |t| {
            *flushed_seq = inode_journal_seq(t, self.inum())?;
            Ok(())
        })?;

        // If fsync races cache insertion and no write has supplied a
        // sequence yet, sample the journal here to cover earlier instances.
        let seq = match self.ei_journal_seq.load(Ordering::Relaxed) {
            0 => fs.journal_cur_seq(),
            seq => seq,
        };
        *flushed_seq = (*flushed_seq).max(seq);
        fs.journal.flush_seq(*flushed_seq)?;
        Ok(true)
    }

    pub fn write_buf(&self, offset: u64, buf: IoBuf, new_i_size: u64) -> Result<(), BchError> {
        let fs = self.fs();
        let write = fs.require(fs.writes.tryget(), Errcode::erofs_no_writes_data_write)?;
        let sectors = (buf.len() >> 9) as u64;
        let new_i_size = new_i_size.min(offset + buf.len() as u64);

        let opts = self.io_opts();
        let mut op = WriteArgs {
            subvol:      self.inum().subvol,
            pos:         pos(self.inum().inum, offset >> 9),
            target:      opts.foreground_target,
            write_point: WritePointSpecifier::hashed(current_id()),
            new_i_size,
            flags:       w::check_enospc,
            ..WriteArgs::new(&write, opts)
        };
        op.bits.set_nr_replicas(opts.data_replicas);

        let mut quota_res = self.quota_reservation();
        quota_res.add(sectors, true)?;

        let mut res = DiskReservation::new(write);
        res.add(sectors, op.opts.data_replicas.into(), ReservationFlags::empty())?;

        let written = write_and_wait(fs, &op, &mut res, buf, WriteFor::Inode(&self.ei_devs_need_flush))?;

        self.i_sectors_acct_put(&mut quota_res, written.i_sectors_delta);
        written.ret?;
        self.v.size_extend(new_i_size);
        Ok(())
    }

    pub fn truncate_extents(&self, new_size: u64) -> Result<(), BchError> {
        let mut i_sectors_delta = 0;
        let ret = io_misc::truncate(self.fs(), self.inum(), new_size, &mut i_sectors_delta);
        self.i_sectors_acct(None, i_sectors_delta);

        /*
         * If we error here, VFS caches are now inconsistent with btree
         */
        ret.inspect_err(|_| self.ei_flags.set(InodeInfoFlag::EI_INODE_ERROR, true))
    }
}

pub fn write_and_wait<M: MapBuf + Send>(fs: &Fs, op: &WriteArgs, res: &mut DiskReservation<WriteRef>, buf: M,
                                        of: WriteFor<'_>) -> Result<Written, BchError> {
    let buf = MappedBuf::new(buf)?;

    let mut join = Join::new();
    let wait = join.spawn(Queue::system_dfl(), fs.tasks(), move || async move {
        write::write(op, res, WriteData::Vecs(buf.range()), of, Resume::queue(Queue::system_dfl())).await
    }, waiter::Sync::current())?;
    Ok(wait.wait_sync(Sleep::UNINTERRUPTIBLE).expect("a write's task, ended with what it wrote"))
}

/// @buf read from @offset of inode @inum, by a task, waited for - all of it,
/// holes and what's past the data as zeroes.
pub fn read_and_wait(fs: &Fs, inum: SubvolInum, offset: u64, inode: &InodeUnpacked, buf: &mut [u8])
    -> Result<(), BchError>
{
    let opts = inode_opts::get_inode(fs, inode);

    let mut b = BioBox::new(Buffer::nr_vecs(&&mut *buf), c::req_op_REQ_OP_READ, |b| {
        let into = &mut *buf;
        Rbio::new(opts, inum.subvol, None, b.init_from(move |bio| Ok(Buffer::fill(bio, into))))
    })?;
    b.bio_mut().set_opf(c::req_op_REQ_OP_READ | c::REQ_SYNC);
    b.bio_mut().set_sector(offset >> 9);

    let flags = ReadFlags::retry_if_stale | ReadFlags::may_promote | ReadFlags::user_mapped;
    let mut join = Join::new();
    let wait = join.spawn(Queue::system_dfl(), fs.tasks(), move || async move { read::read(fs, b.erased(), inum, flags).await },
                          waiter::Sync::current())?;
    wait.wait_sync(Sleep::UNINTERRUPTIBLE).expect("a read's task, ended with what it read")
}

fn inode_journal_seq(t: &TransAttempt<'_, '_>, inum: SubvolInum) -> Result<u64, BchError> {
    let fs = t.fs();
    let mut iter = BtreeIter::uninit(t.trans());
    let mut u = inode::peek_warn(t, &mut iter, inum, BtreeIterFlags::empty(),
                                Some(crate::here!()))?;

    let cur_seq = fs.journal_cur_seq();
    let seq = cur_seq.min(u.bi_journal_seq);

    if fsck_err_on!(t, u.bi_journal_seq > cur_seq, inode_journal_seq_in_future,
                    "inode journal seq in future (currently at {cur_seq})\n{u}")? {
        u.bi_journal_seq = cur_seq;
        inode::write(t, &mut iter, &mut u)?;
    }
    Ok(seq)
}
