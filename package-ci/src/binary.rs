//! A binary build, in builder/Containerfile's image: sbuild, then piuparts on
//! what it built - install, upgrade from the live release suite, purge. arm64
//! builds natively on its own host, the rest here; ppc64el is cross-built, and
//! piuparts runs it under qemu.
//!
//! The live suite is read over http and not verified: the test is the upgrade,
//! not the repository's signature.

use crate::builder;
use crate::{Arch, Distro, Job};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

fn sbuild_args(Job { distro, arch }: Job) -> Result<Vec<String>> {
    let mut args = vec![format!("--dist={distro}"), format!("--host={arch}"),
                        "--arch-all".into(), "--run-piuparts".into()];
    let mut piuparts = |opt: String| args.push(format!("--piuparts-opt={opt}"));

    if distro.is_ubuntu() {
        let uri = if arch == Arch::Amd64 { "http://archive.ubuntu.com/ubuntu" }
                  else { "http://ports.ubuntu.com/ubuntu-ports" };
        piuparts("--keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg".into());
        piuparts(format!("--mirror={uri} main universe"));
        for pocket in ["updates", "security"] {
            piuparts(format!("--extra-repo=deb {uri} {distro}-{pocket} main universe"));
        }
    }
    if distro == Distro::Trixie {
        for suite in ["trixie-updates", "trixie-backports"] {
            piuparts(format!("--extra-repo=deb http://deb.debian.org/debian {suite} main"));
        }
        piuparts("--extra-repo=deb http://deb.debian.org/debian-security trixie-security main".into());
        // udev's purge removes what it generated in /usr/lib/udev after dpkg
        // has given up on removing the directory
        piuparts("--ignore=/usr/lib/udev/".into());
    }

    let live = format!("http://apt.bcachefs.org/{distro}/");
    let has_release = Command::new("curl")
        .args(["-sfI", "-o", "/dev/null"])
        .arg(format!("{live}dists/bcachefs-tools-release/InRelease"))
        .status().context("running curl")?.success();
    if has_release {
        piuparts(format!("--extra-repo=deb [trusted=yes] {live} bcachefs-tools-release main"));
    } else {
        println!("=== no live release suite for {distro}: no upgrade to test ===");
    }
    Ok(args)
}

pub fn build(host: Option<&str>, job: Job, source: &Path, result: &Path) -> Result<()> {
    builder::run(host, &["--privileged", "-v", "package-ci-sbuild:/root/.cache/sbuild"],
                 "binary", &sbuild_args(job)?,
                 Command::new("tar").arg("-c").arg("-C").arg(source).arg("."), result)
}
