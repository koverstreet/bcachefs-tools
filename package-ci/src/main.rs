//! bcachefs-package-ci: builds bcachefs-tools' Debian and Ubuntu packages, and
//! publishes them to apt.bcachefs.org.
//!
//! A reconcile loop, not a queue. The post-receive hook writes the commit to
//! build to $STATE_DIR/desired, and a v* tag's commit to desired-release, which
//! is built to the end before any snapshot, and SIGUSR1s the loop awake. Each
//! pass starts whatever that build still needs: its source package, a binary
//! build per distro and arch - arm64's on Config::arm64_host - then publish. A
//! job is this binary, run as a child with a job name, so it has a pid, a
//! process group and a log; its state is the filesystem:
//!
//!   builds/<id>/<job>/status    pending, building, done or failed
//!   builds/<id>/<job>/log       its output
//!   builds/<id>/<job>/pid       while it runs: after a restart, a building job
//!                               whose pid is gone is failed
//!   builds/<id>/<job>/result/   what it made, until the build is older than the
//!                               BUILDS_ON_PAGE newest: what's published is
//!                               aptly's own link, and only a recent build is
//!                               retried
//!
//! A build's id is its commit for a snapshot and its tag for a release: a tagged
//! commit is two builds, with different versions, for different suites.
//! Whether a build is a release is fixed when it's created, from the tag push
//! that queued it, and never asked of git again - asked at the start and again
//! at publish, the answers can differ.
//!
//! ci.html and ci-releases.html show the BUILDS_ON_PAGE builds most recently
//! active, re-rendered every pass, so the ages they show stay current.

mod binary;
mod builder;
mod cmd;
mod publish;
mod source;

use anyhow::{Context, Result};
use chrono::Local;
use log::{error, info, warn};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Distro {
    Unstable,
    Forky,
    Trixie,
    Resolute,
}

impl Distro {
    const ALL: &[Distro] = &[Distro::Unstable, Distro::Forky, Distro::Trixie, Distro::Resolute];

    fn is_ubuntu(self) -> bool {
        matches!(self, Distro::Resolute)
    }

    fn as_str(self) -> &'static str {
        match self {
            Distro::Unstable => "unstable",
            Distro::Forky    => "forky",
            Distro::Trixie   => "trixie",
            Distro::Resolute => "resolute",
        }
    }
}

impl fmt::Display for Distro {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Distro {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::ALL.iter().copied().find(|d| d.as_str() == s)
            .with_context(|| format!("unknown distro {s}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Arch {
    Amd64,
    Ppc64el,
    Arm64,
}

impl Arch {
    const ALL: &[Arch] = &[Arch::Amd64, Arch::Ppc64el, Arch::Arm64];

    fn as_str(self) -> &'static str {
        match self {
            Arch::Amd64   => "amd64",
            Arch::Ppc64el => "ppc64el",
            Arch::Arm64   => "arm64",
        }
    }

    fn is_remote(self) -> bool {
        matches!(self, Arch::Arm64)
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Arch {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::ALL.iter().copied().find(|a| a.as_str() == s)
            .with_context(|| format!("unknown arch {s}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Job {
    distro: Distro,
    arch:   Arch,
}

impl Job {
    fn name(&self) -> String {
        format!("{}-{}", self.distro, self.arch)
    }
}

fn build_matrix() -> Vec<Job> {
    Distro::ALL.iter()
        .flat_map(|&distro| Arch::ALL.iter().map(move |&arch| Job { distro, arch }))
        // Ubuntu's ppc64el cross toolchain is broken
        .filter(|j| !(j.arch == Arch::Ppc64el && j.distro.is_ubuntu()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobStatus {
    Pending,
    Building,
    Done,
    Failed,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            JobStatus::Pending  => "pending",
            JobStatus::Building => "building",
            JobStatus::Done     => "done",
            JobStatus::Failed   => "failed",
        }
    }

    fn parse(s: &str) -> Option<JobStatus> {
        match s.trim() {
            "pending"  => Some(JobStatus::Pending),
            "building" => Some(JobStatus::Building),
            "done"     => Some(JobStatus::Done),
            "failed"   => Some(JobStatus::Failed),
            _          => None,
        }
    }
}

const BUILDS_ON_PAGE: usize = 25;

#[derive(Clone, Debug)]
struct Build {
    id:     String,
    commit: String,
    tag:    Option<String>,
}

impl Build {
    fn snapshot(commit: String) -> Self {
        Self { id: commit.clone(), commit, tag: None }
    }

    fn release(tag: String, commit: String) -> Self {
        Self { id: tag.clone(), commit, tag: Some(tag) }
    }

    fn is_release(&self) -> bool {
        self.tag.is_some()
    }

    fn short(&self) -> &str {
        short(&self.id)
    }
}

/// An id's first 12 characters: a tag's is shorter than that
fn short(id: &str) -> &str {
    match id.char_indices().nth(12) {
        Some((i, _)) => &id[..i],
        None => id,
    }
}

struct BuildState {
    state_dir:   PathBuf,
    public_html: PathBuf,
    git_repo:    PathBuf,
}

impl BuildState {
    fn new(state_dir: PathBuf, git_repo: PathBuf) -> Self {
        let public_html = std::env::var_os("PUBLIC_HTML")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.parent().unwrap_or(Path::new("/")).join("public_html"));
        Self { state_dir, public_html, git_repo }
    }

    fn desired(&self, file: &str) -> Result<Option<String>> {
        match fs::read_to_string(self.state_dir.join(file)) {
            Ok(s) => Ok(Some(s.trim().to_string()).filter(|c| !c.is_empty())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {file}")),
        }
    }

    fn clear_desired_release(&self) -> Result<()> {
        match fs::remove_file(self.state_dir.join("desired-release")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).context("clearing desired-release"),
            _ => Ok(()),
        }
    }

    fn commit_dir(&self, commit: &str) -> PathBuf {
        self.state_dir.join("builds").join(commit)
    }

    fn job_dir(&self, commit: &str, job_name: &str) -> PathBuf {
        self.commit_dir(commit).join(job_name)
    }

    fn read_status(&self, commit: &str, job_name: &str) -> JobStatus {
        fs::read_to_string(self.job_dir(commit, job_name).join("status")).ok()
            .and_then(|s| JobStatus::parse(&s))
            .unwrap_or(JobStatus::Pending)
    }

    fn write_status(&self, commit: &str, job_name: &str, status: JobStatus) -> Result<()> {
        let dir = self.job_dir(commit, job_name);
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating job dir {}", dir.display()))?;
        let path = dir.join("status");
        fs::write(&path, status.as_str())
            .with_context(|| format!("writing status to {}", path.display()))?;
        self.regenerate_html();
        Ok(())
    }

    fn ensure_status(&self, commit: &str, job_name: &str, status: JobStatus) -> Result<bool> {
        let dir = self.job_dir(commit, job_name);
        let path = dir.join("status");
        if path.exists() {
            return Ok(false);
        }
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating job dir {}", dir.display()))?;
        fs::write(&path, status.as_str())
            .with_context(|| format!("writing status to {}", path.display()))?;
        Ok(true)
    }

    /// The jobs of the @n builds most recently active: render() floats a
    /// section with a failure above every clean one, so given every build ever
    /// run it shows months-old failures first
    fn recent_builds(jobs: Vec<ci_dashboard::Job>, n: usize) -> Vec<ci_dashboard::Job> {
        let build_of = |j: &ci_dashboard::Job| -> String {
            j.columns.first().map(|(_, v)| v.clone()).unwrap_or_default()
        };

        let mut newest: std::collections::HashMap<String, std::time::SystemTime> =
            std::collections::HashMap::new();
        for j in &jobs {
            if let Some(t) = j.since {
                newest.entry(build_of(j))
                    .and_modify(|e| if t > *e { *e = t })
                    .or_insert(t);
            }
        }

        let mut ids: Vec<(String, std::time::SystemTime)> = newest.into_iter().collect();
        ids.sort_by(|a, b| b.1.cmp(&a.1));
        let keep: std::collections::HashSet<String> =
            ids.into_iter().take(n).map(|(id, _)| id).collect();

        jobs.into_iter().filter(|j| keep.contains(&build_of(j))).collect()
    }

    fn regenerate_html(&self) {
        const PAGES: [(&str, &str); 2] = [("Snapshots", "ci.html"), ("Releases", "ci-releases.html")];

        let root = self.state_dir.join("builds");
        let tmpl = ci_dashboard::Template::parse("{commit}/{job}");
        let cols: Vec<String> = tmpl.column_names().iter().map(|s| s.to_string()).collect();
        let (releases, mut snapshots): (Vec<_>, Vec<_>) = tmpl.discover(&root, &[])
            .into_iter()
            .partition(|j| j.columns.first().is_some_and(|(_, id)| id.starts_with('v')));

        let mut described = std::collections::HashMap::new();
        for j in &mut snapshots {
            if let Some((_, id)) = j.columns.first_mut() {
                *id = described.entry(id.clone()).or_insert_with(|| self.describe(id)).clone();
            }
        }

        for ((label, file), jobs) in PAGES.into_iter().zip([snapshots, releases]) {
            let jobs = Self::recent_builds(jobs, BUILDS_ON_PAGE);
            let opts = ci_dashboard::RenderOpts {
                title: format!("bcachefs-tools CI: {}", label.to_lowercase()),
                refresh_secs: 30,
                // the web server maps /ci-builds to builds/
                log_url_prefix: Some("/ci-builds".into()),
                section_by: None,
                group_building_by: None,
                stuck_mins: 120,
                summary: false,
                version_sort: true,
                nav: PAGES.iter()
                    .map(|&(l, f)| (l.to_string(), (f != file).then(|| f.to_string())))
                    .collect(),
            };
            let html = ci_dashboard::render(&jobs, &cols, &[], &[], &opts, std::time::SystemTime::now());

            let out = self.public_html.join(file);
            let tmp = out.with_extension("html.tmp");
            if let Err(e) = fs::write(&tmp, &html).and_then(|_| fs::rename(&tmp, &out)) {
                warn!("regenerate {} ({}): {e}", file, out.display());
            }
        }
    }

    /// A snapshot's name on the page, as git describe names it -
    /// v1.40.1-105-g790007ae049b - so snapshots sort by release
    fn describe(&self, commit: &str) -> String {
        Command::new("git")
            .env("GIT_DIR", &self.git_repo)
            .args(["describe", "--tags", "--match", "v[0-9]*", "--abbrev=12", commit])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| commit.to_string())
    }

    fn log_path(&self, commit: &str, job_name: &str) -> PathBuf {
        let name = format!("log-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S"));
        let dir = self.job_dir(commit, job_name);
        let stable = dir.join("log");
        let _ = fs::remove_file(&stable);
        let _ = std::os::unix::fs::symlink(&name, &stable);
        dir.join(name)
    }

    fn pid_path(&self, commit: &str, job_name: &str) -> PathBuf {
        self.job_dir(commit, job_name).join("pid")
    }

    fn is_process_alive(&self, commit: &str, job_name: &str) -> bool {
        fs::read_to_string(self.pid_path(commit, job_name)).ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .is_some_and(|pid| unsafe { libc::kill(pid, 0) == 0 })
    }

    fn result_dir(&self, commit: &str, job_name: &str) -> PathBuf {
        self.job_dir(commit, job_name).join("result")
    }

    /// @job_name's result directory, emptied: a retry's results are new files,
    /// never the last run's rewritten - those may be published, aptly's pool's
    /// hardlinks
    fn prune_results(&self) -> Result<()> {
        let last_active = |build: &Path| -> std::time::SystemTime {
            fs::read_dir(build).into_iter().flatten().filter_map(|j| j.ok())
                .filter_map(|j| fs::metadata(j.path().join("status")).and_then(|m| m.modified()).ok())
                .max()
                .unwrap_or(std::time::UNIX_EPOCH)
        };
        let root = self.state_dir.join("builds");
        let mut builds: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(&root)
            .with_context(|| format!("reading {}", root.display()))?
            .filter_map(|b| b.ok().map(|b| b.path()))
            .map(|b| (last_active(&b), b))
            .collect();
        builds.sort_by(|a, b| b.0.cmp(&a.0));

        for (_, build) in builds.iter().skip(BUILDS_ON_PAGE) {
            for job in fs::read_dir(build).into_iter().flatten().filter_map(|j| j.ok()) {
                let result = job.path().join("result");
                match fs::remove_dir_all(&result) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound =>
                        return Err(e).with_context(|| format!("removing {}", result.display())),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn fresh_result_dir(&self, commit: &str, job_name: &str) -> Result<PathBuf> {
        let dir = self.result_dir(commit, job_name);
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound =>
                return Err(e).with_context(|| format!("emptying {}", dir.display())),
            _ => {}
        }
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(dir)
    }

    fn config_value(&self, key: &str) -> Result<String> {
        read_config(&self.state_dir)?.remove(key)
            .with_context(|| format!("{key} not set in {}", self.state_dir.join("config").display()))
    }

    /// The packages a binary build made, debsigs-signed in place, once, as the
    /// build finishes: published, they're aptly's - hardlinked into its pool,
    /// under the index's checksums - and nothing may rewrite them
    fn sign_results(&self, commit: &str, job_name: &str) -> Result<()> {
        let key = self.config_value("GPG_SIGNING_SUBKEY_FINGERPRINT")?;
        let log = fs::OpenOptions::new().append(true)
            .open(self.job_dir(commit, job_name).join("log"))
            .context("opening the build log")?;
        let mut debs: Vec<PathBuf> = fs::read_dir(self.result_dir(commit, job_name))
            .context("reading the build's results")?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("deb" | "ddeb")))
            .collect();
        debs.sort();
        for deb in debs {
            writeln!(&log, "--- signing {} ---", deb.display())?;
            let status = Command::new("debsigs")
                .arg("--sign=origin")
                .arg(format!("--default-key={key}"))
                .arg(&deb)
                .stdout(log.try_clone()?)
                .stderr(log.try_clone()?)
                .status()
                .context("running debsigs")?;
            anyhow::ensure!(status.success(), "debsigs failed signing {} ({status})", deb.display());
        }
        Ok(())
    }
}

struct Config {
    git_repo:        PathBuf,
    state_dir:       PathBuf,
    arm64_host:      String,
    max_local_jobs:  usize,
    max_remote_jobs: usize,
    poll_interval:   Duration,
    build_timeout:   Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            git_repo:        PathBuf::from("/var/www/git/bcachefs-tools.git"),
            state_dir:       PathBuf::from("/home/aptbcachefsorg/package-ci"),
            arm64_host:      "farm1.evilpiepirate.org".into(),
            max_local_jobs:  2,
            max_remote_jobs: 1,
            poll_interval:   Duration::from_secs(60),
            build_timeout:   Duration::from_secs(2 * 60 * 60),
        }
    }
}

struct RunningJob {
    child:      Child,
    job_name:   String,
    commit:     String,
    remote:     bool,
    started_at: Instant,
}

impl RunningJob {
    /// The job and what it runs - podman, ssh - are its process group
    fn kill(&mut self) {
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
    }
}

struct Orchestrator {
    config:       Config,
    state:        BuildState,
    running:      Vec<RunningJob>,
    last_desired: Option<String>,
}

impl Orchestrator {
    fn new(config: Config) -> Self {
        let state = BuildState::new(config.state_dir.clone(), config.git_repo.clone());
        Self { config, state, running: Vec::new(), last_desired: None }
    }

    fn pick_build(&self) -> Result<Option<Build>> {
        if let Some(commit) = self.state.desired("desired-release")? {
            match self.tag_for(&commit) {
                Some(tag) => {
                    let build = Build::release(tag, commit);
                    if !self.is_build_finished(&build.id) {
                        return Ok(Some(build));
                    }
                    self.state.clear_desired_release()?;
                }
                None => {
                    error!("[{}] queued as a release but no tag points at it; \
                            not building it as a snapshot. Check the tag reached {}",
                           short(&commit), self.config.git_repo.display());
                }
            }
        }
        Ok(self.state.desired("desired")?.map(Build::snapshot))
    }

    fn tag_for(&self, commit: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["describe", "--exact-match", "--tags", commit])
            .env("GIT_DIR", &self.config.git_repo)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let tag = String::from_utf8(out.stdout).ok()?.trim().to_string();
        if tag.is_empty() { None } else { Some(tag) }
    }

    fn is_build_finished(&self, commit: &str) -> bool {
        self.state.read_status(commit, "source") == JobStatus::Failed ||
            matches!(self.effective_status(commit, "publish"), JobStatus::Done | JobStatus::Failed)
    }

    fn reconcile(&mut self) -> Result<()> {
        self.reap_children()?;
        self.state.regenerate_html();

        let Some(build) = self.pick_build()? else { return Ok(()) };
        let id = build.id.clone();

        if self.last_desired.as_deref() != Some(&id) {
            if build.is_release() {
                info!("[{}] new release build for {}", build.short(), short(&build.commit));
            } else {
                info!("[{}] new desired commit", build.short());
            }
            self.last_desired = Some(id.clone());
        }

        let matrix = build_matrix();
        self.materialize_jobs(&id, &matrix)?;

        match self.effective_status(&id, "source") {
            JobStatus::Done => {}
            JobStatus::Pending => {
                info!("[{}] starting source package build", build.short());
                let mut cmd = job_command("source")?;
                cmd.arg(&self.config.git_repo)
                    .arg(&build.commit)
                    .arg(self.state.fresh_result_dir(&id, "source")?)
                    .args(&build.tag);
                return self.spawn(&id, "source", false, cmd);
            }
            JobStatus::Building | JobStatus::Failed => return Ok(()),
        }

        let mut still_running = false;
        let mut any_failed = false;
        for job in &matrix {
            match self.effective_status(&id, &job.name()) {
                JobStatus::Done => {}
                JobStatus::Building => still_running = true,
                JobStatus::Failed => any_failed = true,
                JobStatus::Pending => {
                    still_running = true;
                    if self.have_build_slot(job) {
                        info!("[{}] starting binary build: {}", build.short(), job.name());
                        let host = if job.arch.is_remote() { self.config.arm64_host.as_str() } else { "" };
                        let mut cmd = job_command("binary")?;
                        cmd.arg(host)
                            .arg(job.distro.as_str())
                            .arg(job.arch.as_str())
                            .arg(self.state.result_dir(&id, "source"))
                            .arg(self.state.fresh_result_dir(&id, &job.name())?);
                        self.spawn(&id, &job.name(), job.arch.is_remote(), cmd)?;
                    }
                }
            }
        }

        // Partial results are better than nothing: publish what succeeded
        if !still_running && self.effective_status(&id, "publish") == JobStatus::Pending {
            let suite = if build.is_release() { "release" } else { "snapshot" };
            info!("[{}] publishing to {} suite{}", build.short(), suite,
                  if any_failed { ", without the builds that failed" } else { "" });
            let mut cmd = job_command("publish")?;
            cmd.arg(&self.config.state_dir).arg(self.state.commit_dir(&id)).arg(suite);
            self.spawn(&id, "publish", false, cmd)?;
        }
        Ok(())
    }

    fn materialize_jobs(&self, commit: &str, matrix: &[Job]) -> Result<()> {
        let mut changed = self.state.ensure_status(commit, "source", JobStatus::Pending)?;
        for job in matrix {
            changed |= self.state.ensure_status(commit, &job.name(), JobStatus::Pending)?;
        }
        changed |= self.state.ensure_status(commit, "publish", JobStatus::Pending)?;
        if changed {
            self.state.regenerate_html();
        }
        Ok(())
    }

    fn effective_status(&self, commit: &str, job_name: &str) -> JobStatus {
        let status = self.state.read_status(commit, job_name);
        if status == JobStatus::Building
            && !self.running.iter().any(|r| r.commit == commit && r.job_name == job_name)
            && !self.state.is_process_alive(commit, job_name)
        {
            warn!("[{}] {} marked building but process dead, marking failed",
                  short(commit), job_name);
            let _ = self.state.write_status(commit, job_name, JobStatus::Failed);
            return JobStatus::Failed;
        }
        status
    }

    fn reap_children(&mut self) -> Result<()> {
        let mut i = 0;
        while i < self.running.len() {
            if self.running[i].started_at.elapsed() > self.config.build_timeout {
                let mut job = self.running.remove(i);
                error!("[{}] {} timed out after {:?}, killing",
                       short(&job.commit), job.job_name, job.started_at.elapsed());
                job.kill();
                let _ = job.child.wait();
                self.state.write_status(&job.commit, &job.job_name, JobStatus::Failed)?;
                let _ = fs::remove_file(self.state.pid_path(&job.commit, &job.job_name));
                continue;
            }

            match self.running[i].child.try_wait() {
                Ok(Some(exit_status)) => {
                    let job = self.running.remove(i);
                    let mut status = if exit_status.success() { JobStatus::Done } else { JobStatus::Failed };
                    if status == JobStatus::Done && job.job_name != "source" && job.job_name != "publish" {
                        if let Err(e) = self.state.sign_results(&job.commit, &job.job_name) {
                            error!("[{}] {}: {:#}", short(&job.commit), job.job_name, e);
                            let _ = fs::OpenOptions::new().append(true)
                                .open(self.state.job_dir(&job.commit, &job.job_name).join("log"))
                                .and_then(|mut log| writeln!(log, "ERROR: {e:#}"));
                            status = JobStatus::Failed;
                        }
                    }
                    if status == JobStatus::Failed {
                        let tail = Self::log_tail(&self.state.job_dir(&job.commit, &job.job_name));
                        warn!("[{}] {} failed: {}", short(&job.commit), job.job_name, tail);
                    } else {
                        info!("[{}] {} finished: {:?}", short(&job.commit), job.job_name, status);
                    }
                    self.state.write_status(&job.commit, &job.job_name, status)?;
                    let _ = fs::remove_file(self.state.pid_path(&job.commit, &job.job_name));
                    if job.job_name == "publish" {
                        if let Err(e) = self.state.prune_results() {
                            error!("pruning old builds' results: {e:#}");
                        }
                    }
                }
                Ok(None) => i += 1,
                Err(e) => {
                    error!("error waiting on child: {}", e);
                    i += 1;
                }
            }
        }
        Ok(())
    }

    fn log_tail(job_dir: &Path) -> String {
        let latest = fs::read_dir(job_dir).ok()
            .and_then(|entries| {
                entries.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("log-")))
                    .max_by_key(|e| e.file_name())
            });
        let Some(entry) = latest else { return "(no log)".into() };
        let content = fs::read_to_string(entry.path()).unwrap_or_default();
        content.lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("(empty log)")
            .to_string()
    }

    fn have_build_slot(&self, job: &Job) -> bool {
        let (local, remote) = self.running.iter()
            .filter(|r| r.job_name != "source" && r.job_name != "publish")
            .fold((0, 0), |(l, r), j| if j.remote { (l, r + 1) } else { (l + 1, r) });

        if job.arch.is_remote() {
            remote < self.config.max_remote_jobs
        } else {
            local < self.config.max_local_jobs
        }
    }

    fn spawn(&mut self, id: &str, job_name: &str, remote: bool, mut cmd: Command) -> Result<()> {
        self.state.write_status(id, job_name, JobStatus::Building)?;
        let log = fs::File::create(self.state.log_path(id, job_name))
            .with_context(|| format!("creating {job_name}'s log"))?;
        let child = cmd.stdout(log.try_clone()?).stderr(log).spawn()
            .with_context(|| format!("spawning {job_name}"))?;

        let pid_path = self.state.pid_path(id, job_name);
        fs::write(&pid_path, child.id().to_string())
            .with_context(|| format!("writing pid to {}", pid_path.display()))?;
        self.running.push(RunningJob {
            child,
            job_name: job_name.into(),
            commit: id.into(),
            remote,
            started_at: Instant::now(),
        });
        Ok(())
    }

    fn kill_all(&mut self) {
        for job in &mut self.running {
            info!("killing {}", job.job_name);
            job.kill();
        }
        for job in &mut self.running {
            let _ = job.child.wait();
        }
        self.running.clear();
    }
}

struct Signals {
    shutdown: Arc<AtomicBool>,
    wakeup:   Arc<AtomicBool>,
}

fn setup_signals() -> Result<Signals> {
    let wakeup = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGUSR1, Arc::clone(&wakeup))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))?;
    Ok(Signals { shutdown, wakeup })
}

fn read_config(state_dir: &Path) -> Result<std::collections::HashMap<String, String>> {
    let path = state_dir.join("config");
    let config = fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(config.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect())
}

/// A job is this binary: what's running can't change under it with a deploy
fn job_command(job: &str) -> Result<Command> {
    let mut cmd = Command::new(std::env::current_exe().context("finding our own binary")?);
    cmd.arg(job).process_group(0);
    Ok(cmd)
}

fn run_job(job: &str, args: &[String]) -> Result<()> {
    match (job, args) {
        ("source", [repo, commit, result, tag @ ..]) if tag.len() <= 1 =>
            source::build(repo.as_ref(), commit, tag.first().map(String::as_str), result.as_ref()),
        ("binary", [host, distro, arch, source, result]) =>
            binary::build(Some(host.as_str()).filter(|h| !h.is_empty()),
                          Job { distro: distro.parse()?, arch: arch.parse()? },
                          source.as_ref(), result.as_ref()),
        ("publish", [state_dir, build_dir, suite]) =>
            publish::publish(state_dir.as_ref(), build_dir.as_ref(), suite),
        _ => anyhow::bail!("unknown job {job} {args:?}"),
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(job) = args.get(1) {
        return run_job(job, &args[2..]);
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format(|buf, record| {
            writeln!(buf, "{} [{}] {}",
                     Local::now().format("%Y-%m-%d %H:%M:%S"),
                     record.level(),
                     record.args())
        })
        .init();

    let config = Config::default();
    info!("bcachefs-ci starting: {} into {}, arm64 on {}",
          config.git_repo.display(), config.state_dir.display(), config.arm64_host);

    fs::create_dir_all(&config.state_dir).context("creating state directory")?;
    let pid_file = config.state_dir.join("orchestrator.pid");
    fs::write(&pid_file, std::process::id().to_string())
        .with_context(|| format!("writing PID file {}", pid_file.display()))?;

    let poll_interval = config.poll_interval;
    let mut orchestrator = Orchestrator::new(config);
    let signals = setup_signals()?;

    while !signals.shutdown.load(Ordering::Relaxed) {
        if let Err(e) = orchestrator.reconcile() {
            error!("reconcile error: {:?}", e);
        }

        let start = Instant::now();
        while start.elapsed() < poll_interval
            && !signals.shutdown.load(Ordering::Relaxed)
            && !signals.wakeup.swap(false, Ordering::Relaxed)
        {
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    info!("shutting down, killing running builds");
    orchestrator.kill_all();
    let _ = fs::remove_file(&pid_file);
    info!("bcachefs-ci stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_takes_characters_not_bytes() {
        assert_eq!(short("v1.39.1"), "v1.39.1");
        assert_eq!(short("9dc9769fe3d4909cc86eb346514c60eb5d471411"), "9dc9769fe3d4");
        assert_eq!(short(""), "");
        assert_eq!(short("ααααααααααααα"), "αααααααααααα");
    }

    fn job(build: &str, name: &str, secs_ago: u64) -> ci_dashboard::Job {
        ci_dashboard::Job {
            columns:  vec![("commit".into(), build.into()), ("job".into(), name.into())],
            rel_dir:  PathBuf::from(build).join(name),
            status:   "done".into(),
            since:    Some(std::time::SystemTime::UNIX_EPOCH
                           + Duration::from_secs(1_000_000 - secs_ago)),
            checked:  None,
            extra:    vec![],
            has_log:  false,
            log_tail: None,
        }
    }

    #[test]
    fn prune_results_keeps_the_newest_builds() {
        let dir = std::env::temp_dir().join(format!("package-ci-prune-{}", std::process::id()));
        let state = BuildState::new(dir.clone(), PathBuf::new());
        let n = BUILDS_ON_PAGE + 2;
        for i in 0..n {
            let job = state.job_dir(&format!("build{i:02}"), "source");
            fs::create_dir_all(job.join("result")).unwrap();
            fs::File::create(job.join("status")).unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 - i as u64))
                .unwrap();
        }

        state.prune_results().unwrap();
        let kept: Vec<bool> = (0..n)
            .map(|i| state.result_dir(&format!("build{i:02}"), "source").exists())
            .collect();
        fs::remove_dir_all(&dir).unwrap();

        assert!(kept[..BUILDS_ON_PAGE].iter().all(|&k| k));
        assert!(!kept[BUILDS_ON_PAGE..].iter().any(|&k| k));
    }

    #[test]
    fn recent_builds_keeps_the_newest_builds_whole() {
        let mut jobs = Vec::new();
        for i in 0..30u64 {
            jobs.push(job(&format!("build{i:02}"), "source", i * 3600));
            jobs.push(job(&format!("build{i:02}"), "publish", i * 3600));
        }

        let kept = BuildState::recent_builds(jobs, 5);
        let ids: std::collections::HashSet<String> =
            kept.iter().map(|j| j.columns[0].1.clone()).collect();

        assert_eq!(ids, (0..5).map(|i| format!("build{i:02}")).collect());
        assert_eq!(kept.len(), 10);
        assert_eq!(BuildState::recent_builds(vec![job("only", "source", 0)], 25).len(), 1);
    }
}
