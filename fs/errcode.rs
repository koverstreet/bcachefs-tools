//! bcachefs error codes.
//!
//! The errcodes extend the errnos: BCH_ERRCODES() numbers bcachefs's own from
//! Errcode::START (2048) up, each with a parent - an errno, another errcode, or
//! none. A code is thus a chain: ENOENT_inode -> ENOENT, and
//! transaction_restart_relock -> transaction_restart. matches(class) asks
//! whether @class is on the chain, errno() is its root: what the VFS and
//! userspace see.
//!
//! An errcode's name is Errcode's; PARENTS, generated from BCH_ERRCODES(),
//! holds each one's parent. Parents are written as an errno or an errcode,
//! and `class` resolves both to numbers - the errnos c::'s, in both builds.
//! An errno's name is util/errno.rs's: "ENOENT".
//!
//! A number with no entry has no parent and stands for itself. That includes
//! codes past Errcode::MAX: the tools and the DKMS module are versioned
//! separately, and mount.bcachefs acts on the errcode a syscall returned, so a
//! newer module can return one this build doesn't know.
//!
//! Don't reuse an error code unless it literally means the exact same thing:
//! callers match on them, and a code that means two things makes one of them
//! act on the other's error.

use crate::data_structures::dst_room::NoRoom;
use crate::os::bio::BlkStatus;
use crate::util::alloc::{init_map_err, AllocError, KVmalloc};
use crate::util::errno::Errno;
use crate::util::maybe_rcu_alloc::MaybeRcuAlloc;
use pin_init::PinInit;
use core::{fmt, iter};
use core::panic::Location;
use core::num::{NonZeroU16, NonZeroU64};
use core::sync::atomic::{AtomicU64, Ordering};
use cstruct_macros::{stable_enum, xmacro, MaybeZeroable};

xmacro! {
    BLK_ERRS {
        (NOTSUPP, 1),
        (TIMEOUT, 2),
        (NOSPC, 3),
        (TRANSPORT, 4),
        (TARGET, 5),
        (RESV_CONFLICT, 6),
        (MEDIUM, 7),
        (PROTECTION, 8),
        (RESOURCE, 9),
        (IOERR, 10),
        (DM_REQUEUE, 11),
        (AGAIN, 12),
        (DEV_RESOURCE, 13),
        (ZONE_OPEN_RESOURCE, 14),
        (ZONE_ACTIVE_RESOURCE, 15),
        (OFFLINE, 16),
        (DURATION_LIMIT, 17),
        (REMOVED, 19),
    }
}

xmacro! {
    ZSTD_ERRS {
        (GENERIC, 508),
        (prefix_unknown, 509),
        (version_unsupported, 510),
        (frameParameter_unsupported, 511),
        (frameParameter_windowTooLarge, 512),
        (corruption_detected, 513),
        (checksum_wrong, 514),
        (dictionary_corrupted, 515),
        (dictionary_wrong, 516),
        (dictionaryCreation_failed, 517),
        (parameter_unsupported, 518),
        (parameter_outOfBound, 519),
        (tableLog_tooLarge, 520),
        (maxSymbolValue_tooLarge, 521),
        (maxSymbolValue_tooSmall, 522),
        (stage_wrong, 523),
        (init_missing, 524),
        (memory_allocation, 525),
        (workSpace_tooSmall, 526),
        (dstSize_tooSmall, 527),
        (srcSize_wrong, 528),
        (dstBuffer_null, 529),
        (frameIndex_tooLarge, 530),
        (seekableIO, 531),
        (dstBuffer_wrong, 532),
        (srcBuffer_wrong, 533),
    }
}

xmacro! {
    in crate::errcode;
    BCH_ERRCODES {
        (EIO, blockdev_io_error, 0),
        BLK_ERRS((n, nr) => (blockdev_io_error, concat(BLK_STS_, n), nr)),
        (EINVAL, BLK_STS_INVAL, 18),
        (blockdev_io_error, BLK_STS_UNKNOWN, 20),
        (ERANGE, ERANGE_option_too_small, 21),
        (ERANGE, ERANGE_option_too_big, 22),
        (ERANGE, projid_too_big, 23),
        (EINVAL, injected, 24),
        (injected, injected_fs_start, 25),
        (EINVAL, mount_option, 26),
        (mount_option, option_name, 27),
        (mount_option, option_value, 28),
        (mount_option, option_not_bool, 29),
        (ENOMEM, ENOMEM_stripe_buf, 30),
        (ENOMEM, ENOMEM_replicas_table, 31),
        (ENOMEM, ENOMEM_cpu_replicas, 32),
        (ENOMEM, ENOMEM_disk_groups_validate, 34),
        (ENOMEM, ENOMEM_disk_groups_to_cpu, 35),
        (ENOMEM, ENOMEM_mark_snapshot, 36),
        (ENOMEM, ENOMEM_mark_stripe, 37),
        (ENOMEM, ENOMEM_mark_stripe_ptr, 38),
        (ENOMEM, ENOMEM_btree_key_cache_create, 39),
        (ENOMEM, ENOMEM_btree_key_cache_fill, 40),
        (ENOMEM, ENOMEM_btree_key_cache_insert, 41),
        (ENOMEM, ENOMEM_trans_kmalloc, 42),
        (ENOMEM, ENOMEM_trans_log_msg, 43),
        (ENOMEM, ENOMEM_do_encrypt, 44),
        (ENOMEM, ENOMEM_ec_read_extent, 45),
        (ENOMEM, ENOMEM_ec_stripe_mem_alloc, 46),
        (ENOMEM, ENOMEM_ec_new_stripe_alloc, 47),
        (ENOMEM, ENOMEM_fs_btree_cache_init, 48),
        (ENOMEM, ENOMEM_fs_btree_key_cache_init, 49),
        (ENOMEM, ENOMEM_fs_counters_init, 50),
        (ENOMEM, ENOMEM_fs_btree_write_buffer_init, 51),
        (ENOMEM, ENOMEM_blacklist_table_init, 53),
        (ENOMEM, ENOMEM_sb_realloc_injected, 54),
        (ENOMEM, ENOMEM_sb_bio_realloc, 55),
        (ENOMEM, ENOMEM_sb_buf_realloc, 56),
        (ENOMEM, ENOMEM_sb_journal_validate, 57),
        (ENOMEM, ENOMEM_sb_journal_v2_validate, 58),
        (ENOMEM, ENOMEM_journal_entry_add, 59),
        (ENOMEM, ENOMEM_journal_read_buf_realloc, 60),
        (ENOMEM, ENOMEM_btree_interior_update_worker_init, 61),
        (ENOMEM, ENOMEM_btree_interior_update_pool_init, 63),
        (ENOMEM, ENOMEM_bio_read_init, 64),
        (ENOMEM, ENOMEM_bio_read_split_init, 65),
        (ENOMEM, ENOMEM_bio_write_init, 66),
        (ENOMEM, ENOMEM_promote_limit_init, 67),
        (ENOMEM, ENOMEM_bio_bounce_pages_init, 68),
        (ENOMEM, ENOMEM_writepage_bioset_init, 69),
        (ENOMEM, ENOMEM_writepage_buf_pool_init, 70),
        (ENOMEM, ENOMEM_dio_read_bioset_init, 71),
        (ENOMEM, ENOMEM_dio_write_bioset_init, 72),
        (ENOMEM, ENOMEM_nocow_flush_bioset_init, 73),
        (ENOMEM, ENOMEM_promote_table_init, 74),
        (ENOMEM, ENOMEM_async_obj_init, 75),
        (ENOMEM, ENOMEM_compression_bounce_read_init, 76),
        (ENOMEM, ENOMEM_compression_bounce_write_init, 77),
        (ENOMEM, ENOMEM_compression_workspace_init, 78),
        (ENOMEM, ENOMEM_backpointer_mismatches_bitmap, 79),
        (EIO, compression_workspace_not_initialized, 80),
        (ENOMEM, ENOMEM_bucket_gens, 81),
        (ENOMEM, ENOMEM_buckets_nouse, 82),
        (ENOMEM, ENOMEM_usage_init, 83),
        (ENOMEM, ENOMEM_btree_node_reclaim, 85),
        (ENOMEM, ENOMEM_btree_node_mem_alloc, 86),
        (ENOMEM, ENOMEM_btree_cache_cannibalize_lock, 87),
        (ENOMEM, ENOMEM_set_nr_journal_buckets, 88),
        (ENOMEM, ENOMEM_dev_journal_init, 89),
        (ENOMEM, ENOMEM_dev_write_clones_init, 636),
        (ENOMEM, ENOMEM_journal_pin_fifo, 90),
        (ENOMEM, ENOMEM_journal_buf, 91),
        (ENOMEM, ENOMEM_gc_start, 92),
        (ENOMEM, ENOMEM_gc_alloc_start, 93),
        (ENOMEM, ENOMEM_gc_reflink_start, 94),
        (ENOMEM, ENOMEM_gc_gens, 95),
        (ENOMEM, ENOMEM_fsck_extent_ends_at, 97),
        (ENOMEM, ENOMEM_fsck_add_nlink, 98),
        (ENOMEM, ENOMEM_journal_key_insert, 99),
        (ENOMEM, ENOMEM_journal_keys_sort, 100),
        (ENOMEM, ENOMEM_read_superblock_clean, 101),
        (ENOMEM, ENOMEM_fs_alloc, 102),
        (ENOMEM, ENOMEM_fs_name_alloc, 103),
        (ENOMEM, ENOMEM_fs_other_alloc, 104),
        (ENOMEM, ENOMEM_dev_alloc, 105),
        (ENOMEM, ENOMEM_disk_accounting, 106),
        (ENOMEM, ENOMEM_stripe_head_alloc, 107),
        (ENOMEM, ENOMEM_journal_read_bucket, 108),
        (ENOMEM, ENOMEM_acl, 109),
        (ENOMEM, ENOMEM_move_extent, 110),
        (ENOMEM, ENOMEM_reconcile_scan_in_flight, 111),
        (ENOSPC, ENOSPC_disk_reservation, 112),
        (ENOSPC, ENOSPC_bucket_alloc, 113),
        (ENOSPC, ENOSPC_disk_label_add, 114),
        (ENOSPC, ENOSPC_stripe_create, 115),
        (ENOSPC, ENOSPC_inode_create, 116),
        (ENOSPC, ENOSPC_str_hash_create, 117),
        (ENOSPC, ENOSPC_snapshot_create, 118),
        (ENOSPC, ENOSPC_subvolume_create, 119),
        (ENOSPC, ENOSPC_sb, 120),
        (ENOSPC, ENOSPC_sb_journal, 121),
        (ENOSPC, ENOSPC_sb_journal_seq_blacklist, 122),
        (ENOSPC, ENOSPC_sb_quota, 123),
        (ENOSPC, ENOSPC_sb_replicas, 124),
        (ENOSPC, ENOSPC_sb_members, 125),
        (ENOSPC, ENOSPC_sb_members_v2, 126),
        (ENOSPC, ENOSPC_sb_extent_type_u64s, 127),
        (ENOSPC, ENOSPC_sb_crypt, 128),
        (ENOSPC, ENOSPC_sb_downgrade, 129),
        (ENOSPC, ENOSPC_btree_slot, 130),
        (ENOSPC, ENOSPC_snapshot_tree, 131),
        (ENOENT, ENOENT_bkey_type_mismatch, 132),
        (ENOENT, ENOENT_str_hash_lookup, 133),
        (ENOENT, ENOENT_str_hash_set_must_replace, 134),
        (ENOENT, ENOENT_inode, 135),
        (ENOENT, ENOENT_not_subvol, 136),
        (ENOENT, ENOENT_not_directory, 137),
        (ENOENT, ENOENT_directory_dead, 138),
        (ENOENT, ENOENT_subvolume, 139),
        (ENOENT, ENOENT_subvolume_deleted, 140),
        (ENOENT, ENOENT_snapshot, 141),
        (ENOENT, ENOENT_snapshot_tree, 142),
        (ENOENT, ENOENT_dirent_doesnt_match_inode, 143),
        (ENOENT, ENOENT_dev_not_found, 144),
        (ENOENT, ENOENT_dev_bucket_not_found, 145),
        (ENOENT, ENOENT_dev_idx_not_found, 146),
        (ENOENT, ENOENT_inode_no_backpointer, 147),
        (ENOENT, ENOENT_no_snapshot_tree_subvol, 148),
        (ENOENT, btree_node_dying, 149),
        (ENOTEMPTY, ENOTEMPTY_dir_not_empty, 150),
        (ENOTEMPTY, ENOTEMPTY_subvol_not_empty, 151),
        (EEXIST, EEXIST_str_hash_set, 152),
        (EEXIST, EEXIST_discard_in_flight_add, 153),
        (EEXIST, EEXIST_subvolume_create, 154),
        (EAGAIN, open_buckets_empty, 155),
        (EAGAIN, freelist_empty, 156),
        (EAGAIN, stripe_insufficient_devices, 158),
        (EAGAIN, max_discards_in_flight, 159),
        (ENOSPC, ec_alloc_failed, 160),
        (freelist_empty, no_buckets_found, 161),
        (freelist_empty, bucket_alloc_no_progress, 162),
        (0, transaction_restart, 163),
        (transaction_restart, transaction_restart_fault_inject, 164),
        (transaction_restart, transaction_restart_relock, 165),
        (transaction_restart, transaction_restart_relock_path, 166),
        (transaction_restart, transaction_restart_relock_path_intent, 167),
        (transaction_restart, transaction_restart_too_many_iters, 168),
        (transaction_restart, transaction_restart_lock_node_reused, 169),
        (transaction_restart, transaction_restart_fill_relock, 170),
        (transaction_restart, transaction_restart_fill_mem_alloc_fail, 171),
        (transaction_restart, transaction_restart_lock_waitlist_alloc, 172),
        (transaction_restart, transaction_restart_mem_realloced, 173),
        (transaction_restart, transaction_restart_in_traverse_all, 174),
        (transaction_restart, transaction_restart_would_deadlock, 175),
        (transaction_restart, transaction_restart_would_deadlock_write, 176),
        (transaction_restart, transaction_restart_deadlock_recursion_limit, 177),
        (transaction_restart, transaction_restart_deadlock_waitlist_alloc, 178),
        (transaction_restart, transaction_restart_upgrade, 179),
        (transaction_restart, transaction_restart_key_cache_fill, 180),
        (transaction_restart, transaction_restart_key_cache_raced, 181),
        (transaction_restart, transaction_restart_lock_root_race, 182),
        (transaction_restart, transaction_restart_split_race, 183),
        (transaction_restart, transaction_restart_split_with_interior_updates, 184),
        (transaction_restart, transaction_restart_write_buffer_flush, 185),
        (transaction_restart, transaction_restart_nested, 186),
        (transaction_restart, transaction_restart_commit, 187),
        (transaction_restart, transaction_restart_journal_overwrites_changed, 188),
        (0, no_btree_node, 189),
        (no_btree_node, no_btree_node_relock, 190),
        (no_btree_node, no_btree_node_upgrade, 191),
        (no_btree_node, no_btree_node_drop, 192),
        (no_btree_node, no_btree_node_lock_root, 193),
        (no_btree_node, no_btree_node_up, 194),
        (no_btree_node, no_btree_node_down, 195),
        (no_btree_node, no_btree_node_init, 196),
        (no_btree_node, no_btree_node_cached, 197),
        (no_btree_node, no_btree_node_srcu_reset, 198),
        (no_btree_node, no_btree_node_nofill, 199),
        (no_btree_node, no_btree_node_reused, 200),
        (no_btree_node, no_btree_node_stale_paths, 201),
        (0, btree_insert_fail, 202),
        (btree_insert_fail, btree_insert_btree_node_full, 203),
        (btree_insert_fail, btree_insert_need_journal_res, 205),
        (btree_insert_fail, btree_insert_need_journal_reclaim, 206),
        (0, backpointer_to_overwritten_btree_node, 207),
        (0, journal_reclaim_would_deadlock, 208),
        (0, journal_rewind_no_overwrites, 209),
        (EROFS, fsck, 210),
        (fsck, fsck_ask, 211),
        (fsck, fsck_fix, 212),
        (fsck, fsck_delete_bkey, 213),
        (fsck, fsck_ignore, 214),
        (fsck, fsck_errors_not_fixed, 215),
        (fsck, fsck_repair_unimplemented, 216),
        (fsck, fsck_repair_impossible, 217),
        (EINVAL, recovery_will_run, 218),
        (recovery_will_run, restart_recovery, 219),
        (recovery_will_run, cannot_rewind_recovery, 220),
        (recovery_will_run, recovery_pass_will_run, 221),
        (0, bkey_was_deleted, 222),
        (0, bucket_not_moveable, 223),
        (bucket_not_moveable, bucket_not_moveable_dev_not_rw, 224),
        (bucket_not_moveable, bucket_not_moveable_bucket_open, 225),
        (bucket_not_moveable, bucket_not_moveable_bp_mismatch, 226),
        (bucket_not_moveable, bucket_not_moveable_lru_race, 227),
        (0, data_update_done, 228),
        (data_update_done, data_update_done_unwritten, 229),
        (data_update_done, data_update_done_no_writes_needed, 230),
        (0, data_update_fail, 231),
        (data_update_fail, data_update_fail_would_block, 232),
        (data_update_fail, data_update_fail_in_flight, 233),
        (data_update_fail, data_update_fail_no_snapshot, 234),
        (data_update_fail, data_update_fail_no_rw_devs, 235),
        (data_update_fail, data_update_fail_space_coming, 236),
        (EPERM, reflink_p_may_update_options_unset, 237),
        (EPERM, EPERM_non_admin, 238),
        (EPERM, EPERM_non_admin_or_owner, 239),
        (EINVAL, device_state_not_allowed, 240),
        (EINVAL, member_info_missing, 241),
        (EINVAL, mismatched_block_size, 242),
        (EINVAL, block_size_too_small, 243),
        (EINVAL, bucket_size_too_small, 244),
        (EINVAL, device_size_too_small, 245),
        (EINVAL, device_size_too_big, 246),
        (EINVAL, device_not_a_member_of_filesystem, 247),
        (EINVAL, device_has_been_removed, 248),
        (EINVAL, device_splitbrain, 249),
        (EINVAL, device_already_online, 250),
        (EINVAL, filesystem_uuid_already_open, 251),
        (EINVAL, insufficient_devices_to_start, 252),
        (EINVAL, chardev_init_error, 253),
        (EINVAL, sysfs_init_error, 254),
        (EINVAL, invalid, 255),
        (EINVAL, internal_fsck_err, 256),
        (EINVAL, opt_parse_error, 257),
        (EINVAL, remove_with_metadata_missing_unimplemented, 258),
        (EINVAL, remove_would_lose_data, 259),
        (EINVAL, remove_by_backpointer_did_not_terminate, 260),
        (EINVAL, remove_stripes_did_not_terminate, 261),
        (EINVAL, no_resize_with_buckets_nouse, 262),
        (EINVAL, inode_unpack_error, 263),
        (EINVAL, inode_not_unlinked, 264),
        (EINVAL, inode_has_child_snapshot, 265),
        (EINVAL, inode_is_subvolume_root, 266),
        // 267, varint_decode_error: retired, varint::decode() is an Option now -
        // never reused
        (EINVAL, erasure_coding_found_btree_node, 268),
        (EINVAL, erasure_coding_stripe_update_err, 269),
        (EINVAL, stripe_unknown_csum_type, 270),
        (EINVAL, option_negative, 271),
        (EINVAL, EINVAL_unaligned_io, 273),
        (EINVAL, EINVAL_rename_bad_flags, 274),
        (EINVAL, EINVAL_setattr_bad_file_type, 275),
        (EINVAL, EINVAL_get_name_not_dir, 276),
        (EINVAL, EINVAL_reconfigure_read_write, 277),
        (EINVAL, EINVAL_fcollapse_finsert_unaligned, 278),
        (EINVAL, EINVAL_finsert_past_eof, 279),
        (EINVAL, EINVAL_fcollapse_past_eof, 280),
        (EINVAL, EINVAL_remap_bad_flags, 281),
        (EINVAL, EINVAL_remap_unaligned, 282),
        (EINVAL, EINVAL_remap_overlapping, 283),
        (EINVAL, EINVAL_setlabel_too_long, 284),
        (EINVAL, EINVAL_goingdown_bad_flags, 285),
        (EINVAL, EINVAL_subvol_create_bad_flags, 286),
        (EINVAL, EINVAL_subvol_create_flags_mismatch, 287),
        (EINVAL, EINVAL_subvol_destroy_bad_flags, 288),
        (EINVAL, EINVAL_subvol_readdir_pad, 289),
        (EINVAL, EINVAL_subvol_to_path_no_buf, 290),
        (EINVAL, EINVAL_snapshot_tree_query_pad, 291),
        (EINVAL, EINVAL_fiemap_overflow, 292),
        (EINVAL, EINVAL_snapshot_not_subvol_root, 293),
        (EINVAL, EINVAL_quota_enable_acct, 294),
        (EINVAL, EINVAL_quota_enable_usrquota, 295),
        (EINVAL, EINVAL_quota_enable_grpquota, 296),
        (EINVAL, EINVAL_quota_enable_prjquota, 297),
        (EINVAL, EINVAL_quota_remove_usrquota, 298),
        (EINVAL, EINVAL_quota_remove_grpquota, 299),
        (EINVAL, EINVAL_quota_remove_prjquota, 300),
        (EINVAL, EINVAL_quota_set_info_bad_type, 301),
        (EINVAL, EINVAL_quota_set_info_bad_field, 302),
        (EINVAL, EINVAL_xattr_get_bad_opt, 303),
        (EINVAL, EINVAL_xattr_get_not_inode_opt, 304),
        (EINVAL, EINVAL_xattr_set_bad_opt, 305),
        (EINVAL, EINVAL_xattr_set_not_inode_opt, 306),
        (EINVAL, EINVAL_fsck_offline_bad_flags, 307),
        (EINVAL, EINVAL_fsck_online_bad_passes, 308),
        (EINVAL, EINVAL_fsck_online_bad_flags, 309),
        (EINVAL, EINVAL_journal_replay_key_bad_btree_depth, 310),
        (EINVAL, EINVAL_dev_resize_shrink, 311),
        (EINVAL, EINVAL_missing_new_extent_overwrite, 312),
        (EINVAL, EINVAL_block_size_needs_thp, 314),
        (EINVAL, EINVAL_utf8_load_failed, 315),
        (EINVAL, EINVAL_casefolding_no_unicode, 316),
        (EINVAL, EINVAL_no_version_check_start, 317),
        (EINVAL, EINVAL_ioctl_disk_add_bad_flags, 318),
        (EINVAL, EINVAL_ioctl_disk_add_v2_bad_flags, 319),
        (EINVAL, EINVAL_ioctl_disk_remove_bad_flags, 320),
        (EINVAL, EINVAL_ioctl_disk_remove_v2_bad_flags, 321),
        (EINVAL, EINVAL_ioctl_disk_online_bad_flags, 322),
        (EINVAL, EINVAL_ioctl_disk_online_v2_bad_flags, 323),
        (EINVAL, EINVAL_ioctl_disk_offline_bad_flags, 324),
        (EINVAL, EINVAL_ioctl_disk_offline_v2_bad_flags, 325),
        (EINVAL, EINVAL_ioctl_disk_set_state_bad_args, 326),
        (EINVAL, EINVAL_ioctl_disk_set_state_v2_bad_args, 327),
        (EINVAL, EINVAL_ioctl_data_read_short_buf, 328),
        (EINVAL, EINVAL_ioctl_data_bad_op, 329),
        (EINVAL, EINVAL_ioctl_fs_usage_accounting_not_read, 330),
        (EINVAL, EINVAL_ioctl_query_accounting_not_read, 331),
        (EINVAL, EINVAL_ioctl_dev_usage_accounting_not_read, 332),
        (EINVAL, EINVAL_ioctl_dev_usage_bad_flags, 333),
        (EINVAL, EINVAL_ioctl_dev_usage_v2_accounting_not_read, 334),
        (EINVAL, EINVAL_ioctl_dev_usage_v2_bad_flags, 335),
        (EINVAL, EINVAL_ioctl_query_btree_keys_bad_flags, 336),
        (EINVAL, EINVAL_ioctl_query_btree_keys_bad_params, 337),
        (EINVAL, EINVAL_ioctl_read_super_bad_flags, 338),
        (EINVAL, EINVAL_ioctl_disk_get_idx_bad_dev, 339),
        (EINVAL, EINVAL_ioctl_disk_resize_bad_flags, 340),
        (EINVAL, EINVAL_ioctl_disk_resize_v2_bad_flags, 341),
        (EINVAL, EINVAL_ioctl_disk_resize_journal_bad_flags, 342),
        (EINVAL, EINVAL_ioctl_disk_resize_journal_too_big, 343),
        (EINVAL, EINVAL_ioctl_disk_resize_journal_v2_bad_flags, 344),
        (EINVAL, EINVAL_ioctl_disk_resize_journal_v2_too_big, 345),
        (EINVAL, EINVAL_ioctl_not_started, 346),
        (EINVAL, EINVAL_journal_write_overran_available_space, 347),
        (EINVAL, EINVAL_journal_bucket_not_found, 348),
        (EINVAL, EINVAL_journal_seq_overflow, 349),
        (EINVAL, EINVAL_journal_entry_version_incompatible, 350),
        (EINVAL, EINVAL_journal_validate_version_incompatible, 351),
        (EINVAL, EINVAL_journal_rewind_before_discard, 352),
        (EINVAL, EINVAL_opt_target_parse_not_found, 353),
        (EINVAL, EINVAL_disable_encryption_no_crypt, 354),
        (EINVAL, EINVAL_reflink_gc_table_mismatch, 355),
        (EINVAL, EINVAL_ec_stripe_create_existing_key, 356),
        (EINVAL, EINVAL_finsert_offset_past_eof, 357),
        (EINVAL, EINVAL_snapshot_parent_already_has_children, 359),
        (EINVAL, EINVAL_snapshot_delete_has_two_children, 360),
        (EINVAL, EINVAL_snapshot_delete_interior_at_runtime, 361),
        (EINVAL, EINVAL_snapshot_delete_with_data, 362),
        (EINVAL, EINVAL_snapshot_delete_already_deleted, 363),
        (EINVAL, EINVAL_snapshot_delete_bad_subvol, 364),
        (EINVAL, EINVAL_snapshot_delete_bad_topology, 365),
        (EINVAL, EINVAL_snapshot_parent_missing_child_ptr, 366),
        (EINVAL, EINVAL_snapshot_child_bad_parent, 367),
        (EINVAL, EINVAL_snapshot_edge_to_missing_node, 368),
        (EINVAL, EINVAL_snapshot_bad_subvol_flag, 369),
        (EINVAL, EINVAL_opt_parse_uint_required, 370),
        (EINVAL, EINVAL_opt_parse_str_required, 371),
        (EINVAL, EINVAL_test_zero_nr_or_threads, 372),
        (EINVAL, EINVAL_test_unknown_test, 373),
        (EINVAL, EINVAL_sysfs_opt_not_found, 374),
        (EINVAL, EINVAL_ioctl_query_counters_bad_flags, 375),
        (EINVAL, EINVAL_node_scan_no_nodes, 376),
        (EINVAL, EINVAL_node_scan_too_many_replicas, 377),
        (EINVAL, EINVAL_parse_btree_id, 378),
        (EINVAL, EINVAL_parse_bkey_type, 379),
        (EINVAL, EINVAL_parse_bpos, 380),
        (EINVAL, EINVAL_parse_bbpos, 381),
        (EMLINK, too_many_links, 385),
        (EOPNOTSUPP, may_not_use_incompat_feature, 386),
        (EOPNOTSUPP, no_casefolding_without_utf8, 387),
        (EOPNOTSUPP, casefolding_disabled, 388),
        (EOPNOTSUPP, casefold_opt_is_dir_only, 389),
        (EOPNOTSUPP, casefolding_in_use, 390),
        (EOPNOTSUPP, casefold_dir_but_disabled, 391),
        (EOPNOTSUPP, unsupported_fsx_flag, 392),
        (EOPNOTSUPP, unsupported_fa_flag, 393),
        (EOPNOTSUPP, unsupported_fallocate_mode, 394),
        (EROFS, erofs_trans_commit, 395),
        (EROFS, erofs_no_writes, 396),
        (EROFS, erofs_journal_err, 397),
        (EROFS, erofs_sb_err, 398),
        (EROFS, erofs_unfixed_errors, 399),
        (EROFS, erofs_norecovery, 400),
        (EROFS, erofs_nochanges, 401),
        (EROFS, erofs_no_alloc_info, 402),
        (EROFS, erofs_filesystem_full, 403),
        (EROFS, erofs_sb_not_migrated, 404),
        (EROFS, insufficient_devices, 405),
        (EROFS, erofs_recovery_cancelled, 406),
        (EROFS, emergency_ro, 407),
        (ESHUTDOWN, btree_not_started, 408),
        (0, operation_blocked, 409),
        (operation_blocked, btree_cache_cannibalize_lock_blocked, 410),
        (operation_blocked, journal_res_blocked, 411),
        (operation_blocked, bucket_alloc_blocked, 412),
        (operation_blocked, open_bucket_alloc_blocked, 413),
        (operation_blocked, stripe_alloc_blocked, 414),
        (operation_blocked, stripe_buf_mem_blocked, 415),
        (EAGAIN, stripe_buf_mem_limit, 416),
        (journal_res_blocked, journal_blocked, 417),
        (journal_res_blocked, journal_max_in_flight, 418),
        (journal_res_blocked, journal_max_open, 419),
        (journal_res_blocked, journal_full, 420),
        (journal_res_blocked, journal_pin_full, 421),
        (journal_res_blocked, journal_buf_enomem, 422),
        (journal_res_blocked, journal_stuck, 423),
        (journal_res_blocked, journal_retry_open, 424),
        (invalid, invalid_sb, 425),
        (invalid_sb, invalid_sb_magic, 426),
        (invalid_sb, invalid_sb_version, 427),
        (invalid_sb, invalid_sb_features, 428),
        (invalid_sb, invalid_sb_too_big, 429),
        (invalid_sb, invalid_sb_csum_type, 430),
        (invalid_sb, invalid_sb_csum, 431),
        (invalid_sb, invalid_sb_block_size, 432),
        (invalid_sb, invalid_sb_uuid, 433),
        (invalid_sb, invalid_sb_offset, 434),
        (invalid_sb, invalid_sb_too_many_members, 435),
        (invalid_sb, invalid_sb_dev_idx, 436),
        (invalid_sb, invalid_sb_time_precision, 437),
        (invalid_sb, invalid_sb_field_size, 438),
        (invalid_sb, invalid_sb_layout, 439),
        (invalid_sb_layout, invalid_sb_layout_type, 440),
        (invalid_sb_layout, invalid_sb_layout_nr_superblocks, 441),
        (invalid_sb_layout, invalid_sb_layout_superblocks_overlap, 442),
        (invalid_sb_layout, invalid_sb_layout_sb_max_size_bits, 443),
        (invalid_sb, invalid_sb_members_missing, 444),
        (invalid_sb, invalid_sb_members, 445),
        (invalid_sb, invalid_sb_disk_groups, 446),
        (invalid_sb, invalid_sb_replicas, 447),
        (invalid_sb, invalid_replicas_entry, 448),
        (invalid_sb, invalid_sb_journal, 449),
        (invalid_sb, invalid_sb_journal_seq_blacklist, 450),
        (invalid_sb, invalid_sb_crypt, 451),
        (invalid_sb, invalid_sb_clean, 452),
        (invalid_sb, invalid_sb_quota, 453),
        (invalid_sb, invalid_sb_errors, 454),
        (invalid_sb, invalid_sb_opt_compression, 455),
        (invalid_sb, invalid_sb_ext, 456),
        (invalid_sb, invalid_sb_downgrade, 457),
        (invalid_sb, invalid_sb_extent_type_u64s, 458),
        (invalid, invalid_bkey, 459),
        (operation_blocked, nocow_lock_blocked, 460),
        (EROFS, journal_shutdown, 461),
        (EIO, journal_flush_err, 462),
        (EIO, journal_write_err, 463),
        (EIO, btree_node_read_err, 464),
        (EIO, btree_node_validate_err, 465),
        (btree_node_read_err, btree_node_read_err_cached, 466),
        (EIO, sb_not_downgraded, 467),
        (EIO, btree_node_write_all_failed, 468),
        (EIO, btree_node_read_error, 469),
        (EIO, btree_root_error_unset, 470),
        (EIO, btree_need_topology_repair, 471),
        (EIO, bucket_ref_update, 472),
        (EIO, trigger_alloc, 473),
        (EIO, trigger_pointer, 474),
        (EIO, trigger_stripe_pointer, 475),
        (EIO, metadata_bucket_inconsistency, 476),
        (EIO, mark_stripe, 477),
        (EIO, stripe_read, 478),
        (stripe_read, stripe_read_device_offline, 479),
        (stripe_read, stripe_read_ptr_stale, 480),
        (stripe_read, stripe_read_csum_err, 481),
        (stripe_read, stripe_reconstruct, 482),
        (stripe_read, stripe_reconstruct_enomem, 483),
        (stripe_read, stripe_reconstruct_insufficient_blocks, 484),
        (stripe_read, stripe_reconstruct_stale_race, 485),
        (EIO, key_type_error, 486),
        (EIO, extent_poisoned, 487),
        (EIO, missing_indirect_extent, 488),
        (EIO, invalidate_stripe_to_dev, 489),
        (EIO, no_encryption_key, 490),
        (EIO, insufficient_journal_devices, 491),
        (EIO, device_offline, 492),
        (EIO, stripe_create_device_offline, 493),
        (EROFS, stripe_create_device_removing, 494),
        (EIO, EIO_fault_injected, 495),
        (EIO, ec_block_read, 496),
        (EIO, ec_block_write, 497),
        (EIO, recompute_checksum, 498),
        (data_read_retry_avoid,decompress, 499),
        (decompress, decompress_exceeded_max_encoded_extent, 500),
        (decompress, decompress_lz4_old, 501),
        (decompress, decompress_lz4, 502),
        (decompress, decompress_gzip, 503),
        (decompress, decompress_gzip_size_mismatch, 504),
        (decompress, decompress_zstd_src_len_bad, 505),
        (decompress, decompress_zstd_size_mismatch, 506),
        (decompress, zstd_error, 507),
        ZSTD_ERRS((n, nr) => (zstd_error, concat(ZSTD_error_, n), nr)),
        (zstd_error, ZSTD_error_unknown, 534),
        (EIO, data_write, 535),
        (data_write, data_write_io, 536),
        (data_write, data_write_csum, 537),
        (data_write, data_write_invalid_ptr, 538),
        (data_write, data_write_misaligned, 539),
        (data_write, data_write_need_fresh_buckets, 540),
        (EIO, data_read, 541),
        (data_read, no_device_to_read_from, 542),
        (data_read, no_devices_valid, 543),
        (data_read, data_read_io_err, 544),
        (data_read, data_read_csum_err, 545),
        (data_read, data_read_retry, 546),
        (data_read_retry, data_read_retry_avoid, 547),
        (data_read_retry_avoid,data_read_retry_device_offline, 548),
        (data_read_retry_avoid,data_read_retry_io_err, 549),
        (data_read_retry_avoid,data_read_retry_ec_reconstruct_err, 550),
        (data_read_retry_avoid,data_read_retry_csum_err, 551),
        (data_read_retry, data_read_retry_csum_err_maybe_userspace, 552),
        (data_read_retry_avoid,data_read_decompress_err, 553),
        (data_read_retry_avoid,data_read_decrypt_err, 554),
        (data_read, data_read_ptr_stale_race, 555),
        (data_read_retry, data_read_ptr_stale_retry, 556),
        (data_read_retry_avoid,data_read_ptr_stale_dirty, 557),
        (data_read, data_read_no_encryption_key, 558),
        (data_read, data_read_buffer_too_small, 559),
        (data_read, data_read_key_overwritten, 560),
        (0, rbio_narrow_crcs_fail, 561),
        (0, nopromote, 562),
        (nopromote, nopromote_no_rewrites, 563),
        (nopromote, nopromote_already_promoted, 564),
        (nopromote, nopromote_unwritten, 565),
        (nopromote, nopromote_congested, 566),
        (nopromote, nopromote_ratelimited, 567),
        (nopromote, nopromote_no_writes, 568),
        (nopromote, nopromote_enomem, 569),
        (0, snapshot, 570),
        (snapshot, invalid_snapshot_node, 571),
        (snapshot, snapshot_multiple_descendents, 572),
        (snapshot, snapshot_lostfound_unreachable, 573),
        (0, option_needs_open_fs, 574),
        (0, remove_disk_accounting_entry, 575),
        (0, nocow_trylock_fail, 576),
        (nocow_trylock_fail, nocow_trylock_contended, 577),
        (nocow_trylock_fail, nocow_trylock_bucket_full, 578),
        (EINTR, cancelled, 579),
        (cancelled, recovery_cancelled, 580),
        (cancelled, kthread_cancelled, 581),
        (cancelled, snapshot_delete_cancelled, 582),
        (0, shutdown_with_errors, 583),
        (shutdown_with_errors, shutdown_with_errors_fixed, 584),
        (shutdown_with_errors, shutdown_with_errors_unfixed, 585),
        (shutdown_with_errors, shutdown_with_emergency_ro, 586),
        (insufficient_devices_to_start, insufficient_devices_data_intact, 587),
        (insufficient_devices_to_start, insufficient_devices_data_lost, 588),
        (EIO, injected_logged_op_fail, 589),
        (EINVAL, EINVAL_crypt_no_kdf_params, 590),
        (EIO, crypt_kdf_failed, 591),
        (0, reconcile_scan_stop, 592),
        (0, str_hash_key_repaired, 593),
        (0, delete_range_done, 594),
        (0, write_encoded_as_is, 596),
        (0, fc_continue, 600),
        (0, fc_break, 601),
        (0, cached_ptr_stale, 602),
        (no_btree_node, no_btree_node_shallow, 603),
        (0, bucket_not_allocatable, 604),
        (ENOSPC, ec_alloc_failed_pending_race, 605),
        (ec_alloc_failed, ec_alloc_failed_no_redundancy, 606),
        (ec_alloc_failed, ec_alloc_failed_insufficient_devs, 607),
        (ec_alloc_failed, ec_alloc_failed_disk_label_too_big, 608),
        (ec_alloc_failed, ec_alloc_failed_redundancy_incompat, 638),
        (ec_alloc_failed, ec_alloc_failed_transient, 612),
        (ec_alloc_failed_transient, ec_alloc_failed_stripe_alloc, 609),
        (ec_alloc_failed_transient, ec_alloc_failed_no_usable_block, 610),
        (ec_alloc_failed_transient, ec_alloc_failed_no_ec_bucket, 611),
        (EIO, mmap_emergency_ro, 613),
        (EINVAL, EINVAL_test_stripe_already_open, 614),
        (EINVAL, EINVAL_test_stripe_open_relock_not_invalidated, 615),
        (EAGAIN, test_no_quiet_window, 616),
        (ENOMEM, ENOMEM_perf_test_job, 617),
        (EOPNOTSUPP, tmpdir_opt_is_dir_only, 618),
        (EROFS, erofs_sb_write_before_start, 619),
        (EINVAL, EINVAL_sb_only, 620),
        (EROFS, erofs_sb_never_started, 621),
        (ESHUTDOWN, ioctl_fs_stopping, 622),
        (ENOMEM, ENOMEM_reconcile_stripes_pending, 623),
        (btree_node_validate_err, btree_node_validate_err_keys_lost, 624),
        (ENOMEM, ENOMEM_backpointer_scan, 626),
        (transaction_restart, transaction_restart_backpointer_scan_grow, 627),
        (ENOMEM, ENOMEM_stripe_open, 628),
        (ENOMEM, ENOMEM_stripe_new_bucket, 629),
        (btree_node_validate_err, btree_node_validate_err_csum, 630),
        (EBUSY, EBUSY_journal_bucket_retire_rw, 631),
        (EBUSY, EBUSY_journal_bucket_retire_no_space, 632),
        (ENOMEM, ENOMEM_inode_cache_insert, 633),
        (ENOMEM, ENOMEM_btree_node_cache_insert, 634),
        (EEXIST, EEXIST_btree_node_cache_insert, 635),
        // 637, bio_full: retired, the library's errors now - never reused
        (ENOMEM, ENOMEM_kill_replica_buf, 639),
        (ENOMEM, ENOMEM_discard_claim, 640),
        (ENOMEM, ENOMEM_discard_scope, 641),
        (EINVAL, EINVAL_disk_label_invalid, 642),
        (option_value, option_target_no_value, 643),
        (EROFS, erofs_gc_gens_going_ro, 644),
        (ENOENT, ENOENT_async_op_node_gone, 645),
        (EIO, EIO_insert_node_not_locked, 646),
        (ENOMEM, ENOMEM_node_scan_buf, 647),
        (ENOMEM, ENOMEM_node_scan_bio, 648),
        (EINVAL, EINVAL_node_scan_endian, 649),
        (ENOENT, ENOENT_btree_node_rewrite_key, 650),
        (EINTR, EINTR_wb_resize_inc_locked, 651),
        (EINTR, EINTR_wb_resize_flushing_locked, 652),
        (EROFS, erofs_wb_update_non_wb_btree, 653),
        (EIO, EIO_encrypt_unaligned, 654),
        (EINVAL, EINVAL_keyring_key_size, 655),
        (ENOKEY, ENOKEY_passphrase_rejected, 656),
        (ENOKEY, ENOKEY_revoke_key_not_found, 657),
        (EINVAL, EINVAL_incorrect_encryption_key, 658),
        (EINVAL, EINVAL_enable_encryption_already, 659),
        (EINVAL, EINVAL_compression_type, 660),
        (EINVAL, EINVAL_compression_level_utf8, 661),
        (EINVAL, EINVAL_compression_level, 662),
        (ENOMEM, ENOMEM_copygc_in_flight, 663),
        (EINTR, EINTR_stripe_head_devs_changed, 664),
        (EFBIG, EFBIG_adjust_i_size, 665),
        (EINVAL, EINVAL_data_job_op, 666),
        (ENOMEM, ENOMEM_move_updates_reserve, 667),
        (EIO, EIO_promote_read, 668),
        (ENOSPC, ENOSPC_reflink_idx_max, 669),
        (EINTR, EINTR_remap_range_fatal_signal, 670),
        (EINVAL, EINVAL_acl_from_disk, 671),
        (EINVAL, EINVAL_acl_bad_tag, 672),
        (EACCES, EACCES_default_acl_not_dir, 673),
        (EPERM, EPERM_fsck_offline_not_admin, 674),
        (EBUSY, EBUSY_fsck_offline_opening, 675),
        (EBUSY, EBUSY_fsck_offline_claim, 676),
        (EROFS, erofs_fsck_online_no_ro_ref, 677),
        (EAGAIN, EAGAIN_fsck_online_recovery_running, 678),
        (EINVAL, EINVAL_dirents_not_repairing, 679),
        (ENAMETOOLONG, ENAMETOOLONG_dirent_name, 680),
        (ENOENT, ENOENT_dirent_target, 681),
        (ENOENT, ENOENT_inode_to_v3_not_inode, 682),
        (EINVAL, EINVAL_logged_op_fail_next_name, 683),
        (EROFS, erofs_create_subvol_ro, 684),
        (EXDEV, EXDEV_link_cross_subvol, 685),
        (EXDEV, EXDEV_link_reinherit_attrs, 686),
        (EXDEV, EXDEV_rename_cross_subvol, 687),
        (ENOTDIR, ENOTDIR_rename_overwrite_type, 688),
        (EXDEV, EXDEV_rename_reinherit_src, 689),
        (EXDEV, EXDEV_rename_reinherit_dst, 690),
        (ERANGE, ERANGE_readdir_flags_buf, 691),
        (EINVAL, EINVAL_get_damage_pad, 692),
        (EINVAL, EINVAL_readdir_filter_flags, 693),
        (EINVAL, EINVAL_readdir_flags_args, 694),
        (ENOTDIR, ENOTDIR_readdir_flags, 695),
        (EOPNOTSUPP, EOPNOTSUPP_readdir_flags_unfiltered, 696),
        (ERANGE, ERANGE_subvol_to_path_buf, 697),
        (ENOENT, ENOENT_snapshot_tree_of_subvol, 698),
        (ERANGE, ERANGE_snapshot_tree_buf, 699),
        (EINVAL, EINVAL_unpoison_args, 700),
        (EDQUOT, EDQUOT_hardlimit, 701),
        (EDQUOT, EDQUOT_softlimit_expired, 702),
        (EROFS, erofs_quota_enable, 703),
        (EROFS, erofs_quota_disable, 704),
        (EROFS, erofs_quota_remove, 705),
        (EROFS, erofs_quota_set_info, 706),
        (ESRCH, ESRCH_quota_set_info_not_enabled, 707),
        (ENOENT, ENOENT_quota_get_next, 708),
        (EROFS, erofs_quota_set_quota, 709),
        (ERANGE, ERANGE_xattr_get_buf, 710),
        (ERANGE, ERANGE_xattr_set_too_big, 711),
        (ENODATA, ENODATA_xattr_replace_missing, 712),
        (ERANGE, ERANGE_xattr_list_buf, 713),
        (ENODATA, ENODATA_xattr_get, 714),
        (ENODATA, ENODATA_xattr_bcachefs_get_undefined, 715),
        (ENOMEM, ENOMEM_xattr_bcachefs_get_opt_text, 716),
        (ENODATA, ENODATA_xattr_bcachefs_set_undefined, 717),
        (ENOMEM, ENOMEM_readahead_folios_reserve, 718),
        (ENOMEM, ENOMEM_readahead_take, 719),
        (ENOMEM, ENOMEM_readahead_extend, 720),
        (EFAULT, EFAULT_buffered_write_fault_in, 721),
        (EINTR, EINTR_buffered_write_fatal_signal, 722),
        (EISDIR, EISDIR_read_dir, 723),
        (EFAULT, EFAULT_dio_write_pin_short, 724),
        (ESTALE, ESTALE_nfs_get_inode_generation, 725),
        (ENOENT, ENOENT_nfs_get_name, 726),
        (EBUSY, EBUSY_mount_open_not_mounted, 727),
        (EBUSY, EBUSY_mount_rdonly_mismatch, 728),
        (EIO, EIO_mount_erofs_derived, 729),
        (ENOMEM, ENOMEM_mount_source_append, 730),
        (erofs_no_writes, erofs_no_writes_inode_flush, 731),
        (EIO, EIO_fsync_erofs, 732),
        (ENOMEM, ENOMEM_truncate_get_folio, 733),
        (ENOMEM, ENOMEM_truncate_folio_private, 734),
        (EFBIG, EFBIG_finsert, 735),
        (erofs_no_writes, erofs_no_writes_fallocate, 736),
        (ENXIO, ENXIO_seek_data_past_eof, 737),
        (ENXIO, ENXIO_seek_data_none, 738),
        (ENXIO, ENXIO_seek_hole_past_eof, 739),
        (EINVAL, EINVAL_llseek_whence, 740),
        (ENOTTY, ENOTTY_setversion, 741),
        (EINVAL, EINVAL_pread_raw_not_regular, 742),
        (EXDEV, EXDEV_not_on_ioctl_mount, 743),
        // 744, EXDEV_create_subvol_dst: retired, 743's now - never reused
        (EOVERFLOW, EOVERFLOW_create_subvol_ids, 745),
        // 746, EXDEV_destroy_subvol: retired, 743's now - never reused
        (EINVAL, EINVAL_pread_raw_args, 747),
        (EINVAL, EINVAL_pread_raw_not_direct, 748),
        (EFAULT, EFAULT_pread_raw_errors, 749),
        (EPERM, EPERM_clear_damage, 750),
        (ENOMEM, ENOMEM_new_inode, 752),
        (ENOMEM, ENOMEM_read_folio_state_private, 753),
        (ENOMEM, ENOMEM_show_options, 754),
        (ENOMEM, ENOMEM_sysfs_trans_stats_json, 755),
        (EPERM, EPERM_sysfs_not_started, 756),
        (erofs_no_writes, erofs_no_writes_sysfs, 757),
        (EINVAL, EINVAL_sysfs_perf_test_args, 758),
        (EINVAL, EINVAL_test_srcu_failed, 759),
        (EINVAL, EINVAL_test_workqueue_failed, 869),
        (ENOTTY, ENOTTY_fs_ioctl, 760),
        (ENOTTY, ENOTTY_global_ioctl, 761),
        (ERANGE, ERANGE_fs_usage_buf, 762),
        (ERANGE, ERANGE_query_accounting_buf, 763),
        (ERANGE, ERANGE_read_super_buf, 764),
        (ERANGE, ERANGE_query_btree_keys_buf, 765),
        (EINVAL, EINVAL_dev_lookup_idx, 766),
        (EINVAL, EINVAL_dev_lookup_no_dev, 767),
        (EFAULT, EFAULT_data_job_read, 768),
        (erofs_no_writes, erofs_no_writes_ioctl_data, 769),
        (ENOMEM, ENOMEM_dev_sysfs_name, 770),
        (EBUSY, EBUSY_dev_remove_has_data, 771),
        (ENOMEM, ENOMEM_dev_add_label, 773),
        (ENOMEM, ENOMEM_dev_add_alloc, 774),
        (EINVAL, EINVAL_open_no_devices, 775),
        (erofs_no_writes, erofs_no_writes_spawn_write, 776),
        (EINVAL, EINVAL_registry_no_devices, 777),
        (EBUSY, EBUSY_fs_opening_by_other, 778),
        (EBUSY, EBUSY_fs_already_open, 779),
        (EINTR, EINTR_wait_registry, 780),
        (EINVAL, EINVAL_fix_errors_selection, 781),
        (EINVAL, EINVAL_opt_parse_utf8, 782),
        (ENOMEM, ENOMEM_mount_opt_parse_later, 783),
        (ENOMEM, ENOMEM_read_super, 784),
        (EINTR, EINTR_sb_read_buffered_instead, 785),
        (ENOMEM, ENOMEM_write_super_devs, 786),
        (ENOMEM, ENOMEM_write_super_dev_sbs, 787),
        (ENOMEM, ENOMEM_snapshot_node_to_text, 788),
        (EROFS, erofs_subvol_ro, 789),
        (EROFS, erofs_subvol_unlink_work, 790),
        // 791-797: retired, the library's errors now - never reused
        (EAGAIN, EAGAIN_folio_lock_nonblock, 798),
        // 799-825: retired, the library's errors now - never reused
        (ENOENT, ENOENT_image_nbuckets_used, 826),
        (EINVAL, EINVAL_mount_arg_nul, 827),
        (EIO, EIO_copy_fs_fiemap_check, 828),
        (EIO, EIO_copy_fs_fiemap_link, 829),
        (EINVAL, EINVAL_copy_fs_unaligned_logical, 830),
        (EINVAL, EINVAL_copy_fs_unaligned_physical, 831),
        (EINVAL, EINVAL_migrate_st_dev, 832),
        (ENOTDIR, ENOTDIR_copy_fs_src, 833),
        (EIO, EIO_handle_sysfs_path, 834),
        (EIO, EIO_handle_fs_get_devices, 835),
        (ENOENT, ENOENT_handle_no_member_devices, 836),
        (EINVAL, EINVAL_fs_sysfs_path_utf8, 837),
        (erofs_no_writes, erofs_no_writes_btree_node_scrub, 838),
        (erofs_no_writes, erofs_no_writes_wb_tryflush, 839),
        (erofs_no_writes, erofs_no_writes_stripe_head_get, 840),
        (erofs_no_writes, erofs_no_writes_stripe_head_get_waited, 841),
        (erofs_no_writes, erofs_no_writes_stripe_heads_stop, 842),
        (erofs_no_writes, erofs_no_writes_moving_ratelimit, 843),
        (erofs_no_writes, erofs_no_writes_remap_range, 844),
        (erofs_no_writes, erofs_no_writes_data_write_nochanges, 845),
        (erofs_no_writes, erofs_no_writes_data_write, 846),
        (erofs_no_writes, erofs_no_writes_journal_meta, 847),
        // 848-849, casefolding's: retired, plain Errnos now - never reused
        (data_update_fail_space_coming, data_update_fail_space_coming_discard, 850),
        (EINVAL, EINVAL_journal_rewind_not_flush, 851),
        (EROFS, erofs_data_update_no_ro_ref, 852),
        (ESTALE, ESTALE_subvolume_revoked, 853),
        (ENOMEM, ENOMEM_stripe_repair_task, 854),
        (EINVAL, EINVAL_opt_value_invalid, 855),
        (EACCES, EACCES_subvol_to_path, 856),
        (EINVAL, EINVAL_journal_rewind_no_target, 857),
        (ENOMEM, ENOMEM_symlink_buf, 858),
        (ENOMEM, ENOMEM_page_address_check, 859),
        (EINVAL, EINVAL_page_address_mismatch, 860),
        (EINVAL, dev_zones_invalid, 861),
        (ENOMEM, ENOMEM_dev_zones, 862),
        (EFAULT, EFAULT_dio_read_pin_short, 863),
        (ERANGE, ERANGE_bkey_too_big, 864),
        (device_offline, stripe_repair_block_offline, 865),
        (EIO, stripe_repair_block_read_err, 866),
        (stripe_insufficient_devices, stripe_repair_too_few_devs, 867),
        (EIO, stripe_repair_unreconstructable, 868),
        (ENOMEM, ENOMEM_scrub_bucket_done, 870),
    }
}

/// The highest of @nrs: Errcode::MAX is one past the highest errcode number,
/// wherever that entry sits in BCH_ERRCODES().
const fn max_nr(nrs: &[u32]) -> u32 {
    let (mut i, mut max) = (0, 0);
    while i < nrs.len() {
        if nrs[i] > max {
            max = nrs[i];
        }
        i += 1;
    }
    max
}

macro_rules! errcode_enum {
    ($(($class:tt, $err:tt, $nr:tt)),* $(,)?) => {
        #[stable_enum(open)]
        #[repr(u32)]
        pub enum Errcode {
            $($err = Errcode::START.0 + ($nr as u32),)*
        }

        /// Where the errcodes start and end: bounds, not errcodes - each
        /// value has one name.
        impl Errcode {
            pub const START: Self = Self(2048);
            pub const MAX: Self = Self(Self::START.0 + max_nr(&[$($nr as u32),*]) + 1);
        }
    };
}
BCH_ERRCODES!(errcode_enum);

/// @init, failing with @err: an allocation's ENOMEM, as the error that says
/// which it was
pub fn init_or<T, E>(init: impl PinInit<T, E>, err: Errcode) -> impl PinInit<T, BchError> {
    init_map_err(init, move |_| err.into())
}

/// A @T, kvmalloc()'d, the allocation failing with @err - @init with its own.
pub fn alloc_pinned_or<T>(init: impl PinInit<T, BchError>, err: Errcode)
    -> Result<MaybeRcuAlloc<T, KVmalloc>, BchError>
{
    enum Failed {
        Alloc,
        Init(BchError),
    }
    impl From<AllocError> for Failed {
        fn from(_: AllocError) -> Self {
            Failed::Alloc
        }
    }

    MaybeRcuAlloc::new(init_map_err(init, Failed::Init)).map_err(|e| match e {
        Failed::Alloc   => err.into(),
        Failed::Init(e) => e,
    })
}

// The status's, beside the errcode of the same name
pub mod status {
    /* we're getting away from reusing bi_status, this should go away */
    pub const BLK_STS_REMOVED: u8 = 128;
}

/// A bio's status: its errcode, made where the filesystem got it.
impl From<BlkStatus> for BchError {
    #[track_caller]
    fn from(s: BlkStatus) -> BchError {
        blk_status_to_bch_err(s.0.get()).into()
    }
}

pub fn blk_status_to_bch_err(err: u8) -> Errcode {
    debug_assert!(err != 0, "a block status of 0 is success, not an error");
    // The block layer's statuses, and the one that's ours.
    mod sts {
        pub(super) use crate::c::*;
        pub(super) use crate::errcode::status::BLK_STS_REMOVED;
    }
    macro_rules! statuses {
        ($(($n:ident, $nr:tt)),* $(,)?) => { ::paste::paste! {
            match err {
                $(sts::[<BLK_STS_ $n>] => Errcode::[<BLK_STS_ $n>],)*
                sts::BLK_STS_INVAL => Errcode::BLK_STS_INVAL,
                _ => Errcode::BLK_STS_UNKNOWN,
            }
        } };
    }
    BLK_ERRS!(statuses)
}

const START: u32 = Errcode::START.0;
const N: usize = (Errcode::MAX.0 - START) as usize;

#[allow(dead_code, non_upper_case_globals)]
mod class {
    pub(super) use crate::c::*;

    macro_rules! codes {
        ($(($class:tt, $err:tt, $nr:tt)),* $(,)?) => { $(
            pub(super) const $err: u32 = super::Errcode::$err.0;
        )* };
    }
    BCH_ERRCODES!(codes);
}

macro_rules! class_of {
    (0) => { 0 };
    ($class:ident) => { class::$class as u32 };
}

macro_rules! errcode_parents {
    ($(($class:tt, $err:tt, $nr:tt)),* $(,)?) => {
        static PARENTS: [u32; N] = {
            let mut t = [0; N];
            $(t[$nr] = class_of!($class);)*
            t
        };
    };
}
BCH_ERRCODES!(errcode_parents);

/// @err's parent: None for an errno, an errcode without one, or a number
/// past what this version knows.
fn parent(err: u32) -> Option<u32> {
    PARENTS.get(err.checked_sub(START)? as usize).copied().filter(|&p| p != 0)
}

/// A bcachefs error code or errno, positive: errnos below Errcode::START (2048),
/// bcachefs's own above, all below MAX_ERRNO (4096). Unlike Errcode, a raw errno
/// never makes an invalid discriminant.
///
/// Never 0: success isn't an error, and Option<BchError> - the same word - is
/// an error that may not have happened.
///
/// Positive always: C's -errcode is negative only at the boundary. Taken in,
/// either sign is the same error, so ==, raw() and ret_to_c() can't see C's
/// sign - a negative one kept would go back to C as success.
///
/// And where it was made: every constructor is #[track_caller], so the site is
/// the throw, the conversion - a ? on an AllocError - or the C return that made
/// it, whichever named the error first; ? passes it on as it is. Errors are
/// the same error wherever they were made: == compares codes.
///
/// Not a constructor as a function value - map_err(BchError::from) - which
/// core calls, so the site would be core's: a closure is called from its line.
///
/// The code in the low 16 bits, the site in the high 32.
#[derive(Copy, Clone)]
pub struct BchError(NonZeroU64);

const _: () = assert!(size_of::<BchError>() <= size_of::<usize>() &&
                      size_of::<Option<BchError>>() == size_of::<BchError>());

impl PartialEq for BchError {
    fn eq(&self, other: &Self) -> bool {
        self.code() == other.code()
    }
}

impl Eq for BchError {}

/// Where an error was made: the Location #[track_caller] gives a constructor,
/// as an offset from a static of ours - every Location is in our image's
/// rodata, well inside 2 GiB of it - so the error stays a word. 0, unknown.
#[derive(Copy, Clone)]
struct Site(i32);

static SITE_ANCHOR: u8 = 0;

impl Site {
    #[track_caller]
    fn here() -> Self {
        let loc = core::ptr::from_ref(Location::caller()).expose_provenance();
        let anchor = core::ptr::from_ref(&SITE_ANCHOR).addr();
        Site(i32::try_from(loc.wrapping_sub(anchor) as isize).unwrap_or(0))
    }

    fn location(self) -> Option<&'static Location<'static>> {
        if self.0 == 0 {
            return None;
        }
        let addr = core::ptr::from_ref(&SITE_ANCHOR).addr().wrapping_add_signed(self.0 as isize);
        Some(unsafe { &*core::ptr::with_exposed_provenance::<Location<'static>>(addr) })
    }
}

// The bcachefs codes extend the errnos, so every errno is a BchError - as the
// bindings spell them, u32. An int that may be 0 or negative goes through new().

impl From<Errcode> for BchError {
    #[track_caller]
    fn from(code: Errcode) -> Self {
        Self::new(code.0 as i32).expect("an errcode, not 0")
    }
}

/// A DST longer than its type can say - a key past its u8 of u64s - where
/// what holds it fails with a BchError.
impl From<NoRoom> for BchError {
    #[track_caller]
    fn from(_: NoRoom) -> Self {
        Errcode::ERANGE_bkey_too_big.into()
    }
}

impl BchError {
    /// An error code of either sign - C's -errcode, or an errno - and None for
    /// 0, success.
    #[track_caller]
    pub fn new(code: i32) -> Option<Self> {
        let code = code.unsigned_abs();
        debug_assert!(code < 4096, "error code {code} past MAX_ERRNO");
        let site = Site::here();
        NonZeroU16::new(code as u16).map(|code| Self(NonZeroU64::from(code) | u64::from(site.0 as u32) << 32))
    }

    const fn code(self) -> u16 { self.0.get() as u16 }

    pub fn raw(&self) -> i32 { self.code().into() }

    /// Where it was made, if that's known: a bitfield's error isn't.
    pub fn site(&self) -> Option<&'static Location<'static>> {
        Site((self.0.get() >> 32) as i32).location()
    }

    /// An Option<BchError> from 16 bits, 0 for None: a bitfield's, which keeps
    /// the code alone.
    pub const fn opt_from_bits(v: u16) -> Option<Self> {
        match NonZeroU64::new(v as u64) {
            Some(v) => Some(Self(v)),
            None    => None,
        }
    }

    pub const fn opt_into_bits(e: Option<Self>) -> u16 {
        match e {
            Some(e) => e.code(),
            None    => 0,
        }
    }

    /// The error and its site in a word, for AtomicError.
    fn to_bits(self) -> u64 {
        self.0.get()
    }

    fn from_bits(v: u64) -> Option<Self> {
        NonZeroU64::new(v).filter(|v| v.get() as u16 != 0).map(Self)
    }

    /// Its name - "ENOMEM", "transaction_restart" - if this build knows it:
    /// an errno's needs CONFIG_SYMBOLIC_ERRNAME in-kernel.
    pub fn name(&self) -> Option<&'static str> {
        let e = u32::from(self.code());
        if e < START { Errno::new(e as i32).and_then(Errno::name) } else { Errcode(e).name() }
    }

    fn chain(&self) -> impl Iterator<Item = u32> {
        iter::successors(Some(u32::from(self.code())), |&e| parent(e))
    }

    pub fn matches(&self, class: impl Into<BchError>) -> bool {
        let class = u32::from(class.into().code());
        self.chain().any(|e| e == class)
    }

    /// Whether this is a transaction restart: the attempt is over, and the loop
    /// it's in begins again.
    pub fn is_restart(&self) -> bool {
        self.matches(Errcode::transaction_restart)
    }

    /// The errno it comes down to: what C is handed.
    pub fn errno(&self) -> Errno {
        Errno::new(self.chain().last().unwrap() as i32).expect("an error, not 0")
    }
}

impl From<BchError> for Errno {
    fn from(e: BchError) -> Errno {
        e.errno()
    }
}

/// For a lookup where not finding anything is a normal answer: found() turns
/// ENOENT - and every code derived from it - into Ok(None).
pub trait Found<T> {
    fn found(self) -> Result<Option<T>, BchError>;
}

impl<T> Found<T> for Result<T, BchError> {
    fn found(self) -> Result<Option<T>, BchError> {
        match self {
            Ok(v)                              => Ok(Some(v)),
            Err(e) if e.matches(Errno::ENOENT) => Ok(None),
            Err(e)                             => Err(e),
        }
    }
}

/// Its name, and where it was made - the path from the crate's root, as each
/// build spells it: "src/fs/bcachefs/", or "fs/".
impl fmt::Display for BchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let e = u32::from(self.code());
        match self.name() {
            Some(name)           => write!(f, "{name}")?,
            None if e < START    => write!(f, "errno {e}")?,
            None                 => write!(f, "errcode {e}")?,
        }
        if let Some(l) = self.site() {
            let root = file!().strip_suffix("errcode.rs").unwrap_or("");
            write!(f, " at {}:{}", l.file().strip_prefix(root).unwrap_or(l.file()), l.line())?;
        }
        Ok(())
    }
}

/// An error that may not have happened, to print: @none if it didn't.
pub fn display_or(e: Option<BchError>, none: &'static str) -> impl fmt::Display {
    struct D(Option<BchError>, &'static str);

    impl fmt::Display for D {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.0 {
                Some(e) => fmt::Display::fmt(&e, f),
                None    => f.write_str(self.1),
            }
        }
    }

    D(e, none)
}

impl fmt::Debug for BchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BchError({}, {})", self.code(), self)
    }
}

impl core::error::Error for BchError {}

/// A failed syscall, typed. bcachefs's errcodes reach userspace intact -
/// Errcode::START plus a pinned number, below MAX_ERRNO - so an io::Error off a
/// bcachefs syscall is worth converting: get_tree() deliberately
/// doesn't reduce it to its errno.
#[cfg(feature = "std")]
impl From<std::io::Error> for BchError {
    #[track_caller]
    fn from(e: std::io::Error) -> BchError {
        Errno::from(e).into()
    }
}

/// A failed syscall, rustix's: an errno, never 0.
#[cfg(feature = "std")]
impl From<rustix::io::Errno> for BchError {
    #[track_caller]
    fn from(e: rustix::io::Errno) -> BchError {
        Errno::new(e.raw_os_error()).expect("a syscall's errno, not 0").into()
    }
}

/// The OS's error, an errno: made here, where the filesystem got it.
impl From<Errno> for BchError {
    #[track_caller]
    fn from(e: Errno) -> BchError {
        BchError::new(e.get().into()).expect("an errno, not 0")
    }
}

/// An error borrowed from a Result left where it was returned - r.as_ref()?
/// - as itself, its site and all.
///
/// A workaround, to delete once rustc moves in place: a ? on the Result itself
/// moves the payload out, through a ControlFlow, into a local of its own - a
/// copy of the payload on the stack, two if its layout puts a niche in it -
/// as rustc can't make the binding the payload where it lies:
/// rust-lang/rust#42047, and the 2026 MIR move elimination project goal
/// (goals.rust-lang.org/2026/mir-move-elimination.html). Where that costs
/// stack, the site borrows instead, marked with the issue.
impl From<&BchError> for BchError {
    fn from(e: &BchError) -> BchError {
        *e
    }
}

/// r.as_mut()?, as r.as_ref()? above.
impl From<&mut BchError> for BchError {
    fn from(e: &mut BchError) -> BchError {
        *e
    }
}

/// What can't fail - an infallible initializer, where a fallible one goes.
impl From<core::convert::Infallible> for BchError {
    fn from(e: core::convert::Infallible) -> BchError {
        match e {}
    }
}

/// A failed allocation: ENOMEM, made where it failed - the ? or the
/// conversion's site says which allocation.
impl From<crate::util::alloc::AllocError> for BchError {
    #[track_caller]
    fn from(_: crate::util::alloc::AllocError) -> BchError {
        Errno::ENOMEM.into()
    }
}

/// The kernel crate's errors, a negative errno: from its APIs - uaccess's
/// EFAULT, say.
#[cfg(kernel)]
impl From<kernel::error::Error> for BchError {
    #[track_caller]
    fn from(e: kernel::error::Error) -> BchError {
        BchError::new(e.to_errno()).expect("a kernel error, not 0")
    }
}

/// An error that may have happened, set from anywhere: an Option<BchError>,
/// atomically - a completion's result, why something was cancelled, or what a
/// fork-join's jobs ran into first.
#[derive(MaybeZeroable)]
pub struct AtomicError {
    code: AtomicU64,
}

crate::publish_itself!(AtomicError);

impl AtomicError {
    pub const fn new() -> Self {
        AtomicError { code: AtomicU64::new(0) }
    }

    pub fn load(&self) -> Option<BchError> {
        BchError::from_bits(self.code.load(Ordering::Relaxed))
    }

    pub fn store(&self, e: Option<BchError>) {
        self.code.store(e.map_or(0, BchError::to_bits), Ordering::Relaxed);
    }

    /// @e, unless there's one already: the first set is kept, later ones
    /// dropped.
    #[track_caller]
    pub fn set_first(&self, e: impl Into<BchError>) {
        let _ = self.code.compare_exchange(0, e.into().to_bits(), Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn result(&self) -> Result<(), BchError> {
        self.load().map_or(Ok(()), Err)
    }
}

impl Default for AtomicError {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::util::gather::AtomicErr for BchError {
    type Atomic = AtomicError;

    fn set_first(acc: &AtomicError, e: Self) {
        acc.set_first(e)
    }

    fn load(acc: &AtomicError) -> Option<Self> {
        acc.load()
    }
}

/// The other way: a result as C's int, 0 or -errcode - for Rust that C calls.
pub fn ret_to_c<E: Into<BchError>>(ret: Result<(), E>) -> i32 {
    match ret {
        Ok(())  => 0,
        Err(e)  => -e.into().raw(),
    }
}

/// ERR_PTR(): @e as a pointer, for a pointer that's an error or not - its
/// code alone, as a bitfield keeps: there's no room for its site.
pub fn err_ptr<T>(e: BchError) -> *mut T {
    (-(e.raw() as isize)) as *mut T
}

/// PTR_ERR() of what err_ptr() made: the error, with no site, or None for a
/// pointer.
pub fn ptr_err<T>(p: *const T) -> Option<BchError> {
    let errno = p.addr().wrapping_neg();
    if (1..=MAX_ERRNO).contains(&errno) { BchError::opt_from_bits(errno as u16) } else { None }
}

/// IS_ERR_OR_NULL(), in one compare.
pub fn is_err_or_null<T>(p: *const T) -> bool {
    p.addr().wrapping_sub(1) >= usize::MAX - MAX_ERRNO
}

const MAX_ERRNO: usize = 4095;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::alloc::AllocError;
    use crate::util::errno::ret_to_result_void;

    fn at(e: BchError) -> (&'static str, u32) {
        let l = e.site().expect("an error made with a site");
        (l.file(), l.line())
    }

    #[test]
    fn a_question_mark_is_its_site() {
        let (e, line) = ((|| -> Result<(), BchError> { Err(AllocError)? })().unwrap_err(), line!());
        assert!(e.matches(Errno::ENOMEM));
        assert_eq!(at(e), (file!(), line));
        assert!(e.to_string().ends_with(&format!("errcode.rs:{line}")), "{e}");
    }

    #[test]
    fn an_errno_is_sited_where_the_filesystem_got_it() {
        let ret = || -> Result<(), BchError> { Ok(ret_to_result_void(Errno::EIO.to_errno())?) };
        let (e, line) = (ret().unwrap_err(), line!() - 1);
        assert!(e.matches(Errno::EIO));
        assert_eq!(at(e), (file!(), line));
    }

    #[test]
    fn errors_are_equal_wherever_made() {
        let a = BchError::from(Errcode::ENOMEM_stripe_buf);
        let b = BchError::from(Errcode::ENOMEM_stripe_buf);
        assert_ne!(at(a), at(b));
        assert_eq!(a, b);
    }

    #[test]
    fn an_atomic_error_keeps_its_site() {
        let a = AtomicError::new();
        let line = line!(); a.set_first(Errcode::ENOMEM_stripe_buf);
        a.set_first(Errno::EIO);
        let e = a.load().expect("the first error set");
        assert_eq!(e, Errcode::ENOMEM_stripe_buf.into());
        assert_eq!(at(e), (file!(), line));
    }

    #[test]
    fn an_errno_has_its_name() {
        assert_eq!(BchError::from(Errno::ENOMEM).name(), Some("ENOMEM"));
        assert_eq!(BchError::from(Errno::EHWPOISON).name(), Some("EHWPOISON"));
    }

    /// The first errcode is Errcode::START's value: its name is its own
    #[test]
    fn an_errcode_has_its_name() {
        assert_eq!(BchError::from(Errcode::blockdev_io_error).name(), Some("blockdev_io_error"));
        assert_eq!(BchError::from(Errcode::transaction_restart).name(), Some("transaction_restart"));
    }

    #[test]
    fn a_bitfield_keeps_the_code_alone() {
        let e = BchError::opt_from_bits(BchError::opt_into_bits(Some(Errno::EIO.into())));
        assert_eq!(e, Some(Errno::EIO.into()));
        assert!(e.and_then(|e| e.site()).is_none());
    }

    #[test]
    fn an_err_ptr_keeps_the_code_alone() {
        let e = ptr_err(err_ptr::<u8>(Errcode::no_btree_node_up.into()));
        assert_eq!(e, Some(Errcode::no_btree_node_up.into()));
        assert!(e.and_then(|e| e.site()).is_none());

        let x = 0u8;
        assert!(ptr_err(&raw const x).is_none());
        assert!(ptr_err(core::ptr::null::<u8>()).is_none());
    }
}
