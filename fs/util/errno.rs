// SPDX-License-Identifier: GPL-2.0

//! Errno: the OS saying no - a Linux errno, as C returns one: what the
//! library's own errors come down to. Its numbers are c::'s - the kernel's
//! bindings, or linux-raw-sys's in userspace - and its name, "ENOENT", ours in
//! both builds.

use core::fmt;
use core::num::NonZeroU16;
use core::ptr::NonNull;
use crate::c;

/// An errno: positive, as C's -errno is only at the boundary, and never 0 -
/// success isn't an error, and Option<Errno> is the same two bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Errno(NonZeroU16);

/// The most a C return's error is: -MAX_ERRNO..0, as an ERR_PTR() is of
/// addresses.
const MAX_ERRNO: i64 = 4095;

impl Errno {
    /// @e, of either sign; None for 0.
    pub const fn new(e: i32) -> Option<Self> {
        let e = e.unsigned_abs();
        assert!(e <= MAX_ERRNO as u32, "errno past MAX_ERRNO");
        match NonZeroU16::new(e as u16) {
            Some(e) => Some(Errno(e)),
            None    => None,
        }
    }

    /// A C return's error: one of the top MAX_ERRNO negative numbers. None
    /// for anything else.
    pub fn from_ret(ret: i64) -> Option<Self> {
        if -MAX_ERRNO <= ret && ret < 0 { Self::new(ret as i32) } else { None }
    }

    /// Positive.
    pub fn get(self) -> u16 {
        self.0.get()
    }

    /// Negative, as C returns it.
    pub fn to_errno(self) -> i32 {
        -i32::from(self.get())
    }

    /// Its name - "ENOENT" - if it's an errno this build knows.
    pub fn name(self) -> Option<&'static str> {
        errname(self.get().into())
    }

    /// ERR_PTR(): as a pointer that's an error or not.
    pub fn err_ptr<T>(self) -> *mut T {
        self.to_errno() as isize as *mut T
    }
}

/// A result as C returns it: 0, or the -errno its error comes down to.
pub fn result_to_ret<E: Into<Errno>>(ret: Result<(), E>) -> i32 {
    ret.map_or_else(|e| e.into().to_errno(), |()| 0)
}

/// What can't fail: an infallible initializer, where a fallible one goes.
impl From<core::convert::Infallible> for Errno {
    fn from(e: core::convert::Infallible) -> Self {
        match e {}
    }
}

impl From<crate::util::alloc::AllocError> for Errno {
    fn from(_: crate::util::alloc::AllocError) -> Self {
        Errno::ENOMEM
    }
}

/// The kernel crate's Box and Arc fail with an AllocError of their own.
#[cfg(kernel)]
impl From<kernel::alloc::AllocError> for Errno {
    fn from(_: kernel::alloc::AllocError) -> Self {
        Errno::ENOMEM
    }
}

#[cfg(kernel)]
impl From<kernel::error::Error> for Errno {
    fn from(e: kernel::error::Error) -> Self {
        Errno::new(e.to_errno()).expect("a kernel error, not 0")
    }
}

#[cfg(feature = "std")]
impl From<rustix::io::Errno> for Errno {
    fn from(e: rustix::io::Errno) -> Self {
        Errno::new(e.raw_os_error()).expect("an errno, not 0")
    }
}

/// A failed std I/O call: its errno - or with none behind it, EIO, which
/// nothing matches by accident.
#[cfg(feature = "std")]
impl From<std::io::Error> for Errno {
    fn from(e: std::io::Error) -> Self {
        e.raw_os_error().and_then(Errno::new).unwrap_or(Errno::EIO)
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None       => write!(f, "errno {}", self.get()),
        }
    }
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Errno({self})")
    }
}

impl core::error::Error for Errno {}

/// A C call's int: its value, or its -errno.
pub fn ret_to_result(ret: i32) -> Result<i32, Errno> {
    Errno::from_ret(ret.into()).map_or(Ok(ret), Err)
}

pub fn ret_to_result_void(ret: i32) -> Result<(), Errno> {
    ret_to_result(ret).map(|_| ())
}

/// ret_to_result(), of a loff_t: a position, or a -errno.
pub fn loff_to_result(ret: i64) -> Result<u64, Errno> {
    Errno::from_ret(ret).map_or(Ok(ret as u64), Err)
}

/// A pointer from C that's an ERR_PTR() on failure, and never NULL: its
/// error, or it.
pub fn errptr_to_result<T>(p: NonNull<T>) -> Result<NonNull<T>, Errno> {
    Errno::from_ret(p.as_ptr() as isize as i64).map_or(Ok(p), Err)
}

/// The errnos, by name - Errno::ENOENT - and their names, ours in both builds:
/// the kernel's errname() has none without CONFIG_SYMBOLIC_ERRNAME. Not
/// EWOULDBLOCK or EDEADLOCK: they're EAGAIN and EDEADLK.
macro_rules! errnos {
    ($(#[$cfg:meta] $($e:ident)*);* $(;)?) => {
        #[allow(non_upper_case_globals)]
        impl Errno {
            $($(#[$cfg] pub const $e: Errno = match Errno::new(c::$e as i32) {
                Some(e) => e,
                None    => panic!("errno 0"),
            };)*)*
        }

        fn errname(err: u32) -> Option<&'static str> {
            $($(#[$cfg] if err == c::$e { return Some(stringify!($e)); })*)*
            None
        }
    };
}

errnos!(
    #[cfg(all())]
        EPERM ENOENT ESRCH EINTR EIO ENXIO E2BIG ENOEXEC EBADF ECHILD EAGAIN ENOMEM EACCES EFAULT
        ENOTBLK EBUSY EEXIST EXDEV ENODEV ENOTDIR EISDIR EINVAL ENFILE EMFILE ENOTTY ETXTBSY EFBIG
        ENOSPC ESPIPE EROFS EMLINK EPIPE EDOM ERANGE EDEADLK ENAMETOOLONG ENOLCK ENOSYS ENOTEMPTY
        ELOOP ENOMSG EIDRM ECHRNG EL2NSYNC EL3HLT EL3RST ELNRNG EUNATCH ENOCSI EL2HLT EBADE EBADR
        EXFULL ENOANO EBADRQC EBADSLT EBFONT ENOSTR ENODATA ETIME ENOSR ENONET ENOPKG EREMOTE
        ENOLINK EADV ESRMNT ECOMM EPROTO EMULTIHOP EDOTDOT EBADMSG EOVERFLOW ENOTUNIQ EBADFD
        EREMCHG ELIBACC ELIBBAD ELIBSCN ELIBMAX ELIBEXEC EILSEQ ERESTART ESTRPIPE EUSERS ENOTSOCK
        EDESTADDRREQ EMSGSIZE EPROTOTYPE ENOPROTOOPT EPROTONOSUPPORT ESOCKTNOSUPPORT EOPNOTSUPP
        EPFNOSUPPORT EAFNOSUPPORT EADDRINUSE EADDRNOTAVAIL ENETDOWN ENETUNREACH ENETRESET
        ECONNABORTED ECONNRESET ENOBUFS EISCONN ENOTCONN ESHUTDOWN ETOOMANYREFS ETIMEDOUT
        ECONNREFUSED EHOSTDOWN EHOSTUNREACH EALREADY EINPROGRESS ESTALE EUCLEAN ENOTNAM ENAVAIL
        EISNAM EREMOTEIO EDQUOT ENOMEDIUM EMEDIUMTYPE ECANCELED ENOKEY EKEYEXPIRED EKEYREVOKED
        EKEYREJECTED EOWNERDEAD ENOTRECOVERABLE ERFKILL EHWPOISON;
    // the kernel's own, which never reach userspace
    #[cfg(kernel)]
        ERESTARTSYS ERESTARTNOINTR ERESTARTNOHAND ENOIOCTLCMD ERESTART_RESTARTBLOCK EPROBE_DEFER
        EOPENSTALE ENOPARAM EBADHANDLE ENOTSYNC EBADCOOKIE ENOTSUPP ETOOSMALL ESERVERFAULT EBADTYPE
        EJUKEBOX EIOCBQUEUED ERECALLCONFLICT ENOGRACE;
);
