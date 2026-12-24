// SPDX-License-Identifier: GPL-2.0

use crate::btree::bkey::{BkeyP, BkeySC};
use crate::btree::node::aux_tree::{AuxTree, AuxTreeMut};
use crate::btree::node::bset::BsetTreeEntry;
use crate::btree::node::{BsetAppender, BsetTree, BsetTreeMut, BtreeNode, LastBsetMut, NodeContents,
    NodeContentsView, NodeMeta};
use crate::format::{BtreeNodeFirstEntry, Bkey, BkeyType, Bpos, Bset};
use crate::types::L1_CACHE_BYTES;
use crate::util::thin::{ThinMut, ThinRef};
use crate::util::vstructs::{dst_room::{DstInit, DstRoomIn}, plain_bytes, EntryWalk, SelfSized, Unsized, Unvalidated};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

impl BtreeNode {
    /// The aux trees' cachelines are the buffer's, by offset: rounding an
    /// offset is rounding the address only if the buffer is L1-aligned.
    fn buf_aligned(buf: *const u64) {
        ebug_assert!(buf.addr() % L1_CACHE_BYTES == 0, "btree node buffer at {buf:p}, not {L1_CACHE_BYTES} byte aligned");
    }

    #[inline]
    pub fn keys<'a>(&'a self, contents: &'a NodeContents) -> NodeContentsView<'a> {
        self.keys_to(contents, self.unwritten_whiteouts().start)
    }

    #[inline]
    pub(crate) fn keys_to<'a>(&'a self, contents: &'a NodeContents, end: usize) -> NodeContentsView<'a> {
        let buf = contents.bufs.data_to(end);
        Self::buf_aligned(buf.as_ptr());
        NodeContentsView { node: self, contents, buf, aux: contents.bufs.aux() }
    }

    /// Set @set, to change: its bset in its room - to where the next set's
    /// bset starts, or the last set's to the unwritten whiteouts, less the
    /// u64 of slack u64s_remaining() leaves - and its lookup table in its
    /// span of the aux data.
    pub fn set_mut<'a>(&'a self, contents: &'a mut NodeContents, set: usize) -> BsetTreeMut<'a> {
        let NodeContents { meta, bufs } = contents;
        let sets = meta.sets();
        assert!(set < sets.len(), "set {set} of a node's {}", sets.len());

        let t = sets[set];
        let end = sets.get(set + 1).map_or(self.unwritten_whiteouts().start - 1, |n| n.data_offset as usize);
        let (buf, aux) = bufs.data_aux_mut();
        Self::buf_aligned(buf.as_ptr());
        let span = meta.aux_span(set, aux.len());
        invariant!(span.start <= span.end, span.end <= aux.len());

        // XXX: bset positions, as key_at()'s
        let bset = unsafe { DstRoomIn::from_storage_unchecked(&mut buf[t.data_offset as usize..end]) };
        BsetTreeMut { set, bset, aux: AuxTreeMut::new(&t, &mut aux[span]), meta }
    }

    /// The last set, to insert into: unwritten.
    pub fn last_set_mut<'a>(&'a self, contents: &'a mut NodeContents) -> LastBsetMut<'a> {
        ebug_assert!(!self.last_bset_written(contents), "inserting into a written bset");
        let nsets = contents.sets().len();
        invariant!(nsets != 0);
        LastBsetMut(self.set_mut(contents, nsets - 1))
    }
}

/// The key at @offset in @buf - a position, trusted: a node's keys are
/// validated, and node read checked each is all in the buffer, its u64s not
/// zero. A usize for the unwritten whiteouts, which run to the buffer's end.
#[inline(always)]
pub(super) fn key_at(buf: &[u64], offset: impl Into<usize>) -> ThinRef<'_, BkeyP> {
    let at = offset.into();
    let k = buf_at::<BkeyP>(buf, at);
    invariant!(k.u64s() != 0, k.u64s() <= buf.len() - at);
    k
}

/// What's at @at in @buf, a node's buffer: a key, a bset, the node's first
/// entry. Offsets into it are trusted - what changes a node fixes up every
/// offset into it.
#[inline(always)]
pub(super) fn buf_at<T: ?Sized + SelfSized>(buf: &[u64], at: usize) -> ThinRef<'_, T> {
    invariant!(at < buf.len());
    // XXX: node buffer positions
    unsafe { ThinRef::from_raw(NonNull::from(buf).cast::<u64>().add(at).cast()) }
}

/// The bset at @offset in @buf, by its own u64s: what a set table entry's end
/// is made from.
#[inline(always)]
pub(super) fn bset_at(buf: &[u64], offset: u16) -> ThinRef<'_, Bset> {
    let at = offset as usize;
    assert!(at < buf.len(), "no bset at offset {at} of a node's {} u64s of keys", buf.len());
    let i = buf_at::<Bset>(buf, at);
    assert!(size_of_val::<Bset>(&i) <= size_of_val(&buf[at..]), "a bset at offset {at} past its node's buffer");
    i
}

/// The node at the start of @buf: its first entry, its header and first bset.
#[inline(always)]
fn node_at(buf: &[u64]) -> ThinRef<'_, BtreeNodeFirstEntry> {
    let n = buf_at::<BtreeNodeFirstEntry>(buf, 0);
    ebug_assert!(size_of_val::<BtreeNodeFirstEntry>(&n) <= size_of_val(buf), "a node's first entry past its buffer");
    n
}

/// node_at(), mutably.
#[inline(always)]
pub(super) fn node_at_mut(buf: &mut [u64]) -> ThinMut<'_, BtreeNodeFirstEntry> {
    let bytes = size_of_val(buf);
    // XXX: node buffer positions, as buf_at()'s
    let n = unsafe { ThinMut::<BtreeNodeFirstEntry>::from_raw(NonNull::from(buf).cast()) };
    ebug_assert!(size_of_val::<BtreeNodeFirstEntry>(&n) <= bytes, "a node's first entry past its buffer");
    n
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

impl<'a> NodeContentsView<'a> {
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

    /// The key after the one at @k: its end is an offset, a u16, as node read
    /// validates.
    #[inline(always)]
    pub fn bkey_p_next(&self, k: u16) -> u16 {
        let next = k as usize + self.key_at(k).u64s();
        invariant!(next <= u16::MAX as usize);
        u16::try_from(next).unwrap_or_else(|_| panic!("a key at offset {k} of a node, past its last u16 offset"))
    }

    pub fn unpack_pos(&self, k: u16) -> Bpos {
        self.contents().unpack_pos_at(plain_bytes(self.buf), k as usize * size_of::<u64>())
    }

    /// Just the key at @k, not the value.
    pub fn unpack(&self, k: u16) -> Bkey {
        self.contents().unpack_key_at(plain_bytes(self.buf), k as usize * size_of::<u64>())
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
        keys_in(self.buf, k.into(), end.into()).map(|(at, k)| (at as u16, k))
    }

    pub fn set(&self, set: usize) -> BsetTree<'a> {
        self.bset_tree(set, &self.contents.sets()[set])
    }

    pub(super) fn bset_tree(&self, set: usize, t: &'a BsetTreeEntry) -> BsetTree<'a> {
        let aux = AuxTree::new(t, self.aux);
        /* its extent the set table's, as C's bset_tree's: its end isn't a load of its u64s */
        invariant!(t.data_offset <= t.end_offset, t.end_offset as usize <= self.buf.len());
        let extent = &self.buf[t.data_offset as usize..t.end_offset as usize];
        // XXX: bset positions, as key_at()'s
        let bset = unsafe { &*Bset::from_raw(extent.as_ptr().cast(), size_of_val(extent)) };
        ebug_assert!(bset.u64s() == t.u64s(), "set {set}'s bset has {} u64s, its set table entry {}", bset.u64s(), t.u64s());
        BsetTree { meta: self.contents, set, entry: t, bset, aux }
    }

    pub fn sets(&self) -> impl Iterator<Item = BsetTree<'a>> + use<'a> {
        let keys = *self;
        self.contents.sets().iter().enumerate().map(move |(set, t)| keys.bset_tree(set, t))
    }

    pub fn last_set(&self) -> BsetTree<'a> {
        let nsets = self.contents.sets().len();
        invariant!(nsets != 0);
        self.set(nsets - 1)
    }

    /// The unwritten whiteouts, at the buffer's end, with their offsets: past
    /// a 512k node's last u16, so not a u16's - of a write's keys alone.
    pub fn unwritten_whiteouts(&self) -> impl Iterator<Item = (usize, ThinRef<'a, BkeyP>)> + use<'a> {
        let r = self.node().unwritten_whiteouts();
        assert!(r.end <= self.buf.len(), "the unwritten whiteouts, of keys that end before them");
        keys_in(self.buf, r.start, r.end)
    }

    pub fn header(&self) -> ThinRef<'a, BtreeNodeFirstEntry> {
        node_at(self.buf)
    }

    pub fn min_key(&self) -> Bpos {
        self.header().min_key.into()
    }

    pub fn max_key(&self) -> Bpos {
        self.header().max_key.into()
    }
}

impl Deref for BsetTree<'_> {
    type Target = BsetTreeEntry;

    fn deref(&self) -> &BsetTreeEntry {
        self.entry
    }
}

impl<'a> BsetTree<'a> {
    pub fn bset(&self) -> &'a Bset {
        self.bset
    }

    /// Its keys from node offset @k on - a position, as key_at()'s.
    #[inline(always)]
    fn keys_from(&self, k: u16) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
        let first = self.first_offset();
        let at = (k - first) as usize * size_of::<u64>();
        // XXX: key positions, as key_at()'s
        // a walk's offsets are from its list's start, not from @at
        unsafe { self.bset.start.iter_from(at) }.with_offsets()
            .map(move |(o, key)| (first + (o / size_of::<u64>()) as u16, ThinRef::from(key)))
    }

    #[inline(always)]
    pub fn key_at(&self, k: u16) -> ThinRef<'a, BkeyP> {
        let at = (k - self.first_offset()) as usize * size_of::<u64>();
        let words = self.bset.start.as_bytes();
        ebug_assert!(at < words.len(), "no key at offset {k}, its bset's end");
        unsafe { ThinRef::from_raw(NonNull::from(words).cast::<u8>().add(at).cast()) }
    }

    #[inline(always)]
    pub fn bkey_p_next(&self, k: u16) -> u16 {
        k + self.key_at(k).u64s() as u16
    }

    pub fn unpack_pos(&self, k: u16) -> Bpos {
        self.meta.unpack_pos_at(self.bset.as_bytes(), (k - self.data_offset) as usize * size_of::<u64>())
    }

    #[inline(always)]
    pub fn keys_between(&self, k: u16, end: u16) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
        self.keys_from(k).take_while(move |&(at, _)| at < end)
    }

    /// Its keys, in order, with their offsets.
    pub fn keys(&self) -> impl Iterator<Item = (u16, ThinRef<'a, BkeyP>)> + use<'a> {
        self.keys_from(self.first_offset())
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

impl<'a> BsetTreeMut<'a> {
    pub fn entry(&self) -> &BsetTreeEntry {
        invariant!(self.set < self.meta.sets().len());
        &self.meta.sets()[self.set]
    }

    fn entry_mut(&mut self) -> &mut BsetTreeEntry {
        invariant!(self.set < self.meta.sets().len());
        &mut self.meta.sets_mut()[self.set]
    }

    pub fn as_ref(&self) -> BsetTree<'_> {
        BsetTree { meta: &*self.meta, set: self.set, entry: self.entry(), bset: &self.bset, aux: self.aux.as_ref() }
    }

    /// Its keys @keep says to, in order, moved down: Vec::retain(), its end
    /// following, its lookup table to be built again.
    pub fn retain(mut self, mut keep: impl FnMut(ThinRef<'_, BkeyP>) -> bool) {
        self.bset.retain(|k| keep(k.into()));
        let u64s = self.bset.u64s();

        self.entry_mut().set_u64s(u64s);
        self.meta.set_no_aux_tree(self.set);
    }

    pub fn keys_mut(&mut self) -> impl Iterator<Item = &mut BkeyP> {
        self.bset.start.iter_mut()
    }

    /// The key at @k made a deleted key, in place, and unaccounted.
    pub fn set_deleted(&mut self, k: u16) -> &mut BkeyP {
        let at = (k - self.entry().first_offset()) as usize * size_of::<u64>();
        // XXX: key positions, as key_at()'s
        let key = unsafe { self.bset.start.at_mut(at) }.unwrap_or_else(|| panic!("no key at offset {k}, its bset's end"));
        self.meta.nr.account_key_drop(self.set, ThinRef::from(&*key));
        key.set_key_type(BkeyType::deleted);
        key
    }

    pub fn bset_mut(&mut self) -> &mut Bset {
        &mut self.bset
    }

    /// Its bset @u64s long, in its room, and its end with it.
    pub fn set_u64s(&mut self, u64s: usize) {
        self.entry_mut().set_u64s(u64s);
        self.bset.set_u64s(u64s);
    }

    pub fn appender(&mut self) -> BsetAppender<'_, 'a> {
        let end = self.entry().end_offset as usize;
        BsetAppender { t: self, end }
    }

    /// The @remove_u64s at offset @at made @u64s, the keys after moved and
    /// its length set: where they are, in its words.
    #[inline(always)]
    fn move_keys(&mut self, at: u16, remove_u64s: u16, u64s: u16) -> usize {
        let t = *self.entry();
        invariant!(t.first_offset() <= at, at + remove_u64s <= t.end_offset);
        let (at, end, remove_u64s, u64s) =
            ((at - t.data_offset) as usize, (t.end_offset - t.data_offset) as usize, remove_u64s as usize, u64s as usize);

        let words = self.bset.elems_mut();
        assert!(end - remove_u64s + u64s <= words.len(),
                "a bset spliced to {} u64s, past its room of {}", end - remove_u64s + u64s, words.len());
        words.copy_within(at + remove_u64s..end, at + u64s);

        if u64s != remove_u64s {
            self.set_u64s(t.u64s() + u64s - remove_u64s);
        }
        at
    }

    /// The @remove_u64s at offset @at replaced by the key @init makes,
    /// accounted - Vec::splice(), of one key: the u64s it takes. The keys
    /// after move, and its length is set once.
    pub fn splice(&mut self, at: u16, remove_u64s: u16, init: impl DstInit<BkeyP<Unvalidated>>) -> u16 {
        let bytes = init.size().expect("a key a bset holds");
        let u64s = (bytes % size_of::<u64>() == 0).then(|| u16::try_from(bytes / size_of::<u64>()).ok()).flatten()
            .unwrap_or_else(|| panic!("a key of {bytes} bytes, not whole u64s a bset holds"));
        let at = self.move_keys(at, remove_u64s, u64s);
        let room = DstRoomIn::new_with(&mut self.bset.elems_mut()[at..][..u64s as usize], init)
            .expect("a key, in the room made for it");
        self.meta.nr.account_key_add(self.set, ThinRef::from(&*room));
        u64s
    }

    /// The @u64s at offset @at gone, the keys after moved down: Vec::drain().
    pub fn remove(&mut self, at: u16, u64s: u16) {
        self.move_keys(at, u64s, 0);
    }

    /// Its keys from offset @at on gone.
    pub fn truncate(&mut self, at: u16) {
        self.remove(at, self.entry().end_offset - at)
    }
}

impl BsetAppender<'_, '_> {
    /// The key @init makes, in the bset's room past the keys appended so far:
    /// appended, and accounted - it, where it is.
    pub fn push(&mut self, init: impl DstInit<BkeyP<Unvalidated>>) -> &mut BkeyP<Unvalidated> {
        let t = &mut *self.t;
        let at = self.end - t.entry().data_offset as usize;
        let words = t.bset.elems_mut();
        assert!(at <= words.len(), "appending at {at} of a bset's room of {} u64s", words.len());
        let k = DstRoomIn::new_with(&mut words[at..], init)
            .unwrap_or_else(|e| panic!("{e:?}: a key appended at u64 {at} of a bset"))
            .into_mut();

        t.meta.nr.account_key_add(t.set, ThinRef::from(&*k));
        self.end += k.u64s();
        k
    }
}

impl Drop for BsetAppender<'_, '_> {
    fn drop(&mut self) {
        let u64s = self.end - self.t.entry().first_offset() as usize;
        self.t.set_u64s(u64s);
    }
}

impl NodeContents {
    /// The bset of set @set is at @data_offset.
    pub fn set_bset(&mut self, set: usize, data_offset: u16) {
        self.sets_mut()[set].data_offset = data_offset;
        self.set_bset_end(set);
    }

    /// The end of set @set, from its bset's u64s.
    pub fn set_bset_end(&mut self, set: usize) {
        let data_offset = self.sets()[set].data_offset;
        let u64s = bset_at(self.bufs.data_mut(), data_offset).u64s();
        self.sets_mut()[set].set_u64s(u64s);
    }
}
