use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::fd::AsFd;
use anyhow::{anyhow, bail, Result};
use bcachefs_kernel::btree::bkey::ValidateFlags;
use bcachefs_kernel::os::blkdev;
use bcachefs_kernel::format::Sb;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::util::vstructs::Head;
use bcachefs_kernel::sb::SbFieldType;
use clap::Parser;

use crate::commands::opts::preset;
use crate::util::parse_human_size;
use bcachefs_kernel::sb::io::{read_super, SbBuf, BCACHE_MAGIC, BCHFS_MAGIC, SbResize};
use bcachefs_kernel::util::{vstructs::Unvalidated, HumanReadable, Printbuf};
use bcachefs_kernel::util::alloc::{Box, Flags, IoAligned, KVmalloc};
use bcachefs_kernel::sb::members::sb_member;
use crate::commands::format_util::{self, SUPERBLOCK_SIZE_DEFAULT};

/// Attempt to recover an overwritten superblock from backups
#[derive(Parser, Debug)]
#[command(about = "Attempt to recover overwritten superblock from backups")]
pub struct RecoverSuperCli {
    /// Size of filesystem on device, in bytes
    #[arg(short = 'd', long = "dev_size")]
    dev_size: Option<String>,

    /// Offset to probe, in bytes (must be a multiple of 512)
    #[arg(short = 'o', long = "offset")]
    offset: Option<String>,

    /// Length in bytes to scan from start and end of device
    #[arg(short = 'l', long = "scan_len")]
    scan_len: Option<String>,

    /// Member device to recover from, in a multi-device fs
    #[arg(short = 's', long = "src_device")]
    src_device: Option<String>,

    /// Index of this device, if recovering from another device
    #[arg(short = 'i', long = "dev_idx")]
    dev_idx: Option<i32>,

    /// Recover without prompting
    #[arg(short = 'y', long = "yes")]
    yes: bool,

    /// Increase logging level
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,

    /// Device to recover
    #[arg(required = true)]
    device: String,
}

fn sb_last_mount_time(sb: &Sb) -> u64 {
    (0..sb.nr_devices as i32)
        .map(|i| {
            let m = sb_member(sb, i as u32).unwrap_or_else(pin_init::zeroed);
            m.last_mount.get()
        })
        .max()
        .unwrap_or(0)
}

fn validate_sb(sb: SbBuf<Unvalidated>, offset_sectors: u64) -> Result<SbBuf, Printbuf> {
    let mut err = Printbuf::new();
    sb.validate(&OptsGiven::default(), offset_sectors, ValidateFlags::empty(), &mut err)
        .map_err(|_| err)
}

/// A buffer to read @len bytes of a device into: aligned, so a superblock
/// read into it is one, at any sector's offset.
fn read_buf(len: usize) -> Option<Box<IoAligned<[u8]>, KVmalloc>> {
    Box::try_zeroed_io_slice_in(len, KVmalloc, Flags::empty()).ok()
}

fn probe_one_super(dev: &File, sb_size: usize, offset: u64, verbose: bool) -> Option<SbBuf> {
    let mut buf = read_buf(sb_size)?;
    let r = dev.read_at(&mut buf.0, offset).ok()?;
    if r < sb_size {
        return None;
    }

    let sb = validate_sb(SbBuf::from_bytes(&buf.0).ok()?, offset >> 9).ok()?;

    if verbose {
        println!("found superblock at {}", HumanReadable(offset));
    }

    Some(sb)
}

fn probe_sb_range(dev: &File, start: u64, end: u64, verbose: bool) -> Vec<SbBuf> {
    let start = start & !511u64;
    let end = end & !511u64;
    let buflen = (end - start) as usize;
    let Some(mut buf) = read_buf(buflen) else { return Vec::new() };

    let Ok(r) = dev.read_at(&mut buf.0, start) else { return Vec::new() };
    if r < buflen {
        return Vec::new();
    }

    let magic_off = std::mem::offset_of!(Head<Sb>, magic);
    let mut results = Vec::new();
    let mut offset = 0usize;

    while offset < buflen {
        /* cheap candidate filter before copying out a full superblock: */
        let magic = buf.0.get(offset + magic_off..offset + magic_off + 16);
        if magic != Some(&BCACHE_MAGIC) && magic != Some(&BCHFS_MAGIC) {
            offset += 512;
            continue;
        }

        let sb = match SbBuf::from_bytes(&buf.0[offset..]) {
            Ok(sb) => sb,
            Err(e) => {
                eprintln!("found sb {} {}", start + offset as u64, e);
                offset += 512;
                continue;
            }
        };

        let sb = match validate_sb(sb, (start + offset as u64) >> 9) {
            Ok(sb) => sb,
            Err(err) => {
                eprintln!("found sb {} that failed to validate: {}", start + offset as u64, err);
                offset += 512;
                continue;
            }
        };

        if verbose {
            println!("found superblock at {}", HumanReadable(start + offset as u64));
        }

        results.push(sb);
        offset += 512;
    }

    results
}

fn recover_from_scan(
    dev: &File,
    dev_size: u64,
    offset: u64,
    scan_len: u64,
    verbose: bool,
) -> Result<SbBuf> {
    let mut sbs: Vec<SbBuf> = if offset != 0 {
        probe_one_super(dev, SUPERBLOCK_SIZE_DEFAULT as usize * 512, offset, verbose)
            .into_iter().collect()
    } else {
        let mut v = probe_sb_range(dev, 4096, scan_len, verbose);
        v.extend(probe_sb_range(dev, dev_size - scan_len, dev_size, verbose));
        v
    };

    if sbs.is_empty() {
        bail!("Found no bcachefs superblocks");
    }

    // Pick the most recently mounted superblock
    sbs.sort_by_key(|sb| sb_last_mount_time(sb.sb()));
    Ok(sbs.pop().unwrap())
}

fn recover_from_member(src_device: &str, dev_idx: i32, dev_size: u64) -> Result<SbBuf> {
    let mut opts = preset::INSPECT;

    let mut src_sb = read_super(&bcachefs_kernel::path_to_cstr(src_device), &mut opts, None)
        .map_err(|e| anyhow!("Error opening {}: {}", src_device, e))?;

    let nr_devices = src_sb.sb().nr_devices as i32;
    if dev_idx < 0 || dev_idx >= nr_devices {
        return Err(anyhow!("Device index {} out of range (filesystem has {} devices)",
                           dev_idx, nr_devices));
    }

    let m = sb_member(src_sb.sb(), dev_idx as u32).unwrap_or_else(pin_init::zeroed);
    if m.uuid.b == [0u8; 16] {
        return Err(anyhow!("Member {} does not exist in source superblock", dev_idx));
    }

    src_sb.field_delete(SbFieldType::journal);
    src_sb.field_delete(SbFieldType::journal_v2);
    src_sb.sb_mut().dev_idx = dev_idx as u8;

    // Read fields safely before layout mutation
    let sb = src_sb.sb();
    let block_size = sb.block_size.get() as u32;
    let bucket_size = m.bucket_size.get() as u32;
    let sb_max_size = 1u32 << sb.layout.sb_max_size_bits;

    format_util::sb_layout_init(
        &mut src_sb.sb_mut().layout,
        block_size << 9,
        bucket_size << 9,
        sb_max_size,
        Sb::SECTOR as u64,
        dev_size >> 9,
        false,
    )?;

    // Copy to an owned buffer; src_sb's Drop will free the C allocation
    Ok(SbBuf::from_sb(src_sb.sb()))
}

fn cmd_recover_super(cli: RecoverSuperCli) -> Result<()> {

    if cli.src_device.is_some() && cli.dev_idx.is_none() {
        return Err(anyhow!("--src_device requires --dev_idx"));
    }
    if cli.dev_idx.is_some() && cli.src_device.is_none() {
        return Err(anyhow!("--dev_idx requires --src_device"));
    }

    let offset = match &cli.offset {
        Some(s) => {
            let v = parse_human_size(s)?;
            if v & 511 != 0 {
                return Err(anyhow!("offset must be a multiple of 512"));
            }
            v
        }
        None => 0,
    };

    let scan_len = match &cli.scan_len {
        Some(s) => parse_human_size(s)?,
        None => 16 << 20,
    };

    let dev_file = std::fs::OpenOptions::new()
        .read(true).write(true)
        .open(&cli.device)
        .map_err(|e| anyhow!("{}: {}", cli.device, e))?;

    let dev_size = match &cli.dev_size {
        Some(s) => parse_human_size(s)?,
        None => blkdev::size(dev_file.as_fd())?,
    };

    let mut sb_buf = if let Some(ref src) = cli.src_device {
        recover_from_member(src, cli.dev_idx.unwrap(), dev_size)?
    } else {
        recover_from_scan(&dev_file, dev_size, offset, scan_len, cli.verbose)?
    };

    let mut buf = Printbuf::new();
    bcachefs_kernel::sb::io::sb_to_text(&mut buf, None, sb_buf.sb().as_unvalidated(), true, SbFieldType::members_v2.into());
    println!("Found superblock:\n{}", buf);

    if cli.yes {
        println!("Recovering");
    } else {
        print!("Recover? ");
    }

    if cli.yes || crate::util::ask_yn() {
        format_util::super_write(dev_file.as_fd(), sb_buf.sb_mut());
    }

    crate::commands::format_util::trigger_udev_for_paths(&[&cli.device]);

    if cli.src_device.is_some() {
        println!("Recovered device will no longer have a journal, please run fsck");
    }

    Ok(())
}

pub const CMD: super::CmdDef = typed_cmd!("recover-super", "Recover damaged superblock", RecoverSuperCli, cmd_recover_super);
