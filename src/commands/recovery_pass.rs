
use anyhow::Result;
use bcachefs_kernel::format::SbFieldExt;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::init::passes::{RecoveryPass, RecoveryPasses};
use clap::Parser;

use crate::util::read_flag_list;
use bcachefs_kernel::util::names::Names;

use bcachefs_kernel::util::{Printbuf, ToText};
use bcachefs_kernel::sb::io::SbResize;

/// List and manage scheduled recovery passes
#[derive(Parser, Debug)]
#[command(about = "List and manage scheduled recovery passes")]
pub struct RecoveryPassCli {
    /// Schedule a recovery pass
    #[arg(short = 's', long = "set")]
    set: Vec<String>,

    /// Deschedule a recovery pass
    #[arg(short = 'u', long = "unset")]
    unset: Vec<String>,

    /// Device path(s)
    #[arg(required = true)]
    devices: Vec<String>,
}

fn cmd_recovery_pass(cli: RecoveryPassCli) -> Result<()> {

    let parse = |strs: &[String]| strs.iter().try_fold(RecoveryPasses::empty(), |passes, s| {
        read_flag_list(s, <RecoveryPass as Names>::ENTRIES, "recovery pass")
            .map(|p| passes | RecoveryPasses::from_bits(p))
    }).map(RecoveryPasses::stable);

    let passes_to_set = parse(&cli.set)?;
    let passes_to_unset = parse(&cli.unset)?;

    let devs: Vec<std::path::PathBuf> = cli.devices.iter().map(|d| d.as_str().into()).collect();

    let mut fs_opts = OptsGiven::default();
    fs_opts.set_nostart(true);
    fs_opts.set_will_not_start(true);

    let fs = crate::device_scan::open_scan(&devs, fs_opts)?;

    let scheduled = {
        let mut sb = fs.sb_lock();

        let ext_u64s = (std::mem::size_of::<SbFieldExt>() / std::mem::size_of::<u64>()) as u32;
        let mut disk_sb = fs.sb_resize(&mut sb);
        let ext = disk_sb.field_get_minsize::<SbFieldExt>(ext_u64s)
            .ok_or_else(|| anyhow::anyhow!("Error getting sb_field_ext"))?;

        let r = &mut ext.recovery_passes_required;
        *r = (*r - passes_to_unset) | passes_to_set;
        let scheduled = *r;

        if !passes_to_set.is_empty() || !passes_to_unset.is_empty() {
            fs.write_super_ret(&mut sb)
                .map_err(|e| anyhow::anyhow!("error writing superblock: {e}"))?;
        }
        scheduled
    };

    let mut buf = Printbuf::new();
    write!(buf, "Scheduled recovery passes: ");
    if !scheduled.is_empty() {
        scheduled.to_text(&mut buf);
    } else {
        write!(buf, "(none)");
    }
    println!("{}", buf);

    Ok(())
}

pub const CMD: super::CmdDef = typed_cmd!("recovery-pass", "Manage recovery passes", RecoveryPassCli, cmd_recovery_pass);
