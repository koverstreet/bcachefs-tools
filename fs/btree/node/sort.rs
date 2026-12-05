// SPDX-License-Identifier: GPL-2.0

use core::cmp::Ordering;
use core::mem::offset_of;
use core::ops::Range;
use crate::btree::bkey::{self, BKEY_FORMAT_CURRENT, BKEY_U64S, BkeyP};
use crate::btree::cache::Bounce;
use crate::btree::node::bset::{BsetTreeEntry, MAX_BSETS};
use crate::btree::node::iter::KeyIter;
use crate::btree::node::keys::{key_at, keys_in, Keys, KeysMut};
use crate::btree::node::{BtreeNode, BtreeNrKeys, NodeContents, NodeMeta};
use crate::btree::path::{LockedNode, Write};
use crate::data_structures::array_vec::ArrayVec;
use crate::format::{btree_node, BtreeNodeEntry, KEY_FORMAT_LOCAL_BTREE};
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::os::kernel::{copy_u64s_small, local_clock, mem_alloc_profiling_enabled, move_u64s_down};
use crate::types::Le64;
use crate::util::alloc::Box;
use crate::util::mempool::Mempool;
use crate::util::time_stats::TimeStat;
use crate::util::vstructs::{plain_bytes, Head};
use cstruct_macros::{bch_enum, Plain};

/// [k, end), offsets into the node's buffer: u32s, as the unwritten whiteouts
/// run to its end, past a 512k node's last u16.
#[repr(C)]
#[derive(Clone, Copy, Default, Plain, ::pin_init::Zeroable)]
pub struct SortRun {
    pub k:   u32,
    pub end: u32,
}

impl SortRun {
    /// None for an empty run: nothing to merge.
    fn of(keys: Range<usize>) -> Option<Self> {
        (!keys.is_empty()).then(|| Self { k: keys.start as u32, end: keys.end as u32 })
    }
}

/// The runs a node write merges: its bsets not yet written, and its
/// unwritten whiteouts.
#[derive(Default)]
pub struct WriteSortRuns(ArrayVec<SortRun, { MAX_BSETS as usize + 1 }>);

impl WriteSortRuns {
    /// The node's keys at offsets @keys, to merge.
    pub fn add(&mut self, keys: Range<usize>) {
        self.0.extend(SortRun::of(keys));
    }
}

/// The runs a node read merges, in a fill_iter element: room for a run per
/// block of the node, twice over.
pub struct SortRuns<'p> {
    buf:  Box<[SortRun], &'p Mempool<[SortRun]>>,
    used: usize,
}

impl<'p> SortRuns<'p> {
    pub fn new(fs: &'p Fs) -> Self {
        let pool = &fs.btree.fill_iter;
        let _noio = MemallocFlags::noio();
        let buf = Box::try_zeroed_slice_in(pool.element_size() / size_of::<SortRun>(), pool)
            .expect("a pool's allocation: it waits for an element");
        Self { buf, used: 0 }
    }

    fn runs(&mut self) -> &mut [SortRun] {
        &mut self.buf
    }

    /// The node's keys at offsets @keys, to merge.
    pub fn add(&mut self, keys: Range<usize>) {
        let used = self.used;
        let runs = self.runs();
        assert!(used < runs.len(), "adding to a node read's sort of {} runs, full", runs.len());

        if let Some(run) = SortRun::of(keys) {
            runs[used] = run;
            self.used += 1;
        }
    }

    /// Its runs of @keys merged into @dst, overlapping keys fixed: the u64s
    /// written, and the keys' accounting. Sets each key's needs_whiteout:
    /// they're all on disk.
    pub fn key_sort_fix_overlapping(&mut self, keys: &Keys<'_>, dst: &mut [u64]) -> (usize, BtreeNrKeys) {
        let used = self.used;
        let mut nr = BtreeNrKeys::default();

        /*
         * If keys compare equal, compare by pointer order:
         */
        let u64s = Merge::new(keys, &mut self.runs()[..used], |l, _, r, _| l.cmp(&r))
            .unique(|_, k| !k.key_type().is_deleted())
            .fold(0, |out, (_, k)| {
                nr.account_key_add(0, k);
                copy_key(dst, out, k, |k| set_needs_whiteout(k, true))
            });

        (u64s, nr)
    }
}

#[bch_enum(closed)]
#[repr(u32)]
pub enum CompactMode {
    COMPACT_LAZY,
    COMPACT_ALL,
}

pub(super) const NODE_U64S: usize = size_of::<Head<btree_node>>() / size_of::<u64>();
const ENTRY_U64S: usize = size_of::<Head<BtreeNodeEntry>>() / size_of::<u64>();
const ENTRY_KEYS: usize = offset_of!(Head<BtreeNodeEntry>, keys) / size_of::<u64>();

/// Runs of keys, merged: by position, then by @tie_break - of each key's
/// offset and key.
struct Merge<'a, T> {
    keys:      &'a Keys<'a>,
    /// The runs not yet at their ends.
    sets:      &'a mut [SortRun],
    tie_break: T,
}

impl<'a, T: Fn(usize, &BkeyP, usize, &BkeyP) -> Ordering> Merge<'a, T> {
    #[inline]
    fn new(keys: &'a Keys<'a>, sets: &'a mut [SortRun], tie_break: T) -> Self {
        assert!(sets.iter().all(|s| s.end as usize <= keys.buf.len()), "a sort's run past the keys it has");
        let mut iter = Merge { keys, sets, tie_break };

        iter.sort();
        iter
    }

    #[inline]
    fn key_at(&self, at: usize) -> &'a BkeyP {
        key_at(self.keys.buf, at)
    }

    #[inline(always)]
    fn key_cmp(&self, l: usize, r: usize) -> Ordering {
        let (lk, rk) = (self.key_at(l), self.key_at(r));

        self.keys.contents().cmp_packed_inlined(lk, rk).then((self.tie_break)(l, lk, r, rk))
    }

    #[inline(always)]
    fn sift(&mut self, from: usize) {
        let mut i = from;

        while i + 1 < self.sets.len() &&
              self.key_cmp(self.sets[i].k as usize, self.sets[i + 1].k as usize).is_gt() {
            self.sets.swap(i, i + 1);
            i += 1;
        }
    }

    #[inline]
    fn sort(&mut self) {
        for i in (0..self.sets.len()).rev() {
            self.sift(i);
        }
    }

    #[inline]
    fn peek(&self) -> Option<usize> {
        self.sets.first().map(|s| s.k as usize)
    }

    #[inline(always)]
    fn advance(&mut self) {
        let s = &mut self.sets[0];
        let k = s.k as usize + key_at(self.keys.buf, s.k as usize).u64s();

        invariant!(k <= s.end as usize);
        s.k = k as u32;

        if s.k == s.end {
            let sets = core::mem::take(&mut self.sets);
            sets.copy_within(1.., 0);
            let n = sets.len() - 1;
            self.sets = &mut sets[..n];
        } else {
            self.sift(0);
        }
    }

    /*
     * key_sort_cmp() ensures that when keys compare equal the older key
     * comes first; so if l->k compares equal to r->k then l->k is older
     * and should be dropped.
     */
    #[inline]
    fn should_drop_next_key(&self) -> bool {
        match &*self.sets {
            [l, r, ..] => self.keys.contents().cmp_packed_inlined(self.key_at(l.k as usize),
                                                              self.key_at(r.k as usize)).is_eq(),
            _ => false,
        }
    }

    /// The keys in order that @keep keeps, but those should_drop_next_key()
    /// drops: @keep first, the cheaper test.
    #[inline]
    fn unique(mut self, keep: impl Fn(usize, &BkeyP) -> bool) -> impl Iterator<Item = (usize, &'a BkeyP)> {
        core::iter::from_fn(move || loop {
            let at = self.peek()?;
            let k = self.key_at(at);
            let ret = keep(at, k) && !self.should_drop_next_key();

            self.advance();
            if ret {
                return Some((at, k));
            }
        })
    }
}

impl<'a, T: Fn(usize, &BkeyP, usize, &BkeyP) -> Ordering> Iterator for Merge<'a, T> {
    type Item = (usize, &'a BkeyP);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let at = self.peek()?;

        self.advance();
        Some((at, self.key_at(at)))
    }
}

/// The sorted keys fit their room: a sort only drops keys, and the room is as
/// big as its input.
#[inline(always)]
fn copy_key(dst: &mut [u64], out: usize, k: &BkeyP, f: impl FnOnce(&mut [u64])) -> usize {
    let src = k.as_slice();

    invariant!(out <= dst.len(), src.len() <= dst.len() - out);
    let dst = &mut dst[out..][..src.len()];

    copy_u64s_small(dst, src);
    f(dst);
    out + src.len()
}

fn set_needs_whiteout(k: &mut [u64], v: bool) {
    BkeyP::from_slice_mut(k).expect("a key just copied").set_needs_whiteout(v)
}

fn verify_no_dups(b: &NodeMeta, buf: &[u64], start: usize, end: usize) {
    if !cfg!(CONFIG_BCACHEFS_DEBUG) {
        return;
    }

    keys_in(buf, start, end).map(|(_, k)| { let Ok(u) = k.unpack(b); u }).reduce(|l, r| {
        assert!(l.p < r.start_pos(), "unwritten whiteouts out of order, or overlapping: {l}, then {r}");
        r
    });
}

fn sort_bkey_ptrs(keys: &Keys<'_>, ptrs: &mut [u64]) {
    let cmp = |l: u64, r: u64| keys.contents().cmp_packed(key_at(keys.buf, l as usize), key_at(keys.buf, r as usize));
    let (mut n, mut a) = (ptrs.len(), ptrs.len() / 2);

    if a == 0 {
        return;
    }

    /* Heap sort: see lib/sort.c: */
    loop {
        if a != 0 {
            a -= 1;
        } else {
            n -= 1;
            if n == 0 {
                break;
            }
            ptrs.swap(0, n);
        }

        let mut b = a;
        let (mut c, mut d);
        loop {
            c = 2 * b + 1;
            d = c + 1;
            if d >= n {
                break;
            }
            b = if cmp(ptrs[c], ptrs[d]).is_ge() { c } else { d };
        }
        if d == n {
            b = c;
        }

        while b != a && cmp(ptrs[a], ptrs[b]).is_ge() {
            b = (b - 1) / 2;
        }
        c = b;
        while b != a {
            b = (b - 1) / 2;
            ptrs.swap(b, c);
        }
    }
}

/// @keys' unwritten whiteouts sorted, in a bounce: None if there are none.
pub fn sort_whiteouts<'f>(fs: &'f Fs, keys: &Keys<'_>) -> Option<Bounce<'f>> {
    let u64s = keys.node().whiteout_u64s.get() as usize;

    if u64s == 0 {
        return None;
    }

    let mut bounce = Bounce::new(fs, u64s * size_of::<u64>());
    let buf = &mut bounce.u64s()[..u64s];

    {
        /*
         * One offset per whiteout, in the last u64s of the sorted keys' room:
         * no key is smaller, so copying in the nth key leaves the offsets
         * after it unwritten
         */
        let new = &mut *buf;
        let mut ptrs = u64s;

        for (k, _) in keys.unwritten_whiteouts() {
            ptrs -= 1;
            new[ptrs] = k as u64;
        }

        sort_bkey_ptrs(keys, &mut new[ptrs..]);

        let mut out = 0;
        for i in ptrs..u64s {
            let at = new[i] as usize;
            out = copy_key(new, out, key_at(keys.buf, at), |_| {});
        }
    }

    verify_no_dups(keys.contents(), buf, 0, u64s);
    Some(bounce)
}

fn should_compact_bset_lazy(nr: &BtreeNrKeys, set: usize, t: &BsetTreeEntry) -> bool {
    let total_u64s = t.u64s();
    let dead_u64s = total_u64s - nr.bset_u64s[set] as usize;

    dead_u64s > 64 && dead_u64s * 3 > total_u64s
}

fn should_compact_bset(b: &BtreeNode, contents: &NodeContents, set: usize, compacting: bool,
                       mode: CompactMode) -> bool {
    let t = &contents.set[set];

    if t.u64s() == contents.nr.bset_u64s[set] as usize {
        return false;
    }

    match mode {
        CompactMode::COMPACT_LAZY => should_compact_bset_lazy(&contents.nr, set, t) ||
            (compacting && !b.bset_written(set)),
        CompactMode::COMPACT_ALL  => true,
    }
}

pub fn drop_whiteouts(b: &BtreeNode, contents: &mut NodeContents, mode: CompactMode) -> bool {
    let write_block = b.written_end();
    let mut ret = false;

    for set in 0..contents.nsets as usize {
        let t = contents.set[set];
        /* the bset behind a pending write stays where that write can end on disk */
        let behind_pending = b.flags.prev_write_pending() && set + 1 == contents.nsets as usize;
        let moved = (set != 0 && !b.bset_written(set) && !behind_pending)
            .then(|| (t.data_offset as usize - ENTRY_KEYS, write_block.max(contents.set[set - 1].end_offset as usize)))
            .filter(|(src, dst)| src != dst);

        ret |= moved.is_some();

        let compact = should_compact_bset(b, contents, set, ret, mode);
        let mut keys = b.keys_mut(contents);

        if let Some((src, dst)) = moved {
            let u64s = ENTRY_U64S + if compact { 0 } else { t.u64s() };

            keys.buf.copy_within(src..src + u64s, dst);
            keys.set_bset(set, (dst + ENTRY_KEYS) as u16);
        }

        if !compact {
            continue;
        }

        let (mut k, end) = (t.first_offset() as usize, t.end_offset as usize);
        let first = keys.contents.sets()[set].first_offset() as usize;
        let mut out = first;

        while k != end {
            let key = key_at(keys.buf, k);
            let u64s = key.u64s();

            if !key.key_type().is_deleted() {
                move_u64s_down(keys.buf, k, u64s, out);
                out += u64s;
            } else {
                assert!(!key.needs_whiteout(), "dropping a whiteout at {k} that needs writing");
            }
            k += u64s;
        }

        let data_offset = keys.contents.sets()[set].data_offset;
        keys.bset_head_mut(data_offset).set_u64s(out - first);
        keys.set_bset_end(set);
        keys.contents.set_no_aux_tree(set);
        ret = true;
    }

    b.keys_mut(contents).verify_btree_nr_keys();

    build_aux_trees(b, contents);

    ret
}

pub fn btree_node_sort(fs: &Fs, b: &BtreeNode, contents: &mut NodeContents, start_idx: usize, end_idx: usize) {
    let shift = end_idx - start_idx - 1;
    let sorting_entire_node = start_idx == 0 && end_idx == contents.nsets as usize;
    let written = usize::from(b.flags.nr_written_bsets());

    assert!(end_idx <= written || start_idx >= written,
            "sorting bsets {start_idx}..{end_idx} of a node's {}, {written} of them written: written with unwritten",
            contents.nsets);

    let keys = b.keys(contents);
    let sets = &contents.sets()[start_idx..end_idx];
    let mut runs: ArrayVec<SortRun, { MAX_BSETS as usize }> = sets.iter()
        .filter(|t| t.u64s() != 0)
        .map(|t| SortRun { k: t.first_offset().into(), end: t.end_offset.into() })
        .collect();

    let bytes = if sorting_entire_node {
        b.buf_bytes()
    } else {
        (NODE_U64S + sets.iter().map(BsetTreeEntry::u64s).sum::<usize>()) * size_of::<u64>()
    };

    let mut out = Bounce::new(fs, bytes);

    let start_time = local_clock();

    /*
     * Main sort routine for compacting a btree node in memory: we always drop
     * whiteouts because any whiteouts that need to be written are in the unwritten
     * whiteouts area:
     */
    let room = &mut out.u64s()[NODE_U64S..];
    let u64s = Merge::new(&keys, &mut runs, |_, _, _, _| Ordering::Equal)
        .filter(|(_, k)| !k.key_type().is_deleted())
        .fold(0, |out, (_, k)| copy_key(room, out, k, |_| {}));

    if sorting_entire_node {
        fs.times.get(TimeStat::btree_node_sort as usize).update(start_time);
    }

    /* Make sure we preserve bset journal_seq: */
    let seq = (start_idx..end_idx).map(|i| keys.set(i).bset().journal_seq.get()).max().unwrap_or(0);
    let (start_offset, first) = (sets[0].data_offset, sets[0].first_offset() as usize);
    b.keys_mut(contents).bset_head_mut(start_offset).journal_seq = Le64::new(seq);

    if sorting_entire_node &&
       !mem_alloc_profiling_enabled() {
        /*
         * Our temporary buffer is the same size as the btree node's
         * buffer, we can just swap buffers instead of doing a big
         * memcpy()
         */
        out.u64s()[..NODE_U64S].copy_from_slice(&b.keys(contents).buf[..NODE_U64S]);
        out.swap(b, contents);
    } else {
        b.keys_mut(contents).buf[first..][..u64s].copy_from_slice(&out.u64s()[NODE_U64S..][..u64s]);
    }

    let nsets = contents.nsets as usize;
    contents.nr.bset_u64s[start_idx] += contents.nr.bset_u64s[start_idx + 1..end_idx].iter().sum::<u16>();
    contents.nr.bset_u64s.copy_within(end_idx..nsets, start_idx + 1);
    contents.set.copy_within(end_idx..nsets, start_idx + 1);
    contents.nsets -= shift as u8;
    let nsets = contents.nsets as usize;
    contents.nr.bset_u64s[nsets..].fill(0);
    if end_idx <= written {
        b.flags.set_nr_written_bsets((written - shift) as u8);
    }

    let mut keys = b.keys_mut(contents);
    keys.bset_head_mut(start_offset).set_u64s(u64s);
    keys.set_bset_end(start_idx);
    keys.contents.set_no_aux_tree(start_idx);

    drop(out);

    keys.verify_btree_nr_keys();
}

impl KeysMut<'_> {
    /// @k, a key of node @src's, at @out in set 0 - copied, or if @repack in
    /// this node's format, unpacked if it doesn't pack there - not needing a
    /// whiteout, and accounted: the u64s it takes.
    pub(crate) fn repack_key(&mut self, out: usize, src: &NodeMeta, k: &BkeyP, repack: bool) -> usize {
        let room = &mut self.buf[out..];

        if !repack {
            copy_key(room, 0, k, |_| {});
        } else {
            assert!(room.len() >= BKEY_U64S + k.val_u64s(&src.format),
                    "repacking a {} u64 key into a node with {} u64s left", k.u64s(), room.len());

            let k_f = if k.is_packed() { &src.format } else { &BKEY_FORMAT_CURRENT };
            if bkey::transform(&self.contents.format, room, k_f, k) {
                BkeyP::from_slice_mut(room).expect("a transformed key").set_format(KEY_FORMAT_LOCAL_BTREE as u8);
            } else {
                k.unpack_into(src, room);
            }
        }

        let k = BkeyP::from_slice_mut(room).expect("a repacked key");
        k.set_needs_whiteout(false);

        let k = &*k;
        self.contents.nr.account_key_add(0, k);
        k.u64s()
    }
}

pub fn btree_sort_into(fs: &Fs, dst: &mut LockedNode<'_, BtreeNode, Write>, src: LockedNode<'_, BtreeNode>) {
    let start_time = local_clock();

    let nsets = dst.contents().nsets;
    assert!(nsets == 1, "sorting into a node with {nsets} bsets");

    let mut dst = dst.keys_mut();
    dst.contents.set_no_aux_tree(0);

    let src_contents = src.contents();
    let src_keys = src.keys(src_contents);
    let mut src_iter = KeyIter::default();
    src_iter.init_from_start(&src_keys);

    /* Sort + repack in a new format: */
    let repack = plain_bytes(&dst.contents.format) != plain_bytes(&src_contents.format);
    let t = dst.contents.sets()[0];
    let mut out = t.end_offset as usize;

    while let Some(i) = src_iter.peek(&src_keys) {
        out += dst.repack_key(out, src_contents, src_keys.key_at(i), repack);
        src_iter.advance(&src_keys);
    }

    dst.bset_head_mut(t.data_offset).set_u64s(out - t.first_offset() as usize);

    fs.times.get(TimeStat::btree_node_sort as usize).update(start_time);

    dst.set_bset_end(0);
    dst.verify_btree_nr_keys();
}

/*
 * We're about to add another bset to the btree node, so if there's currently
 * too many bsets - sort some of them together:
 */
pub fn btree_node_compact(fs: &Fs, b: &mut LockedNode<'_, BtreeNode, Write>) -> bool {
    let (b, contents) = (b.node(), b.contents_mut());
    let nsets = contents.nsets as usize;
    let unwritten_idx = usize::from(b.flags.nr_written_bsets()).min(nsets);
    let mut ret = false;

    for (start, end) in [(unwritten_idx, nsets), (0, unwritten_idx)] {
        if end - start > 1 {
            btree_node_sort(fs, b, contents, start, end);
            ret = true;
        }
    }
    ret
}

pub fn build_aux_trees(b: &BtreeNode, contents: &mut NodeContents) {
    let nsets = contents.nsets as usize;
    let mut keys = b.keys_mut(contents);

    for set in 0..nsets {
        keys.bset_build_aux_tree(set, !b.bset_written(set) && set + 1 == nsets);
    }
}

impl WriteSortRuns {
    /// Its runs of @keys merged into @dst, for the node write: the u64s
    /// written. Clears each key's needs_whiteout: it isn't written.
    pub fn sort_keys_keep_unwritten_whiteouts(&mut self, keys: &Keys<'_>, dst: &mut [u64]) -> usize {
        let runs = &mut self.0;
        let unwritten_whiteouts = keys.node().unwritten_whiteouts().start;

        /*
         * For sorting in the btree node write path: whiteouts not in the unwritten
         * whiteouts area are dropped, whiteouts in the unwritten whiteouts area are
         * dropped if overwritten by real keys:
         */
        Merge::new(keys, runs, |l, lk, r, rk| rk.key_type().is_deleted().cmp(&lk.key_type().is_deleted())
                                                  .then(l.cmp(&r)))
            .unique(|at, k| !(k.key_type().is_deleted() && at < unwritten_whiteouts))
            .fold(0, |out, (_, k)| copy_key(dst, out, k, |k| set_needs_whiteout(k, false)))
    }
}

pub fn btree_node_set_needs_whiteout(b: &mut LockedNode<'_, BtreeNode, Write>) {
    b.keys_mut().iter_mut().for_each(|k| k.set_needs_whiteout(true));
}

pub fn maybe_compact_whiteouts(b: &mut LockedNode<'_, BtreeNode, Write>) -> bool {
    let (b, contents) = (b.node(), b.contents_mut());
    let compact = contents.sets().iter().enumerate().any(|(set, t)| should_compact_bset_lazy(&contents.nr, set, t));

    compact && drop_whiteouts(b, contents, CompactMode::COMPACT_LAZY)
}
