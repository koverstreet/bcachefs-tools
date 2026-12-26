// SPDX-License-Identifier: GPL-2.0

/* DOC(auxiliary-search-trees)
 *
 * Btree nodes are large (typically 256KB) and contain multiple sorted sets
 * (bsets) that must all be searched on lookup. The code for doing lookups,
 * insertions, etc. within a btree node is relatively separated from the btree
 * code itself, living in btree/node/. There's a node iterator, `KeyIter`,
 * separate from `BtreeIter`---a btree path contains one node iterator per
 * level of the btree.
 *
 * The bulk of the machinery is the auxiliary search trees---the data structures
 * for efficiently searching within a bset.
 *
 * There are two different data structures and lookup paths:
 *
 * **Read-write bsets:** For the bset that's currently being inserted into, we
 * maintain a simple table in an array, with one entry per cacheline of data in
 * the original bset, that tracks the offset of the first key in that cacheline.
 * This is enough to do a binary search (and then a linear search when we're
 * down to a single cacheline), and it's much cheaper to keep up to date.
 *
 * **Read-only bsets:** For the const bsets, we construct a binary search tree
 * in an array (same layout as is used for heaps) where each node corresponds
 * to one cacheline of data in the original bset, and the first key within that
 * cacheline. Note that the auxiliary search tree is not full, i.e. not of size
 * (2^n) - 1.
 *
 * Walking down the auxiliary search tree thus corresponds roughly to doing a
 * binary search on the original bset---but it has the advantage of much
 * friendlier memory access patterns, since at every iteration the children of
 * the current node are adjacent in memory (and all the grandchildren, and all
 * the great grandchildren)---meaning unlike with a binary search it's possible
 * to prefetch.
 *
 * Then there are a couple tricks we use to make these nodes as small as
 * possible:
 *
 * 1. Because each node in the auxiliary search tree corresponds to precisely
 *    one cacheline, we don't have to store a full pointer to the original
 *    key---if we can compute given a node's position in the array/tree its
 *    index in an inorder traversal, we only have to store the key's offset
 *    within that cacheline. This is done by `Eytzinger1::to_inorder()`, and
 *    it's mostly just shifts and bit operations.
 *
 * 2. Observe that as we're doing the lookup and walking down the tree, we have
 *    constrained the keys we're going to compare against to lie within a
 *    certain range [l, r).
 *
 *    Then l and r will be equal in some number of their high bits (possibly 0);
 *    the keys we'll be comparing against and our search key will all be equal
 *    in the same bits---meaning we don't have to compare against, or store,
 *    any bits after that position.
 *
 *    We also don't have to store all the low bits, either---we need to store
 *    enough bits to correctly pivot on the key the current node points to
 *    (call it m); i.e. we need to store enough bits to tell m apart from the
 *    key immediately prior to m (call it p). We're not looking for strict
 *    equality comparisons here, we're going to follow this up with a linear
 *    search anyways.
 *
 *    So the node in the auxiliary search tree (roughly) needs to store the
 *    bits from where l and r first differed to where m and p first
 *    differed---and usually that's not going to be very many bits. The full
 *    `struct bkey` has 160-bit keys, but 16-bit keys in the auxiliary search
 *    tree will suffice > 99% of the time.
 *
 *    Lastly, since we'd really like these nodes to be fixed size---we just
 *    pick a size and then when we're constructing the auxiliary search tree
 *    check if we weren't able to construct a node, and flag it; the lookup
 *    code will fall back to comparing against the original key. Provided this
 *    happens rarely enough, the performance impact will be negligible.
 *
 * The auxiliary search trees were an enormous improvement to bcachefs's
 * performance when they were introduced---before they were introduced the
 * lookup code was a simple binary search (eons ago when keys were still fixed
 * size). On random lookups with a large btree the auxiliary search trees are
 * easily over an order of magnitude faster.
 */

/*
 * The rw table's length is its set table entry's size: what changes the table
 * writes size back from its len().
 */

use core::ops::{Range, RangeInclusive};
use crate::btree::bkey::{BkeyP, PackedPos, HIGH_BIT_OFFSET};
use crate::btree::node::bset::{AuxTreeType, BSET_CACHELINE, BSET_NO_AUX_TREE_VAL,
    BSET_RW_AUX_TREE_VAL, BsetTreeEntry};
use crate::btree::node::{check_lookups, BsetTree, BsetTreeMut, LastBsetMut, NodeContentsView, NodeMeta};
use crate::data_structures::{array_vec::{ArrayBuf, RoomVec}, eytzinger::Eytzinger1, vector::{Cursor, Vector}};
use crate::format::{Bkey, Bpos, DiskBpos, KEY_PACKED_BITS_START};
use crate::os::kernel::{likely, prefetch, unlikely};
use crate::types::{L1_CACHE_BYTES, SMP_CACHE_BYTES};
use crate::util::thin::ThinRef;

const BFLOAT_FAILED_UNPACKED: u8 = u8::MAX;
pub(super) const BFLOAT_FAILED: u8 = u8::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BkeyFloat {
    pub(super) exponent:   u8,
    pub(super) key_offset: u8,
    pub(super) mantissa:   u16,
}
const BKEY_MANTISSA_BITS: u32 = 16;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RwAuxEntry {
    pub(super) offset: u16,
    _pad:              u16,
    pub(super) k:      DiskBpos,
}

/// A set's lookup table, as its extra says.
#[derive(Clone, Copy)]
pub enum AuxTree<'a> {
    None,
    Ro(&'a [BkeyFloat]),
    Rw(&'a [RwAuxEntry]),
}

impl<'a> AuxTree<'a> {
    /// Set @t's table, in the node's aux data @aux.
    pub(super) fn new(t: &BsetTreeEntry, aux: &'a [u64]) -> Self {
        let (off, size) = (usize::from(t.aux_data_offset), usize::from(t.size));
        match t.aux_tree_type() {
            AuxTreeType::BSET_NO_AUX_TREE => Self::None,
            AuxTreeType::BSET_RO_AUX_TREE => Self::Ro(unsafe { table(aux, off, size) }),
            AuxTreeType::BSET_RW_AUX_TREE => Self::Rw(unsafe { table(aux, off, size) }),
        }
    }
}

/// A set's lookup table, to change, in its room - the set's span of the aux
/// data, to where the next set's table starts. A table is built only where
/// there's none, from its span.
pub enum AuxTreeMut<'a> {
    None(Room<'a>),
    Ro(&'a [BkeyFloat]),
    Rw(RoomVec<'a, RwAuxEntry, u16>),
}

impl<'a> AuxTreeMut<'a> {
    /// Set @t's table, constructed in @span.
    pub(super) fn new(t: &BsetTreeEntry, span: &'a mut [u64]) -> Self {
        let size = usize::from(t.size);
        match t.aux_tree_type() {
            AuxTreeType::BSET_NO_AUX_TREE => Self::None(Room(span)),
            AuxTreeType::BSET_RO_AUX_TREE => Self::Ro(unsafe { table(span, 0, size) }),
            AuxTreeType::BSET_RW_AUX_TREE => Self::Rw(Room(span).rw(size)),
        }
    }

    pub(super) fn as_ref(&self) -> AuxTree<'_> {
        match self {
            AuxTreeMut::None(_) => AuxTree::None,
            AuxTreeMut::Ro(f)   => AuxTree::Ro(f),
            AuxTreeMut::Rw(rw)  => AuxTree::Rw(rw.as_slice()),
        }
    }
}

pub struct Room<'a>(&'a mut [u64]);

impl<'a> Room<'a> {
    fn ro(self) -> &'a mut [BkeyFloat] {
        unsafe { entries_mut(self.0) }
    }

    fn rw(self, len: usize) -> RoomVec<'a, RwAuxEntry, u16> {
        let room = unsafe { entries_mut(self.0) };
        invariant!(len <= room.len());
        Vector::in_room(room, len)
    }
}

/// # Safety
/// @words hold @len Ts at @off.
unsafe fn table<T>(words: &[u64], off: usize, len: usize) -> &[T] {
    const { assert!(align_of::<T>() <= align_of::<u64>()) };
    invariant!(off <= words.len());
    let words = &words[off..];
    invariant!(len * size_of::<T>() <= size_of_val(words));
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), len) }
}

/// # Safety
/// @words are room to build a table of Ts in.
unsafe fn entries_mut<T>(words: &mut [u64]) -> &mut [T] {
    const { assert!(align_of::<T>() <= align_of::<u64>()) };
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words) / size_of::<T>()) }
}

const L1_CACHE_U64S: usize = L1_CACHE_BYTES / size_of::<u64>();
const BSET_CACHELINE_U64S: usize = BSET_CACHELINE / size_of::<u64>();

impl BsetTreeEntry {
    pub(super) fn eytzinger(&self) -> Eytzinger1<usize> {
        invariant!(self.size >= 2);
        Eytzinger1::<usize>::with_extra(self.size as usize - 1, self.extra as usize)
    }

    fn aux_tree_buf_end(&self) -> usize {
        ebug_assert!(self.aux_data_offset != u16::MAX);

        let bytes = match self.aux_tree_type() {
            AuxTreeType::BSET_NO_AUX_TREE => 0,
            AuxTreeType::BSET_RO_AUX_TREE => self.size as usize * size_of::<BkeyFloat>(),
            AuxTreeType::BSET_RW_AUX_TREE => self.size as usize * size_of::<RwAuxEntry>(),
        };
        self.aux_data_offset as usize + bytes.div_ceil(8)
    }
}

/* Binary tree stuff for auxiliary search trees */

/*
 * Cacheline/offset <-> bkey pointer arithmetic:
 *
 * t->tree is a binary search tree in an array; each node corresponds to a key
 * in one cacheline in t->set (BSET_CACHELINE bytes).
 *
 * This means we don't have to store the full index of the key that a node in
 * the binary tree points to; eytzinger1_to_inorder() gives us the cacheline, and
 * then bkey_float->m gives us the offset within that cacheline, in units of 8
 * bytes.
 *
 * cacheline_to_bkey() and friends abstract out all the pointer arithmetic to
 * make this work.
 *
 * To construct the bfloat for an arbitrary key we need to know what the key
 * immediately preceding it is: we have to check if the two keys differ in the
 * bits we're going to store in bkey_float->mantissa. t->prev[j] stores the size
 * of the previous key so we can walk backwards to it from t->tree[j]'s key.
 */

impl BsetTreeEntry {
    fn bset_cacheline(&self, cacheline: usize) -> usize {
        (self.first_offset() as usize & !(L1_CACHE_U64S - 1)) + cacheline * BSET_CACHELINE_U64S
    }

    fn cacheline_to_bkey(&self, cacheline: usize, offset: u8) -> u16 {
        invariant!(cacheline < self.size as usize);
        (self.bset_cacheline(cacheline) + offset as usize) as u16
    }

    pub(super) fn bkey_to_cacheline(&self, k: u16) -> usize {
        // a key of this set's, at or past its first
        invariant!(k as usize >= self.bset_cacheline(0));
        (k as usize - self.bset_cacheline(0)) / BSET_CACHELINE_U64S
    }

    fn bkey_to_cacheline_offset(&self, cacheline: usize, k: u16) -> u8 {
        let m = k as usize - self.bset_cacheline(cacheline);

        ebug_assert!(m <= u8::MAX as usize);
        m as u8
    }

    /// Node @j's cacheline: its inorder position, 1-based, below the length of
    /// its ro table @f - the eytzinger is the table's size - 1 nodes.
    #[inline]
    fn to_inorder(&self, f: &[BkeyFloat], j: usize) -> usize {
        let eytz = self.eytzinger();
        invariant!(j != 0, j <= eytz.size());
        let inorder = eytz.to_inorder(j);
        invariant!(inorder != 0, inorder < f.len());
        inorder
    }

    #[inline]
    pub(super) fn tree_to_bkey(&self, f: &[BkeyFloat], j: usize) -> u16 {
        invariant!(j < f.len());
        self.cacheline_to_bkey(self.to_inorder(f, j), f[j].key_offset)
    }
}

/*
 * For the write set - the one we're currently inserting keys into - we don't
 * maintain a full search tree, we just keep a simple lookup table in t->prev.
 */
fn rw_aux_tree_entry(keys: &BsetTree<'_>, k: u16) -> RwAuxEntry {
    ebug_assert!(k < keys.end_offset);

    RwAuxEntry {
        offset: k,
        _pad:   0,
        k:      keys.unpack_pos(k).into(),
    }
}

impl NodeMeta {
    fn aux_tree_buf_start(&self, set: usize) -> usize {
        if set == 0 {
            (self.unpack_fn_len as usize).div_ceil(8)
        } else {
            self.sets()[set - 1].aux_tree_buf_end()
        }
    }

    /// Where set @set's table goes: past the last set's, rounded up to a
    /// cacheline.
    fn aux_tree_start(&self, set: usize) -> usize {
        self.aux_tree_buf_start(set).next_multiple_of(SMP_CACHE_BYTES / size_of::<u64>())
    }

    /// Set @set's span of aux data @aux_u64s long: from where its table
    /// starts, or would, to where the next set's does.
    pub(super) fn aux_span(&self, set: usize, aux_u64s: usize) -> Range<usize> {
        let sets = self.sets();
        let start = if sets[set].aux_data_offset != u16::MAX {
            sets[set].aux_data_offset as usize
        } else if set == 0 || sets[set - 1].aux_data_offset != u16::MAX {
            self.aux_tree_start(set)
        } else {
            aux_u64s
        };
        let end = sets.get(set + 1).map(|n| n.aux_data_offset).filter(|&o| o != u16::MAX)
            .map_or(aux_u64s, usize::from);
        start.min(end)..end
    }
}

impl NodeContentsView<'_> {
    #[cold]
    #[inline(never)]
    pub(super) fn __bset_aux_tree_verify(&self) {
        let aux_u64s = self.aux.len();

        let mut without = None;
        for t in self.sets() {
            let i = t.set;
            if t.aux_data_offset == u16::MAX {
                without.get_or_insert(i);
                continue;
            }

            if let Some(j) = without {
                panic!("set {i} has an aux tree, set {j} doesn't");
            }

            let (offset, start, end) = (t.aux_data_offset as usize, self.contents().aux_tree_buf_start(i), t.aux_tree_buf_end());
            assert!(offset >= start, "set {i}'s aux tree at {offset}, before the end of the last at {start}");
            assert!(offset <= aux_u64s, "set {i}'s aux tree at {offset}, past the aux data's {aux_u64s} u64s");
            assert!(end <= aux_u64s, "set {i}'s aux tree ends at {end}, past the aux data's {aux_u64s} u64s");

            match t.aux {
                AuxTree::Ro(f)  => t.__bset_aux_tree_verify_ro(f),
                AuxTree::Rw(_)  => t.__bset_verify_rw_aux_tree(),
                AuxTree::None   => {}
            }
        }
    }
}

impl BsetTree<'_> {
    fn __bset_verify_rw_aux_tree(&self) {
        let k = self.first_offset();

        assert!(!self.has_ro_aux_tree(), "rw aux tree check of a set with a ro aux tree");

        let AuxTree::Rw(rw) = self.aux else { return };

        assert!(!rw.is_empty(), "rw aux tree of no entries");
        assert!(rw[0].offset == k, "rw aux tree's first entry at {}, its set's first key at {k}", rw[0].offset);

        let mut keys = self.keys();

        for j in 1..rw.len() {
            assert!(rw[j].offset > rw[j - 1].offset,
                    "rw aux tree entry {j} at {}, not past entry {} at {}", rw[j].offset, j - 1, rw[j - 1].offset);

            let (k, _) = keys.find(|&(k, _)| k == rw[j].offset)
                .unwrap_or_else(|| panic!("rw aux tree entry {j} at {}, not at a key of its set", rw[j].offset));

            assert!(rw[j].k == self.unpack_pos(k),
                    "rw aux tree entry {j} at {}: {}, its key at {}", k, rw[j].k, self.unpack_pos(k));
        }
    }

    pub(super) fn bset_verify_rw_aux_tree(&self) {
        if check_lookups() {
            self.__bset_verify_rw_aux_tree();
        }
    }

    fn __bset_aux_tree_verify_ro(&self, f: &[BkeyFloat]) {
        let mut k = self.first_offset();

        for j in self.eytzinger().iter() {
            while self.tree_to_bkey(f, j) > k && k != self.end_offset {
                k = self.bkey_p_next(k);
            }

            assert!(self.tree_to_bkey(f, j) == k,
                    "ro aux tree node {j} at {}, not at a key of its set", self.tree_to_bkey(f, j));
        }
    }
}

/* returns idx of first entry >= offset: */
pub(super) fn rw_aux_tree_bsearch(t: &BsetTreeEntry, rw: &[RwAuxEntry], offset: u16) -> usize {
    let bset_offs = (offset - t.first_offset()) as usize;
    let bset_u64s = (t.end_offset - t.first_offset()) as usize;
    let mut idx = if bset_u64s != 0 { bset_offs * rw.len() / bset_u64s } else { 0 };

    ebug_assert!(t.aux_tree_type() == AuxTreeType::BSET_RW_AUX_TREE);
    ebug_assert!(!rw.is_empty());
    ebug_assert!(idx <= rw.len());
    idx = idx.min(rw.len());

    while idx < rw.len() && rw[idx].offset < offset {
        idx += 1;
    }

    while idx > 0 && rw[idx - 1].offset >= offset {
        idx -= 1;
    }

    ebug_assert!(idx == rw.len() || rw[idx].offset >= offset);
    ebug_assert!(idx == 0 || rw[idx - 1].offset < offset);
    ebug_assert!(idx + 1 >= rw.len() || rw[idx].offset != rw[idx + 1].offset);

    idx
}

/*
 * In little endian, we're shifting off low bits (and then the bits we
 * want are at the low end), in big endian we're shifting off high bits
 * (and then the bits we want are at the high end, so we shift them
 * back down):
 */
fn bkey_mantissa_shift(v: u64, f: &BkeyFloat) -> u16 {
    if cfg!(target_endian = "little") {
        (v >> (f.exponent & 7)) as u16
    } else {
        (v >> (64 - (f.exponent & 7) as u32 - BKEY_MANTISSA_BITS)) as u16
    }
}

/// The unaligned u64 at byte @at of @bytes: get_unaligned().
fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + size_of::<u64>()].try_into().unwrap())
}

/// Of @k, a packed key: its bits from @f.exponent on, in its words' order -
/// low bits first in little endian, high in big. Any past its end are 0: they
/// are only read for a negative exponent, which make_bfloat() fills with 1s.
fn bkey_mantissa(k: ThinRef<'_, BkeyP>, f: &BkeyFloat) -> u16 {
    ebug_assert!(k.is_packed());

    let w = k.as_slice();
    let word = |i: usize| w.get(i).copied().unwrap_or(0) as u128;
    let (i, bit) = ((f.exponent / 64) as usize, f.exponent % 64);
    let (lo, hi) = (word(i), word(i + 1));

    if cfg!(target_endian = "little") {
        ((lo | hi << 64) >> bit) as u16
    } else {
        ((lo << 64 | hi) << bit >> (128 - BKEY_MANTISSA_BITS)) as u16
    }
}

/// The 8 bytes from a u8 exponent's byte are within a Bkey's, so the search
/// key's mantissa is read without a bounds check.
const _: () = assert!((u8::MAX >> 3) as usize + size_of::<u64>() <= size_of::<Bkey>());

/// Of the search key, packed onto the stack.
fn bkey_mantissa_search(k: &PackedPos, f: &BkeyFloat) -> u16 {
    bkey_mantissa_shift(read_u64(k.key_bytes(), (f.exponent >> 3) as usize), f)
}

impl BsetTree<'_> {
    /// Node @j of its ro table @f, being built for set table entry @t.
    fn make_bfloat(&self, t: &BsetTreeEntry, f: &mut [BkeyFloat], j: usize, min_key: ThinRef<'_, BkeyP>,
                   max_key: ThinRef<'_, BkeyP>) {
        let m = t.tree_to_bkey(f, j);
        let l = if j.is_power_of_two() {
            min_key
        } else {
            self.key_at(t.tree_to_bkey(f, j >> (j.trailing_zeros() + 1)))
        };
        let r = if (j + 1).is_power_of_two() {
            max_key
        } else {
            self.key_at(t.tree_to_bkey(f, j >> (j.trailing_ones() + 1)))
        };

        /*
         * for failed bfloats, the lookup code falls back to comparing against
         * the original key.
         */

        if !l.is_packed() || !r.is_packed() || !self.key_at(m).is_packed() ||
           self.meta.nr_key_bits == 0 {
            f[j].exponent = BFLOAT_FAILED_UNPACKED;
            return;
        }

        let nr_key_bits = self.meta.nr_key_bits as i32;
        let key_u64s = self.meta.format.key_u64s as i32;

        /*
         * The greatest differing bit of l and r is the first bit we must
         * include in the bfloat mantissa we're creating in order to do
         * comparisons - that bit always becomes the high bit of
         * bfloat->mantissa, and thus the exponent we're calculating here is
         * the position of what will become the low bit in bfloat->mantissa:
         *
         * Note that this may be negative - we may be running off the low end
         * of the key: we handle this later:
         */
        let differing = self.meta.format.greatest_differing_bit(self.meta.nr_key_bits.into(), l, r);
        let high_bit = (differing as i32).max(nr_key_bits.min(BKEY_MANTISSA_BITS as i32) - 1);
        let exponent = high_bit - (BKEY_MANTISSA_BITS as i32 - 1);

        /*
         * Then we calculate the actual shift value, from the start of the key
         * (k->_data), to get the key bits starting at exponent:
         */
        let shift = if cfg!(target_endian = "little") {
            let shift = (key_u64s * 64 - nr_key_bits) + exponent;

            ebug_assert!(shift + BKEY_MANTISSA_BITS as i32 <= key_u64s * 64);
            shift
        } else {
            let shift = HIGH_BIT_OFFSET as i32 + nr_key_bits - exponent - BKEY_MANTISSA_BITS as i32;

            ebug_assert!(shift >= KEY_PACKED_BITS_START as i32);
            shift
        };
        ebug_assert!(shift >= 0 && shift < BFLOAT_FAILED as i32);

        f[j].exponent = shift as u8;
        let mut mantissa = bkey_mantissa(self.key_at(m), &f[j]) as u32;

        /*
         * If we've got garbage bits, set them to all 1s - it's legal for the
         * bfloat to compare larger than the original key, but not smaller:
         */
        if exponent < 0 {
            mantissa |= !(!0u32 << -exponent);
        }

        f[j].mantissa = mantissa as u16;
    }
}

impl BsetTree<'_> {
    #[inline(never)]
    fn build_rw_aux_tree(&self, mut t: BsetTreeEntry, mut rw: RoomVec<'_, RwAuxEntry, u16>) -> BsetTreeEntry {
        let mut prev = t.first_offset();
        if rw.try_push(RwAuxEntry { offset: prev, ..Default::default() }).is_err() {
            return t;
        }

        for (k, _) in self.keys() {
            if (k - prev) as usize * size_of::<u64>() > L1_CACHE_BYTES {
                if rw.try_push(rw_aux_tree_entry(self, k)).is_err() {
                    break;
                }
                prev = k;
            }
        }

        t.size = rw.len() as u16;
        t.extra = BSET_RW_AUX_TREE_VAL;
        t
    }

    #[inline(never)]
    fn build_ro_aux_tree(&self, mut t: BsetTreeEntry, f: &mut [BkeyFloat], bounds: RangeInclusive<Bpos>)
        -> BsetTreeEntry
    {
        let (min_pos, max_pos) = (self.meta.pack_pos_or_unpacked(*bounds.start()),
                                  self.meta.pack_pos_or_unpacked(*bounds.end()));
        let (min_key, max_key) = (min_pos.key(), max_pos.key());

        t.size = t.bkey_to_cacheline(t.end_offset).min(f.len()) as u16;
        'retry: loop {
            if t.size < 2 {
                t.size = 0;
                t.extra = BSET_NO_AUX_TREE_VAL;
                return t;
            }

            t.extra = Eytzinger1::<usize>::new(t.size as usize - 1).extra() as u16;

            /* First we figure out where the first key in each cacheline is */
            let mut k = t.first_offset();

            for ((j, e), cacheline) in Eytzinger1::iter_mut(&mut f[..t.size as usize]).zip(1..) {
                while t.bkey_to_cacheline(k) < cacheline {
                    k = self.bkey_p_next(k);
                }

                if k >= t.end_offset {
                    /* XXX: this path sucks */
                    t.size -= 1;
                    continue 'retry;
                }

                e.key_offset = t.bkey_to_cacheline_offset(cacheline, k);

                ebug_assert!(t.eytzinger().to_inorder(j) == cacheline &&
                             t.cacheline_to_bkey(cacheline, e.key_offset) == k);
            }

            /* Then we build the tree */
            for j in t.eytzinger().iter() {
                self.make_bfloat(&t, f, j, min_key, max_key);
            }
            return t;
        }
    }
}

impl BsetTreeMut<'_> {
    /// A set with a table keeps it: the node clears it, and the later sets',
    /// first. A ro table's first and last nodes are against @bounds.
    pub fn bset_build_aux_tree(self, writeable: bool, bounds: RangeInclusive<Bpos>) {
        let BsetTreeMut { meta, set, bset, aux } = self;
        let AuxTreeMut::None(room) = aux else { return };
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            for (i, t) in meta.sets()[..set].iter().enumerate() {
                assert!(!t.has_rw_aux_tree(), "set {i} has a rw aux tree, before set {set}'s");
            }
        }

        let mut t = meta.sets()[set];
        t.aux_data_offset = meta.aux_tree_start(set) as u16;

        let keys = BsetTree { meta: &*meta, set, entry: &meta.sets()[set], bset: &bset, aux: AuxTree::None };
        let t = if writeable {
            keys.build_rw_aux_tree(t, room.rw(0))
        } else {
            keys.build_ro_aux_tree(t, room.ro(), bounds)
        };
        meta.sets_mut()[set] = t;
    }
}

/* Insert */

impl BsetTree<'_> {
    fn rw_aux_tree_insert_entry(&self, c: &mut Cursor<'_, ArrayBuf<&mut [RwAuxEntry], u16>>) {
        let Some(start) = c.prev().map(|e| e.offset) else { return };
        let end = c.next().map_or(self.end_offset, |e| e.offset);
        if c.is_full() || (end - start) as usize * size_of::<u64>() <= L1_CACHE_BYTES {
            return;
        }

        if let Some((k, _)) = self.keys_between(start, end).skip(1)
            .find(|&(k, _)| (k - start) as usize * size_of::<u64>() >= L1_CACHE_BYTES) {
            let _ = c.try_insert(rw_aux_tree_entry(self, k));
        }
    }

    fn rw_aux_tree_fix(&self, rw: &mut RoomVec<'_, RwAuxEntry, u16>, where_: u16, clobber_u64s: u16, new_u64s: u16) {
        let shift = new_u64s as i32 - clobber_u64s as i32;
        if rw.last().is_some_and(|e| where_ > e.offset) {
            let end = rw.len();
            self.rw_aux_tree_insert_entry(&mut rw.cursor_at(end));
            return;
        }

        /* returns first entry >= where */
        let idx = rw_aux_tree_bsearch(self, rw, where_);
        let mut c = rw.cursor_at(idx);

        if c.next().is_some_and(|e| e.offset == where_) {
            if c.prev().is_none() {
                /* never delete first entry */
            } else if where_ < self.end_offset {
                if let Some(e) = c.next_mut() {
                    *e = rw_aux_tree_entry(self, where_);
                }
            } else {
                ebug_assert!(where_ == self.end_offset);
                c.remove_next();
                self.rw_aux_tree_insert_entry(&mut c);
                return;
            }
            c.advance();
        }

        ebug_assert!(c.next().is_none_or(|e| e.offset > where_));
        if let (Some(prev), Some(e)) = (c.prev(), c.next()) &&
           e.offset as i32 + shift == prev.offset as i32 {
            c.remove_next();
        }

        for e in c.rest_mut() {
            e.offset = (e.offset as i32 + shift) as u16;
        }

        ebug_assert!(c.next().is_none_or(|e| c.prev().is_none_or(|p| p.offset != e.offset)));

        self.rw_aux_tree_insert_entry(&mut c);
    }
}

impl LastBsetMut<'_> {
    pub(super) fn bset_fix_lookup_table(&mut self, where_: u16, clobber_u64s: u16, new_u64s: u16) {
        let s = &mut **self;
        let AuxTreeMut::Rw(rw) = &mut s.aux else { return };
        let Some(entry) = s.meta.sets().last() else { return };
        let keys = BsetTree { meta: &*s.meta, set: s.set, entry, bset: &s.bset, aux: AuxTree::None };

        keys.rw_aux_tree_fix(rw, where_, clobber_u64s, new_u64s);
        if let Some(t) = s.meta.sets_mut().last_mut() {
            t.size = rw.len() as u16;
        }
    }
}

/* Lookup */

pub(super) fn bset_search_write_set(rw: &[RwAuxEntry], search: &Bpos) -> u16 {
    /*
     * hey, we can use this when stdlib people fix their shit: its loop is
     * branchless and has no bounds checks, but it emits the compare twice
     * (once peeled after the loop), and its result isn't known to be in
     * bounds, so the index is still checked:
     *
     * invariant!(!rw.is_empty());
     * rw[rw[1..].partition_point(|e| e.k < *search)].offset
     */
    let (mut l, mut r) = (0, rw.len());

    while l + 1 != r {
        let m = (l + r) >> 1;
        /* a rw tree has its first entry, so l < m < r <= rw.len() */
        invariant!(m < rw.len());

        if rw[m].k < *search {
            l = m;
        } else {
            r = m;
        }
    }

    invariant!(l < rw.len());
    rw[l].offset
}

fn bkey_mantissa_bits_dropped(b: &NodeMeta, f: &BkeyFloat) -> bool {
    invariant!(b.format.key_u64s as u32 * 64 >= b.nr_key_bits as u32);

    if cfg!(target_endian = "little") {
        let key_bits_start = b.format.key_u64s as u32 * 64 - b.nr_key_bits as u32;

        f.exponent as u32 > key_bits_start
    } else {
        let key_bits_end = HIGH_BIT_OFFSET + b.nr_key_bits as u32;

        (f.exponent as u32 + BKEY_MANTISSA_BITS) < key_bits_end
    }
}

impl BsetTree<'_> {
    pub(super) fn bset_search_tree(&self, base: &[BkeyFloat], search: &Bpos, packed_search: &PackedPos) -> u16 {
        let b = self.meta;
        let packed = packed_search.key();
        /* a ro tree has at least two nodes: the loop runs at least once, as C's do-while */
        invariant!(base.len() >= 2);
        let mut f = &base[1];
        let mut n = 1;

        while n < base.len() {
            if likely(n << 4 < base.len()) {
                prefetch(base.as_ptr().wrapping_add(n << 4));
            }

            f = &base[n];
            n = n * 2 + 'dir: {
                if likely(f.exponent < BFLOAT_FAILED) {
                    let l = f.mantissa;
                    let r = bkey_mantissa_search(packed_search, f);

                    if likely(l != r) || !bkey_mantissa_bits_dropped(b, f) {
                        break 'dir (l < r) as usize;
                    }
                }

                let k = self.tree_to_bkey(base, n);
                let cmp = self.cmp_p_or_unp(k, Some(packed), search);
                if cmp.is_eq() {
                    return k;
                }

                cmp.is_lt() as usize
            };
        }

        /* the last node the loop visited */
        let j = n >> 1;
        let mut inorder = self.to_inorder(base, j);

        /*
         * n would have been the node we recursed to - the low bit tells us if
         * we recursed left or recursed right.
         */
        if likely(n & 1 == 0) {
            inorder -= 1;
            if unlikely(inorder == 0) {
                return self.first_offset();
            }

            let prev = self.eytzinger().prev(j);
            invariant!(prev < base.len());
            f = &base[prev];
        }

        self.cacheline_to_bkey(inorder, f.key_offset)
    }
}
