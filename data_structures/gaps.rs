// SPDX-License-Identifier: GPL-2.0

//! A range, as an iterator of range-shaped things covers it: with_gaps()
//! yields each item, and each gap before, between and after them, in order.
//!
//! The items are sorted and don't overlap. Those ending at or before where the
//! walk has got to are skipped, so the iterator can start anywhere before the
//! range. An item that covers the walk's position is yielded whole, and the
//! walk moves to its end - past the range's end, possibly, which ends it.

use core::iter::Peekable;
use core::ops::Range;

pub trait RangeShaped {
    type Idx: Copy + Ord;

    fn range(&self) -> Range<Self::Idx>;
}

impl<I: Copy + Ord> RangeShaped for Range<I> {
    type Idx = I;

    fn range(&self) -> Range<I> {
        self.clone()
    }
}

pub enum Segment<T: RangeShaped> {
    Item(T),
    Gap(Range<T::Idx>),
}

pub struct WithGaps<I: Iterator<Item: RangeShaped>> {
    items: Peekable<I>,
    pos:   <I::Item as RangeShaped>::Idx,
    end:   <I::Item as RangeShaped>::Idx,
}

impl<I: Iterator<Item: RangeShaped>> Iterator for WithGaps<I> {
    type Item = Segment<I::Item>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            return None;
        }

        while self.items.next_if(|i| i.range().end <= self.pos).is_some() {}

        if let Some(i) = self.items.next_if(|i| i.range().start <= self.pos) {
            self.pos = i.range().end;
            return Some(Segment::Item(i));
        }

        let to = self.items.peek().map_or(self.end, |i| i.range().start.min(self.end));
        let gap = self.pos..to;
        self.pos = to;
        Some(Segment::Gap(gap))
    }
}

pub trait WithGapsExt: Iterator<Item: RangeShaped> + Sized {
    fn with_gaps(self, within: Range<<Self::Item as RangeShaped>::Idx>) -> WithGaps<Self> {
        WithGaps { items: self.peekable(), pos: within.start, end: within.end }
    }
}

impl<I: Iterator<Item: RangeShaped>> WithGapsExt for I {}

#[cfg(test)]
mod tests {
    use super::{Segment, WithGapsExt};
    use std::ops::Range;

    fn walk(items: &[Range<u64>], within: Range<u64>) -> Vec<(bool, Range<u64>)> {
        items.iter().cloned().with_gaps(within).map(|s| match s {
            Segment::Item(r) => (true, r),
            Segment::Gap(r)  => (false, r),
        }).collect()
    }

    #[test]
    fn gap_then_item() {
        assert_eq!(walk(&[128..256], 0..256), [(false, 0..128), (true, 128..256)]);
    }

    #[test]
    fn items_and_gaps() {
        assert_eq!(walk(&[0..10, 20..30, 40..50], 5..45),
                   [(true, 0..10), (false, 10..20), (true, 20..30), (false, 30..40), (true, 40..50)]);
    }

    #[test]
    fn gap_at_end_and_skipped_items() {
        assert_eq!(walk(&[0..10, 10..20], 15..40), [(true, 10..20), (false, 20..40)]);
    }

    #[test]
    fn nothing() {
        assert_eq!(walk(&[], 0..8), [(false, 0..8)]);
        assert!(walk(&[0..8], 4..4).is_empty());
    }
}
