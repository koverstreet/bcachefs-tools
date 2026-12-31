//! The userspace end of a kernel `thread_with_stdio` file descriptor.
//!
//! The kernel hands out one of these whenever an operation needs to talk to a
//! person while it runs: `BCH_IOCTL_FSCK_ONLINE` returns one, and so does the
//! `status_fd` fsconfig(2) parameter on the mount path. Both ends are the same
//! shape - the fd is readable for whatever the filesystem is saying and writable
//! for the answers - so both callers want the same relay, differing only in
//! where the filesystem's side is written. It ends when the kernel marks the
//! channel done, which it does on every path out of the operation.
//!
//! What the filesystem says passes through unchanged, but for its questions:
//! those come framed, and fs/util/prompt.rs takes them out and puts them as any
//! of ours, the answer written back as a line. stdin goes to the filesystem
//! only as those answers: forwarded as it came, a line typed ahead would
//! answer the next question before it was shown, and every answer after it
//! would be one question late.
//!
//! A caller may also keep a [`StatusDisplay`] below the conversation - mount
//! draws recovery progress there. The relay drives it rather than the other
//! way round because the relay is what knows when the filesystem is about to
//! print, and two writers taking turns with one cursor is the whole problem:
//! it erases the block before anything is written, so the message lands on a
//! clean line above it, and draws it again after - and every interval
//! anyway, so it keeps moving while nothing's said. The fd is non-blocking
//! for that: the poll times out, and the read after it mustn't wait. At the
//! end the block is left erased - the caller has its own result to print.

use std::{
    io,
    ops::ControlFlow,
    os::fd::BorrowedFd,
    time::Duration,
};

use bcachefs_kernel::util::prompt::{answer_record, Framing, Said};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_getfl, fcntl_setfl, OFlags},
};

pub trait StatusDisplay {
    fn interval(&self) -> Duration;
    fn erase(&mut self) -> io::Result<()>;
    fn draw(&mut self) -> io::Result<()>;
}

fn write_all(fd: BorrowedFd<'_>, buf: &[u8]) -> io::Result<()> {
    let mut off = 0;
    while off < buf.len() {
        match rustix::io::write(fd, &buf[off..]) {
            Ok(w) => off += w,
            Err(rustix::io::Errno::AGAIN) => {
                poll(&mut [PollFd::new(&fd, PollFlags::OUT)], None)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

struct Conversation<'a> {
    fd:      BorrowedFd<'a>,
    out:     BorrowedFd<'a>,
    framing: Framing,
}

impl Conversation<'_> {
    fn hear(&mut self) -> io::Result<ControlFlow<()>> {
        let mut buf = [0u8; 4096];
        let n = match rustix::io::read(self.fd, &mut buf) {
            Ok(0) => return Ok(ControlFlow::Break(())),
            Ok(n) => n,
            Err(rustix::io::Errno::AGAIN) => return Ok(ControlFlow::Continue(())),
            Err(e) => return Err(e.into()),
        };

        for said in self.framing.split(&buf[..n]) {
            match said {
                Said::Text(t)     => write_all(self.out, t)?,
                Said::Question(q) => write_all(self.fd, answer_record(&q).as_bytes())?,
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

pub fn relay(
    fd: BorrowedFd<'_>,
    out: BorrowedFd<'_>,
    mut display: Option<&mut dyn StatusDisplay>,
) -> io::Result<()> {
    fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)?;

    let mut c = Conversation { fd, out, framing: Framing::default() };

    loop {
        let timeout = display.as_deref().and_then(|d| Timespec::try_from(d.interval()).ok());
        let _ = poll(&mut [PollFd::new(&fd, PollFlags::IN)], timeout.as_ref());

        if let Some(d) = display.as_deref_mut() {
            d.erase()?;
        }

        if c.hear()?.is_break() {
            return Ok(());
        }

        if let Some(d) = display.as_deref_mut() {
            d.draw()?;
        }
    }
}
