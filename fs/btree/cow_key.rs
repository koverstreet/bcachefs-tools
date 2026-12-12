// SPDX-License-Identifier: GPL-2.0

//! CowKey: a key being checked and repaired - read as it is in the btree until
//! the first repair, then a mutable copy queued as its update, as
//! std::borrow::Cow is borrowed until to_mut().
//!
//! One copy of the value, read by every check and written by every repair. The
//! C kept a copy to read and a mutable key, synced by hand after each repair,
//! and a repair that made its own mutable copy from the original key dropped
//! every repair before it.

use crate::btree::bkey::prelude::*;
use crate::btree::bkey::{BkeySC, BkeySCToText, BkeyWhole, In, MutBkey};
use crate::btree::iter::{BtreeIter, KeyInPlace, TransAttempt, TransBkey, UpdateTriggerFlags};
use crate::errcode::BchError;
use crate::format::Bpos;
use crate::fs::Fs;
use crate::util::vstructs::Validated;

/// Key @k, of the type whose value is @K, at @iter.
pub struct CowKey<'i, 'k, 'a, 't, K: BkeyWhole> {
    iter: &'i BtreeIter<'t>,
    k:    BkeySC<'k, In<K, Validated>>,
    /// The value as read, zero padded - until there's @u.
    v:    K,
    /// The key as it will be written, once anything has been repaired: its
    /// update's, lent back.
    u:    Option<TransBkey<'a, 't, K, KeyInPlace<'a>>>,
}

impl<'i, 'k, 'a, 't, K: BkeyWhole> CowKey<'i, 'k, 'a, 't, K>
where
    In<K, Validated>: MutBkey<Mut = K>,
{
    /// None if @k isn't of type @K.
    pub fn new(iter: &'i BtreeIter<'t>, k: BkeySC<'k>) -> Option<Self> {
        let v = K::val_copy_pad(k)?;
        Some(CowKey { iter, k: k.arm::<K>()?, v, u: None })
    }

    pub fn pos(&self) -> Bpos {
        self.k.k.p.into()
    }

    /// The value as it is now, repairs and all.
    pub fn v(&self) -> &K {
        match &self.u {
            Some(u) => u.v(),
            None    => &self.v,
        }
    }

    /// Whether anything has been repaired: the key is queued as its update.
    pub fn has_update(&self) -> bool {
        self.u.is_some()
    }

    /// The key, made mutable and queued as its update if it isn't yet.
    pub fn u(&mut self, t: &'a TransAttempt<'t>) -> Result<&mut TransBkey<'a, 't, K, KeyInPlace<'a>>, BchError> {
        if self.u.is_none() {
            let u = t.bkey_make_mut_noupdate(self.k)?;
            self.u = Some(t.update_lent(self.iter, u, UpdateTriggerFlags::empty())?);
        }
        Ok(self.u.as_mut().expect("just made"))
    }

    /// The value, to repair.
    pub fn v_mut(&mut self, t: &'a TransAttempt<'t>) -> Result<&mut K, BchError> {
        Ok(self.u(t)?.v_mut())
    }

    /// The key as it is now, to print.
    pub fn key(&self) -> BkeySC<'_> {
        match &self.u {
            Some(u) => BkeySC::from(u.as_ref()),
            None    => self.k.as_sc().untyped(),
        }
    }

    pub fn to_text<'f>(&self, fs: &'f Fs) -> BkeySCToText<'_, 'f> {
        BkeySCToText { k: self.key().into(), fs }
    }
}
