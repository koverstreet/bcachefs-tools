// SPDX-License-Identifier: GPL-2.0

//! An owned copy of a key, as C's struct bkey_buf: a small key is kept in the
//! struct, a bigger one on the heap.
//!
//! The C version points bkey_buf.k at whichever buffer is in use - into
//! itself, while the key is small - so it can't be moved. Here it's either
//! room - inline, or a Box<DstRoom> of its own - and knows which, and a
//! BkeyBuf moves like any other value.
//!
//! As in C, copying a key in can't fail: the heap room is allocated
//! __GFP_NOFAIL. And as C's, it's room for any key: a key that's outgrown the
//! struct moves once, and never again - a data update's is read under RCU, by
//! the in-flight listing, while it's in use.

use core::convert::Infallible;
use core::ops::{Deref, DerefMut};
use crate::btree::bkey::{BkeyI, BkeySC};
use crate::data_structures::dst_room::{CopyBulk, Cursor, DstInit, DstRoom, DstRoomIn};
use crate::format::Btree;
use crate::util::alloc::{flags, AllocGfp, Box, Global, WithFlags};
use crate::util::vstructs::Align8;
use cstruct_macros::MaybeZeroable;

const ONSTACK_U64S: usize = 12;

/// A key's u64s, a u8, counts its header: room for 256 holds any key - as
/// C's kmalloc(2048).
const HEAP_U64S: usize = 256;

/// Laid out as a C tagged union, Inline first: zeroed, it's Inline, all
/// zeroes.
#[repr(C, u8)]
#[derive(MaybeZeroable)]
pub enum BkeyBuf {
    Inline(DstRoomIn<BkeyI, [Align8; ONSTACK_U64S]>),
    Boxed(Box<DstRoom<BkeyI>, WithFlags<Global>>),
}

fn heap() -> WithFlags<Global> {
    Global.with_flags(flags::NOFAIL)
}

impl BkeyBuf {
    /// Holding a deleted key. Out of line:
    /// it zeroes the whole room, and no hot path makes one.
    #[inline(never)]
    pub fn new() -> Self {
        Self::default()
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, bytes: usize) {
        let BkeyBuf::Inline(r) = self else {
            panic!("a key of {bytes} bytes, past a BkeyBuf's heap room, which holds any key");
        };
        let b = Box::with_capacity_in(CopyBulk(&**r), HEAP_U64S * size_of::<u64>(), heap());
        *self = BkeyBuf::Boxed(b.expect("a __GFP_NOFAIL allocation"));
    }

    pub fn from_key(k: impl DstInit<BkeyI>) -> Self {
        let mut b = Self::default();
        let Ok(()) = b.set(k);
        b
    }
}

impl Default for BkeyBuf {
    fn default() -> Self {
        BkeyBuf::Inline(DstRoomIn::default())
    }
}

impl Deref for BkeyBuf {
    type Target = BkeyI;

    fn deref(&self) -> &BkeyI {
        self.room()
    }
}

impl DerefMut for BkeyBuf {
    fn deref_mut(&mut self) -> &mut BkeyI {
        self.room_mut()
    }
}

impl Cursor<BkeyI> for BkeyBuf {
    type Err = Infallible;
    type Reborrow<'b> = &'b mut Self;

    fn room(&self) -> &DstRoom<BkeyI> {
        match self {
            BkeyBuf::Inline(r) => r.room(),
            BkeyBuf::Boxed(b)  => b,
        }
    }

    fn room_mut(&mut self) -> &mut DstRoom<BkeyI> {
        match self {
            BkeyBuf::Inline(r) => r.room_mut(),
            BkeyBuf::Boxed(b)  => b,
        }
    }

    #[inline(always)]
    fn reserve(&mut self, bytes: usize) -> Result<(), Infallible> {
        if bytes > self.room().capacity() {
            self.grow(bytes);
        }
        Ok(())
    }

    fn reborrow(&mut self) -> &mut Self {
        self
    }
}

impl<'a> From<&'a BkeyBuf> for BkeySC<'a> {
    fn from(b: &'a BkeyBuf) -> Self {
        BkeySC::from(b.as_ref())
    }
}

impl AsRef<BkeyI> for BkeyBuf {
    fn as_ref(&self) -> &BkeyI {
        self
    }
}

impl AsMut<BkeyI> for BkeyBuf {
    fn as_mut(&mut self) -> &mut BkeyI {
        self
    }
}


/// An owned copy of a key, and where it lives: its btree, and its level - 0
/// for a leaf's key, a node pointer's the level above its node's.
pub struct BtreeKeyBuf {
    pub btree: Btree,
    pub level: u32,
    pub k:     BkeyBuf,
}

impl BtreeKeyBuf {
    pub fn new(btree: Btree, level: u32, k: BkeySC<'_>) -> Self {
        BtreeKeyBuf { btree, level, k: BkeyBuf::from_key(k) }
    }

    pub fn key(&self) -> BkeySC<'_> {
        (&self.k).into()
    }
}
