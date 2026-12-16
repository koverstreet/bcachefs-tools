//! The source package, made in builder/Containerfile's image from a git archive
//! of the commit.
//!
//! A release's version is its tag, and its changelog entry is in the tree:
//! scripts/release.sh made it. A snapshot's is the last release's plus
//! +git<date>.<commit>, in an entry made here: '+' sorts it above that release
//! and below the next. Whether it's a release is the tag passed in, never asked
//! of git here - see `Build`.

use crate::builder;
use crate::cmd::output;
use anyhow::{ensure, Context, Result};
use std::path::Path;
use std::process::Command;

fn git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(repo);
    cmd
}

pub fn build(repo: &Path, commit: &str, tag: Option<&str>, result: &Path) -> Result<()> {
    let changelog = output(git(repo).arg("show").arg(format!("{commit}:debian/changelog")))?;
    let changelog_version = changelog.lines().next()
        .and_then(|l| l.split_once('(')?.1.split_once(')'))
        .map(|(v, _)| v.to_string())
        .context("debian/changelog: no version in its first line")?;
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

    let mut args = vec![version.clone()];
    if tag.is_some() {
        ensure!(changelog_version == version,
                "debian/changelog is at {changelog_version}, the tag is {version}: \
                 tag with scripts/release.sh");
    } else {
        args.push(format!("Snapshot {upstream}"));
    }

    builder::run(None, &[], "source", &args,
                 git(repo).arg("archive").arg(commit), result)
}
