//! Editing a key's entries in place - a PtrsMut key's, whose entries run to
//! its value's end: dropping an entry, or a pointer and what was only its, and
//! inserting one - each a TransBkey's, the key in its room, which knows its
//! size. By EntryPos, the walk's positions, each good until something before
//! it moves.

use super::*;
use crate::btree::{bkey::{BkeyI, BkeyS, KeyCursor}, iter::TransBkey};
use crate::data::extents::{ExtentCrcUnpacked, ExtentPtrDecoded};
use crate::data_structures::dst_room::{DstInit, Room};
use crate::data::extents_format::{ExtentCrc32, ExtentFlagsEntry, ExtentEntryType, ExtentCrc128, ExtentCrc64,
    ExtentFlags};

impl<C: KeyCursor> TransBkey<'_, '_, PtrsMut, C> {
    /// Where an entry inserted last goes: the value's end.
    pub fn entries_end(&self) -> EntryPos {
        EntryPos(self.as_sc().list().u64s())
    }

    /// Drop the entry at @at, whatever it is, the entries after it moving
    /// down. Panics if no entry starts at @at.
    pub fn drop_entry(&mut self, fs: &Fs, at: EntryPos) {
        let mut c = self.entries(key_entries, EntrySizes::of(fs));
        assert!(c.find(|o, _| o == at.0 * size_of::<u64>()), "no entry at u64 {} of a key's entries, to drop", at.0);
        c.remove_current();
    }

    /// Drop the pointer at @at and what was only its: the stripe_ptr before
    /// it, and the crc before it unless a pointer after it, before another
    /// crc, still has it.
    pub fn drop_ptr_entries(&mut self, fs: &Fs, at: EntryPos) {
        assert_eq!(self.extent_entries_at(fs).find(|(p, _)| *p == at).map(|(_, e)| EntryKind::of(e)),
                   Some(EntryKind::Ptr), "dropping the pointer at u64 {}, where there isn't one", at.0);

        let drop_crc = self.extent_entries_at(fs)
            .skip_while(|(p, _)| *p <= at)
            .map(|(_, e)| EntryKind::of(e))
            .find(|k| matches!(k, EntryKind::Crc | EntryKind::Ptr))
            != Some(EntryKind::Ptr);

        self.drop_entry(fs, at);

        let mut cur = at;
        while let Some((p, kind)) = entry_before(&*self, fs, cur) {
            match kind {
                EntryKind::Ptr => break,
                EntryKind::Crc if drop_crc => self.drop_entry(fs, p),
                EntryKind::Stripe => self.drop_entry(fs, p),
                _ => {}
            }
            cur = p;
        }
    }

    /// Drop the stripe_ptr of the first pointer to @dev - the last one
    /// before it, as C had it.
    ///
    /// XXX: C's - the stripe_ptr isn't forgotten at each pointer, so a
    /// pointer to @dev without its own would drop an earlier pointer's; and
    /// with none at all, C dereferences NULL, where this panics. Its callers
    /// pass devices with a stripe; for ec's conversion.
    pub fn drop_ec(&mut self, fs: &Fs, dev: u32) {
        let mut ec = None;
        let mut found = false;
        for (p, e) in self.extent_entries_at(fs) {
            match e {
                ExtentEntry::stripe_ptr(_) => ec = Some(p),
                ExtentEntry::ptr(ptr) if u32::from(ptr.dev()) == dev => {
                    found = true;
                    break;
                }
                _ => {}
            }
        }
        if found {
            let ec = ec.unwrap_or_else(|| panic!("dropping the stripe_ptr of the pointer to dev {dev}, with none"));
            self.drop_entry(fs, ec);
        }
    }
}

/// What an entry is, for the editing that drops what belongs to a pointer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryKind {
    Ptr,
    Crc,
    Stripe,
    Other,
}

impl EntryKind {
    fn of(e: ExtentEntry<'_>) -> Self {
        match e {
            ExtentEntry::ptr(_) => Self::Ptr,
            ExtentEntry::crc32(_) | ExtentEntry::crc64(_) | ExtentEntry::crc128(_) => Self::Crc,
            ExtentEntry::stripe_ptr(_) => Self::Stripe,
            _ => Self::Other,
        }
    }
}

/// @k's last entry before @at, and what kind it is: extent_entry_prev().
fn entry_before<K: BkeyV<Holds = PtrsMut>>(k: &K, fs: &Fs, at: EntryPos) -> Option<(EntryPos, EntryKind)> {
    k.extent_entries_at(fs)
        .take_while(|(p, _)| *p < at)
        .last()
        .map(|(p, e)| (p, EntryKind::of(e)))
}

/// A key with pointers' entries: its value's List.
fn key_entries(k: &mut BkeyI) -> &mut EntryList<Validated> {
    BkeyS::from(k).arm::<PtrsMut>().expect("a key with pointers").into_list_mut()
}

impl<C: KeyCursor> TransBkey<'_, '_, PtrsMut, C> {
    /// Insert @entries, in order, at @at, the entries from there moving up:
    /// __extent_entry_insert(); at entries_end(), appended. NoRoom if the
    /// key's room can't hold them, and the key's as it was.
    pub fn insert_entries(&mut self, fs: &Fs, at: EntryPos, entries: &[ExtentEntry<'_>])
        -> Result<(), C::Err>
    {
        let end = at == self.entries_end();
        let mut c = self.entries(key_entries, EntrySizes::of(fs));
        assert!(c.find(|o, _| o == at.0 * size_of::<u64>()) || end,
                "no entry at u64 {} of a key's entries, to insert at", at.0);
        // each put in ahead of the one after it
        for (i, e) in entries.iter().rev().enumerate() {
            if let Err(err) = c.insert(*e) {
                (0..i).for_each(|_| c.remove_current());
                return Err(err);
            }
        }
        Ok(())
    }

    /// insert_entries() of one.
    pub fn insert_entry(&mut self, fs: &Fs, at: EntryPos, entry: ExtentEntry<'_>)
        -> Result<(), C::Err>
    {
        self.insert_entries(fs, at, &[entry])
    }

    /// Its extent flags made @flags: its flags entry's, which comes first, or
    /// one inserted first - NoRoom if the buffer can't hold it. The caller
    /// requests the extent_flags incompat feature.
    pub fn extent_flags_set(&mut self, fs: &Fs, flags: ExtentFlags) -> Result<(), C::Err> {
        if let Some(ExtentEntryMut::flags(f)) = self.extent_entries_mut(fs).next() {
            f.set_flags(flags);
            return Ok(());
        }

        self.insert_entry(fs, EntryPos(0), ExtentEntry::flags(&ExtentFlagsEntry::new().with_flags(flags)))
    }

    /// @p inserted where its crc applies: its pointer, after its stripe_ptr if
    /// it has one. With no crc, first - after the extent flags entry if there
    /// is one, which has to come first; with a crc the key has an entry for,
    /// just after that entry;
    /// else after a new one, at the end. Only the last is an append: the
    /// others go ahead of pointers already there, renumbering them. NoRoom if
    /// the buffer can't hold it, and the key's as it was.
    pub fn insert_decoded_ptr(&mut self, fs: &Fs, p: &ExtentPtrDecoded) -> Result<(), C::Err> {
        let mut crc = None;

        let at = if p.crc == crc_none(self.k()) {
            match self.extent_entries(fs).next() {
                Some(e @ ExtentEntry::flags(_)) => EntryPos(e.bytes().len() / size_of::<u64>()),
                _ => EntryPos(0),
            }
        } else if let Some(at) = self.extent_entries_at(fs)
            .find(|&(_, e)| crc_unpack(self.k(), e) == Some(p.crc))
            .map(|(at, e)| EntryPos(at.0 + e.bytes().len() / size_of::<u64>()))
        {
            at
        } else {
            crc = Some(CrcEntry::pack(&p.crc, ExtentEntryType::crc32));
            self.entries_end()
        };

        let mut entries = ArrayVec::<ExtentEntry<'_>, 3>::new();
        entries.extend(crc.as_ref().map(CrcEntry::entry));
        if let Some(ec) = &p.ec {
            entries.push(ExtentEntry::stripe_ptr(ec));
        }
        entries.push(ExtentEntry::ptr(&p.ptr));
        self.insert_entries(fs, at, &entries)
    }

    /// We're writing another replica for this extent, so while we've got the
    /// data in memory we'll be computing a new checksum for the currently live
    /// data.
    ///
    /// If there are other replicas we aren't moving, and they are checksummed
    /// but not compressed, we can modify them to point to only the data that
    /// is currently live (so that readers won't have to bounce) while we've
    /// got the checksum we need: those under crc @old, to @new. False if it
    /// has no entry for @old.
    pub fn narrow_crc(&mut self, fs: &Fs, old: ExtentCrcUnpacked, new: ExtentCrcUnpacked)
        -> bool
    {
        assert!(!new.is_compressed() && new.offset == 0 && new.uncompressed_size == new.live_size,
                "narrowing to a crc that isn't of all its data, uncompressed");

        let k = *self.k();
        let Some((n, at, old_ty)) = self.extent_entries_at(fs).enumerate()
            .find(|(_, (_, e))| crc_unpack(&k, *e) == Some(old))
            .map(|(n, (at, e))| (n, at, e.ty()))
        else {
            return false;
        };

        for e in self.extent_entries_mut(fs).skip(n + 1) {
            match e {
                ExtentEntryMut::crc32(_) | ExtentEntryMut::crc64(_) | ExtentEntryMut::crc128(_) => break,
                ExtentEntryMut::ptr(p) => p.set_offset(p.offset() + u64::from(old.offset)),
                _ => {}
            }
        }

        // Narrowing advances the nonce by the old offset (encrypted extents),
        // which may no longer fit the old entry's nonce field: replace it with
        // a larger entry in the same position. The caller leaves room for a
        // crc128.
        let entry = CrcEntry::pack(&new, ExtentEntryType(old_ty));
        self.drop_entry(fs, at);
        self.insert_entry(fs, at, entry.entry()).expect("room for a crc128: narrowing's caller makes it");
        true
    }
}

/// A crc entry, of whichever width a crc packed into.
pub(crate) enum CrcEntry {
    Crc32(ExtentCrc32),
    Crc64(ExtentCrc64),
    Crc128(ExtentCrc128),
}

impl CrcEntry {
    /// @crc as the smallest crc entry it packs into, of type @min or larger.
    pub(crate) fn pack(crc: &ExtentCrcUnpacked, min: ExtentEntryType) -> Self {
        Self::pack_as(crc, crc_width(crc, min))
    }

    /// @crc as a crc entry of type @width, which it fits.
    fn pack_as(crc: &ExtentCrcUnpacked, width: ExtentEntryType) -> Self {
        use crate::data::extents_format::ExtentEntryType as t;

        match width {
            t::crc32 => Self::Crc32(ExtentCrc32::pack_fitting(crc)),
            t::crc64 => Self::Crc64(ExtentCrc64::pack_fitting(crc)),
            _        => Self::Crc128(ExtentCrc128::pack_fitting(crc)),
        }
    }

    pub(crate) fn entry(&self) -> ExtentEntry<'_> {
        match self {
            Self::Crc32(e)  => ExtentEntry::crc32(e),
            Self::Crc64(e)  => ExtentEntry::crc64(e),
            Self::Crc128(e) => ExtentEntry::crc128(e),
        }
    }
}

/// The smallest crc entry type @crc fits, of type @min or larger:
/// bch2_extent_crc_append()'s choice.
#[inline(always)]
fn crc_width(crc: &ExtentCrcUnpacked, min: ExtentEntryType) -> ExtentEntryType {
    use crate::data::extents_format::ExtentEntryType as t;

    if min.0 <= t::crc32.0 && ExtentCrc32::fits(crc) {
        t::crc32
    } else if min.0 <= t::crc64.0 && ExtentCrc64::fits(crc) {
        t::crc64
    } else if ExtentCrc128::fits(crc) {
        t::crc128
    } else {
        crate::bug!()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CrcPack<'a> {
    crc:   &'a ExtentCrcUnpacked,
    width: ExtentEntryType,
}

impl<'a> CrcPack<'a> {
    /// The crc entry @crc packs into, of type @min or larger, made where it
    /// goes: bch2_extent_crc_append().
    pub(crate) fn new(crc: &'a ExtentCrcUnpacked, min: ExtentEntryType) -> Self {
        CrcPack { crc, width: crc_width(crc, min) }
    }
}

unsafe impl<S: InPlace> DstInit<AnyExtentEntry<S>> for CrcPack<'_> {
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        let Some(bytes) = ExtentEntry::arm_bytes(self.width.0) else { crate::bug!() };
        at + bytes
    }

    #[inline(never)]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        DstInit::<AnyExtentEntry<S>>::init(CrcEntry::pack_as(self.crc, self.width).entry(), room, at)
    }
}
