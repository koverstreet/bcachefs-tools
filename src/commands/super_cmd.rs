// show-super: Display superblock contents for a bcachefs device.
//
// Key detail: we use ca->disk_sb.sb (per-device superblock) not c->disk_sb.sb
// (filesystem-level copy), because __copy_super deliberately omits fields like
// magic and layout from the fs-level copy. The per-device copy has everything.
//
// Field selection: by default prints ext + members + errors sections. The -f
// flag selects specific sections (or "all"), -F prints a single field with no
// header for scripting use (e.g. `bcachefs show-super -F version`).


use anyhow::{anyhow, Result};
use crate::commands::opts::preset;
use crate::wrappers::fs::FsExt;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::format::SbFieldTypes;
use bcachefs_kernel::sb::{members_format::SbFieldMembersV2, SbFieldType};
use clap::Parser;

use bcachefs_kernel::util::Printbuf;

/// Print superblock information to stdout
#[derive(Parser, Debug)]
#[command(about = "Print superblock information to stdout", disable_help_flag = true)]
pub struct ShowSuperCli {
    /// Print help
    #[arg(long = "help", action = clap::ArgAction::Help)]
    _help: (),

    /// Superblock fields to print (comma-separated, or "all")
    #[arg(short = 'f', long = "fields")]
    fields: Option<String>,

    /// Print a single superblock field only (no header)
    #[arg(short = 'F', long = "field-only")]
    field_only: Option<String>,

    /// Print superblock layout
    #[arg(short, long)]
    layout: bool,

    /// Device path
    device: String,
}

fn cmd_show_super(cli: ShowSuperCli) -> Result<()> {

    let mut fields = SbFieldTypes::ext;
    let mut field_only = None;
    let mut print_default_fields = true;

    let field_type = |name: &str| SbFieldType::from_name(name)
        .ok_or_else(|| anyhow!("invalid superblock field: {name}"));

    if let Some(ref f) = cli.fields {
        fields = if f == "all" {
            SbFieldTypes::FULL
        } else {
            f.split(',').map(field_type).collect::<Result<_>>()?
        };
        print_default_fields = false;
    }

    if let Some(ref f) = cli.field_only {
        field_only = Some(field_type(f)?);
        print_default_fields = false;
    }

    // The superblock is never encrypted, but opening the filesystem decrypts
    // its key - from the keyring, or by asking for the passphrase. Printing
    // it needs neither: with a passphrase set, print the superblock as read
    // rather than wait on a question nobody may be there to answer.
    let dev = bcachefs_kernel::path_to_cstr(&cli.device);
    let read = bcachefs_kernel::sb::io::read_super(&dev, &mut OptsGiven { noexcl: Some(true), ..OptsGiven::NONE }, None)
        .map_err(|e| anyhow!("Error opening {}: {e}", cli.device))?;

    if crate::key::sb_is_encrypted(&read) {
        print_sb(None, read.sb(), &cli, fields, field_only, print_default_fields);
        return Ok(());
    }
    drop(read);

    let fs_opts = OptsGiven { no_version_check: Some(true), nostart: Some(true), ..preset::INSPECT };

    let fs = bcachefs_kernel::fs::Fs::open(&[std::path::PathBuf::from(&cli.device)], fs_opts)?;

    // Use the per-device superblock, not c->disk_sb.sb — the filesystem-level
    // copy omits fields like magic and layout that __copy_super doesn't transfer.
    for ca in fs.online_members() {
        // copied: printing it wants no sb_lock held
        let sb = bcachefs_kernel::sb::io::SbBuf::from_sb(
            fs.dev_sb(&fs.sb_lock(), &ca).expect("an online device's superblock").sb());
        print_sb(Some(&fs), sb.sb(), &cli, fields, field_only, print_default_fields);
    }

    Ok(())
}

fn print_sb(
    fs: Option<&bcachefs_kernel::fs::Fs>,
    sb: &bcachefs_kernel::format::Sb,
    cli: &ShowSuperCli,
    mut fields: SbFieldTypes,
    field_only: Option<SbFieldType>,
    print_default_fields: bool,
) {
    if print_default_fields {
        if sb.field::<SbFieldMembersV2>().is_some() {
            fields |= SbFieldType::members_v2;
        } else {
            fields |= SbFieldType::members_v1;
        }
        fields |= SbFieldType::errors;
    }

    let mut buf = Printbuf::new();
    buf.set_human_readable(true);
    crate::wrappers::sb_display::sb_to_text_with_names(&mut buf, fs, sb, cli.layout, fields, field_only);
    print!("{}", buf);
}

pub const CMD: super::CmdDef = typed_cmd!("show-super", "Print superblock information", ShowSuperCli, cmd_show_super);
