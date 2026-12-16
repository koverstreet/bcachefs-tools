//! The source package: the commit's tree with its crates vendored, so the
//! binary builds need no network, as scripts/release.sh's vendored tarball has
//! them.
//!
//! A release's version is its tag, and its changelog entry is in the tree:
//! scripts/release.sh made it. A snapshot's is the last release's plus
//! +git<date>.<commit>, in an entry made here: '+' sorts it above that release
//! and below the next. Whether it's a release is the tag passed in, never asked
//! of git here - see `Build`.

use crate::cmd::{output, run};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

fn git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(repo);
    cmd
}

pub fn build(repo: &Path, commit: &str, tag: Option<&str>, result: &Path) -> Result<()> {
    let work = result.with_file_name("tree");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;

    let tar = work.with_extension("tar");
    run(git(repo).args(["archive", "--output"]).arg(&tar).arg(commit))?;
    run(Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(&work))?;
    fs::remove_file(&tar)?;

    let changelog_version = output(Command::new("dpkg-parsechangelog")
        .args(["-S", "Version"]).current_dir(&work))?;
    let epoch = changelog_version.split_once(':').map(|(e, _)| e);

    let upstream = match tag {
        Some(tag) => tag.trim_start_matches('v').to_string(),
        None => {
            let last = output(git(repo)
                .args(["describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", commit]))?;
            format!("{}+git{}.{}", last.trim_start_matches('v'),
                    chrono::Utc::now().format("%Y%m%d%H%M%S"), &commit[..12])
        }
    };
    let version = match epoch {
        Some(e) => format!("{e}:{upstream}"),
        None => upstream.clone(),
    };
    println!("=== {commit}: version {version} ===");

    if tag.is_some() {
        ensure!(changelog_version == version,
                "debian/changelog is at {changelog_version}, the tag is {version}: \
                 tag with scripts/release.sh");
    } else {
        run(Command::new("dch")
            .args(["--newversion", &version, "--distribution", "unstable",
                   "--urgency", "medium"])
            .arg(format!("Snapshot {upstream}"))
            .env("DEBEMAIL", "kent.overstreet@linux.dev")
            .env("DEBFULLNAME", "Kent Overstreet")
            .current_dir(&work))?;
    }

    let source_replacement = output(Command::new("cargo-vendor-filterer").current_dir(&work))?;
    let cargo_config = work.join(".cargo/config.toml");
    fs::OpenOptions::new().append(true).open(&cargo_config)
        .and_then(|mut f| writeln!(f, "\n{source_replacement}"))
        .with_context(|| format!("adding the vendored sources to {}", cargo_config.display()))?;

    run(Command::new("dpkg-source").arg("-b").arg(&work).current_dir(result))?;
    fs::remove_dir_all(&work)?;
    Ok(())
}
