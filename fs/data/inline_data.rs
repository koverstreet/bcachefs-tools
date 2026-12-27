// SPDX-License-Identifier: GPL-2.0

//! Inline data extents: a file's data in its extent key - inline_data, or
//! reflinked, indirect_inline_data - the Inline family, the InlineVal types,
//! and where in each type's value the data is. From inline_data_csum (1.40)
//! their _v2 types carry a checksum of their own over data[]: a node's bset
//! checksum can't say which of its keys went bad.

use crate::alloc::capacity::DiskReservation;
use crate::btree::bkey::{AnyVal, BkeyS, BkeySC, BkeyV, BkeyVal, BkeyVMut, BkeyOps, In, KeyState};
use crate::data_structures::dst_room::{collect, DstInit};
use crate::os::bio::BioRange;
use sum_refinements::sum_refinement;
use crate::btree::bkey_buf::BtreeKeyBuf;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, UpdateTriggerFlags};
use crate::util::errno::Errno;
use crate::data::extents_format::{InlineData, InlineDataCsum, InlineDataCsumFlag, InlineDataV2, InlineDataV2Whole};
use crate::data::reflink_format::{IndirectInlineData, IndirectInlineDataV2, IndirectInlineDataV2Whole};
use crate::opts::IoOpts;
use crate::data::checksum::csum_err_msg;
use crate::errcode::BchError;
use crate::format::{Bpos, Btree, Csum, CsumType, Val};
use crate::fs::{Fs, WriteRef};
use crate::init::{damage, error::{id, BkeyValidate}};
use crate::util::refcount::TryRefcount;
use crate::util::vstructs::{InPlace, Unvalidated, Validated};
use crate::os::workqueue::Queue;
use crate::util::task::Spawn;
use crate::types::Le64;
use crate::util::Printbuf;
use crate::{message, ratelimit, bkey_fsck_err_on, btree_trans, prt};

/// An inline data type's value, in any state: what makes its key type one of
/// Inline's - the data itself, inline in the value, direct or indirect. A key
/// armed to it is a BkeySC<'_, Inline>, BkeyS<'_, Inline>, &BkeyI<Inline>.
#[sum_refinement(AnyVal => Inline)]
pub trait InlineVal<'a> {
    /// Its data, and the checksum over it if the type has one.
    fn inline_data(self) -> InlineDataRef<'a>;
}

#[sum_refinement(AnyVal)]
pub trait InlineValMut<'a, S: InPlace> {
    fn into_inline_data_mut(self) -> InlineDataMut<'a, S>;
}

macro_rules! inline_vals {
    ($($ty:ident),*; $($csum_ty:ident),*) => {
        $(impl<'a, S: InPlace> InlineVal<'a> for &'a $ty<S> {
            fn inline_data(self) -> InlineDataRef<'a> {
                InlineDataRef { csum: None, data: self.data() }
            }
        }

        impl<'a, S: InPlace> InlineValMut<'a, S> for &'a mut $ty<S> {
            fn into_inline_data_mut(self) -> InlineDataMut<'a, S> {
                InlineDataMut::$ty(self)
            }
        })*

        $(impl<'a, S: InPlace> InlineVal<'a> for &'a $csum_ty<S> {
            fn inline_data(self) -> InlineDataRef<'a> {
                InlineDataRef { csum: Some(&self.csum), data: self.data() }
            }
        }

        impl<'a, S: InPlace> InlineValMut<'a, S> for &'a mut $csum_ty<S> {
            fn into_inline_data_mut(self) -> InlineDataMut<'a, S> {
                InlineDataMut::$csum_ty(self)
            }
        })*

        pub enum InlineDataMut<'a, S: InPlace> {
            $($ty(&'a mut $ty<S>),)*
            $($csum_ty(&'a mut $csum_ty<S>),)*
        }

        impl<S: InPlace> InlineDataMut<'_, S> {
            pub fn data(&mut self) -> &mut [u8] {
                match self {
                    $(Self::$ty(v) => v.data_mut(),)*
                    $(Self::$csum_ty(v) => v.data_mut(),)*
                }
            }

            pub fn csum(&mut self) -> Option<&mut InlineDataCsum> {
                match self {
                    $(Self::$ty(_) => None,)*
                    $(Self::$csum_ty(v) => Some(&mut v.csum),)*
                }
            }
        }
    };
}
inline_vals!(InlineData, IndirectInlineData; InlineDataV2, IndirectInlineDataV2);

impl InlineData {
    /// An inline_data's value: @data, collected.
    pub fn new(data: impl DstInit<[u8]>) -> impl DstInit<In<Self, Validated>> {
        collect(Default::default(), data)
    }
}

impl InlineDataV2 {
    /// An inline_data_v2's value: @data, collected, and @csum, its checksum.
    pub fn new(csum: InlineDataCsum, data: impl DstInit<[u8]>) -> impl DstInit<In<Self, Validated>> {
        collect(InlineDataV2Whole { v: Val { __nothing: [] }, csum }, data)
    }
}

impl IndirectInlineData {
    /// An indirect_inline_data's value: no references yet, and @data,
    /// collected.
    pub fn new(data: impl DstInit<[u8]>) -> impl DstInit<In<Self, Validated>> {
        collect(Default::default(), data)
    }
}

impl IndirectInlineDataV2 {
    /// An indirect_inline_data_v2's value: no references yet, @data,
    /// collected, and @csum, its checksum.
    pub fn new(csum: InlineDataCsum, data: impl DstInit<[u8]>) -> impl DstInit<In<Self, Validated>> {
        let head = IndirectInlineDataV2Whole { v: Val { __nothing: [] }, refcount: Le64::new(0), csum };
        collect(head, data)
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
    pub fn of<V: ?Sized + BkeyVal<State: InPlace>>(k: BkeySC<'a, V>) -> Option<Self> {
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

impl<'a, S: InPlace + KeyState> InlineDataMut<'a, S> {
    /// None if it isn't inline data.
    pub fn of<V: ?Sized + BkeyVal<State = S>>(k: BkeyS<'a, V>) -> Option<Self> {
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
    /// For data @r's, then the @zeroes it's padded with, written now with
    /// @opts: offset 0, the checksum @opts' data_checksum says - none for none,
    /// or for nocow - never an encryption type, whatever the filesystem is.
    pub fn new(fs: &Fs, opts: &IoOpts, r: BioRange<'_>, zeroes: usize) -> Self {
        let ty = if opts.nocow {
            CsumType::none
        } else {
            opts.data_checksum.to_type(fs, true)
        };
        Self { csum_type: ty.into(), csum: ty.checksum_unkeyed_range(r, zeroes), ..Default::default() }
    }

    pub fn poisoned(&self) -> bool {
        self.flags.has(InlineDataCsumFlag::poisoned)
    }
}

pub(crate) fn csum_validate(v: &BkeyValidate<'_, '_>, h: &InlineDataCsum)
    -> Result<(), BchError>
{
    let ty = h.csum_type.get();
    bkey_fsck_err_on!(v, ty.known().is_none() || ty.is_encryption(),
                      inline_data_csum_type_bad, "inline data with checksum type {}", ty.0)
}

impl BkeyOps for InlineData {
    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, InlineData<Unvalidated>>) {
        k.v().inline_data().to_text(out)
    }
}

impl BkeyOps for InlineDataV2 {
    fn validate(v: &BkeyValidate<'_, '_, InlineDataV2<Unvalidated>>) -> Result<(), BchError> {
        csum_validate(&v.into(), &v.k.v().csum)
    }

    #[cold]
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, k: BkeySC<'_, InlineDataV2<Unvalidated>>) {
        k.v().inline_data().to_text(out)
    }
}

/// @k, in @btree, failed its checksum, read at @read_pos: poisoned, and with
/// @record its damage recorded at @read_pos, in the one transaction - so a
/// key's damage is recorded once, as it's poisoned, however many reads fail
/// on it before that's committed. In a task: a read may hold page locks a
/// commit mustn't wait under. Nothing on a read-only filesystem, as a
/// pointer extent's poisoning.
pub(crate) fn poison(fs: &Fs, btree: Btree, k: BkeySC<'_>, read_pos: Bpos, record: bool) {
    let Some(write) = fs.writes.tryget() else { return };
    let key = BtreeKeyBuf::new(btree, 0, k);

    if let Err(e) = write.spawn(|_| Spawn::Queue(Queue::system_dfl()), async move |w: &WriteRef| poison_task(w, key, read_pos, record).await) {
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
        let mut d = InlineDataMut::of(n.as_s()).expect("inline data");
        let h = d.csum().expect("inline data with a checksum");
        if h.poisoned() {
            return Ok(());
        }
        h.flags |= InlineDataCsumFlag::poisoned;
        t.update(&iter, n, UpdateTriggerFlags::INTERNAL_SNAPSHOT_NODE)?;

        if record {
            damage::record(t, read_pos, id::data_read_csum_err)?;
        }
        Ok(())
    });

    if let Some(e) = ret.err().filter(|e| !e.matches(Errno::EROFS)) {
        ratelimit!(fs.log()).err(message!(
            "poisoning inline data that failed its checksum: {}\n  {}",
            e, key.key().to_text(fs)));
    }
}
