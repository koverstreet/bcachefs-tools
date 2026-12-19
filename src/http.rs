//! sysfs and debugfs, served over HTTP on a unix socket - /run/bcachefs/<pid>.sock
//! for root, $XDG_RUNTIME_DIR/bcachefs/<pid>.sock otherwise: a GET reads a
//! file or lists a directory, a PUT or POST writes one, as `echo >` does to
//! sysfs. It's started as the first filesystem's debugfs files are made, and
//! tried once: a bind that can't succeed - root in a user namespace, without
//! /run - is reported once. The socket's unlinked at exit; one left by a
//! process that was killed is the user's to remove, as a bind fails on it
//! rather than taking it over.
//!
//! A kthread accepts, and each connection is a kthread of its own, its IO on
//! the ring: one request, its response, closed. Sends are MSG_NOSIGNAL:
//! SIGPIPE is SIG_DFL, for `bcachefs list | head`, and a client that's gone
//! mustn't kill us.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Once;

use bcachefs_kernel::os::kthread::KthreadRef;
use bcachefs_kernel::os::sched::{ring_accept, ring_recv, ring_send, ring_supported};
use rustix::io::Errno;

const MAX_HEAD: usize = 64 << 10;
const MAX_BODY: usize = 1 << 20;

struct RingStream(OwnedFd);

impl Read for RingStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(ring_recv(self.0.as_fd(), buf)?)
    }
}

impl Write for RingStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(ring_send(self.0.as_fd(), buf)?)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Request {
    method: String,
    path:   String,
    body:   Vec<u8>,
}

fn read_more(s: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    match s.read(&mut chunk)? {
        0 => Err(io::ErrorKind::UnexpectedEof.into()),
        n => Ok(buf.extend_from_slice(&chunk[..n])),
    }
}

fn read_request(s: &mut impl Read) -> Result<Request, (&'static str, String)> {
    let bad = |e: &dyn std::fmt::Display| ("400 Bad Request", e.to_string());

    let mut buf = Vec::new();
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf).map_err(|e| bad(&e))? {
            httparse::Status::Complete(head) => {
                let body_len = req.headers.iter()
                    .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                    .map(|h| std::str::from_utf8(h.value).ok().and_then(|v| v.trim().parse::<usize>().ok())
                         .ok_or_else(|| bad(&"invalid Content-Length")))
                    .transpose()?
                    .unwrap_or(0);
                if body_len > MAX_BODY {
                    return Err(("413 Content Too Large", format!("body of {body_len} bytes, max {MAX_BODY}")));
                }
                let method = req.method.unwrap_or_default().to_owned();
                let path = req.path.unwrap_or_default().split_once('/').map_or("", |p| p.1).to_owned();

                let mut body = buf.split_off(head);
                while body.len() < body_len {
                    read_more(s, &mut body).map_err(|e| bad(&e))?;
                }
                body.truncate(body_len);
                return Ok(Request { method, path, body });
            }
            httparse::Status::Partial if buf.len() < MAX_HEAD => read_more(s, &mut buf).map_err(|e| bad(&e))?,
            httparse::Status::Partial => return Err(bad(&"request headers too large")),
        }
    }
}

fn handle(req: &Request) -> (&'static str, String) {
    let ret = match req.method.as_str() {
        "GET" => {
            let mut body = Vec::new();
            match req.path.strip_prefix("debug").filter(|p| p.is_empty() || p.starts_with('/')) {
                Some(debug_path) => bcachefs_kernel::os::debugfs::read_or_html_dirlist(debug_path, &mut body),
                None => bcachefs_kernel::os::kobject::read_or_html_dirlist(&req.path, &mut body),
            }.map(|()| String::from_utf8_lossy(&body).into_owned())
        }
        "PUT" | "POST" => bcachefs_kernel::os::kobject::write_file(&req.path, &req.body).map(|()| String::new()),
        _ => return ("405 Method Not Allowed", "Unsupported HTTP method".into()),
    };
    match ret {
        Ok(body) => ("200 OK", body),
        Err(e)   => ("403 Forbidden", format!("Error {}", e.to_errno())),
    }
}

fn serve(conn: OwnedFd) {
    let mut s = RingStream(conn);
    let (status, body) = read_request(&mut s).map_or_else(|e| e, |req| handle(&req));
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=UTF-8\r\n\
                        Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    if let Err(e) = s.write_all(head.as_bytes()).and_then(|()| s.write_all(body.as_bytes())) {
        eprintln!("bcachefs http: error sending response: {e}");
    }
}

fn accept_loop(listener: OwnedFd) {
    loop {
        match ring_accept(listener.as_fd()) {
            Ok(conn) => spawn(conn, serve),
            Err(Errno::INTR | Errno::CONNABORTED) => {}
            Err(e) => {
                eprintln!("bcachefs http: accept error: {e}; sysfs/debugfs no longer served over http");
                return;
            }
        }
    }
}

fn spawn<F: FnOnce(OwnedFd) + Copy + Send>(fd: OwnedFd, f: F) {
    let raw = fd.as_raw_fd();
    match unsafe { KthreadRef::create(format_args!("http"), move || f(OwnedFd::from_raw_fd(raw))) } {
        Ok(t) => {
            let _ = fd.into_raw_fd();
            t.wake();
        }
        Err(e) => eprintln!("bcachefs http: error creating a thread: {e}"),
    }
}

fn socket_path() -> PathBuf {
    let uid = rustix::process::geteuid().as_raw();
    let dir = if uid == 0 {
        "/run/bcachefs".into()
    } else if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("bcachefs")
    } else {
        format!("/run/user/{uid}/bcachefs").into()
    };
    dir.join(format!("{}.sock", std::process::id()))
}

extern "C" fn unlink_socket() {
    let _ = std::fs::remove_file(socket_path());
}

fn start() {
    if !ring_supported() {
        eprintln!("bcachefs: no io_uring: sysfs/debugfs not served over http");
        return;
    }

    let path = socket_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match UnixListener::bind(&path) {
        Ok(listener) => {
            unsafe { libc::atexit(unlink_socket) };
            spawn(listener.into(), accept_loop);
        }
        Err(e) => eprintln!("bcachefs: failed to bind {}: {e}; sysfs/debugfs not served over http", path.display()),
    }
}

pub fn start_lazy() {
    static START: Once = Once::new();
    START.call_once(start);
}
