// SPDX-License-Identifier: GPL-2.0

//! The async object lists - c->async_objs - and debugfs async_objs/, a
//! file per list.
//!
//! Everything in flight is to be introspectable, even what's short-lived and
//! high-rate: a fast_list makes listing an object about as cheap as taking a
//! ref. A listable type implements AsyncObj - which list, and how it's
//! shown - holds its place on the list in a field, a Placed Listed, which
//! takes it off as it's freed, before the grace period; and is
//! !FreeAnytime - an RcuMember's, or an RcuDropMember's - so its owner frees
//! it a grace period after it's off.
//!
//! XXX: !FreeAnytime is honored by what frees through an allocator; a listed
//! object on the stack would be freed at once. None is, but nothing yet
//! stops one.

use crate::data::{read::Rbio, update_task::Update};
use crate::data_structures::fast_list::FastList;
use crate::errcode::Errcode;
use crate::fs::Fs;
use crate::util::{alloc::init_or, task::TaskList, Printbuf};
use cstruct_macros::{placed, Init, MaybeZeroable};
use pin_init::pin_data;

#[placed(Fs.async_objs)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, Init)]
pub struct AsyncObjs {
    #[pin]
    #[init(init_or(FastList::new(), Errcode::ENOMEM_async_obj_init))]
    pub(crate) data_update: FastList<Update>,
    #[pin]
    #[init(init_or(FastList::new(), Errcode::ENOMEM_async_obj_init))]
    pub(crate) rbio: FastList<Rbio>,
    #[pin]
    #[init(init_or(TaskList::new(), Errcode::ENOMEM_async_obj_init))]
    pub(crate) tasks: TaskList,
}

// ── Listing an object ────────────────────────────────────────────────────

/// What's on a list - its Listed's, a field of it - and freed a grace period
/// after it's off, as the debugfs walk, under RCU, needs.
///
/// # Safety
/// What its to_text() reads beyond itself, through pointers, is freed a grace
/// period after it's off too.
///
/// XXX: unsound, as C's walk was racy. The walk reads an object through a
/// &T - from Placed's container() to the list, to to_text() - while its
/// owner may hold it by &mut on another CPU: an update's task writes its
/// DataUpdate through Body's and Ready's DerefMut, and its rbio through
/// AwaitingRead::rbio_mut(), its IO advancing the bio to_text() prints. A
/// &T beside a &mut T is UB whatever's read, and a field written as it's
/// read a data race. What the walk needs is a volatile view of T - never a
/// &T, each field loaded as Volatile loads it - and to_text() written
/// against that; we have no way yet of saying "T, but volatile".
pub unsafe trait AsyncObj: Sized {
    fn list(lists: &AsyncObjs) -> &FastList<Self>;

    fn to_text(&self, out: &mut Printbuf, fs: &Fs);
}

impl Fs {
    pub fn tasks(&self) -> &TaskList {
        &self.async_objs.tasks
    }
}

// ── The lists, and their debugfs files ───────────────────────────────────

pub(crate) use lists::debugfs_init;

pub mod lists {
use core::convert::Infallible;
use core::future::Future;
use core::marker::PhantomData;
use crate::data::{read::Rbio, update_task::Update};
use crate::debug::async_objs::{AsyncObj, AsyncObjs};
use crate::debug::debug::{FsDir, Tasks};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::os::debugfs::{DebugFile, DebugOut};
use crate::util::{place::Contained, rcu::{self, FreeAnytime}};

/// A list of T's file: each object, by its to_text().
pub struct ListFile<T>(Infallible, PhantomData<T>);

impl<T: AsyncObj + 'static> DebugFile for ListFile<T> {
    type Obj = AsyncObjs;

    async fn show(lists: &AsyncObjs, out: &mut DebugOut) -> Result<(), BchError> {
        let fs = lists.container();
        let list = T::list(lists);

        let mut next = 0;
        out.print_each(|out| {
            let rcu = rcu::read_lock();
            let Some((idx, obj)) = list.items_from(next, &rcu).next() else {
                return Ok(false);
            };

            // SAFETY: AsyncObj's - but see the XXX
            unsafe { obj.as_ref() }.to_text(out, fs);
            next = idx + 1;
            Ok(true)
        }).await
    }
}

enum TaskListFile {}

impl DebugFile for TaskListFile {
    type Obj = AsyncObjs;

    fn show(lists: &AsyncObjs, out: &mut DebugOut) -> impl Future<Output = Result<(), BchError>> + FreeAnytime {
        Tasks::show(&lists.tasks, out)
    }
}

/// debug_init()'s, in its directory @parent.
pub(crate) fn debugfs_init(fs: &Fs, parent: FsDir<'_>) {
    let Some(dir) = parent.subdir(c"async_objs") else { return };
    let lists = &fs.async_objs;
    dir.file_of::<ListFile<Update>>(c"data_update", lists);
    dir.file_of::<ListFile<Rbio>>(c"rbio", lists);
    dir.file_of::<TaskListFile>(c"task", lists);
}
}
