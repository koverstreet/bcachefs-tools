mod commands;
mod copy_fs;
mod degraded;
mod device_multipath;
mod device_scan;
mod fs_context;
mod key;
mod logging;
mod unlock_socket;
mod qcow2;
mod recovery_display;
mod splines;
mod splitbrain;
mod thread_with_file;
mod udev;
mod util;
mod wrappers;
pub mod http;
#[cfg(test)]
mod backtrace_test;
#[cfg(test)]
mod percpu_test;
#[cfg(test)]
mod select_test;
#[cfg(test)]
mod workqueue_test;

use std::process::ExitCode;

/// Read the running kernel's .config from /boot or /proc/config.gz.
fn read_kernel_config() -> Option<String> {
    // Try /boot/config-$(uname -r) first (most distros)
    let release = std::process::Command::new("uname").arg("-r")
        .output().ok()?;
    let release = std::str::from_utf8(&release.stdout).ok()?.trim();
    let path = format!("/boot/config-{release}");
    if let Ok(config) = std::fs::read_to_string(&path) {
        return Some(config);
    }

    // Fallback: /proc/config.gz (NixOS, CONFIG_IKCONFIG_PROC=y kernels)
    let output = std::process::Command::new("zcat")
        .arg("/proc/config.gz")
        .output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn kernel_config_has(config: &str, key: &str) -> bool {
    let needle = format!("{key}=y");
    config.lines().any(|l| l == needle)
}

/// Print warnings about kernel configuration issues that affect bcachefs.
/// Called before every command so users can't miss them.
fn check_kernel_warnings() {
    let Some(config) = read_kernel_config() else { return };

    if !kernel_config_has(&config, "CONFIG_RUST") {
        eprintln!("WARNING: kernel does not have CONFIG_RUST enabled; \
                   this will be required for bcachefs in the near future");
        eprintln!("         please alert your distribution or kernel developers \
                   if your kernel does not support CONFIG_RUST");
    }
}

/// Print main bcachefs usage, with commands grouped by category.
fn bcachefs_usage() {
    use commands::{CmdKind, COMMAND_GROUPS};

    println!("bcachefs - tool for managing bcachefs filesystems");
    println!("usage: bcachefs <command> [<args>]\n");

    for group in COMMAND_GROUPS {
        println!("{}:", group.heading);
        for cmd in group.commands {
            match &cmd.kind {
                CmdKind::Group { children } => {
                    for child in *children {
                        let full = format!("{} {}", cmd.name, child.name);
                        println!("  {full:<26}{}", child.about);
                    }
                }
                _ => println!("  {:<26}{}", cmd.name, cmd.about),
            }
        }
        println!();
    }
}


fn escape_latex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // --- is an em-dash in prose: leave intact
        if b.get(i) == Some(&b'-') && b.get(i+1) == Some(&b'-') && b.get(i+2) == Some(&b'-') {
            out.push_str("---");
            i += 3;
            continue;
        }
        // -- in text mode becomes an en-dash; break ligature with empty group
        if b.get(i) == Some(&b'-') && b.get(i+1) == Some(&b'-') {
            out.push_str("-{}-");
            i += 2;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        match ch {
            '_' => out.push_str("\\_"),
            '#' => out.push_str("\\#"),
            '%' => out.push_str("\\%"),
            '&' => out.push_str("\\&"),
            '$' => out.push_str("\\$"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '~' => out.push_str("\\textasciitilde{}"),
            '^' => out.push_str("\\textasciicircum{}"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    out
}

/// Convert long_about text to LaTeX: escape special chars, convert
/// `<<sec:LABEL>>` to `Section~\ref{sec:LABEL}`, and preserve paragraph breaks.
fn about_to_latex(text: &str) -> String {
    use std::fmt::Write;

    let mut result = String::new();
    for para in text.split("\n\n") {
        if !result.is_empty() {
            result.push('\n');
        }
        let escaped = escape_latex(para.trim());
        // Convert <<sec:label>> cross-references
        let mut s = escaped.as_str();
        while let Some(start) = s.find("<<") {
            result.push_str(&s[..start]);
            let rest = &s[start + 2..];
            if let Some(end) = rest.find(">>") {
                let label = &rest[..end];
                write!(result, "Section~\\ref{{{label}}}").unwrap();
                s = &rest[end + 2..];
            } else {
                result.push_str("<<");
                s = rest;
            }
        }
        result.push_str(s);
        result.push('\n');
    }
    result
}

/// Generate doc/generated/cli-reference.tex from the clap command tree.
fn generate_cli_doc() -> ExitCode {
    use std::fmt::Write;
    use std::path::Path;

    let cmd = commands::build_cli();
    let mut out = String::new();

    for group in commands::COMMAND_GROUPS {
        writeln!(out, "\\subsection{{{}}}", group.heading).unwrap();

        // Emit group-level long_about as intro text
        for def in group.commands {
            if let Some(sub) = cmd.find_subcommand(def.name) {
                if sub.get_subcommands().count() > 0 {
                    if let Some(long_about) = sub.get_long_about() {
                        writeln!(out).unwrap();
                        write!(out, "{}", about_to_latex(&long_about.to_string())).unwrap();
                    }
                }
            }
        }

        writeln!(out, "\\begin{{description}}").unwrap();

        for def in group.commands {
            let Some(sub) = cmd.find_subcommand(def.name) else { continue };
            let children: Vec<_> = sub.get_subcommands()
                .filter(|c| c.get_name() != "help")
                .collect();

            if !children.is_empty() {
                for child in children {
                    let full = format!("bcachefs {} {}", def.name, child.get_name());
                    write!(out, "\\item[{{\\tt {}}}]", escape_latex(&full)).unwrap();

                    let aliases: Vec<_> = child.get_visible_aliases().collect();
                    if !aliases.is_empty() {
                        let alias_str = aliases.into_iter()
                            .map(|a| format!("{{\\tt {}}}", escape_latex(a)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        write!(out, " (alias: {alias_str})").unwrap();
                    }

                    let about = child.get_about().map(|s| s.to_string());
                    let long_about = child.get_long_about().map(|s| s.to_string());

                    if let Some(ref text) = about {
                        writeln!(out, " {}", escape_latex(text)).unwrap();
                    } else {
                        writeln!(out).unwrap();
                    }
                    if let Some(ref text) = long_about {
                        writeln!(out).unwrap();
                        write!(out, "{}", about_to_latex(text)).unwrap();
                    }
                }
            } else {
                let full = format!("bcachefs {}", def.name);
                write!(out, "\\item[{{\\tt {}}}]", escape_latex(&full)).unwrap();

                if !def.aliases.is_empty() {
                    let alias_str = def.aliases.iter()
                        .map(|a| format!("{{\\tt {}}}", escape_latex(a)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(out, " (alias: {alias_str})").unwrap();
                }

                let about = sub.get_about().map(|s| s.to_string());
                let long_about = sub.get_long_about().map(|s| s.to_string());

                if let Some(ref text) = about {
                    writeln!(out, " {}", escape_latex(text)).unwrap();
                } else {
                    writeln!(out).unwrap();
                }
                if let Some(ref text) = long_about {
                    writeln!(out).unwrap();
                    write!(out, "{}", about_to_latex(text)).unwrap();
                }
            }
        }

        writeln!(out, "\\end{{description}}").unwrap();
        writeln!(out).unwrap();
    }

    let dir = Path::new("doc/generated");
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("error creating {}: {e}", dir.display());
        return ExitCode::FAILURE;
    }

    let tables = [("cli-reference", out), ("opts-table", opts_table()),
                  ("upgrade-downgrade", upgrade_downgrade_table())];
    for (key, text) in tables.into_iter().chain(enum_lists()) {
        let path = dir.join(format!("{key}.tex"));
        if let Err(e) = std::fs::write(&path, &text) {
            eprintln!("error writing {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
        eprintln!("wrote {}", path.display());
    }
    ExitCode::SUCCESS
}

/// The options reference, from the options table: those that may be set -
/// not hidden, not internal plumbing set only by the code.
fn opts_table() -> String {
    use bcachefs_kernel::opts::{OptShowFlags, OptType, DEFAULTS, OPTS};
    use bcachefs_kernel::util::Printbuf;
    use bcachefs_kernel::opts::OptFlags as f;
    use std::fmt::Write;

    let scopes = [(f::fs, "fs"), (f::format, "format"), (f::mount, "mount"),
                  (f::runtime, "runtime"), (f::device, "device"), (f::inode, "inode")];

    let mut out = String::new();
    out.push_str("% Generated from the options table by bcachefs _doc_gen - do not edit\n\n");
    out.push_str("\\small\n\\begin{description}\n");

    for opt in OPTS {
        let scope: Vec<_> = scopes.iter().filter(|(s, _)| opt.has(*s)).map(|(_, n)| *n).collect();
        if scope.is_empty() || opt.has(f::hidden) || opt.has(f::nodoc) {
            continue;
        }

        let ty = match opt.ty() {
            OptType::Bool => None,
            OptType::Uint => Some("uint"),
            OptType::Str(_) => Some("str"),
            OptType::Bitfield(_) => Some("bitfield"),
            OptType::Fn => Some("fn"),
        };
        let v = DEFAULTS.get(opt);
        let default = match opt.ty() {
            OptType::Bool => (if v.as_bool() == Some(true) { "true" } else { "false" }).to_string(),
            _ => {
                let mut p = Printbuf::new();
                v.to_text(&mut p, None, None, OptShowFlags::empty());
                p.as_str().to_string()
            }
        };

        writeln!(out, "\\label{{opt:{}}}\\item[\\texttt{{{}}}] \\hfill \\\\",
                 opt.name().replace('_', "-"), escape_latex(opt.name())).unwrap();
        write!(out, "\t\\textit{{{}}}", scope.join(", ")).unwrap();
        if let Some(ty) = ty {
            write!(out, " \\quad {ty}").unwrap();
        }
        if !default.is_empty() && default != "0" {
            write!(out, " \\quad default: {}", escape_latex(&default)).unwrap();
        }
        writeln!(out, " \\\\").unwrap();

        let help: Vec<_> = opt.help().unwrap_or_default().split_whitespace().collect();
        if !help.is_empty() {
            writeln!(out, "\t{}", escape_latex(&help.join(" "))).unwrap();
        }
        out.push('\n');
    }

    out.push_str("\\end{description}\n\\normalsize\n");
    out
}

/// A doc's leading `YYYY-MM: ` is its date; @notes None leaves an entry out.
fn enum_list<T: bcachefs_kernel::util::names::Names>(
    key:     &str,
    default: Option<T>,
    doc:     Option<fn(T) -> &'static str>,
    version: impl Fn(T) -> Option<String>,
    notes:   impl Fn(T) -> Option<Vec<&'static str>>,
) -> String {
    use std::fmt::Write;

    let mut out = String::from("\\begin{description}\n");
    for (&v, &name) in T::VALUES.iter().zip(T::NAMES) {
        let Some(notes) = notes(v) else { continue };

        let doc = doc.map(|d| d(v).lines().map(str::trim).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        let (date, doc) = match doc.split_once(": ") {
            Some((d, rest)) if d.len() == 7 && d.char_indices()
                .all(|(i, c)| if i == 4 { c == '-' } else { c.is_ascii_digit() }) => (Some(d), rest),
            _ => (None, doc.as_str()),
        };

        write!(out, "\\label{{{key}:{name}}}\\item[{{\\tt {}}}]", escape_latex(name)).unwrap();
        if default == Some(v) {
            out.push_str(" (default)");
        }
        match (version(v), date.filter(|_| key == "metadata-versions")) {
            (Some(v), Some(d)) => write!(out, " \\textit{{({v}, {d})}}").unwrap(),
            (Some(v), None)    => write!(out, " \\textit{{({v})}}").unwrap(),
            (None, Some(d))    => write!(out, " \\textit{{({d})}}").unwrap(),
            (None, None)       => {}
        }
        if !doc.is_empty() {
            write!(out, " {}", escape_latex(doc)).unwrap();
        }
        if !notes.is_empty() {
            write!(out, " \\textit{{({})}}", notes.join(", ")).unwrap();
        }
        out.push('\n');
    }
    out.push_str("\\end{description}\n");
    out
}

fn enum_lists() -> Vec<(&'static str, String)> {
    use bcachefs_kernel::format::{Btree, BtreeFlags, BkeyType, CompressionOpt, CsumOpt, ErrorAction,
                                  JsetEntryType, MetadataVersion, SbFieldType, StrHashOpt};
    use bcachefs_kernel::init::passes_format::{PassFlags, RecoveryPass};
    use bcachefs_kernel::sb::counters_format::PersistentCounter;
    use bcachefs_kernel::util::time_stats::TimeStat;

    fn none<T>(_: T) -> Option<String> { None }
    fn plain<T>(_: T) -> Option<Vec<&'static str>> { Some(Vec::new()) }

    let btree_notes = |b: Btree| {
        let f = b.flags();
        let mut n = Vec::new();
        if f.contains(BtreeFlags::snapshots) {
            n.push("snapshot-aware");
        } else if f.contains(BtreeFlags::snapshot_field) {
            n.push("snapshot-field");
        }
        if f.contains(BtreeFlags::extents) {
            n.push("extent-based");
        }
        if f.contains(BtreeFlags::write_buffer) {
            n.push("write-buffered");
        }
        Some(n)
    };
    let pass_notes = |p: RecoveryPass| {
        let w = p.when();
        (!w.contains(PassFlags::SILENT)).then(|| [(PassFlags::ALWAYS, "always"), (PassFlags::FSCK, "fsck"),
                                                  (PassFlags::ONLINE, "online"), (PassFlags::ALLOC, "alloc"),
                                                  (PassFlags::NODEFER, "nodefer")]
            .into_iter().filter(|(f, _)| w.contains(*f)).map(|(_, n)| n).collect())
    };

    vec![
        ("error-actions",     enum_list("error-actions", Some(ErrorAction::fix_safe), Some(ErrorAction::doc), none, plain)),
        ("csum-opts",         enum_list("csum-opts", Some(CsumOpt::crc32c), None, none, plain)),
        ("compression-opts",  enum_list("compression-opts", Some(CompressionOpt::none), None, none, plain)),
        ("str-hash-opts",     enum_list("str-hash-opts", Some(StrHashOpt::siphash), None, none, plain)),
        ("btree-ids",         enum_list("btree-ids", None, Some(Btree::doc), none, btree_notes)),
        ("time-stats",        enum_list("time-stats", None, Some(TimeStat::doc), none, plain)),
        ("sb-fields",         enum_list("sb-fields", None, Some(SbFieldType::doc), none, plain)),
        ("jset-entry-types",  enum_list("jset-entry-types", None, Some(JsetEntryType::doc), none, plain)),
        ("counters",          enum_list("counters", None, Some(PersistentCounter::doc), none, plain)),
        ("bkey-types",        enum_list("bkey-types", None, Some(BkeyType::doc), none, plain)),
        ("metadata-versions", enum_list("metadata-versions", None, Some(MetadataVersion::doc),
                                        |v: MetadataVersion| Some(format!("{}.{}", v.major(), v.minor())), plain)),
        ("recovery-passes",   enum_list("recovery-passes", None, Some(RecoveryPass::doc), none, pass_notes)),
    ]
}

fn upgrade_downgrade_table() -> String {
    use bcachefs_kernel::sb::downgrade::TABLES;
    use std::fmt::Write;

    let mut out = String::new();
    out.push_str("% Generated from the upgrade and downgrade tables by bcachefs _doc_gen - do not edit\n\n");
    out.push_str("\\small\n");

    for (name, table) in TABLES {
        writeln!(out, "\\paragraph{{{name}}}").unwrap();
        out.push_str("\\begin{description}\n");

        for row in table.iter() {
            let mut passes: Vec<String> = row.passes.into_iter().map(|p| p.to_string()).collect();
            if row.all_fsck {
                passes.push("every fsck pass".into());
            }
            let why: Vec<_> = row.why.iter().map(|l| l.trim()).collect();

            writeln!(out, "\\item[\\texttt{{{}}}] \\hfill \\\\", escape_latex(&row.version.to_string())).unwrap();
            if !why.is_empty() {
                writeln!(out, "\t{} \\\\", escape_latex(&why.join(" "))).unwrap();
            }
            if !passes.is_empty() {
                writeln!(out, "\t\\textit{{passes:}} \\texttt{{{}}} \\\\", escape_latex(&passes.join(", "))).unwrap();
            }
            if !row.errors.is_empty() {
                let errors: Vec<String> = row.errors.iter().map(|e| e.to_string()).collect();
                writeln!(out, "\t\\textit{{fixed silently:}} \\texttt{{{}}}", escape_latex(&errors.join(", "))).unwrap();
            }
            out.push('\n');
        }

        out.push_str("\\end{description}\n\n");
    }

    out.push_str("\\normalsize\n");
    out
}

/*
 * Fatal-signal handler: print signal name and a unified backtrace via
 * dump_stack() (the backtrace crate, from the debug info), then
 * re-raise. SA_RESETHAND means our handler ran once and the default
 * disposition is restored, so re-raising terminates with the kernel's
 * default action (core dump if ulimit -c permits).
 *
 * Strictly speaking dump_stack() allocates, which isn't async-signal-safe.
 * In practice the failure paths that bring us here (NULL deref, assert,
 * illegal insn) aren't on malloc's call path, so this works reliably; if it
 * ever does deadlock, the user can SIGKILL and inspect the core file.
 */
extern "C" fn fatal_signal_handler(signo: core::ffi::c_int) {
    let name: &[u8] = match signo {
        libc::SIGSEGV => b"\nbcachefs: fatal SIGSEGV\n",
        libc::SIGILL  => b"\nbcachefs: fatal SIGILL\n",
        libc::SIGBUS  => b"\nbcachefs: fatal SIGBUS\n",
        libc::SIGFPE  => b"\nbcachefs: fatal SIGFPE\n",
        libc::SIGABRT => b"\nbcachefs: fatal SIGABRT\n",
        _             => b"\nbcachefs: fatal signal\n",
    };
    let _ = rustix::io::write(rustix::stdio::stderr(), name);

    bcachefs_kernel::util::backtrace::dump_stack();

    unsafe {
        libc::raise(signo);
        libc::_exit(128 + signo);
    }
}

fn install_fatal_signal_handlers() {
    let mut sa: libc::sigaction = unsafe { core::mem::zeroed() };
    sa.sa_sigaction = fatal_signal_handler as extern "C" fn(core::ffi::c_int) as libc::sighandler_t;
    sa.sa_flags = libc::SA_NODEFER | libc::SA_RESETHAND;
    unsafe { libc::sigemptyset(&mut sa.sa_mask) };

    for signo in [libc::SIGSEGV, libc::SIGILL, libc::SIGBUS, libc::SIGFPE, libc::SIGABRT] {
        unsafe { libc::sigaction(signo, &sa, core::ptr::null_mut()) };
    }
}

fn main() -> ExitCode {
    // panic = "abort" in Cargo.toml ensures Rust panics can't be swallowed
    // by catch_unwind; this installs handlers for SIGABRT/SIGSEGV/SIGILL/
    // SIGBUS/SIGFPE so a panic or fatal fault prints a unified backtrace
    // before the kernel core-dumps.
    install_fatal_signal_handlers();

    // The Rust runtime starts with SIGPIPE ignored, so writing to a closed
    // pipe returns EPIPE - which println! reports by panicking. Restore
    // SIG_DFL: `bcachefs list | head` should die silently like any other
    // CLI tool. Threads that write to sockets and must survive client
    // disconnects block SIGPIPE locally instead (see http.rs).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL); }

    let _ = bcachefs_kernel::os::debugfs::START_HTTP.set(http::start_lazy);

    let args: Vec<String> = std::env::args().collect();

    // Handle symlink invocations (mkfs.bcachefs, fsck.bcachefs, mount.bcachefs, etc.)
    //
    // These match on a substring, not the whole name, so a longer name
    // containing one of them lands on the wrong command: the systemd generator
    // is bcachefs-mount-generator and contains "mount". Test for it before the
    // arms it would collide with, and put any future name here rather than
    // choosing one that happens not to collide - the next person won't know
    // that was the reason.
    let symlink_cmd: Option<&str> = if args[0].contains("generator") {
        Some("systemd-generator")
    } else if args[0].contains("mkfs") {
        Some("format")
    } else if args[0].contains("fsck") {
        Some("fsck")
    } else if args[0].contains("mount.fuse") {
        Some("fusemount")
    } else if args[0].contains("mount") {
        Some("mount")
    } else {
        None
    };

    // Handle top-level help and missing command
    if symlink_cmd.is_none() {
        match args.get(1).map(|s| s.as_str()) {
            None => {
                println!("missing command");
                bcachefs_usage();
                return ExitCode::from(1);
            }
            Some("--help" | "-h" | "help") => {
                bcachefs_usage();
                return ExitCode::SUCCESS;
            }
            Some("_doc_gen") => return generate_cli_doc(),
            _ => {}
        }
    }

    let (cmd_name, argv) = if let Some(cmd) = symlink_cmd {
        let mut v = vec![cmd.to_string()];
        v.extend_from_slice(&args[1..]);
        (cmd, v)
    } else {
        (args[1].as_str(), args[1..].to_vec())
    };

    // fuse will call this after daemonizing, we can't create threads before
    // note that mount may invoke fusemount, via -t bcachefs.fuse
    if !commands::defers_shrinkers(cmd_name) {
        bcachefs_kernel::os::shrinker::linux_shrinkers_init();
    }

    check_kernel_warnings();

    match commands::dispatch(cmd_name, argv) {
        Some(code) => code,
        None => {
            println!("Unknown command {cmd_name}");
            bcachefs_usage();
            ExitCode::from(1)
        }
    }
}
