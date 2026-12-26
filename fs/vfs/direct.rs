// SPDX-License-Identifier: GPL-2.0

//! O_DIRECT reads: into the user's buffer, a bio of its pages at a time, each
//! through the read path. Each bio's read is a task, its rbio the home of its
//! box, from a pool of the module's: a box is freed when its task is done,
//! after the dio's ended - when the filesystem may be gone. The first bio's
//! task is the dio's: it sets up the bios in order, and reads the first:
//! started, then the rest started - each a split, a task in the dio's Scope,
//! what it read put there - then the splits awaited, if there are any, then
//! the first; and the dio's ended: the kiocb's completion, or the caller
//! waiting for it.

use crate::os::kiocb::{Kiocb, Owed, Taken};
use super::file::InodeFile;
use crate::c;
use crate::os::kernel::SECTOR_SIZE;
use crate::data::{extents::ReadFlags, read::{self, ReadErrRef, ReadErrReport, Rbio}};
use crate::opts::IoOpts;
use crate::snapshots::subvolume::SubvolInum;
use crate::posix::inode_info::PagecacheAdd;
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::os::blkdev::plugged;
use crate::os::bio::{Bio, BvecMempool, Holds};
use crate::util::gather::{Gather, Scope};
use crate::os::iov_iter::IovIter;
use crate::os::user_pages::{Callers, Pinned, UserPage};
use crate::os::kernel::unlikely;
use crate::os::module::{Quiesced, ThisModule};
use crate::util::late::{Late, ModuleInit};
use crate::util::rcu_pending::RcuPool;
use crate::util::task::{waiter, Resume, Spawn, TaskPool, TaskSlot};
use core::pin::pin;
use core::ptr::NonNull;
use cstruct_macros::{args_stored_once, in_place};
use pin_init::{pin_data, pin_init, stack_pin_init};

type F = ReadFlags;
type Splits<'s> = Scope<'s, Result<(), BchError>, waiter::Async>;
type DioPool<P> = TaskPool<DioRead<P>, DioFut<'static, P>>;
type SplitPool<P> = TaskPool<DioRead<P>, SplitFut<'static, 'static, P>>;

static DIOS_PINNED: Late<DioPool<Pinned>, ModuleInit> = ::pin_init::zeroed();
static DIOS_CALLERS: Late<DioPool<Callers>, ModuleInit> = ::pin_init::zeroed();
static SPLITS_PINNED: Late<SplitPool<Pinned>, ModuleInit> = ::pin_init::zeroed();
static SPLITS_CALLERS: Late<SplitPool<Callers>, ModuleInit> = ::pin_init::zeroed();
static DIO_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();
static SPLIT_BVECS: Late<BvecMempool, ModuleInit> = ::pin_init::zeroed();

/// The pools a dio read's boxes come from, by its pages.
trait DioPools: UserPage {
    fn dios() -> &'static DioPool<Self>;
    fn splits() -> &'static SplitPool<Self>;
}

impl DioPools for Pinned {
    fn dios() -> &'static DioPool<Self> {
        &DIOS_PINNED
    }

    fn splits() -> &'static SplitPool<Self> {
        &SPLITS_PINNED
    }
}

impl DioPools for Callers {
    fn dios() -> &'static DioPool<Self> {
        &DIOS_CALLERS
    }

    fn splits() -> &'static SplitPool<Self> {
        &SPLITS_CALLERS
    }
}

pub fn pools_init(m: &ThisModule) -> Result<(), BchError> {
    DIOS_PINNED.init(m, || RcuPool::rcu(4))?;
    DIOS_CALLERS.init(m, || RcuPool::rcu(4))?;
    SPLITS_PINNED.init(m, || RcuPool::rcu(1))?;
    SPLITS_CALLERS.init(m, || RcuPool::rcu(1))?;
    DIO_BVECS.init(m, || BvecMempool::new(4))?;
    Ok(SPLIT_BVECS.init(m, || BvecMempool::new(1))?)
}

pub fn pools_exit(q: &Quiesced<'_>) {
    SPLIT_BVECS.exit(q);
    DIO_BVECS.exit(q);
    SPLITS_CALLERS.exit(q);
    SPLITS_PINNED.exit(q);
    DIOS_CALLERS.exit(q);
    DIOS_PINNED.exit(q);
}

type Ret = Result<usize, BchError>;

/// A dio's end - the read's and the write's: what it owes its kiocb, which
/// lends it the inode, and the filesystem, till it's completed.
pub(super) type End = Owed<Ret, InodeFile>;

/// A bio's read, P what its bio has of the user's pages: Pinned, a
/// user-backed iter's, or the caller's - the home of its task's box.
#[pin_data]
struct DioRead<P: UserPage> {
    #[pin]
    rbio: Rbio<Holds<P>>,
}
crate::has_bio!(DioRead<P>, rbio.bio, owns Holds<P> where P: UserPage);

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
    b.with_vecs(|vecs| P::extract_pages(vecs, iter))?;

    let len = b.range().len();
    let unaligned = len & (SECTOR_SIZE as u32 - 1);
    b.shrink(len - unaligned);
    iter.revert(unaligned as usize);

    if b.range().len() == 0 {
        b.release();
        return Err(Errcode::EFAULT_dio_read_pin_short.into());
    }

    *offset += u64::from(b.range().len());

    if should_dirty {
        b.set_pages_dirty();
    }
    Ok(())
}

/// A split's read, its pages set up already.
#[in_place(SplitFut, SplitStart)]
async fn split_task<'h, 's, P: UserPage>(split: &'h mut DioRead<P>, fs: &'s Fs, inum: SubvolInum, flags: F,
                                         should_dirty: bool) -> Result<(), BchError> {
    let ret = read::read(fs, split.rbio.erased(), inum, flags).await;
    split.rbio.bio.get_mut().release_user_pages(should_dirty).await;
    ret
}

/// What's left of @iter past the dio's first bio, in splits.
#[inline(never)]
#[args_stored_once]
async fn read_splits<P: DioPools>(fs: &Fs, rbio: &Rbio, iter: &mut CallersIter, mut offset: u64,
                                  inum: SubvolInum, flags: F, should_dirty: bool) -> Result<(), BchError> {
    stack_pin_init!(let gather = Gather::new());
    let splits: Splits<'_> = Scope::new(&gather);

    // @iter is the caller's, and gone once this parks: it's walked before the
    // wait, with nothing awaited till then - see CallersIter::new().
    //
    // A split takes as much of @iter as its pages pin into; one that fails
    // pinned none, and has nothing to release
    let started = core::iter::from_fn(|| (iter.get().count() != 0).then(|| {
        let (opts, err_report) = (rbio.opts, rbio.err_report.clone());
        let nr_vecs = iter.get().bio_pages();
        let mut split = TaskSlot::exclusive_bio_in(P::splits(), &SPLIT_BVECS, nr_vecs, c::req_op_REQ_OP_READ,
            |b| pin_init!(DioRead::<P> { rbio <- Rbio::new(opts, inum.subvol, err_report, b.init()) }? BchError))
            .expect("a split's box: its pool waits for an element");
        let pages = split.home().get_mut().rbio.bio.get_mut();
        set_up(pages, iter.get(), &mut offset, should_dirty).map(|()| split)
    }))
    .try_for_each(|split| {
        split?.start_in(&splits, Spawn::Inline, fs.tasks(), SplitStart(fs, inum, flags, should_dirty));
        Ok(())
    });

    splits.wait(Resume::INLINE).await.and(started)
}

#[in_place(DioFut, DioStart)]
async fn dio_task<'h, P: DioPools>(dio: &'h mut DioRead<P>, end: End, mut iter: CallersIter, mut offset: u64,
                                   inum: SubvolInum, flags: F, count: usize) {
    let fs = end.inode().fs();
    let should_dirty = iter.get().user_backed();

    let ret = match set_up(dio.rbio.bio.get_mut(), iter.get(), &mut offset, should_dirty) {
        Err(e) => Err(e),
        Ok(()) => {
            let rbio = dio.rbio.erased();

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
    dio.rbio.bio.get_mut().release_user_pages(should_dirty).await;
}

fn read<'k>(req: &'k mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F, err_report: Option<&ReadErrReport>)
    -> Result<Taken<'k, usize>, BchError>
{
    match iter.user_backed() {
        true  => read_of::<Pinned>(req, iter, flags, err_report),
        false => read_of::<Callers>(req, iter, flags, err_report),
    }
}

fn read_of<'k, P: DioPools>(req: &'k mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F,
                            err_report: Option<&ReadErrReport>) -> Result<Taken<'k, usize>, BchError>
{
    let inode = req.inode();
    let fs = inode.fs();
    let offset = req.pos();
    let opts = inode.io_opts();

    /* bios must be 512 byte aligned: */
    if (offset | iter.count() as u64) & (SECTOR_SIZE - 1) != 0 {
        return Err(fs.err(Errcode::EINVAL_unaligned_io));
    }

    let count = iter.count() as u64;
    let len = count.min(inode.vfs().size().saturating_sub(offset));
    if len == 0 {
        return Ok(Taken::Done(0));
    }

    let rounded = len.next_multiple_of(u64::from(fs.opts().block_size.get()));
    let mut iter = iter.hold_back(if rounded < count { (count - rounded) as usize } else { 0 });

    let inum = inode.inum();
    let flags = F::retry_if_stale | F::may_promote | F::user_mapped | flags;
    let err_report = err_report.map(ReadErrReport::get);
    let dio = TaskSlot::exclusive_bio_in(P::dios(), &DIO_BVECS, iter.bio_pages(), c::req_op_REQ_OP_READ,
        |b| pin_init!(DioRead::<P> { rbio <- Rbio::new(opts, inum.subvol, err_report, b.init()) }? BchError))
        .expect("a dio's box: its pool waits for an element");

    let callers = unsafe { CallersIter::new(&mut iter) };
    let ret = req.take_on(false, |end| dio.start(Spawn::Inline, fs.tasks(),
                                                 DioStart(end, callers, offset, inum, flags, len as usize)));
    drop(iter);
    ret.transpose()
}

pub fn direct_io_read<'k>(req: &'k mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>, flags: F,
                          err_report: Option<&ReadErrReport>) -> Result<Taken<'k, usize>, BchError> {
    let file = req.file();
    if file.has_pagecache() {
        let pos = req.pos();
        if let Some(last) = (pos + iter.count() as u64).checked_sub(1) {
            file.write_and_wait_range(pos, last)?;
        }
    }

    file.accessed();

    plugged(move || read(req, iter, flags, err_report))
}

pub(super) fn read_iter<'k>(req: &'k mut Kiocb<'_, InodeFile>, iter: &mut IovIter<'_>)
    -> Result<Taken<'k, usize>, BchError>
{
    if iter.count() == 0 {
        return Ok(Taken::Done(0)); /* skip atime */
    }

    if req.direct() {
        direct_io_read(req, iter, F::empty(), None)
    } else {
        let _add = req.inode().ei_pagecache_lock.lock::<PagecacheAdd>();
        Ok(Taken::Done(req.filemap_read(iter)?))
    }
}
