use std::io::{self, IsTerminal, Read, Write};
use bcachefs_kernel::format::DataTypes;
use bcachefs_kernel::util::vstructs::{read_past, Head};
use std::os::unix::io::FromRawFd;
use std::{process, thread};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bcachefs_kernel::bcachefs_ioctl::{IoctlDataArgs, IoctlData, IoctlDataScrub,
    IoctlDataEventRet, IoctlDataProgress, IoctlScrubCounters, DataOp, ScrubCounter};
use clap::Parser;

use crate::commands::DeviceNameArgs;
use crate::util::{fmt_bytes_human, fmt_sectors_human};
use crate::wrappers::handle::BcachefsHandle;
use crate::wrappers::ioctl::{ioctl_w, BCH_IOCTL_DATA};
use crate::wrappers::sysfs::{fs_get_devices, sysfs_path_from_fd};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn sigint_handler(_: core::ffi::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// IoctlDataEvent is blocklisted from bindgen (packed+aligned conflict),
/// so we read raw bytes and extract fields manually.
/// Layout: u8 type, u8 ret, u8 pad[6], IoctlDataProgress, padding to 128.
const DATA_EVENT_SIZE: usize = 128;

type Counters = Head<IoctlScrubCounters>;

/// Its type, ret, progress, and counters by ScrubCounter - none from a module
/// that doesn't send them.
fn read_data_event(fd: &mut std::fs::File) -> io::Result<(u8, u8, IoctlDataProgress, Vec<u64>)> {
    let tail = DATA_EVENT_SIZE + size_of::<Counters>();
    let mut buf = vec![0u8; tail + ScrubCounter::NR as usize * size_of::<u64>()];
    let n = fd.read(&mut buf)?;
    if n < DATA_EVENT_SIZE {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
            format!("short read from progress fd: {} bytes", n)));
    }
    let nr = if n >= tail {
        (read_past::<Counters>(&buf, DATA_EVENT_SIZE).nr as usize).min((n - tail) / size_of::<u64>())
    } else {
        0
    };
    let counters = (0..nr).map(|i| read_past::<u64>(&buf, tail + i * size_of::<u64>())).collect();
    Ok((buf[0], buf[1], read_past::<IoctlDataProgress>(&buf, 8), counters))
}

fn start_scrub(ioctl_fd: std::os::fd::BorrowedFd, dev_idx: u32, data_types: DataTypes) -> Result<std::fs::File> {
    let cmd = IoctlData {
        op: DataOp::scrub.0 as u16,
        args: IoctlDataArgs {
            scrub: IoctlDataScrub { dev: dev_idx, data_types, ..pin_init::zeroed() },
        },
        ..pin_init::zeroed()
    };

    let ret = ioctl_w::<BCH_IOCTL_DATA>(ioctl_fd, &cmd)?;
    Ok(unsafe { std::fs::File::from_raw_fd(ret) })
}

struct ScrubDev {
    name:           String,
    progress_fd:    Option<std::fs::File>,
    done:           u64,
    corrected:      u64,
    uncorrected:    u64,
    total:          u64,
    ret_status:     u8,
    counters:       Vec<u64>,
}

impl ScrubDev {
    fn found(&self) -> impl Iterator<Item = (ScrubCounter, u64)> + '_ {
        self.counters.iter().enumerate()
            .filter(|&(_, &n)| n != 0)
            .map(|(i, &n)| (ScrubCounter(i as u32), n))
    }

    fn format_line(&self, rate: u64) -> String {
        let pct = format!("{}%", (self.done * 100).checked_div(self.total).unwrap_or(0));

        let status = if self.progress_fd.is_some() {
            format!("{}/sec", fmt_bytes_human(rate))
        } else if self.ret_status == IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_device_offline.0 as u8 {
            "offline".to_string()
        } else if self.ret_status == IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_error.0 as u8 {
            "error".to_string()
        } else {
            "complete".to_string()
        };

        format!("{:<16} {:>12} {:>12} {:>12} {:>12} {:>6}  {}",
            self.name,
            fmt_sectors_human(self.done),
            fmt_sectors_human(self.corrected),
            fmt_sectors_human(self.uncorrected),
            fmt_sectors_human(self.total),
            pct,
            status)
    }
}

#[derive(Parser, Debug)]
#[command(about = "Verify checksums and correct errors, if possible")]
pub struct Cli {
    /// Check metadata only
    #[arg(short, long)]
    metadata: bool,

    #[command(flatten)]
    device_names: DeviceNameArgs,

    /// Filesystem path or device
    filesystem: String,
}

fn scrub(cli: Cli) -> Result<()> {

    unsafe {
        libc::signal(libc::SIGINT,
                     sigint_handler as extern "C" fn(core::ffi::c_int) as libc::sighandler_t);
    }

    let data_types = if cli.metadata { DataTypes::btree } else { DataTypes::FULL };

    let handle = BcachefsHandle::open(&cli.filesystem)
        .with_context(|| format!("opening filesystem '{}'", cli.filesystem))?;

    let sysfs_path = sysfs_path_from_fd(handle.sysfs_fd())?;
    let name_mode = cli.device_names.name_mode();
    let devices = fs_get_devices(&sysfs_path, name_mode)?;

    let ioctl_fd = handle.ioctl_fd();
    let dev_idx = handle.dev_idx();

    let mut scrub_devs: Vec<ScrubDev> = Vec::new();

    if dev_idx >= 0 {
        let name = devices.iter()
            .find(|d| d.idx == dev_idx as u32)
            .map(|d| d.dev.clone())
            .unwrap_or_else(|| format!("dev-{}", dev_idx));

        let fd = start_scrub(ioctl_fd, dev_idx as u32, data_types)?;
        scrub_devs.push(ScrubDev {
            name, progress_fd: Some(fd),
            done: 0, corrected: 0, uncorrected: 0, total: 0, ret_status: 0, counters: Vec::new(),
        });
    } else {
        for dev in &devices {
            let fd = start_scrub(ioctl_fd, dev.idx, data_types)?;
            scrub_devs.push(ScrubDev {
                name: dev.dev.clone(), progress_fd: Some(fd),
                done: 0, corrected: 0, uncorrected: 0, total: 0, ret_status: 0, counters: Vec::new(),
            });
        }
    }

    let dev_names: Vec<&str> = scrub_devs.iter().map(|d| d.name.as_str()).collect();
    println!("Starting scrub on {} devices: {}",
        scrub_devs.len(), dev_names.join(" "));

    println!("{:<16} {:>12} {:>12} {:>12} {:>12} {:>6}",
        "device", "checked", "corrected", "uncorrected", "total", "");

    let mut exit_code = 0i32;
    let mut last = Instant::now();
    let mut first = true;
    let live_output = io::stdout().is_terminal();

    loop {
        let now = Instant::now();
        let ns_elapsed = if first { 0u64 } else { (now - last).as_nanos() as u64 };

        let mut all_done = true;
        let mut lines: Vec<String> = Vec::new();

        for dev in &mut scrub_devs {
            let mut rate = 0u64;

            if let Some(ref mut fd) = dev.progress_fd {
                match read_data_event(fd) {
                    Ok((event_type, event_ret, p, counters)) => {
                        // Skip non-progress events
                        if event_type != 0 {
                            all_done = false;
                            lines.push(dev.format_line(0));
                            continue;
                        }

                        if ns_elapsed > 0 {
                            rate = p.sectors_done.wrapping_sub(dev.done)
                                .checked_shl(9).unwrap_or(0)
                                .saturating_mul(1_000_000_000)
                                .checked_div(ns_elapsed).unwrap_or(0);
                        }

                        dev.done = p.sectors_done;
                        dev.corrected = p.sectors_error_corrected;
                        dev.uncorrected = p.sectors_error_uncorrected;
                        dev.total = p.sectors_total;
                        dev.counters = counters;

                        if dev.counters.is_empty() {
                            if dev.corrected > 0 { exit_code |= 2; }
                            if dev.uncorrected > 0 { exit_code |= 4; }
                        }
                        // a counter from a newer module, 1
                        for (c, _) in dev.found() {
                            exit_code |= c.class().map_or(1, |c| 2 << c as i32);
                        }

                        if event_ret != 0 {
                            dev.ret_status = event_ret;
                            dev.progress_fd = None;
                        }
                        if event_ret == IoctlDataEventRet::BCH_IOCTL_DATA_EVENT_RET_error.0 as u8 {
                            exit_code |= 1;
                        }
                    }
                    Err(_) => {
                        dev.progress_fd = None;
                    }
                }
            }

            lines.push(dev.format_line(rate));

            if dev.progress_fd.is_some() {
                all_done = false;
            }
        }

        let interrupted = INTERRUPTED.load(Ordering::Relaxed);
        if live_output || all_done || interrupted {
            let stdout = io::stdout();
            let mut out = stdout.lock();

            if live_output && !first {
                for i in 0..scrub_devs.len() {
                    if i > 0 { write!(out, "\x1b[1A")?; }
                    write!(out, "\x1b[2K\r")?;
                }
            }

            for (i, line) in lines.iter().enumerate() {
                write!(out, "{}", line)?;
                if i < lines.len() - 1 { writeln!(out)?; }
            }
            out.flush()?;
        }

        if all_done {
            writeln!(io::stdout())?;
            break;
        }

        if interrupted {
            writeln!(io::stdout())?;
            eprintln!("Interrupted");
            exit_code |= 1;

            // Parallelize kthread_stop() so we don't block on each thread serially
            let stops: Vec<_> = scrub_devs
                .iter_mut()
                .filter_map(|dev| dev.progress_fd.take())
                .map(|fd| thread::spawn(move || drop(fd)))
                .collect();
            for t in stops {
                let _ = t.join();
            }
            break;
        }

        last = now;
        first = false;
        thread::sleep(Duration::from_secs(1));
    }

    for dev in &scrub_devs {
        for (c, sectors) in dev.found() {
            let class = c.class().map_or("unknown".to_string(), |c| c.to_string());
            println!("{:<16} {:>12}  {class}: {c} - {}", dev.name, fmt_sectors_human(sectors), c.doc());
        }
    }

    if exit_code != 0 {
        process::exit(exit_code);
    }

    Ok(())
}

pub const CMD: super::CmdDef = typed_cmd!(
    "scrub",
    "Verify data checksums; affected paths are logged to dmesg",
    Cli,
    scrub
);
