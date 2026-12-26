// SPDX-License-Identifier: GPL-2.0
//! Build script: cfg(debug_invariants), as fs/build_config.rs sets it - a
//! CONFIG_BCACHEFS_DEBUG build checks invariant!()s here too. The module
//! build's comes in its RUSTFLAGS.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(debug_invariants)");
    println!("cargo::rustc-check-cfg=cfg(bch_abort_immediate)");
    println!("cargo:rerun-if-env-changed=BCACHEFS_CONFIG");

    let debug = std::env::var("BCACHEFS_CONFIG")
        .is_ok_and(|c| c.split_whitespace().any(|f| f == "CONFIG_BCACHEFS_DEBUG"));
    if std::env::var_os("CARGO_CFG_KERNEL").is_none() && debug {
        println!("cargo::rustc-cfg=debug_invariants");
    }
}
