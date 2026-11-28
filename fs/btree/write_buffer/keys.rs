// SPDX-License-Identifier: GPL-2.0

use core::marker::PhantomData;
use core::ops::Range;
use core::ptr::NonNull;
use crate::btree::bkey::{BKEY_U64S, BkeyI};
use crate::btree::write_buffer::{BtreeWriteBufferedKey, REF_HI_MI_LO, REF_IDX, REF_POS, SEQ_U64S,
    WbKeyRef};
use crate::format::{Bkey, Bpos};
use crate::os::kernel::prefetch;
use crate::util::alloc::{AllocError, Flags, Vec};
use crate::util::projections::Volatile;
use crate::util::vstructs::{plain_bytes, plain_bytes_mut, EntryWalk, Exact, List, SelfSized, Validated};

/// Its size in the write buffer: the key, and its journal seq.
pub(super) fn wb_key_u64s(k: &Bkey) -> usize {
    usize::from(k.u64s) + SEQ_U64S
}

crate::published! {
    /// A buffer's length and capacity, in u64s, as they're seen without its
    /// lock: by must_wait(), the flush triggers and to_text().
    #[derive(::pin_init::Zeroable)]
    pub struct KeysLive {
        pub nr:   Volatile<usize>,
        pub size: Volatile<usize>,
    }
}

impl KeysLiveWriter {
    pub(super) fn set(&self, nr: usize, size: usize) {
        self.nr.set(nr);
        self.size.set(size);
    }
}

/// A write buffer's keys, as the journal intake stages them: each a
/// BtreeWriteBufferedKey, its journal seq then the key, as many u64s as
/// the key has. A seq of 0 is a key flushed, or dropped as a duplicate.
/// Each is built from a Validated key, by push(), or is another buffer's.
///
/// What changes its length or capacity takes the KeysLive its lock
/// publishes them in, and sets it.
#[derive(Default)]
pub struct WbKeys(List<BtreeWriteBufferedKey, Validated, Exact, Vec<u64>>);

impl WbKeys {
    /// Its length, in u64s.
    pub(super) fn len(&self) -> usize {
        self.0.as_u64s().len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub(super) fn room(&self) -> usize {
        self.capacity() - self.len()
    }

    fn publish(&self, live: &KeysLiveWriter) {
        live.set(self.len(), self.capacity());
    }

    /// Room for @new_size u64s, as resize_gfp() makes it.
    pub(super) fn resize(&mut self, live: &KeysLiveWriter, new_size: usize, gfp: Flags)
        -> Result<(), AllocError>
    {
        let ret = match new_size <= self.capacity() {
            true  => Ok(()),
            false => self.0.reserve_gfp(new_size.next_power_of_two() - self.len(), gfp),
        };
        self.publish(live);
        ret
    }

    pub(super) fn clear(&mut self, live: &KeysLiveWriter) {
        self.0.clear();
        self.publish(live);
    }

    /// @self's keys and @other's traded, buffers and all.
    pub(super) fn swap(&mut self, live: &KeysLiveWriter, other: &mut WbKeys, other_live: &KeysLiveWriter) {
        core::mem::swap(self, other);
        self.publish(live);
        other.publish(other_live);
    }

    /// The seq of the key at @idx: its first u64.
    pub(super) fn seq(&self, idx: usize) -> u64 {
        self.0.as_u64s()[idx]
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &BtreeWriteBufferedKey> + '_ {
        self.0.iter()
    }

    /// Each key, with its index in u64s.
    pub(super) fn with_idxs(&self) -> impl Iterator<Item = (usize, &BtreeWriteBufferedKey)> + '_ {
        self.0.iter().with_offsets().map(|(at, k)| (at / size_of::<u64>(), k))
    }

    /// The key at @idx.
    ///
    /// # Safety
    /// @idx is a key's - with_idxs() gave it, and no key has moved since.
    pub(super) unsafe fn get_mut(&mut self, idx: usize) -> &mut BtreeWriteBufferedKey {
        let len = self.len();
        unsafe { self.0.at_mut(idx * size_of::<u64>()) }
            .unwrap_or_else(|| panic!("no write buffer key at {idx} of {len} u64s"))
    }

    /// The keys at @a and @b, which are different keys.
    ///
    /// # Safety
    /// As get_mut()'s, of each.
    pub(super) unsafe fn pair_mut(&mut self, a: usize, b: usize)
        -> (&mut BtreeWriteBufferedKey, &mut BtreeWriteBufferedKey)
    {
        unsafe { self.0.at_pair_mut(a * size_of::<u64>(), b * size_of::<u64>()) }
            .unwrap_or_else(|| panic!("write buffer keys at {a} and {b} aren't two keys"))
    }

    /// @k, from journal entry @seq, in room the caller checked.
    pub(super) fn push(&mut self, live: &KeysLiveWriter, seq: u64, k: &BkeyI) {
        self.0.push_with(wb_key_u64s(&k.k), |r| {
            r.journal_seq = seq;
            r.last_mut().set_key(k);
        });
        self.publish(live);
    }

    /// All of @src's keys added, in room the caller checked; @src left empty.
    pub(super) fn append(&mut self, live: &KeysLiveWriter, src: &mut WbKeys, src_live: &KeysLiveWriter) {
        self.0.append(&mut src.0).expect("room checked");
        self.publish(live);
        src.publish(src_live);
    }

    /// As many of @src's keys as fit in @room u64s, in all, moved to the end
    /// of these: whole keys, from the front.
    pub(super) fn move_from(&mut self, live: &KeysLiveWriter, src: &mut WbKeys, src_live: &KeysLiveWriter,
                            room: usize) {
        self.0.move_from(&mut src.0, room).expect("room checked");
        self.publish(live);
        src.publish(src_live);
    }

    /// The keys not yet flushed - with a seq - moved down, the rest dropped.
    pub(super) fn retain_unflushed(&mut self, live: &KeysLiveWriter) {
        self.0.retain(|k| k.journal_seq != 0);
        self.publish(live);
    }
}

/// A slice of a flush's sorted refs, and the flushing keys they refer to.
/// split() hands each shard its own slice of the refs, and the refs are
/// distinct, one for each key: so a key is reached by one shard, and that
/// shard has it one at a time.
pub(super) struct Shard<'a> {
    refs:  &'a [WbKeyRef],
    range: Range<usize>,
    keys:  NonNull<u64>,
    len:   usize,
    _keys: PhantomData<&'a mut WbKeys>,
}

// Each shard has keys no other shard has: new()'s.
unsafe impl Send for Shard<'_> {}

impl<'a> Shard<'a> {
    /// All of @refs.
    ///
    /// # Safety
    /// @refs are distinct, each the index of a key in @keys.
    pub(super) unsafe fn new(keys: &'a mut WbKeys, refs: &'a [WbKeyRef]) -> Self {
        let len = keys.len();
        let keys = NonNull::new(keys.0.as_mut_ptr()).expect("a list's words' pointer");
        Shard { refs, range: 0..refs.len(), keys, len, _keys: PhantomData }
    }

    /// @n shards, each of an even share of these refs, in order.
    pub(super) fn split(&mut self, n: usize) -> impl Iterator<Item = Shard<'_>> {
        let (refs, keys, len, start, nr) = (self.refs, self.keys, self.len, self.range.start, self.range.len());
        (0..n).map(move |i| {
            let range = start + (nr * i) / n..start + (nr * (i + 1)) / n;
            Shard { refs, range, keys, len, _keys: PhantomData }
        })
    }

    pub(super) fn range(&self) -> Range<usize> {
        self.range.clone()
    }

    pub(super) fn idx(&self, i: usize) -> usize {
        self.refs[i].idx()
    }

    pub(super) fn prefetch(&self, i: usize) {
        prefetch(self.keys.as_ptr().wrapping_add(self.idx(i)));
    }

    /// The key of the shard's @i'th ref.
    pub(super) fn key(&mut self, i: usize) -> &mut BtreeWriteBufferedKey {
        assert!(self.range.contains(&i));
        let idx = self.idx(i);
        if idx + BKEY_U64S > self.len {
            panic!("at {}/{} of wb->sorted got idx {}/{}", i, self.refs.len(), idx, self.len);
        }

        let k = self.keys.as_ptr().wrapping_add(idx).cast::<()>();
        let k = unsafe { &mut *BtreeWriteBufferedKey::from_thin(k).cast_mut() };
        let u64s = size_of_val(k) / size_of::<u64>();
        assert!(idx + u64s <= self.len, "write buffer key at {idx} of {} u64s overruns the {}", u64s, self.len);
        k
    }
}

impl WbKeyRef {
    /// The ref of the key at @idx, at @pos.
    pub(super) fn new(idx: usize, pos: Bpos) -> Self {
        let mut r = WbKeyRef { words: [0; 3] };
        let b = plain_bytes_mut(&mut r.words[..]);
        b[REF_IDX].copy_from_slice(&u32::try_from(idx).expect("a write buffer key's index, in 32 bits").to_ne_bytes());
        b[REF_POS].copy_from_slice(plain_bytes(&pos));
        r
    }

    pub(super) fn idx(&self) -> usize {
        u32::from_ne_bytes(plain_bytes(&self.words[..])[REF_IDX].try_into().expect("4 bytes")) as usize
    }

    pub(super) fn words(&self) -> (u64, u64, u64) {
        let [hi, mi, lo] = REF_HI_MI_LO.map(|i| self.words[i]);
        (hi, mi, lo)
    }
}
