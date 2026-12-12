use bcachefs_kernel::btree::{bkey::prelude::*, bkey::AnyKey};
use anyhow::anyhow;
use bcachefs_kernel::alloc::accounting_format::{Accounting, DiskAccountingTypes};
use bcachefs_kernel::bcachefs_ioctl::{IoctlQueryAccounting, IoctlQueryAccountingV2};
use bcachefs_kernel::format::MetadataVersion;
use bcachefs_kernel::util::vstructs::{Entries, UnvalidatedWalk, Unvalidated};

use super::handle::BcachefsHandle;
use super::ioctl::{grow_on_erange, ioctl_ptr, IoctlBuf, BCH_IOCTL_QUERY_ACCOUNTING, BCH_IOCTL_QUERY_ACCOUNTING_v2};
use super::sysfs::bcachefs_kernel_version;

// Re-export types and functions from bcachefs_kernel::alloc::accounting for consumers
// that were importing from this module.
pub use bcachefs_kernel::alloc::accounting::*;

/// Result of query_accounting ioctl.
pub struct AccountingResult {
    pub capacity: u64,
    pub used: u64,
    pub online_reserved: u64,
    /// Free space by replica count: free[n - 1] is what could be granted at n
    /// replicas, cumulative and non-increasing. Empty on a kernel too old for
    /// the v2 ioctl - free space is a vector we simply can't see there, which
    /// is different from it being zero, so callers print nothing rather than
    /// guess.
    pub free: Vec<u64>,
    /// The same vector counting only what's writable without waiting on
    /// copygc. Where it's short of `free`, that difference is the allocator's
    /// backlog, not space we don't have.
    pub free_now: Vec<u64>,
    pub entries: Vec<AccountingEntry>,
}

/// A single accounting entry, from the query_accounting ioctl - from the
/// kernel, so its position is Unvalidated.
pub struct AccountingEntry {
    pub pos: DiskAccountingPos<Unvalidated>,
    pub counters: Vec<u64>,
}

impl AccountingEntry {
    pub fn counter(&self, i: usize) -> u64 {
        self.counters.get(i).copied().unwrap_or(0)
    }
}

impl BcachefsHandle {
    /// Query filesystem accounting data.
    ///
    /// Tries the v2 ioctl, which also reports free space by replica count, and
    /// falls back to v1 on a kernel that doesn't have it. ENOTTY is the only
    /// error that means "too old" - anything else is a real failure and is
    /// returned, rather than silently downgraded.
    pub fn query_accounting(&self, types: impl Into<DiskAccountingTypes>) -> anyhow::Result<AccountingResult> {
        let types = types.into();
        match self.query_accounting_v2(types) {
            Err(e) if e.downcast_ref::<std::io::Error>().and_then(|e| e.raw_os_error())
                == Some(rustix::io::Errno::NOTTY.raw_os_error()) => self.query_accounting_v1(types),
            r => r,
        }
    }

    fn query_accounting_v2(&self, types: DiskAccountingTypes) -> anyhow::Result<AccountingResult> {
        let buf = grow_on_erange(1 << 10, MAX_REPLY, |bytes| {
            let mut buf = IoctlBuf::<IoctlQueryAccountingV2>::with_trailing_bytes(bytes);
            buf.hdr_mut().accounting_u64s = (bytes / 8) as u32;
            buf.hdr_mut().accounting_types_mask = types;
            unsafe { ioctl_ptr::<BCH_IOCTL_QUERY_ACCOUNTING_v2>(&self.ioctl_fd(), buf.as_mut_ptr())? };
            Ok(buf)
        })?;
        let hdr = buf.hdr();

        Ok(AccountingResult {
            capacity: hdr.capacity,
            used: hdr.used,
            online_reserved: hdr.online_reserved,
            free: hdr.free.to_vec(),
            free_now: hdr.free_now.to_vec(),
            entries: parse_accounting_entries(buf.trailing_bytes(hdr.accounting_u64s as usize * 8))?,
        })
    }

    fn query_accounting_v1(&self, types: DiskAccountingTypes) -> anyhow::Result<AccountingResult> {
        let buf = grow_on_erange(1 << 10, MAX_REPLY, |bytes| {
            let mut buf = IoctlBuf::<IoctlQueryAccounting>::with_trailing_bytes(bytes);
            buf.hdr_mut().accounting_u64s = (bytes / 8) as u32;
            buf.hdr_mut().accounting_types_mask = types;
            unsafe { ioctl_ptr::<BCH_IOCTL_QUERY_ACCOUNTING>(&self.ioctl_fd(), buf.as_mut_ptr())? };
            Ok(buf)
        })?;
        let hdr = buf.hdr();

        Ok(AccountingResult {
            capacity: hdr.capacity,
            used: hdr.used,
            online_reserved: hdr.online_reserved,
            free: Vec::new(),
            free_now: Vec::new(),
            entries: parse_accounting_entries(buf.trailing_bytes(hdr.accounting_u64s as usize * 8))?,
        })
    }
}

/// A reply bigger than this is a kernel that won't stop saying ERANGE:
/// per-inode accounting on a large filesystem is the most there is.
const MAX_REPLY: usize = 1 << 30;

/// The accounting keys of a QUERY_ACCOUNTING reply, one after another: each
/// checked against the bytes there are, an error if it doesn't fit or isn't
/// an accounting key - the kernel and us disagreeing about the reply.
fn parse_accounting_entries(data: &[u8]) -> anyhow::Result<Vec<AccountingEntry>> {
    // Kernels before disk_accounting_big_endian wrote the pos byte swapped
    let need_swab = bcachefs_kernel_version().is_some_and(|v| v < MetadataVersion::disk_accounting_big_endian);

    Entries::<AnyKey<Unvalidated>, Unvalidated>::new(data).checked()
        .map(|k| {
            let k = k.map_err(|e| anyhow!("QUERY_ACCOUNTING reply: {e}"))?;
            let a = k.arm::<Accounting>().ok_or_else(|| {
                anyhow!("QUERY_ACCOUNTING reply: a key of type {} at {}", k.k.type_, k.k.p)
            })?;

            let mut p = k.k.p;
            if need_swab {
                p.swab();
            }
            Ok(AccountingEntry { pos: DiskAccountingPos::from_bpos(p), counters: a.v().d.to_vec() })
        })
        .collect()
}
