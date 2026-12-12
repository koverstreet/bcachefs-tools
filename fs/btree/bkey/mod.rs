// SPDX-License-Identifier: GPL-2.0

//! Keys: their types, the forms they're held in, and narrowing between them.
//! types.rs is the types and traits - key types and families, the forms
//! they're held in, the macros generating them; bpos.rs, cmp.rs and text.rs
//! are positions, comparisons, and to and from text; here is the header, the
//! struct bkey every form has.
//!
//! **Value types and key types.** A key's type is its value's: Extent,
//! c::Dirent, the c::bch_<name> structs of format.rs's bkey_val. A key type
//! is a BkeyTag, the tag and minimum size, and a summand of AnyVal, the sum
//! of every type, whose Validated is the value as a key read in place has
//! it, as long as k.u64s says - and Unvalidated, the same from outside.
//! Three kinds of value, each declared at its definition:
//!  - plain (#[sized_val]): every valid value is all of the struct, X<S> -
//!    in place it's X<Validated>, BkeyWhole, had by value; Unvalidated,
//!    X<Unvalidated>, plain;
//!  - grown (#[grown(.., bkey)]): an older value is shorter - in place it's
//!    the family's X<Validated>, the floor and the bytes there are; by value
//!    it's the struct, zero padded;
//!  - whole (#[whole(bkey)]): every valid value has the head, and maybe a tail -
//!    in place it's X<Validated>, as long as its u64s.
//! A key's state is its value's, and narrowing keeps it: an Unvalidated
//! key's arms are Unvalidated.
//! A key of any type's value is AnyVal, the default V. BkeyVal is what a
//! value type is - what V can be: these, a family, a BkeyWhole's struct.
//!
//! **Key families.** A family is a refinement of AnyVal, the types sharing a
//! trait - each lists it in its #[summand], and sum_refinements checks the
//! list against the impls: Ptrs (HasPtrs, data/ptrs.rs), Inodes (InodeVal,
//! posix/inode.rs), Indirect (IndirectVal, data/reflink.rs), Inline
//! (InlineVal, data/inline_data.rs), Extents (ExtentVal, data/extents.rs),
//! and there too Allocation, Data and UserData - what a key's type says of
//! its data - and Generic (bkey/ops.rs), the types a btree that doesn't list
//! them rejects only at commit: traits with nothing in them. k.is::<F>() asks a key whether it's one of F's.
//! A family's value is read through typed(), the enum of its types -
//! AnyValTyped's variants but its own, PtrsTyped.
//!
//! **Forms.** A key is held as a BkeySC<V> - borrowed, to read, Copy; a
//! BkeyS<V> - borrowed, to edit; a BkeyI<V> - header and value inline, by
//! reference, a DST as long as its u64s say; or a TransBkey<V> - in its
//! room, transaction memory to update, or any room by from_cursor()
//! (btree/iter.rs). Every form is a BkeyV -
//! its header, as_sc(), and arm() - and the editable ones BkeyVMut, as_s().
//! The same key in another form keeps V: From - BkeySC::from(&k),
//! BkeyS::from(&mut k) - or, generic over the form, as_sc(), as_s(). A key
//! converts to a family it's in by type, and a family to a wider one and to
//! AnyVal, by From too, in its form or one it converts to, keeping its
//! state; untyped() erases keeping the form, of any V. as_ref() is the BkeyI
//! a validated key is: an unvalidated one has none.
//!
//! A key in a btree node is a BkeyP<S> (packed.rs), in the node's format or
//! unpacked: a BkeyI is one, a BkeyP is a BkeyI only if it isn't packed, and
//! it's read by unpacking against its node, and compared by the node -
//! b.cmp_packed(l, r).
//!
//! Conversions go one way: BkeyI (and TransBkey) -> BkeyS -> BkeySC. A
//! BkeyI's value is inline, after its header; a BkeyS's is split, a
//! pointer of its own, which may be anywhere - an unpacked key's value is
//! still in the btree node. So a BkeyS isn't a bkey_i: what needs one -
//! btree_insert() - takes a BkeyI.
//!
//! **Narrowing.** arm::<K>() narrows any form to K, keeping the form: None
//! if the key isn't one. It consumes the key, as a type change does; to
//! narrow a borrow, as_s().arm(). typed() on an untyped key - or a family's
//! - is the match on its type. Lookups narrow the same way:
//! peek_slot_typed::<K>(). arm() checks the tag, and that the value is as
//! long as its type's shortest: a typed key's value is whole for its type,
//! in either state. The rest of its length is validate's, as in C.
//!
//! **Methods by value type.** A family's trait says what its keys can do -
//! HasPtrs, a key's entries - implemented on a reference to each of its
//! types' values; sum_refinements gives it to each form of a key armed to
//! the family, a reference type: the form is passed by value, as the
//! reference it is. A form trait builds on it for every form of key whose V
//! has it: BkeyVPtrs (the entry walk), BkeyVPtrsEdit (editing the entries),
//! BkeyVExtents (the unwritten and reservation tests). bkey::prelude has the
//! form traits, and KeyCursor, what holds a key in place and a key is copied
//! to.
//! What changes a key's size - inserting and dropping entries, dropping
//! pointers, cutting an extent - is TransBkey's alone: the other forms don't
//! know where the key is held, and its room does.
//!
//! **Copies.** MutBkey is what a mutable copy of a key read as V is: any
//! key's, as it is; a plain type's, itself; a grown type's, its whole struct,
//! grown (bkey_make_mut_noupdate()); a whole type's or a family's, itself,
//! as long as it is. bkey_reassemble() and bkey_reassemble_room() copy a
//! key keeping its V where the copy is still one (Mut = V). from_key() is
//! an owned copy of a plain or grown key, its u64s clamped to what it holds.

mod bpos;
mod cmp;
#[cfg(target_arch = "x86_64")]
mod compile;
mod format;
mod ops;
mod pack;
mod packed;
#[cfg(test)]
mod tests;
mod text;
mod types;

pub use self::bpos::*;
pub use self::cmp::*;
pub use self::format::*;
pub use self::ops::*;
pub use self::pack::*;
pub use self::packed::*;
pub use self::text::*;
pub use self::types::*;

use crate::format::{Bkey, BkeyFormatBits, BkeyType, Bpos, KEY_FORMAT_CURRENT};

/* DOC_LATEX(bkey-structures)
 *
 * \paragraph{Search keys and bkeys}
 *
 * The btree separates the search key (\texttt{struct bpos}) from the outer
 * container that holds a key and value (\texttt{struct bkey}).
 *
 * \begin{verbatim}
 * struct bpos {
 *     u64  inode;      // high bits of the search key
 *     u64  offset;     // middle bits
 *     u32  snapshot;   // low bits
 * };
 *
 * struct bkey {
 *     u8          u64s;    // size of key + value in u64s
 *     u8          format;  // internal: packed bkey format
 *     u8          type;    // value type (KEY_TYPE_extent, etc.)
 *     u8          pad;
 *     bversion    bversion;
 *     u32         size;    // extent size in sectors (0 for non-extents)
 *     struct bpos p;       // position (for extents: end position)
 * };
 * \end{verbatim}
 *
 * The three fields of \texttt{bpos} form a single large integer for
 * comparison. Not all code uses all fields---the inode field generally
 * corresponds to an inode number, and for extents the offset field
 * is the file offset. The snapshot field enables snapshot-aware lookups.
 *
 * The \texttt{type} field determines how the value is interpreted. Use
 * \texttt{bkey\_val\_u64s()} or \texttt{bkey\_val\_bytes()} to get the value
 * size---the \texttt{u64s} field includes the key header.
 *
 * For extents, \texttt{p.offset} points to the \emph{end} of the extent, not
 * the start. A key with offset 8 and size 8 covers sectors 0--7. This makes
 * ascending iteration over extent ranges more natural.
 *
 * \paragraph{Wrapper types}
 *
 * Values are stored inline with keys on disk, but due to packing they are
 * typically accessed via wrapper types that hold pointers:
 *
 * \begin{description}
 * \item[\texttt{bkey\_i}] Key with inline value (for allocation/insertion)
 * \item[\texttt{bkey\_s}] Key with split value (pointers to key and value)
 * \item[\texttt{bkey\_s\_c}] Constant key with split value (for lookups)
 * \end{description}
 *
 * Each value type generates corresponding typed wrappers. For example,
 * \texttt{struct bch\_xattr} generates:
 *
 * \begin{itemize}
 * \item \texttt{bkey\_i\_xattr} -- inline xattr key
 * \item \texttt{bkey\_s\_xattr} -- split xattr key
 * \item \texttt{bkey\_s\_c\_xattr} -- const split xattr key
 * \end{itemize}
 *
 * To convert from a generic \texttt{bkey\_s\_c} to a typed wrapper, use
 * \texttt{bkey\_s\_c\_to\_xattr(k)}. These accessors assert that the type
 * field matches, so always check \texttt{k.k->type} first:
 *
 * \begin{verbatim}
 * struct bkey_s_c k = bch2_btree_iter_peek(&iter);
 *
 * switch (k.k->type) {
 * case KEY_TYPE_xattr: {
 *     struct bkey_s_c_xattr xattr = bkey_s_c_to_xattr(k);
 *     // access xattr.v->x_name, etc.
 *     break;
 * }
 * }
 * \end{verbatim}
 *
 * See \S\ref{bkey-type-list} for the complete list of key types.
 */

pub const BKEY_U64S: usize = core::mem::size_of::<Bkey>() / core::mem::size_of::<u64>();

/// The empty key - new()'s, not zeroes, which say it's shorter than itself.
impl Default for Bkey {
    fn default() -> Self {
        Self::new()
    }
}

impl Bkey {
    /// Of type deleted, at POS_MIN, with no value: as bkey_init() sets.
    pub fn new() -> Self {
        Self {
            u64s:        BKEY_U64S as u8,
            format_bits: BkeyFormatBits::new().with_format(KEY_FORMAT_CURRENT as u8),
            ..::pin_init::zeroed()
        }
    }

    /// The whole key's, value and all: bkey_bytes().
    pub fn bytes(&self) -> usize {
        self.u64s as usize * size_of::<u64>()
    }

    /// As its u64s say: bkey_val_u64s().
    pub fn val_u64s(&self) -> usize {
        (self.u64s as usize).saturating_sub(BKEY_U64S)
    }

    pub fn val_bytes(&self) -> usize {
        self.val_u64s() * size_of::<u64>()
    }

    pub fn set_val_bytes(&mut self, bytes: usize) {
        let u64s = BKEY_U64S + bytes.div_ceil(size_of::<u64>());
        self.u64s = u8::try_from(u64s)
            .unwrap_or_else(|_| panic!("key of {u64s} u64s: a key is at most {} u64s", u8::MAX));
    }

    /// Make an extent @new_size long from where it starts: its end, its
    /// position, moves.
    pub fn resize(&mut self, new_size: u32) {
        self.p.offset = self.p.offset - self.size as u64 + new_size as u64;
        self.size = new_size;
    }

    pub fn key_type(&self) -> BkeyType {
        BkeyType(self.type_ as u32)
    }

    pub fn set_key_type(&mut self, t: BkeyType) {
        self.type_ = t.0 as u8;
    }

    /// The same header, format aside: bkey_fields_eq().
    pub fn fields_eq(&self, r: &Self) -> bool {
        self.u64s == r.u64s && self.type_ == r.type_ && self.p == r.p &&
            { self.bversion } == { r.bversion } && self.size == r.size
    }

    pub fn start_pos(&self) -> Bpos {
        Bpos::from(self.p).with_offset(self.start_offset())
    }

    pub fn start_offset(&self) -> u64 {
        self.p.offset.wrapping_sub(self.size as u64)
    }
}

impl BkeyType {
    pub fn is_deleted(self) -> bool {
        self == Self::deleted
    }

    pub fn is_whiteout(self) -> bool {
        matches!(self, Self::deleted | Self::whiteout)
    }

    /// A tombstone in an extents btree.
    pub fn is_extent_whiteout(self) -> bool {
        matches!(self, Self::deleted | Self::whiteout | Self::extent_whiteout)
    }

    pub fn is_hash_whiteout(self) -> bool {
        self == Self::hash_whiteout
    }
}
