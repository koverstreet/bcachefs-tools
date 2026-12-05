// SPDX-License-Identifier: GPL-2.0

//! A node's keys, its buffers as slices: the node holds thin pointers, and
//! a view is made of them once per operation, not per access. Keys and bsets
//! are referred to, as in C, by their offsets in u64s from the node's start.

use crate::btree::bkey::{BkeyP, BkeySC};
use crate::btree::node::aux_tree::{aux_slice, AuxTree};
use crate::btree::node::bset::{AuxTreeType, BsetTreeEntry};
use crate::btree::node::{BtreeNode, NodeContents, NodeMeta};
use crate::format::{BtreeNodeFirstEntry, Bkey, Bpos, Bset};
use crate::types::L1_CACHE_BYTES;
use crate::util::thin::{ThinMut, ThinRef};
use crate::util::vstructs::{cast_plain, cast_plain_mut, dst_room::DstRoomIn, plain_bytes, plain_bytes_mut, Head};
use core::ops::{Deref, DerefMut};

#[derive(Clone, Copy)]
pub struct Keys<'a> {
    node:     &'a BtreeNode,
    contents: &'a NodeMeta,
    /// The node's buffer up to its unwritten whiteouts: its header and bsets.
    /// The whiteouts are the write lock's, or a write's - WriteClaim::keys().
    pub buf:  &'a [u64],
    /// The bsets' lookup tables, each at its set's aux_data_offset.
    pub aux:  &'a [u64],
}

/// One of a node's sets, as C's bset_tree pointer is: its entry in the set
/// table, its bset and keys, and its lookup table, as the entry says it is.
#[derive(Clone, Copy)]
pub struct BsetTree<'a> {
    pub(super) node: Keys<'a>,
    pub(super) set:  usize,
    t:               &'a BsetTreeEntry,
    pub(super) aux:  AuxTree<'a>,
}

/// One of a node's sets, to change: the node's contents and buffers, had
/// mutably - one set's view of them at a time.
pub struct BsetTreeMut<'a> {
    node:                &'a BtreeNode,
    pub(super) contents: &'a mut NodeMeta,
    pub(super) buf:      &'a mut [u64],
    pub(super) aux:      &'a mut [u64],
    pub(super) set:      usize,
}

/// The node's last set, unwritten: what's inserted into the node goes in it,
/// and only it has a rw aux tree.
pub struct LastBsetMut<'a>(BsetTreeMut<'a>);

impl BtreeNode {
    /// The aux trees' cachelines are the buffer's, by offset: rounding an
    /// offset is rounding the address only if the buffer is L1-aligned.
    fn buf_aligned(buf: &[u64]) {
        ebug_assert!(buf.as_ptr().addr() % L1_CACHE_BYTES == 0,
                     "btree node buffer at {:p}, not {L1_CACHE_BYTES} byte aligned", buf.as_ptr());
    }

    pub(super) fn own_contents(&self, contents: &NodeMeta) {
        ebug_assert!(core::ptr::addr_eq(contents, self.contents.data_ptr()), "another node's contents");
    }

    #[inline]
    pub fn keys<'a>(&'a self, contents: &'a NodeContents) -> Keys<'a> {
        self.keys_to(contents, self.unwritten_whiteouts().start)
    }

    #[inline]
    pub(crate) fn keys_to<'a>(&'a self, contents: &'a NodeContents, end: usize) -> Keys<'a> {
        self.own_contents(contents);
        let buf = contents.bufs.data_to(end);
        Self::buf_aligned(buf);
        Keys { node: self, contents, buf, aux: contents.bufs.aux() }
    }

    /// Set @set, to change: the buffer and the aux trees are the contents',
    /// had mutably with them.
    pub fn set_mut<'a>(&'a self, contents: &'a mut NodeContents, set: usize) -> BsetTreeMut<'a> {
        self.own_contents(contents);
        assert!(set < contents.sets().len(), "set {set} of a node's {}", contents.sets().len());
        let NodeContents { meta, bufs } = contents;
        let (buf, aux) = bufs.data_aux_mut();
        Self::buf_aligned(buf);
        BsetTreeMut { node: self, contents: meta, buf, aux, set }
    }

    /// The last set, to insert into: unwritten.
    pub fn last_set_mut<'a>(&'a self, contents: &'a mut NodeContents) -> LastBsetMut<'a> {
        ebug_assert!(!self.last_bset_written(contents), "inserting into a written bset");
        let nsets = contents.sets().len();
        assert!(nsets != 0, "a btree node with no bsets");
        LastBsetMut(self.set_mut(contents, nsets - 1))
    }
}

#[cold]
#[inline(never)]
fn no_key_at(offset: usize, len: usize) -> ! {
    panic!("no key at offset {offset} of a node's {len} u64s of keys")
}

/// The u64s of the key at @at in @buf, as node read validates them: not
/// zero, and all of the key in the buffer.
#[inline(always)]
fn key_u64s_at(buf: &[u64], at: usize) -> usize {
    invariant!(at < buf.len());

    let u64s = buf[at].to_ne_bytes()[0] as usize;
    invariant!(u64s != 0, u64s <= buf.len() - at);
    u64s
}

/// The key at @offset in @buf: a node's keys are validated. A usize for the
/// unwritten whiteouts, which run to the buffer's end.
#[inline(always)]
pub(super) fn key_at(buf: &[u64], offset: impl Into<usize>) -> ThinRef<'_, BkeyP> {
    let at = offset.into();
    let u64s = key_u64s_at(buf, at);

    match BkeyP::from_slice(&buf[at..][..u64s]) {
        Some(k) => unsafe { k.assume_validated() }.into(),
        None    => no_key_at(at, buf.len()),
    }
}

/// The key after the one at @k in @buf: its end is an offset, a u16, as node
/// read validates.
#[inline(always)]
pub(super) fn bkey_p_next(buf: &[u64], k: u16) -> u16 {
    let next = k as usize + key_u64s_at(buf, k.into());
    invariant!(next <= u16::MAX as usize);
    u16::try_from(next).unwrap_or_else(|_| no_key_at(k.into(), buf.len()))
}

/// The keys in @buf from @k to @end, in order, with their offsets.
#[inline(always)]
pub(super) fn keys_in(buf: &[u64], mut k: usize, end: usize) -> impl Iterator<Item = (usize, ThinRef<'_, BkeyP>)> {
    core::iter::from_fn(move || {
        if k == end {
            return None;
        }
        let (at, key) = (k, key_at(buf, k));
        k += key.u64s();
        invariant!(k <= end);
        Some((at, key))
    })
}

/// keys_in(), mutably.
fn keys_in_mut(buf: &mut [u64], mut k: usize, end: usize) -> impl Iterator<Item = ThinMut<'_, BkeyP>> {
    let mut rest = &mut buf[k..end];
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (at, u64s) = (k, key_u64s_at(rest, 0));
        let (key, tail) = core::mem::take(&mut rest).split_at_mut(u64s);
        rest = tail;
        k += u64s;
        Some(unsafe { BkeyP::from_slice_mut(key).unwrap_or_else(|| no_key_at(at, end)).assume_validated_mut() }.into())
    })
}

/// keys_in(), between a node's offsets.
#[inline(always)]
pub(super) fn keys_between(buf: &[u64], k: u16, end: u16) -> impl Iterator<Item = (u16, ThinRef<'_, BkeyP>)> {
    keys_in(buf, k.into(), end.into()).map(|(at, k)| (at as u16, k))
}

/// Set @t's keys in @buf, in order, with their offsets.
pub(super) fn set_keys<'a>(buf: &'a [u64], t: &BsetTreeEntry) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
    keys_between(buf, t.first_offset(), t.end_offset)
}

/// The bset at @offset in @buf: its header, the node's set table's.
fn bset_at(buf: &[u64], offset: u16) -> &Head<Bset> {
    cast_plain(plain_bytes(&buf[offset as usize..]))
        .unwrap_or_else(|| panic!("no bset at offset {offset} of a node's {} u64s of keys", buf.len()))
}

impl<'a> Keys<'a> {
    pub fn node(&self) -> &'a BtreeNode {
        self.node
    }

    pub fn contents(&self) -> &'a NodeMeta {
        self.contents
    }

    #[inline(always)]
    pub fn key_at(&self, offset: u16) -> ThinRef<'a, BkeyP> {
        key_at(self.buf, offset)
    }

    #[inline(always)]
    pub fn bkey_p_next(&self, k: u16) -> u16 {
        bkey_p_next(self.buf, k)
    }

    pub fn unpack_pos(&self, k: u16) -> Bpos {
        self.contents().unpack_pos_at(self.buf, k)
    }

    /// Just the key at @k, not the value.
    pub fn unpack(&self, k: u16) -> Bkey {
        self.contents().unpack_key_at(self.buf, k)
    }

    /// The key at @k unpacked into @u, the value where it is.
    pub fn disassemble<'u>(&self, k: u16, u: &'u mut Bkey) -> BkeySC<'u> where 'a: 'u {
        self.key_at(k).get().disassembled(&self.contents().format, self.unpack(k), u)
    }

    pub fn key_offset(&self, k: ThinRef<'_, BkeyP>) -> u16 {
        self.offset_of(k.as_slice().as_ptr())
    }

    /// Of a pointer C has into the buffer.
    pub fn offset_of<T>(&self, p: *const T) -> u16 {
        let offset = ((p as usize).wrapping_sub(self.buf.as_ptr() as usize) / size_of::<u64>()) as u16;

        ebug_assert!(self.buf.as_ptr().wrapping_add(offset as usize).cast() == p,
                     "{p:p}, not at offset {offset} of its node at {:p}", self.buf.as_ptr());
        offset
    }

    #[inline(always)]
    pub fn keys_between(&self, k: u16, end: u16) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
        keys_between(self.buf, k, end)
    }

    pub fn set(&self, set: usize) -> BsetTree<'a> {
        let t = &self.contents.sets()[set];
        let aux = match t.aux_tree_type() {
            AuxTreeType::BSET_NO_AUX_TREE => AuxTree::None,
            AuxTreeType::BSET_RO_AUX_TREE => AuxTree::Ro(aux_slice(self.aux, t)),
            AuxTreeType::BSET_RW_AUX_TREE => AuxTree::Rw(aux_slice(self.aux, t)),
        };
        BsetTree { node: *self, set, t, aux }
    }

    pub fn sets(&self) -> impl Iterator<Item = BsetTree<'a>> + use<'a> {
        let keys = *self;
        (0..self.contents.sets().len()).map(move |set| keys.set(set))
    }

    pub fn last_set(&self) -> BsetTree<'a> {
        let nsets = self.contents.sets().len();
        assert!(nsets != 0, "a btree node with no bsets");
        self.set(nsets - 1)
    }

    /// The unwritten whiteouts, at the buffer's end, with their offsets: past
    /// a 512k node's last u16, so not a u16's - of a write's keys alone.
    pub fn unwritten_whiteouts(&self) -> impl Iterator<Item = (usize, ThinRef<'a, BkeyP>)> + use<'a> {
        let r = self.node().unwritten_whiteouts();
        assert!(r.end <= self.buf.len(), "the unwritten whiteouts, of keys that end before them");
        keys_in(self.buf, r.start, r.end)
    }

    pub fn header(&self) -> &'a Head<BtreeNodeFirstEntry> {
        cast_plain(plain_bytes(self.buf)).expect("a btree node's buffer holds its header")
    }

    pub fn min_key(&self) -> Bpos {
        self.header().min_key
    }

    pub fn max_key(&self) -> Bpos {
        self.header().max_key
    }
}

impl Deref for BsetTree<'_> {
    type Target = BsetTreeEntry;

    fn deref(&self) -> &BsetTreeEntry {
        self.t
    }
}

impl<'a> BsetTree<'a> {
    pub fn bset(&self) -> &'a Head<Bset> {
        bset_at(self.node.buf, self.t.data_offset)
    }

    /// Its keys, in order, with their offsets.
    pub fn keys(&self) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
        set_keys(self.node.buf, self.t)
    }
}

impl<'a> Deref for LastBsetMut<'a> {
    type Target = BsetTreeMut<'a>;

    fn deref(&self) -> &BsetTreeMut<'a> {
        &self.0
    }
}

impl DerefMut for LastBsetMut<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl BsetTreeMut<'_> {
    pub fn entry(&self) -> &BsetTreeEntry {
        &self.contents.sets()[self.set]
    }

    /// The node's keys, all of its buffer.
    pub fn as_keys(&self) -> Keys<'_> {
        Keys { node: self.node, contents: self.contents, buf: self.buf, aux: self.aux }
    }

    pub fn as_ref(&self) -> BsetTree<'_> {
        self.as_keys().set(self.set)
    }

    /// Its bset, validated, where the node's set table says - in its room, its
    /// own u64s.
    fn bset_room(&mut self) -> DstRoomIn<Bset, &mut [u64]> {
        let t = self.contents.sets()[self.set];
        let room = &mut self.buf[t.data_offset as usize..t.end_offset as usize];
        unsafe { DstRoomIn::from_storage_unchecked(room) }
    }

    /// Its keys @keep says to, in order, moved down: Vec::retain(), its end
    /// following, its lookup table to be built again.
    pub fn retain(&mut self, mut keep: impl FnMut(ThinRef<'_, BkeyP>) -> bool) {
        let first = self.entry().first_offset() as usize;
        let mut i = self.bset_room();
        i.retain(|k| keep(k.into()));
        let end = first + i.u64s();

        invariant!(end <= u16::MAX as usize);
        self.contents.sets_mut()[self.set].end_offset = end as u16;
        self.contents.set_no_aux_tree(self.set);
    }

    pub fn keys_mut(&mut self) -> impl Iterator<Item = ThinMut<'_, BkeyP>> {
        let t = self.contents.sets()[self.set];
        keys_in_mut(self.buf, t.first_offset().into(), t.end_offset.into())
    }

    pub fn key_at_mut(&mut self, offset: u16) -> ThinMut<'_, BkeyP> {
        let (at, len) = (offset as usize, self.buf.len());
        let u64s = key_u64s_at(self.buf, at);

        match BkeyP::from_slice_mut(&mut self.buf[at..][..u64s]) {
            Some(k) => unsafe { k.assume_validated_mut() }.into(),
            None    => no_key_at(at, len),
        }
    }

    pub fn bset_mut(&mut self) -> &mut Head<Bset> {
        let (offset, len) = (self.entry().data_offset, self.buf.len());
        cast_plain_mut(plain_bytes_mut(&mut self.buf[offset as usize..]))
            .unwrap_or_else(|| panic!("no room for a bset at offset {offset} of a {len} u64 node"))
    }

    /// Its bset is at @data_offset.
    pub fn set_bset(&mut self, data_offset: u16) {
        self.contents.sets_mut()[self.set].data_offset = data_offset;
        self.set_bset_end();
    }

    /// Its end, from its bset's u64s.
    pub fn set_bset_end(&mut self) {
        let t = &self.contents.sets()[self.set];
        let end = t.first_offset() as usize + bset_at(self.buf, t.data_offset).u64s();

        invariant!(end <= u16::MAX as usize);
        self.contents.sets_mut()[self.set].end_offset = u16::try_from(end)
            .unwrap_or_else(|_| crate::invariant_failed("a bset past the last offset"));
    }

    /// Its bset @u64s long, and its end with it.
    pub fn set_u64s(&mut self, u64s: usize) {
        self.bset_mut().set_u64s(u64s);
        self.set_bset_end();
    }
}
