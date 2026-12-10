// SPDX-License-Identifier: GPL-2.0
//
// Copy a POSIX directory tree into a bcachefs filesystem.
//
// Two modes:
//   - Copy (format --source): data is written to the new filesystem
//   - Migrate (bcachefs migrate): data extents point at existing on-disk locations

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, OsStr};
use std::path::Path;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use rustix::fs::FileType;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use walkdir::cursor::Cursor;
use walkdir::os::unix::OpenOptionsExt;

use crate::util::walk_error;
use crate::wrappers::{fs::FsExt, io::MAX_IO_SIZE};
use bcachefs_kernel::c;
use bcachefs_kernel::posix::acl_format::AclEntry;
use bcachefs_kernel::posix::inode_format::InodeFlags;
use bcachefs_kernel::alloc::{buckets::ReservationFlags, capacity::DiskReservation};
use bcachefs_kernel::data::extents_format::{ExtentPtr, BKEY_EXTENT_U64s_MAX,
    BKEY_EXTENT_VAL_U64s_MAX};
use bcachefs_kernel::data::reconcile::trigger::SetNeedsReconcileCtx;
use bcachefs_kernel::posix::inode::InodeUnpacked;
use bcachefs_kernel::posix::dev::dev_t;
use bcachefs_kernel::posix::dirent::DType;
use bcachefs_kernel::posix::mode::{umode_t, S_IFREG};
use bcachefs_kernel::snapshots::{format::Subvolume, subvolume};
use bcachefs_kernel::btree::bkey::{spos, BkeyI, BkeyV, BKEY_U64S};
use bcachefs_kernel::btree::iter::{CommitFlags, UpdateTriggerFlags};
use bcachefs_kernel::data::extents::bkey_append_ptr;
use bcachefs_kernel::data_structures::dst_room::DstRoomIn;
use bcachefs_kernel::format::{BkeyType, Btree, Bkey};
use bcachefs_kernel::posix::inode_opts::get_io_opts;
use bcachefs_kernel::util::rcu::read_lock;
use bcachefs_kernel::data::io_misc;
use bcachefs_kernel::posix::xattr::XattrType;
use bcachefs_kernel::posix::{acl, dirent, inode, namei, str_hash, xattr};
use bcachefs_kernel::errcode::{BchError, Errcode};
use bcachefs_kernel::fs::Fs;

use bcachefs_kernel::os::{kernel::PAGE_SIZE, bio::io_buf};
use bcachefs_kernel::util::alloc::{AlignedBox, Flags};

/// DT_* constants (from dirent.h)
const DT_DIR: u8  = 4;
const DT_REG: u8  = 8;
const DT_LNK: u8  = 10;

fn mode_to_type(mode: u32) -> u8 {
    ((mode >> 12) & 15) as u8
}

/// Migrate type matching enum bch_migrate_type in posix_to_bcachefs.h.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MigrateType {
    Copy,
    Migrate,
}

/// State for a copy_fs operation.
pub struct CopyFsState {
    pub migrate_type:   MigrateType,
    pub bcachefs_inum:  u64,
    pub dev:            u64,
    pub reserve_start:  u64,
    pub extents:        Vec<(u64, u64)>,  // (start, end) byte ranges
    pub verbosity:      u32,

    pub total_files:    u64,
    pub total_input:    u64,
    pub total_wrote:    u64,
    pub total_linked:   u64,

    /// Hardlink tracking: source inode -> destination inode
    hardlinks: HashMap<u64, u64>,
}

impl CopyFsState {
    pub fn new_copy() -> Self {
        Self {
            migrate_type:   MigrateType::Copy,
            bcachefs_inum:  0,
            dev:            0,
            reserve_start:  0,
            extents:        Vec::new(),
            verbosity:      0,
            total_files:    0,
            total_input:    0,
            total_wrote:    0,
            total_linked:   0,
            hardlinks:      HashMap::new(),
        }
    }

    pub fn new_migrate(bcachefs_inum: u64, dev: u64, reserve_start: u64) -> Self {
        Self {
            migrate_type:   MigrateType::Migrate,
            bcachefs_inum,
            dev,
            reserve_start,
            extents:        Vec::new(),
            verbosity:      0,
            total_files:    0,
            total_input:    0,
            total_wrote:    0,
            total_linked:   0,
            hardlinks:      HashMap::new(),
        }
    }
}

fn subvol_inum(inum: u64) -> subvolume::SubvolInum {
    subvolume::SubvolInum { subvol: subvolume::SubvolInum::ROOT.subvol, inum }
}

fn unlink_and_rm(
    fs: &Fs,
    dir_inum: subvolume::SubvolInum,
    dir: &mut InodeUnpacked,
    child_name: &CStr,
) -> Result<(), BchError> {
    let child_name = OsStr::from_bytes(child_name.to_bytes());
    let mut child: InodeUnpacked = Default::default();

    fs.trans_commit_do(
        None,
        CommitFlags::NO_ENOSPC,
        |t| {
            namei::unlink_trans(
                t,
                dir_inum,
                dir,
                subvolume::SubvolInum::default(),
                &mut child,
                child_name,
                false,
            )
        },
    )?;

    if !child.flag(InodeFlags::unlinked) {
        return Ok(());
    }

    let child_inum = subvolume::SubvolInum { subvol: dir_inum.subvol, inum: child.bi_inum };
    inode::rm(fs, child_inum)
}

fn update_inode(fs: &Fs, inode: &InodeUnpacked) -> Result<(), BchError> {
    inode::write_cached(fs, inode)
}

fn create_or_update_link(
    fs: &Fs,
    dir_inum: subvolume::SubvolInum,
    dir: &mut InodeUnpacked,
    name: &CStr,
    inum: subvolume::SubvolInum,
) -> Result<(), BchError> {
    let dir_hash = str_hash::hash_info_init(fs, dir)?;

    let os_name = OsStr::from_bytes(name.to_bytes());

    match dirent::lookup(fs, dir_inum, &dir_hash, os_name) {
        Err(e) if e.matches(Errcode::ENOENT_str_hash_lookup) => {
            // Fall through to create
        }
        Err(e) => return Err(e),
        Ok(old_inum) => {
            if inum == old_inum {
                return Ok(());
            }
            unlink_and_rm(fs, dir_inum, dir, name)?;
        }
    }

    let mut dir_u: InodeUnpacked = Default::default();
    let mut inode: InodeUnpacked = Default::default();

    fs.trans_commit_do(
        None,
        CommitFlags::empty(),
        |t| namei::link_trans(t, dir_inum, &mut dir_u, inum, &mut inode, os_name),
    )
}

#[allow(clippy::too_many_arguments)]
fn create_or_update_file(
    fs: &Fs,
    dir_inum: subvolume::SubvolInum,
    dir: &mut InodeUnpacked,
    name: &CStr,
    uid: u32,
    gid: u32,
    mode: umode_t,
    rdev: dev_t,
) -> Result<InodeUnpacked, BchError> {
    let dir_hash = str_hash::hash_info_init(fs, dir)?;

    let os_name = OsStr::from_bytes(name.to_bytes());
    let mut existing = match dirent::lookup(fs, dir_inum, &dir_hash, os_name) {
        Ok(inum) => Some(inode::find_by_inum(fs, inum)?),
        Err(_) => None,
    };

    // Of another type, it's replaced: updating it in place would give its
    // inode the new type, with the old one's contents
    if let Some(old) = existing.take_if(|old| old.bi_mode.d_type() != mode.d_type()) {
        let d = DirEntry { inum: old.bi_inum, name: name.to_owned() };
        recursive_remove(fs, dir_inum, dir, &d)?;
    }

    let mut child_inode: InodeUnpacked = Default::default();
    let mut child_subvol : Subvolume = Default::default();

    if let Some(existing) = existing {
        // Already exists — update
        child_inode = existing;

        child_inode.bi_mode = mode;
        child_inode.bi_uid = uid;
        child_inode.bi_gid = gid;
        child_inode.bi_dev = rdev.to_disk();

        // fsck_write_inode() has its own commit_do loop internally —
        // don't wrap it in trans_commit_do or it double-nests.
        {
            let trans = bcachefs_kernel::btree_trans!(fs);
            inode::fsck_write_inode(&trans, &mut child_inode)?;
        }
    } else {
        inode::init_early(fs, &mut child_inode);

        fs.trans_commit_do(
            None,
            CommitFlags::empty(),
            |t| {
                namei::create_trans(
                    t,
                    dir_inum,
                    dir,
                    &mut child_inode,
                    &mut child_subvol,
                    Some(os_name),
                    inode::Owner::stored(uid, gid),
                    mode,
                    rdev,
                    None,
                    None,
                    subvolume::SubvolInum::default(),
                    namei::CreateFlags::empty(),
                )
            },
        )?;
    }

    Ok(child_inode)
}

// st_*time is a time_t: 32 bits on some targets
#[allow(clippy::unnecessary_cast)]
fn copy_times(fs: &Fs, dst: &mut InodeUnpacked, src: &rustix::fs::Stat) {
    let to_bch_time = |sec: i64, nsec: i64| {
        fs.timespec_to_time(c::timespec64 { tv_sec: sec, tv_nsec: nsec as _ }) as u64
    };

    dst.bi_atime = to_bch_time(src.st_atime as i64, src.st_atime_nsec as i64);
    dst.bi_mtime = to_bch_time(src.st_mtime as i64, src.st_mtime_nsec as i64);
    dst.bi_ctime = to_bch_time(src.st_ctime as i64, src.st_ctime_nsec as i64);
}

fn copy_xattrs(
    fs: &Fs,
    dst: &mut InodeUnpacked,
    src: &CStr,
) -> Result<(), BchError> {
    let mut attrs_buf = vec![0u8; 65536]; // XATTR_LIST_MAX
    let attrs_size = match rustix::fs::llistxattr(src, &mut attrs_buf) {
        Ok(n) => n,
        Err(_) => {
            return Ok(()); // silently skip if xattrs not supported
        }
    };

    if attrs_size == 0 {
        return Ok(()); // silently skip if xattrs not supported
    }

    let mut acl_flags = Vec::new();

    let mut pos = 0usize;
    while pos < attrs_size {
        let end = attrs_buf[pos..attrs_size].iter().position(|&b| b == 0).unwrap() + pos;
        let attr_name = &attrs_buf[pos..end];
        pos = end + 1;

        let (xattr_type, stripped) = match XattrType::from_name(attr_name) {
            Some(v) => v,
            None => continue,
        };

        let mut val_buf = vec![0u8; 65536]; // XATTR_SIZE_MAX
        let attr_cstr = CString::new(attr_name).unwrap();
        let val_size = match rustix::fs::lgetxattr(src, &attr_cstr, &mut val_buf) {
            Ok(n) => n,
            Err(_) => continue,
        };

        // POSIX ACLs come in the xattr API's format; bcachefs stores its
        // own. get_acl() goes by the inode's flags, not the xattrs:
        // without them the ACLs are there and ignored.
        let acl;
        let value = if xattr_type.is_acl() {
            let Some(v) = acl_from_xattr(&val_buf[..val_size]) else {
                eprintln!("{}: {} isn't a POSIX ACL, not copied",
                          src.to_string_lossy(), String::from_utf8_lossy(attr_name));
                continue;
            };
            acl = v;
            acl_flags.push(
                if xattr_type == XattrType::POSIX_ACL_ACCESS {
                    InodeFlags::has_access_acl
                } else {
                    InodeFlags::has_default_acl
                });
            &acl[..]
        } else {
            &val_buf[..val_size]
        };

        match fs.trans_commit_do(
            None,
            CommitFlags::empty(),
            |t| {
                xattr::set_trans(
                    t,
                    subvol_inum(dst.bi_inum),
                    dst,
                    OsStr::from_bytes(stripped),
                    Some(value),
                    xattr_type,
                    0,
                )
            },
        ) {
            Ok(()) => (),
            Err(e) if e.matches(Errcode::ERANGE_xattr_set_too_big) => {
                eprintln!("{}: {} is too big to copy - not copied",
                          src.to_string_lossy(), String::from_utf8_lossy(stripped));
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    // Each xattr set above reads the inode back into @dst, and so does
    // creating a child when this is a directory. Set the flags after the
    // last xattr, and write them now, before the caller creates children.
    if acl_flags.is_empty() {
        return Ok(());
    }
    for flag in acl_flags {
        dst.set_flag(flag, true);
    }
    update_inode(fs, dst)
}

/// A POSIX ACL as the xattr API gives it - <linux/posix_acl_xattr.h>: a
/// version 2 header, then 8 byte entries - as bcachefs stores it. None if
/// it isn't one.
fn acl_from_xattr(value: &[u8]) -> Option<Vec<u8>> {
    const POSIX_ACL_XATTR_VERSION: u32 = 0x0002;

    let (header, entries) = value.split_at_checked(4)?;
    if u32::from_le_bytes(header.try_into().ok()?) != POSIX_ACL_XATTR_VERSION ||
       entries.len() % 8 != 0 {
        return None;
    }

    let entries: Vec<AclEntry> = entries.chunks_exact(8)
        .map(|e| AclEntry::new(u16::from_le_bytes([e[0], e[1]]),
                               u16::from_le_bytes([e[2], e[3]]),
                               u32::from_le_bytes([e[4], e[5], e[6], e[7]])).ok())
        .collect::<Option<_>>()?;

    let mut out = vec![0u8; acl::encoded_len(entries.iter().copied())];
    acl::encode(entries.iter().copied(), &mut out);
    Some(out)
}

fn write_data(
    fs: &Fs,
    dst_inode: &mut InodeUnpacked,
    offset: u64,
    data: &[u8],
) -> Result<(), BchError> {
    let result = fs.write(dst_inode.bi_inum, offset, 1, 1, data, u64::MAX)?;
    dst_inode.bi_sectors = (dst_inode.bi_sectors as i64 + result.sectors_delta) as u64;
    Ok(())
}

fn copy_data(
    fs: &Fs,
    dst_inode: &mut InodeUnpacked,
    src_fd: BorrowedFd<'_>,
    start: u64,
    end: u64,
) -> Result<(), BchError> {
    let block_size = fs.block_bytes();
    let mut pos = start;

    while pos < end {
        let len = std::cmp::min(end - pos, MAX_IO_SIZE as u64) as usize;
        let padded = (len as u64).next_multiple_of(block_size) as usize;

        let mut buf = io_buf(padded, Flags::empty())?;
        rustix::io::pread(src_fd, &mut buf[..len], pos)?;

        write_data(fs, dst_inode, pos, &buf)?;
        pos += len as u64;
    }

    Ok(())
}

fn link_data(
    fs: &Fs,
    dst: &mut InodeUnpacked,
    logical: u64,
    physical: u64,
    length: u64,
) -> Result<(), BchError> {
    let ca = fs.dev_get(0).expect("device 0, the one migrate links data on");
    let block_bytes = fs.block_bytes();

    assert!(logical  & (block_bytes - 1) == 0, "unaligned logical offset {logical}");
    assert!(physical & (block_bytes - 1) == 0, "unaligned physical offset {physical}");
    assert!(length   & (block_bytes - 1) == 0, "unaligned length {length}");

    let (mut logical, mut physical, mut length) = (logical >> 9, physical >> 9, length >> 9);
    let bucket_size = u64::from(ca.mi.get().bucket_size);

    assert!(physical + length <= ca.mi.get().nbuckets * bucket_size,
            "extent at sector {physical} of {length} sectors past the device's end");

    while length != 0 {
        let b = ca.sector_to_bucket(physical);
        let sectors = (bucket_size - (physical & (bucket_size - 1))).min(length);

        let mut k = DstRoomIn::<BkeyI, [u64; BKEY_U64S + BKEY_EXTENT_VAL_U64s_MAX]>::default();
        k.k = Bkey {
            type_: BkeyType::extent.0 as u8,
            p:     spos(dst.bi_inum, logical + sectors, u32::MAX),
            size:  sectors as u32,
            ..Bkey::new()
        };
        let generation = ca.bucket_gen(b, &read_lock()).expect("a bucket of the device");
        bkey_append_ptr(&mut k.reborrow(), ExtentPtr::new().with_offset(physical).with_dev(0).with_generation(generation))
            .expect("room for a pointer");

        let res = DiskReservation::new(fs);
        res.add(sectors, 1, ReservationFlags::nofail)?;

        fs.trans_commit_do(Some(&res), CommitFlags::empty(), |t| {
            let mut new = t.bkey_reassemble_room((&*k).into(), BKEY_EXTENT_U64s_MAX * size_of::<u64>())?;
            let opts = get_io_opts(t, None, new.as_sc())?;
            new.set_needs_reconcile(t, None, &opts, SetNeedsReconcileCtx::SET_NEEDS_RECONCILE_opt_change, 0)?;
            t.insert(Btree::extents, new, UpdateTriggerFlags::empty())
        })?;

        dst.bi_sectors += sectors;
        logical  += sectors;
        physical += sectors;
        length   -= sectors;
    }

    Ok(())
}

fn copy_link(
    fs: &Fs,
    dst_inum: subvolume::SubvolInum,
    dst: &mut InodeUnpacked,
    src: &CStr,
) -> Result<(), BchError> {
    let block_size = fs.block_bytes();

    let mut i_sectors_delta: i64 = 0;
    io_misc::fpunch(fs, dst_inum, 0, u64::MAX, &mut i_sectors_delta)?;
    dst.bi_sectors = (dst.bi_sectors as i64 + i_sectors_delta) as u64;

    let target = rustix::fs::readlinkat(rustix::fs::CWD, src, Vec::new())?;
    let target_bytes = target.as_bytes();
    let link_len = target_bytes.len() as u64;

    let padded = link_len.next_multiple_of(block_size) as usize;
    let mut buf = AlignedBox::<[u8], PAGE_SIZE>::try_new_zeroed_slice_gfp(padded, Flags::empty())?;
    buf[..target_bytes.len()].copy_from_slice(target_bytes);

    write_data(fs, dst, 0, &buf)
}

fn link_file_data(
    fs: &Fs,
    s: &mut CopyFsState,
    dst: &mut InodeUnpacked,
    src_fd: BorrowedFd<'_>,
    src_path: &CStr,
    src_size: u64,
) -> Result<(), BchError> {
    let block_size = fs.block_bytes();

    // First pass: check for unknown extents and fsync if found
    let fm = fiemap::Fiemap::new(&src_fd);
    for extent in fm {
        let extent = extent.map_err(|_| BchError::from(Errcode::EIO_copy_fs_fiemap_check))?;
        if extent.fe_flags.contains(fiemap::FiemapExtentFlags::UNKNOWN) {
            rustix::fs::fsync(src_fd)?;
            break;
        }
    }

    // Second pass: link or copy extents
    let fm = fiemap::Fiemap::new(&src_fd);
    for extent in fm {
        let extent = extent.map_err(|_| BchError::from(Errcode::EIO_copy_fs_fiemap_link))?;

        s.total_input += extent.fe_length;

        let src_max = src_size.next_multiple_of(block_size);
        let length = std::cmp::min(extent.fe_length, src_max - extent.fe_logical);
        let visible_len = std::cmp::min(src_size - extent.fe_logical, length);

        let needs_copy = s.migrate_type == MigrateType::Copy
            || extent.fe_flags.intersects(
                fiemap::FiemapExtentFlags::UNKNOWN
                    | fiemap::FiemapExtentFlags::ENCODED
                    | fiemap::FiemapExtentFlags::NOT_ALIGNED
                    | fiemap::FiemapExtentFlags::DATA_INLINE,
            );

        if needs_copy {
            copy_data(fs, dst, src_fd, extent.fe_logical, extent.fe_logical + visible_len)?;
            s.total_wrote += visible_len;
            continue;
        }

        // If the data is in bcachefs's superblock region, copy it
        if extent.fe_physical < s.reserve_start {
            copy_data(fs, dst, src_fd, extent.fe_logical, extent.fe_logical + visible_len)?;
            s.total_wrote += visible_len;
            continue;
        }

        if (extent.fe_logical & (block_size - 1)) != 0 || (length & (block_size - 1)) != 0 {
            let msg = format!("Unaligned extent in {} - can't handle", src_path.to_string_lossy());
            eprintln!("{}", msg);
            return Err(BchError::from(Errcode::EINVAL_copy_fs_unaligned_logical));
        }

        if (extent.fe_physical & (block_size - 1)) != 0 {
            let msg = format!("Unaligned extent in {} - can't handle", src_path.to_string_lossy());
            eprintln!("{}", msg);
            return Err(BchError::from(Errcode::EINVAL_copy_fs_unaligned_physical));
        }

        range_add(&mut s.extents, extent.fe_physical, length);
        link_data(fs, dst, extent.fe_logical, extent.fe_physical, length)?;
        s.total_linked += length;
    }

    Ok(())
}

/// Add a range to the extents list.
fn range_add(extents: &mut Vec<(u64, u64)>, start: u64, len: u64) {
    extents.push((start, start + len));
}

/// Sort and merge overlapping ranges.
fn ranges_sort_merge(extents: &mut Vec<(u64, u64)>) {
    extents.sort_by_key(|&(start, _)| start);
    let mut i = 0;
    while i + 1 < extents.len() {
        if extents[i].1 >= extents[i + 1].0 {
            extents[i].1 = std::cmp::max(extents[i].1, extents[i + 1].1);
            extents.remove(i + 1);
        } else {
            i += 1;
        }
    }
}

/// Iterate over holes in [0, end) not covered by extents.
fn for_each_hole(
    extents: &[(u64, u64)],
    end: u64,
    mut f: impl FnMut(u64, u64) -> Result<(), BchError>,
) -> Result<(), BchError> {
    let mut pos = 0u64;
    for &(start, stop) in extents {
        if pos < start {
            f(pos, start)?;
        }
        pos = stop;
    }
    if pos < end {
        f(pos, end)?;
    }
    Ok(())
}

/// Range of bytes [start, end).
struct Range {
    start: u64,
    end: u64,
}

fn align_range(r: Range, bs: u64) -> Range {
    Range {
        start: r.start / bs * bs,
        end: r.end.next_multiple_of(bs),
    }
}

fn seek_data(fd: BorrowedFd<'_>, i_size: u64, offset: u64) -> Range {
    use rustix::fs::{seek, SeekFrom};
    let s = match seek(fd, SeekFrom::Data(offset)) {
        Ok(s) => s,
        Err(_) => return Range { start: 0, end: 0 },
    };
    let e = seek(fd, SeekFrom::Hole(s)).unwrap_or(i_size);
    Range { start: s, end: e }
}

fn seek_data_aligned(fd: BorrowedFd<'_>, i_size: u64, offset: u64, bs: u64) -> Range {
    let mut r = align_range(seek_data(fd, i_size, offset), bs);
    if r.end == 0 {
        return r;
    }
    loop {
        let n = align_range(seek_data(fd, i_size, r.end), bs);
        if n.end == 0 || r.end < n.start {
            break;
        }
        r.end = n.end;
    }
    r
}

fn seek_mismatch(buf1: &[u8], buf2: &[u8], mut offset: usize, len: usize) -> Range {
    while offset < len && buf1[offset] == buf2[offset] {
        offset += 1;
    }
    if offset == len {
        return Range { start: 0, end: 0 };
    }
    let start = offset;
    while offset < len && buf1[offset] != buf2[offset] {
        offset += 1;
    }
    Range { start: start as u64, end: offset as u64 }
}

fn seek_mismatch_aligned(buf1: &[u8], buf2: &[u8], offset: usize, len: usize, bs: u64) -> Range {
    let mut r = align_range(seek_mismatch(buf1, buf2, offset, len), bs);
    if r.end != 0 {
        loop {
            let n = align_range(seek_mismatch(buf1, buf2, r.end as usize, len), bs);
            if n.end == 0 || r.end < n.start {
                break;
            }
            r.end = n.end;
        }
    }
    r
}

fn copy_sync_file_range(
    fs: &Fs,
    s: &mut CopyFsState,
    dst_inum: subvolume::SubvolInum,
    dst: &mut InodeUnpacked,
    src_fd: BorrowedFd<'_>,
    src_size: u64,
    range: &Range,
) -> Result<(), BchError> {
    let block_size = fs.block_bytes();
    let mut start = range.start;

    while start != range.end {
        let b = std::cmp::min(range.end - start, MAX_IO_SIZE as u64) as usize;

        let mut src_buf = io_buf(b, Flags::empty())?;
        let read_len = std::cmp::min(b, (src_size - start) as usize);
        rustix::io::pread(src_fd, &mut src_buf[..read_len], start)?;

        let mut dst_buf = io_buf(b, Flags::empty())?;
        fs.read(dst_inum, start, dst, &mut dst_buf)?;

        let mut m = Range { start: 0, end: 0 };
        loop {
            m = seek_mismatch_aligned(&src_buf, &dst_buf, m.end as usize, b, block_size);
            if m.end == 0 {
                break;
            }
            write_data(fs, dst, start + m.start, &src_buf[m.start as usize..m.end as usize])?;
            s.total_wrote += m.end - m.start;
        }

        start += b as u64;
    }

    Ok(())
}

fn copy_sync_file_data(
    fs: &Fs,
    s: &mut CopyFsState,
    dst_inum: subvolume::SubvolInum,
    dst: &mut InodeUnpacked,
    src_fd: BorrowedFd<'_>,
    src_size: u64,
) -> Result<(), BchError> {
    let block_size = fs.block_bytes();
    let mut i_sectors_delta: i64 = 0;

    let mut prev = Range { start: 0, end: 0 };

    loop {
        let next = seek_data_aligned(src_fd, src_size, prev.end, block_size);
        if next.end == 0 {
            break;
        }

        if next.start != 0 {
            io_misc::fpunch(fs, dst_inum, prev.end >> 9, next.start >> 9, &mut i_sectors_delta)?;
        }

        copy_sync_file_range(fs, s, dst_inum, dst, src_fd, src_size, &next)?;
        s.total_input += next.end - next.start;
        prev = next;
    }

    // End of file — truncate remaining
    io_misc::fpunch(fs, dst_inum, prev.end >> 9, u64::MAX, &mut i_sectors_delta)?;

    Ok(())
}

/// Directory entry from bcachefs readdir.
struct DirEntry {
    inum:   u64,
    name:   CString,
}

/// What dirent::readdir() emits to: all of the directory's entries.
struct DirEntries<'e> {
    pos:     u64,
    entries: &'e mut Vec<DirEntry>,
}

impl dirent::DirEmit for DirEntries<'_> {
    fn pos(&self) -> u64 {
        self.pos
    }

    fn set_pos(&mut self, pos: u64) {
        self.pos = pos;
    }

    fn emit(&mut self, name: &[u8], _pos: u64, inum: u64, _d_type: DType) -> bool {
        let cname = CString::new(name).unwrap_or_else(|_| CString::new("?").unwrap());
        self.entries.push(DirEntry { inum, name: cname });
        true
    }
}

fn simple_readdir(
    fs: &Fs,
    dir_inum: subvolume::SubvolInum,
    dir: &mut InodeUnpacked,
) -> Result<Vec<DirEntry>, BchError> {
    let mut hash_info = str_hash::hash_info_init(fs, dir)?;

    let mut entries = Vec::new();
    dirent::readdir(fs, dir_inum, &mut hash_info, &mut DirEntries { pos: 0, entries: &mut entries })?;
    Ok(entries)
}

fn recursive_remove(
    fs: &Fs,
    dir_inum: subvolume::SubvolInum,
    dir: &mut InodeUnpacked,
    d: &DirEntry,
) -> Result<(), BchError> {
    let child_inum = subvolume::SubvolInum { subvol: dir_inum.subvol, inum: d.inum };

    let mut child = inode::find_by_inum(fs, child_inum)?;

    if child.bi_mode.is_dir() {
        let child_dirents = simple_readdir(fs, child_inum, &mut child)?;
        for entry in &child_dirents {
            recursive_remove(fs, child_inum, &mut child, entry)?;
        }
    }

    unlink_and_rm(fs, dir_inum, dir, &d.name)
}

/// A directory being copied into, while the walk is in it: @stale is what
/// it held, less what the source has had so far.
struct DstDir {
    inode:  InodeUnpacked,
    /// The source's, for its times; none for the root, whose times copy_fs()
    /// sets when it's done with it
    stat:   Option<rustix::fs::Stat>,
    stale:  BTreeMap<CString, DirEntry>,
}

impl DstDir {
    fn new(fs: &Fs, mut inode: InodeUnpacked, stat: Option<rustix::fs::Stat>) -> Result<Self, BchError> {
        let stale = simple_readdir(fs, subvol_inum(inode.bi_inum), &mut inode)?
            .into_iter()
            .map(|d| (d.name.clone(), d))
            .collect();
        Ok(DstDir { inode, stat, stale })
    }

    /// The walk has left it: what the source doesn't have goes, and then it
    /// takes the source's times, which creating its children changed.
    fn finish(mut self, fs: &Fs, s: &CopyFsState) -> Result<InodeUnpacked, BchError> {
        let dir_inum = subvol_inum(self.inode.bi_inum);

        for d in self.stale.values() {
            if dir_inum == subvolume::SubvolInum::ROOT && d.name.to_bytes() == b"lost+found" {
                continue;
            }
            if s.verbosity > 1 {
                println!("deleting {}", d.name.to_string_lossy());
            }
            recursive_remove(fs, dir_inum, &mut self.inode, d)?;
        }

        if let Some(stat) = self.stat {
            copy_times(fs, &mut self.inode, &stat);
            update_inode(fs, &self.inode)?;
        }
        Ok(self.inode)
    }
}

/// The order a directory's entries are copied in: by type, then name.
fn copy_order<'a>(e: &'a walkdir::cursor::CursorEntry<'_>) -> (u8, &'a [u8]) {
    let ty = e.dir_entry().file_type();
    let dtype = if ty.is_file() {
        DT_REG
    } else if ty.is_dir() {
        DT_DIR
    } else if ty.is_symlink() {
        DT_LNK
    } else {
        0
    };
    (dtype, e.dir_entry().file_name().as_bytes())
}

/// The tree under @src copied into @root, whose directory entries the source
/// doesn't have are deleted.
fn copy_dir(
    fs: &Fs,
    s: &mut CopyFsState,
    root: &mut InodeUnpacked,
    src: OwnedFd,
    src_path: &CStr,
) -> Result<(), BchError> {
    let mut noatime = walkdir::OpenOptions::new();
    noatime.custom_flags(libc::O_NOATIME);

    let mut walk = Cursor::builder()
        .min_depth(1)
        .sort_by(|a, b| copy_order(a).cmp(&copy_order(b)))
        .open_options(noatime)
        .build_from(src.into());
    let src_path = Path::new(OsStr::from_bytes(src_path.to_bytes()));
    let mut dirs = vec![DstDir::new(fs, std::mem::take(root), None)?];

    while let Some(entry) = walk.next() {
        let entry = entry.map_err(|e| {
            eprintln!("{}", walk_error(src_path, &e));
            std::io::Error::from(e)
        })?;

        while dirs.len() > entry.dir_entry().depth() {
            dirs.pop().unwrap().finish(fs, s)?;
        }

        let dent = entry.dir_entry();
        let is_dir = dent.file_type().is_dir();
        let name = CString::new(dent.file_name().as_bytes()).expect("a dirent's name has no NUL");
        let path = CString::new(src_path.join(dent.relative_path()).into_os_string().into_vec())
            .expect("a path of names with no NUL");
        let parent = entry.parent().expect("a parent: no max_open, so every directory stays open");

        match copy_entry(fs, s, dirs.last_mut().unwrap(), parent, &name, &path)? {
            Some(dir) => dirs.push(dir),
            None if is_dir => walk.skip_current_dir(),
            None => {}
        }
    }

    while dirs.len() > 1 {
        dirs.pop().unwrap().finish(fs, s)?;
    }
    *root = dirs.pop().unwrap().finish(fs, s)?;
    Ok(())
}

/// @name in @parent, at @path, copied into @dir: if it's a directory to copy
/// the contents of, the one it was copied to.
fn copy_entry(
    fs: &Fs,
    s: &mut CopyFsState,
    dir: &mut DstDir,
    parent: &walkdir::cursor::Dir,
    name: &CStr,
    path: &CStr,
) -> Result<Option<DstDir>, BchError> {
    let Ok(stat) = rustix::fs::statat(parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) else {
        return Ok(None);
    };
    dir.stale.remove(name);

    if name.to_bytes() == b"lost+found" {
        return Ok(None);
    }

    // an ino_t: 32 bits on some targets
    #[allow(clippy::unnecessary_cast)]
    let src_ino = stat.st_ino as u64;

    if s.migrate_type == MigrateType::Migrate && src_ino == s.bcachefs_inum {
        return Ok(None);
    }

    s.total_files += 1;

    if s.migrate_type == MigrateType::Migrate && stat.st_dev != s.dev {
        eprintln!("{} does not have correct st_dev!", path.to_string_lossy());
        return Err(BchError::from(Errcode::EINVAL_migrate_st_dev));
    }

    let dir_inum = subvol_inum(dir.inode.bi_inum);
    let hardlinked = FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink > 1;

    if hardlinked {
        if let Some(&dst_ino) = s.hardlinks.get(&src_ino) {
            create_or_update_link(fs, dir_inum, &mut dir.inode, name, subvol_inum(dst_ino))?;
            return Ok(None);
        }
    }

    let mut inode = create_or_update_file(
        fs, dir_inum, &mut dir.inode, name,
        stat.st_uid, stat.st_gid,
        umode_t(stat.st_mode as u16), dev_t::from_user(stat.st_rdev),
    )?;

    let dst_child_inum = subvol_inum(inode.bi_inum);

    if hardlinked {
        s.hardlinks.insert(src_ino, inode.bi_inum);
    }

    // copy_xattrs() and copy_link() go by name
    rustix::process::fchdir(parent)?;
    copy_xattrs(fs, &mut inode, name)?;

    match mode_to_type(stat.st_mode) {
        DT_DIR => return Ok(Some(DstDir::new(fs, inode, Some(stat))?)),
        DT_REG => {
            inode.bi_size = stat.st_size as u64;

            let fd = rustix::fs::openat(parent, name,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOATIME |
                rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty())?;

            if s.migrate_type == MigrateType::Migrate {
                link_file_data(fs, s, &mut inode, fd.as_fd(), path, stat.st_size as u64)?;
            } else {
                copy_sync_file_data(fs, s, dst_child_inum, &mut inode, fd.as_fd(), stat.st_size as u64)?;
            }
        }
        DT_LNK => {
            inode.bi_size = stat.st_size as u64;
            copy_link(fs, dst_child_inum, &mut inode, name)?;
        }
        _ => {
            // DT_FIFO, DT_CHR, DT_BLK, DT_SOCK, DT_WHT — nothing else to copy
        }
    }

    copy_times(fs, &mut inode, &stat);
    update_inode(fs, &inode)?;
    Ok(None)
}

fn first_device_total_sectors(fs: &Fs) -> u64 {
    let ca = fs.dev_get(0).expect("device 0 should exist");
    ca.mi.get().nbuckets * ca.mi.get().bucket_size as u64
}

fn reserve_old_fs_space(
    fs: &Fs,
    root_inode: &mut InodeUnpacked,
    extents: &mut Vec<(u64, u64)>,
    reserve_start: u64,
) -> Result<(), BchError> {
    let total_sectors = first_device_total_sectors(fs);

    let root_inum = subvol_inum(root_inode.bi_inum);
    let name = CString::new("old_migrated_filesystem").unwrap();
    let mut dst = create_or_update_file(
        fs, root_inum, root_inode,
        &name, 0, 0, S_IFREG | umode_t(0o400), dev_t::NONE,
    )?;
    dst.bi_size = total_sectors << 9;

    ranges_sort_merge(extents);

    for_each_hole(extents, total_sectors << 9, |hole_start, hole_end| {
        if hole_end <= reserve_start {
            return Ok(());
        }
        let start = std::cmp::max(hole_start, reserve_start);
        link_data(fs, &mut dst, start, start, hole_end - start)
    })?;

    update_inode(fs, &dst)
}

/// Copy a POSIX directory tree into a bcachefs filesystem.
///
/// Entry point for both `bcachefs format --source` and `bcachefs migrate`.
pub fn copy_fs(
    fs: &Fs,
    s: &mut CopyFsState,
    src_fd: BorrowedFd<'_>,
    src_path: &CStr,
) -> Result<(), BchError> {
    let stat = rustix::fs::fstat(src_fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        eprintln!("{} is not a directory", src_path.to_string_lossy());
        return Err(BchError::from(Errcode::ENOTDIR_copy_fs_src));
    }

    if s.migrate_type == MigrateType::Migrate {
        rustix::fs::syncfs(src_fd)?;
    }

    let mut root_inode = inode::find_by_inum(fs, subvolume::SubvolInum::ROOT)?;

    rustix::process::fchdir(src_fd)?;

    let dot = CString::new(".").unwrap();
    copy_xattrs(fs, &mut root_inode, &dot)?;

    copy_dir(fs, s, &mut root_inode, rustix::io::dup(src_fd)?, src_path)?;

    if s.migrate_type == MigrateType::Migrate {
        reserve_old_fs_space(fs, &mut root_inode, &mut s.extents, s.reserve_start)?;
    }

    copy_times(fs, &mut root_inode, &stat);
    update_inode(fs, &root_inode)?;

    // Print summary
    println!("Total files:\t{}", s.total_files);
    print!("Total input:\t");
    print_human_readable(s.total_input);
    println!();

    if s.total_wrote > 0 {
        print!("Wrote:\t");
        print_human_readable(s.total_wrote);
        println!();
    }

    if s.total_linked > 0 {
        print!("Linked:\t");
        print_human_readable(s.total_linked);
        println!();
    }

    Ok(())
}

fn print_human_readable(bytes: u64) {
    if bytes >= 1 << 30 {
        print!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64);
    } else if bytes >= 1 << 20 {
        print!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64);
    } else if bytes >= 1 << 10 {
        print!("{:.1} KiB", bytes as f64 / (1u64 << 10) as f64);
    } else {
        print!("{} B", bytes);
    }
}
