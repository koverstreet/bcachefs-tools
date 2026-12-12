use std::fmt::Write;

use anyhow::{bail, Result};
use bcachefs_kernel::errcode::Errcode;
use bcachefs_kernel::format::{DegradedAction, ErrorAction};
use bcachefs_kernel::opts::{opt_lookup, FsckErrOpt, Opt, OptType, OptFlags, OptValue, OptsGiven};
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
fn opts_with(flag_filter: OptFlags) -> impl Iterator<Item = &'static dyn Opt> {
    bcachefs_kernel::opts::OPTS.iter().copied()
        .filter(move |o| o.flags().intersects(flag_filter) && !o.flags().intersects(OptFlags::hidden))
}

/// Format usage text for bcachefs options matching the given flags.
///
/// `flags_all` bits must all be set, `flags_none` bits must not be set.
/// Returns a formatted multi-line string with option names, types, and help text.
pub fn opts_usage_str(flags_all: OptFlags, flags_none: OptFlags) -> String {
    const HELPCOL: usize = 32;
    let mut out = String::new();

    for opt in bcachefs_kernel::opts::OPTS {
        if !opt.flags().contains(flags_all) { continue }
        if opt.flags().intersects(flags_none) { continue }
        let name = opt.name();

        let mut col = 0;
        let s = if matches!(opt.ty(), OptType::Bool) {
            format!("      --{name}, --no{name}")
        } else {
            format!("      --{name}")
        };
        col += s.len();
        out.push_str(&s);

        match opt.ty() {
            OptType::Bool => {}
            OptType::Str(choices) => {
                out.push_str("=(");
                col += 2;
                for (j, ch) in choices.iter().enumerate() {
                    if j > 0 { out.push('|'); col += 1; }
                    out.push_str(ch);
                    col += ch.len();
                }
                out.push(')');
                col += 1;
            }
            _ => {
                if let Some(h) = opt.hint() {
                    let _ = write!(out, "={h}");
                    col += 1 + h.len();
                }
            }
        }

        if let Some(help) = opt.help() {
            for (j, line) in help.split('\n').enumerate() {
                if line.is_empty() && j > 0 { break; }
                // help text starts at HELPCOL - 1: wrap unless there's room
                // for at least one space before it
                if j > 0 || col >= HELPCOL - 1 {
                    out.push('\n');
                    col = 0;
                }
                while col < HELPCOL - 1 {
                    out.push(' ');
                    col += 1;
                }
                out.push_str(line);
                out.push('\n');
                col = 0;
            }
        } else {
            out.push('\n');
        }
    }

    out
}

/// Build Clap arguments from the options matching flag_filter.
///
/// `allow_remove` adds "-" as an accepted value for choice-typed (BCH_OPT_STR)
/// options — the sentinel set-file-option uses to delete a per-file option.
/// Without it, clap's choice validation rejects "-" before the command sees it.
/// Commands with no removal semantics (set-option, device add) pass false.
pub fn option_args(flag_filter: OptFlags, allow_remove: bool) -> Vec<Arg> {
    let mut args = Vec::new();

    for opt in opts_with(flag_filter) {
        let name = opt.name();
        let mut arg = Arg::new(name).long(name);

        if name.contains('_') {
            arg = arg.visible_alias(leak(name.replace('_', "-")));
        }

        if let Some(h) = opt.help() {
            arg = arg.help(h);
        }

        match opt.ty() {
            OptType::Bool => {
                arg = arg.num_args(0..=1)
                         .default_missing_value("1")
                         .require_equals(true)
                         .action(ArgAction::Set);

                let no_name = leak(format!("no{name}"));
                let mut no_arg = Arg::new(no_name)
                    .long(no_name)
                    .num_args(0)
                    .action(ArgAction::SetTrue)
                    .hide(true);

                if name.contains('_') {
                    no_arg = no_arg.alias(leak(format!("no{}", name.replace('_', "-"))))
                                   .alias(leak(format!("no-{}", name.replace('_', "-"))));
                } else {
                    no_arg = no_arg.alias(leak(format!("no-{name}")));
                }

                args.push(no_arg);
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

/// Look up a bcachefs option by name, handling --nooption negation for booleans.
/// Returns (opt, negated).
pub fn find_opt_negated(name: &str) -> Option<(&'static dyn Opt, bool)> {
    if let Some(opt) = opt_lookup(name) {
        return Some((opt, false));
    }
    let rest = name.strip_prefix("no_").or_else(|| name.strip_prefix("no"))?;
    let opt = opt_lookup(rest)?;
    matches!(opt.ty(), OptType::Bool).then_some((opt, true))
}

/// Option names matching the filter.
pub fn option_names(flag_filter: OptFlags) -> Vec<&'static str> {
    opts_with(flag_filter).map(|o| o.name()).collect()
}

/// Extract bcachefs option (name, value) pairs from ArgMatches.
pub fn options_from_matches(matches: &ArgMatches, flag_filter: OptFlags) -> Vec<(String, String)> {
    opts_with(flag_filter).filter_map(|opt| {
        let name = opt.name();
        let val = match matches.get_one::<String>(name) {
            Some(val) => val.clone(),
            None if matches!(opt.ty(), OptType::Bool) && matches.get_flag(&format!("no{name}")) => "0".into(),
            None => return None,
        };
        Some((name.to_string(), val))
    }).collect()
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
