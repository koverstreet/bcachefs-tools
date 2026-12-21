// FUSE mount for bcachefs: fuser's Filesystem trait over the same code the
// kernel driver runs, so a filesystem can be mounted without the module.
//
// Daemonizing: the daemon is this binary run again, with --daemon-fd, not a
// fork: the caller has threads - executors, shrinkers - and fork() keeps only
// the one calling it. The daemon lives as long as the mount, not the process
// that mounted it, so it gets a systemd scope of its own; otherwise stopping
// the caller's scope (xfstests stops one per test) kills it and leaves a dead
// mount.
//
// IO is in whole blocks: a write that isn't block aligned reads the blocks at
// its ends, and writes them back with the new data.
//
// Inodes are the inode cache's, as in the kernel, and the namespace ops are
// InodeInfo's, the kernel driver's own. Each node the kernel holds references
// its inode: FUSE counts lookups, one per entry we hand out, and forget drops
// them. The last reference put evicts the inode, and deletes it if it has no
// links left. FUSE doesn't promise a forget for every node at unmount, so
// destroy() puts whatever's still referenced.
//
// Forget comes whenever the kernel gets round to it, but unlink should free
// space before it returns. So we also count opens, and a file whose last link
// goes with nothing open is let go right away (inode_unlinked()). An open is
// FUSE_LOOKUP then FUSE_OPEN, and an unlink can land in between: that open
// gets ENOENT, as if the unlink had come first.
//
// Node IDs: FUSE names an inode by a 64-bit node ID, and our inode numbers
// aren't unique - a snapshot shares them, and generations, with its origin.
// A root subvolume inode is its own number, so a file handle still resolves
// after eviction. Other inodes get node IDs from a range that's never reused,
// so their stale handles get ESTALE rather than the wrong inode (NodeMap).
// stat() still reports the inode number, as the kernel driver does.
//
// The kernel caches names and attributes for good - every change comes
// through us - except in casefolded directories. There one entry has many
// names, and the dcache compares them exactly: a cached name would outlive a
// change made through another. For the same reason casefolding can't be
// turned on or off here: the kernel would keep the names folded the old way,
// and FUSE can't drop them from inside a request without risking deadlock.
// A chattr comes as an ioctl, whose reply carries no attributes: after one we
// drop the inode's cached attributes (inval_inode(), which takes no lock the
// kernel holds across the ioctl).
//
// The inode flags the VFS acts on are ours to act on: FUSE's kernel side
// doesn't see them. Immutable and append-only refuse what the VFS refuses
// them - may_open(), notify_change(), may_delete(), may_linkat(),
// xattr_permission(), and a filesystem's own write path - each op checking
// with eperm_if(); sync makes a write durable before we reply.
//
// Serving: fuser's event loops, one per cloned /dev/fuse fd. Each is a
// kthread - a coroutine on an executor - waiting for a request in ring_poll()
// on its fd, O_NONBLOCK: a read() that blocked would stall every task on its
// executor. So there's no FUSE without io_uring. EPOLLEXCLUSIVE, so a request
// wakes one loop. The first to end - with the session, or on FUSE_DESTROY -
// ends the rest: stop() cancels the ring_poll() an idle one waits in, and its
// receive ends with ENODEV, fuser's clean end. Each loop holds the filesystem
// by an Arc, so dropping them all shuts it down, before DESTROY is answered.
//
// Unmount: a plain fuse mount never sends FUSE_DESTROY - the daemon finds out
// when /dev/fuse goes dead - so umount returns while we're still shutting
// down, and an fsck or remount right after gets EBUSY. A fuseblk mount (a
// block device source) sends DESTROY and waits for the reply. fuser only
// mounts plain fuse, so for block devices we mount fuseblk ourselves and hand
// fuser the fd. The kernel claims the source device exclusively, so we open
// it noexcl and claim the others ourselves. Image files can't be fuseblk
// sources, and keep the race.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::ffi::{c_long, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use rustix::event::epoll::EventFlags;
use rustix::mount::MountFlags;
use anyhow::Context;

use crate::wrappers::fs::FsExt;
use bcachefs_kernel::c;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::posix::dirent::{DType, RenameMode};
use bcachefs_kernel::posix::inode::InodeUnpacked;
use bcachefs_kernel::posix::inode_format::InodeFlags;
use bcachefs_kernel::posix::dev::dev_t;
use bcachefs_kernel::posix::mode::{umode_t, S_IFDIR};
use bcachefs_kernel::snapshots::{format::BCACHEFS_ROOT_SUBVOL, subvolume::SubvolInum, subvolume};
use bcachefs_kernel::errcode::BchError;
use bcachefs_kernel::fs::{Fs, OpenFs};
use bcachefs_kernel::posix::{dirent, namei, str_hash, inode};
use bcachefs_kernel::posix::io::read_and_wait;
use bcachefs_kernel::posix::xattr::{self, XattrType};
use bcachefs_kernel::posix::inode_info::{InodeInfo, InodeRef, Vfs};

use bcachefs_kernel::os::bio::{io_buf, IoBuf};
use bcachefs_kernel::os::kthread::KthreadRef;
use bcachefs_kernel::os::sched::{ring_poll, ring_supported};
use bcachefs_kernel::os::iattr::{SetAttr, ATTR_ATIME, ATTR_CTIME, ATTR_MTIME};
use bcachefs_kernel::os::time::{timespec, Instant};
use bcachefs_kernel::util::alloc::Flags;
use bcachefs_kernel::util::futex::EventCount;
use bcachefs_kernel::util::sleep::Sleep;
use bcachefs_kernel::util::ioctl::{_IOR, _IOW};
use bcachefs_kernel::util::vstructs::{plain_bytes, read_plain};
use bcachefs_kernel::posix::fileattr::FileattrSet;

use fuser::{
    Config, FileAttr, FileType, Filesystem, MountOption,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyIoctl, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr,
    Request, TimeOrNow, IoctlFlags,
    Errno, FileHandle, FopenFlags, Generation,
    INodeNo, OpenAccMode, OpenFlags, RenameFlags,
    BsdFileFlags, WriteFlags, LockOwner, Notifier,
};

const TTL: Duration = Duration::MAX;

const BCACHEFS_ROOT_INO: u64 = 4096;

/// FS_IOC_GETFLAGS and _SETFLAGS are numbered for a long, but pass an unsigned
/// int.
const FS_IOC_GETFLAGS:   u32 = _IOR::<c_long>(b'f' as u32, 1);
const FS_IOC_SETFLAGS:   u32 = _IOW::<c_long>(b'f' as u32, 2);
const FS_IOC_FSGETXATTR: u32 = _IOR::<c::fsxattr>(b'X' as u32, 31);
const FS_IOC_FSSETXATTR: u32 = _IOW::<c::fsxattr>(b'X' as u32, 32);

/// What dirent::readdir() emits to, for a readdir: @reply.
struct FuseDir<'r> {
    pos:   u64,
    reply: &'r mut ReplyDirectory,
}

impl dirent::DirEmit for FuseDir<'_> {
    fn pos(&self) -> u64 {
        self.pos
    }

    fn set_pos(&mut self, pos: u64) {
        self.pos = pos;
    }

    fn emit(&mut self, name: &[u8], pos: u64, ino: u64, d_type: DType) -> bool {
        // A fuse dirent's offset field is the cookie to resume the listing
        // *after* that entry; pos is the entry's own dirent offset
        // (dir_emit() sets ctx->pos before emitting). If we reject on a
        // full reply buffer, ctx->pos never advances past this entry and the
        // next readdir re-reads it.
        let full = self.reply.add(INodeNo(ino), pos + 1, dtype_to_filetype(d_type), OsStr::from_bytes(name));
        !full
    }
}

fn dtype_to_filetype(dtype: DType) -> FileType {
    match dtype {
        DType::dir  => FileType::Directory,
        DType::reg  => FileType::RegularFile,
        DType::lnk  => FileType::Symlink,
        DType::blk  => FileType::BlockDevice,
        DType::chr  => FileType::CharDevice,
        DType::fifo => FileType::NamedPipe,
        DType::sock => FileType::Socket,
        _           => FileType::RegularFile,
    }
}

/// Bytes the daemonising child sends its parent over the sync pipe.
///
/// The parent cannot see the child's stderr once it's opened the filesystem --
/// daemon mode sends it to /dev/null, deliberately, since 8d2ea5aef1 -- so
/// anything it is to report has to come through here. Reporting every failure
/// as a FUSE problem sends people looking in the wrong place.
const CHILD_OK: u8            = 0;
const CHILD_ERR_FS_START: u8  = 1;
const CHILD_ERR_MOUNT: u8     = 2;
/// After start, before serving: the filesystem is up but nothing ever served it.
const CHILD_ERR_SETUP: u8     = 3;
const CHILD_ERR_OPEN: u8      = 4;

/// Bounded well under a pipe buffer so the child never blocks writing it, even
/// if the parent is slow to read.
const CHILD_MSG_MAX: usize = 512;

/// Report a stage, and for a failure why, in one write. Truncated on a
/// character boundary: the parent decodes it as UTF-8.
fn signal_parent(fd: OwnedFd, stage: u8, reason: &str) {
    let end = (0..=CHILD_MSG_MAX.min(reason.len())).rev().find(|&i| reason.is_char_boundary(i)).unwrap_or(0);
    let reason = &reason[..end];
    let _ = File::from(fd).write_all(&[&[stage], reason.as_bytes()].concat());
}

/// Reply to a getxattr or listxattr: with @size 0, the length alone - else
/// all of @data, ERANGE if that's past @size.
fn reply_xattr(reply: ReplyXattr, size: u32,
               get: impl FnOnce(Option<&mut [u8]>) -> Result<usize, BchError>) {
    let mut buf = vec![0; size as usize];
    match get((size != 0).then_some(&mut buf[..])) {
        Err(e) => reply.error(e.errno()),
        Ok(len) if size == 0 => reply.size(len as u32),
        Ok(len) => reply.data(&buf[..len]),
    }
}

enum XattrName<'a> {
    Stored(XattrType, &'a OsStr),
    Opt { name: &'a [u8], effective: bool },
}

fn xattr_name(name: &OsStr) -> Result<XattrName<'_>, Errno> {
    let name = name.as_bytes();
    if let Some(name) = name.strip_prefix(xattr::OPT_PREFIX.to_bytes()) {
        return Ok(XattrName::Opt { name, effective: false });
    }
    if let Some(name) = name.strip_prefix(xattr::OPT_EFFECTIVE_PREFIX.to_bytes()) {
        return Ok(XattrName::Opt { name, effective: true });
    }
    XattrType::from_name(name)
        .filter(|(ty, _)| [XattrType::USER, XattrType::TRUSTED, XattrType::SECURITY].contains(ty))
        .map(|(ty, n)| XattrName::Stored(ty, OsStr::from_bytes(n)))
        .ok_or(Errno::EOPNOTSUPP)
}

fn fuse_create_inode(
    fs:    &Fs,
    req:   &Request,
    dir:   &InodeInfo,
    name:  &OsStr,
    mode:  umode_t,
    rdev:  dev_t,
    umask: u32,
) -> Result<InodeRef, BchError> {
    let umask = fs.opts().acl.get().then_some(umode_t(umask as u16));
    dir.create(inode::Owner::stored(req.uid(), req.gid()), Some(name), mode, rdev, umask,
               SubvolInum::default(), namei::CreateFlags::empty(), |_, _, _, _| Ok(()))
}

/// Shrinking a file: zero the rest of the block the new EOF falls in, then drop
/// everything past it. The kernel's own truncate zeroes that tail in the page
/// cache; without it, truncating down and back up reads the old bytes again
/// (xfstests generic/029). Growing needs only the new i_size, which setattr
/// writes. @bi is the inode as it is.
fn fuse_truncate(inode: &InodeInfo, bi: &InodeUnpacked, new_size: u64) -> Result<(), BchError> {
    if new_size >= bi.bi_size {
        return Ok(());
    }

    let fs = inode.fs();
    let inum = inode.inum();
    let block_size = fs.block_bytes();
    let tail = (new_size & (block_size - 1)) as usize;
    if tail != 0 {
        let block_start = new_size - tail as u64;
        let mut buf = io_buf(block_size as usize, Flags::empty())?;
        read_and_wait(fs, inum, block_start, bi, &mut buf)?;

        if buf[tail..].iter().any(|&b| b != 0) {
            buf[tail..].fill(0);
            inode.write_buf(block_start, buf, new_size)?;
        }
    }

    inode.v.set_size(new_size);
    inode.truncate_extents(new_size)
}

/// touch_atime(), for a read or readdir that reached us. @bi is the inode as
/// the caller already has it, so that the usual case - no update due - costs
/// no transaction; the decision is made again on the current inode inside it.
/// Failure doesn't fail the read, any more than it does in the kernel.
fn fuse_touch_atime(opts: AtimeOpts, inode: &InodeInfo, bi: &InodeUnpacked) {
    let fs = inode.fs();
    if !opts.needs_update(fs, bi, fs.current_time()) {
        return;
    }

    let ret = inode.update_lock().write_inode_if(ATTR_ATIME, |_, bi| {
        let now = fs.current_time();
        let update = opts.needs_update(fs, bi, now);
        if update {
            bi.bi_atime = now;
        }
        Ok(update)
    });
    if let Err(e) = ret {
        eprintln!("fusemount: updating atime of inode {}: {}", inode.inum().inum, e);
    }
}

/// The block-aligned span covering @len bytes at @offset: where it starts,
/// @offset's distance into it, and its length.
fn block_span(offset: u64, len: usize, block_size: u64) -> (u64, usize, usize) {
    let start = offset & !(block_size - 1);
    let end = (offset + len as u64).next_multiple_of(block_size);
    (start, (offset - start) as usize, (end - start) as usize)
}

/// fuse marks every inode S_NOATIME when it has no writeback cache (we don't
/// use it), so the kernel never updates atime: it's ours, on the reads and
/// readdirs that reach us, by the rules of the kernel's atime_needs_update().
/// A read the kernel serves from its page cache never reaches us, so atime can
/// lag behind those.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AtimeMode {
    Never,
    Relative,
    Strict,
}

#[derive(Clone, Copy, Debug)]
struct AtimeOpts {
    mode:       AtimeMode,
    nodiratime: bool,
}

impl AtimeOpts {
    /// relatime unless told otherwise, as for a kernel mount:
    fn from_ms_flags(flags: MountFlags) -> Self {
        let mode = if flags.intersects(MountFlags::NOATIME | MountFlags::RDONLY) {
            AtimeMode::Never
        } else if flags.contains(MountFlags::STRICTATIME) {
            AtimeMode::Strict
        } else {
            AtimeMode::Relative
        };
        AtimeOpts { mode, nodiratime: flags.contains(MountFlags::NODIRATIME) }
    }

    /// atime_needs_update() and relatime_need_update(): with relatime, only
    /// when atime isn't already after the last change, or is a day old.
    fn needs_update(&self, fs: &Fs, bi: &InodeUnpacked, now: u64) -> bool {
        let is_dir = bi.bi_mode.is_dir();
        if is_dir && self.nodiratime {
            return false;
        }

        let (atime, now) = (bi.bi_atime as i64, now as i64);
        match self.mode {
            AtimeMode::Never    => false,
            AtimeMode::Strict   => atime != now,
            AtimeMode::Relative =>
                atime <= bi.bi_mtime as i64 ||
                atime <= bi.bi_ctime as i64 ||
                fs.time_to_timespec(now).tv_sec - fs.time_to_timespec(atime).tv_sec >= 24 * 60 * 60,
        }
    }
}

/// Where node IDs start for inodes that can't be their own inode number: those
/// in other subvolumes - a snapshot shares inode numbers with its origin - and
/// root subvolume inodes whose number is taken. Inode allocation stays below
/// 2^63 today (cursor_idx_min_max()), so the ranges don't meet in practice;
/// NodeMap doesn't depend on it.
const ALT_NODE_BASE: u64 = 1 << 63;

/// A node ID the kernel holds: the inode it stands for, and FUSE's lookup count
/// - one per entry we hand out, dropped by forget.
struct NodeRef<I> {
    inum:    SubvolInum,
    inode:   Option<I>,
    nlookup: u64,
    /// Open files on it: open() and create() to release(). An unlinked inode
    /// is let go when the last link and the last open are both gone, as the
    /// kernel's iput() does - not when the kernel gets round to forgetting it.
    opens:   u64,
}

/// Node IDs - the kernel's name for an inode - and the inodes they stand for.
///
/// A root subvolume inode is its own inode number (the root, 4096, is node 1),
/// so a node ID that has been forgotten - a file handle, after eviction -
/// still resolves. Every other inode gets an alternate from a counter that
/// starts at ALT_NODE_BASE and never goes back: a forgotten alternate is
/// stale, and can never come to stand for a different inode.
///
/// A node references its inode until its last forget - or, with no links left
/// and nothing open, until it's unlinked, after which it stands for nothing
/// (ENOENT) and its inode number may be another inode's. What put(),
/// release(), unlinked() and drain() hand back the caller puts with the lock
/// dropped: the last put evicts.
///
/// @I is a reference to an inode: InodeRef, but for the tests here.
struct NodeMap<I = InodeRef> {
    by_node:  HashMap<u64, NodeRef<I>>,
    by_inum:  HashMap<SubvolInum, u64>,
    next_alt: u64,
    /// Root subvolume inodes at or above ALT_NODE_BASE that were given their
    /// own number: they keep it, and the alternate counter skips it.
    high_own: HashSet<u64>,
}

impl<I: Clone> NodeMap<I> {
    fn new() -> Self {
        NodeMap {
            by_node:  HashMap::new(),
            by_inum:  HashMap::new(),
            next_alt: ALT_NODE_BASE,
            high_own: HashSet::new(),
        }
    }

    fn resolve(&self, node: u64) -> Result<SubvolInum, Errno> {
        match self.by_node.get(&node) {
            Some(NodeRef { inum, inode: Some(_), .. }) => return Ok(*inum),
            Some(_) => return Err(Errno::ENOENT),
            None => {}
        }
        if self.is_alt(node) {
            return Err(Errno::ESTALE);
        }
        Ok(SubvolInum {
            subvol: BCACHEFS_ROOT_SUBVOL,
            inum:   if node == 1 { BCACHEFS_ROOT_INO } else { node },
        })
    }

    fn held(&self, node: u64) -> Option<I> {
        self.by_node.get(&node)?.inode.clone()
    }

    fn is_alt(&self, node: u64) -> bool {
        (ALT_NODE_BASE..self.next_alt).contains(&node) && !self.high_own.contains(&node)
    }

    fn get(&mut self, inum: SubvolInum, inode: I) -> u64 {
        let node = match self.by_inum.get(&inum) {
            Some(&node) => node,
            None => {
                let node = self.own_node(inum).unwrap_or_else(|| self.alloc_alt());
                self.by_inum.insert(inum, node);
                self.by_node.insert(node, NodeRef { inum, inode: Some(inode), nlookup: 0, opens: 0 });
                node
            }
        };
        self.by_node.get_mut(&node).unwrap().nlookup += 1;
        node
    }

    /// @inum's own inode number as its node ID, if it can have it.
    fn own_node(&mut self, inum: SubvolInum) -> Option<u64> {
        if inum.subvol != BCACHEFS_ROOT_SUBVOL {
            return None;
        }
        let node = if inum.inum == BCACHEFS_ROOT_INO { 1 } else { inum.inum };
        // Still a live node for an inode deleted under it, whose number this
        // one now has: see deleted()
        if self.is_alt(node) || self.by_node.contains_key(&node) {
            return None;
        }
        if node >= ALT_NODE_BASE {
            self.high_own.insert(node);
        }
        Some(node)
    }

    fn alloc_alt(&mut self) -> u64 {
        while self.high_own.contains(&self.next_alt) {
            self.next_alt += 1;
        }
        self.next_alt += 1;
        self.next_alt - 1
    }

    fn put(&mut self, node: u64, nlookup: u64) -> Option<I> {
        let r = self.by_node.get_mut(&node)?;
        r.nlookup = r.nlookup.saturating_sub(nlookup);
        if r.nlookup != 0 {
            return None;
        }
        let r = self.by_node.remove(&node)?;
        let inode = r.inode?;
        self.by_inum.remove(&r.inum);
        Some(inode)
    }

    /// An open file on @node, counted until release(). False if its inode has
    /// been let go - unlinked between the open's FUSE_LOOKUP and its
    /// FUSE_OPEN: see unlinked().
    fn open(&mut self, node: u64) -> bool {
        match self.by_node.get_mut(&node) {
            Some(NodeRef { inode: None, .. }) => false,
            Some(r) => { r.opens += 1; true }
            None => true,
        }
    }

    /// An open file on @node closed: its inode, if that was the last.
    fn release(&mut self, node: u64) -> Option<I> {
        let r = self.by_node.get_mut(&node)?;
        r.opens = r.opens.saturating_sub(1);
        if r.opens == 0 { r.inode.clone() } else { None }
    }

    fn unlinked(&mut self, inum: SubvolInum) -> Option<I> {
        let r = self.by_node.get_mut(self.by_inum.get(&inum)?)?;
        if r.opens != 0 {
            return None;
        }
        let inode = r.inode.take();
        self.by_inum.remove(&inum);
        inode
    }

    fn drain(&mut self) -> Vec<I> {
        self.by_inum.clear();
        self.by_node.drain().filter_map(|(_, r)| r.inode).collect()
    }
}

/// An error, as a handler replies with it.
trait ReplyErr {
    fn errno(self) -> Errno;
}

impl ReplyErr for Errno {
    fn errno(self) -> Errno { self }
}

/// The standard errno at the root of the bcachefs error hierarchy.
impl ReplyErr for BchError {
    fn errno(self) -> Errno { Errno::from_i32(BchError::errno(&self).get().into()) }
}

/// An I/O buffer of @len bytes.
fn alloc_buf(len: usize) -> Result<IoBuf, Errno> {
    io_buf(len, Flags::empty()).map_err(|_| Errno::ENOMEM)
}

/// In a handler: @r's value, or reply with its error and return.
macro_rules! or_reply {
    ($reply:expr, $r:expr) => {
        match $r {
            Ok(v)  => v,
            Err(e) => { $reply.error(ReplyErr::errno(e)); return; }
        }
    };
}

/// Reply to a request that answers nothing but whether it worked.
fn reply_empty(reply: ReplyEmpty, r: Result<(), impl ReplyErr>) {
    match r {
        Ok(())  => reply.ok(),
        Err(e)  => reply.error(e.errno()),
    }
}

struct BcachefsFs {
    /// Shut down (OpenFs's Drop: exit()) exactly once on every path:
    /// destroy() takes it, and if the mount fails before fuser hands us to a
    /// FilesystemHolder - whose Drop calls destroy() - it goes down with us.
    fs: Option<OpenFs>,
    /// Write end of a pipe used to signal the parent process that the
    /// FUSE mount is established. Written in init(), None in foreground mode.
    signal_fd: Option<OwnedFd>,
    /// The node IDs the kernel holds: see "Inode lifetime".
    nodes: Mutex<NodeMap>,
    atime: AtimeOpts,
    /// Our locks and claims on the devices (lock_devices(), claim_devices()):
    /// let go in destroy(), with the filesystem shut down, so they're free by
    /// the time umount returns - not when the process gets round to exiting.
    held: Vec<File>,
    /// The session's, once there is one: fuse_serve()
    notifier: Arc<OnceLock<Notifier>>,
}

// Safety: bch_fs is internally synchronized with its own locking.
unsafe impl Send for BcachefsFs {}
unsafe impl Sync for BcachefsFs {}

impl BcachefsFs {
    fn fs(&self) -> &Fs {
        self.fs.as_ref().expect("fuse request after destroy()")
    }

    /// The inode a node ID from the kernel stands for.
    fn resolve(&self, node: INodeNo) -> Result<SubvolInum, Errno> {
        self.nodes.lock().unwrap().resolve(node.0)
    }

    fn inode(&self, node: INodeNo) -> Result<InodeRef, Errno> {
        let inum = {
            let nodes = self.nodes.lock().unwrap();
            if let Some(inode) = nodes.held(node.0) {
                return Ok(inode);
            }
            nodes.resolve(node.0)?
        };
        InodeInfo::get(self.fs(), inum).map_err(ReplyErr::errno)
    }

    fn xattr_set(&self, inode: &InodeInfo, name: &OsStr, value: Option<&[u8]>, flags: i32)
        -> Result<(), Errno>
    {
        match xattr_name(name)? {
            XattrName::Opt { name: b"casefold", effective: false } => return Err(Errno::EOPNOTSUPP),
            XattrName::Stored(ty, name) => xattr::stored_set(inode, ty, name, value, flags),
            XattrName::Opt { name, effective: false } =>
                xattr::bcachefs_set(inode, name, value, || self.parent_inode(inode)),
            // Nothing, as the kernel's: xattrs in this namespace are inherited
            XattrName::Opt { effective: true, .. } => Ok(()),
        }.map_err(ReplyErr::errno)
    }

    fn fileattr_set(&self, inode: &InodeInfo, set: FileattrSet) -> Result<(), Errno> {
        let casefold = |flags: u32| flags & c::FS_CASEFOLD_FL != 0;
        if matches!(set, FileattrSet::Flags(f) if casefold(f) != casefold(inode.fileattr().flags)) {
            return Err(Errno::EOPNOTSUPP);
        }
        inode.fileattr_set(set).map_err(ReplyErr::errno)
    }

    fn parent_inode(&self, inode: &InodeInfo) -> Result<Option<InodeUnpacked>, BchError> {
        if inode.inum() == SubvolInum::ROOT {
            return Ok(None);
        }
        Ok(Some(InodeInfo::get(self.fs(), inode.parent())?.inode()))
    }

    fn reply_entry(&self, reply: ReplyEntry, dir: &InodeInfo, inode: InodeRef) {
        let bi = or_reply!(reply, inode::find_by_inum(self.fs(), inode.inum()));
        let node = INodeNo(self.nodes.lock().unwrap().get(inode.inum(), inode));
        reply.entry_with_nodeid(node, &self.entry_ttl(dir), &self.inode_to_attr(&bi),
                                Generation(bi.bi_generation as u64));
    }

    fn entry_ttl(&self, dir: &InodeInfo) -> Duration {
        match dir.inode().casefold(self.fs()) {
            true  => Duration::ZERO,
            false => TTL,
        }
    }

    fn subvol_writable(&self, subvol: u32) -> Result<(), Errno> {
        subvolume::is_ro(self.fs(), subvol).map_err(ReplyErr::errno)
    }

    fn attrs_changed(&self, ino: INodeNo) {
        if let Some(n) = self.notifier.get() {
            let _ = n.inval_inode(ino, -1, 0);
        }
    }

    fn eperm_if(inode: &InodeInfo, flags: InodeFlags) -> Result<(), Errno> {
        match inode.ei_inode.bi_flags.get().flags().intersects(flags) {
            true  => Err(Errno::EPERM),
            false => Ok(()),
        }
    }

    fn node_put(&self, node: INodeNo, nlookup: u64) {
        // put with the lock dropped: it may evict
        let unreferenced = self.nodes.lock().unwrap().put(node.0, nlookup);
        drop(unreferenced);
    }

    fn inode_unlinked(&self, inode: InodeRef) {
        let bi = inode.inode();
        if bi.nlink() != 0 || bi.is_dir() {
            return;
        }

        // put with the lock dropped: it may evict
        let let_go = self.nodes.lock().unwrap().unlinked(inode.inum());
        drop(let_go);
    }

    fn inode_to_attr(&self, bi: &InodeUnpacked) -> FileAttr {
        let fs = self.fs();
        let time = |t: u64| ts_to_systime(fs.time_to_timespec(t as i64));

        FileAttr {
            ino: INodeNo(bi.bi_inum),
            size: bi.bi_size,
            blocks: bi.bi_sectors,
            atime: time(bi.bi_atime),
            mtime: time(bi.bi_mtime),
            ctime: time(bi.bi_ctime),
            crtime: UNIX_EPOCH,
            kind: dtype_to_filetype(bi.bi_mode.d_type()),
            perm: bi.bi_mode.0 & 0o7777,
            nlink: bi.nlink(),
            uid: bi.bi_uid,
            gid: bi.bi_gid,
            rdev: bi.rdev().to_user() as u32,
            blksize: fs.block_bytes() as u32,
            flags: 0,
        }
    }
}

/// Times before 1970 are valid on bcachefs: a timespec's tv_sec is then
/// negative, with tv_nsec still counting forwards from it.
// tv_nsec is a long, 32 bits on some targets (i586): the cast isn't a no-op there
#[allow(clippy::unnecessary_cast)]
fn ts_to_systime(ts: c::timespec64) -> SystemTime {
    let nsec = Duration::from_nanos(ts.tv_nsec as u64);
    if ts.tv_sec >= 0 {
        UNIX_EPOCH + Duration::from_secs(ts.tv_sec as u64) + nsec
    } else {
        UNIX_EPOCH - Duration::from_secs((ts.tv_sec as i64).unsigned_abs()) + nsec
    }
}

fn systime_to_ts(t: SystemTime) -> c::timespec64 {
    let (sec, nsec) = match t.duration_since(UNIX_EPOCH) {
        Ok(d)  => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            match d.subsec_nanos() {
                0 => (-(d.as_secs() as i64), 0),
                n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
            }
        }
    };
    c::timespec64 { tv_sec: sec as _, tv_nsec: nsec as _ }
}

impl Filesystem for BcachefsFs {
    fn init(&mut self, _req: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
        // File handles (NFS export, open_by_handle_at()) outlive the kernel's
        // inode cache. Without this the kernel can only resolve a handle
        // whose inode is still cached, and returns ESTALE otherwise; with it,
        // it asks us - a lookup of "." or ".." in the handle's inode, see
        // lookup().
        if let Err(unsupported) = config.add_capabilities(fuser::InitFlags::FUSE_EXPORT_SUPPORT) {
            eprintln!("bcachefs fuse: kernel lacks {unsupported:?}: file handles go stale \
                       once their inode leaves the cache");
        }
        // With ACLs, a create's mode is masked by the directory's default ACL
        // or, with none, by the umask - ours to apply, as the kernel's
        // posix_acl_create() does. Without this the kernel masks it first, and
        // a default ACL can't grant what the umask took.
        if self.fs().opts().acl.get() {
            if let Err(unsupported) = config.add_capabilities(fuser::InitFlags::FUSE_DONT_MASK) {
                eprintln!("bcachefs fuse: kernel lacks {unsupported:?}: the umask masks a new \
                           inode's mode even where a default ACL says otherwise");
            }
        }
        // Signal parent that mount is established - out of the caller's
        // session first, as a daemon
        if let Some(fd) = self.signal_fd.take() {
            let _ = rustix::process::setsid();
            signal_parent(fd, CHILD_OK, "");
        }
        Ok(())
    }

    fn destroy(&mut self) {
        let referenced = self.nodes.lock().unwrap().drain();
        drop(referenced);

        self.fs = None;
        self.held.clear();
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.node_put(ino, nlookup);
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let dir = or_reply!(reply, self.inode(parent));

        let fs = self.fs();
        let lookup = match name.as_bytes() {
            // Only sent to resolve a file handle (FUSE_EXPORT_SUPPORT, see
            // init()); there are no dirents for them. The parent is
            // get_parent()'s: a subvolume root's is in its parent
            // subvolume.
            b"." => Ok(dir.clone()),
            b".." if dir.inum() == SubvolInum::ROOT => Ok(dir.clone()),
            b".." => InodeInfo::get(fs, dir.parent()),
            _ => dir.lookup(name),
        };

        match lookup {
            Ok(inode) => self.reply_entry(reply, &dir, inode),
            // A negative entry, kept as long as a name would be
            Err(e) if e.matches(bcachefs_kernel::util::errno::Errno::ENOENT) => {
                let attr = FileAttr {
                    ino: INodeNo(0),
                    size: 0, blocks: 0,
                    atime: UNIX_EPOCH, mtime: UNIX_EPOCH,
                    ctime: UNIX_EPOCH, crtime: UNIX_EPOCH,
                    kind: FileType::RegularFile, perm: 0,
                    nlink: 0, uid: 0, gid: 0, rdev: 0,
                    blksize: 0, flags: 0,
                };
                reply.entry(&self.entry_ttl(&dir), &attr, Generation(0));
            }
            Err(e) => reply.error(e.errno()),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let inum = or_reply!(reply, self.resolve(ino));
        let bi = or_reply!(reply, inode::find_by_inum(self.fs(), inum));
        reply.attr(&TTL, &self.inode_to_attr(&bi));
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let inode = or_reply!(reply, self.inode(ino));
        or_reply!(reply, self.subvol_writable(inode.inum().subvol));

        let touch = mode.is_none() && uid.is_none() && gid.is_none() && size.is_none() &&
            ![&atime, &mtime].iter().any(|t| matches!(t, Some(TimeOrNow::SpecificTime(_))));
        or_reply!(reply, Self::eperm_if(&inode, match touch {
            true  => InodeFlags::immutable,
            false => InodeFlags::immutable | InodeFlags::append,
        }));

        let fs = self.fs();
        let now = timespec(Instant::now());
        let time = |t: TimeOrNow| match t {
            TimeOrNow::Now             => now,
            TimeOrNow::SpecificTime(t) => systime_to_ts(t),
        };
        let mut attr = SetAttr {
            uid,
            gid,
            size,
            mode:  mode.map(|mode| umode_t(mode as u16)),
            atime: atime.map(time),
            mtime: mtime.map(time),
            // Every attribute change is a status change. The kernel only
            // sends a ctime with the writeback cache, so it's ours to set:
            ctime: Some(ctime.map_or(now, systime_to_ts)),
        };

        if let Some(size) = size {
            // A size change modifies the file: truncate(2) sends only the
            // size, and leaves mtime to us as it does to a kernel filesystem.
            // Asked before truncating, which already changes it.
            let bi = or_reply!(reply, inode::find_by_inum(fs, inode.inum()));
            if bi.bi_size != size {
                attr.mtime.get_or_insert(now);
            }
            or_reply!(reply, fuse_truncate(&inode, &bi, size));
        }

        or_reply!(reply, inode.setattr_nonsize(&attr));
        reply.attr(&TTL, &self.inode_to_attr(&inode.inode()));
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let inum = or_reply!(reply, self.resolve(ino));

        let fs = self.fs();
        let bi = or_reply!(reply, inode::find_by_inum(fs, inum));
        let size = bi.bi_size as usize;
        let mut buf = or_reply!(reply, alloc_buf(size.next_multiple_of(fs.block_bytes() as usize)));
        or_reply!(reply, read_and_wait(fs, inum, 0, &bi, &mut buf));

        let end = buf[..size].iter().position(|&b| b == 0).unwrap_or(size);
        reply.data(&buf[..end]);
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let dir = or_reply!(reply, self.inode(parent));
        or_reply!(reply, Self::eperm_if(&dir, InodeFlags::immutable));
        let inode = or_reply!(reply, fuse_create_inode(self.fs(), req, &dir, name, umode_t(mode as u16),
                                                       dev_t::from_user(rdev as u64), umask));
        self.reply_entry(reply, &dir, inode);
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        self.mknod(req, parent, name, mode | S_IFDIR.0 as u32, umask, 0, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let dir = or_reply!(reply, self.inode(parent));
        let inode = or_reply!(reply, dir.lookup(name));
        or_reply!(reply, Self::eperm_if(&dir, InodeFlags::immutable | InodeFlags::append).and(Self::eperm_if(&inode, InodeFlags::immutable | InodeFlags::append)));

        or_reply!(reply, dir.unlink(&inode, name, false));
        self.inode_unlinked(inode);
        reply.ok()
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.unlink(req, parent, name, reply);
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        link: &Path,
        reply: ReplyEntry,
    ) {
        let dir = or_reply!(reply, self.inode(parent));
        or_reply!(reply, Self::eperm_if(&dir, InodeFlags::immutable));
        let owner = inode::Owner::stored(req.uid(), req.gid());

        let inode = or_reply!(reply, dir.symlink(owner, name, link.as_os_str().as_bytes(), |_, _, _, _| Ok(())));
        self.reply_entry(reply, &dir, inode);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let src_dir = or_reply!(reply, self.inode(parent));
        let dst_dir = or_reply!(reply, self.inode(newparent));

        if flags.contains(RenameFlags::RENAME_WHITEOUT) {
            reply.error(Errno::EINVAL);
            return;
        }

        // The inodes, and the mode, as the kernel's rename() has them. The
        // kernel holds both directories locked for the whole request, so the
        // target can't appear or vanish between these lookups and the rename.
        let src_inode = or_reply!(reply, src_dir.lookup(name));
        let dst_inode = match dst_dir.lookup(newname) {
            Ok(inode) => Some(inode),
            Err(e) if e.matches(bcachefs_kernel::util::errno::Errno::ENOENT) => None,
            Err(e) => { reply.error(e.errno()); return; }
        };
        let mode = or_reply!(reply, match (flags.contains(RenameFlags::RENAME_EXCHANGE), dst_inode.is_some()) {
            (true, true)   => Ok(RenameMode::BCH_RENAME_EXCHANGE),
            (true, false)  => Err(Errno::ENOENT),
            (false, true) if flags.contains(RenameFlags::RENAME_NOREPLACE) => Err(Errno::EEXIST),
            (false, true)  => Ok(RenameMode::BCH_RENAME_OVERWRITE),
            (false, false) => Ok(RenameMode::BCH_RENAME),
        });
        let dst_dir_flags = match dst_inode {
            Some(_) => InodeFlags::immutable | InodeFlags::append,
            None    => InodeFlags::immutable,
        };
        or_reply!(reply, Self::eperm_if(&src_dir, InodeFlags::immutable | InodeFlags::append)
            .and(Self::eperm_if(&src_inode, InodeFlags::immutable | InodeFlags::append))
            .and(Self::eperm_if(&dst_dir, dst_dir_flags))
            .and(dst_inode.as_deref().map_or(Ok(()), |i| Self::eperm_if(i, InodeFlags::immutable | InodeFlags::append))));

        or_reply!(reply, src_dir.rename(name, &src_inode, &dst_dir, newname, dst_inode.as_deref(), mode, None));
        if let (RenameMode::BCH_RENAME_OVERWRITE, Some(dst_inode)) = (mode, dst_inode) {
            self.inode_unlinked(dst_inode);
        }
        reply.ok()
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let inode = or_reply!(reply, self.inode(ino));
        let dir = or_reply!(reply, self.inode(newparent));
        or_reply!(reply, Self::eperm_if(&inode, InodeFlags::immutable | InodeFlags::append).and(Self::eperm_if(&dir, InodeFlags::immutable)));

        or_reply!(reply, inode.link(&dir, newname));
        self.reply_entry(reply, &dir, inode);
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let writing = flags.acc_mode() != OpenAccMode::O_RDONLY;
        let has = |f: rustix::fs::OFlags| flags.0 & f.bits() as i32 != 0;
        if writing || has(rustix::fs::OFlags::TRUNC) {
            let inode = or_reply!(reply, self.inode(ino));
            or_reply!(reply, self.subvol_writable(inode.inum().subvol));
            or_reply!(reply, Self::eperm_if(&inode, InodeFlags::immutable));
            if has(rustix::fs::OFlags::TRUNC) || !has(rustix::fs::OFlags::APPEND) {
                or_reply!(reply, Self::eperm_if(&inode, InodeFlags::append));
            }
        }

        // A read the page cache answers never reaches us to update atime
        // (see AtimeOpts). strictatime asks for every access, so there let
        // the kernel drop the cache at open: at least each open's reads do.
        let flags = if self.atime.mode == AtimeMode::Strict {
            FopenFlags::empty()
        } else {
            FopenFlags::FOPEN_KEEP_CACHE
        };

        // Counted, so an unlink doesn't delete it under us: see inode_unlinked()
        if !self.nodes.lock().unwrap().open(ino.0) {
            reply.error(Errno::ENOENT);
            return;
        }
        reply.opened(FileHandle(0), flags);
    }

    fn release(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _flags: OpenFlags,
               _lock_owner: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        // The last open of an inode with no links left: it goes now
        let last = self.nodes.lock().unwrap().release(ino.0);
        if let Some(inode) = last {
            self.inode_unlinked(inode);
        }
        reply.ok();
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let inode = or_reply!(reply, self.inode(ino));
        let inum = inode.inum();
        let size = size as usize;

        let fs = self.fs();
        let bi = inode.inode();

        // Even a read at EOF, as filemap_read()'s file_accessed():
        fuse_touch_atime(self.atime, &inode, &bi);

        let end = std::cmp::min(inode.v.size(), offset + size as u64);
        if end <= offset {
            reply.data(&[]);
            return;
        }
        let read_size = (end - offset) as usize;

        let (start, pad_start, len) = block_span(offset, read_size, fs.block_bytes());
        let mut buf = or_reply!(reply, alloc_buf(len));
        or_reply!(reply, read_and_wait(fs, inum, start, &bi, &mut buf));

        reply.data(&buf[pad_start..pad_start + read_size]);
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let inode = or_reply!(reply, self.inode(ino));
        or_reply!(reply, Self::eperm_if(&inode, InodeFlags::immutable));
        let inum = inode.inum();
        let size = data.len();

        let fs = self.fs();
        let bi = inode.inode();

        let block_size = fs.block_bytes() as usize;
        let (start, pad_start, len) = block_span(offset, size, fs.block_bytes());
        let mut buf = or_reply!(reply, alloc_buf(len));

        // RMW: read partial start block
        if pad_start > 0 {
            or_reply!(reply, read_and_wait(fs, inum, start, &bi, &mut buf[..block_size]));
        }

        // RMW: read partial end block (if different from start)
        let pad_end = len - pad_start - size;
        if pad_end > 0 && !(pad_start > 0 && len == block_size) {
            let end_block = len - block_size;
            or_reply!(reply, read_and_wait(fs, inum, start + end_block as u64, &bi, &mut buf[end_block..]));
        }

        // Overlay user data
        buf[pad_start..pad_start + size].copy_from_slice(data);

        // Write aligned buffer. new_i_size is the file's size after the write,
        // not where this write ends: write() drops whatever of the buffer
        // lies past it, and a write into the middle of the file would lose the
        // rest of its last block (stored as a short inline extent).
        let new_i_size = std::cmp::max(inode.v.size(), offset + size as u64);
        or_reply!(reply, inode.write_buf(start, buf, new_i_size));

        let now = fs.current_time();
        if bi.bi_mtime != now || bi.bi_ctime != now {
            or_reply!(reply, inode.update_lock().write_inode(ATTR_MTIME | ATTR_CTIME, |_, bi| {
                bi.bi_mtime = now;
                bi.bi_ctime = now;
                Ok(())
            }));
        }
        if inode.ei_inode.bi_flags.get().flags().contains(InodeFlags::sync) {
            or_reply!(reply, inode.flush_journal(&mut 0));
        }
        reply.written(size as u32);
    }

    // Unimplemented, these answer ENOSYS - which the kernel takes to mean the
    // filesystem needs no fsync: it stops asking, and every fsync after that
    // returns success with nothing made durable (xfstests generic/034, files
    // missing after a simulated power failure).
    //
    // What the kernel's fsync() does once the page cache is written back,
    // which here it already is - writes complete before we reply to them.
    fn fsync(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool,
             reply: ReplyEmpty) {
        let inode = or_reply!(reply, self.inode(ino));
        reply_empty(reply, inode.flush_journal(&mut 0).map(drop));
    }

    fn fsyncdir(&self, req: &Request, ino: INodeNo, fh: FileHandle, datasync: bool,
                reply: ReplyEmpty) {
        self.fsync(req, ino, fh, datasync, reply);
    }

    /// sync(2), syncfs(2): sync_fs(). Answering ENOSYS here - fuser's
    /// default - would make the kernel stop asking for the rest of the mount.
    fn syncfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyEmpty) {
        let fs = self.fs();
        if fs.opts().journal_flush_disabled.get() {
            reply.ok();
            return;
        }
        reply_empty(reply, fs.journal_flush());
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let dir_inode = or_reply!(reply, self.inode(ino));
        let dir = dir_inode.inum();

        let fs = self.fs();
        let bi = or_reply!(reply, inode::find_by_inum(fs, dir));
        fuse_touch_atime(self.atime, &dir_inode, &bi);

        // . and .., at positions 0 and 1
        let dots = [(".", dir.inum), ("..", if dir == SubvolInum::ROOT { dir.inum } else { bi.bi_dir })];
        for (i, (name, ino)) in dots.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), i as u64 + 1, FileType::Directory, name) {
                reply.ok();
                return;
            }
        }
        let pos = offset.max(2);

        let mut hash = or_reply!(reply, str_hash::hash_info_init(fs, &bi));
        or_reply!(reply, dirent::readdir(fs, dir, &mut hash, &mut FuseDir { pos, reply: &mut reply }));
        reply.ok()
    }

    // xattrs: those xattr_type() serves. Permissions are the kernel's: with
    // default_permissions it checks them before asking us.

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let inode = or_reply!(reply, self.inode(ino));
        let name = or_reply!(reply, xattr_name(name));

        reply_xattr(reply, size, |buf| match name {
            XattrName::Stored(ty, name)        => xattr::stored_get(&inode, ty, name, buf),
            XattrName::Opt { name, effective } => xattr::bcachefs_get(&inode, name, buf, effective),
        });
    }

    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let inode = or_reply!(reply, self.inode(ino));

        // The kernel lists trusted.* only to CAP_SYS_ADMIN, and doesn't filter
        // the list for FUSE; we only see the caller's uid.
        let show_trusted = req.uid() == 0;
        let list_prefix = |ty| match ty {
            XattrType::USER | XattrType::SECURITY => ty.prefix(),
            XattrType::TRUSTED if show_trusted    => ty.prefix(),
            _ => None,
        }.map(str::as_bytes);

        reply_xattr(reply, size, |buf| xattr::listxattr(&inode, list_prefix, buf));
    }

    fn setxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, value: &[u8],
                flags: i32, _position: u32, reply: ReplyEmpty) {
        let inode = or_reply!(reply, self.inode(ino));
        or_reply!(reply, Self::eperm_if(&inode, InodeFlags::immutable | InodeFlags::append));
        reply_empty(reply, self.xattr_set(&inode, name, Some(value), flags));
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let inode = or_reply!(reply, self.inode(ino));
        or_reply!(reply, Self::eperm_if(&inode, InodeFlags::immutable | InodeFlags::append));
        // As the VFS does: XATTR_REPLACE, so that a missing xattr is ENODATA
        reply_empty(reply, self.xattr_set(&inode, name, None,
                                          rustix::fs::XattrFlags::REPLACE.bits() as i32));
    }

    fn ioctl(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _flags: IoctlFlags, cmd: u32,
             in_data: &[u8], _out_size: u32, reply: ReplyIoctl) {
        let inode = or_reply!(reply, self.inode(ino));

        match cmd {
            FS_IOC_GETFLAGS => reply.ioctl(0, plain_bytes(&inode.fileattr().flags)),
            FS_IOC_FSGETXATTR => {
                let a = inode.fileattr();
                let mut fsx = c::fsxattr::default();
                fsx.0.fsx_xflags = a.xflags;
                fsx.0.fsx_projid = a.projid;
                reply.ioctl(0, plain_bytes(&fsx));
            }
            FS_IOC_SETFLAGS => {
                let flags = or_reply!(reply, read_plain::<u32>(in_data).map_err(|_| Errno::EINVAL));
                or_reply!(reply, self.fileattr_set(&inode, FileattrSet::Flags(flags)));
                self.attrs_changed(ino);
                reply.ioctl(0, &[]);
            }
            FS_IOC_FSSETXATTR => {
                let fsx = or_reply!(reply, read_plain::<c::fsxattr>(in_data).map_err(|_| Errno::EINVAL)).0;
                let set = FileattrSet::Xattr { xflags: fsx.fsx_xflags, projid: fsx.fsx_projid };
                or_reply!(reply, self.fileattr_set(&inode, set));
                self.attrs_changed(ino);
                reply.ioctl(0, &[]);
            }
            _ => reply.error(Errno::ENOTTY),
        }
    }

    fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        let inode = or_reply!(reply, self.inode(ino));

        let s = self.fs().statfs(&inode.io_opts());
        reply.statfs(s.blocks, s.bfree, s.bavail, s.files, s.ffree, s.bsize as u32, s.namelen,
                     s.bsize as u32);
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let dir = or_reply!(reply, self.inode(parent));
        or_reply!(reply, Self::eperm_if(&dir, InodeFlags::immutable));

        let inode = or_reply!(reply, fuse_create_inode(self.fs(), req, &dir, name, umode_t(mode as u16),
                                                       dev_t::NONE, umask));
        let bi = inode.inode();

        let node = {
            let mut nodes = self.nodes.lock().unwrap();
            let node = nodes.get(inode.inum(), inode);
            nodes.open(node);
            INodeNo(node)
        };
        reply.created_with_nodeid(node, &self.entry_ttl(&dir), &self.inode_to_attr(&bi),
                                  Generation(bi.bi_generation as u64),
                                  FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
    }
}

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "fusemount")]
pub struct Cli {
    /// Mount options (-o key=value,...)
    #[arg(short = 'o')]
    pub options: Option<String>,

    /// Run in foreground
    #[arg(short = 'f')]
    pub foreground: bool,

    /// The daemon's: the pipe it reports to its caller on
    #[arg(long, hide = true)]
    pub daemon_fd: Option<i32>,

    /// Device(s) to mount (dev1:dev2:...)
    pub device: String,

    /// Mountpoint
    pub mountpoint: String,
}

fn parse_fuse_mount_options(
    device: &str,
    options: Option<&str>,
) -> anyhow::Result<(OptsGiven, Vec<MountOption>, MountFlags)> {
    let mut mount_options = vec![
        MountOption::FSName(device.to_string()),
        // Use CUSTOM instead of Subtype — fuser categorizes Subtype as
        // "Fusermount" group, which is only passed when using the fusermount3
        // helper. With a direct mount syscall (as root), Subtype gets
        // silently dropped and the mount shows as "fuse" instead of
        // "fuse.bcachefs" in /proc/mounts.
        MountOption::CUSTOM("subtype=bcachefs".to_string()),
        // Paired with allow_other (SessionACL::All, see cmd_fusemount()):
        // other users get in, and the kernel checks their access against the
        // mode bits we report, as for any filesystem. We do no checking of our
        // own, so allow_other without this would let anyone do anything.
        MountOption::DefaultPermissions,
    ];
    let parsed = options
        .map(super::mount::parse_mountflag_options)
        .unwrap_or_default();

    // A remount has to reach the daemon already serving the mount; carrying
    // on would start a second filesystem on the same device instead.
    if parsed.remount {
        anyhow::bail!("{device}: remounting a FUSE mount of bcachefs isn't supported yet; \
                       unmount it and mount it again with the new options");
    }

    let mut bch_opts = bcachefs_kernel::opts::parse_mount_opts(None, parsed.fs_opts.as_deref(), true)?;

    bch_opts.set_nostart(true);

    // read-only is both a fuser option (carried in parsed.fuse_options) and a
    // filesystem-open concern - the latter isn't a mount flag, so set it here:
    if parsed.flags.contains(MountFlags::RDONLY) {
        bch_opts.set_read_only(true);
    }

    mount_options.extend(parsed.fuse_options);

    // fuser defaults to nodev,nosuid, as fusermount does for an unprivileged
    // user mounting something untrusted. This is root mounting a block device,
    // as trusted as a kernel mount - so like mount(8), only what -o asks for:
    if !mount_options.contains(&MountOption::NoDev) {
        mount_options.push(MountOption::Dev);
    }
    if !mount_options.contains(&MountOption::NoSuid) {
        mount_options.push(MountOption::Suid);
    }

    Ok((bch_opts, mount_options, parsed.flags))
}

/// Move the daemon into a transient systemd scope of its own.
///
/// Why: the daemon has to live as long as the mount, but it starts life in the
/// cgroup of whoever ran mount(8), and systemd kills every process in a unit
/// when that unit stops - a login session ending, a service that mounted
/// something restarting, or xfstests, which runs each test in a scope and
/// stops it afterwards. The daemon dies, and what's left is worse than an
/// unmount: the mount stays, every access returns ENOTCONN, and the kernel
/// still holds the device, so fsck and a fresh mount get EBUSY until someone
/// unmounts the corpse.
///
/// How: the D-Bus call `systemd-run --scope` makes, with the daemon's pid.
/// Without systemd there is no scope to leave. Failing isn't fatal to the
/// mount - the daemon then lives and dies with its caller's scope, as before -
/// so it's a warning.
fn move_to_own_scope(pid: libc::pid_t, device: &str, mountpoint: &str) {
    if !Path::new("/run/systemd/system").exists() {
        return;
    }

    if let Err(e) = start_transient_scope(pid, device, mountpoint) {
        eprintln!("warning: couldn't give the fuse daemon a systemd scope of its own ({e}); \
                   it will exit with whatever scope ran the mount");
    }
}

/// StartTransientUnit through sd-bus, dlopen()ed: libsystemd is there wherever
/// systemd is, and this is the only thing we'd link it for.
fn start_transient_scope(pid: libc::pid_t, device: &str, mountpoint: &str) -> Result<(), String> {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};

    #[repr(C)]
    struct SdBusError {
        name:       *const c_char,
        message:    *const c_char,
        need_free:  i32,
    }

    type BusNew         = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
    type BusSetAddress  = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
    type BusSetClient   = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type BusStart       = unsafe extern "C" fn(*mut c_void) -> c_int;
    type BusUnref       = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type BusErrorFree   = unsafe extern "C" fn(*mut SdBusError);
    type BusCallMethod  = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char,
                                               *const c_char, *const c_char, *mut SdBusError,
                                               *mut *mut c_void, *const c_char, ...) -> c_int;

    let lib = unsafe { libc::dlopen(c"libsystemd.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if lib.is_null() {
        return Err("libsystemd.so.0 not found".into());
    }

    macro_rules! sym {
        ($name:literal, $ty:ty) => {{
            let p = unsafe { libc::dlsym(lib, $name.as_ptr()) };
            if p.is_null() {
                return Err(format!("libsystemd has no {}", $name.to_string_lossy()));
            }
            unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
        }};
    }

    let bus_new          = sym!(c"sd_bus_new", BusNew);
    let bus_open_system  = sym!(c"sd_bus_open_system", BusNew);
    let bus_set_address  = sym!(c"sd_bus_set_address", BusSetAddress);
    let bus_set_client   = sym!(c"sd_bus_set_bus_client", BusSetClient);
    let bus_start        = sym!(c"sd_bus_start", BusStart);
    let bus_unref        = sym!(c"sd_bus_flush_close_unref", BusUnref);
    let bus_error_free   = sym!(c"sd_bus_error_free", BusErrorFree);
    let bus_call_method  = sym!(c"sd_bus_call_method", BusCallMethod);

    let errno = |what: &str, ret: i32| format!("{what}: {}", std::io::Error::from_raw_os_error(-ret));

    // As root, talk to systemd directly, as systemctl and systemd-run do:
    // there may be no D-Bus daemon (minimal systems, test VMs).
    let mut bus: *mut c_void = std::ptr::null_mut();
    let ret = if Path::new("/run/systemd/private").exists() {
        let ret = unsafe { bus_new(&mut bus) };
        if ret < 0 {
            return Err(errno("sd_bus_new", ret));
        }
        unsafe {
            let ret = bus_set_address(bus, c"unix:path=/run/systemd/private".as_ptr());
            if ret < 0 { ret } else {
                let ret = bus_set_client(bus, 0);
                if ret < 0 { ret } else { bus_start(bus) }
            }
        }
    } else {
        unsafe { bus_open_system(&mut bus) }
    };
    if ret < 0 {
        unsafe { bus_unref(bus) };
        return Err(errno("connecting to systemd", ret));
    }

    let unit = CString::new(format!("bcachefs-fuse-{pid}.scope")).unwrap();
    let description = CString::new(format!("bcachefs fuse daemon: {device} on {mountpoint}"))
        .unwrap_or_default();
    let mut error = SdBusError {
        name:       std::ptr::null(),
        message:    std::ptr::null(),
        need_free:  0,
    };

    // Array lengths are ints to sd_bus_message_append(), as in systemd-run:
    let ret = unsafe {
        bus_call_method(bus,
            c"org.freedesktop.systemd1".as_ptr(),
            c"/org/freedesktop/systemd1".as_ptr(),
            c"org.freedesktop.systemd1.Manager".as_ptr(),
            c"StartTransientUnit".as_ptr(),
            &mut error, std::ptr::null_mut(),
            c"ssa(sv)a(sa(sv))".as_ptr(),
            unit.as_ptr(), c"fail".as_ptr(),
            3 as i32,
            c"PIDs".as_ptr(), c"au".as_ptr(), 1 as i32, pid as u32,
            c"Description".as_ptr(), c"s".as_ptr(), description.as_ptr(),
            c"CollectMode".as_ptr(), c"s".as_ptr(), c"inactive-or-failed".as_ptr(),
            0 as i32)
    };

    let result = if ret >= 0 {
        Ok(())
    } else if !error.message.is_null() {
        Err(unsafe { CStr::from_ptr(error.message) }.to_string_lossy().into_owned())
    } else {
        Err(errno("StartTransientUnit", ret))
    };

    unsafe {
        bus_error_free(&mut error);
        bus_unref(bus);
    }
    result
}

/// How the FUSE mount is made: see "Unmount" in the notes at the top.
enum FuseMount {
    /// Plain fuse via fuser::mount2(), for image files.
    Fuse,
    /// fuseblk, mounted by us, for block devices.
    Fuseblk {
        source:   PathBuf,
        ms_flags: MountFlags,
    },
}

/// For fuseblk, make the mount - before the filesystem is started - and
/// return the /dev/fuse fd to serve it on.
///
/// The kernel's exclusive claim on the source device, taken by this mount, is
/// what keeps a kernel bcachefs mount, or fsck/format, off a device we're
/// serving - and keeps us off one they have: whichever comes second gets
/// EBUSY. So it has to be in place before anything writes: started first, we
/// could go read-write on a device the kernel has mounted, and only then fail
/// here. It does nothing against another fusemount (sget: see lock_devices()).
///
/// The option string is what fuser builds for plain fuse, plus blksize, so the
/// two kinds of mount behave the same apart from unmount. That includes
/// allow_other with default_permissions, and nodev/nosuid only when asked for
/// - see parse_fuse_mount_options().
///
/// Plain fuse has no such claim and mounts in fuse_serve(), via fuser.
fn fuse_claim(fs: &Fs, mountpoint: &str, mount: &FuseMount) -> std::io::Result<Option<OwnedFd>> {
    let FuseMount::Fuseblk { source, ms_flags } = mount else {
        return Ok(None);
    };

    let dev_fuse = OpenOptions::new().read(true).write(true).open("/dev/fuse")?;
    let rootmode = rustix::fs::FileType::from_raw_mode(std::fs::metadata(mountpoint)?.mode()).as_raw_mode();
    // fuseblk wants a power of two from 512 to the page size:
    let blksize = (fs.block_bytes() as usize).clamp(512, rustix::param::page_size());
    let data = std::ffi::CString::new(format!(
        "fd={},rootmode={:o},user_id={},group_id={},blksize={},subtype=bcachefs,\
         allow_other,default_permissions",
        dev_fuse.as_raw_fd(), rootmode,
        rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw(),
        blksize,
    )).expect("numbers and fixed text have no NUL");

    rustix::mount::mount(source, mountpoint, "fuseblk", *ms_flags, Some(data.as_c_str()))?;
    Ok(Some(dev_fuse.into()))
}

/// Detach a fuseblk mount nothing is going to serve.
fn fuse_unclaim(mountpoint: &str) {
    let _ = rustix::mount::unmount(mountpoint, rustix::mount::UnmountFlags::DETACH);
}

const LOOPS_PER_CPU: usize = 4;

struct Loop<'a> {
    el:    &'a fuser::EventLoop<BcachefsFs>,
    ret:   OnceLock<std::io::Result<Option<fuser::ReplyEmpty>>>,
    ended: &'a EventCount,
}

impl Loop<'_> {
    fn run(&self) {
        let _ = self.ret.set(self.el.run(receive));
        self.ended.wake();
    }
}

fn receive(fd: BorrowedFd<'_>, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match rustix::io::read(fd, &mut *buf) {
            Ok(n) => return Ok(n),
            Err(rustix::io::Errno::AGAIN) => match ring_poll(fd, EventFlags::IN | EventFlags::EXCLUSIVE) {
                Err(rustix::io::Errno::CANCELED) => return Err(rustix::io::Errno::NODEV.into()),
                r => { r?; }
            },
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn serve(se: fuser::Session<BcachefsFs>) -> std::io::Result<()> {
    let mut event_loops = se.into_event_loops()?;
    let ended = EventCount::new();
    let loops: Vec<Loop<'_>> = event_loops.loops.iter()
        .map(|el| Loop { el, ret: OnceLock::new(), ended: &ended })
        .collect();

    for l in &loops {
        let flags = rustix::fs::fcntl_getfl(l.el.fd())?;
        rustix::fs::fcntl_setfl(l.el.fd(), flags | rustix::fs::OFlags::NONBLOCK)?;
    }
    let threads = loops.iter().enumerate()
        .map(|(i, l)| unsafe { KthreadRef::create(format_args!("fuse/{i}"), move || l.run()) })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| std::io::Error::from_raw_os_error(e.get().into()))?;
    threads.iter().for_each(KthreadRef::wake);

    let Ok(()) = ended.wait_until(Sleep::IDLE, || loops.iter().any(|l| l.ret.get().is_some()).then_some(()));
    threads.into_iter().for_each(KthreadRef::stop);

    let mut destroy = None;
    let mut ret = Ok(());
    for r in loops.into_iter().filter_map(|l| l.ret.into_inner()) {
        match r {
            Ok(d)  => destroy = destroy.or(d),
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    drop(std::mem::take(&mut event_loops.loops));
    if let Some(destroy) = destroy {
        destroy.ok();
    }
    ret
}

/// Serve until unmounted: on @fd from fuse_claim(), or, for plain fuse, on a
/// mount made here. Either way @bcachefs_fs - and with it the filesystem - is
/// gone by the time this returns.
fn fuse_serve(
    bcachefs_fs: BcachefsFs,
    mountpoint:  &str,
    config:      &Config,
    fd:          Option<OwnedFd>,
) -> std::io::Result<()> {
    // Event loops, each on its own cloned /dev/fuse fd: fuser's default is
    // one, which serves every request in turn.
    //
    // Requests run concurrently - safe because the kernel serialises what
    // isn't: it holds the inode lock across a buffered write and across
    // setattr, so write()'s partial-block read-modify-write and
    // fuse_truncate() never race on one inode. (So do direct writes, as long
    // as we don't ask for FOPEN_PARALLEL_DIRECT_WRITES.)
    let cpus = bcachefs_kernel::os::kernel::num_online_cpus() as usize;
    let mut config = config.clone();
    config.n_threads = Some(cpus * LOOPS_PER_CPU);
    config.clone_fd = true;
    let config = &config;

    let notifier = bcachefs_fs.notifier.clone();
    let serve = |se: fuser::Session<BcachefsFs>| {
        let _ = notifier.set(se.notifier());
        serve(se)
    };

    let Some(fd) = fd else {
        return fuser::Session::new(bcachefs_fs, mountpoint, config).and_then(serve);
    };

    // Session::from_fd() reads FUSE_INIT, which the kernel sent when the mount
    // was made and holds until we read it - so filesystem start can come in
    // between. From here a failure leaves a mount with nothing serving it;
    // detach it rather than leave it hanging.
    fuser::Session::from_fd(bcachefs_fs, fd, config.acl, config.clone())
        .and_then(serve)
        .inspect_err(|_| fuse_unclaim(mountpoint))
}

/// Claim the devices the kernel doesn't (everything but the fuseblk source)
/// exclusively, for the life of the mount: we opened them noexcl so the
/// kernel's claim on the source doesn't collide with ours.
fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

fn claim_devices(devs: &[PathBuf]) -> anyhow::Result<Vec<File>> {
    devs.iter()
        .filter(|d| is_block_device(d))
        .map(|d| OpenOptions::new().read(true).custom_flags(rustix::fs::OFlags::EXCL.bits() as i32).open(d)
             .map_err(|e| anyhow::anyhow!("{}: device in use: {}", d.display(), e)))
        .collect()
}

/// Lock every device - block device or image file - against another fusemount,
/// for as long as this process lives. Taken before the filesystem is opened.
///
/// This is horrible, and it's the best there is. Why we need a lock of our own:
///
/// - The kernel's claim on a fuseblk mount's source looks like the lock, and
///   against everything that isn't fuseblk it is one: a kernel bcachefs mount,
///   or fsck/format opening O_EXCL, has a different holder and gets EBUSY (see
///   bd_may_claim()). That's why fuse_claim() mounts before the filesystem is
///   started - so it can't write first and lose the race afterwards.
///
/// - But against another fuseblk mount it's nothing: get_tree_bdev() finds the
///   superblock already on that device and hands it to the second mount (sget),
///   ignoring the second mount's /dev/fuse fd. So a second fusemount's mount
///   *succeeds*, and it then started a second read-write filesystem on a device
///   the first daemon was serving - seen as the superblock sequence jumping
///   while the first daemon ran, which caught it and went emergency read-only.
///
/// - Nor can we just open the device O_EXCL ourselves: our claim and the
///   kernel's have different holders, so whichever came second would fail - we
///   couldn't mount our own device.
///
/// So: flock(). Advisory - it binds only fusemount - and it locks an inode, so
/// it's per device *node*: a second node for the same disk made with mknod gets
/// a lock of its own. Device scanning resolves to the /dev nodes, so in practice
/// every fusemount locks the same one.
///
/// The right fix is a fuse mount that isn't tied to a block device but can
/// still ask for synchronous DESTROY at unmount (fc->destroy, which only
/// fuseblk and virtiofs set): then we'd open the device O_EXCL, and one object
/// would be both the claim and the I/O.
///
/// A held lock whose device isn't mounted is a daemon shutting down - unmount
/// takes the mount away first, then waits for DESTROY - so wait for it, as a
/// kernel mount waits for a dying superblock (generic/604 races exactly that).
fn lock_devices(devs: &[PathBuf]) -> anyhow::Result<Vec<File>> {
    use rustix::fs::{flock, FlockOperation};
    use rustix::io::Errno;

    const WAIT_MAX: Duration = Duration::from_secs(300);

    devs.iter()
        .map(|d| {
            let f = File::open(d)
                .map_err(|e| anyhow::anyhow!("{}: {}", d.display(), e))?;
            let start = std::time::Instant::now();
            let mut said = false;
            loop {
                match flock(&f, FlockOperation::NonBlockingLockExclusive) {
                    Ok(()) => return Ok(f),
                    Err(Errno::WOULDBLOCK) if fuse_mounted(d) =>
                        anyhow::bail!("{}: already in use by another FUSE mount of bcachefs",
                                      d.display()),
                    Err(Errno::WOULDBLOCK) if start.elapsed() < WAIT_MAX => {
                        if !said && start.elapsed() >= Duration::from_secs(1) {
                            eprintln!("{}: waiting for the previous FUSE mount of it to finish shutting down",
                                      d.display());
                            said = true;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(Errno::WOULDBLOCK) =>
                        anyhow::bail!("{}: a FUSE mount of bcachefs that's no longer mounted still \
                                       holds it after {}s - is its daemon stuck?",
                                      d.display(), WAIT_MAX.as_secs()),
                    Err(e) =>
                        anyhow::bail!("{}: locking: {}", d.display(), e),
                }
            }
        })
        .collect()
}

/// Whether @dev is the source of a mounted FUSE filesystem: the same block
/// device, or the same image file.
fn fuse_mounted(dev: &Path) -> bool {
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| {
        if a.file_type().is_block_device() && b.file_type().is_block_device() {
            a.rdev() == b.rdev()
        } else {
            a.dev() == b.dev() && a.ino() == b.ino()
        }
    };
    let Ok(want) = std::fs::metadata(dev) else { return false };
    let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else { return false };

    // ... - fstype source superopts
    mountinfo.lines()
        .filter_map(|l| l.split_once(" - ").map(|(_, r)| r))
        .filter_map(|r| { let mut f = r.split(' '); Some((f.next()?, f.next()?)) })
        .filter(|(fstype, _)| fstype.starts_with("fuse"))
        .any(|(_, source)| std::fs::metadata(source).is_ok_and(|m| same(&m, &want)))
}

/// journald's stream socket - what systemd connects a service's stdout to -
/// with sd_journal_stream_fd()'s header: identifier, unit, priority, level
/// prefix, then forwarding to syslog, kmsg and the console.
fn journal_stream() -> Option<UnixStream> {
    let mut s = UnixStream::connect("/run/systemd/journal/stdout").ok()?;
    s.write_all(b"bcachefs\n\n6\n0\n0\n0\n0\n").ok()?;
    Some(s)
}

/// The filesystem on @device, opened: its superblocks scanned, its devices
/// locked against another fusemount - and, for fuseblk, the other members
/// claimed - held until destroy().
fn open_fs(device: &String, mut bch_opts: OptsGiven, ms_flags: MountFlags)
    -> anyhow::Result<(OpenFs, FuseMount, Vec<File>)>
{
    use crate::device_scan::scan_sbs;

    let sbs = crate::util::stderr_unless_error(|| scan_sbs(device, &bch_opts))?;
    let devs: Vec<PathBuf> = sbs.iter().map(|(p, _)| p.clone()).collect();

    let mount = match devs.first() {
        Some(d) if is_block_device(d) =>
            FuseMount::Fuseblk { source: d.clone(), ms_flags },
        _ => FuseMount::Fuse,
    };

    if matches!(mount, FuseMount::Fuseblk { .. }) {
        bch_opts.set_noexcl(true);
    }

    let mut held = lock_devices(&devs)?;

    let fs = crate::util::stderr_unless_error(|| Fs::open(&devs, bch_opts))?;

    if let FuseMount::Fuseblk { .. } = &mount {
        held.extend(claim_devices(&devs[1..])?);
    }
    Ok((fs, mount, held))
}

pub fn cmd_fusemount(cli: Cli) -> anyhow::Result<()> {
    if !ring_supported() {
        anyhow::bail!("FUSE mounts need io_uring with IORING_OP_FUTEX_WAIT: Linux 6.7 or later");
    }

    let (bch_opts, mount_options, ms_flags) =
        parse_fuse_mount_options(&cli.device, cli.options.as_deref())?;

    let mut config = Config::default();
    config.mount_options = mount_options;
    // allow_other: a filesystem is for every user, not just whoever mounted
    // it. Safe only because mount_options carries default_permissions.
    config.acl = fuser::SessionACL::All;

    let atime = AtimeOpts::from_ms_flags(ms_flags);

    if cli.foreground {
        let (fs, mount, held) = open_fs(&cli.device, bch_opts, ms_flags)
            .map_err(|e| stage_error(CHILD_ERR_OPEN, &format!("{e:#}")))?;
        return mount_and_serve(fs, &cli.mountpoint, &mount, &config, atime, held, None)
            .map_err(|(stage, reason)| stage_error(stage, &reason));
    }

    let Some(write_fd) = cli.daemon_fd else {
        return spawn_daemon(&cli);
    };
    let write_fd = unsafe { OwnedFd::from_raw_fd(write_fd) };

    let (fs, mount, held) = match open_fs(&cli.device, bch_opts, ms_flags) {
        Ok(opened) => opened,
        Err(e) => {
            signal_parent(write_fd, CHILD_ERR_OPEN, &format!("{e:#}"));
            std::process::exit(1);
        }
    };

    // Daemon mode must not hold on to the caller's stdio, nor grow a fixed log
    // file under /tmp; foreground mode still leaves debug output visible.
    // All three: a caller reading our output through a pipe - `mount ... |
    // tee`, `$(mount ...)` - waits for EOF, and while the daemon has the write
    // end it never comes (xfstests generic/067 hung forever in tee).
    // What it prints - the filesystem's log, a panic and its backtrace - goes
    // to the journal, as a service's stdout does; without journald, nowhere.
    let null = OpenOptions::new().read(true).write(true).open("/dev/null").ok();
    if let Some(null) = &null {
        rustix::stdio::dup2_stdin(null)?;
    }
    if let Some(log) = journal_stream().map(OwnedFd::from).or(null.map(OwnedFd::from)) {
        rustix::stdio::dup2_stdout(&log)?;
        rustix::stdio::dup2_stderr(&log)?;
    }

    match mount_and_serve(fs, &cli.mountpoint, &mount, &config, atime, held, Some(&write_fd)) {
        Ok(()) => eprintln!("fusemount: unmounted"),
        Err((stage, reason)) => {
            eprintln!("fusemount: {}", stage_error(stage, &reason));
            signal_parent(write_fd, stage, &reason);
            std::process::exit(1);
        }
    }

    Ok(())
}

/// Start the daemon, and wait for it to say it's mounted - or why it failed:
/// mount(8) mustn't report success before the mountpoint is usable. It
/// keeps our stdio until it's opened the filesystem, so what open says on
/// failure reaches the caller, and our session until it's mounted, so a ^C
/// meanwhile stops it.
fn spawn_daemon(cli: &Cli) -> anyhow::Result<()> {
    let (read_fd, write_fd) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let fd = write_fd.as_raw_fd();

    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg0("bcachefs").arg("fusemount").arg("--daemon-fd").arg(fd.to_string());
    if let Some(o) = &cli.options {
        cmd.arg("-o").arg(o);
    }
    cmd.arg("--").arg(&cli.device).arg(&cli.mountpoint);
    unsafe {
        cmd.pre_exec(move || Ok(rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(fd), rustix::io::FdFlags::empty())?));
    }
    let mut child = cmd.spawn().context("starting the fuse daemon")?;
    drop(write_fd);

    move_to_own_scope(child.id() as libc::pid_t, &cli.device, &cli.mountpoint);

    // Read the status byte on its own. On success the daemon carries on,
    // holding its end of the pipe open, so there is no EOF to wait for and
    // reading to end here would hang the mount.
    let mut pipe = File::from(read_fd);
    let mut status = [0u8; 1];
    let got = pipe.read(&mut status)?;

    if got == 1 && status[0] == CHILD_OK {
        std::process::exit(0);
    }

    // A failing daemon writes stage and reason in a single write and then
    // exits, so the rest is already queued and EOF follows.
    let mut buf = Vec::with_capacity(1 + CHILD_MSG_MAX);
    if got == 1 {
        buf.push(status[0]);
    }
    let _ = pipe.take(CHILD_MSG_MAX as u64).read_to_end(&mut buf);
    let _ = child.wait();

    let reason = String::from_utf8_lossy(buf.get(1..).unwrap_or_default());
    Err(stage_error(buf.first().copied().unwrap_or(CHILD_OK), reason.trim()))
}

/// Mount, start the filesystem and serve it until it's unmounted - with
/// @signal_fd, telling the parent once it's mounted. The filesystem is shut
/// down by the time this returns, so a failure can be reported - at its
/// stage, as the child reports it - and exited on.
fn mount_and_serve(
    fs:         OpenFs,
    mountpoint: &str,
    mount:      &FuseMount,
    config:     &Config,
    atime:      AtimeOpts,
    held:       Vec<File>,
    signal_fd:  Option<&OwnedFd>,
) -> Result<(), (u8, String)> {
    let fd = fuse_claim(&fs, mountpoint, mount)
        .map_err(|e| (CHILD_ERR_MOUNT, e.to_string()))?;
    let unclaim = |stage, reason| {
        if fd.is_some() {
            fuse_unclaim(mountpoint);
        }
        (stage, reason)
    };

    eprintln!("fusemount: starting filesystem");
    fs.start().map_err(|e| unclaim(CHILD_ERR_FS_START, format!("{e:#}")))?;
    eprintln!("fusemount: filesystem started, serving");

    let signal_fd = signal_fd.map(OwnedFd::try_clone).transpose()
        .map_err(|e| unclaim(CHILD_ERR_SETUP, format!("couldn't duplicate the signal fd: {e}")))?;

    let bcachefs_fs = BcachefsFs {
        fs: Some(fs),
        signal_fd,
        nodes: Mutex::new(NodeMap::new()),
        atime,
        held,
        notifier: Default::default(),
    };
    // Failing, the filesystem is already shut down: by destroy() if the
    // session started, else dropped with bcachefs_fs.
    fuse_serve(bcachefs_fs, mountpoint, config, fd).map_err(|e| (CHILD_ERR_MOUNT, e.to_string()))
}

/// What failed at @stage of mount_and_serve(), and why.
fn stage_error(stage: u8, reason: &str) -> anyhow::Error {
    let what = match stage {
        CHILD_ERR_FS_START => "error starting filesystem",
        CHILD_ERR_MOUNT    => "FUSE mount failed",
        CHILD_ERR_SETUP    => "filesystem started but was never served",
        CHILD_ERR_OPEN     => "error opening filesystem",
        _                  => "child exited without reporting a reason",
    };
    match reason {
        "" => anyhow::anyhow!("{what}"),
        _  => anyhow::anyhow!("{what}: {reason}"),
    }
}

pub const CMD: super::CmdDef = typed_cmd!("fusemount", "FUSE mount", Cli, cmd_fusemount);

#[cfg(test)]
mod tests {
    use super::{parse_fuse_mount_options, systime_to_ts, ts_to_systime, AtimeMode, AtimeOpts, MountFlags};
    use super::{NodeMap, ALT_NODE_BASE, BCACHEFS_ROOT_INO, BCACHEFS_ROOT_SUBVOL};
    use bcachefs_kernel::c;
    use bcachefs_kernel::snapshots::subvolume::SubvolInum;
    use fuser::MountOption;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn parse_fuse_mount_options_sets_bcachefs_read_only_and_fuse_ro() {
        let (opts, mount_options, ms_flags) =
            parse_fuse_mount_options("/dev/test", Some("ro,norecovery")).unwrap();

        assert!(opts.read_only_or_default());
        assert!(ms_flags.contains(MountFlags::RDONLY));
        assert!(mount_options.contains(&MountOption::RO));
        assert!(mount_options.contains(&MountOption::FSName("/dev/test".to_string())));
        assert!(mount_options.contains(&MountOption::CUSTOM("subtype=bcachefs".to_string())));
    }

    #[test]
    fn atime_opts_follow_mount_flags() {
        let mode = |f| AtimeOpts::from_ms_flags(f).mode;
        assert_eq!(mode(MountFlags::empty()), AtimeMode::Relative);
        assert_eq!(mode(MountFlags::RELATIME), AtimeMode::Relative);
        assert_eq!(mode(MountFlags::STRICTATIME), AtimeMode::Strict);
        assert_eq!(mode(MountFlags::NOATIME), AtimeMode::Never);
        // read-only can't write an atime, whatever else was asked for:
        assert_eq!(mode(MountFlags::RDONLY | MountFlags::STRICTATIME), AtimeMode::Never);
        assert!(AtimeOpts::from_ms_flags(MountFlags::NODIRATIME).nodiratime);
        assert!(!AtimeOpts::from_ms_flags(MountFlags::empty()).nodiratime);
    }

    #[test]
    // tv_nsec is a long: 32 bits on some targets
    #[allow(clippy::unnecessary_cast)]
    fn timespec_systime_round_trip_including_before_1970() {
        for (sec, nsec) in [(0i64, 0u32), (1, 500_000_000), (1_700_000_000, 123),
                            (-1, 0), (-1, 500_000_000), (-2_000_000_000, 999_999_999)] {
            let ts = c::timespec64 { tv_sec: sec as _, tv_nsec: nsec as _ };
            let t = ts_to_systime(ts);
            let back = systime_to_ts(t);
            assert_eq!((back.tv_sec as i64, back.tv_nsec as u32), (sec, nsec),
                       "round trip of {sec}.{nsec:09}");
        }

        // -0.5s is tv_sec -1, tv_nsec 500000000:
        let half_before = UNIX_EPOCH - Duration::from_millis(500);
        let ts = systime_to_ts(half_before);
        assert_eq!((ts.tv_sec as i64, ts.tv_nsec as u32), (-1, 500_000_000));
    }

    /// We mount with allow_other and do no permission checks of our own, so
    /// without default_permissions every user could do anything.
    #[test]
    fn parse_fuse_mount_options_always_sets_default_permissions() {
        for options in [None, Some("ro"), Some("nodev,nosuid")] {
            let (_opts, mount_options, _ms_flags) =
                parse_fuse_mount_options("/dev/test", options).unwrap();
            assert!(mount_options.contains(&MountOption::DefaultPermissions),
                    "no default_permissions with -o {options:?}");
        }
    }

    #[test]
    fn parse_fuse_mount_options_preserves_supported_fuse_flags() {
        let (_opts, mount_options, _ms_flags) = parse_fuse_mount_options(
            "/dev/test",
            Some("nodev,nosuid,noexec,noatime,dirsync,sync"),
        )
        .unwrap();

        for option in [
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::NoExec,
            MountOption::NoAtime,
            MountOption::DirSync,
            MountOption::Sync,
        ] {
            assert!(mount_options.contains(&option));
        }
        // asked for nodev/nosuid, so not overridden - fuser rejects the pair:
        assert!(!mount_options.contains(&MountOption::Dev));
        assert!(!mount_options.contains(&MountOption::Suid));
    }

    /// Like a kernel mount, not fuser's nodev,nosuid defaults: device nodes
    /// and setuid binaries work unless -o turns them off.
    #[test]
    fn parse_fuse_mount_options_defaults_to_dev_suid() {
        let (_opts, mount_options, _ms_flags) =
            parse_fuse_mount_options("/dev/test", None).unwrap();

        assert!(mount_options.contains(&MountOption::Dev));
        assert!(mount_options.contains(&MountOption::Suid));
    }

    fn inum(subvol: u32, inum: u64) -> SubvolInum {
        SubvolInum { subvol, inum }
    }

    fn resolves_to(map: &NodeMap<()>, node: u64, want: SubvolInum) {
        let got = map.resolve(node).unwrap();
        assert_eq!((got.subvol, got.inum), (want.subvol, want.inum), "node {node:#x}");
    }

    #[test]
    fn node_map_root_subvol_inodes_are_their_own_number() {
        let mut map = NodeMap::new();
        let root = inum(BCACHEFS_ROOT_SUBVOL, BCACHEFS_ROOT_INO);
        let f = inum(BCACHEFS_ROOT_SUBVOL, 5000);

        assert_eq!(map.get(root, ()), 1);
        assert_eq!(map.get(f, ()), 5000);
        assert_eq!(map.get(f, ()), 5000);

        // Forgotten, they still resolve: file handles outlive the kernel's references
        assert!(map.put(5000, 1).is_none());
        assert!(map.put(5000, 1).is_some());
        assert!(map.put(1, 1).is_some());
        resolves_to(&map, 5000, f);
        resolves_to(&map, 1, root);
    }

    #[test]
    fn node_map_snapshot_inodes_get_alternates_that_go_stale() {
        let mut map = NodeMap::new();
        let origin = inum(BCACHEFS_ROOT_SUBVOL, 5000);
        let snap   = inum(3, 5000);
        let snap2  = inum(4, 5000);

        assert_eq!(map.get(origin, ()), 5000);
        let a = map.get(snap, ());
        let b = map.get(snap2, ());
        assert!(a >= ALT_NODE_BASE && b >= ALT_NODE_BASE && a != b);
        assert_eq!(map.get(snap, ()), a, "one inode, one node ID");
        resolves_to(&map, 5000, origin);
        resolves_to(&map, a, snap);
        resolves_to(&map, b, snap2);

        // Forgotten, an alternate is stale - never another inode - and a new
        // reference gets a new one
        map.put(a, 2);
        assert_eq!(map.resolve(a).unwrap_err().code(), rustix::io::Errno::STALE.raw_os_error());
        let a2 = map.get(snap, ());
        assert!(a2 != a && a2 != b);
        resolves_to(&map, a2, snap);
    }

    #[test]
    fn node_map_high_root_subvol_inodes_and_alternates_never_share() {
        let mut map = NodeMap::new();

        // An inode number the alternates have already used can't be its own node
        let a = map.get(inum(3, 5000), ());
        let clash = inum(BCACHEFS_ROOT_SUBVOL, a);
        let c_node = map.get(clash, ());
        assert!(c_node != a);
        resolves_to(&map, c_node, clash);
        resolves_to(&map, a, inum(3, 5000));

        // One they haven't reached yet is its own node, and they skip it -
        // even once forgotten, it still resolves to that inode
        let high = inum(BCACHEFS_ROOT_SUBVOL, map.next_alt);
        assert_eq!(map.get(high, ()), high.inum);
        map.put(high.inum, 1);
        let next = map.get(inum(5, 6000), ());
        assert!(next != high.inum);
        resolves_to(&map, high.inum, high);
    }

    #[test]
    fn node_map_inode_deleted_under_its_node() {
        let mut map = NodeMap::new();
        let old = inum(BCACHEFS_ROOT_SUBVOL, 5000);

        let node = map.get(old, ());
        assert!(map.open(node));
        assert!(map.unlinked(old).is_none(), "still open");
        assert!(map.release(node).is_some(), "last close");

        // Unlinked and let go while the kernel still holds the node
        assert!(map.unlinked(old).is_some());
        assert!(map.unlinked(old).is_none(), "an unlink and a release both letting it go");
        assert!(!map.open(node), "an open racing the unlink");
        assert!(map.resolve(node).is_err(), "the node stands for nothing");

        // The inode number is free and reused: the new inode can't have the
        // node the kernel still holds for the old one
        let new = map.get(old, ());
        assert!(new != node);
        resolves_to(&map, new, old);

        // and the old node's forget evicts nothing
        assert!(map.put(node, 1).is_none());
        resolves_to(&map, new, old);
    }
}
