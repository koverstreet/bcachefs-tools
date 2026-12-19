// SPDX-License-Identifier: GPL-2.0

//! Positions: bpos constructors, the sentinels, and stepping to the next or
//! previous position.
//!
//! A position has two layouts. DiskBpos is the format's: 20 bytes, snapshot
//! first, so that at 4 mod 8 - in a key, a node's min and max keys - its u64s
//! are aligned. Anywhere else, rustc copies it 8/8/4 over fields laid 4/8/8,
//! and a field read soon after can't be forwarded from the stores. Bpos is the
//! in-memory one: three u64s, the snapshot one too - as a u32 beside padding,
//! LLVM stores the word in halves, which the next copy's load can't forward
//! from either. A key's position becomes a Bpos where it's read from the key,
//! and a DiskBpos where it's put in one.
//!
//! BposFields is what a position is, whatever its layout: its fields, and
//! what's done with them - stepping, comparing, printing - written once over
//! it, so the layouts compare with each other.

use crate::format::{Bpos, DiskBpos};

pub const fn spos(inode: u64, offset: u64, snapshot: u32) -> Bpos {
    Bpos::new(inode, offset, snapshot)
}

pub const fn pos(inode: u64, offset: u64) -> Bpos {
    spos(inode, offset, 0)
}

pub const POS_MIN: Bpos = spos(0, 0, 0);
pub const POS_MAX: Bpos = spos(u64::MAX, u64::MAX, 0);
pub const SPOS_MAX: Bpos = spos(u64::MAX, u64::MAX, u32::MAX);

pub trait BposFields: Copy {
    fn inode(&self) -> u64;
    fn offset(&self) -> u64;
    fn snapshot(&self) -> u32;
    fn from_fields(inode: u64, offset: u64, snapshot: u32) -> Self;

    fn with_offset(self, offset: u64) -> Self {
        Self::from_fields(self.inode(), offset, self.snapshot())
    }

    fn with_snapshot(self, snapshot: u32) -> Self {
        Self::from_fields(self.inode(), self.offset(), snapshot)
    }

    /// The next position, snapshot field first. None after SPOS_MAX: panics.
    fn successor(self) -> Self {
        let (inode, offset, snapshot) = (self.inode(), self.offset(), self.snapshot());

        if let Some(snapshot) = snapshot.checked_add(1) {
            Self::from_fields(inode, offset, snapshot)
        } else if let Some(offset) = offset.checked_add(1) {
            Self::from_fields(inode, offset, 0)
        } else {
            Self::from_fields(inode.checked_add(1).expect("no position after SPOS_MAX"), 0, 0)
        }
    }

    /// The next position ignoring the snapshot field: past every snapshot
    /// version of this one. Panics after POS_MAX.
    fn nosnap_successor(self) -> Self {
        let (inode, offset) = (self.inode(), self.offset());

        if let Some(offset) = offset.checked_add(1) {
            Self::from_fields(inode, offset, 0)
        } else {
            Self::from_fields(inode.checked_add(1).expect("no position after POS_MAX"), 0, 0)
        }
    }

    /// The previous position ignoring the snapshot field, at snapshot 0.
    /// Panics before POS_MIN.
    fn nosnap_predecessor(self) -> Self {
        let (inode, offset) = (self.inode(), self.offset());

        if let Some(offset) = offset.checked_sub(1) {
            Self::from_fields(inode, offset, 0)
        } else {
            Self::from_fields(inode.checked_sub(1).expect("no position before POS_MIN"), u64::MAX, 0)
        }
    }

    /// The previous position, snapshot field first. None before POS_MIN:
    /// panics.
    fn predecessor(self) -> Self {
        self.checked_predecessor().expect("no position before POS_MIN")
    }

    /// predecessor(), or None at POS_MIN.
    fn checked_predecessor(self) -> Option<Self> {
        let (inode, offset, snapshot) = (self.inode(), self.offset(), self.snapshot());

        Some(if let Some(snapshot) = snapshot.checked_sub(1) {
            Self::from_fields(inode, offset, snapshot)
        } else if let Some(offset) = offset.checked_sub(1) {
            Self::from_fields(inode, offset, u32::MAX)
        } else {
            Self::from_fields(inode.checked_sub(1)?, u64::MAX, u32::MAX)
        })
    }
}

impl BposFields for DiskBpos {
    #[inline(always)]
    fn inode(&self) -> u64 {
        self.inode
    }

    #[inline(always)]
    fn offset(&self) -> u64 {
        self.offset
    }

    #[inline(always)]
    fn snapshot(&self) -> u32 {
        self.snapshot
    }

    #[inline(always)]
    fn from_fields(inode: u64, offset: u64, snapshot: u32) -> Self {
        DiskBpos { inode, offset, snapshot }
    }
}

impl BposFields for Bpos {
    #[inline(always)]
    fn inode(&self) -> u64 {
        self.inode
    }

    #[inline(always)]
    fn offset(&self) -> u64 {
        self.offset
    }

    #[inline(always)]
    fn snapshot(&self) -> u32 {
        Bpos::snapshot(self)
    }

    #[inline(always)]
    fn from_fields(inode: u64, offset: u64, snapshot: u32) -> Self {
        Bpos::new(inode, offset, snapshot)
    }
}
