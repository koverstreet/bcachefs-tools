use std::io::{IsTerminal, Write as IoWrite};
use std::time::Duration;
use std::thread;

use anyhow::{anyhow, Result};
use clap::Parser;
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{self, ClearType},
};

use crate::util::{names_parser, run_tui};
use crate::wrappers::accounting::{DiskAccountingType, ReconcileType};
use bcachefs_kernel::alloc::accounting_format::DiskAccountingPosRef as Acct;
use crate::wrappers::handle::BcachefsHandle;
use bcachefs_kernel::util::{names::Names, Printbuf, Sectors, ToText};
use crate::wrappers::sysfs;

fn all() -> Vec<ReconcileType> {
    ReconcileType::VALUES.to_vec()
}

fn all_except_pending() -> Vec<ReconcileType> {
    all().into_iter().filter(|t| *t != ReconcileType::pending).collect()
}

/// Show status of background reconciliation
#[derive(Parser, Debug)]
#[command(about = "Show reconcile status", disable_help_flag = true)]
pub struct StatusCli {
    /// Print help
    #[arg(long = "help", action = clap::ArgAction::Help)]
    _help: (),

    /// Reconcile types to display (comma-separated)
    #[arg(short = 't', long = "types", value_delimiter = ',', value_parser = names_parser::<ReconcileType>())]
    types: Vec<ReconcileType>,

    /// Filesystem mountpoint
    #[arg(default_value = ".")]
    filesystem: String,
}

/// Wait for reconcile to finish background data processing
#[derive(Parser, Debug)]
#[command(about = "Wait for reconcile to finish", disable_help_flag = true)]
pub struct WaitCli {
    /// Print help
    #[arg(long = "help", action = clap::ArgAction::Help)]
    _help: (),

    /// Reconcile types to wait on (comma-separated)
    #[arg(short = 't', long = "types", value_delimiter = ',', value_parser = names_parser::<ReconcileType>())]
    types: Vec<ReconcileType>,

    /// Filesystem mountpoint
    #[arg(default_value = ".")]
    filesystem: String,
}

/// Query reconcile accounting and format status.
/// Returns true if any selected work is pending.
fn reconcile_status_to_text(
    out: &mut Printbuf,
    handle: &BcachefsHandle,
    sysfs_path: &std::path::Path,
    display_types: &[ReconcileType],
    wait_types: &[ReconcileType],
) -> Result<bool> {
    let scan_pending = std::fs::read_to_string(sysfs_path.join("reconcile_scan_pending"))
        .map(|s| s.trim().parse::<u64>().unwrap_or(0))
        .unwrap_or(0);

    let result = handle.query_accounting(DiskAccountingType::reconcile_work)
        .map_err(|e| anyhow!("query_accounting: {}", e))?;

    // a type's [data, metadata] sectors
    let sectors = |t: ReconcileType| result.entries.iter().find_map(|e| match e.pos.get() {
        Ok(Acct::reconcile_work(r)) if r.type_.get() == t => Some([e.counter(0), e.counter(1)]),
        _ => None,
    }).unwrap_or_default();

    writeln!(out, "Scan pending:\t{}", scan_pending);
    write!(out, "\tdata\rmetadata\r\n");

    let mut have_pending = scan_pending != 0;

    for &t in display_types {
        let [data, metadata] = sectors(t);
        write!(out, "  ");
        t.to_text(out);
        write!(out, ":\t{}\r{}\r\n", Sectors(data), Sectors(metadata));
        if wait_types.contains(&t) {
            have_pending |= data != 0 || metadata != 0;
        }
    }
    out.tabstop_align();

    Ok(have_pending)
}

fn cmd_reconcile_status(cli: StatusCli) -> Result<()> {

    let types = if cli.types.is_empty() {
        all()
    } else {
        cli.types
    };

    let handle = BcachefsHandle::open(&cli.filesystem)
        .map_err(|e| anyhow!("opening filesystem '{}': {}", cli.filesystem, e))?;
    let sysfs_path = sysfs::sysfs_path_from_fd(handle.sysfs_fd())?;

    let mut out = Printbuf::new();
    out.set_human_readable(true);
    reconcile_status_to_text(&mut out, &handle, &sysfs_path, &types, &types)?;

    out.newline();

    // Append kernel reconcile_status from sysfs
    if let Ok(status) = std::fs::read_to_string(sysfs_path.join("reconcile_status")) {
        write!(out, "{}", status);
        out.newline();
    }

    print!("{}", out);
    Ok(())
}

pub(crate) fn wait_for_all_except_pending(filesystem: &str) -> Result<()> {
    reconcile_wait(filesystem, &all(), &all_except_pending())
}

fn reconcile_wait(
    filesystem: &str,
    display_types: &[ReconcileType],
    wait_types: &[ReconcileType],
) -> Result<()> {
    let handle = BcachefsHandle::open(filesystem)
        .map_err(|e| anyhow!("opening filesystem '{}': {}", filesystem, e))?;
    let sysfs_path = sysfs::sysfs_path_from_fd(handle.sysfs_fd())?;

    // Trigger reconcile wakeup so it starts processing
    let _ = std::fs::write(sysfs_path.join("internal/trigger_reconcile_wakeup"), "1");

    if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
        reconcile_wait_tui(&handle, &sysfs_path, display_types, wait_types)
    } else {
        reconcile_wait_headless(&handle, &sysfs_path, display_types, wait_types)
    }
}

fn cmd_reconcile_wait(cli: WaitCli) -> Result<()> {
    let (display_types, wait_types) = if cli.types.is_empty() {
        (all(), all_except_pending())
    } else {
        (cli.types.clone(), cli.types)
    };

    reconcile_wait(&cli.filesystem, &display_types, &wait_types)
}

/// Interactive TUI mode: alternate screen, keyboard input, live updates.
fn reconcile_wait_tui(
    handle: &BcachefsHandle,
    sysfs_path: &std::path::Path,
    display_types: &[ReconcileType],
    wait_types: &[ReconcileType],
) -> Result<()> {
    run_tui(|stdout| loop {
        let mut out = Printbuf::new();
        out.set_human_readable(true);

        let pending = reconcile_status_to_text(
            &mut out, handle, sysfs_path, display_types, wait_types)?;

        execute!(stdout, cursor::MoveTo(0, 0), terminal::Clear(ClearType::All))?;
        for line in out.as_str().lines() {
            write!(stdout, "{}\r\n", line)?;
        }
        stdout.flush()?;

        if !pending {
            return Ok(());
        }

        if event::poll(Duration::from_secs(1))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                    _ => {}
                }
            }
            while event::poll(Duration::ZERO)? { let _ = event::read()?; }
        }
    })
}

/// Non-interactive mode: simple polling loop for scripts and CI.
fn reconcile_wait_headless(
    handle: &BcachefsHandle,
    sysfs_path: &std::path::Path,
    display_types: &[ReconcileType],
    wait_types: &[ReconcileType],
) -> Result<()> {
    loop {
        let mut out = Printbuf::new();
        out.set_human_readable(true);

        let pending = reconcile_status_to_text(
            &mut out, handle, sysfs_path, display_types, wait_types)?;

        if !pending {
            return Ok(());
        }

        thread::sleep(Duration::from_secs(1));
    }
}

pub const CMD_STATUS: super::CmdDef = typed_cmd!("status", "Show reconcile status", StatusCli, cmd_reconcile_status);
pub const CMD_WAIT: super::CmdDef = typed_cmd!("wait", "Wait for reconcile to complete", WaitCli, cmd_reconcile_wait);
pub const CMD: super::CmdDef = super::CmdDef {
    name: "reconcile", about: "Reconcile filesystem data", aliases: &[],
    kind: super::CmdKind::Group { children: &[&CMD_STATUS, &CMD_WAIT] },
};
