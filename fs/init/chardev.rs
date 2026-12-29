// SPDX-License-Identifier: GPL-2.0

//! The control devices, their ioctls, and the dispatch. There's one device
//! for all of bcachefs, /dev/bcachefs-ctl, and one per filesystem,
//! /dev/bcachefsN-ctl - N its minor, which userspace reads from sysfs - on a
//! dynamic major, minor U8_MAX the global one's. An ioctl on a filesystem's
//! device finds the filesystem by the minor and holds a ro_ref on it across
//! fs_ioctl() - or calls global_ioctl(), with none; a mounted filesystem's
//! file ioctls end up in fs_ioctl() too.
//!
//! Minors are MINORS's: a BackRef to the filesystem of each, None for a free
//! one, the first free reused, under a lock that covers finding a filesystem
//! and taking its ro_ref together. A filesystem's slot is its own - a
//! CtlDev, with its device - and stop() drops it, under the lock, before it
//! waits out ro_refs: so an ioctl holds a ref on a live filesystem or doesn't
//! find it, never one that's being torn down.
//!
//! Before a filesystem's started, only its queries are answered: anything
//! else is EINVAL_ioctl_not_started. The usage queries read in-memory
//! accounting, there once the accounting_read recovery pass has run - not
//! BCH_FS_started - or from the start, on a new filesystem, which runs no
//! passes; before, they're EINVAL_*_accounting_not_read, "no data yet" and
//! not zeroes. passes_complete only grows, so reading it without the lock can
//! only be stale toward not ready: one more poll, never a wrong answer.
//!
//! Some arguments point into userspace - read_super's sb, query_btree_keys'
//! buf, a v2's error message: what's written there is bounded by the length
//! the argument gives, as C's copy_to_user()s were.
//!
//! The device ioctls come in pairs, a v1 and a v2 whose argument is v1's and
//! a buffer for the error message: one handler each, given an ErrMsg, which
//! is v1's logging - each as C had it - or v2's buffer. A device is named by
//! index or by path (IoctlFlags::BY_INDEX); a handler that takes state_lock holds
//! only an outer ref on it, as device removal drains ca->ref under that lock.

use core::ffi::CStr;
use core::mem::offset_of;
use core::ops::ControlFlow;
use core::pin::Pin;
use core::sync::atomic::Ordering::Relaxed;
use crate::alloc::{accounting, accounting_mem, buckets::DevUsageFull};
use crate::bcachefs_ioctl::{BCH_IOCTL_DATA, BCH_IOCTL_DEV_USAGE, BCH_IOCTL_DEV_USAGE_V2,
    BCH_IOCTL_DISK_ADD, BCH_IOCTL_DISK_ADD_v2, BCH_IOCTL_DISK_GET_IDX, BCH_IOCTL_DISK_OFFLINE,
    BCH_IOCTL_DISK_OFFLINE_v2, BCH_IOCTL_DISK_ONLINE, BCH_IOCTL_DISK_ONLINE_v2,
    BCH_IOCTL_DISK_REMOVE, BCH_IOCTL_DISK_REMOVE_v2, BCH_IOCTL_DISK_RESIZE,
    BCH_IOCTL_DISK_RESIZE_JOURNAL, BCH_IOCTL_DISK_RESIZE_JOURNAL_v2, BCH_IOCTL_DISK_RESIZE_v2,
    BCH_IOCTL_DISK_SET_STATE, BCH_IOCTL_DISK_SET_STATE_v2, BCH_IOCTL_FSCK_OFFLINE,
    BCH_IOCTL_FSCK_ONLINE, BCH_IOCTL_FS_USAGE, BCH_IOCTL_QUERY_ACCOUNTING,
    BCH_IOCTL_QUERY_ACCOUNTING_v2, BCH_IOCTL_QUERY_BTREE_KEYS, BCH_IOCTL_QUERY_COUNTERS,
    BCH_IOCTL_QUERY_UUID, BCH_IOCTL_READ_SUPER, DataEvent, DataOp, DataProgressDataTypeSpecial,
    IoctlData, IoctlDataEvent, IoctlDataEventRet, IoctlDataProgress, IoctlDevUsage,
    IoctlDevUsageType, IoctlDevUsageV2, IoctlDisk, IoctlDiskGetIdx, IoctlDiskResize,
    IoctlDiskResizeJournal, IoctlDiskResizeJournalV2, IoctlDiskResizeV2, IoctlDiskSetState,
    IoctlDiskSetStateV2, IoctlDiskV2, IoctlErrMsg, IoctlFlags, IoctlFsUsage, IoctlQueryAccounting,
    IoctlQueryAccountingV2, IoctlQueryBtreeKeys, IoctlQueryUuid, IoctlReadSuper, IoctlScrubCounters,
    QUERY_ACCOUNTING_FREE_NR, QueryBtreeKeysFlags, ScrubClass};
use crate::btree::for_each::Keys;
use crate::data_structures::enum_array::ArrayEnum;
use crate::btree::iter::{btree_iter_params_valid, BtreeIter, BtreeIterFlags};
use crate::c;
use crate::os::kernel::PATH_MAX;
use crate::data::moving::MoveStats;
use crate::errcode::{BchError, Errcode};
use crate::format::{__uuid_t, Bpos, Btree, DataType, MemberState, REPLICAS_MAX, SbCompat};
use crate::fs::{Fs, FsFlag, WriteRef};
use crate::init::passes::RecoveryPass;
use crate::journal::buckets::set_nr_journal_buckets;
use crate::locking::{ByteLock, Locked};
use crate::os::chrdev::{self, Chrdev, Class, Device};
use crate::os::file::{Any, File, FileOps, UserBuf};
use crate::os::ioctl::{Handle as _, UserArg, UserStr, UserVstruct};
use crate::os::kthread::Daemon;
use crate::os::kernel::{capable, Capability};
use crate::os::kobject::Kobject;
use crate::os::module::{ModuleExit, ThisModule};
use crate::posix::dev::dev_t;
use crate::sb::members::{DevOuterRef, DevRef};
use crate::util::alloc::{kbox_new, KBox, Vec};
use crate::util::backref::BackRef;
use crate::util::ffi::Opaque;
use crate::util::ioctl::Ioctl;
use crate::util::log::Log;
use crate::util::place::Placed;
use crate::util::rcu::read_lock;
use crate::util::refcount::{RefGuard, TryRefcount};
use crate::util::thread_with_file::{Inner, ThreadFile, ThreadWithFile};
use crate::util::vstructs::{plain_bytes, plain_bytes_mut, Head};
use crate::util::Printbuf;
use crate::{btree_trans, message, prt};
use cstruct_macros::vtable;
use kernel::uaccess::{UserPtr, UserSlice};

/* The dispatch */

pub fn fs_ioctl(fs: &Fs, cmd: u32, user: UserPtr) -> Result<isize, BchError> {
    use crate::posix::check::ioctl::fsck_online;
    use crate::sb::counters::ioctl::query_counters;

    use Errcode as E;

    match cmd {
        <BCH_IOCTL_QUERY_UUID as Ioctl>::OPCODE =>
            BCH_IOCTL_QUERY_UUID::output(user, || query_uuid(fs)),
        <BCH_IOCTL_FS_USAGE as Ioctl>::OPCODE =>
            BCH_IOCTL_FS_USAGE::arg(user, |a| fs_usage(fs, a)),
        <BCH_IOCTL_DEV_USAGE as Ioctl>::OPCODE => {
            // before the argument's read, as C had it
            if !accounting_read_done(fs) {
                return fs.throw(E::EINVAL_ioctl_dev_usage_accounting_not_read);
            }
            BCH_IOCTL_DEV_USAGE::inout(user, |a| dev_usage(fs, a))
        }
        <BCH_IOCTL_DEV_USAGE_V2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DEV_USAGE_V2::vstruct(user, |a| dev_usage_v2(fs, a)),
        <BCH_IOCTL_READ_SUPER as Ioctl>::OPCODE =>
            BCH_IOCTL_READ_SUPER::input(user, |a| read_super(fs, a)),
        <BCH_IOCTL_DISK_GET_IDX as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_GET_IDX::input(user, |a| disk_get_idx(fs, a)),

        _ if !fs.flags.get(FsFlag::started) =>
            fs.throw(E::EINVAL_ioctl_not_started),

        <BCH_IOCTL_DATA as Ioctl>::OPCODE =>
            BCH_IOCTL_DATA::input(user, |arg| data(fs, arg)),
        <BCH_IOCTL_FSCK_ONLINE as Ioctl>::OPCODE =>
            BCH_IOCTL_FSCK_ONLINE::input(user, |arg| fsck_online(fs, arg)),
        <BCH_IOCTL_QUERY_COUNTERS as Ioctl>::OPCODE =>
            BCH_IOCTL_QUERY_COUNTERS::vstruct(user, |arg| query_counters(fs, arg)),

        <BCH_IOCTL_DISK_ADD as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_ADD::input(user, |a| disk_add(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_add_bad_flags)),
        <BCH_IOCTL_DISK_ADD_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_ADD_v2::input(user, |a| { let (a, m) = a.split(); disk_add(fs, a, m, E::EINVAL_ioctl_disk_add_v2_bad_flags) }),
        <BCH_IOCTL_DISK_REMOVE as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_REMOVE::input(user, |a| disk_remove(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_remove_bad_flags)),
        <BCH_IOCTL_DISK_REMOVE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_REMOVE_v2::input(user, |a| { let (a, m) = a.split(); disk_remove(fs, a, m, E::EINVAL_ioctl_disk_remove_v2_bad_flags) }),
        <BCH_IOCTL_DISK_ONLINE as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_ONLINE::input(user, |a| disk_online(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_online_bad_flags)),
        <BCH_IOCTL_DISK_ONLINE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_ONLINE_v2::input(user, |a| { let (a, m) = a.split(); disk_online(fs, a, m, E::EINVAL_ioctl_disk_online_v2_bad_flags) }),
        <BCH_IOCTL_DISK_OFFLINE as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_OFFLINE::input(user, |a| disk_offline(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_offline_bad_flags)),
        <BCH_IOCTL_DISK_OFFLINE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_OFFLINE_v2::input(user, |a| { let (a, m) = a.split(); disk_offline(fs, a, m, E::EINVAL_ioctl_disk_offline_v2_bad_flags) }),
        <BCH_IOCTL_DISK_SET_STATE as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_SET_STATE::input(user, |a| disk_set_state(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_set_state_bad_args)),
        <BCH_IOCTL_DISK_SET_STATE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_SET_STATE_v2::input(user, |a| { let (a, m) = a.split(); disk_set_state(fs, a, m, E::EINVAL_ioctl_disk_set_state_v2_bad_args) }),
        <BCH_IOCTL_DISK_RESIZE as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_RESIZE::input(user, |a| disk_resize(fs, a, ErrMsg::Log, E::EINVAL_ioctl_disk_resize_bad_flags)),
        <BCH_IOCTL_DISK_RESIZE_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_RESIZE_v2::input(user, |a| { let (a, m) = a.split(); disk_resize(fs, a, m, E::EINVAL_ioctl_disk_resize_v2_bad_flags) }),
        <BCH_IOCTL_DISK_RESIZE_JOURNAL as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_RESIZE_JOURNAL::input(user, |a| disk_resize_journal(fs, a, ErrMsg::Log,
                E::EINVAL_ioctl_disk_resize_journal_bad_flags, E::EINVAL_ioctl_disk_resize_journal_too_big)),
        <BCH_IOCTL_DISK_RESIZE_JOURNAL_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_DISK_RESIZE_JOURNAL_v2::input(user, |a| { let (a, m) = a.split(); disk_resize_journal(fs, a, m,
                E::EINVAL_ioctl_disk_resize_journal_v2_bad_flags, E::EINVAL_ioctl_disk_resize_journal_v2_too_big) }),

        <BCH_IOCTL_QUERY_ACCOUNTING as Ioctl>::OPCODE =>
            BCH_IOCTL_QUERY_ACCOUNTING::arg(user, |a| query_accounting_v1(fs, a)),
        <BCH_IOCTL_QUERY_ACCOUNTING_v2 as Ioctl>::OPCODE =>
            BCH_IOCTL_QUERY_ACCOUNTING_v2::arg(user, |a| query_accounting_v2(fs, a)),
        <BCH_IOCTL_QUERY_BTREE_KEYS as Ioctl>::OPCODE =>
            BCH_IOCTL_QUERY_BTREE_KEYS::inout(user, |a| query_btree_keys(fs, a)),

        _ => Err(Errcode::ENOTTY_fs_ioctl.into()),
    }
}

fn global_ioctl(cmd: u32, user: UserPtr) -> Result<isize, BchError> {
    use crate::posix::check::ioctl::fsck_offline;

    match cmd {
        <BCH_IOCTL_FSCK_OFFLINE as Ioctl>::OPCODE =>
            BCH_IOCTL_FSCK_OFFLINE::vstruct(user, fsck_offline),
        _ => Err(Errcode::ENOTTY_global_ioctl.into()),
    }
}

/// What the syscall returns: an error as its errno.
pub fn ioctl_ret(ret: Result<isize, BchError>) -> isize {
    ret.unwrap_or_else(|e| e.errno().to_errno() as isize)
}

/* The queries */

fn accounting_read_done(fs: &Fs) -> bool {
    fs.flags.get(FsFlag::new_fs) ||
        fs.recovery.runner.passes_complete.get().has(RecoveryPass::accounting_read)
}

fn query_uuid(fs: &Fs) -> Result<IoctlQueryUuid, BchError> {
    Ok(IoctlQueryUuid { uuid: __uuid_t { b: fs.sb.user_uuid.each_ref().map(|b| b.get()) } })
}

fn fs_usage(fs: &Fs, user: UserArg<IoctlFsUsage>) -> Result<(), BchError> {
    if !accounting_read_done(fs) {
        return fs.throw(Errcode::EINVAL_ioctl_fs_usage_accounting_not_read);
    }
    let entries_bytes = user.read()?.replica_entries_bytes;

    let replicas = accounting_mem::replicas_usage_read(fs)?;
    if (entries_bytes as usize) < replicas.len() {
        return Err(Errcode::ERANGE_fs_usage_buf.into());
    }
    user.bytes_at(offset_of!(IoctlFsUsage, replicas), replicas.len()).writer().write_slice(&replicas)?;

    let u = fs.usage_read_short();
    let mut arg = IoctlFsUsage {
        capacity:              u.capacity,
        used:                  u.used,
        online_reserved:       fs.online_reserved(),
        replica_entries_bytes: replicas.len() as u32,
        ..Default::default()
    };
    for (i, r) in arg.persistent_reserved.iter_mut().enumerate() {
        *r = accounting::read(fs, accounting::PersistentReserved { nr_replicas: i as u8 }).sectors.0 as u64;
    }
    Ok(user.write(&arg)?)
}

/// Both versions: @arg's inputs in, its outputs out, the accounting keys to
/// @dst. v1's outputs are a prefix of v2's.
fn query_accounting(fs: &Fs, arg: &mut IoctlQueryAccountingV2,
                    dst: impl FnOnce(usize) -> UserSlice) -> Result<(), BchError> {
    use crate::alloc::accounting_format::DiskAccountingType as T;

    if !accounting_read_done(fs) {
        return fs.throw(Errcode::EINVAL_ioctl_query_accounting_not_read);
    }

    /*
     * Per-inode and per-snapshot accounting expose per-object usage - other
     * users' file sizes (logical and on-disk, keyed by inode number) and the
     * existence and size of snapshots - so they're admin-only. The remaining
     * types are fs-wide or per-device aggregates and stay unprivileged, so
     * 'bcachefs fs usage' still works for normal users. This ioctl is
     * reachable by any user via the file ioctl path, not just the root-owned
     * control device.
     */
    if arg.accounting_types_mask.intersects(T::inum | T::snapshot) && !capable(Capability::SysAdmin) {
        return fs.throw(Errcode::EPERM_non_admin);
    }

    /*
     * The stripe fragmentation counters have no upgrade entry: on a
     * filesystem predating them, and until check_allocations has recomputed
     * accounting, zero is indistinguishable from never-computed. The compat
     * bit is what says they mean something, so without it don't return them
     * at all - an absent entry is a reading userspace can act on, a zero
     * would be a lie.
     */
    if !fs.compat(SbCompat::stripe_frag_accounting) {
        arg.accounting_types_mask -= T::stripe_frag | T::dev_stripe_frag;
    }

    let keys = accounting_mem::to_keys(fs, arg.accounting_types_mask)?;
    if (arg.accounting_u64s as usize) * size_of::<u64>() < keys.len() {
        return Err(Errcode::ERANGE_query_accounting_buf.into());
    }
    dst(keys.len()).writer().write_slice(&keys)?;

    arg.capacity        = fs.capacity.capacity.get().wrapping_sub(fs.usage_base().hidden);
    arg.used            = fs.usage_read_short().used;
    arg.online_reserved = fs.online_reserved();
    arg.accounting_u64s = (keys.len() / size_of::<u64>()) as u32;

    const R: usize = REPLICAS_MAX as usize;
    const { assert!(R <= QUERY_ACCOUNTING_FREE_NR as usize) };
    let p = fs.sectors_placeable();
    arg.free     = Default::default();
    arg.free_now = Default::default();
    arg.free[..R].copy_from_slice(&p.eventual);
    arg.free_now[..R].copy_from_slice(&p.now);
    Ok(())
}

fn query_accounting_v1(fs: &Fs, user: UserArg<IoctlQueryAccounting>) -> Result<(), BchError> {
    let mut arg = user.read()?;
    let mut v2 = IoctlQueryAccountingV2 {
        accounting_u64s:       arg.accounting_u64s,
        accounting_types_mask: arg.accounting_types_mask,
        ..Default::default()
    };
    query_accounting(fs, &mut v2,
        |len| user.bytes_at(offset_of!(IoctlQueryAccounting, accounting), len))?;

    arg.capacity        = v2.capacity;
    arg.used            = v2.used;
    arg.online_reserved = v2.online_reserved;
    arg.accounting_u64s = v2.accounting_u64s;
    Ok(user.write(&arg)?)
}

fn query_accounting_v2(fs: &Fs, user: UserArg<IoctlQueryAccountingV2>) -> Result<(), BchError> {
    let mut arg = user.read()?;
    query_accounting(fs, &mut arg,
        |len| user.bytes_at(offset_of!(IoctlQueryAccountingV2, accounting), len))?;
    Ok(user.write(&arg)?)
}

/* obsolete, didn't allow for new data types: */
fn dev_usage(fs: &Fs, arg: &mut IoctlDevUsage) -> Result<(), BchError> {
    let Some(flags) = arg.flags.within(IoctlFlags::BY_INDEX)
        .filter(|_| arg.pad[..3] == [0; 3]) else {
        return fs.throw(Errcode::EINVAL_ioctl_dev_usage_bad_flags);
    };
    let ca = dev_by_index_or_name(fs, arg.dev, flags)?;
    let mut src = DevUsageFull::default();
    ca.usage_full_read_fast_into(&mut src);

    arg.state       = ca.mi.state().0;
    arg.bucket_size = ca.mi.bucket_size().into();
    arg.nr_buckets  = ca.mi.nbuckets() - u64::from(ca.mi.first_bucket());
    for (d, s) in arg.d.iter_mut().zip(&src.d) {
        d.buckets    = s.buckets;
        d.sectors    = s.sectors;
        d.fragmented = s.fragmented;
    }
    Ok(())
}

fn dev_usage_v2(fs: &Fs, user: UserVstruct<IoctlDevUsageV2>) -> Result<(), BchError> {
    if !accounting_read_done(fs) {
        return fs.throw(Errcode::EINVAL_ioctl_dev_usage_v2_accounting_not_read);
    }
    let mut arg = user.head()?;
    let Some(flags) = arg.flags.within(IoctlFlags::BY_INDEX)
        .filter(|_| arg.pad[..3] == [0; 3]) else {
        return fs.throw(Errcode::EINVAL_ioctl_dev_usage_v2_bad_flags);
    };
    let ca = dev_by_index_or_name(fs, arg.dev, flags)?;
    let mut src = DevUsageFull::default();
    ca.usage_full_read_fast_into(&mut src);

    arg.state         = ca.mi.state().0;
    arg.bucket_size   = ca.mi.bucket_size().into();
    arg.nr_data_types = arg.nr_data_types.min(DataType::NR as u8);
    arg.nr_buckets    = ca.mi.nbuckets() - u64::from(ca.mi.first_bucket());
    user.set_head(&arg)?;

    let d = user.tail(&arg);
    for i in 0..d.len() {
        d.set(i, &IoctlDevUsageType {
            buckets:    src.d[i].buckets,
            sectors:    src.d[i].sectors,
            fragmented: src.d[i].fragmented,
        })?;
    }
    Ok(())
}

fn read_super(fs: &Fs, arg: IoctlReadSuper) -> Result<(), BchError> {
    admin(fs)?;
    let Some(flags) = arg.flags.within(IoctlFlags::BY_INDEX | IoctlFlags::READ_DEV)
        .filter(|_| arg.pad == 0) else {
        return fs.throw(Errcode::EINVAL_ioctl_read_super_bad_flags);
    };

    let sb_lock = fs.sb_lock();
    let ca;
    let sb = if flags.contains(IoctlFlags::READ_DEV) {
        ca = dev_by_index_or_name(fs, arg.dev, flags)?;
        match fs.dev_sb(&sb_lock, &ca) {
            Some(sb) => sb,
            None     => return fs.throw(Errcode::device_offline),
        }
    } else {
        &**sb_lock
    };

    let bytes = sb.sb_bytes();
    if bytes.len() as u64 > arg.size {
        return Err(Errcode::ERANGE_read_super_buf.into());
    }
    UserSlice::new(UserPtr::from_addr(arg.sb as usize), bytes.len()).writer().write_slice(bytes)?;
    Ok(())
}

fn disk_get_idx(fs: &Fs, arg: IoctlDiskGetIdx) -> Result<i32, BchError> {
    let dev = dev_t::from_user(arg.dev);
    admin(fs)?;
    if dev == dev_t::NONE {
        return fs.throw(Errcode::EINVAL_ioctl_disk_get_idx_bad_dev);
    }

    let rcu = read_lock();
    let idx = fs.online_devs_rcu(&rcu).find(|ca| ca.dev.get() == dev).map(|ca| ca.dev_idx.into());
    fs.require(idx, Errcode::ENOENT_dev_idx_not_found)
}

fn query_btree_keys(fs: &Fs, arg: &mut IoctlQueryBtreeKeys) -> Result<(), BchError> {
    const FLAGS: [(QueryBtreeKeysFlags, BtreeIterFlags); 4] = [
        (QueryBtreeKeysFlags::SLOTS,              BtreeIterFlags::SLOTS),
        (QueryBtreeKeysFlags::PREV,               BtreeIterFlags::PREV),
        (QueryBtreeKeysFlags::ALL_SNAPSHOTS,      BtreeIterFlags::ALL_SNAPSHOTS),
        (QueryBtreeKeysFlags::NOFILTER_WHITEOUTS, BtreeIterFlags::NOFILTER_WHITEOUTS),
    ];

    /*
     * Exposes all filesystem metadata - dirents, inodes, xattrs - and is
     * reachable by any user via the file ioctl path, so admin only:
     */
    admin(fs)?;

    let Some(qflags) = arg.flags.known() else {
        return fs.throw(Errcode::EINVAL_ioctl_query_btree_keys_bad_flags);
    };
    let mut flags = FLAGS.iter()
        .filter(|(f, _)| qflags.contains(*f))
        .fold(BtreeIterFlags::empty(), |m, (_, i)| m | *i);

    /* Interior nodes aren't extents - only meaningful at level 0: */
    if arg.level != 0 {
        flags |= BtreeIterFlags::NOT_EXTENTS;
    }

    let (start, end) = (Bpos::from(arg.start), Bpos::from(arg.end));

    // an id past the last is what btree_iter_params_valid() refuses first
    let valid = Btree::from_raw(arg.btree)
        .is_some_and(|btree| btree_iter_params_valid(btree, arg.level, start, end, flags));
    if !valid {
        return fs.throw(Errcode::EINVAL_ioctl_query_btree_keys_bad_params);
    }

    /* bound per-call kernel allocation; the caller loops anyways */
    let buf_size = arg.buf_size.min(1 << 20) as usize;

    let mut out = Vec::<u8>::new();
    let full = {
        let trans = btree_trans!(fs);
        // The leaves' keys as the caller's flags say - filtered to @start's
        // snapshot, extents as extents; a node iterator would walk them all
        // as plain keys. The reverse walk peeks backwards itself.
        let prev = flags.contains(BtreeIterFlags::PREV);
        let flags = flags - BtreeIterFlags::PREV;
        let mut iter = if arg.level == 0 {
            BtreeIter::new(&*trans, arg.btree, start, flags)
        } else {
            BtreeIter::new_level(&*trans, arg.btree, start, arg.level, flags)
        };
        let keys = if prev { Keys::Reverse(end) } else { Keys::Max(end, iter.iter_flags()) };
        iter.walk(&trans, keys, |_, iter, k| {
            /* if the buffer fills before this key, resume at it: */
            arg.start = iter.pos().into();

            let bytes = k.k.u64s as usize * size_of::<u64>();
            if out.len() + bytes > buf_size {
                /* buffer full - or, if empty, can't fit even one key: */
                return if out.is_empty() { Err(Errcode::ERANGE_query_btree_keys_buf.into()) } else { Ok(ControlFlow::Break(true)) };
            }
            out.extend_from_slice(plain_bytes(k.k))?;
            out.extend_from_slice(k.val_bytes())?;
            Ok(ControlFlow::Continue(()))
        })?
    };

    arg.done = (!full).into();
    arg.used = out.len() as u32;
    UserSlice::new(UserPtr::from_addr(arg.buf as usize), out.len()).writer().write_slice(&out)?;
    Ok(())
}

/* The device ioctls */

pub(crate) enum ErrMsg {
    Log,
    User(IoctlErrMsg),
}

impl ErrMsg {
    /// @ret, @err logged by @log if this is v1's, else copied to the user's
    /// buffer, @ret's error after it.
    pub(crate) fn report(self, err: &mut Printbuf, ret: Result<(), BchError>,
              log: impl FnOnce(Result<(), BchError>, &Printbuf) -> Result<(), BchError>)
        -> Result<(), BchError>
    {
        match self {
            ErrMsg::Log       => log(ret, err),
            ErrMsg::User(dst) => copy_err_msg(&dst, err, ret),
        }
    }

    /// report(), v1's @err logged to @log only if @ret failed.
    fn report_failure(self, err: &mut Printbuf, ret: Result<(), BchError>, log: Log<'_>)
        -> Result<(), BchError>
    {
        self.report(err, ret, |ret, err| {
            if ret.is_err() {
                log.err(message!("{}", err));
            }
            ret
        })
    }
}

/// What fits of @err, @ret's error appended, to the user's buffer @dst: @ret,
/// or the copy's error.
pub(crate) fn copy_err_msg(dst: &IoctlErrMsg, err: &mut Printbuf, ret: Result<(), BchError>)
    -> Result<(), BchError>
{
    if let Err(e) = &ret {
        prt!(err, "error={}", e);
    }
    let msg = err.as_bytes();
    if !msg.is_empty() {
        let n = msg.len().min(dst.msg_len as usize);
        UserSlice::new(UserPtr::from_addr(dst.msg_ptr as usize), n).writer().write_slice(&msg[..n])?;
    }
    ret
}

/// A v2 device ioctl's argument: its v1's, and the error message's buffer.
pub(crate) trait V2 {
    type V1;
    fn split(self) -> (Self::V1, ErrMsg);
}

impl V2 for IoctlDiskV2 {
    type V1 = IoctlDisk;
    fn split(self) -> (IoctlDisk, ErrMsg) {
        (IoctlDisk { flags: self.flags, pad: self.pad, dev: self.dev }, ErrMsg::User(self.err))
    }
}

impl V2 for IoctlDiskSetStateV2 {
    type V1 = IoctlDiskSetState;
    fn split(self) -> (IoctlDiskSetState, ErrMsg) {
        (IoctlDiskSetState { flags: self.flags, new_state: self.new_state, pad: self.pad, dev: self.dev },
         ErrMsg::User(self.err))
    }
}

impl V2 for IoctlDiskResizeV2 {
    type V1 = IoctlDiskResize;
    fn split(self) -> (IoctlDiskResize, ErrMsg) {
        (IoctlDiskResize { flags: self.flags, pad: self.pad, dev: self.dev, nbuckets: self.nbuckets },
         ErrMsg::User(self.err))
    }
}

impl V2 for IoctlDiskResizeJournalV2 {
    type V1 = IoctlDiskResizeJournal;
    fn split(self) -> (IoctlDiskResizeJournal, ErrMsg) {
        (IoctlDiskResizeJournal { flags: self.flags, pad: self.pad, dev: self.dev, nbuckets: self.nbuckets },
         ErrMsg::User(self.err))
    }
}

/// What remove, offline and set_state take: the data they may lose.
const FORCE_FLAGS: IoctlFlags = IoctlFlags::FORCE.union(IoctlFlags::BY_INDEX);

fn dev_by_index_or_name(fs: &Fs, dev: u64, flags: IoctlFlags) -> Result<DevRef, BchError> {
    if flags.contains(IoctlFlags::BY_INDEX) {
        if dev >= u64::from(fs.nr_devices()) {
            return fs.throw(Errcode::EINVAL_dev_lookup_idx);
        }
        fs.require(fs.dev_get(dev as u32), Errcode::EINVAL_dev_lookup_no_dev)
    } else {
        let name = UserStr::read(dev, PATH_MAX)?;
        fs.dev_by_name(name.as_cstr().to_bytes()).ok_or(Errcode::ENOENT_dev_not_found.into())
    }
}

fn admin(fs: &Fs) -> Result<(), BchError> {
    if capable(Capability::SysAdmin) { Ok(()) } else { fs.throw(Errcode::EPERM_non_admin) }
}

/// An admin's ioctl on device @dev, its @flags within @allowed and its
/// argument @valid, or @bad.
fn admin_dev(fs: &Fs, dev: u64, flags: IoctlFlags, allowed: IoctlFlags, valid: bool, bad: Errcode)
    -> Result<(IoctlFlags, DevOuterRef), BchError>
{
    admin(fs)?;
    let Some(flags) = flags.within(allowed).filter(|_| valid) else {
        return fs.throw(bad);
    };
    Ok((flags, dev_by_index_or_name(fs, dev, flags)?.outer_ref()))
}

fn disk_add(fs: &Fs, a: IoctlDisk, msg: ErrMsg, bad_flags: Errcode) -> Result<(), BchError> {
    admin(fs)?;
    if !a.flags.is_empty() || a.pad != 0 {
        return fs.throw(bad_flags);
    }
    let path = UserStr::read(a.dev, PATH_MAX)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_add(path.as_cstr(), &mut err);
    msg.report(&mut err, ret, |ret, err| fs.log().err_msg(ret, message!("{}", err)))
}

fn disk_remove(fs: &Fs, a: IoctlDisk, msg: ErrMsg, bad_flags: Errcode) -> Result<(), BchError> {
    let (flags, ca) = admin_dev(fs, a.dev, a.flags, FORCE_FLAGS, a.pad == 0, bad_flags)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_remove(ca, flags.force(), &mut err);
    msg.report_failure(&mut err, ret, fs.log())
}

fn disk_online(fs: &Fs, a: IoctlDisk, msg: ErrMsg, bad_flags: Errcode) -> Result<(), BchError> {
    admin(fs)?;
    if !a.flags.is_empty() || a.pad != 0 {
        return fs.throw(bad_flags);
    }
    let path = UserStr::read(a.dev, PATH_MAX)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_bring_online(path.as_cstr(), &mut err);
    msg.report_failure(&mut err, ret, fs.log())
}

fn disk_offline(fs: &Fs, a: IoctlDisk, msg: ErrMsg, bad_flags: Errcode) -> Result<(), BchError> {
    let (flags, ca) = admin_dev(fs, a.dev, a.flags, FORCE_FLAGS, a.pad == 0, bad_flags)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_offline(&ca, flags.force(), &mut err);
    msg.report_failure(&mut err, ret, ca.log())
}

fn disk_set_state(fs: &Fs, a: IoctlDiskSetState, msg: ErrMsg, bad_args: Errcode)
    -> Result<(), BchError>
{
    let new_state = MemberState(a.new_state);
    let valid = a.pad == [0; 3] && a.new_state < MemberState::NR;
    let (flags, ca) = admin_dev(fs, a.dev, a.flags, FORCE_FLAGS, valid, bad_args)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_set_state(&ca, new_state, flags.force(), Some(&mut err));
    msg.report(&mut err, ret, |ret, _| ca.log().err_msg(ret, message!("setting device state")))
}

fn disk_resize(fs: &Fs, a: IoctlDiskResize, msg: ErrMsg, bad_flags: Errcode)
    -> Result<(), BchError>
{
    let (_, ca) = admin_dev(fs, a.dev, a.flags, IoctlFlags::BY_INDEX, a.pad == 0, bad_flags)?;

    let mut err = Printbuf::new();
    let ret = fs.dev_resize(&ca, a.nbuckets, &mut err);
    msg.report_failure(&mut err, ret, ca.log())
}

fn disk_resize_journal(fs: &Fs, a: IoctlDiskResizeJournal, msg: ErrMsg,
                       bad_flags: Errcode, too_big: Errcode) -> Result<(), BchError> {
    admin(fs)?;
    let Some(flags) = a.flags.within(IoctlFlags::BY_INDEX).filter(|_| a.pad == 0) else {
        return fs.throw(bad_flags);
    };
    if a.nbuckets > u64::from(u32::MAX) {
        return fs.throw(too_big);
    }
    let ca = dev_by_index_or_name(fs, a.dev, flags)?.outer_ref();

    let ret = set_nr_journal_buckets(fs, &ca, a.nbuckets as u32);
    msg.report(&mut Printbuf::new(), ret, |ret, _| ret)
}

/* BCH_IOCTL_DATA */

/// A data job - scrub, rereplicate, migrate...: move_data.rs's data_job() in a
/// kthread, and a file whose read() is its progress. Not a stdio file: each
/// read is the progress now, an event, not the next of a stream.
struct DataJob {
    /// Its memory, by a ref on its kobject: the file can be read after the
    /// filesystem's stopped
    fs:    RefGuard<Placed<Kobject, crate::at!(Fs.kobj)>>,
    arg:   IoctlData,
    /// The thread's, read() reads as it goes
    stats: MoveStats,
}

impl ThreadFile for DataJob {}

fn data_job(job: &DataJob, me: &Daemon, _write_ref: WriteRef) {
    let stats = &job.stats;
    let ret = crate::data::move_data::data_job(&job.fs, me, stats, &job.arg);

    stats.ret.set(match ret {
        Ok(()) => {
            stats.at.data_type.set(DataType(DataProgressDataTypeSpecial::DATA_PROGRESS_DATA_TYPE_done.0));
            IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_done
        }
        Err(e) if e == Errcode::device_offline.into() => IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_device_offline,
        Err(e) => {
            job.fs.log().err(message!("data job {} ended on an error: {e}", DataOp(job.arg.op.into())));
            IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_error
        }
    });
}

#[vtable]
impl FileOps for DataJob {
    type Error = BchError;
    type Data = Inner<Self>;
    type Inode = Any;

    fn read(&self, _file: &File<Self::Data>, buf: &mut UserBuf) -> Result<(), BchError> {
        type Event = IoctlDataEvent;
        let fs = &self.fs;
        let stats = &self.stats;
        let (ret, data_type, pos) = (stats.ret.get(), stats.at.data_type.get(), stats.at.pos.get());

        let mut p = IoctlDataProgress::default();
        p.data_type                 = data_type.0 as u8;
        p.btree_id                  = pos.btree.0 as u8;
        p.pos                       = pos.pos.into();
        p.sectors_done              = stats.sectors_seen.load(Relaxed) as u64;

        let counters = stats.scrub.map(|n| n.load(Relaxed) as u64);
        let corrected: u64 = counters.iter()
            .filter(|(c, _)| c.class() == Some(ScrubClass::corrected))
            .map(|(_, &n)| n)
            .sum();
        p.sectors_error_corrected   = corrected;
        p.sectors_error_uncorrected = counters.values().sum::<u64>() - corrected;

        // the total, while the filesystem's up to read it from: the file
        // outlives it
        if let Some(_live) = fs.ro_ref.tryget() {
            if DataOp(self.arg.op.into()) == DataOp::scrub {
                let scrub = self.arg.scrub();
                if let Some(ca) = fs.dev_get(scrub.dev) {
                    let mut u = DevUsageFull::default();
                    ca.usage_full_read_fast_into(&mut u);
                    p.sectors_total = DataType::ALL.iter().copied()
                        .filter(|&t| t >= DataType::btree && scrub.data_types.has(t))
                        .map(|t| u.d[t].sectors)
                        .sum();
                }
            } else {
                p.sectors_total = fs.usage_read_short().used;
            }
        }

        if buf.len() < size_of::<Event>() {
            return fs.throw(Errcode::EINVAL_ioctl_data_read_short_buf);
        }

        // its payload's a union, not Plain: its bytes, as its fields lay them out
        let mut e = [0u64; size_of::<Event>() / size_of::<u64>()];
        let bytes = plain_bytes_mut(&mut e);
        bytes[offset_of!(Event, type_)] = DataEvent::BCH_DATA_EVENT_PROGRESS.0 as u8;
        bytes[offset_of!(Event, ret)]   = ret.0 as u8;
        let at = offset_of!(Event, payload);
        bytes[at..at + size_of::<IoctlDataProgress>()].copy_from_slice(plain_bytes(&p));

        let bytes = plain_bytes(&e);
        if buf.copy_to(bytes) != bytes.len() {
            return Err(Errcode::EFAULT_data_job_read.into());
        }

        // a scrub's counters, as many as fit: see IoctlScrubCounters
        type Counters = Head<IoctlScrubCounters>;
        if DataOp(self.arg.op.into()) == DataOp::scrub && buf.len() >= size_of::<Counters>() {
            let d = counters.values().as_slice();
            let d = &d[..d.len().min((buf.len() - size_of::<Counters>()) / size_of::<u64>())];
            let mut head = Counters::default();
            head.nr = d.len() as u32;
            let (head, d) = (plain_bytes(&head), plain_bytes(d));
            if buf.copy_to(head) != head.len() || buf.copy_to(d) != d.len() {
                return Err(Errcode::EFAULT_data_job_read.into());
            }
        }
        Ok(())
    }
}

fn data(fs: &Fs, arg: IoctlData) -> Result<i32, BchError> {
    let write_ref = fs.require(fs.writes.tryget(), Errcode::erofs_no_writes_ioctl_data)?;

    if !capable(Capability::SysAdmin) {
        return fs.throw(Errcode::EPERM_non_admin);
    }

    if DataOp(arg.op.into()).known().is_none() || arg.flags != 0 {
        return fs.throw(Errcode::EINVAL_ioctl_data_bad_op);
    }

    let job = ThreadWithFile::new(Ok(DataJob {
        fs:    fs.kobj.tryget().expect("a ref on an open filesystem's kobject"),
        arg,
        // SAFETY: integers, and the zeroed state data_job() resets it from
        stats: MoveStats::default(),
    }))?;
    Ok(job.run(move |job, me| data_job(job, me, write_ref))?)
}

/* The devices */

/// The global device's minor; a filesystem's are below it.
const MINOR_GLOBAL: u32 = u8::MAX as u32;

const NAME: &CStr = c"bcachefs-ctl";

/// The filesystems, by minor - None, a free one - each a BackRef to it from
/// its CtlDev; and the global device.
struct Minors {
    fs:     Vec<Option<BackRef<Fs>>>,
    global: Option<Device>,
}

static MINORS: Locked<ByteLock, Minors> = Locked::new_const(Minors { fs: Vec::new(), global: None }, ());

static CHRDEV: Chrdev = Chrdev::new(NAME);

static CLASS: Class = Class::new(c"bcachefs");

/// A filesystem's minor, its slot in MINORS: freed when dropped.
struct Minor(u32);

impl Minor {
    /// The first free one.
    fn new(fs: &Fs) -> Result<Minor, BchError> {
        let mut minors = MINORS.lock();
        // SAFETY: the slot's the Minor's, in the CtlDev that's the
        // filesystem's: emptied when that's dropped, at stop() or with the
        // filesystem
        let entry = Some(unsafe { BackRef::new(fs) });
        match minors.fs.iter().position(Option::is_none) {
            Some(i) => {
                minors.fs[i] = entry;
                Ok(Minor(i as u32))
            }
            None if (minors.fs.len() as u32) < MINOR_GLOBAL && minors.fs.push(entry).is_ok() =>
                Ok(Minor(minors.fs.len() as u32 - 1)),
            None => fs.throw(Errcode::chardev_init_error),
        }
    }
}

impl Drop for Minor {
    fn drop(&mut self) {
        let mut minors = MINORS.lock();
        minors.fs[self.0 as usize] = None;
        // The last one out frees the table: nothing else does, the static
        // is never dropped
        if minors.fs.iter().all(Option::is_none) {
            minors.fs = Vec::new();
        }
    }
}

/// A filesystem's control device, /dev/bcachefsN-ctl, N its minor: the
/// filesystem's own, in its chardev - the device unregistered, then the
/// minor freed, when dropped.
pub struct CtlDev(Device, Minor);

impl CtlDev {
    pub(crate) fn minor(&self) -> u32 {
        self.1.0
    }
}

struct Ctl;

#[vtable]
impl FileOps for Ctl {
    type Error = BchError;
    type Data = Self;
    type Inode = Any;

    fn open(inode: &Opaque<c::inode>, file: &File) -> Result<Pin<KBox<Self>>, BchError> {
        file.nonseekable_open(inode)?;
        Ok(KBox::into_pin(kbox_new(Ctl)?))
    }

    fn unlocked_ioctl(&self, file: &File<Self>, cmd: u32, arg: usize) -> isize {
        let user = UserPtr::from_addr(arg as usize);
        let minor = chrdev::minor(file.rdev());

        // The global device's minor is past every filesystem's
        let fs = MINORS.lock().fs.get(minor as usize).and_then(Option::as_ref).map(|fs| {
            // SAFETY: a ro_ref, taken while the filesystem's in MINORS: stop()
            // takes it out, then waits out its ro_refs
            let fs = unsafe { fs.get() };
            fs.ro_ref.tryget().ok_or_else(|| fs.err(Errcode::ioctl_fs_stopping))
        });

        ioctl_ret(match fs {
            Some(fs) => fs.and_then(|r| fs_ioctl(&r, cmd, user)),
            None     => global_ioctl(cmd, user),
        })
    }
}

impl Fs {
    pub(crate) fn chardev_init(&self) -> Result<(), BchError> {
        let minor = Minor::new(self)?;

        let mut name = Printbuf::new();
        prt!(&mut name, "bcachefs{}-ctl", minor.0);
        if name.allocation_failure() {
            return self.throw(Errcode::chardev_init_error);
        }
        let dev = Device::create(&CLASS, CHRDEV.dev(minor.0), name.as_c_str())
            .or_else(|_| self.throw(Errcode::chardev_init_error))?;

        *self.chardev.lock() = Some(CtlDev(dev, minor));
        Ok(())
    }

    pub(crate) fn chardev_exit(&self) {
        let dev = self.chardev.lock().take();
        drop(dev);
    }
}

/// Failed, module exit undoes what was done.
pub fn chardev_module_init(m: &ThisModule) -> Result<(), BchError> {
    CHRDEV.register::<Ctl>(m)?;
    CLASS.register(m)?;
    let dev = Device::create(&CLASS, CHRDEV.dev(MINOR_GLOBAL), NAME)?;
    MINORS.lock().global = Some(dev);
    Ok(())
}

pub fn chardev_module_exit(m: &ModuleExit) {
    let global = MINORS.lock().global.take();
    drop(global);
    CLASS.unregister(m);
    CHRDEV.unregister(m);
}
