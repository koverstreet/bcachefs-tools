//! Asking whoever is at the machine, from userspace: on the terminal, through
//! systemd's password agents, or through plymouth.
//!
//! Where: at boot stdin *is* a terminal - /dev/console - but plymouth owns the
//! screen, so a question written there is never seen; the agents include one
//! that draws on the splash. The agents are boot-time units, so on a running
//! system /run/systemd/ask-password exists with nothing listening, and a
//! question posted there times out having shown nobody anything: they're asked
//! only with evidence someone's there - a terminal plymouth covers, or stdin
//! on /dev/null, which is what init gives a unit. Plymouth up with no agent -
//! an initramfs without systemd - is asked through plymouth itself: plymouthd
//! locks the termios of the terminal under the splash, and reads it too. A
//! script's answers come on a pipe, a file or a socket; anything else on
//! stdin, /dev/zero say, is nobody to ask. That's decided once: what we were
//! started with doesn't change.
//!
//! systemd-ask-password is run from where the build found it, a mount helper
//! having no PATH, and keeps its own timeout, 0 being none. --no-tty keeps it
//! off the terminal we declined; a question's answer is echoed, where a
//! password's would be an asterisk per character.
//!
//! A question goes away when it stops applying: a [`Watch`] - a device
//! arriving, a passphrase over the unlock socket - can settle it, and a helper
//! asking it is killed then, or at its timeout, rather than left on screen.
//! A watch waking is only a maybe - any block device arriving wakes a device
//! watch - so settled() says whether it did.
//!
//! The terminal: an initramfs console nothing has configured sends CR for
//! enter, so ICRNL and ICANON are set rather than inherited - and with ICANON,
//! readable means a whole line, so the poll and then the read don't block.
//! Input typed before the prompt is flushed, and end of file is no answer, not
//! an empty passphrase. What's said is zeroized, without its line ending. A
//! question is drawn on stdout; a passphrase's prompt on stderr, and only on a
//! terminal. An echoed answer ends its own line; for anything else we do.
//!
//! A passphrase is asked as cryptsetup's, so the agents' cache, tried first,
//! serves every disk at boot - several at once, NUL-separated. Only a terminal
//! is told one was wrong; a script on stdin gets one go.

use crate::data::checksum::passphrase_check;
use crate::format::{EncryptedKey, Key, Sb};
use crate::util::plymouth;
use crate::util::prompt::{Ask, Question, Reply, UNANSWERED};
use crate::util::Printbuf;
use log::{debug, warn};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::termios;
use std::io::{self, stdin, BufRead, IsTerminal, Read, Result, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use crate::os::time::{Coarse, Duration, Instant};
use zeroize::Zeroizing;

const ASK_PASSWORD_DIR: &str = "/run/systemd/ask-password";

pub fn fs_name(sb: &Sb) -> String {
    let label = String::from_utf8_lossy(sb.label());
    if label.is_empty() { sb.uuid().hyphenated().to_string() } else { label.into_owned() }
}

pub trait Watch: AsFd {
    fn settled(&mut self) -> bool;
}

enum Answer {
    Said(Zeroizing<Vec<u8>>),
    Silence,
    Ended,
    Settled,
}

fn said(mut line: Zeroizing<Vec<u8>>) -> Answer {
    let n = without_line_ending(&line).len();
    line.truncate(n);
    Answer::Said(line)
}

#[derive(Clone, Copy)]
pub enum Prompt {
    Agent,
    Plymouth,
    Stdin,
}

pub const NO_ONE_TO_ASK: &str = "nothing on stdin to answer, and no systemd password agent";

impl Prompt {
    pub fn detect() -> Option<Prompt> {
        static DETECTED: OnceLock<Option<Prompt>> = OnceLock::new();
        *DETECTED.get_or_init(Self::detect_uncached)
    }

    fn detect_uncached() -> Option<Prompt> {
        let tty = stdin().is_terminal();
        let p = if tty && !plymouth::active() {
            Prompt::Stdin
        } else if (tty || stdin_is_dev_null()) && ask_password_installed() {
            Prompt::Agent
        } else if tty {
            Prompt::Plymouth
        } else if stdin_is_a_script() {
            Prompt::Stdin
        } else {
            debug!("{NO_ONE_TO_ASK}");
            return None;
        };
        debug!("asking {}", match p {
            Prompt::Agent    => "via systemd's password agents",
            Prompt::Plymouth => "through plymouth: it's up, with no agent",
            Prompt::Stdin    => "on stdin",
        });
        Some(p)
    }

    pub fn put<A: Copy + PartialEq>(&self, q: &Question<'_, A>, mut watch: Option<&mut dyn Watch>)
        -> Result<Reply<A>>
    {
        let (mut lines, mut brief) = (Printbuf::new(), Printbuf::new());
        q.lines(&mut lines);
        q.brief(&mut brief);
        let ask = Ask {
            prompt:  q.prompt,
            lines:   lines.as_str(),
            brief:   brief.as_str(),
            alarm:   q.alarm,
            uuid:    q.uuid,
            timeout: q.timeout,
            ..Default::default()
        };

        loop {
            let watch = watch.as_mut().map(|w| &mut **w as &mut dyn Watch);
            return Ok(match self.ask(&ask, watch)? {
                Answer::Said(reply) => match q.parse(&String::from_utf8_lossy(&reply)) {
                    Some(a) => Reply::Answer(a),
                    None    => continue,
                },
                Answer::Silence => q.silence.map_or(Reply::Unanswered, Reply::Answer),
                Answer::Ended   => Reply::Unanswered,
                Answer::Settled => Reply::Settled,
            });
        }
    }

    fn ask(&self, ask: &Ask<'_>, watch: Option<&mut dyn Watch>) -> Result<Answer> {
        match self {
            Prompt::Agent    => ask_via(agent_command(ask), None, watch),
            Prompt::Plymouth => {
                let what = if ask.secret { "ask-for-password" } else { "ask-question" };
                ask_via(plymouth::ask(what, &ask.one_line()), ask.timeout, watch)
            }
            Prompt::Stdin    => ask_on_terminal(ask, watch),
        }
    }
}

pub fn answer_record(rec: &[u8]) -> String {
    let rec = String::from_utf8_lossy(rec);
    let ask = Ask::from_record(&rec);

    let reply = match Prompt::detect().map(|p| p.ask(&ask, None)) {
        Some(Ok(Answer::Said(reply)))            => String::from_utf8_lossy(&reply).into_owned(),
        Some(Ok(Answer::Silence)) if ask.silence => String::new(),
        Some(Err(e)) => {
            warn!("putting the filesystem's question \"{}\": {e}", ask.prompt);
            UNANSWERED.to_string()
        }
        _ => UNANSWERED.to_string(),
    };
    reply + "\n"
}

fn ask_password_installed() -> bool {
    Path::new(ASK_PASSWORD_DIR).is_dir() && ask_password_path().is_some()
}

fn ask_password_path() -> Option<PathBuf> {
    let built = Path::new(env!("SYSTEMD_ASK_PASSWORD"));
    if built.is_file() {
        return Some(built.into());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("systemd-ask-password"))
        .find(|p| p.is_file())
}

fn stdin_is_dev_null() -> bool {
    let Ok(stat) = rustix::fs::fstat(stdin().as_fd()) else { return false };
    rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::CharacterDevice
        && rustix::fs::major(stat.st_rdev) == 1
        && rustix::fs::minor(stat.st_rdev) == 3
}

fn stdin_is_a_script() -> bool {
    use rustix::fs::FileType;

    rustix::fs::fstat(stdin().as_fd()).is_ok_and(|stat| matches!(FileType::from_raw_mode(stat.st_mode),
        FileType::Fifo | FileType::RegularFile | FileType::Socket))
}

fn agent_command(ask: &Ask<'_>) -> Command {
    let mut command = Command::new(ask_password_path().unwrap_or_else(|| "systemd-ask-password".into()));
    command.args(["--no-tty", "--icon=drive-harddisk", "-n"])
        .arg(format!("--timeout={}", ask.timeout.map_or(0, |t| t.as_secs())))
        .stdout(Stdio::piped());
    if ask.secret {
        command.arg(format!("--id=cryptsetup:UUID={}", ask.uuid))
            .args(["--multiple", "--keyname=cryptsetup", "--credential=cryptsetup.passphrase"]);
        if ask.cached {
            command.arg("--accept-cached");
        }
    } else {
        command.arg(format!("--id=bcachefs:UUID={}", ask.uuid))
            .arg("--echo=yes");
    }
    command.arg(ask.one_line());
    command
}

fn interrupted(fd: BorrowedFd<'_>, timeout: Option<Duration<Coarse>>, mut watch: Option<&mut dyn Watch>)
    -> Result<Option<Answer>>
{
    let end = timeout.map(|t| Instant::now() + t);
    loop {
        let spec = end.and_then(|end| Timespec::try_from(core::time::Duration::from(end - Instant::now())).ok());
        let watched = watch.as_ref().map(|w| w.as_fd());
        let mut fds = vec![PollFd::new(&fd, PollFlags::IN)];
        fds.extend(watched.as_ref().map(|w| PollFd::new(w, PollFlags::IN)));

        if poll(&mut fds, spec.as_ref())? == 0 {
            return Ok(Some(Answer::Silence));
        }
        let answered = fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP);
        let stirred  = fds.get(1).is_some_and(|f| f.revents().contains(PollFlags::IN));
        drop(fds);

        if answered {
            return Ok(None);
        }
        if stirred && watch.as_mut().is_some_and(|w| w.settled()) {
            return Ok(Some(Answer::Settled));
        }
    }
}

fn ask_via(mut command: Command, timeout: Option<Duration<Coarse>>, watch: Option<&mut dyn Watch>)
    -> Result<Answer>
{
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    if let Some(answer) = interrupted(stdout.as_fd(), timeout, watch)? {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(answer);
    }

    let mut reply = Zeroizing::new(Vec::new());
    stdout.read_to_end(&mut reply)?;
    if !child.wait()?.success() {
        debug!("{:?} declined or timed out", command.get_program());
        return Ok(Answer::Silence);
    }
    Ok(said(reply))
}

fn ask_on_terminal(ask: &Ask<'_>, watch: Option<&mut dyn Watch>) -> Result<Answer> {
    use owo_colors::OwoColorize;

    let old = stdin().is_terminal().then(|| termios::tcgetattr(stdin())).transpose()?;
    if let Some(old) = &old {
        let mut new = old.clone();
        new.input_modes.insert(termios::InputModes::ICRNL);
        new.local_modes.insert(termios::LocalModes::ICANON);
        new.local_modes.set(termios::LocalModes::ECHO, !ask.secret);
        termios::tcsetattr(stdin(), termios::OptionalActions::Flush, &new)?;
    }

    let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
    let out: &mut dyn Write = if ask.secret { &mut stderr } else { &mut stdout };
    let shown = old.is_some() || !ask.secret;
    if shown {
        if ask.alarm && io::stdout().is_terminal() {
            write!(out, "{}", ask.prompt.red().bold())?;
        } else {
            write!(out, "{}", ask.prompt)?;
        }
        if ask.lines.is_empty() {
            write!(out, " ")?;
        } else {
            write!(out, "\n{}\n", ask.lines)?;
        }
        if !ask.brief.is_empty() {
            write!(out, "{} ", ask.brief)?;
        }
        out.flush()?;
    }

    let mut line = Zeroizing::new(Vec::new());
    let waited = interrupted(stdin().as_fd(), ask.timeout, watch);
    let read = match waited {
        Ok(None) => stdin().lock().read_until(b'\n', &mut line),
        _        => Ok(0),
    };
    if let Some(old) = &old {
        termios::tcsetattr(stdin(), termios::OptionalActions::Flush, old)?;
    }

    let (waited, read) = (waited?, read?);
    let answer = match waited {
        Some(answer)      => answer,
        None if read == 0 => Answer::Ended,
        None              => said(line),
    };
    if shown && (ask.secret || !matches!(answer, Answer::Said(_))) {
        writeln!(out)?;
    }
    Ok(answer)
}

pub fn without_line_ending(line: &[u8]) -> &[u8] {
    let n = line.iter().rposition(|b| !matches!(b, b'\n' | b'\r')).map_or(0, |i| i + 1);
    &line[..n]
}

pub fn read_secret_line(prompt: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let ask = Ask { prompt, secret: true, ..Default::default() };
    Ok(match ask_on_terminal(&ask, None)? {
        Answer::Said(line) => Some(line),
        _                  => None,
    })
}

pub enum Given {
    Taken(Key, EncryptedKey),
    Settled,
    Rejected,
    Unanswered(&'static str),
}

pub fn read_passphrase(sb: &Sb, mut watch: Option<&mut dyn Watch>) -> Result<Given> {
    let Some(p) = Prompt::detect() else {
        return Ok(Given::Unanswered(NO_ONE_TO_ASK));
    };
    let prompt = format!("Please enter passphrase for disk {}:", fs_name(sb));
    let mut ask = Ask { prompt: &prompt, uuid: sb.uuid(), secret: true, cached: true, ..Default::default() };

    loop {
        let watch = watch.as_mut().map(|w| &mut **w as &mut dyn Watch);
        let said = match p.ask(&ask, watch)? {
            Answer::Said(said) => said,
            Answer::Settled    => return Ok(Given::Settled),
            Answer::Ended      => return Ok(Given::Unanswered("no passphrase read: end of file on stdin")),
            Answer::Silence    => return Ok(Given::Unanswered("no passphrase given: the prompt was declined")),
        };
        for passphrase in said.split(|b| *b == 0) {
            if let Some((key, sb_key)) = passphrase_check(sb, passphrase).map_err(|e| io::Error::other(e.to_string()))? {
                return Ok(Given::Taken(key, sb_key));
            }
        }
        if matches!(p, Prompt::Stdin) {
            if !stdin().is_terminal() {
                return Ok(Given::Rejected);
            }
            eprintln!("incorrect passphrase");
        }
        ask.cached = false;
    }
}
