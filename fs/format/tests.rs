// SPDX-License-Identifier: GPL-2.0

//! The library's code over the on-disk format's types: what a real layout
//! exercises that a type made up for the test wouldn't - and, in sections,
//! what no real layout uses yet, on types made up for it.

mod vstructs {
    use crate::util::vstructs::*;
    use crate::format::{JsetEntryRef, JsetEntryType, SbFieldType};
    use crate::format::{Sb, AnySbField, SbFieldClean, BtreeNodeEntry, Jset, JsetEntry};
    use crate::types::{Le32, Le64};
    use crate::util::projections::{View, ViewMut};
    use cstruct_macros::{Plain, View};

    /// @v's bytes, at @at in @buf.
    fn put<T: Plain>(buf: &mut [u64], at: usize, v: &T) {
        let b = plain_bytes(v);
        plain_bytes_mut(buf)[at..at + b.len()].copy_from_slice(b);
    }

    fn bytes(buf: &[u64]) -> &[u8] {
        plain_bytes(buf)
    }

    fn entry(u64s: usize) -> Head<JsetEntry> {
        let mut e = Head::<JsetEntry>::default();
        e.set_u64s(u64s);
        e
    }

    /// A jset of two jset_entries, of 1 and 3 u64s past their headers: and,
    /// with @second's u64s for the second, the jset's u64s saying 1 + 1 + 1
    /// + 3 still.
    fn jset(second: usize) -> Vec<u64> {
        let hdr = size_of::<Head<Jset>>();
        let mut buf = vec![0u64; hdr / 8 + 6];
        let mut j = Head::<Jset>::default();
        j.set_u64s(6);
        put(&mut buf, 0, &j);
        put(&mut buf, hdr, &entry(1));
        put(&mut buf, hdr + 16, &entry(second));
        buf
    }

    /// A validated jset is as long as its count says, and so is each of its
    /// entries.
    #[test]
    fn entries_walk_variable_size_entries() {
        let buf = jset(3);
        // SAFETY: valid, as built
        let j = unsafe { Jset::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().assume_validated() };
        assert_eq!(j.as_bytes().len(), buf.len() * 8);
        let es: Vec<_> = j.start.iter().collect();
        assert_eq!(es.len(), 2);
        assert_eq!((es[0].u64s(), es[1].u64s()), (1, 3));
        assert_eq!(es[1].bytes(), 32);
    }

    /// A data_usage entry is as long as its u64s say, its arm what's past its
    /// header; r's devs are in the arm's tail. One shorter than the arm's
    /// fields isn't one.
    #[test]
    fn data_usage_entry() {
        let mut buf = [0u64; 3];
        let mut e = entry(2);
        e.type_ = JsetEntryType::data_usage.0 as u8;
        put(&mut buf, 0, &e);
        buf[1] = 77;                            // v
        buf[2] = 1 | 2 << 8 | 1 << 16 | 3 << 24 | 5 << 32; // r: data_type, nr_devs 2, nr_required, devs 3, 5
        // SAFETY: valid, as built
        let e = unsafe { JsetEntry::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().assume_validated() };
        let Ok(JsetEntryRef::data_usage(u)) = e.typed() else { panic!("a data_usage entry") };
        assert_eq!((u.v.get(), u.as_bytes().len()), (77, 16));
        assert_eq!(&u._rest[..u.r.nr_devs as usize], [3, 5]);

        let mut e = entry(1);
        e.type_ = JsetEntryType::data_usage.0 as u8;
        put(&mut buf, 0, &e);
        let e = JsetEntry::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        assert_eq!(e.as_bytes().len(), 16);
        assert!(e.typed().is_err());
    }

    /// Where a vstruct's u64s count from: past its header, from its start
    /// (start = 0), past the header it embeds.
    #[test]
    fn vstruct_bytes() {
        let mut buf = [0u64; 8];

        put(&mut buf, 0, &entry(3));
        assert_eq!(JsetEntry::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().bytes(), 8 + 24);

        let mut f = Head::<AnySbField>::default();
        f.set_u64s(3);
        put(&mut buf, 0, &f);
        assert_eq!(AnySbField::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().bytes(), 24);

        let mut b = ::pin_init::zeroed::<Head<BtreeNodeEntry>>();
        b.keys.set_u64s(3);
        put(&mut buf, 0, &b);
        assert_eq!(BtreeNodeEntry::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().bytes(), 16 + 24 + 24);
    }

    /// A superblock of one u64 past its header, and in it a field of @u64s.
    fn sb(field_u64s: usize) -> Vec<u64> {
        let hdr = size_of::<Head<Sb>>();
        let mut buf = vec![0u64; hdr / 8 + 1];
        let mut sb = ::pin_init::zeroed::<Head<Sb>>();
        sb.set_u64s(1);
        put(&mut buf, 0, &sb);
        let mut f = Head::<AnySbField>::default();
        f.set_u64s(field_u64s);
        put(&mut buf, hdr, &f);
        buf
    }

    /// Bytes nothing has validated: a count past them is an error when the
    /// value's made, and an entry past its container's an error in the walk,
    /// which ends there.
    #[test]
    fn unvalidated_counts_are_checked() {
        let buf = jset(3);
        let j = Jset::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        let mut walk = j.start.iter();
        let es: Vec<_> = walk.by_ref().collect();
        assert!(walk.error().is_none());
        assert_eq!((es[0].u64s(), es[1].u64s()), (1, 3));
        assert_eq!(es[1].as_bytes().len(), 32);

        let buf = jset(4);
        let j = Jset::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        let mut walk = j.start.iter();
        assert_eq!(walk.by_ref().count(), 1);
        assert!(matches!(walk.error(), Some(VStructError::Overrun { want: 40, have: 32, .. })));

        let hdr = size_of::<Head<Jset>>();
        assert!(matches!(Jset::<Unvalidated>::from_bytes(&bytes(&buf)[..hdr + 8]),
                         Err(VStructError::Overrun { want, have, .. }) if want == hdr + 48 && have == hdr + 8));
    }

    /// A superblock field of no u64s says it's shorter than its own header:
    /// an error, not a walk that never ends.
    #[test]
    fn unvalidated_short_entry() {
        let buf = sb(0);
        let sb = Sb::<Unvalidated>::from_bytes(bytes(&buf)).unwrap();
        let mut walk = sb.start.iter();
        assert_eq!(walk.by_ref().count(), 0);
        assert!(matches!(walk.error(), Some(VStructError::Short { len: 0, .. })));
    }

    /// A section counts from its start, its header's included; its arm is
    /// what's past the header, its entries from the arm's start[] - unsized
    /// ones, each as long as it says.
    #[test]
    fn entries_start_at_start() {
        let (hdr, start) = (size_of::<Head<AnySbField>>(), size_of::<SbFieldClean>());
        let mut buf = vec![0u64; (hdr + start) / 8 + 2];
        let mut f = Head::<AnySbField>::default();
        f.set_u64s(buf.len());
        f.type_ = Le32::new(SbFieldType::clean.0);
        put(&mut buf, 0, &f);
        put(&mut buf, hdr + start, &entry(1));
        // SAFETY: valid, as built
        let f = unsafe { AnySbField::<Unvalidated>::from_bytes(bytes(&buf)).unwrap().assume_validated() };
        let clean = f.arm::<SbFieldClean<Validated>>().expect("a clean section");
        assert_eq!(clean.as_bytes().len(), buf.len() * 8 - hdr);
        let es: Vec<_> = clean.start().iter().collect();
        assert_eq!(es.len(), 1);
        assert_eq!((es[0].u64s(), es[0].as_bytes().len()), (1, 16));
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Plain, View)]
    struct Hdr { u64s: Le32, ty: Le32 }

    /// A section that grew: 40 bytes now, 24 once - before @next and @last.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Plain, View)]
    struct Grown { hdr: Hdr, old: [Le64; 2], next: Le64, last: Le64, _tail: [u64; 0] }

    /// A Grown of @u64s: its header, then 2, 3, ... in each u64 after.
    fn grown(u64s: usize) -> Vec<u64> {
        let mut buf: Vec<u64> = (0..u64s as u64).map(|i| i + 1).collect();
        put(&mut buf, 0, &Hdr { u64s: Le32::new(u64s as u32), ty: Le32::new(7) });
        buf
    }

    /// The fields an older, shorter version has read as they are; the ones
    /// it lacks, as zero.
    #[test]
    fn view_reads_zero_past_the_end() {
        let full = grown(5);
        let v = View::<Grown>::new(bytes(&full));
        assert_eq!((v.next().get(), v.last().get()), (4, 5));
        assert_eq!(v.whole(), Some(&v.get()));

        let short = grown(3);
        let v = View::<Grown>::new(bytes(&short));
        assert_eq!(v.hdr().ty().get(), 7);
        assert_eq!(v.old().get(), [2, 3]);
        assert_eq!((v.next().get(), v.last().get()), (0, 0));
        assert_eq!(v.get(), Grown { hdr: Hdr { u64s: Le32::new(3), ty: Le32::new(7) },
                                    old: [Le64::new(2), Le64::new(3)], ..Default::default() });
        assert_eq!(v.whole(), None);
        assert_eq!((v.as_bytes().len(), v.old().as_bytes().len(), v.last().as_bytes().len()),
                   (24, 16, 0));

        // half an array there: the half there is read, the rest is zero
        let half = grown(2);
        assert_eq!(View::<Grown>::new(bytes(&half)).old().get(), [2, 0]);

        // nothing there at all
        assert_eq!(View::<Grown>::new(&[]).hdr().ty().get(), 0);
    }

    /// A field the bytes have can be set; one past the end is an error, and
    /// writes nothing.
    #[test]
    fn view_set_past_the_end_errors() {
        let mut short = grown(3);
        let mut v = ViewMut::<Grown>::new(plain_bytes_mut(&mut short[..]));
        v.old().set([20, 30]).unwrap();
        assert_eq!(v.get().old, [Le64::new(20), Le64::new(30)]);

        let e = v.last().set(9).unwrap_err();
        assert_eq!((e.field, e.at, e.size, e.len), ("last", 32, 8, 24));
        assert!(e.to_string().ends_with("Grown: last at 32..40 is past its end (24 bytes); grow it first"),
                "{e}");
        assert!(v.whole_mut().is_none());
        assert_eq!(short, grown(3).iter().enumerate()
                   .map(|(i, &x)| match i { 1 => 20, 2 => 30, _ => x }).collect::<Vec<_>>());
    }
}

mod dst_room {
    use crate::data_structures::dst_room::*;
    use crate::format::Sb;
    use crate::util::alloc::{AlignedBox, Flags};

    /// realloc_into() keeps the storage, not the T: what a T read in parts
    /// has so far - its header, saying it's longer than its room - is kept,
    /// and never made a T past its room.
    #[test]
    fn realloc_keeps_storage() {
        let zeroed = |n| AlignedBox::<[u64], 8>::try_new_zeroed_slice_gfp(n, Flags::empty()).unwrap();
        let mut b = zeroed(2);
        b.copy_from_slice(&[u64::MAX, 7]);
        let mut r = DstRoomIn::<Sb<crate::util::vstructs::Unvalidated>, _>::from_storage(b);

        r.realloc_into(zeroed(4));
        assert_eq!(r.elems(), [u64::MAX, 7, 0, 0]);
        r.realloc_into(zeroed(1));
        assert_eq!(r.elems(), [u64::MAX]);
    }
}

mod strided {
    use crate::alloc::replicas_format::ReplicasEntryV1;
    use crate::data_structures::dst_room::{collect, DstInit};
    use crate::data_structures::strided::*;
    use crate::util::vstructs::{Head, Validated};

    /// A push makes a T in a slot, zero past it; a restride keeps each
    /// slot's bytes at its start, zero after; swap and copy move whole slots.
    #[test]
    fn buf() {
        type E = ReplicasEntryV1<Validated>;
        fn entry(devs: &[u8]) -> impl DstInit<E> + '_ {
            collect::<E, _, _>(Head::<E>::default(), devs.iter().copied())
        }

        let mut b = StridedBuf::<E>::with_capacity(3, 5).unwrap();
        for devs in [&[1][..], &[2], &[3, 4]] {
            b.push(entry(devs)).unwrap();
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

mod typeinfo {
    use crate::typeinfo::*;
    use crate::bcachefs_ioctl::IoctlFsckOffline;
    use crate::format::SbHead;
    use crate::snapshots::format::Snapshot;

    fn snapshot_info() -> &'static StructInfo {
        <Snapshot as TypeInfo>::INFO
    }

    #[test]
    fn snapshot_table() {
        let info = snapshot_info();
        assert_eq!(info.name, "Snapshot");
        assert_eq!(info.size, core::mem::size_of::<Snapshot>());
    }

    #[test]
    fn resolve_paths() {
        let info = snapshot_info();

        let r = resolve(info, "parent").unwrap();
        assert_eq!(r.offset, 4);
        assert!(matches!(
            r.kind,
            FieldKind::Int { bytes: 4, endian: Endian::Little, signed: false }
        ));

        let r = resolve(info, "children[1]").unwrap();
        assert_eq!(r.offset, 12);

        // nested struct access
        let r = resolve(info, "btime.hi").unwrap();
        assert_eq!(r.offset, 48);

        assert!(matches!(
            resolve(info, "children[2]"),
            Err(ResolveError::IndexOutOfBounds { idx: 2, n: 2, .. })
        ));
        assert!(matches!(
            resolve(info, "nonexistent"),
            Err(ResolveError::NoSuchField { .. })
        ));
        assert!(matches!(
            resolve(info, "parent.x"),
            Err(ResolveError::NotAStruct { .. })
        ));
    }

    /// A trailing `[T; 0]` is C's flexible array member, indexable past
    /// zero; anywhere else it's a zero-length array.
    #[test]
    fn flex_array_tail() {
        let info = <crate::util::vstructs::Head<IoctlFsckOffline> as TypeInfo>::INFO;
        let devs = info.fields.iter().find(|f| f.name == "devs").unwrap();
        assert!(matches!(devs.kind, FieldKind::VarTail { stride: 8, .. }));

        let r = resolve(info, "devs[1]").unwrap();
        assert_eq!(r.offset, 32);
        assert!(matches!(
            r.kind,
            FieldKind::Int { bytes: 8, endian: Endian::Native, signed: false }
        ));
    }

    /// A #[whole] type's one section to the end is its tail, as a trailing
    /// `[T; 0]` was: a damage key's entries, each a u128 bitfield whose
    /// last_error_time crosses bit 64.
    #[test]
    fn section_tail() {
        let info = <crate::init::damage_format::Damage as TypeInfo>::INFO;
        let entries = info.fields.iter().find(|f| f.name == "entries").unwrap();
        assert!(matches!(entries.kind, FieldKind::VarTail { stride: 16, .. }));
        assert_eq!(entries.offset, 0);

        let mut buf = [0u8; 32];
        let field = |path| resolve_with_bits(info, path).unwrap();
        let (id, nr, last) = (field("entries[1].v.id"), field("entries[1].v.nr"),
                              field("entries[1].v.last_error_time"));
        assert_eq!(last.offset, 16);

        write_scalar(&mut buf, &id, 10).unwrap();
        write_scalar(&mut buf, &nr, 1).unwrap();
        write_scalar(&mut buf, &last, (1 << 40) - 1).unwrap();
        assert_eq!(read_scalar(&buf, &id).unwrap(), 10);
        assert_eq!(read_scalar(&buf, &nr).unwrap(), 1);
        assert_eq!(read_scalar(&buf, &last).unwrap(), (1 << 40) - 1);
        assert_eq!(&buf[16..32], &(10u128 | 1 << 16 | ((1u128 << 40) - 1) << 48).to_le_bytes());
        assert_eq!(&buf[..16], &[0; 16]);

        // the whole word is wider than a scalar
        assert!(matches!(read_scalar(&buf, &field("entries[1].v")), Err(AccessError::NotScalar)));
    }

    #[test]
    fn scalar_roundtrip() {
        let info = snapshot_info();
        let mut buf = [0u8; core::mem::size_of::<Snapshot>()];

        let r = resolve(info, "parent").unwrap();
        write_scalar(&mut buf, &r, 249).unwrap();
        assert_eq!(read_scalar(&buf, &r).unwrap(), 249);
        assert_eq!(&buf[4..8], &249u32.to_le_bytes());

        assert!(matches!(
            write_scalar(&mut buf, &r, 1 << 33),
            Err(AccessError::Overflow { .. })
        ));

        // short value: fields beyond the end must not read or write
        let r = resolve(info, "subvol").unwrap();
        assert!(matches!(
            read_scalar(&buf[..8], &r),
            Err(AccessError::OutOfBounds { .. })
        ));
    }

    #[test]
    fn to_text() {
        let info = snapshot_info();
        let mut buf = [0u8; core::mem::size_of::<Snapshot>()];
        let r = resolve(info, "parent").unwrap();
        write_scalar(&mut buf, &r, 249).unwrap();

        let mut s = String::new();
        struct_to_text(&mut s, info, &buf).unwrap();
        assert!(s.contains("parent: 249"), "{s}");
        assert!(s.contains("children: [0, 0]"), "{s}");
    }

    #[test]
    fn member_resolution() {
        let info = snapshot_info();

        // a bare member name resolves to its bits of the word
        let r = resolve_with_bits(info, "no_keys_obsolete").unwrap();
        assert!(matches!(r.kind, FieldKind::Bits { lo: 3, hi: 4, .. }));
        assert_eq!(r.offset, 0); // Snapshot.flags

        // qualified, through the word
        let r = resolve_with_bits(info, "flags.subvol_obsolete").unwrap();
        assert!(matches!(r.kind, FieldKind::Bits { lo: 1, hi: 2, .. }));

        assert!(resolve_with_bits(info, "flags.nonexistent").is_err());
    }

    #[test]
    fn member_roundtrip() {
        let info = snapshot_info();
        let mut buf = [0u8; core::mem::size_of::<Snapshot>()];

        let r = resolve_with_bits(info, "no_keys_obsolete").unwrap();
        write_scalar(&mut buf, &r, 1).unwrap();
        assert_eq!(read_scalar(&buf, &r).unwrap(), 1);
        assert_eq!(buf[0], 8); // NO_KEYS is bit 3

        // read-modify-write leaves neighbouring bits alone
        let r2 = resolve_with_bits(info, "flags.subvol_obsolete").unwrap();
        assert_eq!(read_scalar(&buf, &r2).unwrap(), 0);

        assert!(matches!(
            write_scalar(&mut buf, &r, 2),
            Err(AccessError::BitsOverflow { bits: 1, val: 2 })
        ));
    }

    #[test]
    fn bits_decode_display() {
        let info = snapshot_info();
        let mut buf = [0u8; core::mem::size_of::<Snapshot>()];
        buf[0] = 2 | 8; // SUBVOL_OBSOLETE | NO_KEYS_OBSOLETE

        let mut s = String::new();
        struct_to_text(&mut s, info, &buf).unwrap();
        assert!(s.contains("flags: 10 (subvol_obsolete|no_keys_obsolete)"), "{s}");
    }

    /// A #[bitfield]'s word reads and writes whole, as the integer it is, its
    /// members bits of it - as tests set an inode's bi_flags, a number.
    #[test]
    fn bitfield_word() {
        let info = <SbHead as TypeInfo>::INFO;
        let mut buf = [0u8; core::mem::size_of::<SbHead>()];
        let field = |path| resolve_with_bits(info, path).unwrap();
        let (word, clean, csum_type) = (field("flags0"), field("clean"), field("csum_type"));

        write_scalar(&mut buf, &word, 1 << 1 | 3 << 2).unwrap();
        assert_eq!(read_scalar(&buf, &clean).unwrap(), 1);
        assert_eq!(read_scalar(&buf, &csum_type).unwrap(), 3);

        write_scalar(&mut buf, &csum_type, 2).unwrap();
        assert_eq!(read_scalar(&buf, &word).unwrap(), 1 << 1 | 2 << 2);
        assert_eq!(&buf[word.offset..word.offset + 8], &(1u64 << 1 | 2 << 2).to_le_bytes());
    }

    /// A set stored on disk is a field kvdb reads: its word, and its members
    /// by name.
    #[test]
    fn set_field() {
        use crate::format::{SbFieldExt, SbFieldExtWhole};
        use crate::util::vstructs::plain_bytes;

        let mut e = SbFieldExtWhole::default();
        e.btrees_clean = crate::Btrees::of(crate::format::Btree::extents) | crate::format::Btree::inodes;

        let mut s = String::new();
        struct_to_text(&mut s, <SbFieldExt as TypeInfo>::INFO, plain_bytes(&e)).unwrap();
        assert!(s.contains("btrees_clean: 3 (extents|inodes)"), "{s}");
    }

    #[test]
    fn typed_accessors() {
        let mut s: Snapshot = Default::default();
        s.set_no_keys_obsolete(true);
        assert!(s.no_keys_obsolete());
        assert_eq!(s.flags.into_bits().get(), 8);
        s.set_no_keys_obsolete(false);
        assert!(!s.no_keys_obsolete());
        assert_eq!(s.flags.into_bits().get(), 0);
    }
}

mod sections {
    use crate::util::vstructs::*;
    use crate::types::Le16;
    use cstruct_macros::{whole, MaybeZeroable, TypeInfo};

    #[whole(sections(name: [u8] len(name_len)))]
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
    pub struct TestInner {
        pub name_len: u8,
    }

    #[whole(sections(
        tag:   [u8]         len(tag_len),
        inner: TestInner<S> at(inner_at) to_end,
    ))]
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
    pub struct TestOuter {
        pub tag_len:  u8,
        pub inner_at: u8,
    }

    #[test]
    fn nested() {
        let mut buf = [0u64; 3];
        let b = plain_bytes_mut(&mut buf);
        b[..2].copy_from_slice(&[3, 1]);
        b[2..5].copy_from_slice(b"abc");
        b[8] = 4;
        b[9..13].copy_from_slice(b"wxyz");

        let outer = <TestOuter<Unvalidated> as ArmRef>::arm_ref(plain_bytes(&buf)).expect("its head");
        assert!(outer.check_sections().is_ok());
        assert_eq!(outer.tag().ok(), Some(&b"abc"[..]));
        let inner = outer.inner().ok().expect("its inner section");
        assert_eq!(inner.name().ok(), Some(&b"wxyz"[..]));

        let mut bad = buf;
        plain_bytes_mut(&mut bad)[8] = 20;
        let outer = <TestOuter<Unvalidated> as ArmRef>::arm_ref(plain_bytes(&bad)).expect("its head");
        assert!(matches!(outer.check_sections(), Err(VStructError::Overrun { .. })));
    }

    #[whole(sections(words: [Le16] to_end))]
    #[repr(C)]
    #[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
    pub struct TestWords {
        pub n:   u8,
        pub pad: u8,
    }

    #[whole(sections(words: TestWords<S> len(words_len)))]
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, TypeInfo)]
    pub struct TestHolder {
        pub words_len: u8,
    }

    #[test]
    fn nested_len_is_bytes() {
        let mut buf = [0u64; 1];
        let b = plain_bytes_mut(&mut buf);
        b[0] = 6;
        b[3..7].copy_from_slice(&[1, 0, 2, 0]);

        let h = <TestHolder<Unvalidated> as ArmRef>::arm_ref(plain_bytes(&buf)).expect("its head");
        assert!(h.check_sections().is_ok());
        let w = h.words().ok().expect("its nested value");
        assert_eq!(w.words().iter().map(|w| w.get()).collect::<Vec<_>>(), [1, 2]);
    }
}
