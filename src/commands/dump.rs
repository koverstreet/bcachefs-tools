use bcachefs_kernel::format::{BkeyType, SbLayout, Bkey, BKEY_U64s,
    Bset, Btree, BTREE_MAX_DEPTH, BtreeNodeFirstEntry, BtreeNodeEntry,
    Jset, MetadataVersion};
use bcachefs_kernel::fs::Dev;
use bcachefs_kernel::sb::members::{DevIoRef, DevReadRefKind};
use bcachefs_kernel::btree::bkey::prelude::*;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;

use bcachefs_kernel::{btree, POS_MIN};
use bcachefs_kernel::btree::{bkey::{AnyKeyS, BkeyP, BkeyS}, compat::bkey_compat, node::NodeMeta, read::BsetHolder};
use bcachefs_kernel::data::inline_data::{Inline, InlineDataMut};
use bcachefs_kernel::posix::dirent_format::{Dirent, RawNames};
use bcachefs_kernel::data::ptrs::Ptrs;
use bcachefs_kernel::data::extents_format::{ExtentPtr, InlineDataCsum};
use bcachefs_kernel::opts::{OptsGiven, FsckErrOpt};
use bcachefs_kernel::sb::members_format;
use bcachefs_kernel::errcode::BchError;
use bcachefs_kernel::fs::Fs;
use bcachefs_kernel::os::blkdev;
use bcachefs_kernel::journal::read::{entry_type, JsetEntryType};
use bcachefs_kernel::util::vstructs::{cast_plain, plain_bytes_mut, UnvalidatedWalk, Head, SelfSized, State, Unvalidated};

use crate::commands::opts::preset;
use crate::qcow2::{self, Qcow2Image, Ranges, range_add, ranges_sort};

// The sanitize path's crypto: a bset - a node's first, or a later entry's, at
// byte @offset of the node - at the start of @buf, checked whole already.

/// Decrypted, or encrypted again: ChaCha20 is its own inverse.
fn bset_encrypt(fs: &Fs, buf: &mut [u8], first: bool, offset: u32) -> Result<(), BchError> {
    if first {
        BtreeNodeFirstEntry::<Unvalidated>::of_mut(buf).crypt(fs, offset)
    } else {
        BtreeNodeEntry::<Unvalidated>::of_mut(buf).crypt(fs, offset)
    }
}

fn bset_csum_set(fs: &Fs, buf: &mut [u8], first: bool, offset: u32) {
    fn set<H: BsetHolder + ?Sized>(fs: &Fs, n: &mut H, offset: u32) {
        n.set_csum(n.checksum(fs, offset));
    }

    if first {
        set(fs, BtreeNodeFirstEntry::<Unvalidated>::of_mut(buf), offset)
    } else {
        set(fs, BtreeNodeEntry::<Unvalidated>::of_mut(buf), offset)
    }
}

// ---- Dump CLI ----

/// Dump filesystem metadata to a qcow2 image
#[derive(Parser, Debug)]
#[command(about = "Dump filesystem metadata to a qcow2 image")]
pub struct DumpCli {
    /// Output filename (without .qcow2 extension)
    #[arg(short = 'o')]
    output: String,

    /// Force; overwrite existing files
    #[arg(short = 'f', long)]
    force: bool,

    /// Sanitize inline data and optionally filenames (data or filenames)
    #[arg(short = 's', long, num_args = 0..=1, default_missing_value = "data")]
    sanitize: Option<String>,

    /// Don't dump entire journal, just dirty entries
    #[arg(long)]
    nojournal: bool,

    /// Dump only the lowest-device-index replica of each btree node, rewriting
    /// the other replica pointers to an invalid device. Produces a much smaller
    /// metadata image that still reads back cleanly (the surviving replica is
    /// the only one the read path will consider).
    #[arg(long)]
    single_replica: bool,

    /// Also dump every btree node a scan of the devices finds - each copy,
    /// stale versions too - not only those reachable from the btree roots:
    /// for a filesystem whose roots or journal don't lead to its nodes. Reads
    /// the buckets the btree bitmap marks.
    #[arg(long)]
    scan: bool,

    /// Scan every bucket for btree nodes, not only those the btree bitmap
    /// marks: for a bitmap rebuilt from btrees that didn't read
    #[arg(long, requires = "scan")]
    ignore_btree_bitmap: bool,

    /// Open devices without O_EXCL
    #[arg(long)]
    noexcl: bool,

    /// Verbose output
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Devices to dump
    #[arg(required = true)]
    devices: Vec<String>,
}

// ---- Undump CLI ----

/// Convert a qcow2 image back to a raw device image
#[derive(Parser, Debug)]
#[command(about = "Convert qcow2 dump files back to raw device images")]
pub struct UndumpCli {
    /// Overwrite existing output files
    #[arg(short = 'f', long = "force")]
    force: bool,

    /// qcow2 files to convert
    #[arg(required = true)]
    files: Vec<String>,
}

fn cmd_undump(cli: UndumpCli) -> Result<()> {
    let suffix = ".qcow2";

    struct FileEntry {
        input: String,
        output: String,
    }

    let mut entries = Vec::new();

    for f in &cli.files {
        if !f.ends_with(suffix) {
            return Err(anyhow!("{} not a qcow2 image?", f));
        }

        let output = f[..f.len() - suffix.len()].to_string();

        if !cli.force && Path::new(&output).exists() {
            return Err(anyhow!("{} already exists", output));
        }

        entries.push(FileEntry { input: f.clone(), output });
    }

    for e in &entries {
        let infile = std::fs::File::open(&e.input)
            .map_err(|err| anyhow!("{}: {}", e.input, err))?;

        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.write(true).create(true);
        if !cli.force {
            open_opts.create_new(true);
        } else {
            open_opts.truncate(false);
        }

        let outfile = open_opts.open(&e.output)
            .map_err(|err| anyhow!("{}: {}", e.output, err))?;

        qcow2::qcow2_to_raw(infile.as_fd(), outfile.as_fd())?;
    }

    Ok(())
}

// ---- Sanitize implementation ----

/// Sanitize a bkey value region in-place. Returns true if modified.
///
///  - inline data, any type: its data zeroed, and its checksum, if it has one,
///    set to none
///  - dirent: its names - both, casefolded - filled with 'X', their lengths
///    and padding kept
///
/// What the write path should do to each buffer before dumping it.
#[derive(Clone, Copy)]
struct SanitizeOpts {
    /// Zero inline data extents, and (with `sanitize_filenames`) scramble dirent
    /// names.
    sanitize:           bool,
    sanitize_filenames: bool,
    /// Keep only the lowest-device-index replica of each btree_ptr, rewriting
    /// the rest to an invalid device.
    single_replica:     bool,
}

/// A member index that names no device (`MEMBER_INVALID`); the read
/// path skips ptrs pointing at it.
const MEMBER_INVALID: u8 = members_format::MEMBER_INVALID as u8;

/// De-replicate a btree pointer key in place: keep the pointer on the lowest
/// device index and set every other pointer's device to `MEMBER_INVALID`.
/// Returns whether it changed anything. The surviving replica is the one the
/// dump actually wrote, and the only one the read path will consider.
fn derep(fs: &Fs, k: AnyKeyS<'_, Unvalidated>) -> bool {
    let Some(mut k) = k.arm::<Ptrs>() else { return false };
    let min_dev = k.ptrs(fs)
        .map(|p| p.dev())
        .filter(|&d| d != MEMBER_INVALID)
        .min();
    let Some(min_dev) = min_dev else { return false };

    let mut modified = false;
    for p in k.ptrs_mut(fs) {
        if p.dev() != min_dev {
            p.set_dev(MEMBER_INVALID);
            modified = true;
        }
    }
    modified
}

/// Per-value transform, dispatched by key type. Handles both `--single-replica`
/// de-replication (btree pointers) and `--sanitize` scrubbing (inline data,
/// filenames). Called for every key in both btree nodes and journal entries, so
/// de-replication reaches the btree_root pointers carried in the journal as well
/// as the interior/leaf pointers in btree nodes. Returns whether it modified.
fn sanitize_val(fs: &Fs, mut k: AnyKeyS<'_, Unvalidated>, opts: SanitizeOpts) -> bool {
    const BTREE_PTR:            BkeyType = BkeyType::btree_ptr;
    const BTREE_PTR_V2:         BkeyType = BkeyType::btree_ptr_v2;
    const DIRENT:               BkeyType = BkeyType::dirent;

    match k.k.key_type() {
        BTREE_PTR | BTREE_PTR_V2 if opts.single_replica => derep(fs, k),
        _ if opts.sanitize && k.is::<Inline>() => {
            if let Some(mut d) = InlineDataMut::of(k.as_s()) {
                d.data().fill(0);
                // zeroed, so no checksum: else every read of it fails
                if let Some(h) = d.csum() {
                    *h = InlineDataCsum { flags: h.flags, offset: h.offset, ..Default::default() };
                }
            }
            true
        }
        DIRENT if opts.sanitize && opts.sanitize_filenames => {
            let Some(d) = k.arm::<Dirent>() else { return false };
            let raw = RawNames::new(d.as_sc());
            let (casefold, name_len) = (raw.casefold, raw.name_len);
            let v = d.into_v_mut();
            if casefold {
                let c = v.casefold_mut();
                Unvalidated::or_have(c.d_name_mut()).fill(b'X');
                Unvalidated::or_have(c.d_cf_name_mut()).fill(b'X');
            } else {
                v.plain_mut().d_name_mut()[..name_len].fill(b'X');
            }
            true
        }
        _ => false,
    }
}

/// Sanitize a journal buffer in-place: walk jset entries, handle encryption,
/// zero inline data, optionally scramble filenames, clear checksums.
fn sanitize_journal(fs: &Fs, buf: &mut [u8], opts: SanitizeOpts) -> Result<()> {
    let jset_magic = fs.sb_lock().sb().jset_magic();
    let block_bits = fs.block_bits();

    // A jset that overruns what holds it - or an entry or key one - is an
    // error: the walk can't scrub it, and skipping it would dump it as it is
    let mut pos = 0;
    while cast_plain::<Head<Jset>>(&buf[pos..]).is_some_and(|j| j.magic.get() == jset_magic) {
        let j = Jset::<Unvalidated>::from_bytes_mut(&mut buf[pos..])
            .map_err(|e| anyhow!("journal entry at {pos:#x} overruns its bucket: {e}"))?;
        let csum_type = j.csum_type();
        let version = j.version.get();
        let big_endian = j.big_endian();
        let needs_compat = version < MetadataVersion::CURRENT || big_endian != cfg!(target_endian = "big");
        let mut modified = false;

        if csum_type.is_encryption() {
            if fs.encryption_key().is_none() {
                bail!("journal entry at {pos:#x} is encrypted, and the filesystem has no key to decrypt it");
            }

            j.encrypt(&fs).map_err(|e| anyhow!("decrypting journal entry at {pos:#x}: {e}"))?;
            modified = true;
        }

        for e in j.start.iter_mut().checked() {
            let e = e.map_err(|e| anyhow!("journal entry at {pos:#x}: {e}"))?;
            if matches!(entry_type(e), JsetEntryType::btree_keys
                                     | JsetEntryType::btree_root
                                     | JsetEntryType::write_buffer_keys) {
                let btree = Btree(e.btree_id.into());
                for k in e.keys_mut().into_iter().flat_map(UnvalidatedWalk::checked) {
                    let k = k.map_err(|e| anyhow!("journal entry at {pos:#x}: {e}"))?;

                    if needs_compat {
                        let packed = BkeyP::from_bytes_mut(plain_bytes_mut(k))
                            .map_err(|e| anyhow!("journal entry at {pos:#x}: {e}"))?;
                        bkey_compat(Some(fs), btree, version, big_endian, false, None, packed);
                    }

                    modified |= sanitize_val(fs, BkeyS::from(&mut *k), opts);

                    if needs_compat {
                        let packed = BkeyP::from_bytes_mut(plain_bytes_mut(k))
                            .map_err(|e| anyhow!("journal entry at {pos:#x}: {e}"))?;
                        bkey_compat(Some(fs), btree, version, big_endian, true, None, packed);
                    }
                }
            }
        }

        if modified {
            // Re-encrypt (symmetric) if encrypted, then recompute the csum so
            // the entry stays checksum-valid instead of csum-cleared.
            if csum_type.is_encryption() {
                j.encrypt(&fs).map_err(|e| anyhow!("re-encrypting journal entry at {pos:#x}: {e}"))?;
            }
            j.csum = j.checksum(&fs);
        }

        pos += (j.sectors(block_bits) << 9).min(buf.len() - pos);
    }

    Ok(())
}

/// Sanitize a btree node buffer in-place: walk bset entries, handle
/// encryption, zero inline data, optionally scramble filenames.
fn sanitize_btree(fs: &Fs, buf: &mut [u8], opts: SanitizeOpts) -> Result<()> {
    let bset_magic = fs.sb_lock().sb().bset_magic();
    let block_bits = fs.block_bits();

    // The node's packed-key format, from the BtreeNodeFirstEntry header at the
    // start of the buffer, once it's decrypted: packed keys are unpacked
    // against it.
    let mut node_meta = pin_init::zeroed::<NodeMeta>();
    let mut btree = Btree::default();

    let mut first = true;
    let mut seq: u64 = 0;
    let mut pos = 0;
    let mut bset_byte_offset: usize = 0;

    // The node, then its entries - each as long as its bset - until one isn't
    // this node's. A bset of this node's that overruns the buffer, or a key
    // that overruns its bset, is an error, as in sanitize_journal()
    let overrun = |pos: usize, e| anyhow!("btree node bset at {pos:#x} overruns the node: {e}");

    while pos < buf.len() {
        // where the bset is, and the whole's bytes and sectors
        let (bset_off, vstruct_bytes, sectors, csum_type, big_endian, version) = if first {
            let Some(n) = cast_plain::<Head<BtreeNodeFirstEntry>>(&buf[pos..]) else { break };
            if n.magic.get() != bset_magic {
                break;
            }
            let n = BtreeNodeFirstEntry::<Unvalidated>::from_bytes(&buf[pos..]).map_err(|e| overrun(pos, e))?;
            seq = n.keys.seq.get();
            (pos + std::mem::offset_of!(Head<BtreeNodeFirstEntry>, keys), n.bytes(), n.sectors(block_bits),
             n.keys.csum_type(), n.keys.big_endian(), n.keys.version.get())
        } else {
            let Some(n) = cast_plain::<Head<BtreeNodeEntry>>(&buf[pos..]) else { break };
            if n.keys.seq.get() != seq {
                break;
            }
            let n = BtreeNodeEntry::<Unvalidated>::from_bytes(&buf[pos..]).map_err(|e| overrun(pos, e))?;
            (pos + std::mem::offset_of!(Head<BtreeNodeEntry>, keys), n.bytes(), n.sectors(block_bits),
             n.keys.csum_type(), n.keys.big_endian(), n.keys.version.get())
        };
        let needs_compat = version < MetadataVersion::CURRENT || big_endian != cfg!(target_endian = "big");
        let mut modified = false;

        if csum_type.is_encryption() {
            if fs.encryption_key().is_none() {
                bail!("btree node bset at {pos:#x} is encrypted, and the filesystem has no key to decrypt it");
            }

            bset_encrypt(&fs, &mut buf[pos..], first, bset_byte_offset as u32)
                .map_err(|e| anyhow!("decrypting btree node bset at {pos:#x}: {e}"))?;
            modified = true;
        }

        // the node's header from its flags on is encrypted with its first bset
        if first {
            let header = cast_plain::<Head<BtreeNodeFirstEntry>>(&buf[pos..])
                .expect("a btree node's header, read above");
            node_meta.format = header.format;
            btree = header.btree_id();
        }

        // Walk packed keys in bset data region
        let key_end = pos + vstruct_bytes;
        let mut key_pos = bset_off + std::mem::size_of::<Head<Bset>>();
        while key_pos + 3 <= key_end {
            let key_u64s = buf[key_pos] as usize;
            if key_u64s == 0 {
                break;
            }

            let key_bytes = key_u64s * 8;
            if key_pos + key_bytes > key_end {
                bail!("btree node bset at {pos:#x}: key at {key_pos:#x}, {key_bytes} bytes, overruns the bset's end at {key_end:#x}");
            }

            let key_format = buf[key_pos + 1] & 0x7f;
            // KEY_FORMAT_LOCAL_BTREE (0) uses the btree node's packed format;
            // anything else (KEY_FORMAT_CURRENT = 1) is the canonical
            // unpacked layout.
            let key_hdr_u64s = if key_format == 0 { node_meta.format.key_u64s as usize } else { BKEY_U64s };

            if key_hdr_u64s * 8 < key_bytes {
                // An unpacked key (KEY_FORMAT_CURRENT) is a bkey_i in place; a
                // packed key is unpacked into a local bkey using the node format
                // only -- no struct btree, so none of btree_node_read_done's
                // repair runs. Either way the value is pointed at in place, so
                // sanitize_val's edits land on the buffer.
                let key = BkeyP::from_bytes_mut(&mut buf[key_pos..][..key_bytes])
                    .map_err(|e| anyhow!("btree node bset at {pos:#x}: key at {key_pos:#x}: {e}"))?;

                if needs_compat {
                    bkey_compat(Some(fs), btree, version, big_endian, false, Some(&node_meta), key);
                }

                let mut u = Bkey::default();
                let k = key.disassemble_mut(&node_meta, &mut u)
                    .map_err(|e| anyhow!("btree node bset at {pos:#x}: key at {key_pos:#x}: {e:?}"))?;
                modified |= sanitize_val(fs, k, opts);

                if needs_compat {
                    bkey_compat(Some(fs), btree, version, big_endian, true, Some(&node_meta), key);
                }
            }

            key_pos += key_bytes;
        }

        if modified {
            // Re-encrypt (symmetric) if encrypted, then recompute the bset csum
            // over the BtreeNodeFirstEntry (first bset) or BtreeNodeEntry.
            if csum_type.is_encryption() {
                bset_encrypt(&fs, &mut buf[pos..], first, bset_byte_offset as u32)
                    .map_err(|e| anyhow!("re-encrypting btree node bset at {pos:#x}: {e}"))?;
            }
            bset_csum_set(&fs, &mut buf[pos..], first, bset_byte_offset as u32);
        }

        first = false;
        let advance = (sectors << 9).min(buf.len() - pos);
        bset_byte_offset += advance;
        pos += advance;
    }

    Ok(())
}

// ---- Dump implementation ----

struct DumpDev {
    sb:           Ranges,
    journal:      Ranges,
    btree:        Ranges,
    /* its image's, from qcow2::cluster_size(): an online device's */
    cluster_size: Option<u32>,
}

impl DumpDev {
    fn new() -> Self {
        DumpDev {
            sb:           Vec::new(),
            journal:      Vec::new(),
            btree:        Vec::new(),
            cluster_size: None,
        }
    }
}

fn dump_node(fs: &Fs, devs: &mut [DumpDev], k: btree::BkeySC<'_>, btree_node_size: u64,
             single_replica: bool) {
    // Capture the length by value so the filter closure doesn't borrow `devs`,
    // which we mutate via range_add below.
    let ndevs = devs.len();
    let Some(k) = k.arm::<Ptrs>() else { return };
    let exists = |p: &&ExtentPtr| {
        let dev = p.dev() as usize;
        dev < ndevs && fs.dev_exists(dev as u32)
    };

    if single_replica {
        // Dump only the replica on the lowest device index; the other ptrs are
        // rewritten to an invalid device in the btree write path.
        if let Some(ptr) = k.ptrs(fs).filter(exists).min_by_key(|p| p.dev()) {
            range_add(&mut devs[ptr.dev() as usize].btree, ptr.offset() << 9, btree_node_size);
        }
    } else {
        for ptr in k.ptrs(fs).filter(exists) {
            range_add(&mut devs[ptr.dev() as usize].btree, ptr.offset() << 9, btree_node_size);
        }
    }
}

fn dump_scanned_nodes(fs: &Fs, devs: &mut [DumpDev], btree_node_size: u64) -> Result<()> {
    let found = std::sync::Mutex::new(Vec::new());
    btree::node_scan::read_btree_nodes(fs, &|n| {
        found.lock().unwrap().extend_from_slice(n.ptrs());
        Ok(())
    }).map_err(|e| anyhow!("error scanning for btree nodes: {e}"))?;

    let found = found.into_inner().unwrap();
    println!("btree node scan found {} nodes", found.len());
    for ptr in found {
        range_add(&mut devs[ptr.dev() as usize].btree, ptr.offset() << 9, btree_node_size);
    }
    Ok(())
}

fn get_sb_journal(fs: &Fs, ca: &Dev, entire_journal: bool, d: &mut DumpDev) {
    let bucket_bytes = (ca.mi.get().bucket_size as u64) << 9;

    {
        let guard = fs.sb_lock();
        let sb = fs.dev_sb(&guard, ca).expect("an online device's superblock").sb();
        // Not sb.bytes(): opening may have resized it in memory, and with
        // nochanges the copies on disk are still their old length.
        let slot_bytes = 512u64 << sb.layout.sb_max_size_bits;

        // Superblock layout
        range_add(&mut d.sb,
                  (SbLayout::SECTOR as u64) << 9,
                  std::mem::size_of::<SbLayout>() as u64);

        // All superblock copies
        for i in 0..sb.layout.nr_superblocks as usize {
            let offset = sb.layout.sb_offset[i].get();
            range_add(&mut d.sb, offset << 9, slot_bytes);
        }
    }

    // Journal buckets
    let last_seq_ondisk = fs.journal.lock.last_seq_ondisk.get();
    ca.with_journal_ring(|r| for (&bucket, &seq) in r.buckets().iter().zip(r.seqs()) {
        if entire_journal || seq >= last_seq_ondisk {
            range_add(&mut d.journal, bucket_bytes * bucket, bucket_bytes);
        }
    });
}

fn write_sanitized_ranges(
    img: &mut Qcow2Image<'_>,
    fs: &Fs,
    ranges: &mut Ranges,
    bucket_bytes: u64,
    opts: SanitizeOpts,
    sanitize_fn: fn(&Fs, &mut [u8], SanitizeOpts) -> Result<()>,
) -> Result<()> {
    ranges_sort(ranges);
    /* u64s: 8 byte aligned, as the jsets and btree nodes read through it need */
    let mut words = vec![0u64; bucket_bytes as usize / 8];
    let buf = plain_bytes_mut(&mut words[..]);

    for r in ranges.iter() {
        let len = (r.end - r.start) as usize;
        assert!(len <= bucket_bytes as usize);

        crate::util::read_exact_at(img.infd(), &mut buf[..len], r.start)?;
        sanitize_fn(fs, &mut buf[..len], opts)
            .with_context(|| format!("sanitizing the {len} bytes at device offset {:#x}; \
                                      not written unsanitized - dump failed", r.start))?;
        img.write_buf(&buf[..len], r.start)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_dev_image(
    fs: &Fs,
    ca: &DevIoRef<DevReadRefKind>,
    path: &str,
    force: bool,
    sanitize: bool,
    sanitize_filenames: bool,
    single_replica: bool,
    d: &mut DumpDev,
) -> Result<()> {
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true).write(true).create(true);
    if !force {
        open_opts.create_new(true);
    } else {
        open_opts.truncate(true);
    }

    let outfile = open_opts.open(path)
        .map_err(|e| anyhow!("{}: {}", path, e))?;

    let infd = ca.bdev().fd();
    let cluster_size = d.cluster_size.expect("an online device's cluster size");
    let mut img = Qcow2Image::new(infd, outfile.as_fd(), cluster_size)?;

    img.write_ranges(&mut d.sb)?;

    let opts = SanitizeOpts { sanitize, sanitize_filenames, single_replica };
    let bucket_bytes = (ca.mi.get().bucket_size as u64) << 9;

    // The journal carries the btree_root pointers, so it goes through the
    // modify path for --single-replica (to de-replicate them) as well as
    // --sanitize.
    if sanitize || single_replica {
        write_sanitized_ranges(
            &mut img, &fs, &mut d.journal, bucket_bytes, opts, sanitize_journal,
        )?;
    } else {
        img.write_ranges(&mut d.journal)?;
    }

    // Btree nodes go through the modify path for --sanitize or --single-replica.
    if sanitize || single_replica {
        write_sanitized_ranges(
            &mut img, &fs, &mut d.btree, bucket_bytes, opts, sanitize_btree,
        )?;
    } else {
        img.write_ranges(&mut d.btree)?;
    }

    img.finish()
}

fn dump_fs(fs: &Fs, cli: &DumpCli, sanitize: bool, sanitize_filenames: bool) -> Result<()> {
    if sanitize_filenames {
        println!("Sanitizing filenames and inline data extents");
    } else if sanitize {
        println!("Sanitizing inline data extents");
    }

    let nr_devices = fs.nr_devices() as usize;
    let mut devs: Vec<DumpDev> = (0..nr_devices).map(|_| DumpDev::new()).collect();

    let entire_journal = !cli.nojournal;
    let btree_node_size = fs.opts().btree_node_size.get() as u64;
    let block_size = fs.opts().block_size.get() as u32;

    let mut nr_online = 0u32;
    for ca in fs.online_members() {
        let d = &mut devs[ca.dev_idx as usize];
        let cluster_size = qcow2::cluster_size(blkdev::size(ca.bdev().fd())?, block_size);
        if (sanitize || cli.single_replica) && (ca.mi.get().bucket_size as u32) % (cluster_size >> 9) != 0 {
            return Err(anyhow!("{} has unaligned buckets, cannot sanitize or de-replicate",
                               ca.name()));
        }
        d.cluster_size = Some(cluster_size);

        get_sb_journal(fs, &ca, entire_journal, d);
        nr_online += 1;
    }

    // Walk all btree types (including dynamic) to collect metadata locations.
    // The node iterator is per-level, so loop every level and dump each node's
    // own location (b.key) -- this reaches the root and every interior level,
    // no special-casing. Walking via the iterator (not a raw DFS) applies the
    // journal overlay, so nodes reachable only through not-yet-replayed journal
    // entries are captured too.
    for id in 0..fs.btree_id_nr_alive() {
        let trans = bcachefs_kernel::btree_trans!(fs);

        for level in 0..BTREE_MAX_DEPTH {
            let mut node_iter = btree::BtreeNodeIter::new(
                &trans,
                id,
                POS_MIN,
                0, // locks_want
                level,
                btree::BtreeIterFlags::PREFETCH,
            );

            let walked = node_iter.for_each(&trans, |b| {
                dump_node(fs, &mut devs, btree::BkeySC::from(b.key()), btree_node_size,
                          cli.single_replica);
                Ok(())
            }).map_err(|e| anyhow!("error walking btree {}: {}",
                btree::btree_id_str(id), e));
            // a scan finds what a broken btree's walk can't reach
            match walked {
                Err(e) if cli.scan => {
                    eprintln!("{e}, continuing with the scan");
                    break;
                }
                walked => walked?,
            }
        }
    }

    if cli.scan {
        dump_scanned_nodes(fs, &mut devs, btree_node_size)?;
    }

    // Write qcow2 image(s)
    for ca in fs.online_members() {
        let dev_idx = ca.dev_idx;
        let path = if nr_online > 1 {
            format!("{}.{}.qcow2", cli.output, dev_idx)
        } else {
            format!("{}.qcow2", cli.output)
        };

        write_dev_image(fs, &ca, &path, cli.force, sanitize, sanitize_filenames,
                        cli.single_replica, &mut devs[dev_idx as usize])?;
    }

    Ok(())
}

fn cmd_dump(cli: DumpCli) -> Result<()> {

    let (sanitize, sanitize_filenames) = match cli.sanitize.as_deref() {
        None => (false, false),
        Some("data") => (true, false),
        Some("filenames") => (true, true),
        Some(other) => return Err(anyhow!("Bad sanitize option: {}", other)),
    };

    // Open filesystem in read-only, no-recovery mode
    let devs: Vec<PathBuf> = cli.devices.iter().map(PathBuf::from).collect();
    let opts = OptsGiven {
        direct_io:  Some(false),
        fix_errors: Some(FsckErrOpt::no),
        noexcl:     cli.noexcl.then_some(true),
        ignore_btree_bitmap: cli.ignore_btree_bitmap.then_some(true),
        verbose:    cli.verbose.then_some(true),
        ..preset::READ_OFFLINE
    };

    let fs = crate::device_scan::open_scan(&devs, opts)?;
    dump_fs(&fs, &cli, sanitize, sanitize_filenames)
}

pub const CMD_DUMP: super::CmdDef = typed_cmd!("dump", "Dump filesystem metadata", DumpCli, cmd_dump);
pub const CMD_UNDUMP: super::CmdDef = typed_cmd!("undump", "Restore dumped metadata", UndumpCli, cmd_undump);
