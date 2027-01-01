// SPDX-License-Identifier: GPL-2.0
//! Options: mount options, the sysfs options/ files, format options, and the
//! filesystem defaults the superblock keeps - one list, bch_opts' fields,
//! and OPTS, the table #[derive(Options)] makes from them.
//!
//! Terms:
//! - An option, Opt: what its field's #[opt] says of one - its bounds, when
//!   it may be set (flags, OptFlags), where the superblock keeps it, if it
//!   does: opt::name, a type each, and OPTS, each as a &dyn Opt by its
//!   index().
//! - A value, OptValue: an option's, of its type - its field's, whose
//!   OptValueType parses and shows it.
//! - Opts: a value for each option - c->opts; DEFAULTS is the #[opt]s'
//!   defaults. OptsGiven: a value for those given - mount options as
//!   parsed - each an Option, and name_or_default() its value or default.
//!   Each option's field has a getter, name(), and a setter, set_name().
//! - Where the superblock keeps an option: a bitfield of the superblock
//!   itself, of its ext section, or of a member - its #[opt] names the
//!   field's getter, and OptHost finds the struct it's on in a superblock.
//!   The field may hold the value scaled: sb_field_sectors (>> 9),
//!   _ilog2, _one_bias (0 is unset).
//!
//! Changing an option on a running filesystem is an OptChange, and the
//! hooks either side of the change: opts/change.rs.


use crate::fs::{Dev, Fs};
use crate::util::errno::Errno;
use crate::alloc::{accounting_format::DataTypes, disk_groups_format::{DiskLabel, TargetEncoded}};
use crate::init::{dev::DiskSb, passes_format::{RecoveryPass, RecoveryPasses}};
use crate::errcode::{Errcode, BchError};
use crate::sb::{io::SbState, members, members_format::{FailureDomain, MemberState, Member, MemberFlags}};
use crate::prt;
use crate::util::vstructs::{plain_bytes_mut, Unvalidated};
use crate::util::log::Log;
use crate::util::names::{self, Names};
use crate::util::{parse_human_u64, HumanReadable, Printbuf, ToText};
use crate::data_structures::enum_set::{BitEnum, EnumSet};
use crate::os::sysfs::parse_int;
use core::ffi::CStr;
use crate::data::compress::CompressionOptValue;
use crate::format::{CsumOpt, ErrorAction, StrHashOpt, VersionUpgradeOpt,
    WriteDegradedAction, REPLICAS_MAX, Sb, SbHead, SbFieldExt, SbFieldExtWhole,
    SbFieldExtFlags0, DegradedAction, ScrubJournalOpt, DataType};
use crate::types::{bits_to_longs, IntRepr};
use cstruct_macros::{MaybeZeroable, stable_enum, Options, Publish, TypeInfo};

/*
 * Mount options; we also store defaults in the superblock.
 *
 * Also exposed via sysfs: if an option is writeable, and it's also stored in
 * the superblock, changing it via sysfs (currently? might change this) also
 * updates the superblock.
 */

/* When can be set: */
#[stable_enum(closed)]
#[mask(OptFlags: u32)]
#[repr(u32)]
pub enum OptFlag {
    fs = 0,                 /* Filesystem option */
    device = 1,             /* Device option */
    inode = 2,              /* Inode option */
    format = 3,             /* May be specified at format time */
    mount = 4,              /* May be specified at mount time */
    runtime = 5,            /* May be specified at runtime */
    human_readable = 6,
    must_be_pow_2 = 7,      /* Must be power of 2 */
    sb_field_sectors = 8,   /* Superblock field is >> 9 of actual value */
    sb_field_ilog2 = 9,     /* Superblock field is ilog2 of actual value */
    sb_field_one_bias = 10, /* 0 means default value */
    hidden = 11,
    mount_old = 12,         /* May not be specified at mount time, but don't fail the mount */
    nodoc = 13,             /* Omit from generated documentation */
    io = 14,                /* An inode option data is written with: IoOpts */
    reconcile = 15,         /* An io option reconcile moves data to match: ReconcileOpt */
}

/* the ratelimit_errors option's default: on in the kernel */
pub const RATELIMIT_ERRORS_DEFAULT: bool = cfg!(__KERNEL__);

/* the verbose option's default: on in debug builds */
pub const BCACHEFS_VERBOSE_DEFAULT: bool = cfg!(CONFIG_BCACHEFS_DEBUG);

/// How opt_to_text() shows an option.
#[stable_enum(closed)]
#[mask(OptShowFlags: u32)]
#[repr(u32)]
pub enum OptShowFlag {
    /// a choice among its choices, the one taken [bracketed]
    FULL_LIST,
    /// as a mount option: name=value, or name/noname
    MOUNT_STYLE,
}

#[stable_enum(closed)]
#[repr(u32)]
pub enum FsckErrOpt {
    exit = 0,
    yes = 1,
    no = 2,
    ask = 3,
}

/* how many options a OptsMask has room for */
pub const OPTS_MAX: u32 = 128;

/* options, by index(): which are set */
pub type OptsMask = bitvec::array::BitArray<[usize; bits_to_longs(OPTS_MAX as usize)]>;

/// A OptsMask that changes while it's read: c->mount_opts.
pub type AtomicOptsMask = bitvec::array::BitArray<[core::sync::atomic::AtomicUsize; bits_to_longs(OPTS_MAX as usize)]>;

/*
 * The options, a field each: its type, the option's - its #[opt], its bounds,
 * when it may be set, its superblock field, its default - and its doc
 * comment, its help.
 * #[derive(Options)] (cstruct-macros/src/options.rs) makes their types,
 * opt::name, in field order, and their table, opts.rs's OPTS. Opts has every
 * option, OptsGiven those given - mount options as parsed - and OptValue an
 * option and its value.
 */
#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable, Publish, TypeInfo, Options)]
#[slice(
    /// The io options data is written with - the filesystem's, an inode's,
    /// a key's: get_io_opts() - and of each whether it's the inode's.
    #[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
    pub struct IoOpts = io {
        /* the options that are the inode's, not the filesystem's */
        pub from_inode: InodeOptIds,
        pub change_cookie: u32,
    }
)]
#[slice(
    /// An inode's io options, as it has them: each set or not, by it or what
    /// it inherited - bi_fields_set says which. InodeUnpacked's io_opts.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, MaybeZeroable, TypeInfo, cstruct_macros::VolatileValue)]
    pub struct InodeIoOpts = inode & io map(crate::types::Biased<T, u32>) {}
)]
#[slice(
    /// An inode's other options, as InodeIoOpts are. InodeUnpacked's opts.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, MaybeZeroable, TypeInfo, cstruct_macros::VolatileValue)]
    pub struct InodeOpts = inode & !io map(crate::types::Biased<T, u32>) {}
)]
#[slice(
    /* subset of BCH_INODE_FIELDS: its values bi_fields_set's bits */
    #[stable_enum(open)]
    #[nr]
    #[repr(u32)]
    #[mask(InodeOptIds: u16)]
    pub enum InodeOptId = inode
)]
#[slice(
    /* subset of BCH_INODE_OPTS: its values ExtentReconcile's need_rb bits */
    #[stable_enum(open)]
    #[mask(ReconcileOpts: u8)]
    #[repr(u32)]
    pub enum ReconcileOpt = reconcile
)]
pub struct Opts {
    /// Filesystem block size
    #[opt(min = 512, max = 1 << 15,
          flags = fs | format | human_readable | must_be_pow_2 | sb_field_sectors,
          sb = Sb.block_size,
          default = 4 << 10,
          hint = "size")]
    pub block_size: u16,

    /// Btree node size, default 256k
    #[opt(min = 512, max = 1 << 19,
          flags = fs | format | human_readable | must_be_pow_2 | sb_field_sectors,
          sb = Sb::btree_node_size,
          default = 256 << 10,
          hint = "size")]
    pub btree_node_size: u32,

    /// Action to take on filesystem error
    #[opt(flags =fs | format | mount | runtime,
          sb = Sb::error_action,
          default = ErrorAction::fix_safe)]
    pub errors: ErrorAction,

    /// Number of consecutive write errors allowed before kicking out a device
    #[opt(min = 1, max = 300,
          flags = fs | format | mount | runtime,
          sb = Sb::write_error_timeout,
          default = 30)]
    pub write_error_timeout: u16,

    /// Number of metadata replicas (journal and btree)
    #[opt(min = 1, max = REPLICAS_MAX as u8,
          flags = fs | format | mount_old | runtime,
          sb = Sb::meta_replicas_want,
          default = 1,
          hint = "#")]
    pub metadata_replicas: u8,

    /// Number of journal replicas, if not metadata_replicas
    #[opt(max = REPLICAS_MAX as u8,
          flags = fs | format | runtime,
          sb = SbFieldExt::journal_replicas,
          hint = "#")]
    pub journal_replicas: u8,

    /// Number of data replicas
    #[opt(min = 1, max = REPLICAS_MAX as u8,
          flags = fs | inode | io | reconcile | format | mount_old | runtime, inode = 4, reconcile = 0,
          sb = Sb::data_replicas_want,
          default = 1,
          hint = "#")]
    pub data_replicas: u8,

    /// Maximum size of checksummed/compressed extents
    #[opt(min = 4096, max = 2 << 20,
          flags = fs | format | human_readable | must_be_pow_2 | sb_field_sectors | sb_field_ilog2,
          sb = Sb::encoded_extent_max_bits,
          default = 256 << 10,
          hint = "size")]
    pub encoded_extent_max: u32,

    /// Checksum type for metadata writes
    #[opt(flags =fs | format | mount_old | runtime,
          sb = Sb::meta_csum_type,
          default = CsumOpt::crc32c)]
    pub metadata_checksum: CsumOpt,

    /// Checksum type for data writes
    #[opt(flags =fs | inode | io | reconcile | format | mount_old | runtime, inode = 0, reconcile = 1,
          sb = Sb::data_csum_type,
          default = CsumOpt::crc32c)]
    pub data_checksum: CsumOpt,

    /// Number of read retries on checksum error
    #[opt(max = 32, flags = fs | format | mount | runtime, sb = Sb::csum_err_retry_nr, default = 3)]
    pub checksum_err_retry_nr: u8,

    /// Compression type for data writes
    #[opt(flags =fs | inode | io | format | mount_old | runtime, inode = 1,
          sb = Sb::compression_type,
          default = CompressionOptValue::NONE)]
    pub compression: CompressionOptValue,

    /// Compression type for background moves
    #[opt(flags =fs | inode | io | reconcile | format | mount_old | runtime, inode = 3, reconcile = 3,
          sb = Sb::background_compression_type,
          default = CompressionOptValue::NONE)]
    pub background_compression: CompressionOptValue,

    /// Hash function for directory entries and xattrs
    #[opt(flags =fs | format | mount | runtime,
          sb = Sb::str_hash_type,
          default = StrHashOpt::siphash)]
    pub str_hash: StrHashOpt,

    /// Device or label for metadata writes
    #[opt(flags =fs | format | mount_old | runtime,
          sb = Sb::metadata_target,
          hint = "(target)")]
    pub metadata_target: TargetEncoded,

    /// Device or label for foreground writes
    #[opt(flags =fs | inode | io | format | mount_old | runtime, inode = 6,
          sb = Sb::foreground_target,
          hint = "(target)")]
    pub foreground_target: TargetEncoded,

    /// Device or label to move data to in the background
    #[opt(flags =fs | inode | io | reconcile | format | mount_old | runtime, inode = 7, reconcile = 4,
          sb = Sb::background_target,
          hint = "(target)")]
    pub background_target: TargetEncoded,

    /// Device or label to promote data to on read
    #[opt(flags =fs | inode | io | reconcile | format | mount_old | runtime, inode = 5, reconcile = 5,
          sb = Sb::promote_target,
          hint = "(target)")]
    pub promote_target: TargetEncoded,

    /// Enable erasure coding (parity count set by data_replicas)
    #[opt(flags = fs | inode | io | reconcile | format | mount_old | runtime, inode = 8, reconcile = 2,
          sb = Sb::erasure_code)]
    pub erasure_code: bool,

    /// Cap data blocks per EC stripe (0 = use all active devs)
    #[opt(max = 15, flags = fs | format | mount | runtime, sb = Sb::ec_max_data_blocks)]
    pub ec_max_data_blocks: u8,

    /// Dirent lookups are casefolded
    #[opt(flags = fs | inode | format, inode = 11, sb = Sb::casefold)]
    pub casefold: bool,

    /// Disable casefolding filesystem wide
    #[opt(flags = fs | mount)]
    pub casefold_disabled: bool,

    /// Directory is wiped on mount and contents aren't made durable
    #[opt(flags = inode, inode = 12)]
    pub tmpdir: bool,

    /// Constrain inode numbers to 32 bits
    #[opt(flags = fs | inode | format | mount | runtime, inode = 10, sb = Sb::inode_32bit)]
    pub inodes_32bit: bool,

    /// Shard new inode numbers by CPU id
    #[opt(max = 8, flags = fs | format, sb = Sb::shard_inums_nbits)]
    pub shard_inode_numbers_bits: u8,

    /// Percentage of disk space to reserve for copygc
    #[opt(min = 5, max = 20,
          flags = fs | format | mount | runtime,
          sb = Sb::gc_reserve,
          default = 8,
          hint = "%")]
    pub gc_reserve_percent: u8,

    /// Amount of disk space to reserve for copygc
    /// Takes precedence over gc_reserve_percent if set
    #[opt(max = u64::MAX,
          flags = fs | format | mount | runtime | human_readable | sb_field_sectors,
          sb = Sb::gc_reserve_bytes,
          hint = "%")]
    pub gc_reserve_bytes: u64,

    /// Percentage of disk space to reserve for superuser
    #[opt(max = 100, flags = fs | format | mount, sb = Sb::root_reserve, hint = "%")]
    pub root_reserve_percent: u8,

    /// Store full 128 bits of cryptographic MACs, instead of 80
    #[opt(flags = fs | format | mount | runtime, sb = Sb::macs_128_bit)]
    pub wide_macs: bool,

    /// Enable inline data extents
    #[opt(flags = fs | mount | runtime, default = true)]
    pub inline_data: bool,

    /// Promote whole extents, instead of just part being read
    #[opt(flags = fs | mount | runtime, sb = Sb::promote_whole_extents, default = true)]
    pub promote_whole_extents: bool,

    /// Enable POSIX acls
    #[opt(flags = fs | format | mount, sb = Sb::posix_acl, default = true)]
    pub acl: bool,

    /// Enable user quotas
    #[opt(flags = fs | format | mount, sb = Sb::usrquota)]
    pub usrquota: bool,

    /// Enable group quotas
    #[opt(flags = fs | format | mount, sb = Sb::grpquota)]
    pub grpquota: bool,

    /// Enable project quotas
    #[opt(flags = fs | format | mount, sb = Sb::prjquota)]
    pub prjquota: bool,

    /// Allow mounting in degraded mode
    #[opt(flags =fs | mount,
          sb = Sb::degraded_action,
          default = DegradedAction::ask)]
    pub degraded: DegradedAction,

    /// Write fewer copies than asked for rather than returning ENOSPC; the default does so only while a device is missing or not read-write
    #[opt(flags =fs | mount | format | runtime,
          sb = Sb::write_degraded_action,
          default = WriteDegradedAction::degraded)]
    pub write_degraded: WriteDegradedAction,

    /// Seconds to wait at mount for member devices that haven't appeared yet, before applying the degraded action; 0 means use the built-in default
    #[opt(max = 3600, flags = fs | mount | format | runtime, sb = SbFieldExt::missing_dev_timeout)]
    pub missing_dev_timeout: u32,

    /// Trust udev when scanning for member devices
    #[opt(flags = mount, default = true)]
    pub mount_trusts_udev: bool,

    /// Don't kick drives out when splitbrain detected
    #[opt(flags = fs | mount)]
    pub no_splitbrain_check: bool,

    /// Don't fail reading the superblock due to incompatible version
    #[opt(flags = hidden)]
    pub no_version_check: bool,

    /// Extra debugging information during mount/recovery
    #[opt(flags = fs | mount | runtime, default = BCACHEFS_VERBOSE_DEFAULT)]
    pub verbose: bool,

    /// Delay in milliseconds before automatic journal commits
    #[opt(min = 1, max = u32::MAX, flags = fs | mount | runtime, sb = Sb::journal_flush_delay, default = 1000)]
    pub journal_flush_delay: u32,

    /// Disable journal flush on sync/fsync
    /// If enabled, writes can be lost, but only since the
    /// last journal write (default 1 second)
    #[opt(flags = fs | mount | runtime, sb = Sb::journal_flush_disabled)]
    pub journal_flush_disabled: bool,

    /// Issue writes from background data moves (copygc,
    /// rebalance) with FUA, making them durable on
    /// completion rather than relying on the journal's
    /// periodic cache flush
    #[opt(flags = fs | mount | runtime, sb = Sb::move_writes_fua)]
    pub move_writes_fua: bool,

    /// Delay in milliseconds before automatic journal reclaim
    #[opt(max = u32::MAX, flags = fs | mount | runtime, sb = Sb::journal_reclaim_delay, default = 100)]
    pub journal_reclaim_delay: u32,

    /// Delay seconds before writing back dirty data, overriding vm sysctls
    #[opt(max = u16::MAX, flags = fs | mount | runtime, sb = Sb::writeback_timeout)]
    pub writeback_timeout: u16,

    /// Maximum Amount of IO to keep in flight by the move path
    #[opt(min = 1024, max = u32::MAX, flags = human_readable | fs | mount | runtime | nodoc, default = 64 << 20)]
    pub move_bytes_in_flight: u32,

    /// Maximum number of IOs to keep in flight by the move path
    #[opt(min = 1, max = 1024, flags = fs | mount | runtime | nodoc, default = 64)]
    pub move_ios_in_flight: u32,

    /// Maximum amount of IO to keep in flight by writeback
    #[opt(min = 1024, max = u32::MAX, flags = human_readable | fs | mount | runtime | nodoc, default = 64 << 20)]
    pub writeback_bytes_in_flight: u32,

    /// Maximum number of IOs to keep in flight by writeback
    #[opt(min = 1, max = 1024, flags = fs | mount | runtime | nodoc, default = 64)]
    pub writeback_ios_in_flight: u32,

    /// Run fsck on mount
    #[opt(flags = fs | mount)]
    pub fsck: bool,

    /// Maximum percentage of system ram fsck is allowed to pin
    #[opt(min = 20, max = 70, flags = fs | mount, default = 50)]
    pub fsck_memory_usage_percent: u8,

    /// Fix errors during fsck without asking
    #[opt(flags =fs | mount, default = FsckErrOpt::exit)]
    pub fix_errors: FsckErrOpt,

    /// Ratelimit error messages during fsck
    #[opt(flags = fs | mount | runtime, default = RATELIMIT_ERRORS_DEFAULT)]
    pub ratelimit_errors: bool,

    /// Disable commit-time-only bkey validation;
    /// for error injection tools, which must be able
    /// to write the states fsck is tested against
    #[opt(flags = fs | mount)]
    pub no_commit_validate: bool,

    /// Super read only mode - no writes at all will be issued,
    /// even if we have to replay the journal
    #[opt(flags = fs | mount)]
    pub nochanges: bool,

    /// Exit recovery immediately prior to journal replay
    #[opt(flags = fs | mount)]
    pub norecovery: bool,

    /// Rewind journal
    #[opt(max = u64::MAX, flags = fs | mount)]
    pub journal_rewind: u64,

    /// Read the entire journal, ignoring the newest journal sequence number
    /// blacklist entry - which is dropped
    #[opt(flags = fs | mount)]
    pub journal_ignore_blacklist: bool,

    /// Scan every bucket for btree nodes, not only those the btree bitmap
    /// marks: for a bitmap rebuilt from btrees that didn't read
    #[opt(flags = fs | mount)]
    pub ignore_btree_bitmap: bool,

    /// Percentage of filesystem capacity to leave undiscarded for journal rewind
    #[opt(max = 10, flags = fs | mount, sb = SbFieldExt::discard_buffer, default = 4)]
    pub journal_rewind_discard_buffer_percent: u8,

    /// Scrub data written in the last few journal entries during recovery
    #[opt(flags =fs | mount, sb = Sb::scrub_journal,
          default = ScrubJournalOpt::unclean)]
    pub scrub_recent_journal_entries: ScrubJournalOpt,

    /// Maximum time in seconds the journal scrub will rewind (default 10)
    #[opt(max = 3600,
          flags = fs | mount | format,
          sb = SbFieldExt::scrub_max_rewind_secs,
          default = 10)]
    pub scrub_journal_max_rewind_secs: u32,

    /// Recovery passes to run explicitly
    #[opt(flags =fs | mount)]
    pub recovery_passes: RecoveryPasses,

    /// Recovery passes to exclude
    #[opt(flags =fs | mount)]
    pub recovery_passes_exclude: RecoveryPasses,

    /// Exit recovery after specified pass
    #[opt(flags =fs | mount)]
    pub recovery_pass_last: RecoveryPass,

    /// Don't run repair passes, whether the superblock had them scheduled or something schedules them mid-mount; they stay scheduled for the next mount
    #[opt(flags = fs | mount)]
    pub recovery_passes_skip_scheduled: bool,

    /// Don't free journal entries/keys, scanned btree nodes after startup
    #[opt]
    pub retain_recovery_info: bool,

    /// Read all journal entries, not just dirty ones
    #[opt]
    pub read_entire_journal: bool,

    /// Only read the journal, skip the rest of recovery
    #[opt]
    pub read_journal_only: bool,

    /// Log transaction function names in journal
    #[opt(flags =fs | format | mount | runtime | nodoc,
          sb = Sb::journal_transaction_names,
          default = true)]
    pub journal_transaction_names: bool,

    /// Default timeout in seconds for stuck allocator messages
    #[opt(max = u16::MAX,
          flags = fs | format | mount | runtime | nodoc,
          sb = Sb::allocator_stuck_timeout,
          default = 30)]
    pub allocator_stuck_timeout: u16,

    /// Don't open device in exclusive mode
    #[opt(flags = fs | mount)]
    pub noexcl: bool,

    /// Use O_DIRECT (userspace only)
    #[opt(flags = fs | mount | nodoc, default = true)]
    pub direct_io: bool,

    /// Sector offset of superblock
    #[opt(max = i64::MAX as u64, flags = mount, default = Sb::SECTOR as u64, hint = "offset")]
    pub sb: u64,

    #[opt(flags = fs | mount | hidden)]
    pub read_only: bool,

    /// Don't start filesystem, only open devices
    #[opt]
    pub nostart: bool,

    /// Open for the superblock only: never started, no encryption key
    #[opt(flags = hidden)]
    pub sb_only: bool,

    /// Reconstruct alloc btree
    #[opt(flags = fs | mount)]
    pub dangerously_reconstruct_alloc: bool,

    /// Set superblock to latest version,
    /// allowing any new features to be used
    #[opt(flags =fs | mount | runtime,
          sb = Sb::version_upgrade,
          default = VersionUpgradeOpt::compatible)]
    pub version_upgrade: VersionUpgradeOpt,

    /* the inode stores it plus one: u32::MAX isn't one */
    #[opt(max = u32::MAX - 1, flags = inode | nodoc, inode = 2)]
    pub project: u32,

    /// Nocow mode: Writes will be done in place when possible.
    /// Snapshots and reflink will still cause writes to be COW
    /// Implicitly disables data checksumming, compression and encryption
    #[opt(flags = fs | format | mount | runtime | inode | io, inode = 9, sb = Sb::nocow)]
    pub nocow: bool,

    /// Enable nocow mode: enables runtime locking in
    /// data move path needed if nocow will ever be in use
    #[opt(flags = fs | mount | nodoc, default = true)]
    pub nocow_enabled: bool,

    /// Enable copygc: disable for debugging, or to
    /// quiet the system when doing performance testing
    #[opt(flags = fs | mount | runtime, default = true)]
    pub copygc_enabled: bool,

    /// Enable reconcile: disable for debugging, or to
    /// quiet the system when doing performance testing
    #[opt(flags = fs | mount | runtime, default = true)]
    pub reconcile_enabled: bool,

    /// Enable reconcile while on mains power only
    #[opt(flags = fs | mount | runtime, sb = Sb::rebalance_ac_only)]
    pub reconcile_on_ac_only: bool,

    /// Enable automatic snapshot deletion: disable for debugging, or to
    /// quiet the system when doing performance testing
    #[opt(flags = fs | mount | runtime, default = true)]
    pub auto_snapshot_deletion: bool,

    /// Skip submit_bio() for data reads and writes, for performance testing purposes
    #[opt(flags = mount | nodoc)]
    pub no_data_io: bool,

    /// Device state
    #[opt(flags =device | runtime,
          sb = Member::state,
          default = MemberState::rw)]
    pub state: MemberState,

    /// Device label: position in the label tree
    #[opt(flags =device | format | runtime,
          sb = Member::group,
          hint = "(label)")]
    pub label: DiskLabel,

    /// Failure domain: devices sharing a name are in the
    /// same failure domain; allocation spreads replicas
    /// across domains (a hard requirement for erasure
    /// coded stripe blocks)
    #[opt(flags =device | format | runtime, sb = Member::failure_domain,
          hint = "(domain)")]
    pub failure_domain: FailureDomain,

    /// Specifies the bucket size; must be greater than the btree node size
    #[opt(flags = device | human_readable | sb_field_sectors,
          sb = Member.bucket_size,
          hint = "size")]
    pub bucket_size: u32,

    /// Data written to this device will be considered
    /// to have already been replicated n times
    #[opt(max = MemberFlags::DURABILITY_MAX - 1,
          flags = device | runtime | sb_field_one_bias,
          sb = Member::durability,
          default = 1,
          hint = "n")]
    pub durability: u8,

    /// Allowed data types for this device: journal, btree, and/or user
    #[opt(max = DataTypes::journal.union(DataTypes::btree).union(DataTypes::user),
          flags =device | format,
          sb = Member::data_allowed,
          default = DataTypes::journal.union(DataTypes::btree).union(DataTypes::user),
          hint = "types")]
    pub data_allowed: DataTypes,

    /// Enable discard/TRIM support
    #[opt(flags = mount | fs | device | runtime, sb = Member::discard, default = true)]
    pub discard: bool,

    /// Disk is rotational; different behaviour for reconcile
    #[opt(flags = device | runtime, sb = Member::rotational)]
    pub rotational: bool,

    /// BTREE_ITER_prefetch causes btree nodes to be
    ///  prefetched sequentially
    #[opt(flags = fs | mount | runtime | nodoc, default = true)]
    pub btree_node_prefetch: bool,

    /// Shrinker cost of re-reading a btree node;
    ///  higher means the btree cache is evicted less
    ///  aggressively under memory pressure. Consider
    ///  raising on rotational storage, where re-reading
    ///  evicted nodes is expensive (pinned nodes use 4x)
    #[opt(min = 1, max = 100,
          flags = fs | mount | runtime,
          sb = SbFieldExt::btree_cache_shrinker_seeks,
          default = 2)]
    pub btree_cache_shrinker_seeks: u8,

    /// Per-device readahead window size; summed across
    ///  all devices to set the filesystem readahead
    #[opt(max = (SbFieldExtFlags0::DEV_READAHEAD_MAX as u64) << 9,
          flags = fs | mount | runtime | human_readable | sb_field_sectors,
          sb = SbFieldExt::dev_readahead,
          default = 2 << 20,
          hint = "size")]
    pub dev_readahead: u64,

    /// Maximum percentage of total RAM for in-flight
    ///  EC stripe buffers
    #[opt(min = 1, max = 25,
          flags = fs | mount | runtime,
          sb = SbFieldExt::ec_stripe_buf_limit,
          default = 5,
          hint = "%")]
    pub ec_stripe_buf_limit: u8,
}

/// By index(): bch_opts' #[opt]s.
pub static OPTS: [&'static dyn Opt; NR] = Opts::TABLE;

/// Each option's default.
pub const DEFAULTS: Opts = Opts::DEFAULTS;


// ── Names ────────────────────────────────────────────────────────────────

/// @t's name - "(invalid data type)" if it isn't one.
pub fn data_type_str(t: DataType) -> &'static str {
    t.name().unwrap_or("(invalid data type)")
}

// ── The options ──────────────────────────────────────────────────────────

/// What an option is to the tools: how its command line argument is made.
#[derive(Clone, Copy)]
pub enum OptType {
    Bool,
    Uint,
    /// One of its enum's values, by name.
    Str(&'static [&'static str]),
    /// A set of its enum's values, by name.
    Bitfield(&'static [&'static str]),
    /// Its type's own: given without a value, it says what that is.
    Fn,
}

/// An option's bounds, inclusive, as its type: its #[opt(min, max)] - a set's
/// max, the set it may hold.
#[derive(Clone, Copy)]
pub struct Bounds<T> {
    pub min: Option<T>,
    pub max: Option<T>,
}

/// An option's value's type - its field's: how it's parsed and shown. The
/// type is the option's kind: a bool, an integer, an enum's value by name, a
/// set of them, or a type with its own impl.
pub trait OptValueType: Copy {
    /// Its type, to the tools: by default its own.
    const TYPE: OptType = OptType::Fn;
    /// Given without a value: the value it means, or the error.
    const NO_VALUE: Result<&'static [u8], Errcode> = Err(Errcode::EINVAL_opt_parse_str_required);
    /// Shown mount style as "name=" and its value; a bool is its own.
    const MOUNT_STYLE: bool = true;

    /// @val, as given, within @b - an integer's, a set's. With @fs, against
    /// it: without, Err(option_needs_open_fs) for one that needs it. Why not,
    /// in @err.
    fn parse(opt: &dyn Opt, fs: Option<&Fs>, val: &[u8], b: Bounds<Self>, err: Option<&mut Printbuf>)
        -> Result<Self, BchError>;

    /// Shown as @flags say. Against @fs, or without one @sb: a target's, a
    /// label's names are theirs. Not to_text(): an enum is ToText too.
    fn opt_to_text(self, out: &mut Printbuf, opt: &dyn Opt, fs: Option<&Fs>, sb: Option<&Sb<Unvalidated>>,
                   flags: OptShowFlags);

    /// It, if it's one of its values: one read from outside may not be.
    fn known(self) -> Option<Self> {
        Some(self)
    }
}

/// An option: a unit type each, opt::name, #[derive(Options)]'s.
pub trait Opt: Sync {
    /// Its place in OPTS, and in an OptsMask.
    fn index(&self) -> usize;
    fn name(&self) -> &'static str;
    fn flags(&self) -> OptFlags;
    fn ty(&self) -> OptType;
    /// Whether the superblock has it: a field, or a member's name.
    fn in_sb(&self) -> bool;
    /// Its value as @sb has it - member @dev's, for a device option: None if
    /// @sb doesn't have it, Err if what it has isn't one, said in @err.
    fn from_sb(&self, sb: &Sb<Unvalidated>, dev: Option<u32>, err: Option<&mut Printbuf>)
        -> Option<Result<OptValue, BchError>>;
    fn hint(&self) -> Option<&'static str>;
    fn help(&self) -> Option<&'static str>;
    /// Its value @val, as given - None for one given without one. With @fs,
    /// against it: without, Err(option_needs_open_fs) for one that needs it.
    /// Why not, in @err.
    fn parse(&self, fs: Option<&Fs>, val: Option<&[u8]>, err: Option<&mut Printbuf>)
        -> Result<OptValue, BchError>;

    fn has(&self, flag: OptFlags) -> bool {
        self.flags().intersects(flag)
    }
}

/// An integer option's value, its superblock field's @stored: the field may
/// hold it scaled - checked, as the option's type, within @b.
pub(crate) fn int_from_sb<T: TryFrom<u64> + Into<u64>>(opt: &dyn Opt, stored: u64, b: Bounds<T>,
                                                      err: Option<&mut Printbuf>) -> Result<T, BchError>
{
    let mut v = stored;
    if opt.has(OptFlags::sb_field_one_bias) {
        v = v.wrapping_sub(1);
    }
    if opt.has(OptFlags::sb_field_ilog2) {
        v = 1u64.checked_shl(v as u32).unwrap_or(0);
    }
    if opt.has(OptFlags::sb_field_sectors) {
        v <<= 9;
    }
    checked(opt, v, b, err)
}

/// An integer option's superblock field's value for @v: int_from_sb()'s
/// inverse.
pub(crate) fn int_to_sb(opt: &dyn Opt, mut v: u64) -> u64 {
    if opt.has(OptFlags::sb_field_sectors) {
        v >>= 9;
    }
    if opt.has(OptFlags::sb_field_ilog2) {
        v = v.checked_ilog2().unwrap_or(0).into();
    }
    if opt.has(OptFlags::sb_field_one_bias) {
        v = v.wrapping_add(1);
    }
    v
}

/// An option's value as its superblock field holds it, S: most are the
/// option's own type; a few are older, wider fields.
pub trait SbValue<S>: Sized {
    /// None for @s that isn't one of its values.
    fn from_stored(s: S) -> Option<Self>;
    fn to_stored(self) -> S;
}

impl<T: OptValueType> SbValue<T> for T {
    fn from_stored(s: T) -> Option<T> {
        s.known()
    }

    fn to_stored(self) -> T {
        self
    }
}

/// erasure_code: a bool in sixteen bits.
impl SbValue<u16> for bool {
    fn from_stored(s: u16) -> Option<bool> {
        u8::try_from(s).ok().and_then(bool::try_from_bits)
    }

    fn to_stored(self) -> u16 {
        self.into()
    }
}

/// A non-integer option's value, from its superblock field's: None if that
/// isn't one.
pub(crate) fn value_from_sb<T>(opt: &dyn Opt, v: Option<T>, err: Option<&mut Printbuf>) -> Result<T, BchError> {
    v.map_or_else(|| fail(err, opt, Errcode::EINVAL_opt_value_invalid, format_args!("not a value of its type")), Ok)
}

/// What an option's superblock field is on, found in a superblock: the
/// superblock's head, its ext section, or member @dev. Read from one that
/// may not be valid - every superblock is an Unvalidated one - and written
/// in one that is. None if the struct it's on isn't there: no ext section,
/// no member @dev.
pub trait OptHost: 'static {
    type Host;
    const MEMBER: bool;
    fn with<R>(sb: &Sb<Unvalidated>, dev: u32, f: impl FnOnce(&Self::Host) -> R) -> Option<R>;
    fn with_mut<R>(sb: &mut DiskSb, dev: u32, f: impl FnOnce(&mut Self::Host) -> R) -> Option<R>;
}

impl OptHost for SbHead {
    type Host = Self;
    const MEMBER: bool = false;

    fn with<R>(sb: &Sb<Unvalidated>, _: u32, f: impl FnOnce(&Self) -> R) -> Option<R> {
        Some(f(sb))
    }

    fn with_mut<R>(sb: &mut DiskSb, _: u32, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        Some(f(sb.sb_mut()))
    }
}

/// Read, a copy of the section's bytes as its struct, which holds any - a
/// section written before the struct grew has its missing fields zero, as a
/// validated one's arm reads. Written, all of a Validated one.
impl OptHost for SbFieldExt {
    type Host = SbFieldExtWhole;
    const MEMBER: bool = false;

    fn with<R>(sb: &Sb<Unvalidated>, _: u32, f: impl FnOnce(&Self::Host) -> R) -> Option<R> {
        let src = Unvalidated::field::<Self>(sb)?.as_bytes();
        let mut ext = Self::Host::default();
        let dst = plain_bytes_mut(&mut ext);
        let n = src.len().min(dst.len());
        dst[..n].copy_from_slice(&src[..n]);
        Some(f(&ext))
    }

    fn with_mut<R>(sb: &mut DiskSb, _: u32, f: impl FnOnce(&mut Self::Host) -> R) -> Option<R> {
        sb.field_mut::<Self>().and_then(|e| e.whole_mut()).map(|e| f(&mut e.repr))
    }
}

/// A member that's alive: member_exists().
impl OptHost for Member {
    type Host = Self;
    const MEMBER: bool = true;

    fn with<R>(sb: &Sb<Unvalidated>, dev: u32, f: impl FnOnce(&Self) -> R) -> Option<R> {
        members::sb_member(sb, dev).filter(|m| m.alive()).map(|m| f(&m))
    }

    fn with_mut<R>(sb: &mut DiskSb, dev: u32, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        members::sb_member(sb.sb(), dev).filter(|m| m.alive())?;
        sb.member_mut(dev).map(f)
    }
}


// ── bch_opts ─────────────────────────────────────────────────────────────

// ── Parsing ──────────────────────────────────────────────────────────────

pub fn opt_lookup(name: &str) -> Option<&'static dyn Opt> {
    OPTS.iter().copied().find(|o| o.name() == name)
}

/// As a mount option names it: "quota" is usrquota.
fn mount_opt_lookup(name: &str) -> Option<&'static dyn Opt> {
    opt_lookup(match name {
        "quota" => "usrquota",
        n       => n,
    })
}

/// Values mount options spell differently: degraded's bools, and fix_errors
/// given without a value.
fn opt_val_synonym<'a>(name: &str, val: &'a [u8]) -> &'a [u8] {
    match (name, val) {
        ("degraded", b"true" | b"1")  => b"yes",
        ("degraded", b"false" | b"0") => b"no",
        ("fix_errors", b"1")          => b"yes",
        _ => val,
    }
}

/// @opt's name and @msg, into @err if it's given, and Err(@e).
fn fail<T>(err: Option<&mut Printbuf>, opt: &dyn Opt, e: impl Into<BchError>, msg: core::fmt::Arguments<'_>)
    -> Result<T, BchError>
{
    if let Some(err) = err {
        write!(err, "{}: {msg}", opt.name());
    }
    Err(e.into())
}

/// @v, as @opt's type, if it's within @b and what @opt's flags require.
fn checked<T: TryFrom<u64> + Into<u64>>(opt: &dyn Opt, v: u64, b: Bounds<T>, err: Option<&mut Printbuf>)
    -> Result<T, BchError>
{
    macro_rules! invalid {
        ($e:expr, $($msg:tt)*) => { return fail(err, opt, $e, format_args!($($msg)*)) };
    }

    if let Some(min) = b.min.map(Into::into) && v < min {
        invalid!(Errcode::ERANGE_option_too_small, "too small (min {min})");
    }
    if let Some(max) = b.max.map(Into::into) && v > max {
        invalid!(Errcode::ERANGE_option_too_big, "too big (max {max})");
    }
    if opt.has(OptFlags::sb_field_sectors) && v & 511 != 0 {
        invalid!(Errcode::opt_parse_error, "not a multiple of 512");
    }
    if opt.has(OptFlags::must_be_pow_2) && !v.is_power_of_two() {
        invalid!(Errcode::opt_parse_error, "must be a power of two");
    }
    match T::try_from(v) {
        Ok(v)  => Ok(v),
        Err(_) => invalid!(Errcode::EINVAL_opt_value_invalid, "{v}: not a value of its type"),
    }
}

/// A set's values, by name: those named, comma or semicolon separated - or
/// with a leading '-', those of @allowed not named. Err(a name that isn't
/// one of @allowed's).
pub fn read_flag_list<E: BitEnum + Names>(val: &[u8], allowed: EnumSet<E>) -> Result<EnumSet<E>, &[u8]>
    where EnumSet<E>: Copy
{
    let s = val.trim_ascii();
    let (invert, s) = match s.strip_prefix(b"-") {
        Some(s) => (true, s),
        None    => (false, s),
    };

    let mut v = EnumSet::default();
    for name in s.split(|&b| b == b',' || b == b';') {
        v |= core::str::from_utf8(name).ok()
            .and_then(names::value_of::<E>)
            .filter(|&e| allowed.into_iter().any(|a| a == e))
            .ok_or(name)?;
    }

    if invert {
        v = allowed - v;
    }
    Ok(v)
}

/// Option @opt's value @val, within @b - or with none, its type's NO_VALUE.
pub(crate) fn parse_value<T: OptValueType>(opt: &dyn Opt, fs: Option<&Fs>, val: Option<&[u8]>, b: Bounds<T>,
                                           err: Option<&mut Printbuf>) -> Result<T, BchError> {
    match val.map_or(T::NO_VALUE, Ok) {
        Ok(val) => T::parse(opt, fs, val, b, err),
        Err(e)  => fail(err, opt, e, format_args!("required value")),
    }
}

/// What a type with its own parser returns: Err said in @err with the
/// option's name - but option_needs_open_fs, which isn't an error yet.
pub(crate) fn parsed<T>(opt: &dyn Opt, r: Result<T, BchError>, err: Option<&mut Printbuf>) -> Result<T, BchError> {
    match r {
        Err(e) if e != Errcode::option_needs_open_fs.into() => fail(err, opt, e, format_args!("parse error")),
        r => r,
    }
}

/// Given without a value, true; shown mount style as "name" or "noname".
impl OptValueType for bool {
    const TYPE: OptType = OptType::Bool;
    const NO_VALUE: Result<&'static [u8], Errcode> = Ok(b"1");
    const MOUNT_STYLE: bool = false;

    fn parse(opt: &dyn Opt, _: Option<&Fs>, val: &[u8], _: Bounds<bool>, err: Option<&mut Printbuf>)
        -> Result<bool, BchError>
    {
        match val {
            b"1" | b"true" | b"yes" => Ok(true),
            b"0" | b"false" | b"no" => Ok(false),
            _ => fail(err, opt, Errcode::option_not_bool, format_args!("must be bool")),
        }
    }

    fn opt_to_text(self, out: &mut Printbuf, opt: &dyn Opt, _: Option<&Fs>, _: Option<&Sb<Unvalidated>>,
                   flags: OptShowFlags) {
        if flags.contains(OptShowFlags::MOUNT_STYLE) {
            write!(out, "{}{}", if self { "" } else { "no" }, opt.name());
        } else {
            write!(out, "{}", self as u8);
        }
    }
}

/// Human readable if the option's flags say, and within its bounds.
macro_rules! uint_opt {
    ($($t:ty),*) => { $(impl OptValueType for $t {
        const TYPE: OptType = OptType::Uint;
        const NO_VALUE: Result<&'static [u8], Errcode> = Err(Errcode::EINVAL_opt_parse_uint_required);

        fn parse(opt: &dyn Opt, _: Option<&Fs>, val: &[u8], b: Bounds<Self>, err: Option<&mut Printbuf>)
            -> Result<Self, BchError>
        {
            if val.starts_with(b"-") {
                return fail(err, opt, Errcode::option_negative, format_args!("must be a non-negative number"));
            }
            let v = core::str::from_utf8(val)
                .map_err(|_| BchError::from(Errcode::EINVAL_opt_parse_utf8))
                .and_then(|s| Ok(if opt.has(OptFlags::human_readable) {
                    parse_human_u64(s)?
                } else {
                    parse_int(s)?
                }));
            match v {
                Ok(v)  => checked(opt, v, b, err),
                Err(e) => fail(err, opt, e, format_args!("must be a number")),
            }
        }

        fn opt_to_text(self, out: &mut Printbuf, opt: &dyn Opt, _: Option<&Fs>, _: Option<&Sb<Unvalidated>>,
                       _: OptShowFlags) {
            if opt.has(OptFlags::human_readable) {
                prt!(out, "{}", HumanReadable(u64::from(self)));
            } else {
                write!(out, "{}", u64::from(self) as i64);
            }
        }
    })* };
}

uint_opt!(u8, u16, u32, u64);

/// An enum's value, by name - with FULL_LIST, all of them, its bracketed.
impl<E: Names + ToText> OptValueType for E {
    const TYPE: OptType = OptType::Str(E::NAMES);

    fn parse(opt: &dyn Opt, _: Option<&Fs>, val: &[u8], _: Bounds<Self>, err: Option<&mut Printbuf>)
        -> Result<Self, BchError>
    {
        match core::str::from_utf8(val).ok().and_then(names::value_of) {
            Some(v) => Ok(v),
            None    => fail(err, opt, Errno::EINVAL, format_args!("invalid selection")),
        }
    }

    fn opt_to_text(self, out: &mut Printbuf, _: &dyn Opt, _: Option<&Fs>, _: Option<&Sb<Unvalidated>>,
                   flags: OptShowFlags) {
        if flags.contains(OptShowFlags::FULL_LIST) && self.known().is_some() {
            for (&name, &v) in E::NAMES.iter().zip(E::VALUES) {
                if v == self {
                    write!(out, "[{name}] ");
                } else {
                    write!(out, "{name} ");
                }
            }
        } else {
            ToText::to_text(&self, out);
        }
    }

    fn known(self) -> Option<Self> {
        names::index_of(self).map(|_| self)
    }
}

/// A set of an enum's values, by name, as read_flag_list() reads them: the
/// option's max is the set of those it may hold.
impl<E: BitEnum + Names + ToText> OptValueType for EnumSet<E>
    where Self: Copy
{
    const TYPE: OptType = OptType::Bitfield(E::NAMES);

    fn parse(opt: &dyn Opt, _: Option<&Fs>, val: &[u8], b: Bounds<Self>, err: Option<&mut Printbuf>)
        -> Result<Self, BchError>
    {
        let named: Self = E::VALUES.iter().copied().collect();
        match read_flag_list(val, b.max.map_or(named, |max| named & max)) {
            Ok(v)    => Ok(v),
            Err(bad) => fail(err, opt, Errcode::opt_parse_error, format_args!("invalid flag {}",
                             core::str::from_utf8(bad).unwrap_or("(not UTF-8)"))),
        }
    }

    fn opt_to_text(self, out: &mut Printbuf, _: &dyn Opt, _: Option<&Fs>, _: Option<&Sb<Unvalidated>>,
                   _: OptShowFlags) {
        ToText::to_text(&self, out);
    }
}

/// failure_domain: a name, up to FailureDomain::SIZE bytes.
impl OptValueType for FailureDomain {
    fn parse(opt: &dyn Opt, _: Option<&Fs>, val: &[u8], _: Bounds<Self>, err: Option<&mut Printbuf>)
        -> Result<Self, BchError>
    {
        FailureDomain::try_from(val).or_else(|()| fail(err, opt, Errno::ENAMETOOLONG,
                                                       format_args!("too long (max {} bytes)", FailureDomain::SIZE)))
    }

    fn opt_to_text(self, out: &mut Printbuf, _: &dyn Opt, _: Option<&Fs>, _: Option<&Sb<Unvalidated>>,
                   _: OptShowFlags) {
        out.write_bytes(self.as_bytes());
    }
}

/// One mount option, @name=@val, into @opts if it's given: an unknown
/// option is skipped, and one that can't be parsed before the filesystem is
/// open goes into @parse_later, if it's given, to parse then.
pub fn parse_one_mount_opt(fs: Option<&Fs>, opts: Option<&mut OptsGiven>,
                           parse_later: Option<&mut Printbuf>, name: &[u8], val: Option<&[u8]>,
                           err: &mut Printbuf) -> Result<(), BchError> {
    let name_str = core::str::from_utf8(name).ok();
    let mut opt = name_str.and_then(mount_opt_lookup);
    let mut val = val;

    // "noopt", a bool's negation
    if opt.is_none() && val.is_none() {
        if let Some(n) = name_str.and_then(|n| n.strip_prefix("no")) {
            opt = mount_opt_lookup(n);
            val = Some(b"0");
        }
    }

    let Some(opt) = opt else {
        return Ok(());
    };

    // a value for the synonyms - but OPT_FN is weird
    if val.is_none() && !matches!(opt.ty(), OptType::Fn) {
        val = Some(b"1");
    }
    let val = val.map(|v| opt_val_synonym(name_str.unwrap_or_default(), v));

    if !opt.has(OptFlags::mount | OptFlags::mount_old) {
        return Err(Errcode::option_name.into());
    }

    if matches!(opt.index(), opt::usrquota::INDEX | opt::grpquota::INDEX) && !cfg!(CONFIG_BCACHEFS_QUOTA) {
        return Err(Errcode::option_name.into());
    }

    let v = match opt.parse(fs, val, Some(err)) {
        Err(e) if e == Errcode::option_needs_open_fs.into() => {
            if let Some(later) = parse_later {
                later.write_bytes(name);
                write!(later, "=");
                later.write_bytes(val.unwrap_or_default());
                write!(later, ",");
                if later.allocation_failure() {
                    return Err(Errcode::ENOMEM_mount_opt_parse_later.into());
                }
            }
            return Ok(());
        }
        r => r?,
    };

    if opt.has(OptFlags::mount_old) {
        Log::NO_FS.err(crate::message!(
            "option {} may no longer be specified at mount time; set via sysfs opts dir", opt.name()));
        return Ok(());
    }

    if let Some(opts) = opts {
        opts.set_value(v);
    }
    Ok(())
}

/// A mount option string, comma separated, into @opts: what can only be
/// parsed with the filesystem open into @parse_later, as
/// parse_one_mount_opt().
pub fn parse_mount_opts_into(fs: Option<&Fs>, opts: &mut OptsGiven, mut parse_later: Option<&mut Printbuf>,
                             options: &[u8], ignore_unknown: bool) -> Result<(), BchError> {
    // sys_fsconfig() occasionally hands us a list starting with a comma
    let options = options.strip_prefix(b",").unwrap_or(options);

    for opt in options.split(|&b| b == b',').filter(|o| !o.is_empty()) {
        let (name, val) = match opt.iter().position(|&b| b == b'=') {
            Some(i) => (&opt[..i], Some(&opt[i + 1..])),
            None    => (opt, None),
        };

        let mut err = Printbuf::new();
        match parse_one_mount_opt(fs, Some(opts), parse_later.as_deref_mut(), name, val, &mut err) {
            Err(e) if e == Errcode::option_name.into() && ignore_unknown => {}
            Err(e) => {
                Log::NO_FS.err(crate::message!("Error parsing option {}", err.as_str()));
                return Err(e);
            }
            Ok(()) => {}
        }
    }
    Ok(())
}

/// @optstr parsed into fresh options: what can only be parsed on a running
/// filesystem too, if @fs is given.
pub fn parse_mount_opts_cstr(fs: Option<&Fs>, optstr: &CStr, ignore_unknown: bool)
        -> Result<OptsGiven, BchError> {
    let mut opts = Default::default();
    parse_mount_opts_into(fs, &mut opts, None, optstr.to_bytes(), ignore_unknown)?;
    Ok(opts)
}

pub fn parse_mount_opts(fs: Option<&Fs>, optstr: Option<&str>, ignore_unknown: bool)
        -> Result<OptsGiven, BchError> {
    let mut opts = Default::default();
    if let Some(s) = optstr {
        parse_mount_opts_into(fs, &mut opts, None, s.as_bytes(), ignore_unknown)?;
    }
    Ok(opts)
}

#[cfg(feature = "std")]
pub fn parse_mount_opts_vec(opts: &[String], ignore_unknown: bool) -> Result<OptsGiven, BchError> {
    parse_mount_opts(None, Some(&opts.join(",")), ignore_unknown)
}

// ── Printing ─────────────────────────────────────────────────────────────

/// Option @opt's value @v, shown as @flags say: OptValue::to_text().
#[cold]
pub(crate) fn value_to_text<T: OptValueType>(v: T, out: &mut Printbuf, opt: &dyn Opt, fs: Option<&Fs>,
                                             sb: Option<&Sb<Unvalidated>>, flags: OptShowFlags) {
    if T::MOUNT_STYLE && flags.contains(OptShowFlags::MOUNT_STYLE) {
        write!(out, "{}=", opt.name());
    }
    v.opt_to_text(out, opt, fs, sb, flags);
}

/// The options in @opts that aren't the defaults, comma separated: those
/// flagged with any of @show_mask and none of @hide_mask, and of @mask if
/// it's given.
#[cold]
pub fn opts_to_text(out: &mut Printbuf, opts: &Opts, fs: Option<&Fs>, sb: Option<&Sb<Unvalidated>>,
                    mask: Option<&OptsMask>, show_mask: OptFlags, hide_mask: OptFlags, flags: OptShowFlags) {
    let shown = OPTS.iter().copied()
        .filter(|opt| {
            let f = opt.flags();
            !f.intersects(hide_mask) && f.intersects(show_mask) && mask.is_none_or(|m| m[opt.index()])
        })
        .map(|opt| opts.get(opt))
        .filter(|v| *v != DEFAULTS.get(v.opt()));

    out.join(",", shown, |out, v| v.to_text(out, fs, sb, flags));
}

// ── The superblock ───────────────────────────────────────────────────────

fn warn_no_member(opt: &dyn Opt, dev: u32) {
    Log::NO_FS.warn(crate::message!(
        "tried to set device option {} on nonexistent device {dev}", opt.name()));
    crate::warn_on!(true);
}

/// The filesystem defaults @sb has - every one it has: Err for one that
/// isn't valid, said in @out.
pub fn opts_from_sb(sb: &Sb<Unvalidated>, out: &mut Printbuf) -> Result<OptsGiven, BchError> {
    let mut opts = OptsGiven::default();
    for &opt in &OPTS {
        let mut err = Printbuf::new();
        match opt.from_sb(sb, None, Some(&mut err)) {
            None => {}
            Some(Ok(v)) => opts.set_value(v),
            Some(Err(e)) => {
                writeln!(out, "Invalid superblock option {}", err.as_str());
                return Err(e);
            }
        }
    }
    Ok(opts)
}

/// A filesystem's options: @sb's, valid, and the mount's @opts over them
pub fn fs_opts(sb: &Sb<Unvalidated>, opts: &OptsGiven, out: &mut Printbuf) -> Result<Opts, BchError> {
    let mut fs_opts = DEFAULTS;
    fs_opts.apply(&opts_from_sb(sb, out)?);
    fs_opts.apply(opts);
    Ok(fs_opts)
}

/// OptValue::to_sb() of an option in a field on H: @set sets it, saying
/// whether that changed it - Err if the value doesn't fit in it: options
/// with no max have only the field's.
pub(crate) fn field_to_sb<H: OptHost>(sb: &mut DiskSb, dev: Option<u32>, opt: &dyn Opt,
                                      set: impl FnOnce(&mut H::Host) -> Result<bool, ()>)
    -> Result<bool, BchError>
{
    match (H::MEMBER, dev) {
        (false, None) if opt.has(OptFlags::fs) => {
            Ok(H::with_mut(sb, 0, set).transpose().map_err(|()| Errcode::ERANGE_option_too_big)?.unwrap_or(false))
        }
        (true, Some(dev)) if opt.has(OptFlags::device) => {
            let Some(changed) = H::with_mut(sb, dev, set) else {
                warn_no_member(opt, dev);
                return Ok(false);
            };
            let mut changed = changed.map_err(|()| Errcode::ERANGE_option_too_big)?;

            if opt.index() == opt::rotational::INDEX {
                let m = sb.member_mut(dev).expect("set above");
                changed |= !m.rotational_set();
                m.set_rotational_set(true);
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

impl Fs {
    /// Set @v's option in the superblock - in device @ca's member for a
    /// device option - and write it if that changed it: whether it did.
    pub fn opt_set_sb(&self, ca: Option<&Dev>, v: OptValue) -> Result<bool, BchError> {
        let mut sb = self.sb_lock();
        let changed = v.to_sb(&mut sb, ca.map(|ca| ca.dev_idx.into()))?;
        if changed {
            self.write_super(&mut sb);
        }
        Ok(changed)
    }
}

mod change;
pub use change::OptChange;
pub(crate) use change::opts_hooks_pre_set;
