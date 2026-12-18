// SPDX-License-Identifier: GPL-2.0

//! Compat: metadata as an older version, or a machine of the other
//! endianness, wrote it - made this version's and this machine's on read, and
//! back on write.
//!
//! Each transform is its own inverse, or paired with its inverse by @write,
//! so read then write is the identity. A node's header's is
//! compat_btree_node(), btree/validate.rs.
//!
//! Every transform is of metadata not yet validated: the key-level entry
//! points, BkeyOps::swab() and compat(), take Unvalidated keys.

use crate::btree::bkey::{prelude::BkeyVMut, AnyKey, AnyKeyS, AnyVal_match, BKEY_FORMAT_CURRENT, BkeyOps, BkeyP};
use crate::btree::node::NodeMeta;
use crate::format::{Bkey, BkeyFormat, Btree, DiskBpos, MetadataVersion};
use crate::fs::Fs;
use crate::util::vstructs::{plain_bytes_mut, Unvalidated};

impl DiskBpos {
    /// Byte-swapped, as written by a machine of the other endianness: every
    /// byte reversed - a bpos's fields are in reverse order on big endian, so
    /// that's each field swapped and the order flipped.
    pub fn swab(&mut self) {
        plain_bytes_mut(self).reverse();
    }
}

fn bkey_swab_key(f: &BkeyFormat, k: &mut BkeyP<Unvalidated>) {
    k.as_bytes_mut()[BkeyP::<Unvalidated>::KEY_START..f.key_u64s as usize * size_of::<u64>()].reverse();
}

/// @k, in node @b of @btree that @version on a machine @big_endian or not
/// wrote, made this version's and this machine's to read, or back to
/// @write: each step in reverse to write.
///
/// @b is None for a journal key's, never packed. @k isn't yet validated: one
/// that can't be a key - too short, or packed with no node's format - is left
/// for validate.
pub fn bkey_compat(fs: Option<&Fs>, btree: Btree, version: MetadataVersion, big_endian: bool,
                   write: bool, b: Option<&NodeMeta>,
                   k: &mut BkeyP<Unvalidated>) {
    let f = match (k.is_packed(), b) {
        (false, _)      => &BKEY_FORMAT_CURRENT,
        (true, Some(b)) => &b.format,
        (true, None)    => return,
    };
    if !k.u64s_valid(f) {
        return;
    }

    /*
     * Do these operations in reverse order in the write path:
     */
    const NR_COMPAT: u32 = 2;
    for i in 0..NR_COMPAT {
        match if write { NR_COMPAT - 1 - i } else { i } {
            0 => {
                if big_endian != cfg!(target_endian = "big") {
                    bkey_swab_key(f, k);
                } else if cfg!(CONFIG_BCACHEFS_DEBUG) {
                    bkey_swab_key(f, k);
                    bkey_swab_key(f, k);
                }
            }
            1 => {
                let mut uk = Bkey::new();
                let u: AnyKeyS<'_, Unvalidated> = match <&mut AnyKey<Unvalidated>>::try_from(&mut *k) {
                    Ok(u) => u.into(),
                    Err(k) => match b.map(|b| k.disassemble_mut(b, &mut uk)) {
                        Some(Ok(u)) => u,
                        _ => return,
                    },
                };

                AnyVal_match!(u.typed(), T(mut u) => {
                    if big_endian != cfg!(target_endian = "big") {
                        T::swab(fs, u.as_s());
                    }
                    T::compat(btree, version, big_endian, write, u);
                }, unknown(_) => {});
            }
            _ => unreachable!(),
        }
    }
}
