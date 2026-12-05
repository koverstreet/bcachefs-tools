// SPDX-License-Identifier: GPL-2.0

//! O_DIRECT reads: into the user's buffer, a bio of its pages at a time, each
//! through the read path. Each bio's read is a task, the rbio a local of its
//! future, in a box from a pool of the module's: a box is freed when its task
//! is done, after the dio's ended - when the filesystem may be gone. The first
//! bio's task is the dio's: it sets up the bios in order, and
//! reads the first: started, then the rest started - each a split, a task in
//! the dio's Scope, what it read put there - then the splits awaited, if there are
//! any, then the first; and the dio's ended: the kiocb's completion, or the
//! caller waiting for it.

use crate::os::kiocb::{Kiocb, Owed, SyncEnd};
use crate::os::ops::IntoRaw;
use super::file::InodeFile;
use crate::c;
use crate::data::{extents::ReadFlags, read::{self, ReadErrRef, ReadErrReport, Rbio}};
use crate::opts::InodeOpts;
use crate::snapshots::subvolume::SubvolInum;
use crate::vfs::inode::PagecacheAdd;
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::posix::inode_opts::get_inode;
use crate::os::blkdev::plugged;
use crate::os::bio::{Bio, BvecMempool, Holds};
use crate::util::gather::{Gather, Scope};
use crate::os::iov_iter::IovIter;
use crate::os::user_pages::{Callers, Pinned, UserPage};
use crate::os::kernel::unlikely;
use crate::os::module::{Quiesced, ThisModule};
use crate::util::late::{Late, ModuleInit};
use crate::util::mempool::Mempool;
use crate::util::sleep::Sleep;
use crate::util::task::{exclusive_size, waiter, CompletionReturn, DoneWith, Resume, Return, Spawn, UninitSlot,
                        WaitSync};
use core::pin::pin;
use core::ptr::NonNull;
use core::task::Poll;
use cstruct_macros::{args_stored_once, in_place};
use pin_init::{stack_pin_init, stack_try_pin_init};

type F = ReadFlags;
type Splits<'s> = Scope<'s, Result<(), BchError>, waiter::Async>;
type DioPool = &'static Mempool<DioFut<Pinned>>;
type SplitPool = &'static Mempool<SplitFut<'static, Pinned>>;

static DIOS: Late<Mempool<DioFut<Pinned>>, ModuleInit> = ::pin_init::zeroed();
static SPLITS: Late<Mempool<SplitFut<'static, Pinned>>, ModuleInit> = ::pin_init::zeroed();
static DIO_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();
static SPLIT_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    let dio = exclusive_size::<(), DioFut<Pinned>, DioPool>()
        .max(exclusive_size::<(), DioFut<Callers>, DioPool>());
    let split = exclusive_size::<(), SplitFut<'static, Pinned>, SplitPool>()
        .max(exclusive_size::<(), SplitFut<'static, Callers>, SplitPool>());
    DIOS.init(m, || Mempool::with_size(4, dio))?;
    SPLITS.init(m, || Mempool::with_size(1, split))?;
    DIO_BVECS.init(m, || BvecMempool::new(4))?;
    Ok(SPLIT_BVECS.init(m, || BvecMempool::new(1))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    SPLIT_BVECS.exit(q);
    DIO_BVECS.exit(q);
    SPLITS.exit(q);
    DIOS.exit(q);
}

type Ret = Result<usize, BchError>;

/// A dio's end - the read's and the write's: what it owes its kiocb, which
/// lends it the inode, and the filesystem, till it's completed.
pub(super) type End = Owed<CallerEnd, InodeFile>;

/// A sync dio's end: what it returns its caller, who waits.
pub(super) struct CallerEnd(Return<Ret, waiter::Sync>);

impl SyncEnd<Ret> for CallerEnd {
    fn complete(self, ret: Ret) {
        self.0.complete(ret)
    }
}

/// If @sync, the dio's caller's end: @slot's return, for the dio, and its
/// wait, for the caller.
pub(super) fn sync_end(sync: bool, slot: &mut DoneWith<Ret, waiter::Sync>)
    -> (Option<CallerEnd>, Option<CompletionReturn<'_, Ret, waiter::Sync>>)
{
    if !sync {
        return (None, None);
    }
    let (wait, r) = CompletionReturn::new(slot, waiter::Sync::current());
    (Some(CallerEnd(r)), Some(wait))
}

/// A bio's read, P what its bio has of the user's pages: Pinned, a
/// user-backed iter's, or the caller's.
type DioRbio<P> = Rbio<Holds<P>>;

struct CallersIter(NonNull<IovIter<'static>>);

unsafe impl Send for CallersIter {}

impl CallersIter {
    /// # Safety
    /// For the dio's task, started inline: @iter is the caller's, gone once
    /// start() returns - when the task first parks - so it's only
    /// got from in the task's first poll.
    unsafe fn new(iter: &mut IovIter<'_>) -> Self {
        CallersIter(NonNull::from(iter).cast())
    }

    fn get(&mut self) -> &mut IovIter<'_> {
        unsafe { self.0.cast().as_mut() }
    }
}

fn set_up<P: UserPage>(b: &mut Bio<Holds<P>>, iter: &mut IovIter<'_>, offset: &mut u64, should_dirty: bool)
    -> Result<(), BchError>
{
    b.set_opf(c::req_op_REQ_OP_READ | c::REQ_SYNC);
    b.set_sector(*offset >> 9);
    P::extract_pages(b, iter)?;

    *offset += u64::from(b.range().len());

    if should_dirty {
        b.set_pages_dirty();
    }
    Ok(())
}

/// A split's read of @pages, set up already.
#[in_place(SplitFut)]
#[allow(clippy::too_many_arguments)]
async fn split_task<'s, P: UserPage>(fs: &'s Fs, pages: Bio<Holds<P>>, opts: InodeOpts, err_report: Option<ReadErrRef>,
                                     inum: SubvolInum, flags: F, should_dirty: bool) -> Result<(), BchError> {
    stack_try_pin_init!(let split: DioRbio<P> =? Rbio::new(opts, inum.subvol as u32, err_report, Ok(pages)));
    let ret = read::read(fs, split.erased(), inum, flags).await;
    split.get_mut().bio.get_mut().release_user_pages(should_dirty).await;
    ret
}

/// What's left of @iter past the dio's first bio, in splits.
#[inline(never)]
#[args_stored_once]
async fn read_splits<P: UserPage>(fs: &Fs, rbio: &Rbio, iter: &mut CallersIter, mut offset: u64,
                                  inum: SubvolInum, flags: F, should_dirty: bool) -> Result<(), BchError> {
    stack_pin_init!(let gather = Gather::new());
    let splits: Splits<'_> = Scope::new(&gather);

    // @iter is the caller's, and gone once this parks: it's walked before the
    // wait, with nothing awaited till then - see CallersIter::new().
    //
    // A split takes as much of @iter as its pages pin into; one that fails
    // pinned none, and has nothing to release
    let started = core::iter::from_fn(|| (iter.get().count() != 0).then(|| {
        let mut pages = Bio::<Holds<P>>::with_room(&SPLIT_BVECS, iter.get().bio_pages(), c::req_op_REQ_OP_READ);
        set_up(&mut pages, iter.get(), &mut offset, should_dirty).map(|()| pages)
    }))
    .try_for_each(|pages| {
        let (pages, opts, err_report) = (pages?, rbio.opts, rbio.err_report.clone());
        UninitSlot::new(&*SPLITS).expect("a split's box: its pool waits for an element").no_home()
            .start_in(&splits, Spawn::Inline, fs.tasks(),
                      move || split_task(fs, pages, opts, err_report, inum, flags, should_dirty));
        Ok(())
    });

    splits.wait(Resume::INLINE).await.and(started)
}

#[in_place(DioFut)]
#[allow(clippy::too_many_arguments)]
async fn dio_task<P: UserPage>(end: End, mut iter: CallersIter, mut offset: u64, opts: InodeOpts,
                               err_report: Option<ReadErrRef>, inum: SubvolInum, flags: F, count: usize) {
    let fs = end.inode().fs();
    let should_dirty = iter.get().user_backed();

    let pages = Bio::<Holds<P>>::with_room(&DIO_BVECS, iter.get().bio_pages(), c::req_op_REQ_OP_READ);
    stack_try_pin_init!(let dio: DioRbio<P> = Rbio::new(opts, inum.subvol as u32, err_report, Ok(pages)));
    let mut dio = dio.expect("an rbio's init, of a bio made already, can't fail");

    let ret = match set_up(dio.as_mut().get_mut().bio.get_mut(), iter.get(), &mut offset, should_dirty) {
        Err(e) => Err(e),
        Ok(()) => {
            let rbio = dio.erased();

            let first = pin!(read::read(fs, rbio, inum, flags));
            let first = crate::eager!(first);

            let splits = if unlikely(iter.get().count() != 0) {
                read_splits::<P>(fs, rbio, &mut iter, offset, inum, flags, should_dirty).await
            } else {
                Ok(())
            };
            first.await.and(splits)
        }
    };

    /*
     * no_poison_check asks for what is physically there. The read still
     * failed, and said so - err_report carries which errors - but the bytes
     * it got are in the caller's buffer, and replacing the count with the
     * error is what throws them away.
     */
    end.complete(match ret {
        Err(e) if !flags.contains(F::no_poison_check) => Err(e),
        _ => Ok(count),
    });
    dio.get_mut().bio.get_mut().release_user_pages(should_dirty).await;
}

fn read(req: &mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F, err_report: Option<&ReadErrReport>)
    -> Result<Poll<usize>, BchError>
{
    match iter.user_backed() {
        true  => read_of::<Pinned>(req, iter, flags, err_report),
        false => read_of::<Callers>(req, iter, flags, err_report),
    }
}

fn read_of<P: UserPage>(req: &mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F,
                        err_report: Option<&ReadErrReport>) -> Result<Poll<usize>, BchError>
{
    let inode = req.inode();
    let fs = inode.fs();
    let offset = req.pos();
    let opts = get_inode(fs, &inode.inode());

    /* bios must be 512 byte aligned: */
    if (offset | iter.count() as u64) & (c::SECTOR_SIZE as u64 - 1) != 0 {
        return Err(fs.err(Errcode::EINVAL_unaligned_io));
    }

    let count = iter.count() as u64;
    let len = count.min(inode.vfs().size().saturating_sub(offset));
    if len == 0 {
        return Ok(Poll::Ready(0));
    }

    let rounded = len.next_multiple_of(u64::from(fs.opts().block_size.get()));
    let mut iter = iter.hold_back(if rounded < count { (count - rounded) as usize } else { 0 });

    let inum = inode.inum();
    let dio = UninitSlot::new(&*DIOS)?.no_home();
    let flags = F::retry_if_stale | F::may_promote | F::user_mapped | flags;
    let err_report = err_report.map(ReadErrReport::get);

    let mut slot = DoneWith::new();
    let (caller, wait) = sync_end(req.is_sync(), &mut slot);
    let end = unsafe { req.owed(caller) };

    let callers = unsafe { CallersIter::new(&mut iter) };
    dio.start(Spawn::Inline, fs.tasks(),
              move || dio_task::<P>(end, callers, offset, opts, err_report, inum, flags, len as usize));
    drop(iter);

    match wait {
        None => Ok(Poll::Pending),
        Some(wait) => wait.wait_sync(Sleep::UNINTERRUPTIBLE)
            .expect("a dio's task, ended with what it read").map(Poll::Ready),
    }
}

pub fn direct_io_read(req: &mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F,
                      err_report: Option<&ReadErrReport>) -> Result<Poll<usize>, BchError> {
    let file = req.file();
    if file.has_pagecache() {
        let pos = req.pos();
        if let Some(last) = (pos + iter.count() as u64).checked_sub(1) {
            file.write_and_wait_range(pos, last)?;
        }
    }

    file.accessed();

    let ret = plugged(|| read(req, iter, flags, err_report))?;
    if let Poll::Ready(n) = ret {
        req.advance(n as u64);
    }
    Ok(ret)
}

pub(super) fn read_iter(req: &mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>) -> isize {
    if iter.count() == 0 {
        return 0; /* skip atime */
    }

    if req.direct() {
        direct_io_read(req, iter, F::empty(), None).into_raw()
    } else {
        let _add = req.inode().ei_pagecache_lock.lock::<PagecacheAdd>();
        req.filemap_read(iter)
    }
}
