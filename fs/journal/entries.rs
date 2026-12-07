// SPDX-License-Identifier: GPL-2.0

//! Journal entries written into a buffer - a jset's, the clean section's, a
//! reservation's - each whole, a u64 multiple, after the last.

use crate::format::{jset_entry_btree_keys, JSET_KEYS_U64s, JsetEntry};
use crate::util::vstructs::{List, ListWriter, Validated};

pub type EntryWriter<'a> = ListWriter<'a, JsetEntry<Validated>>;

/// The u64s of an entry holding an @E, its header and @E.
pub const fn entry_u64s<E>() -> usize {
    JSET_KEYS_U64s + size_of::<E>() / size_of::<u64>()
}

/// The room left in @w, filled with empty entries - of a header each - so
/// what's written uses all of it: res_put()'s fill.
pub fn pad(w: &mut EntryWriter<'_>) {
    while w.push(JsetEntry::new(0, 0, jset_entry_btree_keys::keys(List::empty()))).is_ok() {}
}
