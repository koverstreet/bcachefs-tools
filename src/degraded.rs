//! Answering degraded=ask.
//!
//! may_start() acts on degraded=yes and very and refuses the rest - right for
//! a kernel, with nobody to ask - and ask is the default, so a filesystem
//! missing a member is refused until we answer. We ask after the refusal, not
//! before the mount: whether the missing devices' data has another copy is the
//! kernel's to work out, against the devices it has, and its refusal says
//! which - insufficient_devices_data_intact or _lost. The degraded= that needs
//! is ours to choose; the user decides only whether to mount, read-only, or
//! not. Read-only, because a read-write mount re-replicates onto the
//! survivors, which can fill them, and salvaging what's left doesn't need it.
//!
//! A mount can be refused twice: may_start() checks metadata, against the
//! superblock's replicas entries, and recovery checks user data, against
//! accounting, after reading the journal. The second refusal is asked too, if
//! it's worse than what was answered.
//!
//! The question doesn't name the devices - may_start() has listed them. With
//! nobody to ask, it's logged and the mount refused. A missing member turning
//! up while it's asked settles it, and the mount scans again: its device list
//! is a device short. Members are counted by device, not path, so one found
//! twice - multipath, or udev and the scan both - can't stand in for one
//! that's missing. [`Ask`] holds no SbHandle across the mount: those are open
//! block devices, which the kernel opens itself. The answer is logged at
//! info: they just typed it, and the kernel's "with options:" line records
//! what was done.

use std::path::PathBuf;
use bcachefs_kernel::util::prompt::{fs_name, Choice, Prompt, Question, Reply, Watch, NO_ONE_TO_ASK, PROMPT_TIMEOUT};

use anyhow::Result;
use bcachefs_kernel::errcode::{BchError, Errcode};
use bcachefs_kernel::format::DegradedAction;
use bcachefs_kernel::opts::OptsGiven;
use bcachefs_kernel::init::dev::SbHandle;
use log::{info, warn};
use uuid::Uuid;

use crate::device_scan;

fn degraded_action(sbs: &[(PathBuf, SbHandle)], cli_opts: &OptsGiven) -> DegradedAction {
    if let Some(d) = cli_opts.degraded {
        return d;
    }

    sbs.first()
        .and_then(|(_, sb)| bcachefs_kernel::opts::opts_from_sb(sb.sb().as_unvalidated(),
                                                                &mut bcachefs_kernel::util::Printbuf::new()).ok())
        .map(|o| o.degraded_or_default())
        .unwrap_or(DegradedAction::ask)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Situation {
    DataIntact,
    DataLost,
}

impl Situation {
    fn of(err: &BchError) -> Option<Situation> {
        if err.matches(Errcode::insufficient_devices_data_intact) {
            Some(Situation::DataIntact)
        } else if err.matches(Errcode::insufficient_devices_data_lost) {
            Some(Situation::DataLost)
        } else {
            None
        }
    }

    fn mount_opt(self) -> &'static str {
        match self {
            Situation::DataIntact => "degraded=yes",
            Situation::DataLost   => "degraded=very",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    No,
    Yes,
    ReadOnly,
}

const CHOICES: &[Choice<Answer>] = &[
    Choice { key: 'y', aliases: &["yes"], short: "",
             blurb: "mount", answer: Answer::Yes },
    Choice { key: 'r', aliases: &["ro", "readonly"], short: "read-only",
             blurb: "mount read-only: nothing gets written or re-replicated",
             answer: Answer::ReadOnly },
    Choice { key: 'n', aliases: &["no"], short: "",
             blurb: "don't mount", answer: Answer::No },
];

pub enum Outcome {
    Mount {
        fs_opt:    &'static str,
        read_only: bool,
    },
    Rescan,
    No,
}

pub struct Ask {
    name:     String,
    uuid:     Uuid,
    missing:  usize,
    expected: usize,
    opts:     OptsGiven,
    use_udev: bool,
    answered: Option<Situation>,
}

impl Ask {
    pub fn new(sbs: &[(PathBuf, SbHandle)], cli_opts: &OptsGiven) -> Option<Ask> {
        let (_, first) = sbs.first()?;

        let expected = device_scan::expected_devices(sbs);
        let present  = device_scan::present_devices(sbs).len();

        if present >= expected
            || degraded_action(sbs, cli_opts) != DegradedAction::ask
        {
            return None;
        }

        Some(Ask {
            name:     fs_name(first.sb()),
            uuid:     first.sb().uuid(),
            missing:  expected - present,
            expected,
            opts:     *cli_opts,
            use_udev: cli_opts.mount_trusts_udev_or_default(),
            answered: None,
        })
    }

    fn question(&self, s: Situation) -> String {
        let stakes = match s {
            Situation::DataIntact =>
                "All your data is still readable, with less redundancy than it should have. Mount?",
            Situation::DataLost =>
                "Some of your data has no other copy, and reads of it will fail. Mount anyway?",
        };
        format!("Filesystem {} is missing {} of its {} devices. {stakes}",
                self.name, self.missing, self.expected)
    }

    fn to_ask(&self, err: &BchError) -> Option<Situation> {
        Situation::of(err).filter(|&s| self.answered.is_none_or(|a| s > a))
    }

    pub fn put(&mut self, err: &BchError) -> Result<Outcome> {
        let Some(s) = self.to_ask(err) else {
            return Ok(Outcome::No);
        };

        let q = self.question(s);

        let Some(p) = Prompt::detect() else {
            warn!("{q}\n{NO_ONE_TO_ASK}; refusing (mount -o {} to allow it)", s.mount_opt());
            return Ok(Outcome::No);
        };

        let mut dw = device_scan::DeviceWatch::new(self.uuid, &self.opts, self.use_udev);
        let watch = dw.as_mut().map(|d| d as &mut dyn Watch);

        let answer = match p.put(&Question {
            prompt:  &q,
            choices: CHOICES,
            silence: Some(Answer::No),
            alarm:   s == Situation::DataLost,
            uuid:    self.uuid,
            timeout: Some(PROMPT_TIMEOUT),
        }, watch)? {
            Reply::Answer(a) => a,
            Reply::Settled => {
                warn!("device turned up while asking; mounting normally");
                return Ok(Outcome::Rescan);
            }
            Reply::Unanswered => Answer::No,
        };

        if answer == Answer::No {
            return Ok(Outcome::No);
        }

        let read_only = answer == Answer::ReadOnly;

        info!("mounting {}with {}",
              if read_only { "read-only " } else { "" }, s.mount_opt());

        self.answered = Some(s);
        Ok(Outcome::Mount { fs_opt: s.mount_opt(), read_only })
    }
}

pub fn append_opt(fs_opts: Option<String>, opt: &str) -> String {
    match fs_opts {
        Some(o) if !o.is_empty() => format!("{o},{opt}"),
        _ => opt.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcachefs_kernel::util::errno::Errno;
    use bcachefs_kernel::util::Printbuf;

    fn q(prompt: &str) -> Question<'_, Answer> {
        Question {
            prompt, choices: CHOICES,
            silence: Some(Answer::No), alarm: false, uuid: Uuid::nil(), timeout: None,
        }
    }

    fn parse(reply: &str) -> Option<Answer> {
        q("").parse(reply)
    }

    #[test]
    fn append_opt_handles_absent_and_empty() {
        assert_eq!(append_opt(None, "degraded=yes"), "degraded=yes");
        assert_eq!(append_opt(Some(String::new()), "degraded=yes"), "degraded=yes");
        assert_eq!(append_opt(Some("ro".into()), "degraded=yes"), "ro,degraded=yes");
        assert_eq!(
            append_opt(Some("ro,noatime".into()), "degraded=no"),
            "ro,noatime,degraded=no"
        );
    }

    #[test]
    fn the_summary_names_the_answers_and_marks_the_default() {
        let (mut brief, mut lines) = (Printbuf::new(), Printbuf::new());
        q("").brief(&mut brief);
        q("").lines(&mut lines);

        assert_eq!(brief.as_str(), "[y / r=read-only / N]");
        assert_eq!(lines.as_str(), [
            "  y  mount",
            "  r  mount read-only: nothing gets written or re-replicated",
            "  n  don't mount",
        ].join("\n"));
    }

    #[test]
    fn answer_parses_the_three_things_there_are_to_say() {
        for s in ["y", "Y", "yes", "Yes", " y \n"] {
            assert_eq!(parse(s), Some(Answer::Yes), "{s:?}");
        }
        for s in ["r", "R", "ro", "readonly", "ReadOnly"] {
            assert_eq!(parse(s), Some(Answer::ReadOnly), "{s:?}");
        }
    }

    /// f, force and very used to be answers: typed from habit, they mustn't
    /// get a more permissive mount than yes.
    #[test]
    fn answer_defaults_to_refusing() {
        for s in ["", "\n", "n", "N", "no"] {
            assert_eq!(parse(s), Some(Answer::No), "{s:?}");
        }
        for s in ["q", "yolo", "degraded", "f", "force", "very"] {
            assert_eq!(parse(s), None, "{s:?}");
        }
    }

    #[test]
    fn how_hard_to_try_comes_from_the_situation_not_the_answer() {
        assert_eq!(Situation::DataIntact.mount_opt(), "degraded=yes");
        assert_eq!(Situation::DataLost.mount_opt(),   "degraded=very");
    }

    #[test]
    fn only_the_two_refusals_we_know_about_are_ours_to_ask_about() {
        let lost   = BchError::from(Errcode::insufficient_devices_data_lost);
        let intact = BchError::from(Errcode::insufficient_devices_data_intact);

        assert_eq!(Situation::of(&lost),   Some(Situation::DataLost));
        assert_eq!(Situation::of(&intact), Some(Situation::DataIntact));

        for e in [
            // the parent, from a kernel without the split: we can't tell which
            BchError::from(Errcode::insufficient_devices_to_start),
            BchError::from(Errcode::EINVAL_opt_parse_str_required),
            // mount(2)'s flattened errno, which a typo'd option gives too
            BchError::from(Errno::EINVAL),
            // a newer module's code, usual with DKMS: the parent walk mustn't abort
            BchError::new(Errcode::MAX.0 as i32 + 1).unwrap(),
        ] {
            assert_eq!(Situation::of(&e), None, "{e:?}");
        }
    }

    #[test]
    fn the_question_says_whose_filesystem_and_what_is_at_stake() {
        let ask = Ask {
            name: "home".into(), uuid: Uuid::nil(),
            missing: 1, expected: 3,
            opts: Default::default(), use_udev: false, answered: None,
        };

        let intact = ask.question(Situation::DataIntact);
        assert!(intact.contains("home"));
        assert!(intact.contains("1 of its 3"));
        assert!(intact.contains("still readable"));

        assert!(ask.question(Situation::DataLost).contains("reads of it will fail"));
    }

    #[test]
    fn asked_again_only_when_its_worse_than_what_was_answered() {
        let lost   = BchError::from(Errcode::insufficient_devices_data_lost);
        let intact = BchError::from(Errcode::insufficient_devices_data_intact);
        let mut ask = Ask {
            name: "home".into(), uuid: Uuid::nil(),
            missing: 1, expected: 2,
            opts: Default::default(), use_udev: false, answered: None,
        };

        assert_eq!(ask.to_ask(&intact), Some(Situation::DataIntact));

        ask.answered = Some(Situation::DataIntact);
        assert_eq!(ask.to_ask(&intact), None);
        assert_eq!(ask.to_ask(&lost), Some(Situation::DataLost));

        ask.answered = Some(Situation::DataLost);
        assert_eq!(ask.to_ask(&lost), None);
        assert_eq!(ask.to_ask(&intact), None);
    }
}
