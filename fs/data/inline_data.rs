// SPDX-License-Identifier: GPL-2.0

//! Inline data extents: a file's data in its extent key - inline_data, or
//! reflinked, indirect_inline_data - the Inline family, BkeyTypeFlags::inline_data,
//! and where in each type's value the data is. From inline_data_csum (1.40)
//! their _v2 types carry a checksum of their own over data[]: a node's bset
//! checksum can't say which of its keys went bad.

use crate::alloc::capacity::DiskReservation;
use crate::btree::bkey::{bkey_family, BkeyFamily, BkeyS, BkeySC, BkeyV, BkeyVal, BkeyVMut,
    FamilyVal, KeyState, BkeyOps};
use crate::btree::bkey_buf::BtreeKeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, UpdateTriggerFlags};
use crate::c;
use crate::data::extents_format::{InlineData, InlineDataCsum, InlineDataV2};
use crate::data::reflink_format::{IndirectInlineData, IndirectInlineDataV2};
use crate::opts::InodeOpts;
use crate::data::checksum::csum_err_msg;
use crate::errcode::BchError;
use crate::format::{Bpos, Btree, BkeyType_arms, Csum, Bkey, CsumOpt,
    CsumType};
use crate::fs::{Fs, WriteRef};
use crate::init::{damage, error::{id, BkeyValidate}};
use crate::util::refcount::TryRefcount;
use crate::util::task::spawn;
use crate::util::vstructs::{InPlace, Unvalidated};
use crate::os::workqueue::Queue;
use crate::util::Printbuf;
use crate::{message, ratelimit, bkey_fsck_err_on, btree_trans, prt};

bkey_family!(
    /// The data itself, inline in the value, direct or indirect,
    /// BkeyTypeFlags::inline_data: a key armed to it is a BkeySC<'_, Inline>,
    /// BkeyS<'_, Inline>, &BkeyI<Inline>.
    Inline: inline_data);

/// An inline data type's value: its data, and the checksum over it if the
/// type has one.
pub trait InlineFields {
    fn fields(&self) -> InlineDataRef<'_>;

    fn fields_mut(&mut self) -> InlineDataMut<'_>;
}

macro_rules! inline_fields {
    ($($ty:ident),*; $($csum_ty:ident),*) => {
        $(impl<S: InPlace> InlineFields for $ty<S> {
            fn fields(&self) -> InlineDataRef<'_> {
                InlineDataRef { csum: None, data: &self.data }
            }

            fn fields_mut(&mut self) -> InlineDataMut<'_> {
                InlineDataMut { csum: None, data: &mut self.data }
            }
        })*

        $(impl<S: InPlace> InlineFields for $csum_ty<S> {
            fn fields(&self) -> InlineDataRef<'_> {
                InlineDataRef { csum: Some(&self.csum), data: &self.data }
            }

            fn fields_mut(&mut self) -> InlineDataMut<'_> {
                let v = &mut **self;
                InlineDataMut { csum: Some(&mut v.csum), data: &mut v.data }
            }
        })*
    };
}
inline_fields!(InlineData, IndirectInlineData; InlineDataV2, IndirectInlineDataV2);

macro_rules! inline_family {
    ($(($name:ident, $nr:literal, $($rest:tt)*)),* $(,)?) => {
        impl<'a, S: KeyState> BkeySC<'a, FamilyVal<InlineTypes, S>> {
            pub fn inline_data(self) -> InlineDataRef<'a> {
                match self.typed() {
                    $(InlineTyped::$name(k) => k.v().fields(),)*
                }
            }
        }

        impl<'a, S: KeyState> BkeyS<'a, FamilyVal<InlineTypes, S>> {
            pub fn into_inline_data_mut(self) -> InlineDataMut<'a> {
                match self.typed() {
                    $(InlineTyped::$name(k) => k.into_v_mut().fields_mut(),)*
                }
            }
        }
    };
}
BkeyType_arms!(cstruct_macros::xmacro_select [inline_data => inline_family]);

impl Bkey {
    pub fn extent_is_inline_data(&self) -> bool {
        <Inline as BkeyFamily>::contains(self)
    }
}

/// An inline data key's data[], and the checksum over all of it, if it has
/// one. A key with one starts @offset sectors into data[]: a cut moves it,
/// and never touches data[], which the checksum is of as written.
pub struct InlineDataRef<'a> {
    pub csum: Option<&'a InlineDataCsum>,
    pub data: &'a [u8],
}

impl<'a> InlineDataRef<'a> {
    /// None if it isn't inline data.
    pub fn of<V: ?Sized + BkeyVal>(k: BkeySC<'a, V>) -> Option<Self> {
        Some(k.arm::<Inline>()?.inline_data())
    }

    /// Where the key's start is in data[], in bytes.
    pub fn start(&self) -> usize {
        self.csum.map_or(0, |c| (c.offset.get() as usize) << 9)
    }

    /// For a read @skip bytes past the key's start: its data from there -
    /// none past data[], which reads as zeroes.
    pub fn read_from(&self, skip: usize) -> &'a [u8] {
        self.data.get(self.start() + skip..).unwrap_or_default()
    }

    pub fn poisoned(&self) -> bool {
        self.csum.is_some_and(|h| h.poisoned())
    }

    /// Ok if it has no checksum or its data matches it.
    pub fn verify(&self) -> Result<(), CsumMismatch> {
        let Some(h) = self.csum else { return Ok(()) };
        let ty = h.csum_type.get();
        let got = ty.checksum_unkeyed(self.data);
        if got == h.csum { Ok(()) } else { Err(CsumMismatch { ty, want: h.csum, got }) }
    }

    /// Its checksum, if it has one, its length, and the first 32 bytes of its
    /// data, in hex.
    pub fn to_text(&self, out: &mut Printbuf) {
        if let Some(h) = self.csum {
            let ty = h.csum_type.get();
            prt!(out, "csum {ty} ");
            h.csum.to_text(out, ty);
            prt!(out, " offset {} ", h.offset.get());
            if h.poisoned() {
                prt!(out, "poisoned ");
            }
        }
        prt!(out, "datalen {}: ", self.data.len());
        for b in &self.data[..self.data.len().min(32)] {
            prt!(out, "{b:02x}");
        }
    }
}

/// The same, to change: a cut's, or a sanitized dump's.
pub struct InlineDataMut<'a> {
    pub csum: Option<&'a mut InlineDataCsum>,
    pub data: &'a mut [u8],
}

impl<'a> InlineDataMut<'a> {
    /// None if it isn't inline data.
    pub fn of<V: ?Sized + BkeyVal>(k: BkeyS<'a, V>) -> Option<Self> {
        Some(k.arm::<Inline>()?.into_inline_data_mut())
    }
}

/// An inline data key's data that doesn't match its checksum.
pub struct CsumMismatch {
    pub ty:   CsumType,
    pub want: Csum,
    pub got:  Csum,
}

impl CsumMismatch {
    pub fn to_text(&self, out: &mut Printbuf) {
        csum_err_msg(out, self.ty, self.want, self.got)
    }
}

impl InlineDataCsum {
    /// For @data, written now with @opts: offset 0, the checksum @opts'
    /// data_checksum says - none for none, or for nocow - never an encryption
    /// type, whatever the filesystem is.
    pub fn new(fs: &Fs, opts: &InodeOpts, data: &[u8]) -> Self {
        let ty = if opts.nocow != 0 {
            CsumType::none
        } else {
            CsumOpt(opts.data_checksum.into()).to_type(fs, true)
        };
        Self { csum_type: ty.into(), csum: ty.checksum_unkeyed(data), ..Default::default() }
    }

    pub fn poisoned(&self) -> bool {
        self.flags & InlineDataCsum::POISONED != 0
    }
}

pub(crate) fn csum_validate<V: ?Sized + BkeyVal>(v: &BkeyValidate<'_, '_, V>, h: &InlineDataCsum)
    -> Result<(), BchError>
{
    let ty = h.csum_type.get();
    bkey_fsck_err_on!(v, ty.0 >= CsumType::NR || ty.is_encryption(),
                      inline_data_csum_type_bad, "inline data with checksum type {}", ty.0)
}

impl BkeyOps for InlineData {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, InlineData<Unvalidated>>) {
        k.v().fields().to_text(out)
    }
}

impl BkeyOps for InlineDataV2 {
    fn validate(v: &BkeyValidate<'_, '_, InlineDataV2<Unvalidated>>) -> Result<(), BchError> {
        csum_validate(v, &v.k.v().csum)
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, InlineDataV2<Unvalidated>>) {
        k.v().fields().to_text(out)
    }
}

/// @k, in @btree, failed its checksum, read at @read_pos: poisoned, and with
/// @record its damage recorded at @read_pos, in the one transaction - so a
/// key's damage is recorded once, as it's poisoned, however many reads fail
/// on it before that's committed. In a task: a read may hold page locks a
/// commit mustn't wait under. Nothing on a read-only filesystem, as a
/// pointer extent's poisoning.
pub(crate) fn poison(fs: &Fs, btree: Btree, k: BkeySC<'_>, read_pos: Bpos, record: bool) {
    // the task holds its write ref: going read-only waits for that
    let Some(write) = fs.writes.tryget() else { return };
    let key = BtreeKeyBuf::new(btree, 0, k);

    if let Err(e) = spawn(write, |w| (Queue::system_dfl(), w.tasks()),
                          async move |w: &WriteRef| poison_task(w, key, read_pos, record).await) {
        ratelimit!(fs.log()).err(message!(
            "poisoning inline data that failed its checksum: {}", e));
    }
}

async fn poison_task(fs: &Fs, key: BtreeKeyBuf, read_pos: Bpos, record: bool) {
    let trans = btree_trans!(fs);
    // an extents update commits with a reservation: an empty one, the key's
    // size unchanged
    let res = DiskReservation::new(fs);
    let ret = trans.commit_do(Some(&res), CommitFlags::empty(), |t| {
        let read = key.key();
        let mut iter = BtreeIter::new(t, key.btree, read.k.start_pos(), BtreeIterFlags::INTENT);

        // the key read, not one written since - and not poisoned already: by
        // another read's task, or before a no_poison_check read
        let Some(k) = iter.peek_slot(t)?.filter(|k| k.and_val_eq(read)) else { return Ok(()) };

        let mut n = t.bkey_make_mut_noupdate(k)?;
        let h = InlineDataMut::of(n.as_s()).and_then(|d| d.csum).expect("inline data with a checksum");
        if h.poisoned() {
            return Ok(());
        }
        h.flags |= InlineDataCsum::POISONED;
        t.update(&iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;

        if record {
            damage::record(t, read_pos, id::data_read_csum_err)?;
        }
        Ok(())
    });

    if let Some(e) = ret.err().filter(|e| !e.matches(c::EROFS)) {
        ratelimit!(fs.log()).err(message!(
            "poisoning inline data that failed its checksum: {}\n  {}",
            e, key.key().to_text(fs)));
    }
}
