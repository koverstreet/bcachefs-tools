// format: Create a new bcachefs filesystem.
//
// Its arguments are image create's too. A device option (--label, --discard,
// etc.) applies to the devices after it on the command line, until it's given
// again: clap gives every value its index, and the options and devices are
// walked in command line order.
//
// The format flow: parse args → collect the options resolved after the
// superblock exists (targets, a device's label) → call format() → optionally
// write encryption key → print superblock.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use clap::{Arg, ArgAction, ArgMatches, Command};
use crate::wrappers::fs::FsExt;
use bcachefs_kernel::opts::{Opt, OptsGiven, OptFlags};
use bcachefs_kernel::os::blkdev;
use bcachefs_kernel::fs::Fs;
use bcachefs_kernel::sb::SbFieldType;

use crate::commands::format_util::{kernel_format_version, DevOpts, FormatOpts};
use crate::commands::opts::{long_arg, occurrences, option_args, option_occurrences, opts_with,
                            parse_opt_val};
use crate::device_multipath::{find_multipath_holder, warn_multipath_component};
use crate::key::Passphrase;
use crate::util::parse_human_size;
use bcachefs_kernel::format::{MetadataVersion, REPLICAS_MAX};
use bcachefs_kernel::util::Printbuf;
use crate::commands::format_util::SUPERBLOCK_SIZE_DEFAULT;


/// Parse a version string "major.minor" or just "minor" (major defaults to 0).
fn version_parse(s: &str) -> Result<MetadataVersion> {
    let (major, minor) = match s.split_once('.') {
        Some((maj, min)) => {
            let major: u32 = maj.parse().map_err(|_| anyhow!("invalid version {}", s))?;
            let minor: u32 = min.parse().map_err(|_| anyhow!("invalid version {}", s))?;
            (major, minor)
        }
        None => {
            let minor: u32 = s.parse().map_err(|_| anyhow!("invalid version {}", s))?;
            (0, minor)
        }
    };
    Ok(MetadataVersion::new(major, minor))
}

/// What the arguments are for: format, or image create - a filesystem made
/// in one image file, from --source.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FormatCmd { Format, Image }

fn opt_flags() -> OptFlags {
    OptFlags::format | OptFlags::fs | OptFlags::device
}
const DEVICE_OPTIONS: &str = "Device options";

pub(crate) fn format_cmd(cmd: FormatCmd) -> Command {
    let (name, about, devices) = match cmd {
        FormatCmd::Format => ("format", "Create a new bcachefs filesystem on one or more devices",
                              Arg::new("devices").action(ArgAction::Append)),
        FormatCmd::Image  => ("create", "Create a filesystem image from a directory",
                              Arg::new("devices").value_name("image")),
    };
    let device_opts: Vec<_> = opts_with(OptFlags::device).map(|o| o.name()).collect();

    let cmd_args = match cmd {
        FormatCmd::Format => vec![
            long_arg("source").value_name("path")
                .help("Initialize the bcachefs filesystem from this root directory"),
            long_arg("no_initialize").action(ArgAction::SetTrue).conflicts_with("source")
                .help("Don't initialize the filesystem: its first mount does"),
        ],
        FormatCmd::Image => vec![
            long_arg("source").value_name("path").required(true)
                .help("Source directory"),
            long_arg("keep_alloc").short('a').action(ArgAction::SetTrue)
                .help("Include allocation info in the filesystem\n\
                       6.16+ regenerates alloc info on first rw mount"),
        ],
    };

    Command::new(name)
        .about(about)
        .args_override_self(true)
        .args(cmd_args)
        .args(option_args(opt_flags(), false).into_iter().map(|a| {
            let a = if a.get_id() == "label" { a.short('l') } else { a };
            if device_opts.contains(&a.get_id().as_str()) { a.help_heading(DEVICE_OPTIONS) } else { a }
        }))
        .arg(long_arg("replicas").value_name("#").action(ArgAction::Append)
             .value_parser(clap::value_parser!(u8).range(1..=REPLICAS_MAX as i64))
             .help("Sets both data and metadata replicas\n\
                    With erasure coding, data_replicas=3 gives two parity blocks (RAID6); data_replicas=4 gives three (format 1.40+)"))
        .arg(long_arg("encrypted").action(ArgAction::SetTrue)
             .help("Enable whole filesystem encryption (chacha20/poly1305)"))
        .arg(long_arg("passphrase_file").value_name("file").requires("encrypted")
             .help("File containing passphrase used for encryption/decryption"))
        .arg(long_arg("no_passphrase").action(ArgAction::SetTrue).conflicts_with("passphrase_file")
             .help("Store master encryption key unencrypted in superblock"))
        .arg(long_arg("fs_label").short('L').value_name("label").help("Filesystem label"))
        .arg(long_arg("uuid").short('U').value_parser(uuid::Uuid::parse_str).help("Filesystem UUID"))
        .arg(long_arg("superblock_size").value_name("size").value_parser(parse_human_size))
        .arg(long_arg("version").value_name("version").value_parser(version_parse)
             .help("Create filesystem with specified on disk format version instead of the latest"))
        .arg(long_arg("fs_size").value_name("size").value_parser(parse_human_size)
             .action(ArgAction::Append).help_heading(DEVICE_OPTIONS)
             .help("Size of filesystem on device"))
        .arg(Arg::new("force").short('f').long("force").action(ArgAction::SetTrue)
             .help("Format over an existing filesystem or partition table without asking, \
                    and a multipath component"))
        .arg(Arg::new("quiet").short('q').long("quiet").action(ArgAction::SetTrue)
             .help("Only print errors"))
        // --verbose is the opts table's
        .arg(Arg::new("v").short('v').action(ArgAction::Count)
             .help("Verbose filesystem initialization"))
        .arg(devices.required(true))
        .after_help("Device options apply to the devices after them, e.g.\n  \
                     bcachefs format --label cache /dev/sdb /dev/sdc")
}

/// Per-device configuration accumulated during parsing.
#[derive(Clone, Default)]
pub(crate) struct DevConfig {
    path: String,
    /// Device options that can only be resolved once the sb exists (labels):
    opt_strs: Vec<(&'static dyn Opt, String)>,
    fs_size: u64,
    opts: OptsGiven,
}

impl DevConfig {
    pub(crate) fn dev_opts(&self) -> Result<DevOpts> {
        let mut d = DevOpts::new(CString::new(self.path.as_str())?);
        d.opt_strs = self.opt_strs.iter()
            .map(|(id, v)| Ok((*id, CString::new(v.as_str())?)))
            .collect::<Result<_>>()?;
        d.fs_size = self.fs_size;
        d.opts = self.opts;
        Ok(d)
    }
}

/// Parsed format configuration — all state from argument parsing.
pub(crate) struct FormatConfig {
    pub(crate) devices:       Vec<DevConfig>,
    force:                    bool,
    pub(crate) verbosity:     u32,
    initialize:               bool,
    pub(crate) keep_alloc:    bool,
    encrypted:                bool,
    no_passphrase:            bool,
    passphrase_file:          Option<String>,
    pub(crate) source:        Option<String>,
    fs_label:                 Option<String>,
    uuid_bytes:               Option<[u8; 16]>,
    format_version:           Option<MetadataVersion>,
    superblock_size:          u32,
    pub(crate) fs_opts:       OptsGiven,
    pub(crate) deferred_opts: Vec<(&'static dyn Opt, String)>,
}

impl FormatConfig {
    /// The passphrase to encrypt the master key with, if it's to be: from
    /// --passphrase_file, or asked for.
    pub(crate) fn passphrase(&self) -> Result<Option<Passphrase>> {
        if !self.encrypted || self.no_passphrase {
            return Ok(None);
        }
        Ok(Some(match &self.passphrase_file {
            Some(path) => Passphrase::read_from_file(path)?,
            None       => Passphrase::ask_for_new_passphrase()?,
        }))
    }

    pub(crate) fn format_opts<'a>(&'a self, passphrase: Option<&'a Passphrase>) -> FormatOpts<'a> {
        FormatOpts {
            label:           self.fs_label.as_deref(),
            uuid:            self.uuid_bytes,
            version:         self.format_version.unwrap_or_else(kernel_format_version),
            superblock_size: self.superblock_size,
            encrypted:       self.encrypted,
            passphrase,
            no_sb_at_end:    false,
        }
    }
}

fn requested_replicas(fs_opts: &OptsGiven) -> u8 {
    fs_opts.data_replicas_or_default().max(fs_opts.metadata_replicas_or_default())
}

fn warn_same_parent_disk_replicas(cfg: &FormatConfig, devices: &[DevOpts]) {
    if cfg.verbosity == 0 {
        return;
    }

    let replicas = requested_replicas(&cfg.fs_opts);
    if replicas <= 1 {
        return;
    }

    let mut by_parent: HashMap<String, Vec<String>> = HashMap::new();
    for dev in devices {
        if let Some(parent) = crate::wrappers::bdev::fd_to_parent_disk_sysfs(dev.fd()) {
            by_parent
                .entry(parent.display().to_string())
                .or_default()
                .push(dev.path.to_string_lossy().into_owned());
        }
    }

    if by_parent.is_empty() || by_parent.len() >= replicas as usize {
        return;
    }

    let duplicate_parents: Vec<String> = by_parent.values()
        .filter(|paths| paths.len() > 1)
        .map(|paths| paths.join(", "))
        .collect();

    if duplicate_parents.is_empty() {
        return;
    }

    eprintln!(
        "warning: requested {} replicas, but the devices resolve to only {} physical disk{}",
        replicas,
        by_parent.len(),
        if by_parent.len() == 1 { "" } else { "s" },
    );
    eprintln!(
        "warning: multiple format devices share a parent disk: {}",
        duplicate_parents.join("; "),
    );
}

/// What the command line gives, in order: a device takes the device options
/// given before it.
enum Given<'a> {
    Opt(&'static dyn Opt, String),
    Replicas(u8),
    FsSize(u64),
    Device(&'a String),
}

pub(crate) fn parse_format_args(cmd: FormatCmd, m: &ArgMatches) -> Result<FormatConfig> {
    let mut given: Vec<_> = option_occurrences(m, opt_flags()).into_iter()
        .map(|(i, opt, v)| (i, Given::Opt(opt, v)))
        .chain(occurrences(m,"replicas").map(|(i, &r)| (i, Given::Replicas(r))))
        .chain(occurrences(m,"fs_size").map(|(i, &s)| (i, Given::FsSize(s))))
        .chain(occurrences(m,"devices").map(|(i, d)| (i, Given::Device(d))))
        .collect();
    given.sort_by_key(|g| g.0);

    let mut devices = Vec::new();
    let mut fs_opts = OptsGiven::default();
    let mut deferred_opts = Vec::new();
    // Device options are sticky: they apply to all subsequent devices until
    // overridden by a new value.
    let mut dev = DevConfig::default();
    let mut unconsumed_dev_option = false;

    for (_, g) in given {
        match g {
            Given::Device(path) => {
                devices.push(DevConfig { path: path.clone(), ..dev.clone() });
                unconsumed_dev_option = false;
            }
            Given::FsSize(size) => {
                dev.fs_size = size;
                unconsumed_dev_option = true;
            }
            Given::Replicas(r) => {
                fs_opts.set_metadata_replicas(r);
                fs_opts.set_data_replicas(r);
            }
            Given::Opt(opt, val) => {
                let parsed = parse_opt_val(opt, &val)?;
                let is_dev = opt.has(OptFlags::device);

                match (parsed, is_dev) {
                    (Some(v), true) => {
                        dev.opts.set_value(v);
                        unconsumed_dev_option = true;
                    }
                    (Some(v), false) => if opt.has(OptFlags::fs) {
                        fs_opts.set_value(v);
                    },
                    // Value needs a superblock to resolve against (labels,
                    // targets); device option values are per device, fs
                    // option values resolve once:
                    (None, true) => {
                        dev.opt_strs.retain(|(o, _)| o.index() != opt.index());
                        dev.opt_strs.push((opt, val));
                        unconsumed_dev_option = true;
                    }
                    (None, false) => deferred_opts.push((opt, val)),
                }
            }
        }
    }

    if unconsumed_dev_option {
        bail!("Options for devices apply to subsequent devices; got a device option with no device");
    }

    let source = m.get_one::<String>("source").cloned();
    let format_version = m.get_one::<MetadataVersion>("version").copied();
    if source.is_some() && format_version.is_some() {
        bail!("--version cannot be used with --source: populating the \
               filesystem runs the current code's write path, which upgrades \
               it to the current version as soon as it goes read-write - the \
               requested version would not survive. Format with --version \
               alone, then populate using tools of that version.");
    }

    Ok(FormatConfig {
        devices,
        force:           m.get_flag("force"),
        verbosity:       if m.get_flag("quiet") { 0 } else { 1 + m.get_count("v") as u32 },
        initialize:      !(cmd == FormatCmd::Format && m.get_flag("no_initialize")),
        keep_alloc:      cmd == FormatCmd::Image && m.get_flag("keep_alloc"),
        encrypted:       m.get_flag("encrypted"),
        no_passphrase:   m.get_flag("no_passphrase"),
        passphrase_file: m.get_one::<String>("passphrase_file").cloned(),
        source,
        fs_label:        m.get_one::<String>("fs_label").cloned(),
        uuid_bytes:      m.get_one::<uuid::Uuid>("uuid").map(|u| *u.as_bytes()),
        format_version,
        superblock_size: m.get_one::<u64>("superblock_size")
            .map_or(SUPERBLOCK_SIZE_DEFAULT, |&s| (s >> 9) as u32),
        fs_opts,
        deferred_opts,
    })
}

fn cmd_format(m: ArgMatches) -> Result<()> {
    let cfg = parse_format_args(FormatCmd::Format, &m)?;
    let passphrase = cfg.passphrase()?;
    let fmt_opts = cfg.format_opts(passphrase.as_ref());
    let mut fs_opts = cfg.fs_opts;
    let mut initialize = cfg.initialize;

    if cfg.source.is_none() {
        if std::env::var_os("BCACHEFS_KERNEL_ONLY").is_some() {
            initialize = false;
        }

        let (version, current_version) = (fmt_opts.version, MetadataVersion::CURRENT);
        if version != current_version {
            // Not an error: we format at whatever the running kernel supports,
            // and leave it to create the btree roots at first mount. Say so,
            // with the numbers - the old message named neither version and
            // read like a failure, and the filesystem it leaves behind can't
            // be opened by offline tools until it has been mounted once.
            println!("formatting at version {} to match the running kernel \
                      (these tools support {}); the filesystem will be \
                      initialized when it is first mounted",
                     version, current_version);
            initialize = false;
        }
    }

    let mut devices: Vec<DevOpts> = cfg.devices.iter()
        .map(DevConfig::dev_opts)
        .collect::<Result<_>>()?;

    // Open all devices for format
    for (i, dev) in devices.iter_mut().enumerate() {
        if let Some(mpath_dev) = find_multipath_holder(Path::new(&cfg.devices[i].path)) {
            warn_multipath_component(Path::new(&cfg.devices[i].path), &mpath_dev);
            if !cfg.force {
                // Locking applies to the selected device path only; it is not
                // coordinated across dm-mpath maps and component devices.
                // Selecting a component path may cause unintended data loss.
                bail!("Use -f/--force to format anyway");
            }
        }

        dev.open(0, cfg.force).map_err(|e| {
            anyhow!("Error opening {}: {}", dev.path.to_string_lossy(), io::Error::from_raw_os_error(e))
        })?;
    }

    warn_same_parent_disk_replicas(&cfg, &devices);

    // Default shard_inode_numbers_bits if the user didn't set it. The policy
    // (cpu-scaled, fs-size-capped, clamped to [0, 8]) is shard_bits_default(),
    // which superblock validate's rewrite of legacy bits=0 filesystems uses
    // too, so the two can't diverge.
    if fs_opts.shard_inode_numbers_bits.is_none() {
        let nr_cpus = bcachefs_kernel::os::kernel::num_online_cpus();

        // Total fs size in bytes, populating per-device sizes from fd if the
        // user didn't specify them.
        let total_fs_size: u64 = devices.iter_mut().map(|d| {
            if d.fs_size == 0 {
                d.fs_size = blkdev::size(d.as_fd()).unwrap_or_else(|e| {
                    crate::util::die(&format!("error getting size of {}: {e}", d.path.to_string_lossy()))
                });
            }
            d.fs_size
        }).sum();

        let btree_node_bytes = fs_opts.btree_node_size_or_default() as u64;

        let bits = bcachefs_kernel::posix::inode::shard_bits_default(nr_cpus, total_fs_size,
                                                              btree_node_bytes);
        fs_opts.set_shard_inode_numbers_bits(bits as u8);
    }

    let Some(sb) = crate::commands::format_util::format(&cfg.deferred_opts, fs_opts, fmt_opts, &mut devices) else {
        bail!("format failed");
    };

    // Print superblock
    if cfg.verbosity != 0 {
        let mut buf = Printbuf::new();
        buf.set_human_readable(true);
        let fields = SbFieldType::members_v2.into();
        crate::wrappers::sb_display::sb_to_text_with_names(&mut buf, None, sb.sb(), false, fields, None);
        print!("{}", buf);
    }
    let key = match &passphrase {
        Some(p) => Some(p.check(&sb)
            .ok_or_else(|| anyhow!("the new filesystem's key doesn't open with the passphrase it was made with"))?
            .passphrase_key),
        None => None,
    };
    drop(sb);

    // Initialize filesystem
    if initialize {
        let dev_paths: Vec<PathBuf> = cfg.devices.iter().map(|d| PathBuf::from(&d.path)).collect();
        drop(devices);

        let open_opts: OptsGiven = Default::default();

        // Starting and stopping the filesystem log what the kernel would put
        // in dmesg: shown only if it fails. Copying in --source isn't
        // captured - what it says matters either way.
        let fs = crate::util::stderr_unless_error(|| Fs::open_with_key(&dev_paths, open_opts, key.as_ref()))
            .map_err(|e| anyhow!("error opening {}: {}", dev_paths[0].display(), e))?;

        if let Some(ref src) = cfg.source {
            let file = std::fs::File::open(src)
                .map_err(|e| anyhow!("error opening {}: {}", src, e))?;
            let src_c = CString::new(src.as_str())?;
            let mut s = crate::copy_fs::CopyFsState::default();
            crate::copy_fs::copy_fs(&fs, &mut s, file.as_fd(), &src_c)
                .map_err(|e| anyhow!("error copying from {}: {}", src, e))?;
        }

        crate::util::stderr_unless_error(|| fs.exit()).map_err(|e| anyhow!("error shutting down {}: {}", dev_paths[0].display(), e))?;
    }

    Ok(())
}

pub const CMD: super::CmdDef = built_cmd!("format", "Format a new filesystem", aliases: ["mkfs"],
                                          format_cmd(FormatCmd::Format), cmd_format);
