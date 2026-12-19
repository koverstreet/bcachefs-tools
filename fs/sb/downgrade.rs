// SPDX-License-Identifier: GPL-2.0

//! The superblock's downgrade section: for each version a downgrade goes back
//! past, the recovery passes to run and the errors to fix silently.
//!
//! It's written by the version that knows what downgrading from it costs, for
//! an older one to read - sb_set_downgrade(), when an older version
//! mounts a newer filesystem.

use crate::btree::bkey::ValidateFlags;
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, MetadataVersion, Sb, SbFieldExt};
use crate::fs::{Fs, FsFlag, SbLockGuard};
use crate::init::{dev::DiskSb, passes::{self, RecoveryPasses, RecoveryPassStables}};
use crate::sb::downgrade_format::{SbFieldDowngrade, SbFieldDowngradeEntry};
use crate::sb::errors::{prt_error_ids, SbErrorId};
use crate::sb::errors_format::SbErrorIds;
use crate::sb::io::{SbFieldOps, SbResize};
use crate::util::alloc::{AllocError, Vec};
use crate::util::vstructs::{ArmRef, Head, Unsized, Unvalidated, Validated};
use crate::util::Printbuf;
use crate::{prt, sb_err_on};
use zerocopy::byteorder::little_endian as le;

type Section = SbFieldDowngrade<Validated>;

const SECTION_HEAD: usize = size_of::<Head<Section>>();

impl SbFieldOps for Section {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldDowngrade<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        let sb_major = sb.version.get().major();
        for e in f.start.iter() {
            let major = e.version.get().major();
            sb_err_on!(err, major != sb_major, invalid_sb_downgrade,
                       "downgrade entry with mismatched major version ({major} != {sb_major})")?;
        }
        Ok(())
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldDowngrade<Unvalidated>) {
        if out.nr_tabstops() <= 1 {
            out.tabstop_push(16);
        }

        for e in f.start.iter() {
            prt!(out, "version:\t{}\n", e.version.get());

            prt!(out, "recovery passes:\t{}\n", e.recovery_passes);

            write!(out, "errors:\t");
            prt_error_ids(out, e.errors.iter().map(|id| SbErrorId(id.get().into())));
            out.newline();
        }
    }

    fn entries_end(b: &[u8]) -> Option<usize> {
        Some(SECTION_HEAD + SbFieldDowngrade::<Unvalidated>::arm_ref(b)?.start.entries_len())
    }

    /// downgrade_entries(): what this version knows. As C, failing leaves
    /// the section as it was: the write goes on.
    fn from_cpu(fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        // have_stripes() reads the btree roots
        if !fs.flags.get(FsFlag::btree_running) {
            return Ok(());
        }

        let Ok(table) = downgrade_entries(sb.sb().version.get().major(), fs.sb.version_incompat.get(),
                                          fs.have_stripes()) else {
            return Ok(());
        };

        let entries_bytes: usize = table.iter().map(DowngradeEntry::bytes).sum();
        let bytes = (SECTION_HEAD + entries_bytes).next_multiple_of(size_of::<u64>());

        // Larger than ours, it's a newer version's: what downgrading from
        // that version costs, which only it knows and an older version reads
        // when it's downgraded to. Rewriting it from our smaller table would
        // lose the entries for the versions past ours - so a table of ours
        // that shrank isn't written either, until a new major empties it.
        if sb.field::<Section>().is_some_and(|d| d.as_bytes().len() > bytes) {
            return Ok(());
        }

        let mut sb = fs.sb_resize(sb);
        let Some(d) = sb.field_resize::<Section>((bytes / size_of::<u64>()) as u32) else {
            let _ = fs.err(Errcode::ENOSPC_sb_downgrade);
            return Ok(());
        };
        d.start.rewrite(|w| table.iter().try_for_each(|e| w.push_counted(&e.head, &e.errors)))
            .expect("a downgrade section sized for its entries");
        Ok(())
    }
}

// ── The upgrade and downgrade tables ─────────────────────────────────────────

/// What upgrading to - or downgrading from - @version needs: recovery passes
/// to run, and errors they'll find that are to be fixed silently.
pub struct UpDown {
    pub version:  MetadataVersion,
    /// Every fsck pass, as well as @passes.
    pub all_fsck: bool,
    pub passes:   RecoveryPasses,
    pub errors:   &'static [SbErrorId],
    pub why:      &'static [&'static str],
}

/// `/// why` `version => [passes] (+ all_fsck), [errors];`
macro_rules! table {
    ($( $(#[doc = $why:literal])* $ver:ident => [$($pass:ident),*] $(+ $all:ident)?, [$($err:ident),*]; )*) => {
        &[$(UpDown {
            version:  MetadataVersion::$ver,
            all_fsck: false $(|| table!(@$all))?,
            passes:   RecoveryPasses::empty()$(.union(RecoveryPasses::$pass))*,
            errors:   &[$(SbErrorId::$err),*],
            why:      &[$($why),*],
        }),*]
    };
    (@all_fsck) => { true };
}

pub const TABLES: &[(&str, &[UpDown])] = &[
    ("Upgrading to",                      UPGRADE),
    ("Upgrading to, with stripes",        UPGRADE_STRIPES),
    ("Allowing incompatible features of", UPGRADE_INCOMPAT),
    ("Downgrading from",                  DOWNGRADE),
    ("Downgrading from, with stripes",    DOWNGRADE_STRIPES),
];

const UPGRADE: &[UpDown] = table! {
    /// Subvolume roots get bi_subvol, subvolumes their master/snapshot flags
    snapshot_2                  => [] + all_fsck, [subvol_root_wrong_bi_subvol, subvol_not_master_and_not_snapshot];
    /// Pre-1.0 format: the backpointers btree is built from the extents
    backpointers                => [] + all_fsck, [];
    /// Pre-1.0 format: a full fsck, over the new inode encoding
    inode_v3                    => [] + all_fsck, [];
    /// Pre-1.0 format: a full fsck, over the new extent type
    unwritten_extents           => [] + all_fsck, [];
    /// The bucket_gens btree is built from the alloc keys
    bucket_gens                 => [bucket_gens_init] + all_fsck, [];
    /// Pre-1.0 format: the LRUs are rebuilt
    lru_v2                      => [] + all_fsck, [];
    /// Pre-1.0 format: the fragmentation LRU is built
    fragmentation_lru           => [] + all_fsck, [];
    /// Pre-1.0 format: alloc keys' backpointers move to the backpointers btree
    no_bps_in_alloc_keys        => [] + all_fsck, [];
    /// Pre-1.0 format: the snapshot_trees btree is built
    snapshot_trees              => [] + all_fsck, [];
    /// Snapshot nodes get their depth and skiplist fields
    snapshot_skiplists          => [check_snapshots], [snapshot_bad_depth, snapshot_bad_skiplist];
    /// Unlinked inodes go on the deleted_inodes list
    deleted_inodes              => [check_inodes], [unlinked_inode_not_on_deleted_list];
    /// Reconcile scans for the work to queue
    rebalance_work              => [set_fs_needs_reconcile], [];
    /// Subvolumes get fs_path_parent, from their dirents
    subvolume_fs_parent         => [check_dirents], [subvol_fs_path_parent_wrong];
    /// The subvolume_children btree is built
    btree_subvolume_children    => [check_subvols], [subvol_children_not_set];
    /// Each member's btree-allocated bitmap is marked
    mi_btree_bitmap             => [check_allocations], [btree_bitmap_not_marked];
    /// Usage moves to the accounting btree: rebuilt from the keys
    disk_accounting_v2          => [check_allocations],
        [bkey_version_in_future, dev_usage_buckets_wrong, dev_usage_sectors_wrong,
         dev_usage_fragmented_wrong, accounting_mismatch];
    /// Accounting keys are rewritten in the validated encoding
    disk_accounting_v3          => [check_allocations],
        [bkey_version_in_future, dev_usage_buckets_wrong, dev_usage_sectors_wrong,
         dev_usage_fragmented_wrong, accounting_mismatch, accounting_key_replicas_nr_devs_0,
         accounting_key_replicas_nr_required_bad, accounting_key_replicas_devs_unsorted,
         accounting_key_junk_at_end];
    /// Per-inode accounting is added
    disk_accounting_inum        => [check_allocations], [accounting_mismatch];
    /// Reconcile work accounting, which older versions miscounted, is recomputed
    rebalance_work_acct_fix     => [check_allocations], [accounting_mismatch];
    /// Inode versions with descendants get has_child_snapshot
    inode_has_child_snapshots   => [check_inodes], [inode_has_child_snapshots_wrong];
    /// Backpointers are rewritten with the bucket's gen
    backpointer_bucket_gen      => [check_extents_to_backpointers],
        [backpointer_to_missing_ptr, ptr_to_missing_backpointer];
    /// Accounting keys are rewritten with the endianness fix
    disk_accounting_big_endian  => [check_allocations],
        [accounting_mismatch, accounting_key_replicas_nr_devs_0, accounting_key_junk_at_end];
    /// Cached pointers get backpointers
    cached_backpointers         => [check_extents_to_backpointers], [ptr_to_missing_backpointer];
    /// Stripes' blocks get backpointers
    stripe_backpointers         => [check_extents_to_backpointers], [ptr_to_missing_backpointer];
    /// Directories above a casefolded one get has_case_insensitive
    inode_has_case_insensitive  => [check_inodes],
        [inode_has_case_insensitive_not_set, inode_parent_has_case_insensitive_not_set];
    /// Per-btree-node accounting is added
    btree_node_accounting       => [check_allocations], [accounting_mismatch];
    /// Reconcile's work btrees are built, and extents get their io options
    reconcile                   => [check_reconcile_work], [accounting_mismatch, extent_io_opts_not_set];
    /// Alloc keys get their stripe index
    bucket_stripe_index         => [check_alloc_info, check_alloc_to_lru_refs],
        [alloc_key_stripe_refcount_wrong, stripe_to_missing_bucket_ref];
    /// The need_discard btree is rebuilt, keyed by journal seq
    need_discard_by_journal_seq => [check_alloc_info],
        [need_discard_freespace_key_bad, need_discard_key_wrong,
         need_discard_freespace_key_to_invalid_dev_bucket];
    /// The fragmentation LRU is rebuilt per device; inodes get the
    /// has_inode_opts and ACL flags; snapshots and subvolumes their state fields
    per_dev_fragmentation_lru   => [check_allocations, check_lrus, check_alloc_to_lru_refs, check_inodes,
                                    check_xattrs, check_snapshots, check_subvols, delete_dead_snapshots],
        [accounting_mismatch, lru_entry_bad, alloc_key_to_missing_lru_entry,
         inode_has_inode_opts_flag_wrong, inode_has_access_acl_flag_wrong,
         inode_has_default_acl_flag_wrong, snapshot_state_bad, subvol_state_bad];
};

/// What only a filesystem with stripes needs, on top of the version's row.
const UPGRADE_STRIPES: &[UpDown] = table! {
    /// Alloc keys count stripe sectors apart from dirty sectors
    bucket_stripe_sectors  => [check_allocations], [alloc_key_dirty_sectors_wrong, alloc_key_stripe_sectors_wrong];
    /// Stripe backpointers, and their reconcile phys entries, move to keys
    /// carrying the stripe index - stripes sharing a block in reuse each get
    /// their own; the stripe LRU splits into copygc's and reuse's
    inline_data_csum       => [check_backpointers_to_extents, check_extents_to_backpointers, check_reconcile_work,
                               check_lrus, check_alloc_to_lru_refs],
        [backpointer_to_missing_ptr, ptr_to_missing_backpointer, reconcile_work_phys_incorrectly_set,
         lru_entry_bad, alloc_key_to_missing_lru_entry];
};

/// For an incompatible upgrade: one past what version_incompat_allowed was.
const UPGRADE_INCOMPAT: &[UpDown] = table! {
    /// Extents get reconcile's io options, which older versions can't read
    reconcile => [check_reconcile_work], [extent_io_opts_not_set];
};

const DOWNGRADE: &[UpDown] = table! {
    /// Nothing, but with stripes: its row there
    bucket_stripe_sectors       => [], [];
    /// Older versions keep usage in the superblock: rebuilt there
    disk_accounting_v2          => [check_allocations],
        [dev_usage_buckets_wrong, dev_usage_sectors_wrong, dev_usage_fragmented_wrong,
         fs_usage_hidden_wrong, fs_usage_btree_wrong, fs_usage_data_wrong, fs_usage_cached_wrong,
         fs_usage_reserved_wrong, fs_usage_nr_inodes_wrong, fs_usage_persistent_reserved_wrong,
         fs_usage_replicas_wrong, bkey_version_in_future];
    /// Accounting keys are rebuilt in the older encoding
    disk_accounting_v3          => [check_allocations],
        [dev_usage_buckets_wrong, dev_usage_sectors_wrong, dev_usage_fragmented_wrong,
         fs_usage_hidden_wrong, fs_usage_btree_wrong, fs_usage_data_wrong, fs_usage_cached_wrong,
         fs_usage_reserved_wrong, fs_usage_nr_inodes_wrong, fs_usage_persistent_reserved_wrong,
         fs_usage_replicas_wrong, accounting_replicas_not_marked, bkey_version_in_future];
    /// Older versions count reconcile work the old way
    rebalance_work_acct_fix     => [check_allocations],
        [accounting_mismatch, accounting_key_replicas_nr_devs_0, accounting_key_junk_at_end];
    /// Older versions' backpointer keys don't carry the bucket's gen
    backpointer_bucket_gen      => [check_extents_to_backpointers],
        [backpointer_bucket_offset_wrong, backpointer_to_missing_ptr, ptr_to_missing_backpointer];
    /// Accounting keys are rebuilt in the older encoding
    disk_accounting_big_endian  => [check_allocations],
        [accounting_mismatch, accounting_key_replicas_nr_devs_0, accounting_key_junk_at_end];
    /// Older versions have no per-btree-node accounting
    btree_node_accounting       => [check_allocations], [accounting_mismatch, accounting_key_nr_counters_wrong];
    /// Older versions' alloc keys have no stripe index
    bucket_stripe_index         => [check_alloc_info, check_alloc_to_lru_refs], [];
    /// Older versions key need_discard by bucket
    need_discard_by_journal_seq => [check_alloc_info],
        [need_discard_freespace_key_bad, need_discard_key_wrong,
         need_discard_freespace_key_to_invalid_dev_bucket];
    /// Older versions have one fragmentation LRU
    per_dev_fragmentation_lru   => [check_allocations, check_lrus, check_alloc_to_lru_refs],
        [lru_entry_bad, alloc_key_to_missing_lru_entry, accounting_mismatch];
    /// Nothing, but with stripes: its row there
    inline_data_csum            => [], [];
    /// Nothing: version_incompat keeps older versions off a filesystem with
    /// large buckets
    large_buckets               => [], [];
};

/// UPGRADE_STRIPES', for a downgrade: added to the version's DOWNGRADE row,
/// which it needs - an empty one, if that's all.
const DOWNGRADE_STRIPES: &[UpDown] = table! {
    /// Older versions count stripe sectors as dirty sectors
    bucket_stripe_sectors  => [check_allocations], [alloc_key_dirty_sectors_wrong];
    /// Older versions reject the keys with a stripe index, and have one stripe
    /// LRU: they delete the reuse LRU's entries, an id they don't know
    inline_data_csum       => [check_backpointers_to_extents, check_extents_to_backpointers, check_reconcile_work,
                               check_lrus, check_alloc_to_lru_refs],
        [backpointer_to_missing_ptr, ptr_to_missing_backpointer, reconcile_work_phys_incorrectly_set,
         bkey_snapshot_nonzero, lru_entry_bad, alloc_key_to_missing_lru_entry];
};

// ── Applying them ────────────────────────────────────────────────────────────

/// Every superblock has one from mount on.
pub(crate) fn ext(sb: &mut DiskSb) -> &mut SbFieldExt<Validated> {
    sb.field_mut::<SbFieldExt>().expect("an ext section")
}

/// Upgrading from @old to @new: what each version past @old, up to @new,
/// needs, into the ext section's recovery_passes_required and errors_silent.
fn set_upgrade(sb: &mut DiskSb, table: &[UpDown], old: MetadataVersion, new: MetadataVersion) {
    let ext = ext(sb);
    for i in table.iter().filter(|i| old < i.version && i.version <= new) {
        let fsck = if i.all_fsck { passes::fsck_passes() } else { RecoveryPasses::empty() };
        ext.recovery_passes_required |= (i.passes | fsck).stable();
        for &e in i.errors {
            ext.errors_silent |= e;
        }
    }
}

/// set_upgrade(), by the table for upgrades.
pub(crate) fn sb_set_upgrade(sb: &mut DiskSb, old: MetadataVersion, new: MetadataVersion) {
    set_upgrade(sb, UPGRADE, old, new)
}

/// set_upgrade(), by the table for allowing incompatible features.
pub(crate) fn set_upgrade_incompat(sb: &mut DiskSb, old: MetadataVersion, new: MetadataVersion) {
    set_upgrade(sb, UPGRADE_INCOMPAT, old, new)
}

impl Fs {
    /// Whether there's a stripes btree: a root read, not a fake one.
    fn have_stripes(&self) -> bool {
        // None, or the root: a failed read is the root's error, not its node
        self.btree_id_root(Btree::stripes.0).is_some_and(|b| !b.is_fake())
    }

    /// What an upgrade needs on a filesystem with stripes: UPGRADE_STRIPES'.
    pub fn sb_set_upgrade_extra(&self) {
        let mut sb = self.sb_lock();
        let new = self.sb.version.get();
        let old = self.sb.version_upgrade_complete.get();
        if !UPGRADE_STRIPES.iter().any(|i| old < i.version && i.version <= new) || !self.have_stripes() {
            return;
        }

        set_upgrade(&mut sb, UPGRADE_STRIPES, old, new);
        self.write_super(&mut sb);
    }
}

/// Downgrading from minor version @old_minor to @new_minor: what the section
/// says each minor version past @new_minor, up to @old_minor, needs - into
/// the ext section, and errors_silent in memory, which recovery reads.
pub(crate) fn sb_set_downgrade(sb: &mut SbLockGuard<'_>, new_minor: u32, old_minor: u32) {
    let (handle, cpu) = sb.parts();
    let Some(d) = handle.field::<Section>() else { return };

    let mut passes = RecoveryPassStables::empty();
    let mut silent = SbErrorIds::empty();
    for e in d.start.iter() {
        let minor = e.version.get().minor();
        if !(new_minor < minor && minor <= old_minor) {
            continue;
        }

        passes |= e.recovery_passes;
        // an id past the set's bits is none this version can silence
        for id in e.errors.iter().filter_map(|id| SbErrorIds::try_of(SbErrorId(id.get().into()))) {
            silent |= id;
        }
    }
    *cpu.errors_silent.place() |= silent;

    let ext = ext(sb);
    ext.recovery_passes_required |= passes;
    ext.errors_silent |= silent;
}

// A DOWNGRADE_STRIPES row is written into its version's DOWNGRADE entry: one
// without a DOWNGRADE row would never be written.
const _: () = {
    let mut i = 0;
    while i < DOWNGRADE_STRIPES.len() {
        let mut j = 0;
        while j < DOWNGRADE.len() && DOWNGRADE[j].version.0 != DOWNGRADE_STRIPES[i].version.0 {
            j += 1;
        }
        assert!(j < DOWNGRADE.len(), "a DOWNGRADE_STRIPES row needs a DOWNGRADE row");
        i += 1;
    }
};

/// A downgrade section entry: its head, and the errors it counts.
struct DowngradeEntry {
    head:   Head<SbFieldDowngradeEntry>,
    errors: Vec<le::U16>,
}

impl DowngradeEntry {
    /// What it takes in the section.
    fn bytes(&self) -> usize {
        <SbFieldDowngradeEntry as Unsized>::TAIL + size_of_val(&self.errors[..])
    }
}

/// The downgrade section's entries, from the downgrade table: for each
/// version of @major from @version_incompat on, what downgrading past it
/// needs - those that need nothing left out.
fn downgrade_entries(major: u32, version_incompat: MetadataVersion, have_stripes: bool)
        -> Result<Vec<DowngradeEntry>, AllocError> {
    let mut table = Vec::new();
    for src in DOWNGRADE.iter().filter(|s| s.version.major() == major && s.version >= version_incompat) {
        let stripes = DOWNGRADE_STRIPES.iter().find(|s| have_stripes && s.version == src.version);
        let passes = (src.passes | stripes.map_or(RecoveryPasses::empty(), |s| s.passes)).stable();
        let errors: Vec<_> = Vec::try_from_iter(src.errors.iter()
            .chain(stripes.into_iter().flat_map(|s| s.errors))
            .map(|e| le::U16::new(e.0 as u16)))?;
        if passes.is_empty() && errors.is_empty() {
            continue;
        }

        let mut head = Head::<SbFieldDowngradeEntry>::default();
        head.version.set(src.version);
        head.recovery_passes = passes;
        head.nr_errors = le::U16::new(errors.len() as u16);
        table.push(DowngradeEntry { head, errors })?;
    }
    Ok(table)
}

