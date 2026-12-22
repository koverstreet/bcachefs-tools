// SPDX-License-Identifier: GPL-2.0

//! Keylists: whole keys back to back, added at the top and taken off the
//! front, the rest moving down.
//!
//! Keylist is a ListBuf in an InlineVec, its first N u64s inline: a write
//! op's, in the op until its keys outgrow it, and an interior update's parent
//! keys, which never do. N is 16 by default, a typical extent key, and small
//! enough for the stack. Its room is allocated NOIO, as it's the write
//! path's.
//!
//! Its keys are Validated: each made at the top, in room reserve() made, by
//! its constructor - push(). Its walks are the List's. A key edited where it
//! is, KeylistKey, may shrink, and the keys after it move down.

use crate::btree::{bkey::{AnyVal, BkeyI, BKEY_U64S},
                   iter::{KeyInPlace, TransBkey}};
use crate::data_structures::{dst_room::Cursor, inline_vec::InlineVec};
use crate::locking::MemallocFlags;
use crate::util::alloc::{AllocError, Global};
use crate::util::vstructs::{Align8, ListBuf, SelfSized, Unsized};
use core::ops::{Deref, DerefMut};


#[repr(transparent)]
pub struct Keylist<const N: usize = 16>(ListBuf<BkeyI, InlineVec<Align8, N>>);

pub type KeylistKey<'a> = TransBkey<'a, 'a, AnyVal, KeyInPlace<'a>>;

impl<const N: usize> Keylist<N> {
    pub fn new() -> Self {
        Keylist(ListBuf::default())
    }

    pub fn reserve(&mut self, u64s: usize) -> Result<(), AllocError> {
        let _noio = MemallocFlags::noio();
        self.0.reserve(u64s, Global)
    }

    pub fn front(&self) -> Option<&BkeyI> {
        self.iter().next()
    }

    pub fn last(&self) -> Option<&BkeyI> {
        self.iter().last()
    }

    pub fn pop_back(&mut self) {
        let n = self.iter().count();
        assert!(n != 0, "popping the back of an empty keylist");
        let mut i = 0;
        self.0.retain(|_| {
            i += 1;
            i < n
        });
    }

    pub fn try_for_each_shrink<E>(&mut self, mut f: impl FnMut(KeylistKey<'_>) -> Result<(), E>)
                                  -> Result<(), E> {
        self.0.try_for_each_shrink(|k| f(TransBkey::from_cursor(k)))
    }

    pub fn shrink_front<R>(&mut self, f: impl FnOnce(KeylistKey<'_>) -> R) -> R {
        assert!(!self.is_empty(), "editing the front of an empty keylist");
        self.0.shrink_front(|k| f(TransBkey::from_cursor(k)))
    }

    pub fn pop_front(&mut self) {
        assert!(!self.is_empty(), "popping the front of an empty keylist");
        self.drop_front(1);
    }

    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    pub fn verify_sorted(&self) {
        let mut keys = self.iter().peekable();
        while let Some(k) = keys.next() {
            if let Some(next) = keys.peek() {
                assert!(k.k.p < next.k.p, "keylist out of order: {} before {}", k.k, next.k);
            }
        }
    }
}

impl<const N: usize> Deref for Keylist<N> {
    type Target = ListBuf<BkeyI, InlineVec<Align8, N>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<const N: usize> DerefMut for Keylist<N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

pub(crate) fn key_set_val_u64s<V, C>(k: &mut C, val_u64s: usize) -> Result<(), C::Err>
where
    V: ?Sized,
    BkeyI<V>: SelfSized + Unsized,
    C: Cursor<BkeyI<V>>,
{
    k.resize((BKEY_U64S + val_u64s) * size_of::<u64>())
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::bkey::{pos, BkeyS, BkeyV};
    use crate::data::extents_format::{AnyExtentEntry, Extent, ExtentPtr, InlineData};
    use crate::data::ptrs::{EntrySizes, HasPtrsMutEdit, PtrsMut};
    use crate::util::vstructs::{List, Validated};

    fn entries(k: &mut BkeyI) -> &mut List<AnyExtentEntry<Validated>, Validated> {
        BkeyS::from(k).arm::<PtrsMut>().expect("an extent").into_list_mut()
    }

    fn push(l: &mut Keylist<0>, offset: u64, val_u64s: usize) {
        l.reserve(BKEY_U64S + val_u64s).unwrap();
        l.push(BkeyI::new(pos(0, offset), InlineData::new(core::iter::repeat_n(0, val_u64s * size_of::<u64>()))));
    }

    /// An extent at 1 of 3 pointers, then a key at 2 of 2 u64s of value; the
    /// first shrunk in place by @shrink, by dropping two of its pointers: it
    /// takes only the u64s it says after, and the key after it moves down.
    fn shrunk_first(shrink: impl FnOnce(&mut Keylist<0>)) {
        let ptrs = [1, 2, 3].map(|dev| ExtentPtr::new().with_dev(dev));
        let mut l = Keylist::<0>::new();
        l.reserve(BKEY_U64S + 3).unwrap();
        l.push(BkeyI::new(pos(0, 1), Extent::new(ptrs.each_ref().map(Into::into))));
        push(&mut l, 2, 2);

        shrink(&mut l);

        let keys: std::vec::Vec<_> = l.iter().map(|k| (k.k.p.offset, usize::from(k.k.u64s))).collect();
        assert_eq!(keys, [(1, BKEY_U64S + 1), (2, BKEY_U64S + 2)]);
        assert_eq!(l.u64s(), 2 * BKEY_U64S + 3);
    }

    fn drop_two(k: &mut KeylistKey<'_>) {
        let mut c = k.entries(entries, EntrySizes::ours());
        (0..2).for_each(|_| c.remove_current());
    }

    #[test]
    fn a_key_shrunk_in_place_moves_the_rest_down() {
        shrunk_first(|l| l.try_for_each_shrink(|mut k| {
            if k.k().p.offset == 1 {
                drop_two(&mut k);
            }
            Ok::<_, ()>(())
        }).unwrap());
    }

    #[test]
    fn the_front_key_shrunk_in_place_moves_the_rest_down() {
        shrunk_first(|l| l.shrink_front(|mut k| drop_two(&mut k)));
    }
}
