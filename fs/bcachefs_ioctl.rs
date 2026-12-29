// SPDX-License-Identifier: GPL-2.0

use crate::sb::errors_format::SbFieldErrorEntryV2;
use crate::alloc::accounting_format::{DataTypes, DiskAccountingTypes};
use crate::alloc::replicas_format::ReplicasEntryV1;
use crate::init::passes_format::{RecoveryPass, RecoveryPasses};
use bitvec::{order::Lsb0, view::BitView};
use crate::util::{ffi::c_char, vstructs::{plain_bytes, read_plain, Head}};
use cstruct_macros::{stable_enum, ioctl, counted, unsized_vstruct, MaybeZeroable, Plain, TypeInfo};
use nestify::nest;
use crate::format::{DiskBpos, __uuid_t, REPLICAS_MAX};

/// What an operation on a device may leave degraded, or lose.
#[stable_enum(closed)]
#[mask(ForceIf: u32)]
#[repr(u32)]
pub enum ForceIfFlag {
    DATA_LOST = 0,
    METADATA_LOST = 1,
    DATA_DEGRADED = 2,
    METADATA_DEGRADED = 3,
}

impl ForceIf {
    pub const LOST: Self = Self::DATA_LOST.union(Self::METADATA_LOST);
    pub const DEGRADED: Self = Self::DATA_DEGRADED.union(Self::METADATA_DEGRADED);
}

/// Flags common to multiple ioctls: ForceIf's, and how the device is named.
#[stable_enum(closed)]
#[mask(IoctlFlags: u32)]
#[repr(u32)]
pub enum IoctlFlag {
    FORCE_IF_DATA_LOST = ForceIfFlag::DATA_LOST as u32,
    FORCE_IF_METADATA_LOST = ForceIfFlag::METADATA_LOST as u32,
    FORCE_IF_DATA_DEGRADED = ForceIfFlag::DATA_DEGRADED as u32,
    FORCE_IF_METADATA_DEGRADED = ForceIfFlag::METADATA_DEGRADED as u32,

    /*
     * If cleared, ioctl that refer to a device pass a pointer to its name, as
     * the filesystem has it - sda1 or /dev/sda1 - matched, not looked up; if
     * set, the dev field is the device's index within the filesystem:
     */
    BY_INDEX = 4,

    /*
     * For BCH_IOCTL_READ_SUPER: get superblock of a specific device, not filesystem
     * wide superblock:
     */
    READ_DEV = 5,
}

impl IoctlFlags {
    pub const FORCE: Self = Self::from_bits(ForceIf::all().into_bits());

    /// It, if it sets no flag but @allowed's: the check every ioctl's flags
    /// get.
    pub fn within(self, allowed: IoctlFlags) -> Option<IoctlFlags> {
        allowed.contains(self).then_some(self)
    }

    pub fn force(self) -> ForceIf {
        ForceIf::from_bits(self.into_bits()) & ForceIf::all()
    }
}

impl From<ForceIf> for IoctlFlags {
    fn from(f: ForceIf) -> IoctlFlags {
        IoctlFlags::from_bits(f.into_bits())
    }
}

ioctl! {
    /* filesystem ioctls: */

    BCH_IOCTL_QUERY_UUID		= _IOR(0xbc,	1,  IoctlQueryUuid),

    BCH_IOCTL_DISK_ADD			= _IOW(0xbc,	4,  IoctlDisk),
    BCH_IOCTL_DISK_ADD_v2		= _IOW(0xbc,	23, IoctlDiskV2),
    BCH_IOCTL_DISK_REMOVE		= _IOW(0xbc,	5,  IoctlDisk),
    BCH_IOCTL_DISK_REMOVE_v2		= _IOW(0xbc,	24, IoctlDiskV2),
    BCH_IOCTL_DISK_ONLINE		= _IOW(0xbc,	6,  IoctlDisk),
    BCH_IOCTL_DISK_ONLINE_v2		= _IOW(0xbc,	25, IoctlDiskV2),
    BCH_IOCTL_DISK_OFFLINE		= _IOW(0xbc,	7,  IoctlDisk),
    BCH_IOCTL_DISK_OFFLINE_v2		= _IOW(0xbc,	26, IoctlDiskV2),
    BCH_IOCTL_DISK_SET_STATE		= _IOW(0xbc,	8,  IoctlDiskSetState),
    BCH_IOCTL_DISK_SET_STATE_v2		= _IOW(0xbc,	22, IoctlDiskSetStateV2),
    BCH_IOCTL_DATA			= _IOW(0xbc,	10, IoctlData),
    BCH_IOCTL_FS_USAGE			= _IOWR(0xbc,	11, IoctlFsUsage),
    BCH_IOCTL_DEV_USAGE			= _IOWR(0xbc,	11, IoctlDevUsage),
    BCH_IOCTL_READ_SUPER		= _IOW(0xbc,	12, IoctlReadSuper),
    BCH_IOCTL_DISK_GET_IDX		= _IOW(0xbc,	13, IoctlDiskGetIdx),
    BCH_IOCTL_DISK_RESIZE		= _IOW(0xbc,	14, IoctlDiskResize),
    BCH_IOCTL_DISK_RESIZE_v2		= _IOW(0xbc,	27, IoctlDiskResizeV2),
    BCH_IOCTL_DISK_RESIZE_JOURNAL	= _IOW(0xbc,	15, IoctlDiskResizeJournal),
    BCH_IOCTL_DISK_RESIZE_JOURNAL_v2	= _IOW(0xbc,	28, IoctlDiskResizeJournalV2),

    BCH_IOCTL_SUBVOLUME_CREATE		= _IOW(0xbc,	16, IoctlSubvolume),
    BCH_IOCTL_SUBVOLUME_CREATE_v2	= _IOW(0xbc,	29, IoctlSubvolumeV2),
    BCH_IOCTL_SUBVOLUME_DESTROY		= _IOW(0xbc,	17, IoctlSubvolume),
    BCH_IOCTL_SUBVOLUME_DESTROY_v2	= _IOW(0xbc,	30, IoctlSubvolumeV2),

    BCH_IOCTL_DEV_USAGE_V2		= _IOWR(0xbc,	18, Head<IoctlDevUsageV2>),

    BCH_IOCTL_FSCK_OFFLINE		= _IOW(0xbc,	19, Head<IoctlFsckOffline>),
    BCH_IOCTL_FSCK_ONLINE		= _IOW(0xbc,	20, IoctlFsckOnline),
    BCH_IOCTL_QUERY_ACCOUNTING		= _IOW(0xbc,	21, IoctlQueryAccounting),
    BCH_IOCTL_QUERY_COUNTERS		= _IOW(0xbc,	21, Head<IoctlQueryCounters>),
    BCH_IOCTL_SUBVOLUME_LIST		= _IOWR(0xbc,	31, IoctlSubvolReaddir),
    BCH_IOCTL_SUBVOLUME_TO_PATH		= _IOWR(0xbc,	32, IoctlSubvolToPath),
    BCH_IOCTL_SNAPSHOT_TREE		= _IOWR(0xbc,	33, IoctlSnapshotTreeQuery),
    BCH_IOCTL_QUERY_BTREE_KEYS		= _IOWR(0xbc,	34, IoctlQueryBtreeKeys),
    BCH_IOCTL_SNAPSHOT_TREE_v2		= _IOWR(0xbc,	35, IoctlSnapshotTreeQueryV2),
    BCH_IOCTL_RECOVERY_STATUS		= _IOR(0xbc,	36, IoctlRecoveryStatus),
    BCH_IOCTL_QUERY_ACCOUNTING_v2	= _IOW(0xbc,	37, IoctlQueryAccountingV2),
}

/* FS_IOC_GOINGDOWN's: */
pub const FSOP_GOING_FLAGS_DEFAULT: u32 = 0x0;	/* going down */
pub const FSOP_GOING_FLAGS_LOGFLUSH: u32 = 0x1;	/* flush log but not data */
pub const FSOP_GOING_FLAGS_NOLOGFLUSH: u32 = 0x2;	/* don't flush log nor data */

ioctl! {
    /* ioctl below act on a particular file, not the filesystem as a whole: */

    BCHFS_IOC_REINHERIT_ATTRS		= _IOR(0xbc, 64, *const c_char),
    BCHFS_IOC_SET_REFLINK_P_MAY_UPDATE_OPTS = _IO(0xbc, 65),
    BCHFS_IOC_PROPAGATE_REFLINK_P_OPTS	= _IO(0xbc, 66),
    BCHFS_IOC_PREAD_RAW			= _IOWR(0xbc, 67, IoctlPreadRaw),
    BCHFS_IOC_UNPOISON			= _IOW(0xbc, 68, IoctlUnpoison),

    /*
     * XFS's number, which other filesystems answer too: _IOR as XFS has it,
     * though it's the flags, FSOP_GOING_FLAGS_*, that the kernel reads.
     */
    FS_IOC_GOINGDOWN			= _IOR(0x58, 125, u32),
    BCHFS_IOC_GET_DAMAGE		= _IOWR(0xbc, 70, Head<IoctlGetDamage>),
    /* 69: retired - READDIR_FLAGS before its entries had a reclen */
    BCHFS_IOC_READDIR_FLAGS		= _IOWR(0xbc, 72, IoctlReaddirFlags),

    /*
     * BCHFS_IOC_CLEAR_DAMAGE: clear the file's damage record, in the calling
     * subvolume's view - snapshots keep theirs (on disk the clear is a
     * whiteout when an older version still needs the record). Requires
     * ownership or CAP_FOWNER, like chattr.
     */
    BCHFS_IOC_CLEAR_DAMAGE		= _IO(0xbc, 71),
}

/*
 * BCHFS_IOC_GET_DAMAGE: the accumulated damage record for this file - the
 * union of damage recorded against its inode in the file's snapshot and
 * all ancestor snapshot versions, since damage done to an ancestor version
 * is damage to the file seen here.
 *
 * @nr_entries	- in: capacity of @entries; out: number present. A result
 *		  exceeding the capacity reports the true count - retry
 *		  with more room.
 * @entries	- sorted by error id; the same records the errors
 *		  superblock section keeps (SbFieldErrorEntryV2):
 *		  the id, a saturating occurrence count and the times of
 *		  first and last occurrence, unpacked with
 *		  BCH_SB_ERROR_ENTRY_V2_ID/NR/FIRST/LAST
 */
#[counted]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlGetDamage {
    /* in: capacity; out: the true count, which may be more */
    pub nr_entries: u32,
    pub pad: u32,
    pub entries: [SbFieldErrorEntryV2; 0],
}

/// BCHFS_IOC_READDIR_FLAGS's @flags.
#[stable_enum(closed)]
#[mask(ReaddirFlags: u32)]
#[repr(u32)]
pub enum ReaddirFlag {
    RECURSIVE = 0,
    SUBVOLUMES_ONLY = 1,
    DAMAGED = 2,
}

/*
 * BCHFS_IOC_READDIR_FLAGS: readdir with filters, on the directory the
 * ioctl is called on.
 *
 * recursive: entries from the whole subtree, names become paths relative
 * to the fd's directory. The filters pick the iteration: damaged
 * walks the damage btree (cost proportional to recorded damage, not tree
 * size), subvolumes_only walks the subvolume tree, an unfiltered
 * recursive listing is an honest tree walk.
 *
 * damaged: only entries whose inode has recorded damage, in its
 * snapshot version or an ancestor.
 *
 * Permissions are those of readdir: the caller learns nothing beyond the
 * directory they opened.
 *
 * @flags	- ReaddirFlags
 * @pos		- opaque resume cursor: zero to start; copied back out
 *		  past the last entry returned. Iterate until @used == 0.
 * @buf_size,
 * @buf		- userspace buffer, filled with struct
 *		  IoctlReaddirEntry records. ERANGE if the next
 *		  entry is bigger than the whole buffer - a recursive
 *		  listing's paths have no limit: retry with a bigger one
 * @used	- out: bytes of @buf filled
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlReaddirFlags {
    pub pos: [u64; 2],
    pub buf: u64,
    pub buf_size: u32,
    pub flags: ReaddirFlags,
    pub used: u32,
    pub pad: u32,
}

/*
 * One entry, @reclen bytes: the fixed header, then the NUL-terminated name -
 * a relative path, under recursive - zero-padded to a multiple of 8.
 * Deliberately knows nothing about the filters that selected it: damage
 * details come from BCHFS_IOC_GET_DAMAGE on the file itself.
 */
#[unsized_vstruct(bytes = reclen)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlReaddirEntry {
    pub reclen: u32,
    pub d_type: u8,
    pub pad: [u8; 3],
    pub inum: u64,
    pub name: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlErrMsg {
    pub msg_ptr: u64,
    pub msg_len: u32,
    pub pad: u32,
}

/*
 * BCH_IOCTL_QUERY_UUID: get filesystem UUID
 *
 * Returns user visible UUID, not internal UUID (which may not ever be changed);
 * the filesystem's sysfs directory may be found under /sys/fs/bcachefs with
 * this UUID.
 */
#[repr(C)]
#[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlQueryUuid {
    pub uuid: __uuid_t,
}

/*
 * BCH_IOCTL_DISK_ADD: add a new device to an existing filesystem
 *
 * The specified device must not be open or in use. On success, the new device
 * will be an online member of the filesystem just like any other member.
 *
 * The device must first be prepared by userspace by formatting with a bcachefs
 * superblock, which is only used for passing in superblock options/parameters
 * for that device (in struct Member). The new device's superblock should
 * not claim to be a member of any existing filesystem - UUIDs on it will be
 * ignored.
 */

/*
 * BCH_IOCTL_DISK_REMOVE: permanently remove a member device from a filesystem
 *
 * Any data present on @dev will be permanently deleted, and @dev will be
 * removed from its slot in the filesystem's list of member devices. The device
 * may be either offline or offline.
 *
 * Will fail removing @dev would leave us with insufficient read write devices
 * or degraded/unavailable data, unless the approprate ForceIf flags are
 * set.
 */

/*
 * BCH_IOCTL_DISK_ONLINE: given a disk that is already a member of a filesystem
 * but is not open (e.g. because we started in degraded mode), bring it online
 *
 * all existing data on @dev will be available once the device is online,
 * exactly as if @dev was present when the filesystem was first mounted
 */

/*
 * BCH_IOCTL_DISK_OFFLINE: offline a disk, causing the kernel to close that
 * block device, without removing it from the filesystem (so it can be brought
 * back online later)
 *
 * Data present on @dev will be unavailable while @dev is offline (unless
 * replicated), but will still be intact and untouched if @dev is brought back
 * online
 *
 * Will fail (similarly to BCH_IOCTL_DISK_SET_STATE) if offlining @dev would
 * leave us with insufficient read write devices or degraded/unavailable data,
 * unless the approprate ForceIf flags are set.
 */

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDisk {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskV2 {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub err: IoctlErrMsg,
}

/*
 * BCH_IOCTL_DISK_SET_STATE: modify state of a member device of a filesystem
 *
 * @new_state		- one of the MemberState states (rw, ro, failed,
 *			  spare)
 *
 * Will refuse to change member state if we would then have insufficient devices
 * to write to, or if it would result in degraded data (when @new_state is
 * failed or spare) unless the appropriate ForceIf flags are set.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskSetState {
    pub flags: IoctlFlags,
    pub new_state: u8,
    pub pad: [u8; 3],
    pub dev: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskSetStateV2 {
    pub flags: IoctlFlags,
    pub new_state: u8,
    pub pad: [u8; 3],
    pub dev: u64,
    pub err: IoctlErrMsg,
}

#[stable_enum(open)]
#[nr]
#[repr(u32)]
pub enum DataOp {
    scrub = 0,
    rereplicate = 1,
    migrate = 2,
    rewrite_old_nodes = 3,
    drop_extra_replicas = 4,
}

/*
 * BCH_IOCTL_DATA: operations that walk and manipulate filesystem data (e.g.
 * scrub, rereplicate, migrate).
 *
 * This ioctl kicks off a job in the background, and returns a file descriptor.
 * Reading from the file descriptor returns a struct IoctlDataEvent,
 * indicating current progress, and closing the file descriptor will stop the
 * job. The file descriptor is O_CLOEXEC.
 */
nest! {
    #[derive(Clone, Copy, MaybeZeroable, Plain, TypeInfo)]*
    #[repr(C, align(8))]
    pub struct IoctlData {
        pub op: u16,
        pub start_btree: u8,
        pub end_btree: u8,
        pub flags: u32,

        pub start_pos: DiskBpos,
        pub end_pos: DiskBpos,

        #>[repr(C)]
        pub args: pub union IoctlDataArgs {
            /* each arm the union's length, so none leaves its bytes unwritten */
            #>[repr(C)]
            pub scrub: pub struct IoctlDataScrub {
                pub dev: u32,
                pub data_types: DataTypes,
                pub _pad: [u64; 7],
            },
            #>[repr(C)]
            pub migrate: pub struct IoctlDataMigrate {
                pub dev: u32,
                pub pad: u32,
                pub _pad: [u64; 7],
            },
            #>[repr(C)]
            pub __pad: pub struct IoctlDataPad {
                pub pad: [u64; 8],
            },
        },
    }
}

impl IoctlData {
    /// The scrub op's arguments.
    pub fn scrub(&self) -> IoctlDataScrub {
        read_plain(plain_bytes(&self.args)).expect("a union arm, the union's length")
    }
}

const _: () = assert!(core::mem::size_of::<IoctlQueryAccounting>() ==
                      core::mem::offset_of!(IoctlQueryAccounting, accounting));
const _: () = assert!(core::mem::size_of::<IoctlQueryAccountingV2>() ==
                      core::mem::offset_of!(IoctlQueryAccountingV2, accounting));

#[stable_enum(open)]
#[repr(u32)]
pub enum DataEvent {
    BCH_DATA_EVENT_PROGRESS = 0,
    /* XXX: add an event for reporting errors */
    BCH_DATA_EVENT_NR = 1,
}

#[stable_enum(open)]
#[repr(u32)]
pub enum DataProgressDataTypeSpecial {
    DATA_PROGRESS_DATA_TYPE_phys = 254,
    DATA_PROGRESS_DATA_TYPE_done = 255,
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDataProgress {
    pub data_type: u8,
    pub btree_id: u8,
    pub pad: [u8; 2],
    pub pos: DiskBpos,

    pub sectors_done: u64,
    pub sectors_total: u64,
    pub sectors_error_corrected: u64,
    pub sectors_error_uncorrected: u64,
}

#[stable_enum(open)]
#[repr(u32)]
pub enum IoctlDataEventRet {
    BCH_IOCTL_DATA_EVENT_RET_done = 1,
    BCH_IOCTL_DATA_EVENT_RET_device_offline = 2,
    BCH_IOCTL_DATA_EVENT_RET_error = 3,
}

nest! {
    #[derive(Clone, Copy, MaybeZeroable, TypeInfo)]*
    #[repr(C, align(8))]
    pub struct IoctlDataEvent {
        pub type_: u8,
        pub ret: u8,
        pub pad: [u8; 6],
        #>[repr(C)]
        pub payload: pub union IoctlDataEventPayload {
            pub p: IoctlDataProgress,
            pub pad2: [u64; 15],
        },
    }
}

/*
 * What scrub found, in sectors: a counter per place it's counted and what came
 * of it, each in a class by how much it matters - and bcachefs scrub exits with
 * bit 2 << class for each class it found. A scrub's progress read appends them
 * after the IoctlDataEvent, if the buffer has room: IoctlScrubCounters, entry i
 * ScrubCounter(i). Never removed or renumbered: one nothing counts stays, at 0.
 */

#[stable_enum(closed)]
#[nr]
#[repr(u8)]
pub enum ScrubClass {
    /// Repaired from a good copy
    corrected     = 0,
    /// No good copy: gone
    lost          = 1,
    /// Metadata with no good copy, kept as read: it may be wrong
    unverified    = 2,
    /// Couldn't be repaired now - a device offline, a failed read, no devices
    /// to write to: scrub again later
    unavailable   = 3,
    /// There's a good copy, but repairing failed
    repair_failed = 4,
}

#[stable_enum(open)]
#[nr]
#[arm_columns(class: value(ScrubClass))]
#[repr(u32)]
pub enum ScrubCounter {
    /// A bad replica, rewritten from a good one
    #[class(ScrubClass::corrected)]
    extent_repaired = 0,
    /// A bad replica; rewriting it from a good one failed
    #[class(ScrubClass::repair_failed)]
    extent_repair_write_failed = 1,
    /// A bad replica; the good one may be on an offline device
    #[class(ScrubClass::unavailable)]
    extent_needs_offline_dev = 2,
    /// A bad replica; the others gave read errors
    #[class(ScrubClass::unavailable)]
    extent_read_errors = 3,
    /// Every replica failed its checksum
    #[class(ScrubClass::lost)]
    extent_lost = 4,
    /// Lost before this scrub, and marked so
    #[class(ScrubClass::lost)]
    extent_previously_lost = 5,
    /// A bad block, rebuilt from the rest of its stripe
    #[class(ScrubClass::corrected)]
    stripe_block_repaired = 6,
    /// A bad block; rebuilding it needs a block on an offline device
    #[class(ScrubClass::unavailable)]
    stripe_block_needs_offline_dev = 7,
    /// A bad block; rebuilding it needs a block that failed to read
    #[class(ScrubClass::unavailable)]
    stripe_block_needs_unreadable_block = 8,
    /// A bad block; too few devices to rebuild its stripe
    #[class(ScrubClass::unavailable)]
    stripe_block_too_few_devs = 9,
    /// Too many of the stripe's blocks bad to rebuild it: their data taken out of it
    #[class(ScrubClass::lost)]
    stripe_block_unreconstructable = 10,
    /// A bad block; rebuilding its stripe failed
    #[class(ScrubClass::repair_failed)]
    stripe_block_repair_failed = 11,
    /// A bad replica, the node rewritten from a good copy
    #[class(ScrubClass::corrected)]
    btree_node_repaired = 12,
    /// A bad replica and no good copy: the node rewritten as it was read
    #[class(ScrubClass::unverified)]
    btree_node_unverified = 13,
    /// A bad replica; rewriting the node failed
    #[class(ScrubClass::repair_failed)]
    btree_node_rewrite_failed = 14,
    /// Inline data that fails its own checksum
    #[class(ScrubClass::lost)]
    inline_data_lost = 15,
}

#[counted(nr)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlScrubCounters {
    pub nr: u32,
    pub pad: u32,
    pub d: [u64; 0],
}

#[counted(r.nr_devs, tail = devs: [u8])]
#[repr(C, packed)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct ReplicasUsage {
    pub sectors: u64,
    pub r: Head<ReplicasEntryV1>,
}

/* Obsolete */
/*
 * BCH_IOCTL_FS_USAGE: query filesystem disk space usage
 *
 * Returns disk space usage broken out by data type, number of replicas, and
 * by component device
 *
 * @replica_entries_bytes - size, in bytes, allocated for replica usage entries
 *
 * On success, @replica_entries_bytes will be changed to indicate the number of
 * bytes actually used.
 *
 * Returns -ERANGE if @replica_entries_bytes was too small
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlFsUsage {
    pub capacity: u64,
    pub used: u64,
    pub online_reserved: u64,
    pub persistent_reserved: [u64; REPLICAS_MAX as usize],

    pub replica_entries_bytes: u32,
    pub pad: u32,

    pub replicas: [Head<ReplicasUsage>; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDevUsageType {
    pub buckets: u64,
    pub sectors: u64,
    pub fragmented: u64,
}

/* Obsolete */
/*
 * BCH_IOCTL_DEV_USAGE: query device disk space usage
 *
 * Returns disk space usage broken out by data type - both by buckets and
 * sectors.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDevUsage {
    pub dev: u64,
    pub flags: IoctlFlags,
    pub state: u8,
    pub pad: [u8; 7],

    pub bucket_size: u32,
    pub nr_buckets: u64,

    pub buckets_ec: u64,

    pub d: [IoctlDevUsageType; 10],
}

/* Obsolete */
#[counted(nr_data_types)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDevUsageV2 {
    pub dev: u64,
    pub flags: IoctlFlags,
    pub state: u8,
    pub nr_data_types: u8,
    pub pad: [u8; 6],

    pub bucket_size: u32,
    pub nr_buckets: u64,

    pub d: [IoctlDevUsageType; 0],
}

/*
 * BCH_IOCTL_READ_SUPER: read filesystem superblock
 *
 * Equivalent to reading the superblock directly from the block device, except
 * avoids racing with the kernel writing the superblock or having to figure out
 * which block device to read
 *
 * @sb		- buffer to read into
 * @size	- size of userspace allocated buffer
 * @dev		- device to read superblock for, if the READ_DEV flag is
 *		  specified
 *
 * Returns -ERANGE if buffer provided is too small
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlReadSuper {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub size: u64,
    pub sb: u64,
}

/*
 * BCH_IOCTL_DISK_GET_IDX: give a path to a block device, query filesystem to
 * determine if disk is a (online) member - if so, returns device's index
 *
 * Returns -ENOENT if not found
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskGetIdx {
    pub dev: u64,
}

/*
 * BCH_IOCTL_DISK_RESIZE: resize filesystem on a device
 *
 * @dev		- member to resize
 * @nbuckets	- new number of buckets
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskResize {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub nbuckets: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskResizeV2 {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub nbuckets: u64,
    pub err: IoctlErrMsg,
}

/*
 * BCH_IOCTL_DISK_RESIZE_JOURNAL: resize journal on a device
 *
 * @dev		- member to resize
 * @nbuckets	- new number of buckets
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskResizeJournal {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub nbuckets: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlDiskResizeJournalV2 {
    pub flags: IoctlFlags,
    pub pad: u32,
    pub dev: u64,
    pub nbuckets: u64,
    pub err: IoctlErrMsg,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSubvolume {
    pub flags: SubvolFlags,
    pub dirfd: u32,
    pub mode: u16,
    pub pad: [u16; 3],
    pub dst_ptr: u64,
    pub src_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSubvolumeV2 {
    pub flags: SubvolFlags,
    pub dirfd: u32,
    pub mode: u16,
    pub pad: [u16; 3],
    pub dst_ptr: u64,
    pub src_ptr: u64,
    pub err: IoctlErrMsg,
}

/// BCH_IOCTL_SUBVOLUME_CREATE's @flags.
#[stable_enum(closed)]
#[mask(SubvolFlags: u32)]
#[repr(u32)]
pub enum SubvolFlag {
    SNAPSHOT_CREATE = 0,
    SNAPSHOT_RO = 1,
}

/*
 * BCH_IOCTL_FSCK_OFFLINE: run fsck from the 'bcachefs fsck' userspace command,
 * but with the kernel's implementation of fsck:
 */
#[counted(nr_devs)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlFsckOffline {
    pub flags: u64,
    pub opts: u64, /* string */
    pub nr_devs: u64,
    /*
     * Do not re-add __counted_by() here: there's a compiler bug that causes
     * a bounds check to happen, even when it's a userspace pointer
     * (properly marked as __user)
     */
    pub devs: [u64; 0],
}

/*
 * BCH_IOCTL_FSCK_ONLINE: run fsck from the 'bcachefs fsck' userspace command,
 * but with the kernel's implementation of fsck:
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlFsckOnline {
    pub flags: u64,
    pub opts: u64, /* string */
}

/*
 * BCH_IOCTL_QUERY_ACCOUNTING: query filesystem disk accounting
 *
 * Returns disk space usage broken out by data type, number of replicas, and
 * by component device
 *
 * @replica_entries_bytes - size, in bytes, allocated for replica usage entries
 *
 * On success, @replica_entries_bytes will be changed to indicate the number of
 * bytes actually used.
 *
 * Returns -ERANGE if @replica_entries_bytes was too small
 */
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlQueryAccounting {
    pub capacity: u64,
    pub used: u64,
    pub online_reserved: u64,

    pub accounting_u64s: u32, /* input parameter */
    pub accounting_types_mask: DiskAccountingTypes, /* input parameter */

    /* C's typed keys after - an accounting value's header, sized, its counters
     * after - read and written as bytes */
    pub accounting: [u64; 0],
}

pub const QUERY_ACCOUNTING_FREE_NR: u32 = 8;

/*
 * BCH_IOCTL_QUERY_ACCOUNTING_v2: as v1, plus free space by replica count
 *
 * Free space is a vector, not a scalar: raw sectors free says nothing about
 * whether n copies can go on n distinct devices, so a filesystem can report
 * room and then refuse the write. @free[n - 1] is what we would grant at n
 * replicas - the cumulative figure, so free[0] is the whole of the free space
 * and the numbers are non-increasing.
 *
 * @free_now is the same vector counting only space the allocator can hand out
 * without waiting: @free includes fragmentation copygc hasn't compacted yet, so
 * a write against the difference blocks on copygc rather than failing. The gap
 * is the allocator's backlog, and it's what distinguishes a filesystem that is
 * slow right now from one that is full.
 *
 * Both are sized 8 rather than REPLICAS_MAX deliberately: sizeof(this
 * struct) is encoded in the ioctl number, so sizing it by a constant that could
 * grow would silently change the command and -ENOTTY every existing binary.
 * Entries from REPLICAS_MAX up are zero.
 */
#[repr(C)]
#[derive(Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlQueryAccountingV2 {
    pub capacity: u64,
    pub used: u64,
    pub online_reserved: u64,
    pub free: [u64; QUERY_ACCOUNTING_FREE_NR as usize],
    pub free_now: [u64; QUERY_ACCOUNTING_FREE_NR as usize],

    pub accounting_u64s: u32, /* input parameter */
    pub accounting_types_mask: DiskAccountingTypes, /* input parameter */

    /* C's typed keys after - an accounting value's header, sized, its counters
     * after - read and written as bytes */
    pub accounting: [u64; 0],
}

/// BCH_IOCTL_QUERY_COUNTERS's @flags.
#[stable_enum(closed)]
#[mask(QueryCountersFlags: u16)]
#[repr(u16)]
pub enum QueryCountersFlag {
    MOUNT = 0,
}

#[counted(nr)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlQueryCounters {
    pub nr: u16,
    pub flags: QueryCountersFlags,
    pub pad: u32,
    pub d: [u64; 0],
}

#[unsized_vstruct(bytes = reclen)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSubvolDirent {
    pub reclen: u32,
    pub subvolid: u32,
    pub flags: u32,
    pub snapshot_parent: u32,
    pub otime_sec: u64,
    pub otime_nsec: u32,
    pub pad: u32,
    pub path: [c_char; 0],
}

/*
 * BCH_IOCTL_SUBVOLUME_LIST: list child subvolumes of a given parent,
 * readdir style.
 *
 * Parent subvolume is determined from the directory fd used for the ioctl.
 *
 * @pos		- in/out: cursor (child subvolid); 0 to start
 * @buf_size	- size of buffer in bytes
 * @buf		- pointer to userspace buffer for entries
 * @used	- out: bytes written to buffer
 *
 * Each entry in the buffer is a struct IoctlSubvolDirent with a
 * variable-length NUL-terminated path (relative to the parent subvolume
 * root), padded to 8-byte alignment.
 *
 * Returns 0 on success (used == 0 means no more entries); -ERANGE if the
 * next entry is bigger than the whole buffer - a path has no limit: retry
 * with a bigger one.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSubvolReaddir {
    pub pos: u32,
    pub buf_size: u32,
    pub buf: u64,
    pub used: u32,
    pub pad: u32,
}

/*
 * BCH_IOCTL_SUBVOLUME_TO_PATH: resolve a subvolume ID to its filesystem path,
 * relative to the filesystem root.
 *
 * The directory fd only selects the filesystem: the path returned does not
 * depend on which directory the fd names, and is not relative to it.
 *
 * @subvolid	- subvolume ID to resolve
 * @buf_size	- size of userspace buffer in bytes
 * @buf		- pointer to userspace buffer for NUL-terminated path
 *
 * Returns 0 on success, -ENOENT if the subvolume doesn't exist or isn't
 * reachable from the fd, -ERANGE if the buffer is too small.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSubvolToPath {
    pub subvolid: u32,
    pub buf_size: u32,
    pub buf: u64,
}

/*
 * BCH_IOCTL_SNAPSHOT_TREE: return the full snapshot tree (interior + leaf
 * nodes) with per-node disk accounting.
 *
 * @tree_id	- snapshot tree to query; 0 = infer from fd's subvolume
 * @master_subvol - out: master subvolume of this tree
 * @root_snapshot - out: root snapshot ID
 * @nr		- in: capacity of nodes[]; out: entries returned
 * @total	- out: total nodes in tree
 *
 * Returns -ERANGE if nr < total (nr and total are still written back)
 */
/*
 * FROZEN. The ioctl number encodes sizeof(the header), not of the array
 * element, so growing this struct is invisible to the ioctl machinery and
 * silently overruns the buffer of any userspace built against the older
 * layout. It happened once (nr_keys/key_bytes, reverted); don't do it again -
 * add fields to IoctlSnapshotNodeV2, which is size-negotiated.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSnapshotNode {
    pub id: u32, /* snapshot ID */
    pub parent: u32, /* parent snapshot ID, 0 for root */
    pub children: [u32; 2],
    pub subvol: u32, /* subvolume ID, 0 for interior */
    pub flags: u32,
    pub pad: [u32; 2],
    /* BCH_DISK_ACCOUNTING_snapshot, summed over the snapshot btrees: */
    pub sectors: u64, /* external (on-disk data) sectors */
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSnapshotTreeQuery {
    pub tree_id: u32, /* in: 0 = infer from fd's subvol */
    pub master_subvol: u32, /* out */
    pub root_snapshot: u32, /* out */
    pub nr: u32, /* in: capacity; out: returned */
    pub total: u32, /* out: total nodes */
    pub pad: u32,
    pub nodes: [IoctlSnapshotNode; 0],
}

/*
 * v2: same query, but the header states the array element size, so either
 * side can grow IoctlSnapshotNodeV2 without breaking the other.
 * The kernel writes min(node_size, its own sizeof) bytes per entry and
 * strides by that same min, so a shorter node from either direction truncates
 * instead of overrunning - and a reader steps by min(the node_size it sent,
 * the one returned). New fields go on the end, and both sides read node_size
 * to know what's present.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSnapshotNodeV2 {
    pub id: u32, /* snapshot ID */
    pub parent: u32, /* parent snapshot ID, 0 for root */
    pub children: [u32; 2],
    pub subvol: u32, /* subvolume ID, 0 for interior */
    pub flags: u32,
    pub pad: [u32; 2],
    /* BCH_DISK_ACCOUNTING_snapshot, summed over the snapshot btrees: */
    pub sectors: u64, /* external (on-disk data) sectors */
    pub nr_keys: u64,
    pub key_bytes: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlSnapshotTreeQueryV2 {
    pub tree_id: u32, /* in: 0 = infer from fd's subvol */
    pub master_subvol: u32, /* out */
    pub root_snapshot: u32, /* out */
    pub nr: u32, /* in: capacity; out: returned */
    pub total: u32, /* out: total nodes */
    pub node_size: u32, /* in: caller's sizeof; out: ours */
    pub nodes: [IoctlSnapshotNodeV2; 0],
}

/*
 * What a progress indicator is counting: this is uapi because
 * BCH_IOCTL_RECOVERY_STATUS reports it, and a string wouldn't survive the trip.
 */
#[stable_enum(open)]
#[repr(u32)]
pub enum ProgressUnit {
    nodes = 0,
    keys = 1,
}

/*
 * A set of enum bch_recovery_pass ids - the in-memory pass ids, not the stable
 * ids the superblock stores. Bit n of v[0] is pass n, bit n of v[1] is pass
 * 64 + n.
 *
 * 128 bits because 64 is not far off: there are 50 passes today. The kernel's
 * own masks are still u64s, so v[1] reads as zero until those widen - which is
 * the point of having the room here now, so that widening isn't an ABI break.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct RecoveryPassMask {
    pub v: [u64; 2],
}

impl From<RecoveryPasses> for RecoveryPassMask {
    fn from(p: RecoveryPasses) -> Self {
        Self { v: [p.into_bits(), 0] }
    }
}

impl RecoveryPassMask {
    pub fn has(&self, pass: RecoveryPass) -> bool {
        self.v.view_bits::<Lsb0>().get(pass as usize).is_some_and(|b| *b)
    }

    pub fn len(&self) -> u32 {
        self.v.view_bits::<Lsb0>().count_ones() as u32
    }
}

/*
 * BCH_IOCTL_RECOVERY_STATUS: what recovery is doing, so a caller can draw a
 * progress display instead of scraping log lines.
 *
 * Only implemented on the status fd (the "status_fd" fsconfig parameter), which
 * is the only handle anyone has on a filesystem that hasn't finished mounting.
 * There's no wakeup for this: poll() on the status fd means "text to read", not
 * "progress moved", so callers poll on a timer.
 *
 * All the @passes_* masks but @passes_scheduled_sb are read under the lock
 * recovery updates them with, so those are mutually consistent with each other
 * and with @pass. @passes_remaining excludes @pass, so the passes this run will
 * have touched is
 *
 *	passes_complete | passes_remaining | {pass}
 *
 * and that denominator grows if a pass reschedules an earlier one: a bar drawn
 * from it can go backwards, which is the truth.
 *
 * @seen and @total ride along outside that lock, so a caller can see one pass's
 * count next to the next pass's id. It's a progress bar. @total is zero when
 * the running pass has no estimate of its own size - draw an indeterminate
 * spinner rather than an empty bar.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlRecoveryStatus {
    pub passes_scheduled_sb: RecoveryPassMask,
    pub passes_scheduled_ephemeral: RecoveryPassMask,
    pub passes_complete: RecoveryPassMask,
    pub passes_remaining: RecoveryPassMask,

    pub pass: u32, /* enum bch_recovery_pass, 0 = idle */
    pub units: ProgressUnit,
    pub seen: u64,
    pub total: u64,
}

/// BCHFS_IOC_PREAD_RAW's @flags.
#[stable_enum(closed)]
#[mask(PreadRawFlags: u32)]
#[repr(u32)]
pub enum PreadRawFlag {
    NO_POISON_CHECK = 0,
}

/// The kinds of error a read had: BCHFS_IOC_PREAD_RAW's @errors, and what a
/// read's error report says.
#[stable_enum(closed)]
#[mask(ReadErr: u32)]
#[repr(u32)]
pub enum ReadErrFlag {
    CHECKSUM = 0,
    IO = 1,
    DECOMPRESSION = 2,
    EC_RECONSTRUCT = 3,
}

/*
 * BCHFS_IOC_PREAD_RAW: O_DIRECT read with extended error reporting.
 *
 * Like pread(), but with flags to control error handling and detailed
 * error reporting via the errors bitmask and embedded err_msg.
 *
 * With no flags set, behaves like a normal O_DIRECT read but with
 * better error information.  PreadRawFlags::NO_POISON_CHECK bypasses
 * extent poisoning so corrupted data can be recovered.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlPreadRaw {
    pub offset: u64,
    pub len: u64,
    pub buf: u64, /* userspace data buffer */
    pub flags: PreadRawFlags, /* input */
    pub errors: ReadErr, /* output */
    pub err: IoctlErrMsg,
}

/*
 * BCHFS_IOC_UNPOISON: clear the poison flag on extents in a file range.
 *
 * After a checksum error, extents are marked poisoned so subsequent reads
 * return errors without re-reading from disk.  This ioctl clears the
 * poison flag, allowing the data to be read again normally.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlUnpoison {
    pub offset: u64,
    pub len: u64,
    pub flags: u32, /* reserved, must be 0 */
    pub pad: u32,
}

/// BCH_IOCTL_QUERY_BTREE_KEYS's @flags.
#[stable_enum(closed)]
#[mask(QueryBtreeKeysFlags: u32)]
#[repr(u32)]
pub enum QueryBtreeKeysFlag {
    SLOTS = 0,
    PREV = 1,
    ALL_SNAPSHOTS = 2,
    NOFILTER_WHITEOUTS = 3,
}

/*
 * BCH_IOCTL_QUERY_BTREE_KEYS: read keys from a btree, range query
 *
 * Stateless: the cursor lives in userspace and each call is self-contained,
 * so concurrent callers don't interact and an aborted caller leaves nothing
 * behind. Modeled on BTRFS_IOC_TREE_SEARCH / FS_IOC_GETFSMAP.
 *
 * The buffer is filled with bkeys (struct bkey_i: unpacked key header
 * followed by the value), densely packed; step to the next with bkey_bytes()
 * (k->u64s * 8). This is the unpacked in-memory format - the same format the
 * update ioctls and libbcachefs speak, not the packed on-disk one.
 *
 * Flags:
 *
 * slots: iterate positions instead of keys - a KEY_TYPE_deleted key is
 * synthesized for every position without one. On extents btrees a single
 * synthesized key covers each hole. This is how you see holes; mind that a
 * wide range in slots mode returns a key per position.
 *
 * prev: iterate backwards, from @start down to @end.
 *
 * all_snapshots: return keys from all snapshots, rather than filtering to
 * the snapshot in @start. Snapshot-filtered iteration (i.e. without this
 * flag, on a snapshots btree) has preconditions, -EINVAL otherwise:
 * @start.snapshot must be nonzero (there's no snapshot to filter against),
 * @end must not be POS_MAX (whiteout filtering peeks ahead of the end pos),
 * and with prev the range must be within a single inode. Interior node
 * levels (@level > 0) always iterate all snapshots.
 *
 * @btree	- btree id
 * @level	- btree level to read keys from (0 = leaves)
 * @flags	- QueryBtreeKeysFlags
 * @done	- out: nonzero once iteration has reached the end of the range
 * @start	- in/out: cursor; on return, where the next call should
 *		  resume (only meaningful while @done is unset)
 * @end		- inclusive bound: upper, or lower with prev
 * @buf		- pointer to userspace buffer for keys
 * @buf_size	- size of buffer in bytes
 * @used	- out: bytes written to buffer
 *
 * To iterate: repeat the call, keeping @start from the previous call, until
 * @done is set. The kernel bounds how much it returns per call, so @used may
 * be well short of @buf_size while more keys remain.
 *
 * Returns -ERANGE if @buf_size is too small to hold even one key.
 */
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct IoctlQueryBtreeKeys {
    pub btree: u32,
    pub level: u32,
    pub flags: QueryBtreeKeysFlags,
    pub done: u32,
    pub start: DiskBpos,
    pub end: DiskBpos,
    pub buf: u64,
    pub buf_size: u32,
    pub used: u32,
}
