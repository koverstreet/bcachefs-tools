// SPDX-License-Identifier: GPL-2.0

//! dkms-install DEST [NAME=VALUE...]: the module's source tree in DEST, for
//! make install_dkms and dkms-reload-interactive - what the module build
//! needs, a directory at a time:
//!
//!  - fs/, errno/, data_structures/, sched/, vstructs/ and os/, at
//!    DEST/src/fs/bcachefs, DEST/src/fs/errno, DEST/src/fs/data_structures,
//!    DEST/src/fs/sched, DEST/src/fs/vstructs and DEST/src/fs/os: what git
//!    has or would have - tracked, or untracked and not ignored - or,
//!    outside a git tree (a release tarball, made of what git tracked), all
//!    but dotfiles and objects; but not os/'s userspace-only parts,
//!    USERSPACE_ONLY;
//!  - a workspace of them, and the module build's bindgen, at DEST/src/fs,
//!    with the crates they depend on vendored: vendor();
//!  - dkms/Makefile, at DEST;
//!  - the module signing CA, in fs/scripts;
//!  - DEST/build.vars: NAME := VALUE, for each NAME=VALUE.
//!
//! Source mtimes are kept, so kbuild rebuilds only what changed.

use serde::Deserialize;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use toml_edit::{Array, DocumentMut, Item};
use walkdir::cursor::Cursor;

type Result<T> = std::result::Result<T, String>;

/// What of os/ only userspace builds: its port, and the casefold the kernel
/// has its own of.
const USERSPACE_ONLY: &[&str] = &["os/linux_user", "os/unicode"];

/// But fs/Cargo.toml names the shim - in its userspace table, which cargo reads
/// all the same: never built here, but there for cargo to resolve.
const RESOLVED_ONLY: &str = "os/linux_user/shim";

/// What we read of `cargo metadata`.
#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
}

fn ctx<T>(r: io::Result<T>, what: impl FnOnce() -> String) -> Result<T> {
    r.map_err(|e| format!("{}: {e}", what()))
}

/// @src to @dst, its mode and mtime with it.
fn copy(src: &Path, dst: &Path) -> Result<()> {
    let what = || format!("copying {} to {}", src.display(), dst.display());
    if let Some(dir) = dst.parent() {
        ctx(fs::create_dir_all(dir), what)?;
    }
    ctx(fs::copy(src, dst), what)?;
    let mtime = ctx(fs::metadata(src).and_then(|m| m.modified()), what)?;
    // Opened to read: the copy has @src's mode, which from the nix store is
    // read-only - and its owner sets its times without writing it.
    ctx(fs::File::open(dst).and_then(|f| f.set_modified(mtime)), what)
}

/// The files of @top's @dir, relative to @top: see the top of the file.
fn files(top: &Path, dir: &str) -> Result<Vec<PathBuf>> {
    if !top.join(".git").exists() {
        let mut files = Vec::new();
        walk(top, Path::new(dir), &mut files)?;
        return Ok(files);
    }

    // safe.directory: install_dkms runs as root, in a user's tree
    let out = ctx(Command::new("git")
        .arg("-C").arg(top)
        .arg("-c").arg(format!("safe.directory={}", top.display()))
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", dir])
        .output(), || "running git ls-files".into())?;
    if !out.status.success() {
        return Err(format!("git ls-files {dir}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }

    Ok(out.stdout.split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(OsStr::from_bytes(p)))
        // deleted, and not yet from the index
        .filter(|p| top.join(p).exists())
        .collect())
}

/// The files under @top's @dir, relative to @top, but dotfiles and objects.
fn walk(top: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let mut walk = Cursor::builder().min_depth(1).build(top.join(dir));
    while let Some(e) = walk.next() {
        let e = e.map_err(|e| match (e.path(), e.io_error()) {
            (Some(path), Some(err)) => format!("reading {}: {err}", path.display()),
            _ => e.to_string(),
        })?;
        let e = e.dir_entry();
        let is_dir = e.file_type().is_dir();
        let path = dir.join(e.relative_path());

        if e.file_name().as_bytes().starts_with(b".") {
            if is_dir {
                walk.skip_current_dir();
            }
        } else if !is_dir && !matches!(path.extension().and_then(OsStr::to_str), Some("o" | "d")) {
            files.push(path);
        }
    }
    Ok(())
}

/// The workspace the module build runs cargo in, staged at @src: fs/ - and
/// the crates it depends on by path - and the module build's bindgen, with our
/// workspace's dependencies, patches and profiles, and our Cargo.lock, which
/// cargo vendor prunes to what it uses. The sources of the crates they depend
/// on are in cargo-vendor/, and in cargo-vendor.toml the source replacements
/// for them, but for the directory: fs/Makefile.rust gives that, where the tree
/// is when it builds.
///
/// Cargo can't tell what cfg(kernel) leaves out, so that's every crate fs
/// names, userspace's too. Other platforms' crates - Windows' - are stubs, as
/// cargo-vendor-filterer leaves them: their manifest, for cargo to resolve
/// them, and an empty lib.
fn vendor(top: &Path, src: &Path) -> Result<()> {
    let ours = top.join("Cargo.toml");
    let mut ws: DocumentMut = ctx(fs::read_to_string(&ours), || format!("reading {}", ours.display()))?
        .parse().map_err(|e| format!("{}: {e}", ours.display()))?;
    ws.retain(|k, _| matches!(k, "workspace" | "patch" | "profile"));
    let w = ws["workspace"].as_table_mut().ok_or("Cargo.toml: [workspace] isn't a table")?;
    w.remove("default-members");
    w["members"] = toml_edit::value(Array::from_iter(["bcachefs", "os/linux_kernel/bindgen"]));

    let manifest = src.join("Cargo.toml");
    ctx(fs::write(&manifest, ws.to_string()), || format!("writing {}", manifest.display()))?;
    copy(&top.join("Cargo.lock"), &src.join("Cargo.lock"))?;

    let mut args: Vec<&OsStr> = vec!["metadata".as_ref(), "--format-version".as_ref(), "1".as_ref(),
                                     "--manifest-path".as_ref(), manifest.as_os_str()];
    for t in LINUX {
        args.extend(["--filter-platform".as_ref(), OsStr::new(t)]);
    }
    let m: Metadata = serde_json::from_slice(&cargo(top, &args)?)
        .map_err(|e| format!("cargo metadata's output: {e}"))?;
    let linux: Vec<&Package> = m.resolve.nodes.iter()
        .filter_map(|n| m.packages.iter().find(|p| p.id == n.id))
        .collect();

    // Only our patches this workspace uses - not the tools': cargo loads a
    // patch's source used or not, and cargo vendor vendors only what's used
    if let Some(patch) = ws.get_mut("patch").and_then(Item::as_table_mut) {
        for (_, patches) in patch.iter_mut() {
            if let Some(patches) = patches.as_table_mut() {
                patches.retain(|name, p| {
                    let git = p.get("git").and_then(Item::as_str).map(|g| format!("git+{g}"));
                    linux.iter().any(|l| l.name == name &&
                        git.as_ref().is_none_or(|g| l.source.as_ref().is_some_and(|s| s.starts_with(g))))
                });
            }
        }
        ctx(fs::write(&manifest, ws.to_string()), || format!("writing {}", manifest.display()))?;
    }

    // A reinstall's: its stubs aren't what cargo vendor wrote
    let dir = src.join("cargo-vendor");
    if dir.exists() {
        ctx(fs::remove_dir_all(&dir), || format!("removing {}", dir.display()))?;
    }
    let out = cargo(top, &["vendor".as_ref(), "--respect-source-config".as_ref(),
                           "--manifest-path".as_ref(), manifest.as_os_str(), dir.as_os_str()])?;
    let mut config: DocumentMut = String::from_utf8(out).map_err(|e| format!("cargo vendor's output: {e}"))?
        .parse().map_err(|e| format!("cargo vendor's source config: {e}"))?;
    config["source"].as_table_mut().ok_or("cargo vendor's source config: no [source]")?
        .remove("vendored-sources");
    let config_file = src.join("cargo-vendor.toml");
    ctx(fs::write(&config_file, config.to_string()), || format!("writing {}", config_file.display()))?;

    for e in ctx(fs::read_dir(&dir), || format!("reading {}", dir.display()))? {
        let krate = ctx(e, || format!("reading {}", dir.display()))?.path();
        let pkg: DocumentMut = ctx(fs::read_to_string(krate.join("Cargo.toml")),
                                   || format!("reading {}", krate.display()))?
            .parse().map_err(|e| format!("{}: {e}", krate.display()))?;
        let field = |f: &str| pkg["package"][f].as_str()
            .ok_or_else(|| format!("{}: no package.{f}", krate.display()));
        let (name, version) = (field("name")?, field("version")?);
        if !linux.iter().any(|l| l.name == name && l.version == version) {
            stub(&krate)?;
        }
    }
    Ok(())
}

/// The platforms the module builds for. Cargo resolves the same crates for
/// each; all of them in case one ever doesn't.
const LINUX: &[&str] = &[
    "x86_64-unknown-linux-gnu", "i686-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
    "armv7-unknown-linux-gnueabihf", "riscv64gc-unknown-linux-gnu", "powerpc64le-unknown-linux-gnu",
    "s390x-unknown-linux-gnu", "loongarch64-unknown-linux-gnu",
];

/// The vendored crate at @krate, as a stub: its manifest and an empty lib, and
/// its checksums - the package's still the lock's - saying so.
fn stub(krate: &Path) -> Result<()> {
    let what = || format!("stubbing {}", krate.display());
    let manifest = ctx(fs::read(krate.join("Cargo.toml")), what)?;
    let sums: serde_json::Value = serde_json::from_slice(&ctx(fs::read(krate.join(".cargo-checksum.json")), what)?)
        .map_err(|e| format!("{}: {e}", what()))?;
    let sums = serde_json::json!({
        "files": {
            "Cargo.toml": sums["files"]["Cargo.toml"],
            // sha256 of nothing
            "src/lib.rs": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        },
        "package": sums["package"],
    });

    ctx(fs::remove_dir_all(krate), what)?;
    ctx(fs::create_dir_all(krate.join("src")), what)?;
    ctx(fs::write(krate.join("Cargo.toml"), manifest), what)?;
    ctx(fs::write(krate.join("src/lib.rs"), ""), what)?;
    ctx(fs::write(krate.join(".cargo-checksum.json"), sums.to_string()), what)
}

/// cargo @args, from @top - for its source replacement: a vendored tarball's
/// vendor/ - and what it printed.
fn cargo(top: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = ctx(Command::new(cargo).current_dir(top).args(args).output(),
                  || format!("running cargo {:?}", args))?;
    if !out.status.success() {
        return Err(format!("cargo {:?}: {}", args, String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dest = PathBuf::from(args.next().ok_or("usage: dkms-install DEST [NAME=VALUE...]")?);
    let vars: String = args
        .map(|v| v.split_once('=').map(|(n, v)| format!("{n} := {v}\n"))
             .ok_or_else(|| format!("{v}: not NAME=VALUE")))
        .collect::<Result<_>>()?;

    let top = Path::new(env!("CARGO_MANIFEST_DIR")).parent().ok_or("dkms/ has no parent")?;
    let src = dest.join("src/fs");

    for (dir, to) in [("fs", "bcachefs"), ("errno", "errno"), ("data_structures", "data_structures"),
                      ("sched", "sched"), ("vstructs", "vstructs"),
                      ("sum_refinements", "sum_refinements"), ("os", "os")] {
        for f in files(top, dir)?.into_iter()
            .filter(|f| f.starts_with(RESOLVED_ONLY) || !USERSPACE_ONLY.iter().any(|d| f.starts_with(d))) {
            let rel = f.strip_prefix(dir).map_err(|_| format!("{}: not in {dir}/", f.display()))?;
            copy(&top.join(&f), &src.join(to).join(rel))?;
        }
    }
    vendor(top, &src)?;

    for (from, to) in [
        ("dkms/Makefile", dest.join("Makefile")),
        ("signing/bcachefs-signing-ca.pem", src.join("bcachefs/scripts/bcachefs-signing-ca.pem")),
    ] {
        copy(&top.join(from), &to)?;
    }

    let build_vars = dest.join("build.vars");
    ctx(fs::write(&build_vars, vars), || format!("writing {}", build_vars.display()))
}

fn main() {
    if let Err(e) = run() {
        eprintln!("dkms-install: {e}");
        exit(1);
    }
}
