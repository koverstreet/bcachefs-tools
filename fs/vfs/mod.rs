// SPDX-License-Identifier: GPL-2.0

#![allow(non_camel_case_types)]

pub mod attr;
pub mod buffered;
pub mod buffered_write;
pub mod dentry;
pub mod dir;
pub mod direct;
pub mod direct_write;
pub mod export;
pub mod fdm;
pub mod fiemap;
pub mod file;
pub mod folio;
pub mod folio_reservation;
pub mod fs_type;
pub mod inode;
pub mod inode_cache;
pub mod inode_ops;
pub mod io;
pub mod namei;
pub mod new_inode;
pub mod pagecache;
pub mod status_fd;
pub mod super_block;
pub mod ioctl;
pub mod writeback;

use crate::data::in_flight::InFlight;
use crate::data_structures::fast_list::FastList;
use crate::util::futex::EventCount;
use crate::errcode::Errcode;
use crate::posix::inode_info::InodeInfo;
use crate::vfs::pagecache::{FolioSector, WRITEPAGE_BUF_BYTES};
use crate::os::{workqueue::{Workqueue, WqFlags}, bio::BioSet};
use crate::util::{late::Late, mempool::Mempool};
use crate::fs::StateLock;
use cstruct_macros::{MaybeZeroable, Init, Late, TypeInfo};
use pin_init::pin_data;

#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, TypeInfo, Init, Late)]
pub struct FsVfs {
    #[pin]
    #[init(crate::errcode::init_or(FastList::new(), Errcode::ENOMEM_fs_other_alloc))]
    pub inodes: FastList<InodeInfo>,
    /* every VFS inode of ours, and which subvolumes hold an inode number */
    #[pin]
    #[init(crate::vfs::inode_cache::InodeCache::default())]
    pub(crate) inode_cache: crate::vfs::inode_cache::InodeCache,

    #[late(BioSet::new(1), ENOMEM_nocow_flush_bioset_init)]
    pub nocow_flush_bioset: Late<BioSet<crate::data::dev_bio::DevBio>, StateLock>,
    #[late(Mempool::with_size(4, WRITEPAGE_BUF_BYTES), ENOMEM_writepage_buf_pool_init)]
    pub writepage_buf_pool: Late<Mempool<[FolioSector]>, StateLock>,
    #[late(Workqueue::new(c"bcachefs_vfs_writeback",
                          WqFlags::MEM_RECLAIM | WqFlags::FREEZABLE | WqFlags::UNBOUND, 1),
           ENOMEM_fs_other_alloc)]
    pub writeback_wq: Late<Workqueue, StateLock>,

    /* Writeback's IO in flight, which writepages waits to be under its limit */
    pub writeback_in_flight: InFlight,
    /* Woken as each of it completes */
    pub writeback_done: EventCount,
}
