use std::ffi::CString;
use std::fs::File;
use std::io;
use std::iter;
use std::ops::Range;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use bcachefs_kernel::data_structures::enum_set::{BitEnum, EnumSet};
use bcachefs_kernel::util::names::{self, Names};
use crossterm::{cursor, execute, terminal};

/// Print error to stderr and exit with failure status.
/// Matches the C `die()` function behavior.
pub fn die(msg: &str) -> ! {
    eprintln!("{}", msg);
    std::process::exit(1);
}

/// FileExt::read_exact_at(), of a borrowed fd.
pub fn read_exact_at(fd: BorrowedFd<'_>, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match rustix::io::pread(fd, &mut *buf, offset) {
            Ok(0)                        => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n)                        => { buf = &mut std::mem::take(&mut buf)[n..]; offset += n as u64; }
            Err(rustix::io::Errno::INTR) => {}
            Err(e)                       => return Err(e.into()),
        }
    }
    Ok(())
}

/// FileExt::write_all_at(), of a borrowed fd.
pub fn write_all_at(fd: BorrowedFd<'_>, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match rustix::io::pwrite(fd, buf, offset) {
            Ok(0)                        => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n)                        => { buf = &buf[n..]; offset += n as u64; }
            Err(rustix::io::Errno::INTR) => {}
            Err(e)                       => return Err(e.into()),
        }
    }
    Ok(())
}

/// Open a directory fd for directory-scoped ioctls and *at() calls.
pub fn open_dir(path: &Path) -> Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::DIRECTORY.bits() as i32)
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    Ok(f.into())
}

/// Sorted by start, with ranges that overlap or touch merged.
pub fn ranges_sort_merge(ranges: &mut Vec<Range<u64>>) {
    ranges.sort_by_key(|r| r.start);
    ranges.dedup_by(|next, prev| {
        let merge = prev.end >= next.start;
        if merge {
            prev.end = prev.end.max(next.end);
        }
        merge
    });
}

/// The gaps between sorted, merged @ranges, and after them up to @end.
pub fn holes(ranges: &[Range<u64>], end: u64) -> impl Iterator<Item = Range<u64>> + '_ {
    let starts = iter::once(0).chain(ranges.iter().map(|r| r.end));
    let ends = ranges.iter().map(|r| r.start).chain(iter::once(end));
    starts.zip(ends).map(move |(s, e)| s..e.min(end)).filter(|h| !h.is_empty())
}

/// A clap value parser of @T's names - as --help lists them - giving the @T
/// of the name.
pub fn names_parser<T: Names + Send + Sync>() -> impl clap::builder::TypedValueParser<Value = T> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(T::NAMES)
        .map(|n| names::value_of(&n).expect("one of its NAMES"))
}

/// A walkdir error as "path: error", its path under @root: a walk from
/// build_from() has paths starting "./".
pub fn walk_error(root: &Path, e: &walkdir::Error) -> String {
    let path = e.path().map(|p| root.join(p.strip_prefix(".").unwrap_or(p)));
    match (path, e.io_error()) {
        (Some(path), Some(err)) => format!("{}: {err}", path.display()),
        _ => e.to_string(),
    }
}

/* Not in the libc crate yet; from linux/stat.h */
const STATX_SUBVOL: u32 = 0x8000;

/// Which filesystem and subvolume @path is in, or None if it isn't on a
/// filesystem that reports subvolumes.
///
/// The device is part of the answer because subvolume IDs are only unique
/// within a filesystem - every bcachefs numbers its root subvolume 1 - and
/// bcachefs reports the superblock's device for every subvolume in it, so the
/// pair changes if and only if we cross into a different filesystem or a
/// different subvolume.
fn path_subvol(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let stx = rustix::fs::statx(rustix::fs::CWD, c_path.as_c_str(), rustix::fs::AtFlags::empty(),
                                rustix::fs::StatxFlags::from_bits_retain(STATX_SUBVOL)).ok()?;

    if stx.stx_mask & STATX_SUBVOL == 0 {
        return None;
    }

    Some((rustix::fs::makedev(stx.stx_dev_major, stx.stx_dev_minor),
          stx.stx_subvol))
}

/// Walk up from @path to the root of the subvolume it's in.
///
/// BCH_IOCTL_SUBVOLUME_LIST returns paths relative to the parent subvolume's
/// root, so a recursive listing has to be anchored there: joined onto any
/// other directory those paths name nothing, and the descent silently stops
/// at the first level. statx() reports the subvolume a directory is in, and
/// that changes at exactly one place - a subvolume root - so the root is the
/// last directory whose subvolume matches @path's.
///
/// The walk ends at a mountpoint or at '/' on its own: statx() doesn't set
/// STATX_SUBVOL outside bcachefs, and Path::parent() gives None for '/'.
pub fn subvol_root(path: &Path) -> Result<std::path::PathBuf> {
    let path = path.canonicalize()
        .with_context(|| format!("Failed to resolve {}", path.display()))?;

    let subvol = path_subvol(&path)
        .ok_or_else(|| anyhow!("{} is not on a bcachefs filesystem",
                               path.display()))?;

    let mut root = path;
    while let Some(parent) = root.parent() {
        if path_subvol(parent) != Some(subvol) {
            break;
        }
        root = parent.to_path_buf();
    }

    Ok(root)
}

/// A y/n answer from stdin, after the caller's question: yes if it starts
/// with y or Y.
pub fn ask_yn() -> bool {
    use std::io::{BufRead, Write};

    print!(" (y,n) ");
    let _ = io::stdout().flush();

    let mut line = String::new();
    if matches!(io::stdin().lock().read_line(&mut line), Err(_) | Ok(0)) {
        die("error reading from standard input");
    }
    matches!(line.as_bytes().first(), Some(b'y' | b'Y'))
}

/// Parse a human-readable size string (e.g. "1G", "512M").
pub fn parse_human_size(s: &str) -> Result<u64> {
    bcachefs_kernel::util::parse_human_u64(s).map_err(|_| anyhow!("invalid size: {}", s))
}

pub fn fmt_sectors_human(sectors: u64) -> String {
    fmt_bytes_human(sectors << 9)
}

pub fn fmt_bytes_human(bytes: u64) -> String {
    fmt_scaled(bytes, 1024, &["B", "K", "M", "G", "T", "P"])
}

/// @n in the largest of @units it reaches, each @base times the last: to
/// three significant figures, or whole in the first.
fn fmt_scaled(n: u64, base: u64, units: &[&str]) -> String {
    let mut val = n as f64;
    for (i, unit) in units.iter().enumerate() {
        if val < base as f64 || i == units.len() - 1 {
            return if i == 0 {
                format!("{n}{unit}")
            } else if val >= 100.0 {
                format!("{val:.0}{unit}")
            } else if val >= 10.0 {
                format!("{val:.1}{unit}")
            } else {
                format!("{val:.2}{unit}")
            };
        }
        val /= base as f64;
    }
    unreachable!("the last unit takes any value")
}

/// Two units, because a third is precision an estimate doesn't have.
pub fn fmt_duration_human(secs: u64) -> String {
    match secs {
        0..60       => format!("{secs}s"),
        60..3600    => format!("{}m{}s", secs / 60,    secs % 60),
        3600..86400 => format!("{}h{}m", secs / 3600,  secs % 3600 / 60),
        _           => format!("{}d{}h", secs / 86400, secs % 86400 / 3600),
    }
}

pub fn fmt_num_human(n: u64) -> String {
    fmt_scaled(n, 1000, &["", "K", "M", "G", "T"])
}

/// A set of an enum's values, by name, comma separated: an error if one
/// isn't a name.
pub fn read_flag_list<E: BitEnum + Names>(s: &str, what: &str) -> Result<EnumSet<E>>
    where EnumSet<E>: Copy
{
    let named: EnumSet<E> = E::VALUES.iter().copied().collect();
    let Ok(v) = bcachefs_kernel::opts::read_flag_list(s.as_bytes(), named) else {
        bail!("Bad {} {}", what, s);
    };
    Ok(v)
}

pub fn run_tui<F>(f: F) -> Result<()>
where F: FnOnce(&mut io::Stdout) -> Result<()>
{
    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(stdout, terminal::EnterAlternateScreen, cursor::Hide)?;

    let result = f(&mut stdout);

    let _ = execute!(stdout, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    result
}

/// The size of the terminal @fd is, (columns, rows): None if it isn't one, or
/// doesn't know - a serial console answers zero.
///
/// Not crossterm's terminal::size(): when the ioctl gives it nothing, that
/// forks and execs `tput cols` and `tput lines`, on every call - a display
/// redrawing on a serial console was two execs a redraw, all its CPU.
pub fn terminal_size(fd: impl std::os::fd::AsFd) -> Option<(u16, u16)> {
    let ws = rustix::termios::tcgetwinsize(fd).ok()?;
    (ws.ws_col != 0 && ws.ws_row != 0).then_some((ws.ws_col, ws.ws_row))
}

/// Run @f with stderr going to a scratch file, shown only if @f fails.
///
/// Opening a filesystem in-process logs to stderr ("starting version",
/// options, devices, "initializing new filesystem"), where the kernel would log
/// to dmesg - and if the open fails, that log is what says why. On success it's
/// noise: a mount helper prints nothing (xfstests counts any output as a
/// failure), and nor does format.
pub fn stderr_unless_error<T, E>(f: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
    use rustix::fs::{memfd_create, MemfdFlags};
    use rustix::stdio::dup2_stderr;
    use std::io::Seek;
    use std::os::fd::AsFd;

    // Can't capture: printing the log is better than losing the operation
    let Ok((log, saved)) = memfd_create(c"bcachefs-log", MemfdFlags::CLOEXEC)
        .and_then(|log| Ok((log, rustix::io::dup(std::io::stderr().as_fd())?)))
    else {
        return f();
    };

    let _ = dup2_stderr(&log);
    let ret = f();
    let _ = dup2_stderr(&saved);

    if ret.is_err() {
        let mut log = File::from(log);
        let _ = log.seek(std::io::SeekFrom::Start(0))
            .and_then(|_| std::io::copy(&mut log, &mut std::io::stderr()));
    }
    ret
}
