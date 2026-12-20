// SPDX-License-Identifier: GPL-2.0

//! The block layer, for userspace: a block device is a file descriptor - a
//! block device's, or a file's - and its bios are read, written, flushed and
//! discarded by io_uring, or by syscall where there's none.

use crate::alloc::zones::{Zone, ZoneCond, ZoneType};
use crate::c;
use crate::util::errno::Errno;
use crate::os::{kobject::Kobject, bio::{Bio, BlkStatus}};
use crate::posix::dev::dev_t;
use crate::util::{futex::EventCount, sleep::Sleep, Printbuf};
use core::ffi::{c_void, CStr};
use core::num::NonZeroU8;
use io_uring::{opcode, squeue, types, IoUring};
use rustix::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use rustix::fs::{FileType, Mode, OFlags};
use std::ffi::CString;
use std::sync::{Mutex, OnceLock};

/// The kernel's: what a block device's holder is called back with. Userspace
/// has no holders to call.
#[repr(C)]
pub struct blk_holder_ops {
    _unused: [u8; 0],
}

/// A block device: a file descriptor - a block device's, or a file's - and
/// its sysfs directory, which userspace's sysfs never has.
pub struct BlockDevice {
    name: CString,
    dev:  dev_t,
    fd:   OwnedFd,
    kobj: Kobject,
}

impl BlockDevice {
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    fn fstat(&self) -> rustix::fs::Stat {
        rustix::fs::fstat(self.fd()).expect("fstat() of an open block device")
    }
}

/// What open_by_path() opens: the device itself, here - closed as it drops,
/// what it wrote synced first.
pub struct BdevFile(Box<BlockDevice>);

impl BdevFile {
    /// The device it has open, while it does.
    pub fn bdev(&self) -> &BlockDevice {
        &self.0
    }
}

impl Drop for BdevFile {
    fn drop(&mut self) {
        let _ = rustix::fs::fdatasync(&self.0.fd);
    }
}

fn is_blk(st: &rustix::fs::Stat) -> bool {
    FileType::from_raw_mode(st.st_mode) == FileType::BlockDevice
}

// ── Devices ──────────────────────────────────────────────────────────────

/// The open(2) flags of opening a device as @mode says: O_DIRECT unless
/// BLK_OPEN_BUFFERED, the exclusive claim O_EXCL's.
pub fn open_flags(mode: c::blk_mode_t) -> OFlags {
    let (read, write) = (mode & c::BLK_OPEN_READ != 0, mode & c::BLK_OPEN_WRITE != 0);
    let mut flags = match (read, write) {
        (true, true)  => OFlags::RDWR,
        (false, true) => OFlags::WRONLY,
        _             => OFlags::RDONLY,
    };
    if mode & c::BLK_OPEN_BUFFERED == 0 {
        flags |= OFlags::DIRECT;
    }
    if mode & c::BLK_OPEN_EXCL != 0 {
        flags |= OFlags::EXCL;
    }
    if mode & c::BLK_OPEN_CREAT != 0 {
        flags |= OFlags::CREATE;
    }
    flags
}

/// @path opened, as @mode says: bdev_file_open_by_path(). The exclusive claim,
/// with BLK_OPEN_EXCL, is O_EXCL's; userspace has no @holder or @ops to call.
pub fn open_by_path(path: &CStr, mode: c::blk_mode_t, _holder: *const c_void,
                    _ops: *const c::blk_holder_ops) -> Result<BdevFile, Errno> {
    let fd = rustix::fs::open(path, open_flags(mode), Mode::from_raw_mode(0o600))?;
    let st = rustix::fs::fstat(&fd)?;

    /* strip directory */
    let name = path.to_bytes();
    let name = name.rsplit(|&b| b == b'/').next().unwrap_or(name);

    Ok(BdevFile(Box::new(BlockDevice {
        name: CString::new(name).expect("a path's last component, a CStr's"),
        dev:  dev_t::from_user(st.st_rdev),
        fd,
        kobj: ::pin_init::zeroed(),
    })))
}

/// Its number, major and minor: a file's is 0.
pub fn dev(bdev: &BlockDevice) -> dev_t {
    bdev.dev
}

/// Its name: the path it was opened by, its last component.
impl crate::util::ToText for BlockDevice {
    fn to_text(&self, out: &mut Printbuf) {
        out.write_bytes(self.name.to_bytes());
    }
}

/// Its sysfs directory's kobject.
pub fn kobj(bdev: &BlockDevice) -> &Kobject {
    &bdev.kobj
}

/// @path's device, by number: lookup_bdev(), which userspace hasn't got.
pub fn lookup(_path: &CStr) -> Result<dev_t, Errno> {
    Err(Errno::EINVAL)
}

/* BLKGETSIZE64: _IOR(0x12, 114, size_t) */
type BlkGetSize64 = rustix::ioctl::Getter<{ rustix::ioctl::opcode::read::<usize>(0x12, 114) }, u64>;
/* BLKROTATIONAL: _IO(0x12, 126), which writes an unsigned short */
type BlkRotational = rustix::ioctl::Getter<{ rustix::ioctl::opcode::none(0x12, 126) }, u16>;

/// @fd's size, in bytes: a file's st_size, or a block device's BLKGETSIZE64.
pub fn size(fd: BorrowedFd<'_>) -> rustix::io::Result<u64> {
    let st = rustix::fs::fstat(fd)?;
    if !is_blk(&st) {
        return Ok(st.st_size as u64);
    }
    unsafe { rustix::ioctl::ioctl(fd, BlkGetSize64::new()) }
}

/// Whether @fd is a spinning disk: BLKROTATIONAL, which asks its queue - a
/// partition's disk's, as sysfs's queue/rotational can't. A file isn't.
pub fn is_rotational(fd: BorrowedFd<'_>) -> bool {
    rustix::fs::fstat(fd).is_ok_and(|st| is_blk(&st)) &&
        unsafe { rustix::ioctl::ioctl(fd, BlkRotational::new()) }.is_ok_and(|r| r != 0)
}

/* BLKGETZONESZ: _IOR(0x12, 132, __u32) */
type BlkGetZoneSz = rustix::ioctl::Getter<{ rustix::ioctl::opcode::read::<u32>(0x12, 132) }, u32>;
/* BLKREPORTZONE: _IOWR(0x12, 130, struct blk_zone_report) */
const BLKREPORTZONE: libc::c_ulong = rustix::ioctl::opcode::read_write::<BlkZoneReport>(0x12, 130) as libc::c_ulong;

/// The BLKREPORTZONE buffer: this header, then the zones.
#[repr(C)]
struct BlkZoneReport {
    sector:   u64,
    nr_zones: u32,
    flags:    u32,
}

#[repr(C)]
struct BlkZone {
    start:    u64,
    len:      u64,
    wp:       u64,
    ty:       u8,
    cond:     u8,
    non_seq:  u8,
    reset:    u8,
    resv:     [u8; 4],
    capacity: u64,
    reserved: [u8; 24],
}

/// @fd's zone size in sectors, if it's a zoned device: BLKGETZONESZ.
pub fn zone_sectors_fd(fd: BorrowedFd<'_>) -> Option<u64> {
    if !rustix::fs::fstat(fd).is_ok_and(|st| is_blk(&st)) {
        return None;
    }
    unsafe { rustix::ioctl::ioctl(fd, BlkGetZoneSz::new()) }.ok().filter(|&n| n != 0).map(u64::from)
}

pub fn zone_sectors(bdev: &BlockDevice) -> Option<u64> {
    zone_sectors_fd(bdev.fd())
}

/// No zone append in userspace; it writes no sequential zone.
pub fn max_zone_append_sectors(_bdev: &BlockDevice) -> u32 {
    0
}

/// No queue in userspace, so no segment limit beyond the bvec table's own.
pub fn max_segments(_bdev: &BlockDevice) -> u16 {
    c::BIO_MAX_VECS as u16
}

/// Userspace has no zone reset, like no zone append.
pub fn zone_reset(_bdev: &BlockDevice, _sector: u64) -> Result<(), BlkStatus> {
    Err(BlkStatus(NonZeroU8::new(c::BLK_STS_NOTSUPP).expect("an error status")))
}

/// Each of @fd's zones, in order, to @f: BLKREPORTZONE. It stops at @f's
/// first error, which it returns; Errno if the report itself fails.
pub fn report_zones_fd<E>(fd: BorrowedFd<'_>, mut f: impl FnMut(Zone) -> Result<(), E>)
    -> Result<Result<(), E>, Errno>
{
    const NR: usize = 4096;

    // a u64 buffer, so the report in it is aligned
    let mut buf = vec![0u64; (size_of::<BlkZoneReport>() + NR * size_of::<BlkZone>()) / 8];
    let report = buf.as_mut_ptr().cast::<BlkZoneReport>();
    let total = size(fd)? >> 9;
    let mut sector = 0;

    while sector < total {
        unsafe { report.write(BlkZoneReport { sector, nr_zones: NR as u32, flags: 0 }) };
        if unsafe { libc::ioctl(fd.as_raw_fd(), BLKREPORTZONE, report) } < 0 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(c::EIO as i32);
            return Err(Errno::new(e).unwrap_or(Errno::EIO));
        }

        let n = unsafe { (*report).nr_zones } as usize;
        if n == 0 {
            break;
        }

        let zones = unsafe { core::slice::from_raw_parts(report.add(1).cast::<BlkZone>(), n) };
        for z in zones {
            let zone = Zone { start: z.start, len: z.len, capacity: z.capacity, ty: ZoneType(z.ty.into()),
                              cond: ZoneCond(z.cond.into()) };
            if let Err(e) = f(zone) {
                return Ok(Err(e));
            }
        }
        sector = zones[n - 1].start + zones[n - 1].len;
    }
    Ok(Ok(()))
}

pub fn report_zones<E>(bdev: &BlockDevice, f: impl FnMut(Zone) -> Result<(), E>) -> Result<Result<(), E>, Errno> {
    report_zones_fd(bdev.fd(), f)
}

/// The device's size, in 512 byte sectors: a file's, or the block device's.
pub fn capacity(bdev: &BlockDevice) -> u64 {
    size(bdev.fd()).expect("the size of an open block device") >> 9
}

/// The smallest IO @bdev takes: a file's block size, or the block device's
/// logical block size.
pub fn logical_block_size(bdev: &BlockDevice) -> u32 {
    let st = bdev.fstat();
    if !is_blk(&st) {
        return st.st_blksize as u32;
    }
    rustix::fs::ioctl_blksszget(bdev.fd()).expect("BLKSSZGET of an open block device")
}

/// The most @bdev discards at once, in sectors - 0: userspace discards
/// nothing.
pub fn max_discard_sectors(_bdev: &BlockDevice) -> u32 {
    0
}

/// Discard @nr_sectors from @sector on @bdev, and wait for it: userspace
/// discards nothing.
pub fn issue_discard(_bdev: &BlockDevice, _sector: u64, _nr_sectors: u64, _gfp: crate::util::alloc::Flags)
    -> Result<(), Errno>
{
    Ok(())
}

pub fn rotational(bdev: &BlockDevice) -> bool {
    is_rotational(bdev.fd())
}

/// Its page cache dropped: userspace has none.
pub fn invalidate(_bdev: &BlockDevice) {}

/// @bio for @bdev: bio_set_dev().
pub fn bio_set_dev(bio: &mut c::bio, bdev: *mut BlockDevice) {
    bio.bi_bdev = bdev;
}

/// The device @bio is for, if it's set: bio_set_dev()'s.
///
/// # Safety
/// @bio's device, if set, is open.
pub unsafe fn bio_bdev<'a>(bio: &c::bio) -> Option<&'a BlockDevice> {
    unsafe { bio.bi_bdev.as_ref() }
}

// ── IO ───────────────────────────────────────────────────────────────────

/// The io_uring IO goes through, from init() - till then, and where there's
/// no io_uring, it's synchronous, by syscall.
static RING: OnceLock<Option<Ring>> = OnceLock::new();

struct Ring {
    ring:    IoUring,
    /* submitters, one at a time on the submission queue */
    sq_lock: Mutex<()>,
    /* bumped as completions are reaped, for a submitter the queue's full for */
    reaped:  EventCount,
}

/// A completion of no bio's: a preflush, linked ahead of its bio's IO.
const NO_BIO: u64 = 0;

/// Userspace's IO set up: an io_uring and the thread completing its bios, or
/// - the kernel has no io_uring, or it's turned off - synchronous IO.
pub fn init() {
    let mut made = false;
    RING.get_or_init(|| {
        made = true;
        let ring = match IoUring::new(256) {
            Ok(ring) => ring,
            Err(e) => {
                eprintln!("bcachefs: no io_uring ({e}): IO will be synchronous");
                return None;
            }
        };
        /*
         * A bio's iovecs are on its submitter's stack, gone once the
         * submission's been made: the kernel has to have read them by then.
         */
        if !ring.params().is_feature_submit_stable() {
            eprintln!("bcachefs: io_uring without IORING_FEAT_SUBMIT_STABLE: IO will be synchronous");
            return None;
        }
        Some(Ring { ring, sq_lock: Mutex::new(()), reaped: EventCount::new() })
    });

    if made && RING.get().is_some_and(Option::is_some) {
        std::thread::Builder::new()
            .name("io_uring_completion".into())
            .spawn(completion_thread)
            .expect("spawning the io_uring completion thread");
    }
}

fn completion_thread() {
    let r = RING.get().and_then(Option::as_ref).expect("an io_uring, if there's a thread for it");

    loop {
        if let Err(e) = r.ring.submit_and_wait(1) {
            /* interrupted, or completions to reap before it takes more: */
            if !retryable(&e) {
                panic!("io_uring_enter() error: {e}");
            }
        }

        for cqe in unsafe { r.ring.completion_shared() } {
            let bio = cqe.user_data() as *mut c::bio;
            if bio.is_null() {
                continue;
            }
            unsafe { complete(bio, cqe.result()) };
        }
        r.reaped.wake();
    }
}

fn retryable(e: &std::io::Error) -> bool {
    use rustix::io::Errno;
    [Errno::INTR, Errno::AGAIN, Errno::BUSY].iter().any(|&r| e.raw_os_error() == Some(r.raw_os_error()))
}

/// @bio's IO done, its result @ret - bytes, or -errno - into its status.
unsafe fn complete(bio: *mut c::bio, ret: i32) {
    unsafe {
        let op = (*bio).bi_opf & ((1 << c::REQ_OP_BITS) - 1);
        let rw = op == c::req_op_REQ_OP_READ || op == c::req_op_REQ_OP_WRITE;

        if if rw { ret != (*bio).bi_iter.bi_size as i32 } else { ret < 0 } {
            (*bio).bi_status = if ret == -(c::ENOSPC as i32) { c::BLK_STS_NOSPC } else { c::BLK_STS_IOERR };
        }
        super::bio::sys::endio(bio);
    }
}

/// @bio's data, as iovecs: its submitter's, till the IO's submitted.
fn iovecs(bio: &c::bio) -> Vec<libc::iovec> {
    let mut iov = Vec::new();
    for chunk in unsafe { Bio::from_raw(bio) }.range() {
        chunk.with_mapped(|p, len| iov.push(libc::iovec { iov_base: p.cast(), iov_len: len }));
    }
    iov
}

/// submit_bio(): its bi_end_io is called when it's done - from the
/// completion thread, or before this returns if the IO's synchronous.
///
/// # Safety
/// @bio is ours, ready, and nothing touches it till its endio.
pub unsafe fn submit_bio(bio: *mut c::bio) {
    match RING.get().and_then(Option::as_ref) {
        Some(r) => unsafe { submit_ring(r, bio) },
        None    => unsafe { submit_sync(bio) },
    }
}

unsafe fn submit_ring(r: &Ring, bio: *mut c::bio) {
    let b = unsafe { &mut *bio };
    let fd = types::Fd(unsafe { bio_bdev(b) }.expect("a bio submitted with no device").fd().as_raw_fd());
    let op = b.bi_opf & ((1 << c::REQ_OP_BITS) - 1);
    let offset = b.bi_iter.bi_sector << 9;
    let iov = iovecs(b);

    let io = match op {
        c::req_op_REQ_OP_READ =>
            opcode::Readv::new(fd, iov.as_ptr(), iov.len() as u32).offset(offset).build(),
        c::req_op_REQ_OP_WRITE =>
            opcode::Writev::new(fd, iov.as_ptr(), iov.len() as u32)
                .offset(offset)
                .rw_flags(if b.bi_opf & c::REQ_FUA != 0 { rustix::io::ReadWriteFlags::SYNC.bits() as i32 } else { 0 })
                .build(),
        c::req_op_REQ_OP_FLUSH => opcode::Fsync::new(fd).build(),
        c::req_op_REQ_OP_DISCARD =>
            opcode::Fallocate::new(fd, b.bi_iter.bi_size.into())
                .offset(offset)
                .mode((rustix::fs::FallocateFlags::PUNCH_HOLE | rustix::fs::FallocateFlags::KEEP_SIZE).bits() as i32)
                .build(),
        _ => panic!("submit_bio(): a bio of op {op}"),
    }.user_data(bio as u64);

    /* A preflush syncs what's written before the IO starts: */
    let preflush = (b.bi_opf & c::REQ_PREFLUSH != 0).then(|| {
        opcode::Fsync::new(fd)
            .flags(types::FsyncFlags::DATASYNC)
            .build()
            .flags(squeue::Flags::IO_LINK)
            .user_data(NO_BIO)
    });

    loop {
        let seen = r.reaped.snapshot();
        {
            let _g = r.sq_lock.lock().expect("io_uring submission lock poisoned");
            let mut sq = unsafe { r.ring.submission_shared() };
            let need = 1 + usize::from(preflush.is_some());
            if sq.capacity() - sq.len() >= need {
                unsafe {
                    if let Some(p) = &preflush {
                        sq.push(p).expect("room for a preflush, checked");
                    }
                    sq.push(&io).expect("room for an IO, checked");
                }
                sq.sync();

                /*
                 * Till the kernel's taken it: the iovecs go when this
                 * returns. Still under the lock, so it's the last entry.
                 */
                loop {
                    if let Err(e) = r.ring.submit() {
                        if !retryable(&e) {
                            panic!("io_uring_enter() submitting: {e}");
                        }
                    }
                    sq.sync();
                    if sq.is_empty() {
                        return;
                    }
                    std::thread::yield_now();
                }
            }
        }
        /* The queue's full: wait for the completion thread to reap */
        let _ = r.reaped.wait(seen, Sleep::UNINTERRUPTIBLE.io());
    }
}

unsafe fn submit_sync(bio: *mut c::bio) {
    let b = unsafe { &mut *bio };
    let fd = unsafe { bio_bdev(b) }.expect("a bio submitted with no device").fd();
    let op = b.bi_opf & ((1 << c::REQ_OP_BITS) - 1);
    let offset = b.bi_iter.bi_sector << 9;

    let preflush = if b.bi_opf & c::REQ_PREFLUSH != 0 { rustix::fs::fdatasync(fd) } else { Ok(()) };
    if let Err(e) = preflush {
        eprintln!("fsync error: {}", std::io::Error::from(e));
        b.bi_status = c::BLK_STS_IOERR;
        unsafe { super::bio::sys::endio(bio) };
        return;
    }

    let ret = match op {
        c::req_op_REQ_OP_READ | c::req_op_REQ_OP_WRITE => {
            let iov = iovecs(b);
            let ret = unsafe {
                if op == c::req_op_REQ_OP_READ {
                    libc::preadv(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32, offset as i64)
                } else {
                    libc::pwritev2(fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32, offset as i64,
                                   if b.bi_opf & c::REQ_FUA != 0 { libc::RWF_SYNC } else { 0 })
                }
            };

            /*
             * A short read is the ordinary result of probing: the device
             * scan reads a superblock off every block device on the
             * machine, and the ones that aren't ours are frequently too
             * small for the read. Saying so is the caller's business -
             * read_super_silent() is called silent because it is meant to
             * be, and it cannot be if the layer under it talks.
             *
             * A negative ret is a real failure and still gets said, once,
             * with its errno. Either way bi_status carries the verdict to
             * whoever asked, which is how the block layer we stand in for
             * does it.
             */
            if ret < 0 {
                let e = std::io::Error::last_os_error();
                eprintln!("IO error: {e}");
                -e.raw_os_error().unwrap_or(c::EIO as i32)
            } else {
                ret as i32
            }
        }
        c::req_op_REQ_OP_FLUSH =>
            rustix::fs::fsync(fd).map_or_else(|e| -e.raw_os_error(), |()| 0),
        c::req_op_REQ_OP_DISCARD =>
            rustix::fs::fallocate(fd, rustix::fs::FallocateFlags::PUNCH_HOLE | rustix::fs::FallocateFlags::KEEP_SIZE,
                                  offset, b.bi_iter.bi_size.into())
                .map_or_else(|e| -e.raw_os_error(), |()| 0),
        _ => panic!("submit_bio(): a bio of op {op}"),
    };

    if (op == c::req_op_REQ_OP_READ || op == c::req_op_REQ_OP_WRITE) &&
        b.bi_opf & c::REQ_FUA != 0 && ret >= 0 && rustix::fs::fdatasync(fd).is_err() {
        eprintln!("fsync error: {}", std::io::Error::last_os_error());
        b.bi_status = c::BLK_STS_IOERR;
    }

    unsafe { complete(bio, ret) };
}

/// @f, as with the block layer's plug held: userspace's has no plug.
pub fn plugged<R>(f: impl FnOnce() -> R) -> R {
    f()
}
