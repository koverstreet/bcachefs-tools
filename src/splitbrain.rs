//! Member devices whose history has diverged from the filesystem's.
//!
//! A stale device's history is a prefix of the filesystem's, and recovery
//! catches it up. A divergent one holds writes the filesystem never saw: the
//! histories are concurrent, nothing merges them, and somebody has to choose.
//! dev_in_fs() (fs/init/dev.rs) decides what diverged - device_splitbrain;
//! its other errors are other problems, left to the kernel - and has already
//! said so on stderr, ending in "Not using <dev>": what filter_dead() would
//! do, not what we do. This decides what to say.
//! It runs before [`crate::device_scan::filter_current_sbs`], whose
//! filter_dead() drops divergent devices as it drops removed ones, leaving a
//! short device count that reads as a missing disk.
//!
//! The other side is the newest superblock, as the kernel picks it - across a
//! fork that's arbitrary: a rescue image booted later is newer than the
//! filesystem the user wants. So it's only compared against, and with two
//! devices it's named, not called "the filesystem". The report leads with
//! timestamps, since "that's Tuesday's rescue boot" is how a person tells the
//! halves apart, then seqs, for how much happened on each side - and the
//! surviving side's belief about the device's seq, the vector clock in one
//! line. It names both ways out, whether or not anyone is there to ask: it's
//! also what the journal shows after a refused boot.
//!
//! The question is asked only on a terminal, not as a limitation: a
//! destructive choice is offered only where its evidence fits, and this
//! evidence doesn't fit the one line an agent or plymouth shows - offered
//! without it, people take the default. It's not an alarm, the report above
//! carrying the risk. Continuing needs an explicit `c`: `y` typed from habit
//! is asked again. It erases nothing - the diverged devices are left out of
//! this mount, untouched - which is what makes it askable; rejoining one
//! needs a mounted filesystem, so it's left to the user. A device arriving
//! doesn't un-diverge anything, so nothing watches for one.

use std::path::PathBuf;

use anyhow::Result;
use log::warn;

use bcachefs_kernel::util::prompt::{fs_name, Choice, Prompt, Question, Reply, NO_ONE_TO_ASK, PROMPT_TIMEOUT};
use bcachefs_kernel::errcode::Errcode;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::init::dev::{dev_in_fs, SbHandle};
use bcachefs_kernel::fs::newest;
use bcachefs_kernel::sb::members;
use bcachefs_kernel::util::DateTime;

pub struct Divergent {
    path:         PathBuf,
    dev_idx:      u8,
    seq:          u64,
    write_time:   u64,
    believed_seq: Option<u64>,
}

fn newest_sb(sbs: &[(PathBuf, SbHandle)]) -> Option<usize> {
    newest(sbs.iter().map(|(_, h)| h.sb()))
}

pub fn find(sbs: &[(PathBuf, SbHandle)], opts: &OptsGiven) -> Vec<Divergent> {
    let Some(best_idx) = newest_sb(sbs) else {
        return Vec::new();
    };

    let best = &sbs[best_idx].1;
    let best_members = members::members_v2(best.sb());

    sbs.iter().enumerate()
        .filter(|&(i, _)| i != best_idx)
        .filter(|(_, (_, h))| dev_in_fs(best.sb(), Some(best.bdev()), h, opts.no_splitbrain_check_or_default())
            .is_err_and(|e| e.matches(Errcode::device_splitbrain)))
        .map(|(_, (path, h))| {
            let sb = h.sb();
            Divergent {
                path:         path.clone(),
                dev_idx:      sb.dev_idx,
                seq:          sb.seq.get(),
                write_time:   sb.write_time.get(),
                believed_seq: best_members.as_ref()
                    .and_then(|m| m.get(sb.dev_idx as u32))
                    .map(|m| m.seq.get())
                    .filter(|&seq| seq != 0),
            }
        })
        .collect()
}

pub fn report(sbs: &[(PathBuf, SbHandle)], divergent: &[Divergent]) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    let n = divergent.len();
    let plural = if n == 1 { "device has" } else { "devices have" };
    let other = other_side(sbs, divergent);

    let _ = writeln!(out, "Split brain: {n} {plural} writes {other} never saw.");

    for d in divergent {
        let _ = writeln!(out, "\n  {} (device {}) last written {}, seq {}",
                         d.path.display(), d.dev_idx, DateTime(d.write_time as i64), d.seq);
        if let Some(seq) = d.believed_seq {
            let _ = writeln!(out, "      {other} believed it to be at seq {seq}");
        }
    }

    if let Some(i) = newest_sb(sbs) {
        let best = sbs[i].1.sb();
        let _ = writeln!(out, "\n  {other} last written {}, seq {}.",
                         DateTime(best.write_time.get() as i64), best.seq.get());
    }

    let _ = writeln!(out, "\nBoth sides hold real data and nothing can merge them, so continuing \
                           with one leaves the other's writes behind.\n");
    for d in divergent {
        let _ = writeln!(out, "  To continue with {}'s history instead, mount naming only its devices.",
                         d.path.display());
    }
    let _ = writeln!(out, "  To rejoin a diverged device once mounted: `bcachefs device remove` it \
                           and add it back, which rewrites it and discards what it holds.");
    out
}

pub fn ask(sb: &SbHandle) -> Result<bool> {
    let Some(p) = Prompt::detect() else {
        warn!("{NO_ONE_TO_ASK}: cannot ask which history to continue with; refusing");
        return Ok(false);
    };

    if !matches!(p, Prompt::Stdin) {
        warn!("cannot show two histories through a one-line prompt; refusing");
        return Ok(false);
    }

    Ok(matches!(p.put(&Question {
        prompt:  &format!("Continue with {}'s surviving history?", fs_name(sb.sb())),
        choices: CHOICES,
        silence: Some(false),
        alarm:   false,
        uuid:    sb.sb().uuid(),
        timeout: Some(PROMPT_TIMEOUT),
    }, None)?, Reply::Answer(true)))
}

const CHOICES: &[Choice<bool>] = &[
    Choice { key: 'c', aliases: &["continue"], short: "continue",
             blurb: "continue, leaving the diverged device(s) out of this mount",
             answer: true },
    Choice { key: 'n', aliases: &["no"], short: "",
             blurb: "don't mount", answer: false },
];

fn other_side(sbs: &[(PathBuf, SbHandle)], divergent: &[Divergent]) -> String {
    match (sbs.len() - divergent.len(), newest_sb(sbs)) {
        (1, Some(i)) => sbs[i].0.display().to_string(),
        _ => "the rest of the filesystem".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn parse(reply: &str) -> Option<bool> {
        Question {
            prompt: "", choices: CHOICES,
            silence: Some(false), alarm: false, uuid: Uuid::nil(), timeout: None,
        }.parse(reply)
    }

    #[test]
    fn only_an_explicit_c_continues() {
        for yes in ["c", "C", "continue", "Continue", " c ", "c\n"] {
            assert_eq!(parse(yes), Some(true), "{yes:?} should continue");
        }
        for no in ["", " ", "n", "N", "no"] {
            assert_eq!(parse(no), Some(false), "{no:?} must not continue");
        }
        for unknown in ["y", "Y", "yes", "f", "very", "cc", "x"] {
            assert_eq!(parse(unknown), None, "{unknown:?} must be asked again");
        }
    }
}
