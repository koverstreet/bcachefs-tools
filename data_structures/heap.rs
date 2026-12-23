// SPDX-License-Identifier: GPL-2.0

//! Heap order on a slice: each element is before its children by @before, and
//! the first is at index 0. @moved is told each element's new index as a sift
//! moves it, for a heap whose elements track their own index - a timer
//! base's, where a cancel removes a timer from the middle.

pub fn sift_down<T>(v: &mut [T], mut i: usize, before: &mut impl FnMut(&T, &T) -> bool,
                    moved: &mut impl FnMut(&T, usize)) {
    loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut first = i;
        if l < v.len() && before(&v[l], &v[first]) {
            first = l;
        }
        if r < v.len() && before(&v[r], &v[first]) {
            first = r;
        }
        if first == i {
            return;
        }
        v.swap(i, first);
        moved(&v[i], i);
        moved(&v[first], first);
        i = first;
    }
}

pub fn sift_up<T>(v: &mut [T], mut i: usize, before: &mut impl FnMut(&T, &T) -> bool,
                  moved: &mut impl FnMut(&T, usize)) {
    while i > 0 && before(&v[i], &v[(i - 1) / 2]) {
        let parent = (i - 1) / 2;
        v.swap(i, parent);
        moved(&v[i], i);
        moved(&v[parent], parent);
        i = parent;
    }
}
