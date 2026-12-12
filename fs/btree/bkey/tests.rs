// SPDX-License-Identifier: GPL-2.0

use super::*;
use sum_refinements::Form;
use crate::alloc::lru_format::Lru;
use crate::format::{Bkey, BkeyType};
use crate::posix::inode_format::InodeGeneration;
use crate::snapshots::format::{Snapshot, Subvolume};
use crate::types::Le32;
use crate::util::thin::ThinRef;
use crate::util::vstructs::{len_at, plain_bytes, plain_bytes_mut, ArmRef, Unvalidated, VStructError};

/// A snapshot key from before depth, skip and btime - 24 bytes of its 64 -
/// reads as a snapshot: the fields it has as they are, the rest zero, not
/// what's in the buffer past it.
#[test]
fn bkey_short_value() {
    assert_eq!(Snapshot::MIN_VAL_SIZE, 24);

    let mut k = BkeyI::<Snapshot>::blank();
    k.v.subvol = Le32::new(5);
    k.v.children = [Le32::new(3), Le32::new(4)];
    k.v.depth = Le32::new(7);
    k.k.set_val_bytes(24);

    let s = BkeySC::from(k.as_ref()).arm::<Snapshot>().expect("a snapshot").v();
    assert_eq!((s.subvol.get(), s.children[0].get(), s.children[1].get()), (5, 3, 4));
    assert_eq!(s.depth().get(), 0);
    assert!(s.whole().is_none());
    assert!(BkeySC::from(k.as_ref()).arm::<Subvolume>().is_none());
}

/// A key by its type: a grown type's value its family's, an older value
/// of it read as one - inline too: dispatch is by type, as C's.
#[test]
fn bkey_typed_short_values() {
    let mut k = BkeyI::<Subvolume>::blank();
    k.v.snapshot = Le32::new(5);
    k.k.set_val_bytes(16);
    match BkeySC::from(k.as_ref()).typed() {
        AnyValTyped::subvolume(s) =>
            assert_eq!((s.v().snapshot.get(), s.v().fs_path_parent().get()), (5, 0)),
        _ => panic!("a subvolume"),
    }
    match k.as_ref().typed() {
        AnyValTyped::subvolume(s) =>
            assert_eq!((s.v.snapshot.get(), s.v.fs_path_parent().get()), (5, 0)),
        _ => panic!("a subvolume"),
    }

    let mut g = BkeyI::<InodeGeneration>::blank();
    g.v.bi_generation = Le32::new(3);
    assert_eq!(BkeySC::from(g.as_ref()).arm::<InodeGeneration>().map(|g| g.v().bi_generation.get()),
               Some(3));
    assert!(matches!(g.as_ref().typed(), AnyValTyped::inode_generation(_)));
}

/// A snapshot can't be had over fewer bytes than every snapshot has -
/// its floor, 24 - rather than reading past them; over 24, it can.
#[test]
fn bkey_unfloored() {
    let b = [0u64; 3];
    let b = plain_bytes(&b);
    assert!(<Snapshot<Unvalidated> as ArmRef>::arm_ref(&b[..16]).is_none());
    assert!(<Snapshot<Unvalidated> as ArmRef>::arm_ref(&b[..24]).is_some());
}

/// A subvolume key from before fs_path_parent - 16 bytes of its 48 - edited
/// in place has only the fields it has: one it lacks has no setter, a
/// write the key wouldn't carry. One grown whole does.
#[test]
fn bkey_edit_short_value() {
    let mut k = BkeyI::<Subvolume>::blank();
    k.k.set_val_bytes(16);
    let k = k.as_mut();

    assert!(k.arm::<Snapshot>().is_none());

    let s = BkeyS::from(&mut *k);
    let AnyValTyped::subvolume(mut s) = s.typed() else { panic!("a subvolume") };
    s.v_mut().snapshot = Le32::new(5);

    let mut full = BkeyI::<Subvolume>::blank();
    full.v.fs_path_parent = Le32::new(9);
    assert_eq!(full.v.fs_path_parent, 9);
    let s = BkeySC::from(&*k).arm::<Subvolume>().expect("a subvolume").v();
    assert_eq!((s.snapshot.get(), s.fs_path_parent().get()), (5, 0));
}

/// A key type's struct, and the type by its name.
#[test]
fn key_type_info() {
    assert_eq!(BkeyType::snapshot.info().unwrap().name, "Snapshot");
    assert_eq!("snapshot".parse::<BkeyType>().ok(), Some(BkeyType::snapshot));
    assert!("no_such_type".parse::<BkeyType>().is_err());
}

#[test]
fn bpos_successor_predecessor_carry() {
    let cases = [
        (spos(1, 2, 3),               spos(1, 2, 4)),
        (spos(1, 2, u32::MAX),        spos(1, 3, 0)),
        (spos(1, u64::MAX, u32::MAX), spos(2, 0, 0)),
        (POS_MIN,                     spos(0, 0, 1)),
    ];

    for (p, next) in cases {
        assert_eq!(p.successor(), next, "successor of {p}");
        assert_eq!(next.predecessor(), p, "predecessor of {next}");
    }
}

#[test]
#[should_panic(expected = "no position after SPOS_MAX")]
fn bpos_successor_of_max() {
    SPOS_MAX.successor();
}

#[test]
#[should_panic(expected = "no position before POS_MIN")]
fn bpos_predecessor_of_min() {
    POS_MIN.predecessor();
}

/// A key whose u64s says no more than its header, parsed as a type with a
/// sized value: shorter than any such key is, so an error - not a reference
/// claiming the value past the bytes.
#[test]
fn bkey_len_short() {
    let mut k = Bkey::default();
    k.u64s = (size_of::<Bkey>() / size_of::<u64>()) as u8;
    let mut b = [0u64; size_of::<Bkey>() / size_of::<u64>()];
    plain_bytes_mut(&mut b).copy_from_slice(plain_bytes(&k));

    assert!(matches!(len_at::<BkeyI<Lru>>(plain_bytes(&b), Bkey::bytes),
                     Err(VStructError::Short { len: 40, min: 48, .. })));
}

/// A packed compare orders keys as their positions do: positions clustered so
/// a format packs them in fields of every width, a few bits to whole words.
#[test]
fn packed_cmp_is_position_order() {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut rand = move || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };

    for round in 0..64u32 {
        let spread = |r: u64, bits: u32| if bits >= 64 { r } else { r & ((1u64 << bits) - 1) };
        let (inode, offset, snapshot) = (rand(), rand(), rand() as u32);
        let keys: [Bkey; 24] = core::array::from_fn(|_| {
            let mut k = Bkey::default();
            k.p = Bpos::new(inode.wrapping_add(spread(rand(), round % 3)),
                            offset.wrapping_add(spread(rand(), round)),
                            snapshot.wrapping_add(spread(rand(), round % 33) as u32)).into();
            k
        });

        let mut st = BkeyFormatState::new();
        keys.iter().for_each(|k| st.add_key(k));
        let f = st.done();
        let packed = keys.each_ref().map(|k| f.pack_key(k).expect("a key packs in its own format"));

        for (l, lp) in keys.iter().zip(&packed) {
            for (r, rp) in keys.iter().zip(&packed) {
                let c = f.try_cmp_bits::<Unvalidated>(f.key_bits(), ThinRef::from(&**lp), ThinRef::from(&**rp));
                assert_eq!(c, Ok(Bpos::from(l.p).cmp(&Bpos::from(r.p))), "{} vs {}, round {round}", l.p, r.p);
            }
        }
    }
}
