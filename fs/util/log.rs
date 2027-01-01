// SPDX-License-Identifier: GPL-2.0

//! Logging, as C's bch_log() family was: a message goes where the filesystem
//! sends it - past its loglevel, to a stdio redirect, at the "previous
//! loglevel" a continuation line inherits.
//!
//! In-kernel each message is prefixed with the filesystem's name; userspace
//! prints it bare.

use core::panic::Location;
use core::sync::atomic::Ordering;
#[cfg(kernel)]
use crate::c;
use crate::errcode::BchError;
use crate::fs::{Dev, Fs};
use crate::message;
use crate::os::printk::{printk, printk_line};
use crate::util::{ratelimit::Ratelimit, Printbuf, ToText};
#[cfg(kernel)]
use {crate::locking::{Locked, SpinLockIrq},
     crate::os::kernel::ThreadId,
     crate::util::{alloc::Arc, thread_with_file::StdioRedirect},
     core::sync::atomic::AtomicBool,
     cstruct_macros::{Init, MaybeZeroable},
     pin_init::pin_data};

/// A printk loglevel: KERN_SOH followed by the level, as C's KERN_* strings.
#[derive(Clone, Copy)]
pub struct LogLevel(u8);

impl LogLevel {
    pub const ERR:    Self = LogLevel(b'3');
    pub const WARN:   Self = LogLevel(b'4');
    pub const NOTICE: Self = LogLevel(b'5');
    pub const INFO:   Self = LogLevel(b'6');
    pub const DEBUG:  Self = LogLevel(b'7');
    /// KERN_CONT: the rest of the previous message's line, at its level.
    pub const CONT:   Self = LogLevel(b'c');

    /// As C's LOGLEVEL_* numbers; CONT has none of its own.
    fn num(self) -> Option<u32> {
        self.0.is_ascii_digit().then(|| u32::from(self.0 - b'0'))
    }

    /// As C's KERN_* strings
    pub fn prefix(self) -> [u8; 2] {
        [0x01, self.0]
    }
}

/// Where a message goes: the filesystem's log, or a device's - after its name
/// - maybe ratelimited. @msg is anything ToText; message!() makes one from a
/// format string.
///
/// The levels are methods, not a LogLevel argument, because a call naming
/// `LogLevel::ERR` needs LogLevel imported, though the signature already says
/// which type it is: Rust doesn't resolve a name against the expected type.
/// Rust devs, please fix this.
#[derive(Clone, Copy)]
pub struct Log<'a> {
    to:        To<'a>,
    ratelimit: Option<(&'a Ratelimit, &'static Location<'static>)>,
}

/// Whose log: a filesystem's - or a device's, after its name - with its
/// loglevel and stdio redirect; or none, printk().
#[derive(Clone, Copy)]
enum To<'a> {
    Fs(&'a Fs),
    Dev(&'a Dev),
    NoFs,
}

impl Fs {
    pub fn log(&self) -> Log<'_> {
        Log { to: To::Fs(self), ratelimit: None }
    }
}

impl Dev {
    pub fn log(&self) -> Log<'_> {
        Log { to: To::Dev(self), ratelimit: None }
    }
}

impl<'a> Log<'a> {
    /// No filesystem's: there isn't one, or it isn't known - printk().
    pub const NO_FS: Log<'static> = Log { to: To::NoFs, ratelimit: None };

    /// Suppressed while @rs is, which names this call site when it is: a
    /// state of the filesystem's, or one of the call site's own -
    /// ratelimit!().
    #[track_caller]
    pub fn ratelimited(self, rs: &'a Ratelimit) -> Self {
        Log { ratelimit: Some((rs, Location::caller())), ..self }
    }

    fn fs(&self) -> Option<&'a Fs> {
        match self.to {
            To::Fs(fs)  => Some(fs),
            To::Dev(ca) => Some(ca.fs()),
            _           => None,
        }
    }

    /// Whether @rs, over its limit, drops a message from @at: with the
    /// ratelimit_errors option, where there are options.
    fn over(&self, rs: &Ratelimit, at: &dyn core::fmt::Display) -> bool {
        self.fs().is_none_or(|fs| fs.opts.ratelimit_errors.get()) && !rs.allow(at)
    }

    /// A message at err, built up and printed when dropped - suppressed now,
    /// if it's ratelimited and over the limit.
    #[inline(never)]
    pub fn msg(self) -> LogMsg<'a> {
        let mut msg = Printbuf::new();
        msg.indent_add_nextline(2);
        self.prefix(&mut msg);
        msg.set_suppressed(self.ratelimit.is_some_and(|(rs, at)| self.over(rs, at)));
        LogMsg { log: self, level: LogLevel::ERR, msg }
    }

    /// Whose message it is: in-kernel, the filesystem's or device's name -
    /// a device's in userspace too, where the filesystem's is implicit.
    fn prefix(&self, out: &mut Printbuf) {
        match self.to {
            #[cfg(kernel)]
            To::Fs(fs)  => { write!(out, "bcachefs ({}): ", fs.name().to_str().unwrap_or("?")); }
            #[cfg(kernel)]
            To::Dev(ca) => { write!(out, "bcachefs ({ca}): "); }
            #[cfg(not(kernel))]
            To::Dev(ca) => { write!(out, "{ca}: "); }
            #[cfg(kernel)]
            To::NoFs    => { write!(out, "bcachefs: "); }
            _ => {}
        }
    }

    /// @msg as it stands, at @level, where this log goes: lines with no prefix,
    /// as C's bch2_print_str().
    pub fn print(&self, level: LogLevel, msg: &[u8]) {
        match self.fs() {
            Some(fs) => print_bytes(fs, level, msg),
            None     => print_lines(&level.prefix(), msg),
        }
    }

    /// @msg for whoever's running fsck: their redirect, if they have one - else
    /// the log, at err.
    pub fn user(self, msg: &[u8]) {
        #[cfg(kernel)]
        if let Some(stdio) = self.fs().and_then(|fs| fs.stdio.get(true)) {
            let _ = stdio.print(msg);
            return;
        }
        self.print(LogLevel::ERR, msg)
    }

    #[inline(never)]
    pub fn at(self, level: LogLevel, msg: &dyn ToText) {
        let mut m = self.msg();
        m.level = level;
        msg.to_text(&mut m);
    }

    /// @msg at info, with no newline: a line for cont() to finish, in one
    /// printk each - KERN_CONT. Not ratelimited, and a filesystem's.
    #[inline(never)]
    pub fn info_start(self, msg: &dyn ToText) {
        let Some(fs) = self.fs() else { return self.info(msg) };
        let mut buf = Printbuf::new();
        self.prefix(&mut buf);
        msg.to_text(&mut buf);
        print_one(fs, LogLevel::INFO, &buf);
    }

    /// The rest of the line info_start() began.
    #[inline(never)]
    pub fn cont(self, msg: &dyn ToText) {
        let Some(fs) = self.fs() else { return };
        let mut buf = Printbuf::new();
        msg.to_text(&mut buf);
        buf.newline();
        print_one(fs, LogLevel::CONT, &buf);
    }

    pub fn err(self, msg: &dyn ToText)     { self.at(LogLevel::ERR, msg) }
    pub fn warn(self, msg: &dyn ToText)    { self.at(LogLevel::WARN, msg) }
    pub fn notice(self, msg: &dyn ToText)  { self.at(LogLevel::NOTICE, msg) }
    pub fn info(self, msg: &dyn ToText)    { self.at(LogLevel::INFO, msg) }
    /// As C's bch_verbose(): KERN_DEBUG.
    pub fn verbose(self, msg: &dyn ToText) { self.at(LogLevel::DEBUG, msg) }

    /// As C's bch_err_fn(): report an error from @result, saying where -
    /// unless it's a restart, which isn't one. @result, so it can wrap the
    /// call: `fs.log().err_fn(f())?`.
    ///
    /// Inlined, the report out of line: @result stays in its caller's slot -
    /// as a call, it's copied in and out, an inode's 170 bytes twice.
    #[track_caller]
    #[inline(always)]
    pub fn err_fn<T, E: Copy + Into<BchError>>(self, result: Result<T, E>) -> Result<T, E> {
        if let Err(e) = &result {
            self.err_at((*e).into(), None, Location::caller());
        }
        result
    }

    /// err_fn(), saying what we were doing.
    #[track_caller]
    #[inline(always)]
    pub fn err_msg<T, E: Copy + Into<BchError>>(self, result: Result<T, E>, msg: &dyn ToText) -> Result<T, E> {
        if let Err(e) = &result {
            self.err_at((*e).into(), Some(msg), Location::caller());
        }
        result
    }

    #[cold]
    #[inline(never)]
    fn err_at(self, e: BchError, msg: Option<&dyn ToText>, at: &'static Location<'static>) {
        if e.is_restart() {
            return;
        }
        match msg {
            Some(msg) => self.err(message!("{}:{}: error {} {}", at.file(), at.line(), msg, e)),
            None      => self.err(message!("{}:{}: error {}", at.file(), at.line(), e)),
        }
    }
}

/// @log, ratelimited by a state of this call site's own, as C's
/// bch_err_ratelimited() has: `ratelimit!(fs.log()).err(message!(...))`.
#[macro_export]
macro_rules! ratelimit {
    ($log:expr) => {{
        static RATELIMIT: $crate::util::ratelimit::Ratelimit = $crate::util::ratelimit::Ratelimit::new();
        $log.ratelimited(&RATELIMIT)
    }};
}

/// A message built up in pieces and printed when dropped - C's
/// CLASS(bch_log_msg). Continuation lines are indented under the first and
/// raw `\t`/`\r` columns aligned; it goes out whole, through
/// print_bytes(), unless suppressed - ratelimited, or by count_fsck_err(), when
/// it's a repeat. Log::msg() starts one; Log::at() is one written whole.
pub struct LogMsg<'a> {
    log:   Log<'a>,
    level: LogLevel,
    msg:   Printbuf,
}

impl<'a> LogMsg<'a> {
    /// For a message whose level depends on how things turned out.
    pub fn set_level(&mut self, level: LogLevel) {
        self.level = level;
    }

    /// Suppressed if @rs is over its limit, as Log::ratelimited() is: for a
    /// message that knows it's ratelimited only once it's begun.
    #[track_caller]
    pub fn ratelimit(&mut self, rs: &Ratelimit) {
        self.msg.set_suppressed(self.log.over(rs, Location::caller()));
    }

    pub fn with_level(mut self, level: LogLevel) -> Self { self.level = level; self }
    pub fn warn(mut self) -> Self    { self.level = LogLevel::WARN; self }
    pub fn notice(mut self) -> Self  { self.level = LogLevel::NOTICE; self }
    pub fn info(mut self) -> Self    { self.level = LogLevel::INFO; self }
    pub fn verbose(mut self) -> Self { self.level = LogLevel::DEBUG; self }
}

impl core::ops::Deref for LogMsg<'_> {
    type Target = Printbuf;
    fn deref(&self) -> &Printbuf { &self.msg }
}

impl core::ops::DerefMut for LogMsg<'_> {
    fn deref_mut(&mut self) -> &mut Printbuf { &mut self.msg }
}

impl Drop for LogMsg<'_> {
    fn drop(&mut self) {
        if self.msg.is_suppressed() {
            return;
        }

        self.msg.tabstop_align();
        self.log.print(self.level, self.msg.as_bytes());
    }
}

// ── A message printed whole ─────────────────────────────────────────────
//
// A message is printed at a loglevel - or, given none, the previous one's: a
// continuation - if the filesystem's loglevel lets it through, and goes to
// the filesystem's stdio redirect if it has one: a fsck through the ioctl, or
// a mount that asked for one. Otherwise it's printk()ed a chunk at a time,
// whole lines up to printk's limit, with the console held across them if it's
// free, so a long message isn't interleaved with another's.

/// Whether a message at @level gets past the filesystem's loglevel: CONT's at
/// the previous message's, which any other sets.
fn loglevel(fs: &Fs, level: LogLevel) -> bool {
    let level = match level.num() {
        Some(l) => {
            fs.prev_loglevel.store(l, Ordering::Relaxed);
            l
        }
        None => fs.prev_loglevel.load(Ordering::Relaxed),
    };
    let max = match fs.loglevel.load(Ordering::Relaxed) {
        0 if fs.opts().verbose() => 7,
        0 => 6,
        l => l,
    };
    level <= max
}

/// @s at @level, if the filesystem's loglevel lets it through. Indent left
/// after the last newline isn't printed.
fn print_bytes(fs: &Fs, level: LogLevel, s: &[u8]) {
    let trimmed = s.len() - s.iter().rev().take_while(|&&b| b == b' ').count();
    let len = if trimmed == 0 || s[trimmed - 1] == b'\n' { trimmed } else { s.len() };
    if len == 0 || !loglevel(fs, level) {
        return;
    }

    #[cfg(kernel)]
    if let Some(stdio) = fs.stdio.get(false) {
        let _ = stdio.print(&s[..len]);
        return;
    }

    #[cfg(kernel)]
    let prefix: &[u8] = &level.prefix();
    #[cfg(not(kernel))]
    let prefix: &[u8] = &[];
    print_lines(prefix, s)
}

/// @msg at @level, in one printk: Log::info_start() and cont()'s, a line a
/// KERN_CONT finishes.
fn print_one(fs: &Fs, level: LogLevel, msg: &Printbuf) {
    if !loglevel(fs, level) {
        return;
    }

    #[cfg(kernel)]
    if let Some(stdio) = fs.stdio.get(false) {
        let _ = stdio.print(msg.as_bytes());
        return;
    }
    let mut buf = Printbuf::new();
    buf.write_bytes(&level.prefix());
    buf.write_bytes(msg.as_bytes());
    printk(buf.as_c_str())
}

/// The most printk() takes at once.
const PRINTK_LIMIT: usize = 1024;

/// The next chunk of @lines for printk(): whole lines, as many as fit in
/// @limit bytes - the first, if it alone doesn't - and at the end, up to the
/// last line that isn't blank. Its length; None if only blank lines are left.
fn lines_under(lines: &[u8], limit: usize) -> Option<usize> {
    let (mut start, mut nonblank) = (0, None);
    loop {
        let end = lines[start..].iter().position(|&b| b == b'\n').map_or(lines.len(), |i| start + i);
        if lines[start..end].iter().any(|&b| b != b' ') {
            nonblank = Some(end);
        }
        if end == lines.len() {
            return nonblank;
        }
        if start != 0 && end > limit {
            return Some(start - 1);
        }
        start = end + 1;
    }
}

/// @lines to printk(), each chunk after @prefix.
fn print_lines(prefix: &[u8], lines: &[u8]) {
    // SAFETY: released below, if taken
    #[cfg(kernel)]
    let locked = unsafe { c::console_trylock() } != 0;

    let mut rest = lines;
    while let Some(n) = lines_under(rest, PRINTK_LIMIT) {
        printk_line(prefix, &rest[..n]);

        if n == rest.len() {
            break;
        }
        rest = &rest[n + 1..];
    }

    #[cfg(kernel)]
    if locked {
        unsafe { c::console_unlock() };
    }
}

// ── The stdio redirect ──────────────────────────────────────────────────
//
// A redirect - an fsck's, or the mount's status fd - is attached to the
// filesystem while someone's listening: attach(), for as long as its guard
// lives. A use of it - a printer's write, or a prompt waiting for its answer -
// is a ref on it, which may outlive the guard: the redirect lives as long as
// its last ref, and a write to it once it's done gets EPIPE.

/// Which of the filesystem's messages an attached redirect gets.
#[cfg(kernel)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Only {
    /// Everything: an offline fsck's own filesystem.
    All,
    /// What this task prints: online fsck, on a filesystem others use.
    Task,
    /*
     * What's for the user - questions, hard errors: the mount's status fd.
     * A boot splash wants those, not a running commentary of IO errors.
     */
    User,
}

#[cfg(kernel)]
pub struct Attached {
    redirect: Arc<StdioRedirect>,
    only:     Only,
    /// The attaching thread, for Only::Task.
    task:     ThreadId,
}

#[cfg(kernel)]
#[pin_data]
#[derive(MaybeZeroable, Init)]
pub struct StdioAttach {
    #[pin]
    #[init(crate::new_lock!(None, "StdioAttach::attached"))]
    attached: Locked<SpinLockIrq, Option<Attached>>,
    /*
     * Someone is polling BCH_IOCTL_RECOVERY_STATUS on the redirect, so
     * they're drawing progress themselves and progress indicators keep off
     * the console entirely. Set by the first such ioctl, cleared as the
     * redirect detaches - a mount that asks for a status fd but never polls
     * still gets its progress in dmesg.
     */
    pub progress_reader: AtomicBool,
}

/// The redirect attached for as long as it lives.
#[cfg(kernel)]
pub struct AttachGuard<'a>(&'a StdioAttach);

#[cfg(kernel)]
impl StdioAttach {
    /// @redirect, to get the messages @only says until the guard drops.
    pub fn attach(&self, redirect: &Arc<StdioRedirect>, only: Only) -> AttachGuard<'_> {
        let task = ThreadId::current();
        let old = self.attached.lock().replace(Attached { redirect: redirect.clone(), only, task });
        assert!(old.is_none(), "a stdio redirect attached over another");
        AttachGuard(self)
    }

    /// The redirect, if it's to get this message - @user: one for whoever's
    /// running fsck - from this task.
    pub fn get(&self, user: bool) -> Option<Arc<StdioRedirect>> {
        let attached = self.attached.lock();
        let a = attached.as_ref()?;
        if (!user && a.only == Only::User) ||
           (a.only == Only::Task && a.task != ThreadId::current()) {
            return None;
        }
        Some(a.redirect.clone())
    }
}

#[cfg(kernel)]
impl Drop for AttachGuard<'_> {
    fn drop(&mut self) {
        self.0.attached.lock().take();
        self.0.progress_reader.store(false, Ordering::Relaxed);
    }
}

/// As C's WARN_ON(): the port's warning, at the call site. Evaluates to
/// @cond.
#[macro_export]
macro_rules! warn_on {
    ($cond:expr) => {{
        let cond: bool = $cond;
        if cond {
            $crate::os::printk::warn_at(const { $crate::util::ffi::c_str(concat!(file!(), "\0")) }, line!());
        }
        cond
    }};
}

/// As C's WARN_ON_ONCE(): warn_on!(), the first time @cond holds at this
/// call site. Evaluates to @cond.
#[macro_export]
macro_rules! warn_on_once {
    ($cond:expr) => {{
        static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let cond: bool = $cond;
        if cond && !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            $crate::warn_on!(true);
        }
        cond
    }};
}

/// As C's WARN_ONCE(): warn_on_once!(), with @msg logged before the warning -
/// of @fs, or of none: no_fs. Evaluates to @cond.
#[macro_export]
macro_rules! warn_once {
    (@once $cond:expr, $log:expr) => {{
        static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let cond: bool = $cond;
        if cond && !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            $log;
            $crate::warn_on!(true);
        }
        cond
    }};
    ($cond:expr, no_fs, $($msg:tt)*) => {
        $crate::warn_once!(@once $cond,
            $crate::util::log::Log::NO_FS.err($crate::message!($($msg)*)))
    };
    ($cond:expr, $fs:expr, $($msg:tt)*) => {
        $crate::warn_once!(@once $cond, $fs.log().err($crate::message!($($msg)*)))
    };
}

/// This call site, "file:line", as a C string that lives forever: what a
/// message says it came from, where C passes __func__.
#[macro_export]
macro_rules! here {
    () => {
        const {
            match ::core::ffi::CStr::from_bytes_with_nul(
                ::core::concat!(::core::file!(), ":", ::core::line!(), "\0").as_bytes()
            ) {
                Ok(s) => s,
                Err(_) => panic!("a NUL in file!()"),
            }
        }
    };
}

/// here!(), as a str: for a message that prints it.
#[macro_export]
macro_rules! here_str {
    () => {
        ::core::concat!(::core::file!(), ":", ::core::line!())
    };
}
