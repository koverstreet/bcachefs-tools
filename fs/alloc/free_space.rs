// SPDX-License-Identifier: GPL-2.0

//! Room on a device: its free buckets at a watermark, what each watermark
//! holds back, and whether more is coming.
//!
//! With none free, whether to wait is one question, space_coming(), for the
//! allocator, data updates, stripe repair and the stripe allocator; it wakes
//! copygc, if that's what's coming. Buckets waiting on discard are only for
//! a waiter to ask for, discards_await(): the discard worker flushes the
//! journal for them. Every bucket becoming free wakes freelist_events
//! (alloc_wake()), which the allocator waits on; reconcile, on that or a
//! copygc run's end.
//!
//! Still inconsistent:
//! - space_coming() counts discards and copygc, not gc_gens or invalidation,
//!   which bucket_alloc() kicks: for buckets about to come back, a write
//!   with a copy elsewhere commits degraded (alloc_should_bail()), and
//!   reconcile parks.
//! - alloc_wait_advanced() wants more than one free bucket, the rest one.
//! - Short for discards: bucket_alloc(), past what's available or a 128th
//!   of the device; going read-only and the rewind buffer,
//!   discard_free_target(); the write buffer flush, half that.
//! - Two reserves, buckets_reserved() and reserved_sectors;
//!   should_invalidate_buckets() holds back the larger.
//! - copygc's wait amount counts free and leaving sectors, not need_discard.

use crate::alloc::accounting_mem::MarkHeld;
use crate::alloc::buckets::DevUsage;
use crate::alloc::foreground::Watermark;
use crate::data::copygc;
use crate::format::DataType;
use crate::fs::Dev;
use core::sync::atomic::Ordering::Relaxed;

impl Dev {
    /// The buckets held back from allocations at @watermark - for those at
    /// the watermarks under it.
    pub fn buckets_reserved(&self, watermark: Watermark) -> u64 {
        let (some, btree) = (self.mi.nbuckets() >> 6, u64::from(self.nr_btree_reserve));

        match watermark {
            Watermark::stripe => 2 * some + 2 * btree,
            Watermark::normal => some + 2 * btree,
            Watermark::copygc => 2 * btree,
            Watermark::btree  => btree,
            Watermark::btree_copygc |
            Watermark::reclaim |
            Watermark::interior_updates => 0,
        }
    }

    /// Its free buckets in @usage, less the open ones and @watermark's
    /// reserve, at least 0.
    pub fn free_buckets_at(&self, usage: &DevUsage, watermark: Watermark) -> u64 {
        let open = self.nr_open[DataType::free].load(Relaxed);
        let free = usage.buckets[DataType::free];
        // wrapping, then clamped as signed: an underflow is 0
        (free.wrapping_sub(open.into()).wrapping_sub(self.buckets_reserved(watermark)) as i64).max(0) as u64
    }

    /// With none free in @usage at a watermark, whether more buckets are on
    /// their way here: copygc will run - woken - or there are buckets waiting
    /// on discard it's short enough to want, discards_wanted().
    pub(crate) fn space_coming(&self, usage: &DevUsage, mark: &impl MarkHeld) -> bool {
        let copygc = copygc::can_make_progress(self, mark);
        if copygc {
            self.fs().copygc_wakeup();
        }
        copygc || self.discards_wanted(usage)
    }

    /// What a discard commits its bucket free at: btree_copygc, which copygc
    /// needs to make progress; reclaim, past the journal's reserve too, once
    /// only the btree reserve is left - the write buffer flush and interior
    /// updates need the buckets back, and the journal waits on them.
    pub fn discard_watermark(&self) -> Watermark {
        if self.free_buckets_at(&self.usage_read_fast(), Watermark::copygc) == 0 {
            Watermark::reclaim
        } else {
            Watermark::btree_copygc
        }
    }

    /// The free buckets to keep ahead of discards: short of these, buckets
    /// waiting on discard are wanted now.
    pub fn discard_free_target(&self) -> u64 {
        self.buckets_reserved(Watermark::stripe) * 4
    }

    /// Its buckets waiting on discard, by @usage, that the discard worker can
    /// take: an open one isn't its till it's closed.
    pub fn discardable(&self, usage: &DevUsage) -> u64 {
        usage.buckets[DataType::need_discard].saturating_sub(self.nr_open[DataType::need_discard].load(Relaxed).into())
    }

    /// The buckets the journal rewind buffer may keep in need_discard: a
    /// percent of the device.
    pub fn rewind_buffer(&self) -> u64 {
        self.mi.nbuckets() * u64::from(self.fs().opts.journal_rewind_discard_buffer_percent.get()) / 100
    }

    /// How many it keeps by @usage: no more than it has free past
    /// discard_free_target().
    pub fn rewind_held(&self, usage: &DevUsage) -> u64 {
        self.rewind_buffer().min(usage.buckets[DataType::free].saturating_sub(self.discard_free_target()))
    }

    /// Whether, by @usage, it has buckets discardable() and is short of
    /// discard_free_target(): where the journal rewind buffer holds none of
    /// them back (calculate_discard_sectors_to_release()).
    pub fn discards_wanted(&self, usage: &DevUsage) -> bool {
        self.discardable(usage) != 0 && usage.buckets[DataType::free] < self.discard_free_target()
    }

    /// How many buckets it should invalidate: what it's short of a 32nd of
    /// its buckets free past what's held back - at most its cached buckets.
    ///
    /// Free counts the discardable() buckets the rewind buffer doesn't hold:
    /// an invalidated bucket goes need_discard, and without them nothing an
    /// invalidate does moves its own marks till the discards land.
    ///
    /// Held back is the reserve the free space accounting takes off,
    /// reserved_sectors - the device's share of the copygc reserve,
    /// gc_reserve_percent (recalc_capacity()) - or the stripe watermark's,
    /// where that's more. Invalidating is the cheapest way to free space,
    /// nothing moved: stopping short of reserved_sectors leaves no space
    /// writable now, with cached buckets sitting unreclaimed.
    pub fn should_invalidate_buckets(&self, u: &DevUsage) -> u64 {
        self.invalidate_shortfall(u, 0)
    }

    pub(crate) fn invalidate_to_stop_mark(&self, u: &DevUsage) -> u64 {
        self.invalidate_shortfall(u, self.mi.nbuckets() >> 6)
    }

    fn invalidate_shortfall(&self, u: &DevUsage, past_start: u64) -> u64 {
        let reserved = self.reserved_sectors.get().div_ceil(self.mi.bucket_size().into())
            .max(self.buckets_reserved(Watermark::stripe));
        let want_free = reserved + (self.mi.nbuckets() >> 5) + past_start;
        let free = u.buckets[DataType::free] + self.discardable(u).saturating_sub(self.rewind_held(u));
        let cached = u.buckets[DataType::cached] as i64;
        (want_free as i64 - free as i64).clamp(0, cached) as u64
    }
}
