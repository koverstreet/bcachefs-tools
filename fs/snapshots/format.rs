// SPDX-License-Identifier: GPL-2.0

use crate::format::{Le128, Val};
use crate::types::{Le32, Le64};
use cstruct_macros::{stable_enum, bitfield, grown, sized_val, BitfieldMembers, MaybeZeroable, Plain,
    TypeInfo};

pub const BCACHEFS_ROOT_SUBVOL: u32 = 1;

/// bi_subvol of an old version of a subvolume root whose subvolume is gone.
/// Subvolume IDs stop at i32::MAX (subvol_pos_bad), so it never names one.
pub const BCACHEFS_GONE_SUBVOL: u32 = u32::MAX;

#[sum_refinements::summand]
#[grown(from = creation_parent, bkey)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Subvolume {
    pub v: Val,
    #[members]
    pub flags: SubvolumeFlags,
    pub snapshot: Le32,
    pub inode: Le64,
    /*
     * Snapshot subvolumes form a tree, separate from the snapshot nodes
     * tree - if this subvolume is a snapshot, this is the ID of the
     * subvolume it was created from:
     *
     * This is _not_ necessarily the subvolume of the directory containing
     * this subvolume:
     */
    pub creation_parent: Le32,
    pub fs_path_parent: Le32,
    pub otime: Le128,

    pub state: Le32,
    pub pad: Le32,
}

#[stable_enum(open)]
/*
 * Subvolume lifecycle state: same codeword scheme as Snapshot.state
 * (below), additionally >= 14 bit flips from every snapshot state so a value
 * copied across key types reads as garbage, not a legal state:
 *
 * unlinked: unlinked from filesystem tree but still has open files
 * deleted:  no longer referenced, delete_dead_snapshots may delete
 */
#[repr(u32)]
pub enum SubvolumeState {
    live = 0x4ad5447e,
    unlinked = 0x2d358e8f,
    deleted = 0x3c6b2d4c,
}

#[bitfield(Le32)]
pub struct SubvolumeFlags {
    ro:                 bool,
    /*
     * We need to know whether a subvolume is a snapshot so we can know whether we
     * can delete it (or whether it should just be rm -rf'd)
     */
    snap:               bool,
    /* Obsolete */
    unlinked_obsolete:  bool,
    __:                 u29,
}

#[sum_refinements::summand]
#[grown(from = depth, bkey)]
#[repr(C)]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo, BitfieldMembers)]
pub struct Snapshot {
    pub v: Val,
    #[members]
    pub flags: SnapshotFlags,
    pub parent: Le32,
    pub children: [Le32; 2],
    pub subvol: Le32,
    /* corresponds to a SnapshotTree in BTREE_ID_snapshot_trees */
    pub tree: Le32,
    pub depth: Le32,
    pub skip: [Le32; 3],
    pub btime: Le128,

    pub state: Le32,
    pub pad: Le32,
}

#[stable_enum(open)]
/*
 * WILL_DELETE: leaf node that's no longer referenced by a subvolume, still has
 * keys, will be deleted by delete_dead_snapshots
 *
 * SUBVOL: true if a subvol points to this snapshot (why do we have this?
 * subvols are nonzero)
 *
 * DELETED: we never delete snapshot keys, we mark them as deleted so that we
 * can distinguish between a key for a missing snapshot (and we have no idea
 * what happened) and a key for a deleted snapshot (delete_dead_snapshots() missed
 * something, key should be deleted)
 *
 * NO_KEYS: we don't remove interior snapshot nodes from snapshot trees at
 * runtime, since we can't do the adjustements for the depth/skiplist field
 * atomically - and that breaks e.g. is_ancestor(). Instead, we mark it to be
 * deleted at the next remount; this tells us that we don't need to run the full
 * delete_dead_snapshots().
 *
 *
 * XXX - todo item:
 *
 * We should guard against a bitflip causing us to delete a snapshot incorrectly
 * by cross checking with the subvolume btree: delete_dead_snapshots() can take
 * out more data than any other codepath if it runs incorrectly
 */
/*
 * The state field licenses the most destructive thing the filesystem can do -
 * deleting user data - so corruption of it must be detectable, never
 * misinterpretable. Every state is a randomly generated codeword: a stray
 * memory stomper almost never lands on a legal state (4 legal values in a
 * 2^32 space; zero and all-ones are illegal, so a wiped field is detected,
 * not misread), and any two states are >= 14 bit flips apart (enforced
 * below), so sparse bit corruption can't turn one legal state into another.
 */
#[repr(u32)]
pub enum SnapshotState {
    live = 0x757c47a2,
    will_delete = 0x3316a8d2,
    no_keys = 0x372b5a01,
    deleted = 0x7cd4a225,
}

// The state codewords' distances, as the comment on SnapshotState
// says: every snapshot and subvolume state at least 14 bit flips from every
// other, of either kind, and 14 to 18 from a zeroed field and from an
// all-ones one. Every pair, from the enums - a state added is checked.
macro_rules! codewords {
    ([] $(($n:tt, $v:expr)),* $(,)?) => { &[$($v),*] };
}
const _: () = {
    let lists: [&[u32]; 2] = [SnapshotState_arms!(codewords []), SubvolumeState_arms!(codewords [])];
    let mut a = 0;
    while a < lists.len() {
        let mut i = 0;
        while i < lists[a].len() {
            let v = lists[a][i];
            assert!(v.count_ones() >= 14 && v.count_ones() <= 18,
                    "a state codeword within 14 bit flips of zero or of all ones");
            let mut b = a;
            while b < lists.len() {
                let mut j = if b == a { i + 1 } else { 0 };
                while j < lists[b].len() {
                    assert!((v ^ lists[b][j]).count_ones() >= 14,
                            "two state codewords within 14 bit flips of each other");
                    j += 1;
                }
                b += 1;
            }
            i += 1;
        }
        a += 1;
    }
};

macro_rules! states {
    ([$t:ident] $(($n:ident, $v:expr)),* $(,)?) => { &[$($t::$n),*] };
}

macro_rules! state_codewords {
    ($($t:ident),*) => { ::paste::paste! { $(
        impl $t {
            const ALL: &[$t] = [<$t _arms>]!(states [$t]);

            /// @raw, if it's a state.
            pub fn decode(raw: u32) -> Option<Self> {
                Self::ALL.iter().copied().find(|s| s.0 == raw)
            }

            /// The state nearest @raw, and how many bits away - the first, on a
            /// tie. Codewords are >= 14 bits apart, so within 6 bits the
            /// nearest is the original.
            pub fn nearest(raw: u32) -> (Self, u32) {
                Self::ALL.iter().map(|&s| (s, (raw ^ s.0).count_ones()))
                    .min_by_key(|&(_, dist)| dist)
                    .expect("an enum of states has states")
            }
        }
    )* } };
}
state_codewords!(SnapshotState, SubvolumeState);

#[bitfield(Le32)]
pub struct SnapshotFlags {
    /* Obsolete */
    will_delete_obsolete:   bool,
    subvol_obsolete:        bool,
    deleted_obsolete:       bool,
    no_keys_obsolete:       bool,
    __:                     u28,
}

/*
 * Snapshot trees:
 *
 * The snapshot_trees btree gives us persistent indentifier for each tree of
 * Snapshot nodes, and allow us to record and easily find the root/master
 * subvolume that other snapshots were created from:
 */
#[repr(C)]
#[sum_refinements::summand]
#[sized_val]
#[derive(Clone, Copy, Default, MaybeZeroable, Plain, TypeInfo)]
pub struct SnapshotTree {
    pub v: Val,
    pub master_subvol: Le32,
    pub root_snapshot: Le32,
}
