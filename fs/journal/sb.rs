// SPDX-License-Identifier: GPL-2.0

//! The superblock's journal buckets, per device: BCH_SB_FIELD_journal, a
//! bucket per entry, and journal_v2, which replaced it, a run of contiguous
//! buckets per entry. Both are validated as runs - v1's of one bucket.
//!
//! And each member's last_journal_bucket/_offset: where its journal was
//! writing at a clean shutdown, to resume from.

use core::ops::Range;
use crate::data_structures::sort::heapsort_by;
use crate::btree::bkey::ValidateFlags;
use crate::errcode::{BchError, Errcode};
use crate::format::{Sb, SbFieldJournal, SbFieldJournalV2};
use crate::fs::{Fs, FsFlag, SbLockGuard};
use crate::journal::buckets::{self, JournalBucketStage};
use crate::sb::{io::{sb_field_u64s, DevSbMut, SbFieldOps, SbState}, members::sb_member};
use crate::types::{Le32, Le64};
use crate::util::{alloc::Vec, vstructs::{Unvalidated, Validated}, Printbuf};
use crate::{prt, sb_err_on};
use pin_init::zeroed;

fn invalid() -> BchError {
    Errcode::invalid_sb_journal.into()
}

/// @runs are on the device and don't overlap - so they total no more than
/// its nbuckets, which members validation, first, has capped below u32.
fn runs_validate<S: SbState>(sb: &Sb<S>, mut runs: Vec<Range<u64>>, err: &mut Printbuf)
    -> Result<(), BchError>
{
    heapsort_by(&mut runs, |a, b| a.start.cmp(&b.start));

    let (Some(first), Some(last)) = (runs.first(), runs.last()) else {
        return Ok(());
    };
    let m = sb_member(sb, sb.dev_idx.into()).unwrap_or_else(zeroed);

    sb_err_on!(err, first.start == 0, invalid_sb_journal, "journal bucket at sector 0")?;

    sb_err_on!(err, first.start < m.first_bucket.get().into(), invalid_sb_journal,
               "journal bucket {} before first bucket {}", first.start, m.first_bucket.get())?;

    sb_err_on!(err, last.end > m.nbuckets.get(), invalid_sb_journal,
               "journal bucket {} past end of device (nbuckets {})", last.end - 1, m.nbuckets.get())?;

    if let Some(w) = runs.windows(2).find(|w| w[0].end > w[1].start) {
        prt!(err, "duplicate journal buckets in ranges {}-{}, {}-{}",
             w[0].start, w[0].end, w[1].start, w[1].end);
        return Err(invalid());
    }

    Ok(())
}

impl SbFieldOps for SbFieldJournal<Validated> {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldJournal<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        let runs = Vec::try_from_iter(f.buckets().iter().map(|b| b.get()..b.get().saturating_add(1)))?;
        runs_validate(sb, runs, err)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldJournal<Unvalidated>) {
        prt!(out, "Buckets: ");
        for b in f.buckets() {
            prt!(out, " {}", b.get());
        }
        prt!(out, "\n");
    }
}

impl SbFieldOps for SbFieldJournalV2<Validated> {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldJournalV2<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        let mut runs = Vec::with_capacity(f.d().len())?;
        for d in f.d() {
            let (start, nr) = (d.start.get(), d.nr.get());
            let Some(end) = start.checked_add(nr).filter(|&end| end > start) else {
                prt!(err, "journal buckets entry with bad nr: {start}+{nr}");
                return Err(invalid());
            };
            runs.push(start..end)?;
        }
        runs_validate(sb, runs, err)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldJournalV2<Unvalidated>) {
        prt!(out, "Buckets: ");
        for d in f.d() {
            prt!(out, " {}-{}", d.start.get(), d.start.get().wrapping_add(d.nr.get()));
        }
        prt!(out, "\n");
    }
}

/// A device's journal buckets, in ring order, to its superblock @dev_sb:
/// journal_v2, a run of contiguous buckets per entry, replacing v1.
///
/// v1 goes once v2 is written: deleting a field moves those after it down -
/// v2, if it was added after v1 - so v2 can't be written through a pointer
/// from before (C did: its entries landed v1's size past v2). And on failure,
/// the superblock is as it was.
pub(crate) fn buckets_to_sb(fs: &Fs, mut dev_sb: DevSbMut<'_>, buckets: &[u64]) -> Result<(), BchError> {
    if buckets.is_empty() {
        dev_sb.field_delete::<SbFieldJournal>();
        dev_sb.field_delete::<SbFieldJournalV2>();
        return Ok(());
    }

    let runs = || buckets.chunk_by(|a, b| a + 1 == *b);
    let u64s = sb_field_u64s::<SbFieldJournalV2>(runs().count());
    let Some(j) = dev_sb.field_resize::<SbFieldJournalV2>(u64s) else {
        return fs.throw(Errcode::ENOSPC_sb_journal);
    };

    for (d, run) in j.d_mut().iter_mut().zip(runs()) {
        d.start = Le64::new(run[0]);
        d.nr    = Le64::new(run.len() as u64);
    }

    dev_sb.field_delete::<SbFieldJournal>();
    Ok(())
}

/// At a clean mount, before the journal starts: rewrite journal_v2 sorted,
/// for devices where it isn't or a v1 field is left.
pub(crate) fn sb_journal_sort(fs: &Fs) -> Result<(), BchError> {
    assert!(fs.sb.clean.get());
    assert!(!fs.flags.get(FsFlag::rw));

    let mut sb = fs.sb_lock();
    let mut dirty = false;

    for ca in fs.online_members() {
        let Some(dev_sb) = fs.dev_sb_mut(&mut sb, &ca) else { continue };
        let Some(j) = dev_sb.sb().field::<SbFieldJournalV2>() else { continue };

        if !j.d().is_sorted_by_key(|d| d.start.get()) ||
           dev_sb.sb().field::<SbFieldJournal>().is_some() {
            // As C: if it fails, the superblock's as it was, and still valid
            let _ = buckets::sort(fs, dev_sb, &ca);
            dirty = true;
        }
    }

    if dirty { fs.write_super_ret(&mut sb) } else { Ok(()) }
}

pub fn journal_pos_from_member_info_set(fs: &Fs, sb: &mut SbLockGuard<'_>) {
    for ca in fs.members() {
        let ja = &ca.journal;
        let m = sb.fs_member_mut(ca.dev_idx.into());

        let cur = ca.with_journal_ring(|r| r.idx(JournalBucketStage::JOURNAL_BUCKET_cur));
        m.last_journal_bucket = Le32::new(cur);
        m.last_journal_bucket_offset = Le32::new(u32::from(ca.mi.bucket_size()) - ja.sectors_free.get());
    }
}

pub fn journal_pos_from_member_info_resume(fs: &Fs) {
    let sb = fs.sb_lock();
    let _not_rw = fs.not_rw();

    for ca in fs.members() {
        let m = sb_member(sb.sb(), ca.dev_idx.into()).unwrap_or_else(zeroed);

        let idx = m.last_journal_bucket.get();
        if idx < ca.journal.nr() {
            ca.with_journal_ring(|r| r.set_cur(idx));
        }
        let offset = m.last_journal_bucket_offset.get();
        let bucket_size = u32::from(ca.mi.bucket_size());
        if offset <= bucket_size {
            ca.journal.sectors_free.set(bucket_size - offset);
        }
    }
}
