use anyhow::{bail, Result};
use bcachefs_kernel::errcode::Errcode;
use bcachefs_kernel::format::{DegradedAction, ErrorAction};
use bcachefs_kernel::opts::{FsckErrOpt, Opt, OptType, OptFlags, OptValue, OptsGiven};
use bcachefs_kernel::util::Printbuf;
use clap::{Arg, ArgAction, ArgMatches};

/// How the tools open a filesystem, by what they want of it: presets of the
/// mount options, a command's own over them as `OptsGiven { .., ..PRESET }`,
/// or applied over the user's with apply().
pub mod preset {
    use super::*;

    /// To edit it offline - its superblock, its members - never to run it.
    pub const NEVER_START: OptsGiven = OptsGiven {
        nostart: Some(true), will_not_start: Some(true), ..OptsGiven::NONE
    };

    /// To look at, while it may be in use: not held exclusively, nothing
    /// written.
    pub const INSPECT: OptsGiven = OptsGiven {
        noexcl: Some(true), nochanges: Some(true), ..OptsGiven::NONE
    };

    /// To read, however damaged: read-only, without recovery, with any devices
    /// missing, errors passed over.
    pub const READ_OFFLINE: OptsGiven = OptsGiven {
        read_only: Some(true), norecovery: Some(true), degraded: Some(DegradedAction::very),
        errors: Some(ErrorAction::continue_),
        ..INSPECT
    };

    /// To read its journal: all of it, and only it, kept - what's wrong in it
    /// fixed in memory as it's read.
    pub const READ_JOURNAL: OptsGiven = OptsGiven {
        fix_errors: Some(FsckErrOpt::yes),
        retain_recovery_info: Some(true), read_journal_only: Some(true), read_entire_journal: Some(true),
        ..READ_OFFLINE
    };
}

/// Leak a String to get a &'static str. Used for Clap args built at
/// runtime — allocated once at startup, lives for the process.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The options matching flag_filter, but not hidden ones.
pub fn opts_with(flag_filter: OptFlags) -> impl Iterator<Item = &'static dyn Opt> {
    bcachefs_kernel::opts::OPTS.iter().copied()
        .filter(move |o| o.flags().intersects(flag_filter) && !o.flags().intersects(OptFlags::hidden))
}

/// An option --@name, and --@name with dashes for underscores.
pub fn long_arg(name: &'static str) -> Arg {
    let arg = Arg::new(name).long(name);
    if name.contains('_') {
        arg.visible_alias(leak(name.replace('_', "-")))
    } else {
        arg
    }
}

/// Build Clap arguments from the options matching flag_filter: each kept every
/// time it's given, for option_occurrences().
///
/// `allow_remove` adds "-" as an accepted value for choice-typed (BCH_OPT_STR)
/// options — the sentinel set-file-option uses to delete a per-file option.
/// Without it, clap's choice validation rejects "-" before the command sees it.
/// Commands with no removal semantics (set-option, device add) pass false.
pub fn option_args(flag_filter: OptFlags, allow_remove: bool) -> Vec<Arg> {
    let mut args = Vec::new();

    for opt in opts_with(flag_filter) {
        let name = opt.name();
        let mut arg = long_arg(name).action(ArgAction::Append);

        if let Some(h) = opt.help() {
            arg = arg.help(h);
        }

        match opt.ty() {
            OptType::Bool => {
                arg = arg.num_args(0..=1)
                         .default_missing_value("1")
                         .require_equals(true);

                // A value, "0", so that each one given has its index
                let dashes = name.replace('_', "-");
                let no_name = leak(format!("no{name}"));
                args.push(Arg::new(no_name)
                    .long(no_name)
                    .aliases([format!("no_{name}"), format!("no{dashes}"), format!("no-{dashes}")]
                             .into_iter().filter(|a| a != no_name).map(leak))
                    .num_args(0)
                    .default_missing_value("0")
                    .action(ArgAction::Append)
                    .hide(true));
            }
            OptType::Str(choices) => {
                let mut choices = choices.to_vec();
                if !choices.is_empty() {
                    if allow_remove {
                        choices.push("-");
                    }
                    arg = arg.value_parser(choices);
                }
            }
            OptType::Bitfield(_) => {
                if let Some(h) = opt.hint() {
                    arg = arg.value_name(h);
                }
                arg = arg.allow_hyphen_values(true);
            }
            _ => {
                if let Some(h) = opt.hint() {
                    arg = arg.value_name(h);
                }
            }
        }

        args.push(arg);
    }

    args
}

/// Arg @id's values in @m, each with its index: clap's count of where on the
/// command line it was, which orders every argument's values.
pub fn occurrences<'a, T: Clone + Send + Sync + 'static>(m: &'a ArgMatches, id: &str)
    -> impl Iterator<Item = (usize, &'a T)>
{
    m.indices_of(id).into_iter().flatten().zip(m.get_many::<T>(id).into_iter().flatten())
}

/// The options option_args() gave @matches, every time each was given, with
/// its value and index, in command line order.
pub fn option_occurrences(m: &ArgMatches, flag_filter: OptFlags) -> Vec<(usize, &'static dyn Opt, String)> {
    let mut ret: Vec<_> = opts_with(flag_filter).flat_map(|opt| {
        let no = matches!(opt.ty(), OptType::Bool).then(|| format!("no{}", opt.name()));
        occurrences::<String>(m, opt.name())
            .chain(no.iter().flat_map(|no| occurrences::<String>(m, no)))
            .map(move |(i, v)| (i, opt, v.clone()))
            .collect::<Vec<_>>()
    }).collect();
    ret.sort_by_key(|o| o.0);
    ret
}

/// The options option_args() gave @matches, with their values, in command line
/// order.
pub fn options_from_matches(m: &ArgMatches, flag_filter: OptFlags) -> Vec<(&'static dyn Opt, String)> {
    option_occurrences(m, flag_filter).into_iter().map(|(_, opt, v)| (opt, v)).collect()
}

/// @val_str, parsed, as option @opt in @opts: Ok(false) if it needs a
/// superblock to resolve against - a label, a target - for the caller to keep
/// as a string.
pub(crate) fn set_opt_val(opts: &mut OptsGiven, opt: &dyn Opt, val_str: &str) -> Result<bool> {
    match parse_opt_val(opt, val_str)? {
        Some(v) => {
            opts.set_value(v);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Parse a bcachefs option value string using the option table.
///
/// Returns:
///   `Ok(None)` — option needs an open filesystem, should be deferred
///   `Ok(Some(v))` — parsed value, ready to set with `Opts::set_value()`
///   `Err(...)` — parse error
pub(crate) fn parse_opt_val(
    opt: &dyn Opt,
    val_str: &str,
) -> Result<Option<OptValue>> {
    let mut err = Printbuf::new();
    match opt.parse(None, Some(val_str.as_bytes()), Some(&mut err)) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e == Errcode::option_needs_open_fs.into() => Ok(None),
        Err(_) => {
            let msg = err.as_str();
            if msg.is_empty() {
                bail!("invalid option: {}", val_str);
            }
            bail!("invalid option: {}", msg);
        }
    }
}
