// SPDX-License-Identifier: GPL-2.0
//! Talking to the boot splash.
//!
//! The mount path cares about plymouth twice: the status display draws on it,
//! and the prompt, with no agent to draw a question on it, asks through it -
//! plymouth's ask-question or ask-for-password, the answer on stdout, failure
//! if none was given. Neither may use the terminal under the splash instead:
//! nobody sees it. Both take plymouth as up when its socket answers.
//!
//! The protocol is ply-boot-protocol.h: a command byte, a flag byte, a length
//! byte counting the NUL, then the text. The length is one byte and plymouth
//! asserts it rather than checking, so send() truncates to [`MAX`]. Nothing
//! may follow the NUL: it's parsed as a further request, and the tempting
//! one, PROGRESS_UNPAUSE, unpaired with a pause jumps the splash's clock by the
//! whole uptime. An empty display-message isn't nothing: it clears the splash.

use std::io::{self, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::process::{Command, Stdio};

pub const MAX: usize = 254;

fn connect() -> io::Result<UnixStream> {
    UnixStream::connect_addr(&SocketAddr::from_abstract_name("/org/freedesktop/plymouthd")?)
}

pub fn active() -> bool {
    connect().is_ok()
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }

    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn send(text: &str) -> io::Result<()> {
    let text = truncate(text, MAX);

    let mut msg = vec![b'M', 0x02, (text.len() + 1) as u8];
    msg.extend_from_slice(text.as_bytes());
    msg.push(0);

    connect()?.write_all(&msg)
}

pub fn ask(what: &str, prompt: &str) -> Command {
    let mut command = Command::new("plymouth");
    command
        .arg(what)
        .arg(format!("--prompt={prompt}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    command
}

#[cfg(test)]
mod tests {
    use super::{truncate, MAX};

    #[test]
    fn fits_untouched() {
        assert_eq!(truncate("hello", MAX), "hello");
        assert_eq!(truncate("", MAX), "");
    }

    #[test]
    fn too_long_is_cut_to_the_limit() {
        let s = "x".repeat(MAX + 10);
        assert_eq!(truncate(&s, MAX).len(), MAX);
    }

    /// Three-byte characters: MAX is even, so two-byte ones would never cut
    /// mid-character.
    #[test]
    fn multibyte_is_cut_on_a_boundary() {
        let s = "€".repeat(MAX);
        let cut = truncate(&s, MAX);

        assert_eq!(cut.len(), MAX - MAX % 3);
        assert!(s.starts_with(cut));
    }
}
