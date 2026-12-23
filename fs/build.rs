// SPDX-License-Identifier: GPL-2.0
//! Build script, for both builds: the build configuration's cfgs. The fs
//! crate's C interface - its types, and the C functions it calls - is Rust's
//! own (types.rs), so nothing here reads the C.

include!("build_config.rs");

/// The (major, minor) of the rustc cargo builds with.
fn rustc_version() -> (u32, u32) {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let out = std::process::Command::new(&rustc).arg("--version").output()
        .unwrap_or_else(|e| panic!("{rustc} --version: {e}"));
    let version = String::from_utf8_lossy(&out.stdout);
    let mut n = version.split_whitespace().nth(1).unwrap_or("").split('.').map(|s| s.parse().unwrap_or(0));
    (n.next().unwrap_or(0), n.next().unwrap_or(0))
}

fn main() {
    // `kernel` cfg selects kernel vs. bcachefs-shim types in mod.rs; cargo never
    // sets it, so declare it to avoid the unexpected-cfg warning.
    println!("cargo::rustc-check-cfg=cfg(kernel)");
    // The kernel build's, as for C; types defined in Rust test it.
    println!("cargo::rustc-check-cfg=cfg(__KERNEL__)");
    // Built as a module, as for C: what only a module has, its unload.
    println!("cargo::rustc-check-cfg=cfg(MODULE)");
    // A debug build's: invariant!() checks rather than assumes.
    println!("cargo::rustc-check-cfg=cfg(debug_invariants)");
    // core::intrinsics::return_address(), for C's _RET_IP_: rustc 1.97+.
    println!("cargo::rustc-check-cfg=cfg(bch_return_address)");
    if rustc_version() >= (1, 97) {
        println!("cargo::rustc-cfg=bch_return_address");
    }
    // The module's version, which an external module build gives it.
    println!("cargo::rustc-check-cfg=cfg(bch_version)");
    println!("cargo:rerun-if-changed=build_config.rs");

    // cfg(kernel), in RUSTFLAGS: the module's build (fs/Makefile.rust), whose
    // configuration is the kernel's, in the same
    if std::env::var_os("CARGO_CFG_KERNEL").is_none() {
        emit_userspace_config_cfgs();
    }

    // systemd-ask-password, where it is: a mount helper may be run with no
    // PATH, or one without it. A packager says - NixOS has no one place, but a
    // store path - else where the distros put it. Not what the build host has:
    // a package is built in a chroot, for another machine.
    println!("cargo:rerun-if-env-changed=SYSTEMD_ASK_PASSWORD");
    let ask_password = std::env::var("SYSTEMD_ASK_PASSWORD")
        .unwrap_or_else(|_| "/usr/bin/systemd-ask-password".into());
    println!("cargo:rustc-env=SYSTEMD_ASK_PASSWORD={ask_password}");
}
