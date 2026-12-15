// SPDX-License-Identifier: GPL-2.0

//! The VFS's kiocb: a read or a write of a file, at a position - done by the
//! call it's passed to, or for an async one, queued and completed later.

use crate::c;
use crate::util::errno::Errno;
use crate::os::file::{Any, File, FsFile};
use crate::os::iov_iter::IovIter;
use crate::os::kernel::{KthreadMm, Mm};
use crate::os::ops::IntoRaw;
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, CompletionReturn, DoneWith, Return, WaitSync};
use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::NonNull;

/// A kiocb of a file of D's, borrowed from the VFS for a call.
pub struct Kiocb<'a, D = Any>(&'a mut c::kiocb, PhantomData<&'a File<D>>);

impl<'a, D> Kiocb<'a, D> {
    /// # Safety
    /// @k is valid, and used by nothing else, for 'a: the VFS's, for the call
    /// it's passed to; its file is D's.
    pub unsafe fn from_raw(k: *mut c::kiocb) -> Self {
        Self(unsafe { &mut *k }, PhantomData)
    }

    /// A synchronous one of our own, in @slot, of @file from @pos:
    /// init_sync_kiocb().
    pub fn sync(slot: &'a mut MaybeUninit<c::kiocb>, file: &'a File<D>, pos: c::loff_t) -> Self {
        unsafe { c::init_sync_kiocb(slot.as_mut_ptr(), file.as_ptr()) };
        let k = unsafe { slot.assume_init_mut() };
        k.ki_pos = pos;
        Self(k, PhantomData)
    }

    pub fn as_ptr(&mut self) -> *mut c::kiocb {
        self.0
    }

    /// Open for the call, and after: the VFS holds it until the kiocb's done.
    pub fn file(&self) -> &'a File<D> {
        unsafe { &*self.0.ki_filp.cast::<File<D>>() }
    }

    pub fn pos(&self) -> u64 {
        self.0.ki_pos as u64
    }

    pub fn advance(&mut self, bytes: u64) {
        self.0.ki_pos += bytes as i64;
    }

    pub fn direct(&self) -> bool {
        self.0.ki_flags & c::IOCB_DIRECT as i32 != 0
    }

    /// filemap_read(): a buffered read, through the page cache - what it read.
    pub fn filemap_read(&mut self, iter: &mut IovIter<'_>) -> Result<usize, Errno> {
        let ret = unsafe { c::filemap_read(self.0, iter.as_ptr(), 0) };
        Errno::from_ret(ret as i64).map_or(Ok(ret as usize), Err)
    }

    /// is_sync_kiocb(): done by the call, not completed later.
    pub fn is_sync(&self) -> bool {
        self.0.ki_complete.is_none()
    }

    /// iocb_is_dsync(): a write to be durable when it's done - O_DSYNC, or a
    /// sync inode.
    pub fn is_dsync(&self) -> bool {
        unsafe { c::iocb_is_dsync(&*self.0) }
    }

    /// generic_write_checks(): @iter cut to what may be written at pos() -
    /// moved to the end for O_APPEND. How much that is: 0, nothing to write.
    pub fn write_checks(&mut self, iter: &mut IovIter<'_>) -> Result<usize, Errno> {
        let ret = unsafe { c::generic_write_checks(self.0, iter.as_ptr()) };
        Errno::from_ret(ret as i64).map_or(Ok(ret as usize), Err)
    }

    /// The @written bytes just written synced, for O_SYNC and O_DSYNC:
    /// generic_write_sync() - @written, or the error syncing them.
    pub fn write_sync(&mut self, written: usize) -> Result<usize, Errno> {
        let ret = unsafe { c::generic_write_sync(self.0, written as isize) };
        Errno::from_ret(ret as i64).map_or(Ok(ret as usize), Err)
    }

    /// Taken on by @start, which is handed what's owed the kiocb, to complete
    /// once its IO's done: an async kiocb's completion - and Queued, which
    /// the VFS keeps the kiocb for - or, @sync, as a sync kiocb always is,
    /// this caller's end, waited for here: Done, what the IO completed it
    /// with, the kiocb's position moved past what it did.
    ///
    /// Either way the kiocb's borrowed for 'k: once it's queued, the IO may
    /// complete and the VFS free it, and nothing of the call's may reach it.
    pub fn take_on<'k, E>(&'k mut self, sync: bool, start: impl FnOnce(Owed<Result<usize, E>, D>))
        -> Taken<'k, Result<usize, E>>
    {
        let mut slot = DoneWith::new();
        let (wait, ret) = match sync || self.is_sync() {
            true  => {
                let (wait, ret) = CompletionReturn::new(&mut slot, waiter::Sync::current());
                (Some(wait), Some(ret))
            }
            false => (None, None),
        };
        start(Owed { kiocb: NonNull::from(&mut *self.0), sync: ret, mm: Mm::current(), _d: PhantomData });

        let Some(wait) = wait else {
            return Taken::Queued(Queued(PhantomData));
        };
        let ret = wait.wait_sync(Sleep::UNINTERRUPTIBLE).expect("a kiocb's IO, ended with what it did");
        if let Ok(n) = ret {
            self.advance(n as u64);
        }
        Taken::Done(ret)
    }
}

/// A call that's taken its kiocb on: Done, with what its IO completed it
/// with - or Queued, the IO in flight, the kiocb the VFS's to keep.
pub enum Taken<'k, R> {
    Done(R),
    Queued(Queued<'k>),
}

impl<'k, T, E> Taken<'k, Result<T, E>> {
    pub fn transpose(self) -> Result<Taken<'k, T>, E> {
        match self {
            Taken::Done(r)   => r.map(Taken::Done),
            Taken::Queued(q) => Ok(Taken::Queued(q)),
        }
    }
}

/// An async kiocb, taken on for its completion, and borrowed for as long as
/// this is: take_on()'s alone to make, and given back to the VFS,
/// -EIOCBQUEUED, by into_raw() - os's alone to call, as the call returns.
/// Dropped instead, the VFS would be told the call's done and free the kiocb
/// under its IO: that's a bug, which panics.
#[must_use = "the VFS keeps a queued kiocb only if it's told: return it"]
pub struct Queued<'k>(PhantomData<&'k mut ()>);

impl Queued<'_> {
    pub(in crate::os) fn into_raw(self) -> isize {
        let _ = ManuallyDrop::new(self);
        -(c::EIOCBQUEUED as isize)
    }
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        panic!("a queued kiocb, dropped: the VFS would free it under its IO");
    }
}

impl<'a, D: FsFile> Kiocb<'a, D> {
    pub fn inode(&self) -> &'a D::Inode {
        self.file().inode()
    }
}

/// What a call owes its kiocb, once take_on() has it: an async kiocb's
/// completion, or the end of a caller that waits for it - R, what it read or
/// wrote, or its error, given once. Made by take_on() alone, which either
/// waits for it or has the VFS keep the kiocb: so while it's owed, the
/// kiocb's file is held - the aio or io_uring request's, put once it's
/// completed, or the caller's, which waits - and file() and inode() lend it,
/// complete() ending the loan. And so is its submitter's address space,
/// which use_mm() lends.
pub struct Owed<R, D = Any> {
    kiocb: NonNull<c::kiocb>,
    /// The caller's end, if it waits; else the kiocb's ki_complete
    sync:  Option<Return<R, waiter::Sync>>,
    /// The submitter's - None for a kthread's
    mm:    Option<Mm>,
    _d:    PhantomData<fn() -> D>,
}

// completed by whichever thread finishes the IO
unsafe impl<R: Send, D> Send for Owed<R, D> {}

impl<R, D> Owed<R, D> {
    pub fn file(&self) -> &File<D> {
        unsafe { &*(*self.kiocb.as_ptr()).ki_filp.cast::<File<D>>() }
    }

    /// An async kiocb's position moved on @bytes, before it's completed:
    /// what was written. A sync one's caller moves its own.
    pub fn advance(&mut self, bytes: u64) {
        if self.sync.is_none() {
            unsafe { (*self.kiocb.as_ptr()).ki_pos += bytes as i64 };
        }
    }

    /// Its submitter's address space, this kthread in it till the guard's
    /// dropped: for a worker doing its IO. None if a kthread submitted it, or
    /// if this task has one of its own: the submitter, still running its IO.
    pub fn use_mm(&self) -> Option<KthreadMm<'_>> {
        if let Some(mm) = Mm::current() {
            crate::warn_on_once!(Some(mm) != self.mm);
            return None;
        }

        // SAFETY: the submitter's, held while its IO is: an async kiocb's
        // address space outlives the requests it has in flight, and a sync
        // one's caller waits
        self.mm.map(|mm| unsafe { mm.use_in_kthread() })
    }

    pub fn complete(self, ret: R)
    where
        R: IntoRaw<isize>,
    {
        match self.sync {
            Some(s) => s.complete(ret),
            None => {
                let k = self.kiocb.as_ptr();
                unsafe { ((*k).ki_complete.expect("an async kiocb's completion"))(k, ret.into_raw()) }
            }
        }
    }
}

impl<R, D: FsFile> Owed<R, D> {
    pub fn inode(&self) -> &D::Inode {
        self.file().inode()
    }
}
