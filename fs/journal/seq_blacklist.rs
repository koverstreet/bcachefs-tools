// SPDX-License-Identifier: GPL-2.0

//! Blacklisted journal sequence numbers.
//!
//! To guarantee order of btree updates after a crash, we need to detect when a
//! btree node entry (bset) is newer than the newest journal entry that was
//! successfully written, and ignore it - effectively ignoring any btree updates
//! that didn't make it into the journal.
//!
//! If we didn't do this, we might have two btree nodes, a and b, both with
//! updates that weren't written to the journal yet: if b was updated after a,
//! but b was flushed and not a - oops; on recovery we'll find that the updates
//! to b happened, but not the updates to a that happened before it.
//!
//! Ignoring bsets that are newer than the newest journal entry is always safe,
//! because everything they contain will also have been journalled - and must
//! still be present in the journal on disk until a journal entry has been
//! written _after_ that bset was written.
//!
//! To accomplish this, bsets record the newest journal sequence number they
//! contain updates for; then, on startup, the btree code queries the journal
//! code to ask "Is this sequence number newer than the newest journal entry? If
//! so, ignore it."
//!
//! When this happens, we must blacklist that journal sequence number: the
//! journal must not write any entries with that sequence number, and it must
//! record that it was blacklisted so that a) on recovery we don't think we have
//! missing journal entries and b) so that the btree code continues to ignore
//! that bset, until that btree node is rewritten.
//!
//! The blacklist is BCH_SB_FIELD_journal_seq_blacklist: ranges [start, end),
//! sorted and not overlapping.

use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use crate::btree::bkey::ValidateFlags;
use crate::data_structures::eytzinger::Eytzinger0;
use crate::errcode::{BchError, Errcode};
use crate::format::{Sb, SbFeatures, SbFieldType};
use crate::fs::{Fs, SbLockGuard};
use crate::journal::seq_blacklist_format::{JournalSeqBlacklistEntry,
    SbFieldJournalSeqBlacklist};
use crate::locking::Guard as _;
use crate::sb::io::{sb_field_u64s, SbFieldOps, SbResize};
use crate::types::Le64;
use crate::util::{rcu::RcuArray, vstructs::{Unvalidated, Validated}, Printbuf};
use crate::{field, message, sb_err_on};

type Section = SbFieldJournalSeqBlacklist<Validated>;

impl SbFieldOps for Section {
    fn validate(_sb: &Sb<Unvalidated>, f: &SbFieldJournalSeqBlacklist<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        for (i, e) in f.start().iter().enumerate() {
            let (start, end) = (e.start.get(), e.end.get());
            sb_err_on!(err, start >= end, invalid_sb_journal_seq_blacklist,
                       "entry {i} start >= end ({start} >= {end})")?;

            if let Some(next) = f.start().get(i + 1).filter(|n| end > n.start.get()) {
                write!(err, "entry {} out of order with next entry ({end} > {})", i + 1, next.start.get());
                return Err(Errcode::invalid_sb_journal_seq_blacklist.into());
            }
        }
        Ok(())
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldJournalSeqBlacklist<Unvalidated>) {
        out.join(" ", f.start(), |out, e| write!(out, "{}-{}", e.start.get(), e.end.get()));
        out.newline();
    }

    /// The table, below. A filesystem that's never blacklisted anything has
    /// no section: nothing's published, and lookups find nothing.
    fn to_cpu(fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        let Some(bl) = sb.field::<Section>() else { return Ok(()) };
        table_set(fs, sb, bl.start())
    }
}

/// The table, @ranges.
fn table_set(fs: &Fs, sb: &SbLockGuard<'_>, ranges: &[JournalSeqBlacklistEntry]) -> Result<(), BchError> {
    if ranges.is_empty() {
        return Ok(());
    }

    sb.writer::<field!(journal_seq_blacklist)>().rebuild(ranges.len(), |t| {
        for (t, e) in t.iter_mut().zip(ranges) {
            t.start = e.start.get();
            t.end   = e.end.get();
        }
        Eytzinger0::sort_by(t, |l, r| l.start.cmp(&r.start));
    }).map_err(|_| fs.err(Errcode::ENOMEM_blacklist_table_init))
}

// ── The table, in memory ─────────────────────────────────────────────────────
//
// c->journal_seq_blacklist: the section's ranges, in eytzinger order, looked up
// without a lock - from btree node reads, from journal entry open under
// j->lock, and from the journal read - under RCU. It's rebuilt under sb_lock,
// the writers' lock: from the superblock at mount, and when a range is added;
// a rebuild starts every range clean.
//
// The ranges recovery adds are in the table, for the btree node reads, but
// not in the superblock until the journal starts: nothing writes a seq they
// cover before then, and a recovery that fails before then leaves none behind.
//
// journal_ignore_blacklist, for a newest range covering entries we need -
// from a recovery that replayed from a stale flush entry - leaves it out of
// the table: the journal's start writes the section without it.
//
// That loses nothing gc needs: the only marks made before the last rebuild are
// the journal read's, on ranges of entries still on disk, which gc keeps
// anyway - their end is past oldest_seq_found_ondisk.

/// A blacklisted range, [start, end): dirty once a bset or journal entry in it
/// has been found, so gc keeps it.
#[derive(zerocopy_derive::FromZeros)]
pub struct BlacklistEntry {
    start: u64,
    end:   u64,
    dirty: AtomicBool,
}

pub type JournalSeqBlacklist = RcuArray<BlacklistEntry>;

#[cstruct_macros::incoherent]
impl JournalSeqBlacklist {
    /// Whether @seq is blacklisted - if @dirty, noting that something in its
    /// range was found, for gc.
    pub fn is_blacklisted(&self, seq: u64, dirty: bool) -> bool {
        self.with(|t| {
            let Some(e) = Eytzinger0::find_le_by(t, |e| e.start.cmp(&seq)).map(|i| &t[i]) else {
                return false;
            };
            if seq >= e.end {
                return false;
            }
            if dirty {
                e.dirty.store(true, Relaxed);
            }
            true
        })
    }

    /// The first blacklisted seq from @seq on: u64::MAX if there's none.
    pub fn next_blacklisted(&self, seq: u64) -> u64 {
        self.with(|t| {
            Eytzinger0::find_gt_by(t, |e| e.end.cmp(&seq)).map_or(u64::MAX, |i| seq.max(t[i].start))
        })
    }

    /// The first seq from @seq on that isn't blacklisted.
    pub fn next_nonblacklisted(&self, mut seq: u64) -> u64 {
        self.with(|t| {
            while let Some(i) = Eytzinger0::find_le_by(t, |e| e.start.cmp(&seq)).filter(|&i| t[i].end > seq) {
                seq = t[i].end;
            }
            seq
        })
    }

    /// The last blacklisted seq: 0 if there's none.
    pub fn last_blacklisted(&self) -> u64 {
        self.with(|t| Eytzinger0::of(t).last().map_or(0, |i| t[i].end - 1))
    }
}

impl Fs {
    /// JournalSeqBlacklist::is_blacklisted(), for the tools.
    pub fn journal_seq_is_blacklisted(&self, seq: u64, dirty: bool) -> bool {
        self.journal_seq_blacklist.is_blacklisted(seq, dirty)
    }

    /// Blacklist [@start, @end) in the table, merged with the ranges it
    /// overlaps or touches.
    pub fn journal_seq_blacklist_add(&self, start: u64, end: u64) -> Result<(), BchError> {
        let sb = self.sb_lock();
        let bl = &self.journal_seq_blacklist;
        let touches = |e: &BlacklistEntry| e.start <= end && start <= e.end;
        let (nr, merged) = bl.with(|t| {
            t.iter().filter(|e| touches(e))
                .fold((t.len() + 1, start..end), |(nr, m), e| (nr - 1, m.start.min(e.start)..m.end.max(e.end)))
        });

        sb.writer::<field!(journal_seq_blacklist)>().rebuild(nr, |t| {
            bl.with(|old| {
                let kept = old.iter().filter(|e| !touches(e)).map(|e| e.start..e.end);
                for (t, r) in t.iter_mut().zip(kept.chain([merged])) {
                    (t.start, t.end) = (r.start, r.end);
                }
            });
            Eytzinger0::sort_by(t, |l, r| l.start.cmp(&r.start));
        }).map_err(|_| self.err(Errcode::ENOMEM_blacklist_table_init))
    }

    /// The table into the superblock, and written, if they differ: by the
    /// journal's start, before the journal can write a seq it covers.
    pub(crate) fn journal_seq_blacklist_write(&self) -> Result<(), BchError> {
        let mut sb = self.sb_lock();
        let bl = &self.journal_seq_blacklist;
        let section = sb.field::<Section>().map_or(&[][..], |f| f.start());
        let nr = bl.with(|t| t.len());
        if bl.with(|t| nr == section.len() && Eytzinger0::of(t).iter().zip(section)
                   .all(|(i, e)| t[i].start == e.start.get() && t[i].end == e.end.get())) {
            return Ok(());
        }

        if nr == 0 {
            self.sb_resize(&mut sb).field_delete(SbFieldType::journal_seq_blacklist);
        } else {
            let mut sb = self.sb_resize(&mut sb);
            let Some(f) = sb.field_resize::<Section>(sb_field_u64s::<Section>(nr)) else {
                return self.throw(Errcode::ENOSPC_sb_journal_seq_blacklist);
            };
            bl.with(|t| for (e, i) in f.start_mut().iter_mut().zip(Eytzinger0::of(t).iter()) {
                *e = JournalSeqBlacklistEntry { start: Le64::new(t[i].start), end: Le64::new(t[i].end) };
            });
            sb.sb_mut().features |= SbFeatures::journal_seq_blacklist_v3;
        }
        self.write_super_ret(&mut sb)
    }
}

/// At mount: the section's ranges - but the newest, with
/// journal_ignore_blacklist.
pub fn blacklist_table_initialize(fs: &Fs) -> Result<(), BchError> {
    let sb = fs.sb_lock();
    let Some(bl) = sb.field::<Section>() else { return Ok(()) };
    let newest = usize::from(fs.opts.journal_ignore_blacklist.get());
    table_set(fs, &sb, &bl.start()[..bl.start().len() - newest])
}

/// At the end of recovery: drop the ranges nothing was found in that are
/// older than the journal on disk. Whether the section changed. The table
/// isn't rebuilt: it keeps them, harmlessly, until the next mount.
pub(crate) fn blacklist_entries_gc(fs: &Fs, guard: &mut SbLockGuard<'_>) -> bool {
    let mut sb = fs.sb_resize(guard);
    let Some(f) = sb.field_mut::<Section>() else { return false };
    let bl = f.start_mut();
    let nr = bl.len();

    let oldest = fs.journal.oldest_seq_found_ondisk.get();
    let new_nr = fs.journal_seq_blacklist.with(|t| {
        assert_eq!(t.len(), nr, "blacklist table out of sync with the superblock");

        let mut new_nr = 0;
        // in order, the section's order
        for (src, i) in Eytzinger0::of(t).iter().enumerate() {
            let e = &t[i];
            assert!(e.start == bl[src].start.get() && e.end == bl[src].end.get(),
                    "blacklist table out of sync with the superblock");

            if e.dirty.load(Relaxed) || e.end >= oldest {
                bl[new_nr] = bl[src];
                new_nr += 1;
            }
        }
        new_nr
    });

    if new_nr == nr {
        return false;
    }

    fs.log().verbose(message!("nr blacklist entries was {nr}, now {new_nr}"));

    if new_nr == 0 {
        sb.field_delete(SbFieldType::journal_seq_blacklist);
    } else {
        let shrunk = sb.field_resize::<Section>(sb_field_u64s::<Section>(new_nr)).is_some();
        assert!(shrunk, "shrinking the blacklist section failed");
    }
    true
}
