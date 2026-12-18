use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

extern crate tiny_http;

fn http_thread(server: tiny_http::Server) {
    use tiny_http::{Method, Response};
    use bcachefs_kernel::util::errno::Errno;

    // The process-wide SIGPIPE disposition is SIG_DFL for normal CLI pipe
    // semantics (see main). A client disconnecting mid-response must not
    // kill the process, so block SIGPIPE in this thread: writes to a dead
    // socket then fail with EPIPE, which we log and survive.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }

    bcachefs_kernel::os::sched::linux_thread_init();

    for mut request in server.incoming_requests() {
        let path = request.url().split_once('/').unwrap().1.to_owned();

        let ret = match request.method().clone() {
            Method::Get => {
                let mut body = Vec::new();
                Some(match path.strip_prefix("debug").filter(|p| p.is_empty() || p.starts_with('/')) {
                    Some(debug_path) => bcachefs_kernel::os::debugfs::read_or_html_dirlist(debug_path, &mut body),
                    None => bcachefs_kernel::os::kobject::read_or_html_dirlist(&path, &mut body),
                }.map(|()| String::from_utf8_lossy(&body).into_owned()))
            }

            // A write, as `echo > file` is to sysfs: a store, or a bin file's
            // writes.
            Method::Put | Method::Post => {
                let mut data = Vec::new();
                Some(request.as_reader().read_to_end(&mut data).map_err(Errno::from)
                    .and_then(|_| bcachefs_kernel::os::kobject::write_file(&path, &data))
                    .map(|()| String::new()))
            }

            _ => None,
        };

        let response = match ret {
            Some(Ok(body)) => Response::from_string(body),
            Some(Err(e))   => Response::from_string(format!("Error {}", e.to_errno()))
                .with_status_code(403),
            None           => Response::from_string("Unsupported HTTP method")
                .with_status_code(405),
        };

        if let Err(e) = request.respond(response) {
            eprintln!("bcachefs http: error sending response: {e}");
        }
    }
}

/*
 * Pick a per-process unix socket path: /run/bcachefs/<pid>.sock for root,
 * $XDG_RUNTIME_DIR/bcachefs/<pid>.sock (typically /run/user/<uid>/...)
 * for unprivileged callers. Caller is responsible for ensuring the
 * parent dir exists (see ensure_socket_dir).
 */
fn http_socket_path() -> String {
    let pid = std::process::id();
    let uid = rustix::process::geteuid().as_raw();
    let parent = if uid == 0 {
        "/run/bcachefs".to_string()
    } else if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        format!("{}/bcachefs", dir.to_string_lossy())
    } else {
        format!("/run/user/{}/bcachefs", uid)
    };
    format!("{}/{}.sock", parent, pid)
}

/*
 * cleanup_socket runs at process exit (atexit handler). It must work
 * across fork(): the child inherits this registration but binds its
 * own socket at a child-pid-derived path, so we must compute the path
 * from the current pid each time rather than caching it.
 */
extern "C" fn cleanup_socket() {
    let path = http_socket_path();
    let _ = std::fs::remove_file(path);
}

static TRIED_FOR_PID: AtomicU32 = AtomicU32::new(0);
static ATEXIT_REGISTERED: AtomicBool = AtomicBool::new(false);
static INIT_LOCK: Mutex<()> = Mutex::new(());

/*
 * Bind a unix socket and spawn a thread serving sysfs/debugfs over HTTP.
 * Idempotent within a process: only the first call per pid tries to start
 * the server, and a failure is reported once - it's called for every
 * debugfs file, so a bind that can't succeed (e.g. root in a user
 * namespace, without write access to /run) would otherwise be retried and
 * logged for each of them.
 *
 * Called as a filesystem's debugfs files are made, through the hook main()
 * sets (os::debugfs::START_HTTP), so userspace fses (mount, fsck, format,
 * migrate, ...) all expose their debugfs tree without needing to opt in.
 *
 * Fork handling: process-local Once doesn't work — a child of a process
 * that already started the server would skip startup and have no http
 * thread (the parent's thread doesn't survive fork). We track the pid
 * a start was tried for, so a forked child that wants a server calls
 * this again and binds its own at /run/.../<child-pid>.sock.
 *
 * That call must be explicit. It used to happen from a pthread_atfork
 * child handler, which is process-wide: it fired in the child of *any*
 * fork, including the short-lived one Command::spawn makes to exec
 * fusermount3. Allocating, binding a socket and creating threads between
 * fork() and execve() is not allowed, and when pthread_create there
 * returned EAGAIN the crate-wide panic = "abort" made it fatal, so the
 * mount failed. It also leaked a socket per exec'ing child, since those
 * never reach the atexit handler.
 *
 * Cleanup is via an atexit handler that unlinks the current pid's
 * socket on normal exit. Sockets from killed-by-signal / panicked
 * processes are left behind; user can rm them. Bind fails loudly if a
 * stale file exists rather than overwriting (so we never hijack an
 * in-use path).
 */
pub fn start_lazy() {
    let my_pid = std::process::id();
    if TRIED_FOR_PID.load(Ordering::Acquire) == my_pid {
        return;
    }

    let _guard = INIT_LOCK.lock().unwrap();
    if TRIED_FOR_PID.load(Ordering::Relaxed) == my_pid {
        return;
    }
    TRIED_FOR_PID.store(my_pid, Ordering::Release);

    let path = http_socket_path();
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    match tiny_http::Server::http_unix(std::path::Path::new(&path)) {
        Ok(server) => {
            // atexit registrations are inherited across fork; only register
            // once per process to avoid duplicates.
            if !ATEXIT_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { libc::atexit(cleanup_socket); }
            }
            std::thread::spawn(move || http_thread(server));
        }
        Err(e) => {
            eprintln!("bcachefs: failed to bind {}: {}; sysfs/debugfs not served over http", path, e);
        }
    }
}
