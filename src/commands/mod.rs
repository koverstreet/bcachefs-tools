// commands/mod.rs — command table, dispatch, and help
//
// Single source of truth: COMMAND_GROUPS defines every command.
// Each command module exports its CmdDef(s). This file groups them.

use std::process::ExitCode;

use crate::wrappers::sysfs::DeviceNameMode;

// ── Command table types (must precede mod declarations for macro access) ──

pub struct CmdDef {
    pub name:    &'static str,
    pub about:   &'static str,
    pub aliases: &'static [&'static str],
    pub kind:    CmdKind,
}

pub enum CmdKind {
    Typed {
        cmd: fn() -> clap::Command,
        run: fn(Vec<String>) -> ExitCode,
    },
    Raw {
        run: fn(Vec<String>) -> ExitCode,
    },
    Group {
        children: &'static [&'static CmdDef],
    },
}

pub struct GroupDef {
    pub heading:  &'static str,
    pub commands: &'static [&'static CmdDef],
}

#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub struct DeviceNameArgs {
    /// Show mapper names for dm-multipath devices when available
    #[arg(long = "mapper-names")]
    pub mapper_names: bool,
}

impl DeviceNameArgs {
    pub fn name_mode(self) -> DeviceNameMode {
        DeviceNameMode::from_mapper_names(self.mapper_names)
    }
}

/// Define a typed command (clap-parsed args).
#[macro_export]
macro_rules! typed_cmd {
    ($name:literal, $about:literal, $cli:ty, $handler:expr) => {
        typed_cmd!($name, $about, aliases: [], $cli, $handler)
    };
    ($name:literal, $about:literal, aliases: [$($alias:literal),*], $cli:ty, $handler:expr) => {{
        fn __cmd() -> clap::Command { <$cli as clap::CommandFactory>::command() }
        fn __run(argv: Vec<String>) -> std::process::ExitCode {
            use std::process::Termination;
            $handler(<$cli as clap::Parser>::parse_from(argv)).report()
        }
        $crate::commands::CmdDef {
            name: $name, about: $about, aliases: &[$($alias),*],
            kind: $crate::commands::CmdKind::Typed { cmd: __cmd, run: __run },
        }
    }};
}

/// Define a command whose clap Command @cmd builds at runtime - one with the
/// opts table's options: @handler gets its matches.
#[macro_export]
macro_rules! built_cmd {
    ($name:literal, $about:literal, $cmd:expr, $handler:expr) => {
        built_cmd!($name, $about, aliases: [], $cmd, $handler)
    };
    ($name:literal, $about:literal, aliases: [$($alias:literal),*], $cmd:expr, $handler:expr) => {{
        fn __cmd() -> clap::Command { $cmd }
        fn __run(argv: Vec<String>) -> std::process::ExitCode {
            use std::process::Termination;
            $handler(__cmd().get_matches_from(argv)).report()
        }
        $crate::commands::CmdDef {
            name: $name, about: $about, aliases: &[$($alias),*],
            kind: $crate::commands::CmdKind::Typed { cmd: __cmd, run: __run },
        }
    }};
}

/// Define a raw command (manual arg parsing).
#[macro_export]
macro_rules! raw_cmd {
    ($name:literal, $about:literal, $handler:expr) => {{
        fn __run(argv: Vec<String>) -> std::process::ExitCode {
            use std::process::Termination;
            $handler(argv).report()
        }
        $crate::commands::CmdDef {
            name: $name, about: $about, aliases: &[],
            kind: $crate::commands::CmdKind::Raw { run: __run },
        }
    }};
}

// ── Subcommand modules ───────────────────────────────────────────────

pub mod attr;
pub mod completions;
pub mod counters;
pub mod damage;
pub mod data_read;
pub mod device;
pub mod dump;
pub mod format;
pub mod format_util;
pub mod fs_failure_domains;
pub mod fs_usage;
pub mod generator;
pub mod fsck;
pub mod fusemount;
pub mod image;
pub mod key;
pub mod kill_btree_node;
pub mod kvdb;
pub mod journal_rewind_info;
pub mod list;
pub mod list_journal;
pub mod migrate;
pub mod mount;
pub mod opts;
pub mod reconcile;
pub mod recover_super;
pub mod recovery_pass;
pub mod scrub;
pub mod set_uuid;
pub mod set_option;
pub mod strip_alloc;
pub mod subvolume;
pub mod super_cmd;
pub mod timestats;
pub mod top;
pub mod unpoison;
pub mod wait_devices;

// ── Dispatch and help ────────────────────────────────────────────────

impl CmdDef {
    pub fn dispatch(&self, argv: Vec<String>) -> ExitCode {
        self.dispatch_with_path(argv, format!("bcachefs {}", self.name))
    }

    fn dispatch_with_path(&self, mut argv: Vec<String>, command_path: String) -> ExitCode {
        match &self.kind {
            CmdKind::Typed { run, .. } => {
                if !argv.is_empty() {
                    argv[0] = command_path;
                }
                run(argv)
            }
            CmdKind::Raw { run } => run(argv),
            CmdKind::Group { children } => {
                // argv[0] is the group name, argv[1] is the subcommand
                let subcmd = argv.get(1).map(|s| s.as_str());
                for child in *children {
                    if subcmd == Some(child.name) ||
                       child.aliases.iter().any(|a| subcmd == Some(*a)) {
                        return child.dispatch_with_path(
                            argv[1..].to_vec(),
                            format!("{} {}", command_path, child.name),
                        );
                    }
                }
                println!("bcachefs {} - {}", self.name, self.about);
                println!("Usage: bcachefs {} <COMMAND>\n", self.name);
                println!("Commands:");
                for child in *children {
                    println!("  {:<26}{}", child.name, child.about);
                }
                if matches!(subcmd, Some("--help" | "-h" | "help") | None) {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
        }
    }

    pub fn clap_command(&self) -> clap::Command {
        match &self.kind {
            CmdKind::Typed { cmd, .. } => cmd().name(self.name).about(self.about),
            CmdKind::Raw { .. } => clap::Command::new(self.name).about(self.about),
            CmdKind::Group { children } => {
                let mut cmd = clap::Command::new(self.name).about(self.about);
                for child in *children {
                    cmd = cmd.subcommand(child.clap_command());
                }
                cmd
            }
        }
    }

    fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }
}

pub fn dispatch(name: &str, argv: Vec<String>) -> Option<ExitCode> {
    for group in COMMAND_GROUPS {
        for cmd in group.commands {
            if cmd.matches(name) {
                return Some(cmd.dispatch(argv));
            }
        }
    }
    None
}

pub fn build_cli() -> clap::Command {
    let mut cmd = clap::Command::new("bcachefs");
    for group in COMMAND_GROUPS {
        for def in group.commands {
            cmd = cmd.subcommand(def.clap_command());
        }
    }
    cmd
}

pub fn defers_shrinkers(name: &str) -> bool {
    name == "mount" || name == "fusemount"
}

// ── Cross-module groups (assembled here) ─────────────────────────────

static FS_CMD: CmdDef = CmdDef {
    name: "fs", about: "Manage a running filesystem", aliases: &[],
    kind: CmdKind::Group { children: &[&fs_usage::CMD, &fs_failure_domains::CMD, &top::CMD, &timestats::CMD] },
};

// ── Version (no module, trivial) ─────────────────────────────────────

static VERSION_CMD: CmdDef = {
    fn __run(_argv: Vec<String>) -> ExitCode {
        println!("{}", option_env!("BCACHEFS_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")));
        ExitCode::SUCCESS
    }
    CmdDef { name: "version", about: "Display version", aliases: &[],
             kind: CmdKind::Raw { run: __run } }
};

// ── Command groups ───────────────────────────────────────────────────

pub const COMMAND_GROUPS: &[GroupDef] = &[
    GroupDef { heading: "Superblock commands", commands: &[
        &format::CMD, &super_cmd::CMD, &recover_super::CMD,
        &set_option::CMD, &set_uuid::CMD, &counters::CMD, &strip_alloc::CMD,
    ]},
    GroupDef { heading: "Images",                   commands: &[&image::CMD] },
    GroupDef { heading: "Mount",                    commands: &[
        &mount::CMD,
        &fusemount::CMD,
        &wait_devices::CMD,
        &generator::CMD,
    ]},
    GroupDef { heading: "Repair",                   commands: &[&fsck::CMD, &journal_rewind_info::CMD, &recovery_pass::CMD, &damage::CMD] },
    GroupDef { heading: "Running filesystem",       commands: &[&FS_CMD] },
    GroupDef { heading: "Devices",                  commands: &[&device::CMD] },
    GroupDef { heading: "Subvolumes and snapshots", commands: &[&subvolume::CMD] },
    GroupDef { heading: "Filesystem data",          commands: &[&reconcile::CMD, &scrub::CMD] },
    GroupDef { heading: "Encryption",               commands: &[&key::CMD_UNLOCK, &key::CMD_SET_PASSPHRASE, &key::CMD_REMOVE_PASSPHRASE] },
    GroupDef { heading: "Migrate",                  commands: &[&migrate::CMD_MIGRATE, &migrate::CMD_MIGRATE_SUPERBLOCK] },
    GroupDef { heading: "File options",             commands: &[&attr::CMD_SETATTR, &attr::CMD_GETATTR, &attr::CMD_REFLINK_PROPAGATE] },
    GroupDef { heading: "Debug", commands: &[
        &dump::CMD_DUMP, &dump::CMD_UNDUMP, &list::CMD, &list_journal::CMD,
        &kvdb::CMD, &kill_btree_node::CMD, &data_read::CMD, &unpoison::CMD,
    ]},
    GroupDef { heading: "Miscellaneous",            commands: &[&completions::CMD, &VERSION_CMD] },
];
