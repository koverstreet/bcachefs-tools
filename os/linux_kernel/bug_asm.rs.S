/* SPDX-License-Identifier: GPL-2.0 */
/*
 * vstructs' bug!(), its trap: ARCH_WARN_ASM() from the headers of the kernel
 * the module is built against - the trap instruction and its __bug_table
 * entry, with BUG()'s flags - so the oops says where. The file's name goes in
 * .rodata.str1.1, merged as C's are, and @file is its label. ARCH_WARN_ASM()
 * is from 6.17, x86_64 and arm64; without it, or CONFIG_GENERIC_BUG, the trap
 * is bare. Included at each bug!(), so line!() and file!() are its caller's;
 * $k is vstructs' $crate. As jump_label_asm.rs.S: what follows the cut is Rust.
 */

#include <linux/bug.h>

// Cut here.

#if defined(CONFIG_GENERIC_BUG) && defined(ARCH_WARN_ASM) && (defined(CONFIG_X86_64) || defined(CONFIG_ARM64))

macro_rules! bug_site_trap {
    ($k:tt) => {
        unsafe {
            ::kernel::asm!(
                ::core::concat!(
                    "/* {line} {flags} {size} */\n",
                    ".pushsection .rodata.str1.1, \"aMS\", %progbits, 1\n",
                    "13579:\n",
                    ".string \"", ::core::file!(), "\"\n",
                    ".popsection\n",
                    ::kernel::concat_literals!(ARCH_WARN_ASM("13579b", "{line}", "{flags}", "{size}")));
                line = const ::core::line!(),
                flags = const 0,
                size = const ::core::mem::size_of::<::kernel::bindings::bug_entry>(),
                options(noreturn)
            )
        }
    };
}

#else

macro_rules! bug_site_trap {
    ($k:tt) => { $k::abort() };
}

#endif
