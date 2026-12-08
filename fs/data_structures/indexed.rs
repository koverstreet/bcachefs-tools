// SPDX-License-Identifier: GPL-2.0

//! What's indexed as a slice is, but isn't one - a GapBuffer, a table in a
//! genradix: Index gives its elements, and this their number, and with it a
//! slice's methods that need no more.

use core::ops::Index;

pub trait Indexed: Index<usize> {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, i: usize) -> Option<&Self::Output> {
        (i < self.len()).then(|| &self[i])
    }

    /// As slice::partition_point(): the index of the first element @pred is
    /// false for, it being true for all those before and false for all those
    /// after.
    fn partition_point(&self, mut pred: impl FnMut(&Self::Output) -> bool) -> usize {
        let (mut base, mut size) = (0, self.len());
        while size > 0 {
            let half = size / 2;
            if pred(&self[base + half]) {
                base += half + 1;
                size -= half + 1;
            } else {
                size = half;
            }
        }
        base
    }
}

#[cfg(test)]
mod tests {
    use super::Indexed;
    use core::ops::Index;

    struct V(std::vec::Vec<u32>);

    impl Index<usize> for V {
        type Output = u32;

        fn index(&self, i: usize) -> &u32 {
            &self.0[i]
        }
    }

    impl Indexed for V {
        fn len(&self) -> usize {
            self.0.len()
        }
    }

    #[test]
    fn partition_point_matches_slices() {
        for n in 0..40 {
            let v = V((0..n).map(|i| i * 2).collect());
            for x in 0..2 * n + 2 {
                assert_eq!(v.partition_point(|&e| e < x), v.0.partition_point(|&e| e < x),
                           "n = {n}, x = {x}");
            }
        }
    }
}
