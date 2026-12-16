// SPDX-License-Identifier: GPL-2.0

//! Allocation profiling by type: what a Box, a Vec or a pool allocates is
//! charged to a codetag of the type allocated, so /proc/allocinfo names it -
//! "rust:0 [bcachefs] func:btree::cache::Btree" - not the allocator every
//! Rust allocation goes through.
//!
//! C's alloc_hooks() makes a tag per call site, a static in the alloc_tags
//! section. A static can't be generic, so tag::<T>() makes its own with asm:
//! a generic function's asm is emitted once per type it's instantiated with -
//! once in the module, which is one codegen unit - and this one puts a struct
//! alloc_tag in alloc_tags and the type's name in .rodata. The module loader
//! finds them as it finds C's, and gives them their counters; built in, each
//! has its own, a percpu struct alloc_tag_counters beside it, as C's
//! DEFINE_ALLOC_TAG has outside a module.
//!
//! The tag is a value an allocation request carries - Alloc's _tagged methods -
//! not ambient state: current's alloc_tag is set only by the allocator, around
//! its one call into C's _noprof functions, as alloc_hooks() sets it.

#[cfg(all(CONFIG_MEM_ALLOC_PROFILING, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tags {
    use crate::os::sched::current;
    use kernel::bindings::{alloc_tag, codetag};

    const NAME_WORDS: usize = 32;
    const NAME_LEN: usize = NAME_WORDS * 8;

    static MODNAME: [u8; 9] = *b"bcachefs\0";
    static FILENAME: [u8; 5] = *b"rust\0";

    // the asm's struct alloc_tag
    const _: () = {
        use core::mem::offset_of;
        assert!(size_of::<alloc_tag>() == 40 && offset_of!(alloc_tag, ct) == 0 &&
                offset_of!(codetag, flags) == 0 && offset_of!(codetag, lineno) == 4 &&
                offset_of!(codetag, modname) == 8 && offset_of!(codetag, function) == 16 &&
                offset_of!(codetag, filename) == 24 && offset_of!(alloc_tag, counters) == 32);
    };

    /// Whether @path, at @i in @s, names a whole path segment there.
    const fn segment_at(s: &[u8], i: usize, path: &[u8]) -> bool {
        if i > 0 && (s[i - 1].is_ascii_alphanumeric() || s[i - 1] == b'_') {
            return false;
        }
        if i + path.len() > s.len() {
            return false;
        }
        let mut j = 0;
        while j < path.len() {
            if s[i + j] != path[j] {
                return false;
            }
            j += 1;
        }
        true
    }

    /// @T's name, without the paths of our crate and of C's bindings -
    /// "btree::cache::Btree", "bio_vec" - cut short to fit, and NUL padded.
    const fn name<T: ?Sized>() -> [u8; NAME_LEN] {
        let s = core::any::type_name::<T>().as_bytes();
        // "bcachefs_mod::os::alloc_tag": the crate, and its "::"
        let here = module_path!().as_bytes();
        let mut krate = 0;
        while here[krate] != b':' {
            krate += 1;
        }
        let (krate, _) = here.split_at(krate + 2);
        let bindings = b"bindings::bindings_raw::";

        let mut out = [0u8; NAME_LEN];
        let (mut i, mut o) = (0, 0);
        while i < s.len() && o < NAME_LEN - 1 {
            if segment_at(s, i, krate) {
                i += krate.len();
            } else if segment_at(s, i, bindings) {
                i += bindings.len();
            } else {
                out[o] = s[i];
                o += 1;
                i += 1;
            }
        }
        out
    }

    /// @T's name, as the asm emits it: an associated const, evaluated once per
    /// type - each of its words a function of name::<T>() would make all of it
    /// again, for every word.
    struct Name<T: ?Sized>(core::marker::PhantomData<T>);

    impl<T: ?Sized> Name<T> {
        const WORDS: [u64; NAME_WORDS] = {
            let n = name::<T>();
            let mut words = [0u64; NAME_WORDS];
            let mut i = 0;
            while i < NAME_WORDS {
                let mut w = [0u8; 8];
                let mut j = 0;
                while j < 8 {
                    w[j] = n[i * 8 + j];
                    j += 1;
                }
                // .quad writes it as the target's order has it
                words[i] = u64::from_ne_bytes(w);
                i += 1;
            }
            words
        };
    }

    /// @T's whole name, hashed: two types whose names are the same as far as
    /// name::<T>() goes still emit different asm, which LLVM can't merge.
    const fn name_hash<T: ?Sized>() -> u64 {
        let s = core::any::type_name::<T>().as_bytes();
        let mut h: u64 = 0xcbf29ce484222325;
        let mut i = 0;
        while i < s.len() {
            h = (h ^ s[i] as u64).wrapping_mul(0x100000001b3);
            i += 1;
        }
        h
    }

    #[cfg(MODULE)]
    macro_rules! tag_counters {
        () => { "0" };
    }

    #[cfg(not(MODULE))]
    macro_rules! tag_counters {
        () => { "4f\n.pushsection .data..percpu, \"aw\"\n.balign 8\n4:\n.quad 0, 0\n.popsection" };
    }

    macro_rules! tag_asm {
        ($p:ident; $($addr:literal),*) => {
            core::arch::asm!(
                "/* {hash} */",
                ".pushsection .rodata.bch2_alloc_tag_names, \"a\"",
                ".balign 8",
                "3:",
                ".quad {n0}, {n1}, {n2}, {n3}, {n4}, {n5}, {n6}, {n7}",
                ".quad {n8}, {n9}, {n10}, {n11}, {n12}, {n13}, {n14}, {n15}",
                ".quad {n16}, {n17}, {n18}, {n19}, {n20}, {n21}, {n22}, {n23}",
                ".quad {n24}, {n25}, {n26}, {n27}, {n28}, {n29}, {n30}, {n31}",
                ".popsection",
                // struct alloc_tag: flags, lineno, modname, function, filename,
                // and counters
                ".pushsection alloc_tags, \"aw\"",
                ".balign 8",
                "2:",
                ".long 0, 0",
                concat!(".quad {modname}, 3b, {filename}, ", tag_counters!()),
                ".popsection",
                $($addr,)*
                p = out(reg) $p,
                hash = const name_hash::<T>(),
                modname = sym MODNAME,
                filename = sym FILENAME,
                n0 = const Name::<T>::WORDS[0],   n1 = const Name::<T>::WORDS[1],
                n2 = const Name::<T>::WORDS[2],   n3 = const Name::<T>::WORDS[3],
                n4 = const Name::<T>::WORDS[4],   n5 = const Name::<T>::WORDS[5],
                n6 = const Name::<T>::WORDS[6],   n7 = const Name::<T>::WORDS[7],
                n8 = const Name::<T>::WORDS[8],   n9 = const Name::<T>::WORDS[9],
                n10 = const Name::<T>::WORDS[10], n11 = const Name::<T>::WORDS[11],
                n12 = const Name::<T>::WORDS[12], n13 = const Name::<T>::WORDS[13],
                n14 = const Name::<T>::WORDS[14], n15 = const Name::<T>::WORDS[15],
                n16 = const Name::<T>::WORDS[16], n17 = const Name::<T>::WORDS[17],
                n18 = const Name::<T>::WORDS[18], n19 = const Name::<T>::WORDS[19],
                n20 = const Name::<T>::WORDS[20], n21 = const Name::<T>::WORDS[21],
                n22 = const Name::<T>::WORDS[22], n23 = const Name::<T>::WORDS[23],
                n24 = const Name::<T>::WORDS[24], n25 = const Name::<T>::WORDS[25],
                n26 = const Name::<T>::WORDS[26], n27 = const Name::<T>::WORDS[27],
                n28 = const Name::<T>::WORDS[28], n29 = const Name::<T>::WORDS[29],
                n30 = const Name::<T>::WORDS[30], n31 = const Name::<T>::WORDS[31],
                options(pure, nomem, nostack, preserves_flags),
            )
        };
    }

    /// @T's tag. Never inlined: each copy of its asm is a tag of its own.
    #[inline(never)]
    fn tag<T: ?Sized>() -> *mut alloc_tag {
        let p: *mut alloc_tag;
        #[cfg(target_arch = "x86_64")]
        unsafe { tag_asm!(p; "lea {p}, [rip + 2b]") };
        #[cfg(target_arch = "aarch64")]
        unsafe { tag_asm!(p; "adrp {p}, 2b", "add {p}, {p}, :lo12:2b") };
        p
    }

    #[derive(Clone, Copy)]
    pub struct AllocTag(fn() -> *mut alloc_tag);

    impl AllocTag {
        #[inline]
        pub fn of<T: ?Sized>() -> Self {
            <T as TagOf>::tag()
        }
    }

    /// What memory for a T is for: a T - or, for a MaybeUninit<U>, the U
    /// that's written into it.
    trait TagOf {
        fn tag() -> AllocTag;
    }

    impl<T: ?Sized> TagOf for T {
        #[inline]
        default fn tag() -> AllocTag {
            AllocTag(tag::<T>)
        }
    }

    impl<T> TagOf for core::mem::MaybeUninit<T> {
        #[inline]
        fn tag() -> AllocTag {
            <T as TagOf>::tag()
        }
    }

    impl<T> TagOf for [core::mem::MaybeUninit<T>] {
        #[inline]
        fn tag() -> AllocTag {
            <[T] as TagOf>::tag()
        }
    }

    /// current's alloc_tag made @tag: what it was.
    fn swap(tag: *mut alloc_tag) -> *mut alloc_tag {
        // only current writes it, and an interrupt's allocation puts back what
        // it found
        unsafe { core::ptr::addr_of_mut!((*current()).alloc_tag).replace(tag) }
    }

    #[inline]
    pub fn charged<R>(tag: AllocTag, f: impl FnOnce() -> R) -> R {
        let old = swap((tag.0)());
        let r = f();
        swap(old);
        r
    }
}

#[cfg(not(all(CONFIG_MEM_ALLOC_PROFILING, any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod tags {
    #[derive(Clone, Copy)]
    pub struct AllocTag;

    impl AllocTag {
        #[inline(always)]
        pub fn of<T: ?Sized>() -> Self {
            AllocTag
        }
    }

    #[inline(always)]
    pub fn charged<R>(_: AllocTag, f: impl FnOnce() -> R) -> R {
        f()
    }
}

/// What an allocation is charged to: AllocTag::of::<T>(), the codetag of T -
/// a Box<T>'s T, a Vec<U>'s [U]. An allocation request carries it down to the
/// allocator, so whoever allocates says what it's for.
pub use tags::AllocTag;

/// @f, what it allocates by C's _noprof functions charged to @tag:
/// alloc_hooks()'s scope, for an allocator around its call into C.
pub(crate) use tags::charged;
