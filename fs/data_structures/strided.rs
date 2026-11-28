// SPDX-License-Identifier: GPL-2.0

//! Arrays whose elements are a runtime stride apart, not size_of::<T>():
//! members_v2's, each member member_bytes - fewer than ours if an older
//! version wrote it, more if a newer one did.
//!
//! Element i is the stride bytes from i * stride, its slot. A slot reads as a
//! View - zero past the end of a short one, the rest of a long one ignored -
//! and is the T itself only if it holds all of it. Every slot is in the bytes,
//! checked at new(): an index past them is None, never a read past the end.
//!
//! StridedBuf<T> owns its slots, for a table built and rebuilt in memory -
//! c->replicas, its entries all the size of the biggest. Each slot holds a
//! T, copied in by push(), at its start as long as it says, zeroes past it;
//! an index is one the owner has, so past the end is a bug, as a slice's.

use core::marker::PhantomData;
use crate::data_structures::dst_room::DstRoom;
use crate::util::alloc::{flags, AllocError, Vec};
use crate::util::projections::View;
use crate::util::vstructs::{cast_plain_mut, plain_bytes, DstHead, Plain, SelfSized, VStruct};

pub struct Strided<'a, T> {
    bytes:  &'a [u8],
    stride: usize,
    _t:     PhantomData<&'a T>,
}

pub struct StridedMut<'a, T> {
    bytes:  &'a mut [u8],
    stride: usize,
    _t:     PhantomData<&'a mut T>,
}

fn slots_len(len: usize, stride: usize) -> Option<usize> {
    (stride != 0).then(|| len / stride * stride)
}

impl<'a, T: Plain> Strided<'a, T> {
    /// None if @stride is 0.
    pub fn new(bytes: &'a [u8], stride: usize) -> Option<Self> {
        let len = slots_len(bytes.len(), stride)?;
        Some(Strided { bytes: &bytes[..len], stride, _t: PhantomData })
    }

    pub fn len(&self) -> usize {
        self.bytes.len() / self.stride
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    pub fn get(&self, i: usize) -> Option<View<'a, T>> {
        let at = i.checked_mul(self.stride)?;
        self.bytes.get(at..at + self.stride).map(View::new)
    }
}

impl<'a, T: Plain> StridedMut<'a, T> {
    /// None if @stride is 0.
    pub fn new(bytes: &'a mut [u8], stride: usize) -> Option<Self> {
        let len = slots_len(bytes.len(), stride)?;
        Some(StridedMut { bytes: &mut bytes[..len], stride, _t: PhantomData })
    }

    /// @nr slots re-laid out from @from bytes apart to @to, top down so none
    /// is overwritten before it moves, each one's new bytes zeroed.
    pub fn grow(bytes: &'a mut [u8], nr: usize, from: usize, to: usize) -> Option<Self> {
        if from == 0 || to < from || nr.checked_mul(to)? > bytes.len() {
            return None;
        }
        for i in (0..nr).rev() {
            bytes.copy_within(i * from..(i + 1) * from, i * to);
            bytes[i * to + from..(i + 1) * to].fill(0);
        }
        Self::new(&mut bytes[..nr * to], to)
    }

    pub fn slot_bytes_mut(&mut self, i: usize) -> Option<&mut [u8]> {
        let at = i.checked_mul(self.stride)?;
        self.bytes.get_mut(at..at + self.stride)
    }

    /// @t in slot @i: as much of it as the slot holds, zeroes past it - what
    /// get() reads back.
    pub fn put(&mut self, i: usize, t: &T) -> Option<()> {
        let slot = self.slot_bytes_mut(i)?;
        let b = plain_bytes(t);
        let n = b.len().min(slot.len());
        slot[..n].copy_from_slice(&b[..n]);
        slot[n..].fill(0);
        Some(())
    }

    /// Element @i itself, if its slot holds all of it.
    pub fn into_whole_mut(self, i: usize) -> Option<&'a mut T> {
        let at = i.checked_mul(self.stride)?;
        cast_plain_mut(self.bytes.get_mut(at..at + self.stride)?)
    }
}

pub struct StridedBuf<T: ?Sized> {
    bytes:  Vec<u8>,
    stride: usize,
    _t:     PhantomData<fn() -> *const T>,
}

impl<T: ?Sized + VStruct> StridedBuf<T> {
    const BYTE_ALIGNED: () = assert!(<T as SelfSized>::ALIGN == 1, "a StridedBuf's slots are at any byte");

    pub const fn new() -> Self {
        StridedBuf { bytes: Vec::new(), stride: 0, _t: PhantomData }
    }

    /// Empty, with room for @nr slots of @stride bytes.
    pub fn with_capacity(nr: usize, stride: usize) -> Result<Self, AllocError> {
        let len = nr.checked_mul(stride).ok_or(AllocError)?;
        Ok(StridedBuf { bytes: Vec::with_capacity(len)?, stride, _t: PhantomData })
    }

    pub fn len(&self) -> usize {
        self.bytes.len().checked_div(self.stride).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    /// The T slot @i holds: put there by push(), or a restride of it.
    pub fn slot(&self, i: usize) -> &T {
        let b = self.slot_bytes(i);
        unsafe { &*T::from_thin(b.as_ptr().cast()) }
    }

    /// Slot @i's bytes, its T's and the zeroes past it.
    pub fn slot_bytes(&self, i: usize) -> &[u8] {
        &self.bytes[i * self.stride..(i + 1) * self.stride]
    }

    pub fn slots(&self) -> impl Iterator<Item = &T> {
        (0..self.len()).map(|i| self.slot(i))
    }

    /// A T built by @f in a new slot, its room, from T's empty value - its
    /// head's Default.
    pub fn push_with<R>(&mut self, f: impl FnOnce(&mut DstRoom<T, &mut [u8]>) -> R) -> Result<R, AllocError>
    where
        T: DstHead<Head: Default + Plain>,
    {
        let () = Self::BYTE_ALIGNED;
        self.bytes.reserve(self.stride)?;
        let slot = self.bytes.extend_zeroed_within_capacity(self.stride).expect("room just reserved");
        Ok(f(&mut DstRoom::init_storage(slot)))
    }

    /// A copy of @t in a new slot, zero past it. Panics if it's longer than
    /// a slot.
    pub fn push(&mut self, t: &T) -> Result<(), AllocError> {
        let () = Self::BYTE_ALIGNED;
        let (b, stride) = (t.as_bytes(), self.stride);
        assert!(b.len() <= stride, "{} of {} bytes, in a slot of {stride}", core::any::type_name::<T>(), b.len());
        self.bytes.reserve(stride)?;
        self.bytes.extend_zeroed_within_capacity(stride).expect("room just reserved")[..b.len()].copy_from_slice(b);
        Ok(())
    }

    pub fn swap(&mut self, i: usize, j: usize) {
        if i != j {
            let (lo, hi) = (i.min(j), i.max(j));
            let (a, b) = self.bytes.split_at_mut(hi * self.stride);
            a[lo * self.stride..(lo + 1) * self.stride].swap_with_slice(&mut b[..self.stride]);
        }
    }

    /// Slot @from's bytes, over slot @to's.
    pub fn copy(&mut self, from: usize, to: usize) {
        self.bytes.copy_within(from * self.stride..(from + 1) * self.stride, to * self.stride);
    }

    pub fn truncate(&mut self, nr: usize) {
        self.bytes.truncate(nr * self.stride);
    }

    /// A copy, each slot @stride bytes - no fewer than ours: each slot of ours
    /// at the start of its, the rest zero - with room for @extra more. It
    /// can't fail.
    pub fn restrided(&self, stride: usize, extra: usize) -> Self {
        assert!(stride >= self.stride);
        let mut bytes = Vec::new();
        bytes.reserve_gfp((self.len() + extra) * stride, flags::NOFAIL).expect("a strided buffer past isize::MAX bytes");
        for i in 0..self.len() {
            let s = self.slot_bytes(i);
            bytes.extend_zeroed_within_capacity(stride).expect("room just reserved")[..s.len()].copy_from_slice(s);
        }
        Self { bytes, stride, _t: PhantomData }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::replicas_format::ReplicasEntryV1;
    use crate::util::vstructs::{plain_bytes, plain_bytes_mut, Head, Validated};

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug, PartialEq, cstruct_macros::Plain)]
    struct Pair {
        a: u32,
        b: u32,
    }

    /// A short slot reads as zero past its end, a long one's extra bytes are
    /// skipped, and only a slot that holds all of one is one.
    #[test]
    fn strides() {
        let w: [u32; 3] = [1, 2, 3];
        let s = Strided::<Pair>::new(plain_bytes(&w[..]), 4).unwrap();
        assert_eq!(s.get(1).unwrap().get(), Pair { a: 2, b: 0 });
        assert!(s.get(3).is_none());

        let mut w: [u32; 6] = [1, 2, 9, 3, 4, 9];
        let s = Strided::<Pair>::new(plain_bytes(&w[..]), 12).unwrap();
        assert_eq!(s.get(1).unwrap().get(), Pair { a: 3, b: 4 });
        assert!(Strided::<Pair>::new(plain_bytes(&w[..]), 0).is_none());

        let s = StridedMut::<Pair>::new(plain_bytes_mut(&mut w[..]), 12).unwrap();
        s.into_whole_mut(1).unwrap().a = 7;
        assert_eq!(w, [1, 2, 9, 7, 4, 9]);
        assert!(StridedMut::<Pair>::new(plain_bytes_mut(&mut w[..]), 4).unwrap().into_whole_mut(0).is_none());
    }

    /// Each slot keeps its bytes, zero past them; past the slots, nothing's
    /// touched.
    #[test]
    fn grow() {
        let mut w: [u32; 7] = [1, 2, 3, 9, 9, 9, 8];
        StridedMut::<Pair>::grow(plain_bytes_mut(&mut w[..]), 3, 4, 8).unwrap();
        assert_eq!(w, [1, 0, 2, 0, 3, 0, 8]);

        let mut w: [u32; 4] = [1, 2, 3, 4];
        assert!(StridedMut::<Pair>::grow(plain_bytes_mut(&mut w[..]), 3, 4, 8).is_none());
        assert!(StridedMut::<Pair>::grow(plain_bytes_mut(&mut w[..]), 2, 8, 4).is_none());
        assert_eq!(w, [1, 2, 3, 4]);
    }

    /// A push copies a T into a slot, zero past it; a restride keeps each
    /// slot's bytes at its start, zero after; swap and copy move whole slots.
    #[test]
    fn buf() {
        type E = ReplicasEntryV1<Validated>;
        let entry = |devs: &[u8]| {
            let mut h = Head::<E>::default();
            h.nr_devs = devs.len() as u8;
            let mut r = DstRoom::<E, [u8; 8]>::default();
            r.set_counted(h, devs);
            r
        };

        let mut b = StridedBuf::<E>::with_capacity(3, 5).unwrap();
        for devs in [&[1][..], &[2], &[3, 4]] {
            b.push(&entry(devs)).unwrap();
        }
        assert!(b.slots().map(|e| &e.devs).eq([&[1][..], &[2], &[3, 4]]));

        b.swap(0, 2);
        b.copy(1, 0);
        assert!((0..3).map(|i| b.slot_bytes(i)).eq([&[0, 1, 0, 2, 0][..], &[0, 1, 0, 2, 0], &[0, 1, 0, 1, 0]]));

        let r = b.restrided(6, 1);
        assert!((0..3).map(|i| r.slot_bytes(i)).eq([&[0, 1, 0, 2, 0, 0][..], &[0, 1, 0, 2, 0, 0], &[0, 1, 0, 1, 0, 0]]));

        b.truncate(1);
        assert_eq!(b.len(), 1);
        assert_eq!(StridedBuf::<E>::new().len(), 0);
    }
}
