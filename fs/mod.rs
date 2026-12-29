// SPDX-License-Identifier: GPL-2.0

//! bcachefs Rust support — crate root.
//!
//! The Rust sources live alongside the C they bind, organized by subsystem
//! (`fs/btree/*.rs` next to `fs/btree/*.c`, …); this file is the crate root
//! that ties them together. The generated C bindings are namespaced as `c`;
//! the kernel-compat types they reference (bio, locks, `__le*`/`__u*`) are
//! resolved from `bcachefs-shim` in userspace or the `kernel` crate in-kernel.

// no_std is not declared here: both kernel builds pass -Zcrate-attr=no_std on
// the command line - kbuild's Rust rule does it for CONFIG_RUST=y, and
// Makefile.rust.vendor's mod.o rule does it for CONFIG_RUST=n. Declaring it
// here as well was an unused_attributes error on the first of those, fatal
// under CONFIG_WERROR, and no cfg separates the two paths (both set --cfg
// kernel). The userspace build is std and wants none of it.
//
// This crate is edition 2021, where unsafe ops inside unsafe fns don't need an
// inner unsafe block; the in-kernel build compiles us with -D
// unsafe-op-in-unsafe-fn (the kernel's policy), so opt back out crate-wide
// rather than re-styling the hand-written fs/ code and bindgen's output.
#![allow(unsafe_op_in_unsafe_fn)]
// The in-kernel build enables missing_docs; the generated bindings (bindgen's C
// enums + the codegen *Typed enums) have undocumented variants. The kernel's
// own bindings crate allows it for the same reason.
#![allow(missing_docs)]
// The kernel passes its whole rust_allowed_features list as a crate attribute,
// and we take it as given - matching what the kernel permits is the point. Not
// using every feature in it is not a defect in this crate, but under
// -D warnings (CONFIG_WERROR) unused_features makes it a build failure.
#![allow(unused_features)]
// The kernel build's generated extern blocks reference kernel types bindgen
// flags as not FFI-safe (e.g. its_array); harmless, and allowed on the
// kernel's own bindings crate. Userspace's are clean, so there it warns.
#![cfg_attr(kernel, allow(improper_ctypes))]
// util/rcu.rs's FreeAnytime, an auto trait, which its frees specialize on
// (rustc_attrs is #[rustc_specialization_trait]). And #[in_place]'s futures:
// what holds a task in place, or a pool sized for a task's box, says its
// future's type. And util/task's TaskBox names the future an async closure
// makes from its home (async_fn_traits, in the trait's unboxed_closures
// form). And util/alloc's
// allocators are core's Allocator (allocator_api). And a vstruct family's
// impls for X<Whole> and for X<S: InPlace> don't overlap only as Whole isn't
// InPlace (with_negative_coherence). Unstable, as the kernel's own features
// are: the kernel build has RUSTC_BOOTSTRAP=1, and so does ours
// (.cargo/config.toml).
#![feature(auto_traits, negative_impls, min_specialization, rustc_attrs, type_alias_impl_trait,
           async_fn_traits, unboxed_closures, allocator_api, marker_trait_attr,
           with_negative_coherence, associated_type_defaults, unsize, coerce_unsized)]
#![allow(internal_features)]
// os/linux_kernel/alloc_tag.rs: a type's codetag has its name, type_name(), as
// a const of the asm that makes it.
#![feature(const_type_name)]
// util/thin.rs's ThinBox::pin_init(): a DST made at a length - its pointer from
// an address and the length (ptr_metadata), its layout from that
// (layout_for_ptr, stable from 1.99 - its feature then a stable_features
// warning, which -D warnings would fail the build on).
#![feature(ptr_metadata, layout_for_ptr)]
#![allow(stable_features)]
// types.rs's Biased: an Option<NonZero<R>> at a field's width, R any of
// NonZero's integers - ZeroablePrimitive, core's bound for them.
#![feature(nonzero_internals)]
// ret_ip!(), C's _RET_IP_ - see os/linux_kernel/kernel.rs; and in the kernel,
// bug!()'s trap, at each call site.
#![cfg_attr(any(bch_return_address, kernel), feature(core_intrinsics))]
#![cfg_attr(kernel, feature(const_eval_select))]
// A cfg the build doesn't declare is an error, not a warning: a misspelled
// CONFIG_ is code silently compiled out. And the kernel version checks,
// cfg(linux_ge = "X.Y"), are declared only by a kernel build: userspace has
// no kernel version, so one there - not inside #[cfg(kernel)] - is a mistake.
// Not in the kernel build: its cfgs are the kernel's .config's, and an option
// a kernel doesn't have that the code tests must be code compiled out, not a
// failed build.
#![cfg_attr(not(kernel), deny(unexpected_cfgs))]
#![cfg_attr(kernel, allow(unexpected_cfgs))]

#[macro_use]
extern crate bcachefs_data_structures;

#[cfg(kernel)]
const __LOG_PREFIX: &[u8] = b"bcachefs\0";

// The kernel build's panic!(), assert!()s and unreachable!(), before every
// module: bug!(), bug_on!() - vstructs/lib.rs says why, and has the same.
#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! panic {
    () => { crate::bug!() };
    ($($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug!()
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! unreachable {
    () => { crate::bug!() };
    ($($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug!()
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert {
    ($cond:expr $(,)?) => { crate::bug_on!(!$cond) };
    ($cond:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        crate::bug_on!(!$cond)
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert_eq {
    ($l:expr, $r:expr $(,)?) => {
        match (&$l, &$r) { (l, r) => crate::bug_on!(!(*l == *r)) }
    };
    ($l:expr, $r:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        match (&$l, &$r) { (l, r) => crate::bug_on!(!(*l == *r)) }
    }};
}

#[cfg(kernel)]
#[allow(unused_macros)]
macro_rules! assert_ne {
    ($l:expr, $r:expr $(,)?) => {
        match (&$l, &$r) { (l, r) => crate::bug_on!(*l == *r) }
    };
    ($l:expr, $r:expr, $($arg:tt)+) => {{
        if false { let _ = ::core::format_args!($($arg)+); }
        match (&$l, &$r) { (l, r) => crate::bug_on!(*l == *r) }
    }};
}

/// The kernel crate's concat_literals!(), for the asm the C preprocessor makes
/// from the kernel's headers (os/linux_kernel/*_asm.rs.S, Makefile.rust): what C's asm
/// macros expand to is string literals side by side, which Rust concatenates
/// only through concat!(). Here, before every module: the asm's macros are
/// expanded where they're used - static_branch_unlikely!()'s anywhere - and
/// that's where concat_literals!() is looked up.
#[cfg(kernel)]
#[allow(unused_macros)] // the architectures with no such asm
macro_rules! concat_literals {
    ($($s:literal)*) => { ::core::concat!($($s),*) };
}

/// EBUG_ON(), as an assertion: checked in CONFIG_BCACHEFS_DEBUG builds.
macro_rules! ebug_assert {
    ($($arg:tt)*) => {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            assert!($($arg)*);
        }
    };
}

#[cold]
#[inline(never)]
#[track_caller]
pub(crate) fn invariant_failed(cond: &'static str) -> ! {
    panic!("invariant failed: {cond}")
}

pub mod alloc {
    pub mod accounting;
    pub mod accounting_format;
    pub mod accounting_mem;
    pub mod accounting_zeroed;
    pub mod background;
    pub mod backpointers;
    pub mod backpointers_pending;
    pub mod bucket_alloc;
    pub mod bucket_set;
    pub mod buckets;
    pub mod capacity;
    pub mod check;
    pub mod check_backpointers;
    pub mod check_data;
    pub mod dev_select;
    pub mod discard;
    pub mod disk_groups;
    pub mod disk_groups_format;
    pub mod format;
    pub mod foreground;
    pub mod free_space;
    pub mod gc_gens;
    pub mod lru;
    pub mod lru_format;
    pub mod replicas;
    pub mod replicas_format;
    pub mod sector_alloc;
    pub mod write_point;
    pub mod zones;
}
pub mod bcachefs_ioctl;
pub mod btree;
pub mod debug {
    pub mod async_objs;
    #[cfg(CONFIG_DEBUG_FS)]
    #[allow(clippy::module_inception)]
    pub mod debug;
    pub mod params;
    pub mod sysfs;
    pub mod tests;
    pub mod trace;
}
/// The POSIX filesystem on the btrees: inodes, directories, xattrs, ACLs,
/// quotas, and their fsck.
pub mod posix {
    pub mod acl;
    pub mod acl_format;
    pub mod attr;
    pub mod check;
    pub mod check_dir_structure;
    pub mod check_dirents;
    pub mod check_extents;
    pub mod check_inodes;
    pub mod check_nlinks;
    pub mod check_root;
    pub mod check_unreachable_inodes;
    pub mod check_xattrs;
    pub mod dev;
    pub mod dirent;
    pub mod dirent_format;
    pub mod fileattr;
    pub mod fix_reflink_p;
    pub mod inode;
    pub mod inode_cache;
    pub mod inode_format;
    pub mod inode_info;
    pub mod inode_opts;
    pub mod io;
    #[cfg(kernel)]
    pub mod ioctl;
    pub mod logged_ops;
    pub mod logged_ops_format;
    pub mod lostfound;
    pub mod mode;
    pub mod namei;
    pub mod quota;
    pub mod quota_format;
    pub mod str_hash;
    #[cfg(not(kernel))]
    pub mod user_vfs;
    pub mod xattr;
    pub mod xattr_format;
}
pub mod fs;
pub mod init {
    #[cfg(kernel)]
    pub mod chardev;
    pub mod damage;
    pub mod damage_format;
    pub mod dev;
    pub mod error;
    pub mod module;
    pub mod passes;
    pub mod passes_format;
    pub mod progress;
    pub mod recovery;
    pub mod registry;
    pub mod rw;
}
pub mod journal;
pub mod sb;
pub mod snapshots;
/// The records types defined in Rust that C shares are written from.
pub mod types;
pub mod data_structures;
pub mod locking;
#[cfg_attr(kernel, path = "../os/linux_kernel/mod.rs")]
#[cfg_attr(not(kernel), path = "../os/linux_user/mod.rs")]
pub mod os;
pub use bcachefs_data_structures::list;
pub use bcachefs_vstructs::{bug, bug_on, typeinfo, vstruct_family};
pub mod util;
/// The VFS, for its Rust entry points - kernel only.
#[cfg(kernel)]
pub mod vfs;
pub mod data {
    pub mod checksum;
    pub mod compress;
    pub mod copygc;
    pub mod dev_bio;
    pub mod durability;
    pub mod ec;
    pub mod extent_update;
    pub mod extents;
    pub mod extents_format;
    pub mod extents_sb;
    pub mod extents_sb_format;
    pub mod in_flight;
    pub mod inline_data;
    pub mod io_misc;
    pub mod keylist;
    pub mod migrate;
    pub mod move_data;
    pub mod moving;
    pub mod moving_update;
    pub mod nocow_locking;
    pub mod promote;
    pub mod ptrs;
    pub mod read;
    pub mod reconcile;
    pub mod reflink;
    pub mod reflink_format;
    pub mod scrub_journal;
    pub mod update;
    pub mod update_feasible;
    pub mod update_task;
    pub mod update_index;
    pub mod write;
    pub mod write_extent;
    pub mod write_nocow;
    pub mod write_replicas;
}
pub mod errcode;
/// What a #[derive(Init)] struct's init() fails with, unless it says.
pub type InitError = errcode::BchError;
/// The on-disk format.
pub mod format;
pub mod opts;

pub use paste::paste;
pub use crate::format::Btrees;
use crate::format::{Btree, BtreeFlags, CompressionType, DataType, BkeyType, MetadataVersion,
    Btree_arms};

pub mod c {
    #![allow(clippy::missing_safety_doc)]
    #![allow(clippy::too_many_arguments)]
    #![allow(clippy::transmute_int_to_bool)]
    #![allow(clippy::unnecessary_cast)]
    #![allow(clippy::useless_transmute)]
    #![allow(non_upper_case_globals)]
    #![allow(non_camel_case_types)]
    #![allow(non_snake_case)]
    #![allow(unused)]
    #![allow(unnecessary_transmutes)]

    // The kernel's types and functions (bio, __u64, locks, …). Userspace
    // builds take them from bcachefs-shim; the in-kernel build (`--cfg
    // kernel`) from the kernel crate's raw bindings, and what those don't
    // cover - the CRCs, the C shim's - from codegen.rs's.
    #[cfg(not(kernel))]
    pub use bcachefs_shim::c::*;
    // and what the shim's headers had, which the userspace port defines now
    #[cfg(not(kernel))]
    pub use crate::os::c::*;
    #[cfg(kernel)]
    pub use kernel::bindings::*;
    #[cfg(kernel)]
    include!(concat!(env!("BCACHEFS_GEN_DIR"), "/bindings.rs"));

    // kernel::bindings', private here so they're unnameable: a Bio's bvecs
    // are its vec, which C's fillers would write behind
    macro_rules! hidden { ($($f:ident),*) => { $(#[cfg(kernel)] const $f: () = ();)* } }
    hidden!(bio_add_page, __bio_add_page, bio_add_folio, bio_add_folio_nofail, bio_add_virt_nofail,
            bio_add_vmalloc, bio_add_vmalloc_chunk, bio_add_hw_page, bio_add_hw_folio, bio_add_pc_page,
            bio_add_zone_append_page, bio_iov_iter_get_pages, bio_iov_bvec_set);

    // codegen.rs blocklists it: ours, whether kernel::bindings has it or not
    #[cfg(kernel)]
    #[repr(C)]
    pub struct trace_array {
        _unused: [u8; 0],
    }

    // A union bindgen can't make a Rust union - a member isn't Copy - is a
    // struct of these markers over its storage. Zeroed storage is each member zeroed: Zeroable if they
    // all are, which this leaves the derive to check. (The storage, from
    // bindgen 0.73 an __BindgenOpaqueArrayN, codegen.rs makes Zeroable.)
    //
    // SAFETY: a PhantomData - no bytes
    #[cfg(kernel)]
    unsafe impl<T: ::pin_init::Zeroable> ::pin_init::Zeroable for __BindgenUnionField<T> {}

    // C's limits, which the constants use.
    pub const U8_MAX:  u8  = u8::MAX;
    pub const U16_MAX: u16 = u16::MAX;
    pub const U32_MAX: u32 = u32::MAX;
    pub const U64_MAX: u64 = u64::MAX;
    pub const INT_MAX: i32 = i32::MAX;

    // The kernel's rcu_head, which is #define rcu_head callback_head: a
    // macro, which the kernel crate's bindings don't have.
    #[cfg(kernel)]
    pub type rcu_head = callback_head;
    // And file_kattr, struct fileattr before 6.17: fs.h #defines the one
    // name to the other, for C.
    #[cfg(kernel)]
    #[cfg(not(linux_ge = "6.17"))]
    pub type file_kattr = fileattr;
    // And system_dfl_wq and system_percpu_wq, system_unbound_wq and system_wq
    // before 6.17.
    #[cfg(kernel)]
    #[cfg(not(linux_ge = "6.17"))]
    pub use self::{system_unbound_wq as system_dfl_wq, system_wq as system_percpu_wq};
}

macro_rules! btree_ids_known {
    ($(($name:ident, $nr:literal, $($rest:tt)*)),* $(,)?) => {
        pub const BTREE_IDS_KNOWN: &[Btree] = &[$(Btree::$name,)*];
    };
}
Btree_arms!(btree_ids_known);

/// The btrees with any of @flags.
pub const fn btrees_with(flags: BtreeFlags) -> Btrees {
    let (mut s, mut i) = (Btrees::empty(), 0);
    while i < Btree::NR {
        if Btree(i).flags().intersects(flags) {
            s = s.union(Btrees::of(Btree(i)));
        }
        i += 1;
    }
    s
}

/// Btrees whose keys are snapshotted; C's btree_has_snapshots_mask.
pub const BTREE_HAS_SNAPSHOTS_MASK: Btrees = btrees_with(BtreeFlags::snapshots);

/// Btrees of extents; C's btree_is_extents_mask.
pub const BTREE_IS_EXTENTS_MASK: Btrees = btrees_with(BtreeFlags::extents);

/// Btrees whose keys point to data; C's btree_has_data_ptrs_mask.
pub const BTREE_HAS_DATA_PTRS_MASK: Btrees = btrees_with(BtreeFlags::data);

impl BtreeFlags {
    pub const fn is_extents(self) -> bool {
        self.contains(BtreeFlags::extents)
    }

    pub const fn has_snapshots(self) -> bool {
        self.contains(BtreeFlags::snapshots)
    }

    pub const fn has_snapshot_field(self) -> bool {
        self.intersects(BtreeFlags::snapshots.union(BtreeFlags::snapshot_field))
    }
}

impl Btree {
    /// Whether its keys are extents, covering ranges: btree_id_is_extents().
    pub const fn is_extents(self) -> bool {
        self.flags().is_extents()
    }

    /// Whether its keys are snapshotted: btree_type_has_snapshots().
    pub const fn has_snapshots(self) -> bool {
        self.flags().has_snapshots()
    }

    /// Whether its keys' positions have a snapshot field:
    /// btree_type_has_snapshot_field().
    pub const fn has_snapshot_field(self) -> bool {
        self.flags().has_snapshot_field()
    }

    /// Whether its keys point to data: btree_type_has_data_ptrs().
    pub const fn has_data_ptrs(self) -> bool {
        self.flags().contains(BtreeFlags::data)
    }
}

// Position constructors/sentinels live with bkey; re-exported here for the
// `crate::POS_MIN` / `crate::SPOS_MAX` spelling used across the tree and the
// tools binary.
pub use btree::bkey::{pos, spos, POS_MAX, POS_MIN, SPOS_MAX};
#[doc(hidden)]
pub use cstruct_macros::__prt;
#[cfg(feature = "std")]
pub use btree::bbpos::{bbpos_range_parse, BbposRange};

// ---------------------------------------------------------------------------
// path_to_cstr may not belong in fs/ at all; parked here for now, relocate later.

#[cfg(feature = "std")]
use std::ffi::CString;

/// Convert a filesystem path to a CString. Userspace-only — gated out of the
/// no_std (in-kernel) build, which has no std path/OsStr types.
#[cfg(feature = "std")]
pub fn path_to_cstr<P: AsRef<std::path::Path>>(p: P) -> CString {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_ref().as_os_str().as_bytes()).unwrap()
}

impl DataType {
    /// Free/empty data types — not counted as "used" space.
    pub fn is_empty(self) -> bool {
        self == DataType::free
            || self == DataType::need_gc_gens
            || self == DataType::need_discard
    }

    /// Internal/hidden data types — not user-visible (superblock, journal).
    pub fn is_hidden(self) -> bool {
        self == DataType::sb || self == DataType::journal
    }

    /// What a bucket holding it is: cached and stripe data are in user buckets.
    pub fn bucket_type(self) -> DataType {
        if self == DataType::cached || self == DataType::stripe { DataType::user } else { self }
    }

    /// Whether a bucket of this type can't hold a pointer of type @ptr.
    pub fn mismatches(self, ptr: DataType) -> bool {
        !self.is_empty() &&
            self != DataType::multiple &&
            self.bucket_type() != ptr.bucket_type()
    }

    /// Whether copygc moves data of this type.
    pub fn is_movable(self) -> bool {
        crate::alloc::format::DATA_TYPES_MOVABLE.contains(self.into())
    }
}

impl From<DataType> for u32 {
    fn from(t: DataType) -> u32 {
        t.0
    }
}

impl From<CompressionType> for u32 {
    fn from(t: CompressionType) -> u32 {
        t.0
    }
}

impl From<MetadataVersion> for u32 {
    fn from(v: MetadataVersion) -> u32 {
        v.0
    }
}

impl From<BkeyType> for u32 {
    fn from(t: BkeyType) -> u32 {
        t.0
    }
}

impl From<crate::alloc::accounting_format::DiskAccountingType> for u32 {
    fn from(t: crate::alloc::accounting_format::DiskAccountingType) -> u32 {
        t.0
    }
}

// ── ARM32 Kernel EABI Division Helpers ──────────────────────────
//
// On 32-bit ARM, raw 64-bit integer division lowers to compiler-rt calls.
// Since the Linux kernel does not export these symbols to out-of-tree modules,
// we declare them globally using assembly stubs that call the kernel's real
// exported math functions. We restrict this to non-std (kernel) ARM32 builds.

#[cfg(all(target_arch = "arm", not(feature = "std")))]
core::arch::global_asm!(
    ".global __aeabi_uldivmod",
    ".type __aeabi_uldivmod, %function",
    "__aeabi_uldivmod:",
    "    .fnstart",
    // Push r8 specifically to push exactly 6 registers (24 bytes) total,
    // maintaining the AAPCS required 8-byte stack alignment for the C call.
    "    push {{r4, r5, r6, r7, r8, lr}}",
    "    .save {{r4, r5, r6, r7, r8, lr}}",
    "    mov r4, r0",
    "    mov r5, r1",
    "    mov r6, r2",
    "    mov r7, r3",
    "    bl div64_u64",
    "    umull r2, r3, r0, r6",
    "    mla r3, r0, r7, r3",
    "    mla r3, r1, r6, r3",
    "    subs r2, r4, r2",
    "    sbc r3, r5, r3",
    "    pop {{r4, r5, r6, r7, r8, pc}}",
    "    .fnend",
    ".size __aeabi_uldivmod, . - __aeabi_uldivmod"
);


#[cfg(all(target_arch = "arm", not(feature = "std")))]
core::arch::global_asm!(
    ".global __aeabi_ldivmod",
    ".type __aeabi_ldivmod, %function",
    "__aeabi_ldivmod:",
    "    .fnstart",
    // Push r8 specifically to push exactly 6 registers (24 bytes) total,
    // maintaining the AAPCS required 8-byte stack alignment for the C call.
    "    push {{r4, r5, r6, r7, r8, lr}}",
    "    .save {{r4, r5, r6, r7, r8, lr}}",
    "    mov r4, r0",
    "    mov r5, r1",
    "    mov r6, r2",
    "    mov r7, r3",
    "    bl div64_s64",
    "    umull r2, r3, r0, r6",
    "    mla r3, r0, r7, r3",
    "    mla r3, r1, r6, r3",
    "    subs r2, r4, r2",
    "    sbc r3, r5, r3",
    "    pop {{r4, r5, r6, r7, r8, pc}}",
    "    .fnend",
    ".size __aeabi_ldivmod, . - __aeabi_ldivmod"
);