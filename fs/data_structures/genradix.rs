// SPDX-License-Identifier: GPL-2.0

//! Generic radix trees/sparse arrays: GenRadix<T>, a sparse array of T,
//! allocated a node at a time and zeroed, whose entries never move once they
//! exist.
//!
//! The radix tree allocates a node of entries at a time, so entries may exist
//! that were never explicitly allocated - they will be initialized to all
//! zeroes. So an entry type is Zeroable, and says what its leaf is - a node's
//! worth of entries - with genradix_entry!().
//!
//! There's a tree per depth: tree d holds the leaves numbered below ARY^d
//! that tree d - 1 doesn't, under d levels of interior nodes. So an index is
//! as few steps away as its size needs, and no tree grows by moving its root
//! under a new one. A link is a OnceEither, to an interior node or a leaf:
//! set once, from any thread, then never moved.
//!
//! Allocating takes &mut - two callers allocating one index would otherwise
//! each hold a &mut T. SharedGenRadix, for one allocated from several threads
//! at once, has its entries shared.

use core::marker::PhantomData;
use core::ops::{Bound, Range, RangeBounds};
use core::ptr::NonNull;
use core::slice;
use crate::util::alloc::{AllocError, AllocGfp, Box, Flags, Global};
use crate::util::once_either::{Either, OnceEither};
use crate::util::thin::ThinBox;
use crate::util::vstructs::SelfSized;
use pin_init::{init_zeroed, Zeroable};

pub const NODE_SIZE: usize = 512;

const ARY: usize = NODE_SIZE / size_of::<usize>();
const ARY_SHIFT: usize = ARY.ilog2() as usize;

/* trees 0 to the depth a usize leaf number needs */
const ROOTS: usize = (usize::BITS as usize).div_ceil(ARY_SHIFT) + 1;

/// A GenRadix's entry type: Zeroable, as a node's entries are before anything
/// writes them, and its Leaf, genradix_entry!()'s - a node's worth.
pub trait Entry: Zeroable + Sized {
    type Leaf: AsRef<[Self]> + AsMut<[Self]> + Zeroable;
}

/// Each type, an Entry of a GenRadix: its leaf, as many as fit in a node.
#[macro_export]
macro_rules! genradix_entry {
    ($($t:ty),+ $(,)?) => {$(
        impl $crate::data_structures::genradix::Entry for $t {
            type Leaf = [$t; $crate::data_structures::genradix::NODE_SIZE / ::core::mem::size_of::<$t>()];
        }
    )+};
}

// genradix_entry!()'s, which can't size a generic leaf: a thin box is a
// pointer, whatever it holds - and the crate above it can't name an Option
impl<T: ?Sized + SelfSized> Entry for Option<ThinBox<T>> {
    type Leaf = [Self; NODE_SIZE / size_of::<NonNull<()>>()];
}

const fn per_leaf<T: Entry>() -> usize {
    let n = size_of::<T::Leaf>() / size_of::<T>();
    assert!(n > 0 && size_of::<T::Leaf>() == n * size_of::<T>(),
            "GenRadix: a leaf that isn't an array of entries, or an entry bigger than a node");
    n
}

/// A leaf: its entries, aligned so a link can say it's one.
#[repr(C, align(2))]
#[derive(Zeroable)]
struct Leaf<T: Entry>(T::Leaf);

#[repr(C)]
#[derive(Zeroable)]
struct Interior<T: Entry> {
    children: [Link<T>; ARY],
}

type Link<T> = OnceEither<Interior<T>, Leaf<T>>;

fn interior<I, L>(e: Either<I, L>) -> I {
    match e {
        Either::Left(i)  => i,
        Either::Right(_) => panic!("genradix: a leaf where an interior node goes"),
    }
}

fn leaf<I, L>(e: Either<I, L>) -> L {
    match e {
        Either::Right(l) => l,
        Either::Left(_)  => panic!("genradix: an interior node where a leaf goes"),
    }
}

/// Zeroed.
fn alloc_node<N: Zeroable>(gfp: Flags) -> Result<Box<N>, AllocError> {
    Box::init_in(init_zeroed(), Global.with_flags(gfp)).map(Box::into_unflagged)
}

/// Leaf @q's tree: the depth its number needs.
fn tree(q: usize) -> usize {
    ((usize::BITS - q.leading_zeros()) as usize).div_ceil(ARY_SHIFT)
}

/// @idx's leaf number, its place in the leaf, and its tree.
fn split<T: Entry>(idx: usize) -> (usize, usize, usize) {
    let q = idx / per_leaf::<T>();
    (q, idx % per_leaf::<T>(), tree(q))
}

fn index_range(r: impl RangeBounds<usize>) -> Range<usize> {
    let start = match r.start_bound() {
        Bound::Included(&s) => s,
        Bound::Excluded(&s) => s.saturating_add(1),
        Bound::Unbounded    => 0,
    };
    let end = match r.end_bound() {
        Bound::Included(&e) => e.saturating_add(1),
        Bound::Excluded(&e) => e,
        Bound::Unbounded    => usize::MAX,
    };
    start..end
}

/// The child of a node at @height that leaf @q is under.
fn child(q: usize, height: usize) -> usize {
    (q >> (ARY_SHIFT * (height - 1))) & (ARY - 1)
}

/// Nodes for get_or_alloc_preallocated(), allocated ahead of it - zeroed, as
/// genradix_alloc_node() - and freed if they're never taken: a leaf and an
/// interior node. An allocation that needs more takes what's there, and
/// fails for the rest only if it can't allocate them.
pub struct NewNode<T: Entry> {
    interior: Option<Box<Interior<T>>>,
    leaf:     Option<Box<Leaf<T>>>,
}

impl<T: Entry> NewNode<T> {
    pub const fn none() -> Self {
        NewNode { interior: None, leaf: None }
    }

    /// What's been taken, allocated again.
    pub fn alloc(&mut self) -> Result<(), AllocError> {
        if self.interior.is_none() {
            self.interior = Some(alloc_node(Flags::empty())?);
        }
        if self.leaf.is_none() {
            self.leaf = Some(alloc_node(Flags::empty())?);
        }
        Ok(())
    }

    fn interior(&mut self, gfp: Flags) -> Result<Box<Interior<T>>, AllocError> {
        self.interior.take().map_or_else(|| alloc_node(gfp), Ok)
    }

    fn leaf(&mut self, gfp: Flags) -> Result<Box<Leaf<T>>, AllocError> {
        self.leaf.take().map_or_else(|| alloc_node(gfp), Ok)
    }
}

/// The trees: GenRadix's and SharedGenRadix's, which differ in how they
/// allocate.
#[repr(transparent)]
#[derive(Zeroable)]
struct Trees<T: Entry> {
    roots: [Link<T>; ROOTS],
}

impl<T: Entry> Trees<T> {
    fn get(&self, idx: usize) -> Option<&T> {
        let (q, r, d) = split::<T>(idx);
        let mut link = self.roots.get(d)?;
        for h in (1..=d).rev() {
            link = &interior(link.get()?).children[child(q, h)];
        }
        Some(&leaf(link.get()?).0.as_ref()[r])
    }

    fn get_mut(&mut self, idx: usize) -> Option<&mut T> {
        let (q, r, d) = split::<T>(idx);
        let mut link = self.roots.get_mut(d)?;
        for h in (1..=d).rev() {
            link = &mut interior(link.get_mut()?).children[child(q, h)];
        }
        Some(&mut leaf(link.get_mut()?).0.as_mut()[r])
    }

    /// @idx, allocating its nodes, zeroed, if they haven't been - from @spare
    /// first, then with @gfp.
    fn get_or_alloc(&mut self, idx: usize, spare: &mut NewNode<T>, gfp: Flags) -> Result<&mut T, AllocError> {
        let (q, r, d) = split::<T>(idx);
        let mut link = self.roots.get_mut(d).ok_or(AllocError)?;
        for h in (1..=d).rev() {
            link = &mut interior(link.get_mut_or_set_left(|| spare.interior(gfp))?).children[child(q, h)];
        }
        Ok(&mut leaf(link.get_mut_or_set_right(|| spare.leaf(gfp))?).0.as_mut()[r])
    }

    /// get_or_alloc(), by &self: what another thread allocated first is
    /// taken, and what lost to it freed.
    fn alloc_shared(&self, idx: usize, gfp: Flags) -> Result<(), AllocError> {
        let (q, _, d) = split::<T>(idx);
        let mut link = self.roots.get(d).ok_or(AllocError)?;
        for h in (1..=d).rev() {
            let e = match link.get() {
                Some(e) => e,
                None    => link.get_or_set_left(alloc_node(gfp)?).0,
            };
            link = &interior(e).children[child(q, h)];
        }
        match link.get() {
            Some(e) => leaf(e),
            None    => leaf(link.get_or_set_right(alloc_node(gfp)?).0),
        };
        Ok(())
    }

    fn range<const REV: bool>(&self, r: Range<usize>) -> impl Iterator<Item = (usize, &T)> + '_ {
        Iter::<T, _, _, REV>::new(move |d| self.roots.get(d), r)
    }

    fn leaves(&self, r: Range<usize>) -> impl Iterator<Item = &[T]> + '_ {
        let mut it = Iter::<T, _, _, false>::new(move |d| self.roots.get(d), r);
        core::iter::from_fn(move || {
            it.next_leaf()?;
            it.leaf.take().map(|(_, entries)| entries.as_slice())
        })
    }

    fn range_mut<const REV: bool>(&mut self, r: Range<usize>) -> impl Iterator<Item = (usize, &mut T)> + '_ {
        Iter::<T, _, _, REV>::new(self.roots_mut(), r)
    }

    /// The roots, for a mutable walk to descend from each time it moves to the
    /// next leaf. This goes through a pointer because the entries the walk
    /// already returned are still borrowed - but a descent only touches
    /// interior nodes and the new leaf, never those entries.
    fn roots_mut<'a>(&'a mut self) -> impl FnMut(usize) -> Option<&'a mut Link<T>> + 'a {
        let roots = NonNull::from(&mut self.roots);
        move |d| unsafe { (*roots.as_ptr()).get_mut(d) }
    }
}

/// A link, shared or not: what a walk opens it to.
trait Access<'a>: Sized {
    type Entry;
    type Links: Iterator<Item = Self>;
    type Entries: DoubleEndedIterator<Item = Self::Entry> + ExactSizeIterator;

    fn open(self) -> Option<Either<Self::Links, Self::Entries>>;
}

impl<'a, T: Entry> Access<'a> for &'a Link<T> {
    type Entry = &'a T;
    type Links = slice::Iter<'a, Link<T>>;
    type Entries = slice::Iter<'a, T>;

    fn open(self) -> Option<Either<Self::Links, Self::Entries>> {
        Some(match self.get()? {
            Either::Left(i)  => Either::Left(i.children.iter()),
            Either::Right(l) => Either::Right(l.0.as_ref().iter()),
        })
    }
}

impl<'a, T: Entry> Access<'a> for &'a mut Link<T> {
    type Entry = &'a mut T;
    type Links = slice::IterMut<'a, Link<T>>;
    type Entries = slice::IterMut<'a, T>;

    fn open(self) -> Option<Either<Self::Links, Self::Entries>> {
        Some(match self.get_mut()? {
            Either::Left(i)  => Either::Left(i.children.iter_mut()),
            Either::Right(l) => Either::Right(l.0.as_mut().iter_mut()),
        })
    }
}

fn step<I: DoubleEndedIterator, const REV: bool>(it: &mut I) -> Option<I::Item> {
    if REV { it.next_back() } else { it.next() }
}

/// Every entry of each allocated leaf, written or not, with its index in
/// @range: in index order, or in reverse if @REV. Like C's genradix_iter, it
/// finds each leaf by walking down from the roots; it keeps only the current
/// leaf, its entries cut to the range - so a step within it is inline, and
/// only moving to the next leaf is a call.
struct Iter<'a, T: Entry, A: Access<'a>, R, const REV: bool> {
    roots: R,
    /* the leaf number to look at next: None past the last one */
    next:  Option<usize>,
    /* the current leaf's entries in range, and the index of the one it yields next */
    leaf:  Option<(usize, A::Entries)>,
    range: Range<usize>,
    _t:    PhantomData<&'a T>,
}

impl<'a, T: Entry, A: Access<'a>, R: FnMut(usize) -> Option<A>, const REV: bool> Iter<'a, T, A, R, REV> {
    fn new(roots: R, range: Range<usize>) -> Self {
        let first = if REV { range.end.checked_sub(1) } else { Some(range.start) };
        let next = first.filter(|_| !range.is_empty()).map(|i| i / per_leaf::<T>());
        Iter { roots, next, leaf: None, range, _t: PhantomData }
    }

    /// The first allocated leaf numbered @q or after (before, if @REV), and
    /// its number.
    fn seek(&mut self, mut q: usize) -> Option<(usize, A::Entries)> {
        'from_root: loop {
            let d = tree(q);
            let (mut link, mut h) = ((self.roots)(d)?, d);
            loop {
                let Some(e) = link.open() else {
                    // nothing here: skip this link's subtree - if it's a
                    // tree's root, to the next or previous tree
                    let shift = (ARY_SHIFT * h) as u32;
                    let first = q.checked_shr(shift).and_then(|f| f.checked_shl(shift)).unwrap_or(0);
                    q = match (REV, h == d && d > 0) {
                        (false, _)    => first.checked_add(1usize.checked_shl(shift)?)?,
                        (true, false) => first.checked_sub(1)?,
                        (true, true)  => (1 << (ARY_SHIFT * (d - 1))) - 1,
                    };
                    continue 'from_root;
                };
                if h == 0 {
                    return Some((q, leaf(e)));
                }
                link = interior(e).nth(child(q, h)).expect("an interior node's child");
                h -= 1;
            }
        }
    }
}

impl<'a, T: Entry, A: Access<'a>, R: FnMut(usize) -> Option<A>, const REV: bool> Iterator for Iter<'a, T, A, R, REV> {
    type Item = (usize, A::Entry);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((i, entries)) = &mut self.leaf
                && let Some(e) = step::<_, REV>(entries)
            {
                let at = *i;
                *i = if REV { at.wrapping_sub(1) } else { at.wrapping_add(1) };
                return Some((at, e));
            }
            self.next_leaf()?;
        }
    }
}

impl<'a, T: Entry, A: Access<'a>, R: FnMut(usize) -> Option<A>, const REV: bool> Iter<'a, T, A, R, REV> {
    /// The next allocated leaf with entries in range, cut to them: None past
    /// the last.
    #[inline(never)]
    fn next_leaf(&mut self) -> Option<()> {
        self.leaf = None;
        let (q, mut entries) = self.seek(self.next?)?;
        self.next = if REV { q.checked_sub(1) } else { q.checked_add(1) };

        let base = q * per_leaf::<T>();
        let end = base.saturating_add(per_leaf::<T>());
        let (lo, hi) = (self.range.start.max(base), self.range.end.min(end));
        if lo >= hi {
            self.next = None;
            return None;
        }
        if lo > base {
            entries.nth(lo - base - 1);
        }
        if hi < end {
            entries.nth_back(end - hi - 1);
        }
        self.leaf = Some((if REV { hi - 1 } else { lo }, entries));
        Some(())
    }
}

/// A sparse array of T, allocated by &mut.
#[repr(transparent)]
#[derive(Zeroable)]
pub struct GenRadix<T: Entry>(Trees<T>);

impl<T: Entry> GenRadix<T> {
    /// The entry at @idx - None if its node was never allocated: as
    /// genradix_ptr().
    #[inline]
    pub fn get(&self, idx: usize) -> Option<&T> {
        self.0.get(idx)
    }

    #[inline]
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut T> {
        self.0.get_mut(idx)
    }

    /// The entry at @idx, allocating its node - zeroed - if it hasn't been:
    /// as genradix_ptr_alloc().
    #[inline]
    pub fn get_or_alloc(&mut self, idx: usize) -> Result<&mut T, AllocError> {
        self.0.get_or_alloc(idx, &mut NewNode::none(), Flags::empty())
    }

    /// get_or_alloc(), from @node first, then with @gfp: as
    /// genradix_ptr_alloc_preallocated(), for a caller that allocates as it
    /// needs to outside a lock, and retries under it.
    #[inline]
    pub fn get_or_alloc_preallocated(&mut self, idx: usize, node: &mut NewNode<T>, gfp: Flags)
        -> Result<&mut T, AllocError>
    {
        self.0.get_or_alloc(idx, node, gfp)
    }

    /// The entries at the indices in @r, with their indices - every entry of
    /// each allocated node, written or not: as genradix_for_each_from().
    pub fn range(&self, r: impl RangeBounds<usize>) -> impl Iterator<Item = (usize, &T)> {
        self.0.range::<false>(index_range(r))
    }

    /// range()'s entries a leaf at a time, each cut to @r: for a walk with
    /// nothing to do per entry but look at it.
    pub fn leaves(&self, r: impl RangeBounds<usize>) -> impl Iterator<Item = &[T]> {
        self.0.leaves(index_range(r))
    }

    /// range(), last first: as genradix_for_each_reverse().
    pub fn range_rev(&self, r: impl RangeBounds<usize>) -> impl Iterator<Item = (usize, &T)> {
        self.0.range::<true>(index_range(r))
    }

    pub fn range_mut(&mut self, r: impl RangeBounds<usize>) -> impl Iterator<Item = (usize, &mut T)> {
        self.0.range_mut::<false>(index_range(r))
    }

    pub fn range_rev_mut(&mut self, r: impl RangeBounds<usize>) -> impl Iterator<Item = (usize, &mut T)> {
        self.0.range_mut::<true>(index_range(r))
    }

    /// Free every node: as genradix_free(). Empty after, as a new one is.
    pub fn free(&mut self) {
        self.0 = Zeroable::zeroed();
    }
}

/// A GenRadix allocated through shared references, from several threads at
/// once: a link is set once, by whichever thread gets there first, and a node
/// never moves. Its entries are shared, then: what changes one is its own - a
/// lock in it, atomics, a LockedBy.
#[repr(transparent)]
#[derive(Zeroable)]
pub struct SharedGenRadix<T: Entry>(Trees<T>);

impl<T: Entry> SharedGenRadix<T> {
    /// Empty: as genradix_init().
    pub fn new() -> Self {
        Zeroable::zeroed()
    }

    /// Free every node, before drop: empty after, as new. As genradix_free().
    ///
    /// # Safety
    /// Nothing is using it, nor any entry it handed out.
    pub unsafe fn free(&self) {
        for r in &self.0.roots {
            drop(unsafe { r.take_shared() });
        }
    }

    /// Allocate @idx's node, zeroed, if it hasn't been - as
    /// genradix_ptr_alloc(), without the entry.
    #[inline]
    pub fn prealloc(&self, idx: usize) -> Result<(), AllocError> {
        self.0.alloc_shared(idx, Flags::empty())
    }

    /// Every entry below @nr allocated, zeroed, if it hasn't been - as
    /// genradix_prealloc(): prealloc() of one entry in each node.
    pub fn prealloc_n(&self, nr: usize) -> Result<(), AllocError> {
        (0..nr).step_by(per_leaf::<T>()).try_for_each(|idx| self.prealloc(idx))
    }

    /// The entry at @idx - None if its node was never allocated: as
    /// genradix_ptr().
    #[inline]
    pub fn get(&self, idx: usize) -> Option<&T> {
        self.0.get(idx)
    }

    /// GenRadix::range(@idx..)'s.
    pub fn iter_from(&self, idx: usize) -> impl Iterator<Item = (usize, &T)> {
        self.0.range::<false>(idx..usize::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::{per_leaf, GenRadix, SharedGenRadix, ARY};

    crate::genradix_entry!(u64);

    /// Indices either side of each tree's start, and some way into it.
    fn indices() -> impl Iterator<Item = usize> {
        let per = per_leaf::<u64>();
        (0..5u32).flat_map(move |d| {
            let start = per * ARY.pow(d);
            [start - 1, start, start + 1, start * 3 + 7]
        })
    }

    #[test]
    fn get_and_walk() {
        let mut g: GenRadix<u64> = pin_init::Zeroable::zeroed();
        let mut want: Vec<usize> = indices().collect();
        crate::data_structures::sort::insertion_sort(&mut want);
        want.dedup();

        for &i in &want {
            *g.get_or_alloc(i).unwrap() = i as u64 + 1;
        }
        for &i in &want {
            assert_eq!(g.get(i).copied(), Some(i as u64 + 1), "get({i})");
        }

        // a walk sees every entry of each allocated leaf: the written ones
        // are ours, in order
        let fwd: Vec<usize> = g.range(..).filter(|(_, v)| **v != 0).map(|(i, v)| {
            assert_eq!(*v, i as u64 + 1);
            i
        }).collect();
        assert_eq!(fwd, want);

        let mut rev: Vec<usize> = g.range_rev(..).filter(|(_, v)| **v != 0).map(|(i, _)| i).collect();
        rev.reverse();
        assert_eq!(rev, want);

        for &start in &want {
            for &end in &want {
                let r = start..end;
                let expect: Vec<usize> = want.iter().copied().filter(|i| r.contains(i)).collect();
                let fwd: Vec<usize> = g.range(r.clone()).filter(|(_, v)| **v != 0).map(|(i, _)| i).collect();
                assert_eq!(fwd, expect, "range({r:?})");
                let mut rev: Vec<usize> = g.range_rev(r.clone()).filter(|(_, v)| **v != 0).map(|(i, _)| i).collect();
                rev.reverse();
                assert_eq!(rev, expect, "range_rev({r:?})");
                assert!(g.leaves(r.clone()).flatten().eq(g.range(r.clone()).map(|(_, v)| v)), "leaves({r:?})");
            }
        }

        for (i, v) in g.range_mut(..) {
            if *v != 0 {
                *v = i as u64 * 2;
            }
        }
        assert!(g.range_rev_mut(..).all(|(i, v)| *v == 0 || *v == i as u64 * 2));

        g.free();
        assert!(g.get(want[0]).is_none() && g.range(..).next().is_none());
    }

    #[test]
    fn shared() {
        let g: SharedGenRadix<u64> = SharedGenRadix::new();
        g.prealloc_n(per_leaf::<u64>() * ARY + 1).unwrap();
        assert!(g.get(per_leaf::<u64>() * ARY).is_some());
        assert!(g.get(per_leaf::<u64>() * ARY * 2).is_none());
        assert_eq!(g.iter_from(0).count(), per_leaf::<u64>() * (ARY + 1));
    }
}
