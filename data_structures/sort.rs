// SPDX-License-Identifier: GPL-2.0

//! A sort for the kernel stack. core's sort_unstable() is a quicksort with a
//! scratch buffer of elements in every level of its recursion: for a big
//! element - a backpointer key - a frame's 3.5k, and a few levels
//! overflow a 16k kernel stack. heapsort_by() is the kernel's sort(): in
//! place, no recursion, O(n log n), not stable.

use core::cmp::Ordering;
use core::mem;
use crate::heap::sift_down;

/// @v sorted by @cmp, as sort_unstable_by().
pub fn heapsort_by<T>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    let mut after = |l: &T, r: &T| cmp(l, r) == Ordering::Greater;
    for i in (0..v.len() / 2).rev() {
        sift_down(v, i, &mut after);
    }
    for end in (1..v.len()).rev() {
        v.swap(0, end);
        sift_down(&mut v[..end], 0, &mut after);
    }
}

/// heapsort_by(), bottom-up and by @is_less: for a hot sort of small elements
/// whose compare is cheapest as a less-than.
pub fn heapsort_by_lt<T: Copy>(v: &mut [T], mut is_less: impl FnMut(&T, &T) -> bool) {
    /* Building heap: sift down --a */
    for a in (0..v.len() / 2).rev() {
        sift_down_bottom_up(v, a, &mut is_less);
    }

    /* Sorting: Extract root to --n */
    let mut h = v;
    while let [root, .., last] = h {
        mem::swap(root, last);
        let n = h.len() - 1;
        h = &mut h[..n];
        sift_down_bottom_up(h, 0, &mut is_less);
    }
}

/*
 * Sift element at "a" down into heap.  This is the
 * "bottom-up" variant, which significantly reduces
 * calls to cmp_func(): we find the sift-down path all
 * the way to the leaves (one compare per level), each
 * node on it moving up a level, then backtrack to find
 * where to insert the target element.
 *
 * Because elements tend to sift down close to the leaves,
 * this uses fewer compares than doing two per level
 * on the way down.  (A bit more than half as many on
 * average, 3/4 worst-case.)
 */
#[inline(never)]
fn sift_down_bottom_up<T: Copy>(h: &mut [T], a: usize, is_less: &mut impl FnMut(&T, &T) -> bool) {
    let Some(&x) = h.get(a) else { return };
    let mut p = a;
    loop {
        let c = 2 * p + 1;
        let (c, child) = match h.get(c..) {
            Some([l, r, ..]) if is_less(l, r) => (c + 1, *r),
            Some([l, ..]) => (c, *l),
            _ => break,
        };
        let Some(node) = h.get_mut(p) else { break };
        *node = child;
        p = c;
    }

    /* Now backtrack from the leaf to the correct location for "a" */
    let Some(mut h) = h.get_mut(..=p) else { return };
    loop {
        let len = h.len();
        let (parents, path) = h.split_at_mut(len / 2);
        match (parents.last_mut(), path.last_mut()) {
            (Some(parent), Some(node)) if len > a + 1 && is_less(parent, &x) => {
                *node = *parent;
                h = parents;
            }
            (_, Some(node)) => {
                *node = x;
                break;
            }
            (_, None) => break,
        }
    }
}

/// @v sorted by @is_less, stably - of equal elements, the first first: an
/// insertion sort, for the few elements a device list or a skip list has. No
/// recursion and no scratch, as core's quicksort has; quadratic, so not for
/// a slice of unbounded length - heapsort_by()'s.
pub fn insertion_sort_by<T>(v: &mut [T], mut is_less: impl FnMut(&T, &T) -> bool) {
    for i in 1..v.len() {
        let mut at = i;
        while at > 0 && is_less(&v[at], &v[at - 1]) {
            v.swap(at, at - 1);
            at -= 1;
        }
    }
}

pub fn insertion_sort_by_key<T, K: Ord>(v: &mut [T], mut key: impl FnMut(&T) -> K) {
    insertion_sort_by(v, |a, b| key(a) < key(b))
}

pub fn insertion_sort<T: Ord>(v: &mut [T]) {
    insertion_sort_by(v, |a, b| a < b)
}

/// Vec::dedup_by(), on a slice: each element @same_bucket(it, kept) says
/// belongs with the last one kept is dropped - the callback can merge it in
/// first. The kept ones are moved to the front; their count is returned, to
/// truncate to.
pub fn dedup_by<T>(v: &mut [T], mut same_bucket: impl FnMut(&mut T, &mut T) -> bool) -> usize {
    if v.is_empty() {
        return 0;
    }

    let mut kept = 1;
    for i in 1..v.len() {
        let (head, tail) = v.split_at_mut(i);
        if !same_bucket(&mut tail[0], &mut head[kept - 1]) {
            v.swap(i, kept);
            kept += 1;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::{dedup_by, heapsort_by, heapsort_by_lt};

    // A wrong dedup is silent: node scan would merge or drop the wrong
    // replicas.
    #[test]
    fn dedup_by_keeps_the_first_of_each_run() {
        let mut v = [(1, 1), (1, 2), (2, 3), (3, 4), (3, 5), (3, 6), (4, 7)];
        let kept = dedup_by(&mut v, |a, kept| {
            let same = a.0 == kept.0;
            if same {
                kept.1 += a.1;
            }
            same
        });
        assert_eq!(&v[..kept], [(1, 3), (2, 3), (3, 15), (4, 7)]);
    }

    // A wrong sort is silent: the backpointer scan would just walk out of
    // order.
    #[test]
    fn heapsort_by_sorts() {
        let mut s: u64 = 1;
        for n in 0..200 {
            let mut v: Vec<u32> = (0..n).map(|_| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (s >> 40) as u32 % 50
            }).collect();
            let mut want = v.clone();
            super::insertion_sort_by(&mut want, |a, b| b < a);
            let mut w = v.clone();
            heapsort_by(&mut v, |a, b| b.cmp(a));
            assert_eq!(v, want, "n = {n}");
            heapsort_by_lt(&mut w, |a, b| b < a);
            assert_eq!(w, want, "heapsort_by_lt(), n = {n}");
        }
    }
}
