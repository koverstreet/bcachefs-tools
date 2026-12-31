//! The block mount.bcachefs draws while a filesystem is coming up.
//!
//! Until the mount returns there's no sysfs, and nothing else says whether
//! recovery is working or wedged: BCH_IOCTL_RECOVERY_STATUS is the only
//! source. Drawing and polling go together - the kernel stops logging progress
//! to dmesg once anything reads that ioctl. It answers ENODEV but while a
//! filesystem is coming up on this channel, and ENOTTY on a kernel without it.
//! Elapsed time counts from the first status read; the numbers are an interval
//! stale, poll() on the fd meaning text to read, not progress.
//!
//! Sinks, by rows: plymouth, where a display-message replaces the last; a
//! terminal, redrawn in one write lest the gap show, each line truncated to
//! its width - a wrapped one breaks the redraw's cursor arithmetic - and a
//! width under 20 taken as 80, a serial console or hvc0 with no winsize
//! saying 0; and the console, 80 wide and one line with no newline, systemd
//! drawing its own there (task #249). The
//! console only while /run/systemd/show-status says PID 1 is showing status,
//! so `quiet` still means quiet, and by one filesystem at a time, under a
//! flock retaken each draw so the next picks it up. Twice a second: systemd
//! repaints its job line every 333ms over ours, and winning that isn't worth
//! twenty redraws.
//!
//! Most useful first, as truncation drops the tail. The headline is passes,
//! not a percentage: 57% of one pass of fifty says nothing true about how much
//! longer. The total grows when a pass reschedules an earlier one, so the
//! count can go backwards. Redundancy - how many more devices can go before
//! data is unreadable, the worst replicas entry's - is unknown, not 0, until
//! accounting_read, then kept. It's from BCH_IOCTL_FS_USAGE: QUERY_ACCOUNTING
//! answers only keys you name, and which device sets exist is the question.

use std::{
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Write},
    os::fd::BorrowedFd,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::Context;
use rustix::fs::{flock, FlockOperation};

use bcachefs_kernel::bcachefs_ioctl::{IoctlFsUsage, IoctlRecoveryStatus,
    ReplicasUsage, ProgressUnit};
use bcachefs_kernel::init::passes::RecoveryPass;
use bcachefs_kernel::format::DataType;
use bcachefs_kernel::util::plymouth;
use bcachefs_kernel::util::vstructs::{Entries, UnvalidatedWalk, Unvalidated};

use crate::commands::fs_usage::replicas_spare_redundancy;
use crate::thread_with_file::StatusDisplay;
use crate::wrappers::ioctl::{
    grow_on_erange, ioctl_ptr, ioctl_rw, IoctlBuf, BCH_IOCTL_FS_USAGE, BCH_IOCTL_RECOVERY_STATUS,
};
use crate::wrappers::sysfs::DevInfo;

const INTERVAL: Duration = Duration::from_millis(500);
const BAR_WIDTH: usize = 20;

const FALLBACK_COLS: usize = 80;
const MIN_COLS: usize = 20;

enum Sink {
    Terminal { out: io::Stderr, rows: u16 },
    Plymouth,
    Console { file: File, cols: usize },
}

fn open_console() -> Option<File> {
    if !Path::new("/run/systemd/show-status").exists() {
        return None;
    }

    OpenOptions::new().write(true).open("/dev/console").ok()
}

pub struct RecoveryDisplay<'a> {
    fd:               BorrowedFd<'a>,
    sink:             Sink,
    source:           String,
    devs:             Vec<DevInfo>,
    devices_line:     Option<String>,
    first_status:     Option<Instant>,
    kernel_has_ioctl: bool,
}

impl<'a> RecoveryDisplay<'a> {
    pub fn new(fd: BorrowedFd<'a>, source: String, devs: Vec<DevInfo>) -> Option<Self> {
        let sink = if plymouth::active() {
            Sink::Plymouth
        } else if io::stderr().is_terminal() {
            Sink::Terminal { out: io::stderr(), rows: 0 }
        } else {
            Sink::Console { file: open_console()?, cols: 0 }
        };

        Some(RecoveryDisplay {
            fd,
            sink,
            source,
            devs,
            devices_line: None,
            first_status: None,
            kernel_has_ioctl: true,
        })
    }

    fn devices_line(&mut self, s: &IoctlRecoveryStatus) -> String {
        if let Some(line) = &self.devices_line {
            return line.clone();
        }

        let online = self.devs.iter().filter(|d| d.online).count();
        let head = format!("mounting with {}/{} devices", online, self.devs.len());

        if !s.passes_complete.has(RecoveryPass::accounting_read) {
            return format!("{head}, redundancy unknown (reading accounting)");
        }

        let line = match self.read_redundancy() {
            Ok(Some(r)) => format!("{head}, current redundancy {r}"),
            Ok(None)    => format!("{head}, redundancy unavailable"),
            Err(e)      => format!("{head}, redundancy unavailable: {e:#}"),
        };
        self.devices_line = Some(line.clone());
        line
    }

    fn read_redundancy(&self) -> anyhow::Result<Option<i32>> {
        let usage = fs_usage(self.fd).context("BCH_IOCTL_FS_USAGE")?;
        let replicas = usage.replicas().checked().collect::<Result<Vec<_>, _>>()
            .context("BCH_IOCTL_FS_USAGE reply")?;

        Ok(replicas.iter()
            .filter(|u| u.r.data_type != DataType::cached)
            .map(|u| replicas_spare_redundancy(u.r.nr_devs, u.r.nr_required, &u.devs, &self.devs))
            .min())
    }

    fn read(&mut self) -> Option<IoctlRecoveryStatus> {
        if !self.kernel_has_ioctl {
            return None;
        }

        let mut arg = IoctlRecoveryStatus::default();

        match ioctl_rw::<BCH_IOCTL_RECOVERY_STATUS>(self.fd, &mut arg) {
            Ok(_) => {
                self.first_status.get_or_insert_with(Instant::now);
                Some(arg)
            }
            Err(e) => {
                self.kernel_has_ioctl = e.raw_os_error() != Some(rustix::io::Errno::NOTTY.raw_os_error());
                None
            }
        }
    }

    fn fields(&mut self, s: &IoctlRecoveryStatus) -> Fields<'_> {
        let running = s.pass != 0;

        let complete = s.passes_complete.len();
        let remaining = s.passes_remaining.len();

        let elapsed = self.first_status.map_or(Duration::ZERO, |t| t.elapsed());
        let devices = self.devices_line(s);

        Fields {
            source:     &self.source,
            pass:       running.then(|| pass_name(s.pass)),
            done:       complete + u32::from(running),
            total:      complete + remaining + u32::from(running),
            elapsed,
            seen:       s.seen,
            pass_total: s.total,
            units:      s.units,
            devices,
        }
    }

    fn emit(&mut self, lines: &[String]) -> io::Result<()> {
        match &mut self.sink {
            Sink::Terminal { out, rows } => {
                let mut buf = String::new();

                if *rows > 0 {
                    let _ = write!(buf, "\x1b[{rows}F\x1b[J");
                }
                for l in lines {
                    buf.push_str(l);
                    buf.push('\n');
                }

                *rows = lines.len() as u16;
                out.write_all(buf.as_bytes())?;
                out.flush()
            }
            Sink::Plymouth => {
                let _ = plymouth::send(&lines.join("\n"));
                Ok(())
            }
            Sink::Console { file, cols } => {
                if flock(&*file, FlockOperation::NonBlockingLockExclusive).is_err() {
                    return Ok(());
                }

                let line = lines.first().map(String::as_str).unwrap_or("");
                let len  = line.chars().count();
                let pad  = cols.saturating_sub(len);

                let mut buf = String::with_capacity(line.len() + pad + 2);
                buf.push('\r');
                buf.push_str(line);
                buf.extend(std::iter::repeat_n(' ', pad));
                buf.push('\r');

                *cols = len;
                file.write_all(buf.as_bytes())?;
                file.flush()
            }
        }
    }
}

impl StatusDisplay for RecoveryDisplay<'_> {
    fn interval(&self) -> Duration {
        INTERVAL
    }

    fn erase(&mut self) -> io::Result<()> {
        self.emit(&[])
    }

    fn draw(&mut self) -> io::Result<()> {
        let console = matches!(self.sink, Sink::Console { .. });
        let cols = if console {
            FALLBACK_COLS
        } else {
            crate::util::terminal_size(io::stderr())
                .map(|(c, _)| c as usize)
                .filter(|&c| c >= MIN_COLS)
                .unwrap_or(FALLBACK_COLS)
        };

        match self.read() {
            Some(s) => {
                let f = self.fields(&s);
                let lines = if console {
                    vec![render_line(&f, cols)]
                } else {
                    render_block(&f, cols)
                };
                self.emit(&lines)
            }
            None => self.emit(&[]),
        }
    }
}

struct Fields<'a> {
    source:  &'a str,
    pass:    Option<&'static str>,
    done:    u32,
    total:   u32,
    elapsed: Duration,
    seen:       u64,
    pass_total: u64,
    units:      ProgressUnit,
    devices:    String,
}

impl Fields<'_> {
    fn pct(&self) -> Option<u64> {
        (self.pass_total != 0).then(|| self.seen * 100 / self.pass_total)
    }
}

fn render_block(f: &Fields, cols: usize) -> Vec<String> {
    let mut lines = vec![
        format!("Recovering {}: {} of {} passes, {}",
                f.source, f.done, f.total, fmt_elapsed(f.elapsed)),
        format!("  {}", f.devices),
    ];

    if let Some(pass) = f.pass {
        let mut l = format!("  {pass}");

        let _ = match f.pct() {
            Some(pct) => write!(l, "  {:>3}% [{}] {}/{} {}",
                                pct, bar(pct), f.seen, f.pass_total, f.units),
            None      => write!(l, "  {} {}", f.seen, f.units),
        };
        lines.push(l);
    }

    lines.push(format!("  {}...", crate::splines::reticulate(f.elapsed)));

    for l in &mut lines {
        truncate(l, cols);
    }
    lines
}

fn render_line(f: &Fields, cols: usize) -> String {
    let mut l = format!("Recovering {}: ", f.source);

    if let Some(pass) = f.pass {
        let _ = write!(l, "{pass} ");
        if let Some(pct) = f.pct() {
            let _ = write!(l, "{pct}% ");
        }
    }

    let _ = write!(l, "({}/{} passes) {} - {}",
                   f.done, f.total, fmt_elapsed(f.elapsed), f.devices);

    truncate(&mut l, cols);
    l
}

struct FsUsage {
    buf:   IoctlBuf<IoctlFsUsage>,
    bytes: usize,
}

impl FsUsage {
    fn replicas(&self) -> Entries<'_, ReplicasUsage<Unvalidated>, Unvalidated> {
        Entries::new(self.buf.trailing_bytes(self.bytes))
    }
}

fn fs_usage(fd: BorrowedFd<'_>) -> io::Result<FsUsage> {
    grow_on_erange(4096, 1 << 20, |bytes| {
        let mut buf = IoctlBuf::<IoctlFsUsage>::with_trailing_bytes(bytes);
        buf.hdr_mut().replica_entries_bytes = bytes as u32;
        unsafe { ioctl_ptr::<BCH_IOCTL_FS_USAGE>(fd, buf.as_mut_ptr())? };

        let bytes = buf.hdr().replica_entries_bytes as usize;
        Ok(FsUsage { buf, bytes })
    })
}

fn pass_name(pass: u32) -> &'static str {
    RecoveryPass::try_from_bits(pass).map_or("(unknown)", |p| p.name())
}

fn bar(pct: u64) -> String {
    let filled = (pct as usize * BAR_WIDTH / 100).min(BAR_WIDTH);

    let mut s = "=".repeat(filled.saturating_sub(1));
    if filled > 0 {
        s.push('>');
    }
    while s.len() < BAR_WIDTH {
        s.push(' ');
    }
    s
}

fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();

    if s >= 3600 {
        format!("{}h{:02}m{:02}s", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

fn truncate(s: &mut String, cols: usize) {
    if s.chars().count() > cols {
        let end = s.char_indices().nth(cols.saturating_sub(4)).map_or(s.len(), |(i, _)| i);
        s.truncate(end);
        s.push_str(" ...");
    }
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn truncate_cuts_on_a_character() {
        let mut s = "Recovering /dev/disk/by-label/données: 3 of 40 passes".to_string();
        truncate(&mut s, 39);
        assert_eq!(s, "Recovering /dev/disk/by-label/donné ...");

        let mut s = "é".repeat(40);
        truncate(&mut s, 20);
        assert_eq!(s.chars().count(), 20);
    }
}
