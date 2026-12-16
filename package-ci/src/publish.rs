//! Publishing a build: its packages into each distro's aptly repo, a snapshot
//! of the repo published to staging, and staging synced to the live tree.
//!
//! The packages were debsigs-signed as each build finished, and aptly
//! hardlinks them into its pool: nothing rewrites them. A package already in a
//! repo stays as published - a re-signed copy is a different file under the
//! same pool name, which aptly refuses - so a rebuild needs a new version.
//! Every arch's build makes the Architecture: all packages, each copy signed
//! on its own, so those come from one arch only.
//!
//! Each repo keeps the KEEP_VERSIONS newest versions, and the one just
//! published, so users can pin the packages together to an earlier release.
//! An arch whose build failed keeps what it had until that many newer versions
//! have been published.
//!
//! A release version is its tag, numbers and dots after the epoch: anything
//! more in the release suite is a snapshot's version, and publish refuses it.
//!
//! staging goes live by rsync --delay-updates, every file renamed into place
//! at the end, so the live tree is never half old, half new; with no --delete,
//! as staging has only the suites this run published.

use crate::cmd::{output, run};
use anyhow::{bail, ensure, Context, Result};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Config {
    signing_key:    String,
    published_keys: String,
    aptly_root:     PathBuf,
    publish_root:   PathBuf,
    keep_versions:  usize,
}

impl Config {
    fn read(state_dir: &Path) -> Result<Self> {
        let mut c = crate::read_config(state_dir)?;
        let mut get = |k: &str| c.remove(k)
            .with_context(|| format!("{k} not set in {}", state_dir.join("config").display()));
        let signing_key = get("GPG_SIGNING_SUBKEY_FINGERPRINT")?;
        let aptly_root = PathBuf::from(get("APTLY_ROOT")?);
        let published_keys = get("GPG_PUBLISHED_KEYS").unwrap_or_else(|_| signing_key.clone());
        let publish_root = get("PUBLISH_ROOT").map(PathBuf::from)
            .unwrap_or_else(|_| aptly_root.join("public"));
        let keep_versions = match get("KEEP_VERSIONS") {
            Ok(v) => v.parse().ok().filter(|&n| n > 0)
                .with_context(|| format!("KEEP_VERSIONS must be a positive integer, not {v:?}"))?,
            Err(_) => 5,
        };
        Ok(Self { signing_key, published_keys, aptly_root, publish_root, keep_versions })
    }
}

struct Aptly {
    config: PathBuf,
}

impl Aptly {
    fn cmd(&self) -> Command {
        let mut cmd = Command::new("aptly");
        cmd.arg(format!("-config={}", self.config.display()));
        cmd
    }

    fn quietly_succeeds(&self, args: &[&str]) -> bool {
        self.cmd().args(args).stdout(Stdio::null()).stderr(Stdio::null())
            .status().is_ok_and(|s| s.success())
    }

    /// The packages in @repo, as name_version_arch: neither a Debian package
    /// name nor a version has a '_'
    fn packages(&self, repo: &str) -> Result<BTreeSet<String>> {
        let out = output(self.cmd().args(["repo", "show", "-with-packages", repo]))?;
        let count: usize = out.lines()
            .find_map(|l| l.strip_prefix("Number of packages: "))
            .and_then(|n| n.parse().ok())
            .with_context(|| format!("aptly repo show {repo}: no package count"))?;
        let packages: BTreeSet<String> = out.lines()
            .skip_while(|l| *l != "Packages:").skip(1)
            .filter_map(|l| l.strip_prefix("  "))
            .map(str::to_string)
            .collect();
        ensure!(packages.len() == count,
                "aptly repo show {repo}: listed {} of {count} packages", packages.len());
        Ok(packages)
    }
}

fn dsc_field(dsc: &Path, field: &str) -> Result<String> {
    fs::read_to_string(dsc)
        .with_context(|| format!("reading {}", dsc.display()))?
        .lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(": ").map(str::to_string))
        .with_context(|| format!("{}: no {field}", dsc.display()))
}

fn package_ref(file: &Path) -> Result<String> {
    if file.extension().is_some_and(|e| e == "dsc") {
        Ok(format!("{}_{}_source", dsc_field(file, "Source")?, dsc_field(file, "Version")?))
    } else {
        output(Command::new("dpkg-deb")
            .arg("--show").arg("--showformat=${Package}_${Version}_${Architecture}")
            .arg(file))
    }
}

fn version_cmp(a: &str, b: &str) -> Result<Ordering> {
    let gt = |x: &str, y: &str| -> Result<bool> {
        Ok(Command::new("dpkg").args(["--compare-versions", x, "gt", y])
           .status().context("running dpkg --compare-versions")?.success())
    };
    Ok(if a == b { Ordering::Equal } else if gt(a, b)? { Ordering::Greater } else { Ordering::Less })
}

fn files_with(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(&keep))
        .collect();
    files.sort();
    Ok(files)
}

fn is_deb(name: &str) -> bool {
    name.ends_with(".deb") || name.ends_with(".ddeb")
}

/// Remove from @repo every version of the packages but the newest
/// KEEP_VERSIONS and @published
fn prune(aptly: &Aptly, repo: &str, published: &str, keep: usize) -> Result<()> {
    let found: BTreeSet<String> = aptly.packages(repo)?.into_iter()
        .filter(|p| p.starts_with("bcachefs-"))
        .filter_map(|p| p.split('_').nth(1).map(str::to_string))
        .collect();
    let mut versions: Vec<String> = Vec::new();
    for v in found {
        let mut i = versions.len();
        while i > 0 && version_cmp(&v, &versions[i - 1])? == Ordering::Greater {
            i -= 1;
        }
        versions.insert(i, v);
    }
    for v in versions.iter().skip(keep).filter(|v| *v != published) {
        println!("--- {repo}: pruning {v} ---");
        run(aptly.cmd().args(["repo", "remove", repo,
                              &format!("Name (% bcachefs-*), $Version (= {v})")]))?;
    }
    Ok(())
}

pub fn publish(state_dir: &Path, build_dir: &Path, suite: &str) -> Result<()> {
    let config = Config::read(state_dir)?;
    let staging = config.aptly_root.join("staging");
    fs::create_dir_all(&staging)?;

    // No -force-overwrite: it rewrites shared pool files in place, staling
    // their hashes
    let aptly = Aptly { config: build_dir.join("publish/aptly.conf") };
    fs::write(&aptly.config, serde_json::json!({
        "rootDir": config.aptly_root,
        "gpgDisableVerify": true,
        "skipContentsPublishing": true,
        "FileSystemPublishEndpoints": {
            "public": { "rootDir": staging, "linkMethod": "symlink" }
        }
    }).to_string())?;

    let source = build_dir.join("source/result");
    let dsc = files_with(&source, |n| n.ends_with(".dsc"))?.pop()
        .with_context(|| format!("no .dsc in {}", source.display()))?;
    let version = dsc_field(&dsc, "Version")?;
    if suite == "release" {
        let upstream = version.split_once(':').map_or(version.as_str(), |(_, v)| v);
        if upstream.split('.').any(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit())) {
            bail!("refusing to publish {version}, a snapshot version, to the release suite: \
                   the source package predates the tag; rebuild it");
        }
    }

    let mut done: Vec<(String, PathBuf)> = Vec::new();
    for job in fs::read_dir(build_dir)?.filter_map(|e| e.ok()) {
        let name = job.file_name().to_string_lossy().into_owned();
        let Some((distro, _arch)) = name.rsplit_once('-') else { continue };
        if fs::read_to_string(job.path().join("status")).is_ok_and(|s| s.trim() == "done") {
            done.push((distro.to_string(), job.path().join("result")));
        }
    }
    done.sort();
    let distros: BTreeSet<&str> = done.iter().map(|(d, _)| d.as_str()).collect();

    let date = chrono::Utc::now().format("%Y%m%d%H%M%S");
    for distro in distros {
        let repo = format!("{distro}-{suite}");
        let dist = format!("bcachefs-tools-{suite}");
        let prefix = format!("filesystem:public:{distro}");
        println!("--- {distro}: including into {repo} ---");

        if !aptly.quietly_succeeds(&["repo", "show", &repo]) {
            run(aptly.cmd().args(["repo", "create", &format!("-distribution={dist}"),
                                  "-component=main", &repo]))?;
        }

        let mut candidates = vec![dsc.clone()];
        let mut have_all = false;
        for (_, result) in done.iter().filter(|(d, _)| d == distro) {
            candidates.extend(files_with(result, |n| is_deb(n) && (!have_all || !n.ends_with("_all.deb")))?);
            have_all = true;
        }

        let published = aptly.packages(&repo)?;
        let mut include = Vec::new();
        for f in candidates {
            if published.contains(&package_ref(&f)?) {
                eprintln!("WARNING: already published, kept: {} (a rebuild needs a new version)",
                          f.display());
            } else {
                include.push(f);
            }
        }
        if !include.is_empty() {
            run(aptly.cmd().args(["repo", "add", &repo]).args(&include))?;
        }

        prune(&aptly, &repo, &version, config.keep_versions)?;

        let snapshot = format!("{repo}-{date}");
        run(aptly.cmd().args(["snapshot", "create", &snapshot, "from", "repo", &repo]))?;

        let key = format!("-gpg-key={}", config.signing_key);
        if aptly.quietly_succeeds(&["publish", "show", &dist, &prefix]) {
            run(aptly.cmd().args(["publish", "switch", &key, &dist, &prefix, &snapshot]))?;
        } else {
            run(aptly.cmd().args(["publish", "snapshot", &key, "-acquire-by-hash",
                                  "-origin=apt.bcachefs.org", "-label=apt.bcachefs.org Packages",
                                  &snapshot, &prefix]))?;
        }
    }

    let mut staging_src = staging.into_os_string();
    staging_src.push("/");
    run(Command::new("rsync").args(["-rlpt", "--delay-updates"])
        .arg(staging_src).arg(&config.publish_root))?;

    let keys: Vec<&str> = config.published_keys.split_whitespace().collect();
    let export = |armor: bool, to: &str| -> Result<()> {
        let mut gpg = Command::new("gpg");
        gpg.arg("--export");
        if armor {
            gpg.arg("--armor");
        }
        let out = gpg.args(&keys).output().context("running gpg --export")?;
        ensure!(out.status.success() && !out.stdout.is_empty(), "gpg --export {keys:?} failed");
        fs::write(config.publish_root.join(to), out.stdout)
            .with_context(|| format!("writing {to}"))
    };
    export(false, "apt.bcachefs.org.pgp")?;
    export(true, "apt.bcachefs.org.asc")?;
    // what a new user bootstraps from: the keyring package's file, at the path
    // it installs it to (DebianRepository/UseThirdParty)
    export(false, "bcachefs-archive-keyring.pgp")?;

    let fingerprints: Vec<String> = keys.iter().map(|k| format!("# Fingerprint: {k}")).collect();
    let footer = config.publish_root.join(".footer");
    fs::create_dir_all(&footer)?;
    fs::write(footer.join("README.html"),
              include_str!("../scripts/apt-footer.html").replace("@FINGERPRINTS@", &fingerprints.join("\n")))?;

    println!("=== published {} to {suite} ===", build_dir.display());
    Ok(())
}
