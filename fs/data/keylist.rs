// SPDX-License-Identifier: GPL-2.0

//! Keylists: whole keys back to back, added at the top and taken off the
//! front, the rest moving down.
//!
//! Keylist is an InlineVec of u64s: a write op's, in the op until its keys
//! outgrow it, and an interior update's parent keys, which never do.
//!
//! Its words are a List of Validated keys: each built in a room, a DstRoom -
//! at the top, in room reserve() made, by push_with() - which checks what's
//! appended to it against the room. Its walks are the List's.

use crate::btree::{bkey::{AllTypes, BkeyI, BkeySC, BkeyV, FamilyVal, BKEY_U64S}, iter::{NoRoom, TransBkey}};
use crate::format::Bkey;
use crate::data_structures::{dst_room::{Cursor, DstRoom, Storage}, inline_vec::InlineVec};
use crate::locking::MemallocFlags;
use crate::util::alloc::{Alloc, AllocError, Box};
use crate::util::vstructs::{plain_bytes, plain_bytes_mut, Exact, List, ListElem, SelfSized, Unsized, Validated};
use core::mem::size_of;


/// Whole keys back to back, the first @N u64s of them inline: each built in
/// place by push_with(), as a Validated key - so its walk trusts them.
#[repr(transparent)]
pub struct Keylist<const N: usize>(List<BkeyI, Validated, Exact, InlineVec<u64, N>>);

/// A keylist's key, to edit where it is.
pub type KeylistKey<'a, const N: usize> =
    TransBkey<'a, 'a, FamilyVal<AllTypes>, ListElem<'a, BkeyI, Exact, InlineVec<u64, N>>>;

impl<const N: usize> Keylist<N> {
    pub fn new() -> Self {
        Keylist(List::default())
    }

    pub fn u64s(&self) -> usize {
        self.0.as_u64s().len()
    }

    pub fn is_empty(&self) -> bool {
        self.u64s() == 0
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    /// Room for @u64s more: allocated noio, as it's the write path's.
    pub fn reserve(&mut self, u64s: usize) -> Result<(), AllocError> {
        let _noio = MemallocFlags::noio();
        self.0.reserve(u64s)
    }

    /// A key built by @f at the top, in @room u64s of what reserve() made,
    /// added. Panics if the room wasn't reserved.
    pub fn push_with<R>(&mut self, room: usize, f: impl FnOnce(&mut DstRoom<BkeyI, &mut [u64]>) -> R) -> R {
        self.0.push_with(room, f)
    }

    /// A copy of @k added, in room reserve() made.
    pub fn push_key(&mut self, k: &BkeyI) {
        self.push_with(k.k().u64s.into(), |r| r.reassemble(k.into()).expect("room for its u64s"))
    }

    pub fn iter(&self) -> impl Iterator<Item = &BkeyI> + '_ {
        self.0.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut BkeyI> + '_ {
        self.0.iter_mut()
    }

    pub fn front(&self) -> Option<&BkeyI> {
        self.iter().next()
    }

    /// @f on each key, where it is, which it may shrink, the keys after it
    /// moving down - stopping at @f's error, the keys it hadn't reached moved
    /// down too.
    pub fn try_for_each_shrink<E>(&mut self, mut f: impl FnMut(KeylistKey<'_, N>) -> Result<(), E>)
                                  -> Result<(), E> {
        self.0.try_for_each_shrink(|k| f(TransBkey::from_cursor(k.reborrow())))
    }

    /// @f on the front key, as try_for_each_shrink()'s on each.
    pub fn shrink_front<R>(&mut self, f: impl FnOnce(KeylistKey<'_, N>) -> R) -> R {
        assert!(!self.is_empty(), "editing the front of an empty keylist");
        self.0.shrink_front(|k| f(TransBkey::from_cursor(k.reborrow())))
    }

    /// The rest of the keys move down.
    pub fn pop_front(&mut self) {
        assert!(!self.is_empty(), "popping the front of an empty keylist");
        self.drop_front(1);
    }

    /// The first @n keys taken off the front, and the rest moved down.
    pub fn drop_front(&mut self, n: usize) {
        self.0.drop_front(n)
    }

    /// Its keys in increasing order - debug builds'.
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    pub fn verify_sorted(&self) {
        let mut keys = self.iter().peekable();
        while let Some(k) = keys.next() {
            if let Some(next) = keys.peek() {
                assert!(k.k().p < next.k().p, "keylist out of order: {} before {}", k.k(), next.k());
            }
        }
    }
}

/// A key built in place, in a room: a keylist's top, a builder's own buffer,
/// or a key kept in a struct - C's "struct bkey_i key; u64 key_pad[N];", a
/// DstRoom<BkeyI, [u64; N]>, which zeroed is no key, its u64s 0, short of
/// its own header, until one's written there. What grows it is checked
/// against the room.
#[cstruct_macros::incoherent]
impl<'a, V: ?Sized + Unsized> DstRoom<BkeyI<V>, &'a mut [u64]>
where
    BkeyI<V>: SelfSized,
{
    /// A deleted key at the front of @buf, as bkey_init() leaves one.
    pub fn new_in(buf: &'a mut [u64]) -> Self {
        Self::init_storage(buf)
    }
}

#[cstruct_macros::incoherent]
impl<V: ?Sized + Unsized, A: Alloc> DstRoom<BkeyI<V>, Box<[u64], A>>
where
    BkeyI<V>: SelfSized,
{
    /// A deleted key, in a room of @u64s from @alloc.
    pub fn new_boxed_in(u64s: usize, alloc: A) -> Result<Self, AllocError> {
        Ok(Self::init_storage(Box::<[u64], A>::try_zeroed_slice_in(u64s, alloc)?))
    }
}

#[cstruct_macros::incoherent]
impl<V: ?Sized + Unsized, B: Storage<Elem = u64>> DstRoom<BkeyI<V>, B>
where
    BkeyI<V>: SelfSized,
{
    /// A deleted key, as bkey_init() leaves one.
    pub fn init(&mut self) -> &mut Self {
        let have_u64s = self.elems().len();
        assert!(have_u64s >= BKEY_U64S, "room of {have_u64s} u64s, short of a key's header");
        plain_bytes_mut(&mut self.elems_mut()[..BKEY_U64S]).copy_from_slice(plain_bytes(&Bkey::new()));
        self
    }

    /// Its value, as long as its u64s say.
    ///
    /// XXX: known soundness issue w.r.t. value type: any words written under
    /// a key that may be Validated.
    pub fn val_mut(&mut self) -> &mut [u64] {
        let u64s = usize::from(self.k.u64s);
        &mut self.elems_mut()[BKEY_U64S..u64s]
    }

    /// Its value made @val_u64s long: key_set_val_u64s().
    pub fn set_val_u64s(&mut self, val_u64s: usize) -> Result<(), NoRoom> {
        key_set_val_u64s(self, val_u64s)
    }

    /// @words appended to its value.
    ///
    /// XXX: known soundness issue w.r.t. value type, as val_mut()'s.
    pub fn append_val(&mut self, words: &[u64]) -> Result<(), NoRoom> {
        let n = self.val_mut().len();
        self.set_val_u64s(n + words.len())?;
        self.val_mut()[n..].copy_from_slice(words);
        Ok(())
    }

    /// A copy of @k, header and value.
    pub fn reassemble(&mut self, k: BkeySC<'_>) -> Result<(), NoRoom> {
        let val = k.val_bytes();
        self.set_val_u64s(val.len() / size_of::<u64>())?;
        self.k = *k.k;
        plain_bytes_mut(self.val_mut()).copy_from_slice(val);
        Ok(())
    }

    /// @k copied in, from any form of key, panicking if it doesn't fit: the
    /// generic part reads its header and value, so each instance is that and
    /// a call.
    pub fn set_key(&mut self, k: impl BkeyV) {
        let k = k.as_sc();
        key_set(self.grow(k.k.u64s.into()), k.k, k.val_bytes())
    }
}


/// @k's value made @val_u64s long, where its cursor holds it - its room grown,
/// if it grows. Grown, the new u64s are zeroes - what fields past an older
/// value read as; shrunk, the u64s it gave up are zeroed, as a cut's are.
/// NoRoom past the room, or what a key's u8 of u64s holds.
pub(crate) fn key_set_val_u64s<V, C>(k: &mut C, val_u64s: usize) -> Result<(), NoRoom>
where
    V: ?Sized,
    BkeyI<V>: SelfSized,
    C: Cursor<BkeyI<V>, Elem = u64>,
{
    let need_u64s = BKEY_U64S + val_u64s;
    k.grow(need_u64s);
    let have_u64s = k.elems().len().min(u8::MAX.into());
    if need_u64s > have_u64s {
        return Err(NoRoom { need_u64s, have_u64s });
    }

    let u64s = usize::from(k.k.u64s);
    if need_u64s > u64s {
        k.spare_mut()[..need_u64s - u64s].fill(0);
    }
    k.k.u64s = need_u64s as u8;
    if need_u64s < u64s {
        k.spare_mut()[..u64s - need_u64s].fill(0);
    }
    Ok(())
}

/// A key - header @k, value @val - copied into @room: one copy of the code for
/// every key type and room size.
#[inline(never)]
fn key_set(room: &mut [u64], k: &Bkey, val: &[u8]) {
    let u64s = usize::from(k.u64s);
    assert!(u64s <= room.len(), "a key of {u64s} u64s in a room of {}", room.len());
    crate::btree::bkey_buf::copy_key(room, k, val)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key at @offset with @val_u64s of value, added to @l.
    fn push(l: &mut Keylist<0>, offset: u64, val_u64s: usize) {
        l.reserve(BKEY_U64S + val_u64s).unwrap();
        l.push_with(BKEY_U64S + val_u64s, |r| {
            r.k.p.offset = offset;
            r.set_val_u64s(val_u64s).unwrap();
        });
    }

    /// Keys at 1 and 2, of 3 and 2 u64s of value; the first shrunk in place
    /// by @shrink, as dropping a pointer or cutting inline data does: it
    /// takes only the u64s it says after, and the key after it moves down.
    fn shrunk_first(shrink: impl FnOnce(&mut Keylist<0>)) {
        let mut l = Keylist::<0>::new();
        push(&mut l, 1, 3);
        push(&mut l, 2, 2);

        shrink(&mut l);

        let keys: std::vec::Vec<_> = l.iter().map(|k| (k.k.p.offset, usize::from(k.k.u64s))).collect();
        assert_eq!(keys, [(1, BKEY_U64S + 1), (2, BKEY_U64S + 2)]);
        assert_eq!(l.u64s(), 2 * BKEY_U64S + 3);
    }

    #[test]
    fn a_key_shrunk_in_place_moves_the_rest_down() {
        shrunk_first(|l| l.try_for_each_shrink(|mut k| {
            if k.k().p.offset == 1 {
                k.set_val_u64s(1).unwrap();
            }
            Ok::<_, ()>(())
        }).unwrap());
    }

    #[test]
    fn the_front_key_shrunk_in_place_moves_the_rest_down() {
        shrunk_first(|l| l.shrink_front(|mut k| k.set_val_u64s(1).unwrap()));
    }
}
