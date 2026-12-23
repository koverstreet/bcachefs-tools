// SPDX-License-Identifier: GPL-2.0

//! A btree node in memory.
//!
//! BtreeNode is the node: what's read without its lock - its flags, its
//! writes' journal pins and what blocks them, its place in the cache - and its
//! contents, under its six lock, c.lock.
//!
//! NodeContents is everything that lock covers. It's one type because
//! LockedBy wraps one: NodeMeta - the format and its unpack constants, the set
//! table, the key counts - and NodeBufs, the data and aux buffers. The node's
//! key is the lock's published half: stored under the write lock, peeked
//! unlocked.
//!
//! The contents are read and changed through views, made from them once per
//! operation; their methods are in keys.rs:
//! - NodeContentsView: the whole node, read - keys by offset in the node,
//!   across sets, as the node iterator reads them; the header; the unwritten
//!   whiteouts.
//! - BsetTree: one set, read - its bset and lookup table.
//! - BsetTreeMut: one set, changed. LastBsetMut is the last set: the one
//!   inserted into, and the only one with a rw lookup table.
//!
//! The data buffer holds the node's first entry, the header and first bset,
//! then its other bsets, each at an offset in u64s from the buffer's start
//! that the set table records; the unwritten whiteouts are at the buffer's
//! end. Each set's lookup table is in the aux buffer.
//!
//! An interior update - a split, a merge - updates the parent in memory
//! right away, but the parent's write must wait for the new children to be
//! written: write_blocked has what blocks each write. A node that isn't
//! reachable yet starts no further write - that write wouldn't be reachable
//! either, and marking it complete before it is would be wrong:
//! will_make_reachable.
//!
//! bset.rs has the set table and the bsets, aux_tree.rs the lookup tables,
//! iter.rs the node iterator, insert.rs inserting into a leaf, and sort.rs
//! the sorts that compact a node and that read and write it.

pub mod aux_tree;
pub mod bset;
pub mod insert;
pub mod iter;
pub mod keys;
pub mod sort;

use core::marker::{PhantomData, PhantomPinned};
use core::mem::offset_of;
use core::ops::{ControlFlow, Deref, DerefMut, Range};
use core::ptr::NonNull;
use core::sync::atomic::Ordering::Relaxed;
use crate::data_structures::dst_room::Cursor;
use crate::btree::bkey::{BKEY_U64S, BkeyFormatState, BkeyI, BkeyP, BkeySC, BkeyV, KeyWords, ValidatedVal,
    POS_MIN, SPOS_MAX};
use crate::btree::cache::{btree_node_pos_to_text, btree_node_to_text, BtreeCacheLockAt,
    BtreeNodeCacheState};
use crate::btree::interior::{UpdatesLockAt, WillMakeReachable, WriteBlocked};
use crate::btree::locking::BtreeBkeyCachedCommon;
use crate::btree::node::aux_tree::{AuxTree, AuxTreeMut};
use crate::btree::node::bset::{BsetTreeEntry, MAX_BSETS};
use crate::btree::node::iter::KeyIter;
use crate::btree::path::{LockedNode, NodeLock};
use crate::btree::read::node_ondisk_to_text;
use crate::btree::write::BsetWrite;
use crate::data::extents_format::{BtreePtr, BKEY_BTREE_PTR_U64s_MAX};
use crate::data_structures::{array_vec::ArrayVec, dst_room::DstRoomIn, fast_list::{Listed, Slot}, list::ListLinks};
use crate::debug::params::{btree_node_merging_disabled, debug_check_bset_lookups};
use crate::format::{BtreeNodeFirstEntry, Bkey, BkeyField, BkeyFormat, Bset, BtreeNodeEntry};
use crate::fs::Fs;
use crate::journal::pins::Pin;
use crate::locking::{six::SixLockInitFlags, LockedBy, Publish};
use crate::os::time::{AtomicInstant, Coarse};
use crate::util::{alloc::Flags, place::Placed, projections::Volatile, Printbuf, ToText};
use crate::util::thin::{ThinMut, ThinRef};
use crate::util::vstructs::{Head, State, Unsized};
use cstruct_macros::{stable_enum, bitfield, Init, MaybeZeroable};
use pin_init::pin_data;

#[pin_data]
#[repr(C)]
#[derive(Init)]
#[init_args(fs: &Fs, list_slot: Slot<'_, BtreeNode>, lock_flags: SixLockInitFlags, gfp: Flags)]
pub struct BtreeNode {
    #[pin]
    #[init(BtreeBkeyCachedCommon::init(false, lock_flags, gfp))]
    pub c: BtreeBkeyCachedCommon,

    pub hash_val: Volatile<u64>,

    pub flags: AtomicBtreeNodeFlags,
    /*
     * XXX: the node writer's - whoever cleared dirty, maybe holding only a
     * read lock: they want a Volatile whose writer comes from clearing dirty.
     */
    pub written: Volatile<u16>,
    pub whiteout_u64s: Volatile<u16>,

    #[init(fs.opts.btree_node_size.get().ilog2() as u8)]
    pub byte_order: u8,

    #[init(LockedBy::new(NodeContents::new(), empty_key()))]
    pub contents: LockedBy<NodeContents, NodeKey, NodeLock<BtreeNode>>,

    /* the journal pins of its writes, back from write_idx: accumulating, pending, in flight */
    pub writes: [Pin; 3],

    /*
     * XXX: a delete seq: a relock failing on a changed lock seq could still
     * take the node, if it's still the one wanted
     */

    /* the interior updates blocking each write, by its slot of writes[] */
    pub(crate) write_blocked: LockedBy<[WriteBlocked; NR_WRITES as usize], (), UpdatesLockAt>,

    /* the pending write, built when it was made */
    #[init(LockedBy::new(None, ()))]
    pub(crate) pending_write: LockedBy<Option<BsetWrite>, (), UpdatesLockAt>,

    #[init(WillMakeReachable::default())]
    pub will_make_reachable: WillMakeReachable,

    /* lru list */
    pub list: ListLinks,

    pub cache_state: LockedBy<BtreeNodeCacheState, (), BtreeCacheLockAt>,

    #[init(AtomicInstant::new(None))]
    pub accessed: AtomicInstant<Coarse>,
    #[init(AtomicInstant::new(None))]
    pub accessed_prev: AtomicInstant<Coarse>,
    pub clean_idx: Volatile<usize>,

    /* its place in bc->nodes, from before it's made */
    #[pin]
    #[init(unsafe { Listed::reserved(list_slot) })]
    pub listed: Placed<Listed<BtreeNode>, crate::at!(BtreeNode.listed)>,

    // never moved, nor freed while the fs runs: what linking it promises -
    // in a PhantomData, as a bare PhantomPinned isn't FFI-safe
    _pin: PhantomData<PhantomPinned>,
}

#[derive(MaybeZeroable)]
pub struct NodeContents {
    pub meta: NodeMeta,
    /* data swapped for a sort's bounce buffer, with the node held for write */
    pub bufs: NodeBufs,
}

#[derive(MaybeZeroable)]
pub struct NodeMeta {
    pub nr_key_bits: u8,

    pub format: BkeyFormat,

    /* @format's unpack constants, from compute_unpack_consts() */
    pub byte_aligned_fields: bool,
    pub unpack: [BkeyUnpackField; BkeyField::NR as usize],

    /* Sets of sorted keys - the real btree node: each set's bset and lookup table, by offset */
    sets: ArrayVec<BsetTreeEntry, { MAX_BSETS as usize }, u8>,

    pub nr: BtreeNrKeys,
    /*
     * Hints, written holding the node only intent locked - by merge - and read
     * with it locked any way.
     */
    pub sib_u64s: [Volatile<u16>; 2],
    pub unpack_fn_len: u8,
}

/// A node's buffers, allocated before the node they're for: its data and
/// aux_data, for a node of 1 << byte_order bytes - none, a FREED node's.
/// The cache allocates and frees them: cache/bufs.rs.
#[derive(MaybeZeroable)]
pub struct NodeBufs {
    pub(in crate::btree) data:       *mut u64,
    pub(in crate::btree) aux_data:   *mut u64,
    pub(in crate::btree) byte_order: u32,
}

#[derive(Clone, Copy)]
pub struct NodeContentsView<'a> {
    node:     &'a BtreeNode,
    contents: &'a NodeMeta,
    /// The node's buffer up to its unwritten whiteouts: its header and bsets.
    /// The whiteouts are the write lock's, or a write's - WriteClaim::keys().
    pub buf:  &'a [u64],
    /// The bsets' lookup tables, each at its set's aux_data_offset.
    pub aux:  &'a [u64],
}

#[derive(Clone, Copy)]
pub struct BsetTree<'a> {
    meta:  &'a NodeMeta,
    set:   usize,
    entry: &'a BsetTreeEntry,
    bset:  &'a Bset,
    aux:  AuxTree<'a>,
}

/// BsetTree, mutably: its bset and lookup table each in its room, the part of
/// the node's buffers it may grow into.
pub struct BsetTreeMut<'a> {
    meta: &'a mut NodeMeta,
    set:  usize,
    bset: DstRoomIn<Bset, &'a mut [u64]>,
    aux:  AuxTreeMut<'a>,
}

pub struct LastBsetMut<'a>(BsetTreeMut<'a>);

/// A set's keys being added after its last: written past its end, its
/// length set once, when the appender's dropped.
pub struct BsetAppender<'v, 'a> {
    t:   &'v mut BsetTreeMut<'a>,
    /// Where the next key goes: past those appended so far.
    end: usize,
}

/// The checks behind debug_check_bset_lookups, in debug builds.
fn check_lookups() -> bool {
    cfg!(CONFIG_BCACHEFS_DEBUG) && debug_check_bset_lookups()
}

#[stable_enum(closed)]
#[nr]
#[repr(u32)]
pub enum BtreeWriteType {
    initial = 0,
    init_next_bset = 1,
    cache_reclaim = 2,
    journal_reclaim = 3,
    interior = 4,
    write_buffer = 5,
}

pub const BTREE_WRITE_TYPE_BITS: u32 = BtreeWriteType::NR.next_power_of_two().ilog2();

/// A btree node's flags: the pending write's type, then the node's state.
#[bitfield(u32, atomic)]
pub struct BtreeNodeFlags {
    #[bits(3)] write_type: BtreeWriteType,
    read_in_flight: bool,
    read_error: bool,
    dirty: bool,
    need_write: bool,
    write_blocked: bool,
    will_make_reachable: bool,
    noevict: bool,
    #[bits(2)] write_idx: u8,
    write_in_flight: bool,
    write_in_flight_inner: bool,
    just_written: bool,
    dying: bool,
    fake: bool,
    need_rewrite: bool,
    need_rewrite_error: bool,
    need_rewrite_ptr_written_zero: bool,
    never_write: bool,
    pinned: bool,
    permanent: bool,
    #[bits(2)] nr_written_bsets: u8,
    /* the journal's flushed the accumulating write's pin */
    pin_flushed: bool,
    /* a write behind the accumulating one: one the journal's flushed */
    prev_write_pending: bool,
    prev_write_blocked: bool,
    #[bits(4)] __: u8,
}

const _: () = assert!(BtreeNodeFlags::WRITE_TYPE_OFFSET == 0 &&
                      BtreeNodeFlags::WRITE_TYPE_BITS == BTREE_WRITE_TYPE_BITS as usize);

#[derive(Clone, Copy, Debug, Default, PartialEq, MaybeZeroable)]
pub struct BtreeNrKeys {
    /*
     * Amount of live metadata (i.e. size of node after a compaction) in
     * units of u64s
     */
    pub live_u64s: u16,
    pub bset_u64s: [u16; MAX_BSETS as usize],

    /* live keys only: */
    pub packed_keys: u16,
    pub unpacked_keys: u16,
}

impl BtreeNrKeys {
    /// A deleted key isn't counted.
    fn account_key(&mut self, set: usize, k: ThinRef<'_, BkeyP<impl State>>, sign: i16) {
        if k.key_type().is_deleted() {
            return;
        }

        let u64s = k.u64s() as i16 * sign;

        self.live_u64s = self.live_u64s.wrapping_add_signed(u64s);
        self.bset_u64s[set] = self.bset_u64s[set].wrapping_add_signed(u64s);
        if k.is_packed() {
            self.packed_keys = self.packed_keys.wrapping_add_signed(sign);
        } else {
            self.unpacked_keys = self.unpacked_keys.wrapping_add_signed(sign);
        }
    }

    pub fn account_key_add(&mut self, set: usize, k: ThinRef<'_, BkeyP<impl State>>) {
        self.account_key(set, k, 1)
    }

    pub fn account_key_drop(&mut self, set: usize, k: ThinRef<'_, BkeyP<impl State>>) {
        self.account_key(set, k, -1)
    }

    /// The live u64s, the keys repacked from @old_f to @new_f.
    pub fn u64s_with_format(&self, old_f: &BkeyFormat, new_f: &BkeyFormat) -> usize {
        let new_key_u64s = i32::from(new_f.key_u64s);
        let delta = (new_key_u64s - i32::from(old_f.key_u64s)) * i32::from(self.packed_keys) +
                    (new_key_u64s - BKEY_U64S as i32) * i32::from(self.unpacked_keys);
        let u64s = i32::from(self.live_u64s) + delta;

        assert!(u64s >= 0, "{} live u64s, repacked {delta} more", self.live_u64s);
        u64s as usize
    }
}

/// A field of a packed key: an 8 byte load at @byte_offset from the key,
/// shifted right by @shift_right - NodeMeta::compute_unpack_consts().
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable)]
pub struct BkeyUnpackField {
    /*
     * Signed: for a field near the key's start, the load starts before the
     * key - in its bset's header, or the key before it in the same bset.
     */
    pub byte_offset: i8,
    pub shift_right: u8, /* 64 - bits, or 64 if field has no bits in packed */
}

/// A node's writes[]: one in flight, and up to two not yet written - one
/// pending, and the one accumulating - each with its journal pin.
pub const NR_WRITES: u8 = 3;

pub type NodeKey = DstRoomIn<BkeyI, KeyWords<BKEY_BTREE_PTR_U64s_MAX, u64>>;

/// A new node's: an empty btree_ptr.
fn empty_key() -> NodeKey {
    NodeKey::from_key(BkeyI::new(POS_MIN, BtreePtr::new([] as [&crate::data::extents_format::ExtentPtr; 0])))
}

/// A node's key, as it's peeked at unlocked: its words.
#[repr(transparent)]
pub struct NodeKeyPeek([Volatile<u64>; BKEY_BTREE_PTR_U64s_MAX]);

/// A node's key, as its write lock holder stores it.
#[repr(transparent)]
pub struct NodeKeyMut(NodeKeyPeek);

const _: () = assert!(size_of::<NodeKey>() == size_of::<NodeKeyPeek>() &&
                      align_of::<NodeKey>() == align_of::<NodeKeyPeek>());

// a NodeKey is its words, as both views are
unsafe impl Publish for NodeKey {
    type Peek = NodeKeyPeek;
    type Mut = NodeKeyMut;
}

impl NodeKeyPeek {
    /// A copy, unlocked: torn, if an update's storing it meanwhile.
    pub fn peek(&self) -> NodeKey {
        let mut k = NodeKey::default();
        for (v, w) in k.elems_mut().iter_mut().zip(&self.0) {
            *v = w.get();
        }
        k
    }
}

impl NodeKeyMut {
    /// @k's room, every word of it.
    pub fn store(&self, k: &NodeKey) {
        for (w, &v) in self.0.0.iter().zip(k.elems()) {
            w.set(v);
        }
    }
}

impl<M> LockedNode<'_, BtreeNode, M> {
    pub fn to_text<'f>(&self, fs: &'f Fs) -> BtreeNodeToText<'_, 'f> {
        let b = self.held();
        BtreeNodeToText { keys: b.node().keys(b.contents()), fs }
    }

    pub fn ondisk_to_text<'f>(&self, fs: &'f Fs) -> BtreeNodeOndiskToText<'_, 'f> {
        let b = self.held();
        BtreeNodeOndiskToText { b: b.node(), contents: b.contents(), fs }
    }
}

impl<'b, 'f> BtreeNode {
    pub fn pos_to_text(&'b self, fs: &'f Fs) -> BtreeNodePosToText<'b, 'f> {
        BtreeNodePosToText { b: self, fs }
    }
}

impl BtreeNode {
    fn key_room<'a>(&'a self, _contents: &'a NodeMeta) -> &'a NodeKey {
        // @_contents: its lock held, and no writer_by() its &mut meanwhile
        unsafe { self.contents.published() }
    }

    pub fn key<'a>(&'a self, contents: &'a NodeMeta) -> &'a BkeyI {
        self.key_room(contents)
    }

    /// Its key changed by @f, by @contents' lock held for write: on a copy,
    /// stored whole, as a peek may be reading it meanwhile.
    // not inlined: its copy, a key's room, would be in its callers' frames, under the allocator
    #[inline(never)]
    pub fn update_key<R>(&self, contents: &mut NodeContents, f: impl FnOnce(&mut NodeKey) -> R) -> R {
        let mut k = *self.key_room(contents);
        let ret = f(&mut k);
        self.contents.writer_by(contents).store(&k);
        ret
    }

    pub fn set_key(&self, contents: &mut NodeContents, k: impl BkeyV<Holds: ValidatedVal>) {
        self.update_key(contents, |room| { let Ok(()) = room.set(k.as_sc()); })
    }

    /// Its key, unlocked: a copy an update may tear.
    pub fn key_peek(&self) -> NodeKey {
        self.contents.peek()
    }

    pub fn reset_sib_u64s(&self, contents: &NodeContents) {
        let live = contents.nr.live_u64s;
        contents.sib_u64s[0].set(if contents.data().min_key != POS_MIN { live } else { u16::MAX });
        contents.sib_u64s[1].set(if self.key(contents).k.p != SPOS_MAX { live } else { u16::MAX });
    }

    pub fn is_fake(&self) -> bool {
        self.flags.fake(Relaxed)
    }

    /// Not yet reachable: an interior update in flight will make it so.
    pub fn will_make_reachable(&self) -> bool {
        self.flags.will_make_reachable(Relaxed)
    }

    /// The node's keys, unpacked, in order.
    pub fn for_each_key<F>(&self, contents: &NodeContents, mut f: F) -> ControlFlow<()>
    where
        F: for<'a> FnMut(BkeySC<'a>) -> ControlFlow<()>,
    {
        let keys = self.keys(contents);
        let mut node_iter = KeyIter::default();
        let mut unpacked = Bkey::new();

        node_iter.init_from_start(&keys);

        while let Some(k) = node_iter.peek_unpack(&keys, &mut unpacked) {
            f(k)?;
            node_iter.advance(&keys);
        }
        ControlFlow::Continue(())
    }

    /// Every bset's live keys added to @s.
    pub fn format_add_keys(&self, contents: &NodeContents, s: &mut BkeyFormatState) {
        let keys = self.keys(contents);
        for t in keys.sets() {
            for (i, k) in t.keys() {
                if !k.key_type().is_deleted() {
                    s.add_key(&keys.unpack(i));
                }
            }
        }
    }

    /* Calculate ideal packed bkey format for new btree nodes: */
    pub fn calc_format(&self, contents: &NodeContents) -> BkeyFormat {
        let data = contents.data();
        let mut s = BkeyFormatState::new();
        s.add_pos(data.min_key.into());
        s.add_pos(data.max_key.into());
        self.format_add_keys(contents, &mut s);
        s.done()
    }
}

impl NodeContents {
    /// A new node's: no keys, no buffer.
    fn new() -> Self {
        ::pin_init::zeroed()
    }

    /// The node's first entry - its header and first bset - at its buffer's
    /// start: the entries after it are its other bsets, at their offsets.
    pub fn data(&self) -> ThinRef<'_, BtreeNodeFirstEntry> {
        /*
         * Not node_at() of the buffer: a node write may be writing the
         * unwritten whiteouts at its end. Nor bounded by the set table: a
         * read's sort reads the header before there is one.
         */
        let buf = self.bufs.data_raw();
        // XXX: the node's position, as keys::buf_at()'s
        let n = unsafe { ThinRef::<BtreeNodeFirstEntry>::from_raw(NonNull::new(buf.cast()).expect("a node's buffer")) };
        ebug_assert!(size_of_val::<BtreeNodeFirstEntry>(&n) <= buf.len() * size_of::<u64>(),
                     "a node's first entry past its buffer");
        n
    }

    pub fn data_mut(&mut self) -> ThinMut<'_, BtreeNodeFirstEntry> {
        keys::node_at_mut(self.bufs.data_mut())
    }
}

impl Deref for NodeContents {
    type Target = NodeMeta;

    fn deref(&self) -> &NodeMeta {
        &self.meta
    }
}

impl DerefMut for NodeContents {
    fn deref_mut(&mut self) -> &mut NodeMeta {
        &mut self.meta
    }
}

impl NodeMeta {
    pub fn sets(&self) -> &[BsetTreeEntry] {
        &self.sets
    }

    pub fn sets_mut(&mut self) -> &mut [BsetTreeEntry] {
        &mut self.sets
    }

    pub fn push_set(&mut self, data_offset: u16) -> usize {
        let mut t = BsetTreeEntry { data_offset, ..Default::default() };
        t.set_u64s(0);
        t.set_no_aux_tree();
        self.sets.push(t);
        self.sets.len() - 1
    }

    pub fn clear_sets(&mut self) {
        self.sets.clear();
    }

    pub fn set_no_aux_tree(&mut self, from: usize) {
        for t in self.sets.iter_mut().skip(from) {
            t.set_no_aux_tree();
        }
    }

    pub fn last_set(&self) -> &BsetTreeEntry {
        let sets = self.sets();
        invariant!(!sets.is_empty());
        &sets[sets.len() - 1]
    }

    /// The set whose bset holds the key at @k, and its entry.
    pub fn set_of(&self, k: u16) -> (usize, &BsetTreeEntry) {
        self.sets().iter().enumerate().find(|(_, t)| k <= t.end_offset)
            .unwrap_or_else(|| panic!("key at {k}, past the end of the node's last set"))
    }

    /*
     * If we have MAX_BSETS (3) bsets, should we sort them all down to just one?
     *
     * The first bset is going to be of similar order to the size of the node, the
     * last bset is bounded by btree_write_set_buffer(), which is set to keep the
     * memmove on insert from being too expensive: the middle bset should, ideally,
     * be the geometric mean of the first and the last.
     *
     * Returns true if the middle bset is greater than that geometric mean:
     */
    pub fn should_compact_all(&self, fs: &Fs) -> bool {
        let mid_u64s_bits = (fs.btree_max_u64s().ilog2() + WRITE_SET_U64S_BITS) / 2;
        self.sets[1].u64s() > 1 << mid_u64s_bits
    }
}

impl BtreeNode {
    pub fn buf_bytes(&self) -> usize {
        invariant!((self.byte_order as u32) < usize::BITS);
        1 << self.byte_order
    }

    /// Whether a node of @u64s of keys fits its buffer: strictly less than,
    /// as format_fits() and the write's slop have it.
    pub fn fits_u64s(&self, u64s: usize) -> bool {
        size_of::<Head<BtreeNodeFirstEntry>>() + u64s * size_of::<u64>() < self.buf_bytes()
    }
}

pub const WRITE_SET_U64S_BITS: u32 = 9;

/*
 * Could buffer up larger amounts of keys for btrees with larger keys,
 * pending benchmarking:
 */
const WRITE_SET_BUFFER: usize = 8 << WRITE_SET_U64S_BITS;

impl BtreeNode {
    pub fn written_end(&self) -> usize {
        self.written.get() as usize * (512 / size_of::<u64>())
    }

    pub fn bset_written(&self, set: usize) -> bool {
        set < self.flags.nr_written_bsets(Relaxed).into()
    }

    pub fn last_bset_written(&self, contents: &NodeContents) -> bool {
        self.bset_written(contents.sets.len() - 1)
    }

    /* Where writing all that's unwritten can end on disk: room past it is room on disk */
    fn unwritten_end(&self, contents: &NodeContents, fs: &Fs) -> usize {
        let unwritten = usize::from(self.flags.nr_written_bsets(Relaxed))..;
        let u64s = contents.sets()[unwritten].iter().map(BsetTreeEntry::u64s).sum::<usize>() +
            usize::from(self.whiteout_u64s.get());
        let bytes = offset_of!(Head<BtreeNodeEntry>, keys) + size_of::<Head<Bset>>() + u64s * size_of::<u64>();

        self.written_end() + bytes.next_multiple_of(fs.block_bytes() as usize) / size_of::<u64>()
    }

    pub fn unwritten_whiteouts(&self) -> Range<usize> {
        let (end, whiteouts) = (self.buf_bytes() / size_of::<u64>(), self.whiteout_u64s.get() as usize);
        // kept at the end of the buffer
        invariant!(whiteouts <= end);
        end - whiteouts..end
    }

    pub fn u64s_remaining(&self, end: usize) -> isize {
        let total = self.buf_bytes() / size_of::<u64>();
        /* Always leave one extra u64, slack for varint::decode_fast(): */
        total as isize - (end + self.whiteout_u64s.get() as usize + 1) as isize
    }

    /// Room after the last bset, none once it's written:
    pub fn keys_u64s_remaining(&self, contents: &NodeContents) -> usize {
        let t = contents.last_set();
        let remaining = self.u64s_remaining(t.end_offset as usize);
        assert!(remaining >= 0, "a node's keys past its buffer, by {} u64s", -remaining);

        if self.last_bset_written(contents) { 0 } else { remaining as usize }
    }

    /// Whether a key of @u64s goes in without a split, or a rewrite first:
    /// Not when a write that needs a new bset can't have one: the node's
    /// rewritten, and nothing more joins the write.
    pub fn insert_fits(&self, contents: &NodeContents, fs: &Fs, u64s: usize) -> bool {
        !self.flags.need_rewrite(Relaxed) &&
            !(self.new_bset_wanted() && self.want_new_bset(contents, fs).is_none()) &&
            u64s <= self.keys_u64s_remaining(contents)
    }

    /*
     * Will a new_key_u64s key fit after we compact @b down to a single sorted
     * bset? Models node_write()'s space accounting exactly: each bset
     * write rounds up to block_bytes(c), so a node whose live data rounds up to
     * fill the entire sector budget is born exhausted post-compact - no room for
     * a follow-on bset to land the new key, and the insert path will immediately
     * trigger another btree_split. Caller must split in that case.
     *
     * +8 in each term matches the varint::decode_fast() slack the write path
     * adds before round_up.
     */
    pub fn compact_fits(&self, contents: &NodeContents, fs: &Fs, new_key_u64s: usize) -> bool {
        let sectors = |bytes: usize| (bytes as u64).next_multiple_of(fs.block_bytes()) >> 9;

        let initial  = size_of::<Head<BtreeNodeFirstEntry>>() +
            usize::from(contents.nr.live_u64s) * size_of::<u64>() + 8;
        let followon = size_of::<Head<BtreeNodeEntry>>() + new_key_u64s * size_of::<u64>() + 8;

        sectors(initial) + sectors(followon) <= u64::from(fs.btree_sectors())
    }

    /// Whether, @d u64s from now, it's small enough to merge with a sibling:
    /// btree_node_needs_merge().
    pub fn needs_merge(&self, contents: &NodeContents, fs: &Fs, d: i32) -> bool {
        let sib_u64s = contents.sib_u64s[0].get().min(contents.sib_u64s[1].get());
        !btree_node_merging_disabled() &&
            i32::from(sib_u64s) + d <= i32::from(fs.btree.foreground_merge_threshold)
    }

    /* The journal's waiting on a blocked write: it goes without what comes next */
    fn new_bset_wanted(&self) -> bool {
        let f = self.flags.load(Relaxed);
        f.pin_flushed() && f.write_blocked() && !f.prev_write_pending()
    }

    /// Where a new bset would start, if one's wanted, and whether it makes the
    /// bsets before it, and the whiteouts, a pending write.
    pub fn want_new_bset(&self, contents: &NodeContents, fs: &Fs) -> Option<(u16, bool)> {
        /* the written bset, the pending one and the one accumulating are MAX_BSETS */
        if self.flags.prev_write_pending(Relaxed) {
            return None;
        }

        let pending = self.new_bset_wanted();
        let t = contents.last_set();
        let bne = if pending { self.unwritten_end(contents, fs) } else { self.written_end() }
            .max(t.end_offset as usize);
        let keys = (offset_of!(Head<BtreeNodeEntry>, keys) + <Bset as Unsized>::TAIL) / size_of::<u64>();

        let want = if self.last_bset_written(contents) {
            self.written.get() as u32 + fs.block_sectors() <= fs.btree_sectors()
        } else if pending {
            self.u64s_remaining(bne + keys) > 0
        } else {
            t.u64s() * size_of::<u64>() > WRITE_SET_BUFFER &&
                self.u64s_remaining(bne + keys) > (WRITE_SET_BUFFER / size_of::<u64>()) as isize
        };
        want.then(|| (u16::try_from(bne).expect("a bset offset in a node's u16 range"), pending))
    }

    fn write_slot(&self, back: u8) -> usize {
        usize::from((self.flags.write_idx(Relaxed) + NR_WRITES - back) % NR_WRITES)
    }

    pub fn in_flight_write(&self) -> &Pin {
        &self.writes[self.write_slot(1 + u8::from(self.flags.prev_write_pending(Relaxed)))]
    }
}

pub struct BtreeNodeToText<'b, 'f> {
    keys: NodeContentsView<'b>,
    fs:   &'f Fs,
}

impl ToText for BtreeNodeToText<'_, '_> {
    fn to_text(&self, out: &mut Printbuf) {
        btree_node_to_text(out, self.fs, &self.keys)
    }
}
crate::display_via_to_text!(BtreeNodeToText<'_, '_>);

pub struct BtreeNodeOndiskToText<'b, 'f> {
    b:        &'b BtreeNode,
    contents: &'b NodeContents,
    fs:       &'f Fs,
}

impl ToText for BtreeNodeOndiskToText<'_, '_> {
    fn to_text(&self, out: &mut Printbuf) {
        node_ondisk_to_text(out, self.fs, self.b, self.contents)
    }
}
crate::display_via_to_text!(BtreeNodeOndiskToText<'_, '_>);

pub struct BtreeNodePosToText<'b, 'f> {
    b:  &'b BtreeNode,
    fs: &'f Fs,
}

impl ToText for BtreeNodePosToText<'_, '_> {
    fn to_text(&self, out: &mut Printbuf) {
        btree_node_pos_to_text(out, self.fs, self.b)
    }
}
crate::display_via_to_text!(BtreeNodePosToText<'_, '_>);
