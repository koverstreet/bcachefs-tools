// SPDX-License-Identifier: GPL-2.0

//! The async object lists - c->async_objs[] - and debugfs async_objs/, a
//! file per list.
//!
//! Everything in flight is to be introspectable, even what's short-lived and
//! high-rate: a fast_list makes listing an object about as cheap as taking a
//! ref. A listable type implements AsyncObj - which list, and how it's
//! shown - and holds its place on the list in a field, an AsyncObjSlot: that
//! makes it !FreeAnytime, so its owner frees it a grace period after it's
//! off, and takes it off as it's freed, before that grace period.
//!
//! XXX: !FreeAnytime is honored by what frees through an allocator; a listed
//! object on the stack would be freed at once. None is, but nothing yet
//! stops one.

#![allow(non_camel_case_types)]

use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed};
use crate::data_structures::fast_list::FastList;
use crate::util::rcu::{Detach, DetachMember, FreeAnytime};
use crate::errcode::Errcode;
use crate::fs::Fs;
use crate::util::{alloc::init_or, task::TaskList, Printbuf};
use cstruct_macros::{bch_enum, placed, Init, MaybeZeroable};
use pin_init::pin_data;

#[bch_enum(closed)]
#[nr]
#[repr(u32)]
pub enum AsyncObjKind {
    data_update,
    rbio,
    task,
}

#[placed(Fs.async_objs[], index = idx: u32)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, Init)]
pub struct AsyncObjList {
    #[pin]
    #[init(init_or(FastList::new(), Errcode::ENOMEM_async_obj_init))]
    pub list: FastList<c_void>,
}

// ── Listing an object ────────────────────────────────────────────────────

/// What's on a list - its AsyncObjSlot's, a field of it, which sees that it's
/// freed a grace period after it's off, as the debugfs walk, under RCU, needs.
///
/// # Safety
/// What its to_text() reads beyond itself, through pointers, is freed a grace
/// period after it's off too.
pub unsafe trait AsyncObj {
    const LIST: AsyncObjKind;

    fn to_text(&self, out: &mut Printbuf, fs: &Fs);
}

/// An object's place on its list: a field of it, so it's freed a grace
/// period on - FreeAnytime no more - and taken off as it's freed, before
/// that grace period: by its drop, for what's dropped at its free, or its
/// Detach, for what's dropped after. Zeroed, it's on no list.
pub struct AsyncObjSlot {
    list:    AtomicPtr<FastList<c_void>>,
    /* 0: not listed */
    idx:     AtomicU32,
    _detach: DetachMember,
}

impl !FreeAnytime for AsyncObjSlot {}

impl AsyncObjSlot {
    /// On no list: for an object not listed yet, or that couldn't be.
    pub const fn none() -> Self {
        AsyncObjSlot { list: AtomicPtr::new(core::ptr::null_mut()), idx: AtomicU32::new(0), _detach: DetachMember }
    }

    /// Puts @obj on its list, if it isn't and there's room: the lists are a
    /// debugging aid, so no room isn't an error - it's just not listed. Its
    /// owner takes it off.
    ///
    /// # Safety
    /// This is a field of @obj, and @fs outlives it.
    pub unsafe fn list<T: AsyncObj>(&self, fs: &Fs, obj: &T) {
        if self.idx.load(Relaxed) != 0 {
            return;
        }
        let list = &fs.async_objs[T::LIST as usize].list;
        if let Ok(idx) = list.add(NonNull::from(obj).cast()) {
            self.list.store(core::ptr::from_ref(list).cast_mut(), Relaxed);
            self.idx.store(idx, Relaxed);
        }
    }

    /// Off its list, if it's on one.
    pub fn unlist(&self) {
        let idx = self.idx.swap(0, Relaxed);
        if idx != 0 {
            unsafe { &*self.list.load(Relaxed) }.remove(idx);
        }
    }
}

impl Detach for AsyncObjSlot {
    fn detach(&self) {
        self.unlist();
    }
}

impl Drop for AsyncObjSlot {
    fn drop(&mut self) {
        self.unlist();
    }
}

impl Fs {
    pub fn tasks(&self) -> &TaskList {
        TaskList::of(&self.async_objs[AsyncObjKind::task as usize].list)
    }
}

// ── The lists, and their debugfs files ───────────────────────────────────

pub(crate) use lists::debugfs_init;

pub mod lists {
use core::ffi::{c_void, CStr};
use core::ptr::NonNull;
use crate::data::{read::Rbio, update_task::Update};
use crate::debug::async_objs::{AsyncObj, AsyncObjList};
use crate::errcode::BchError;
use crate::fs::Fs;
use crate::os::debugfs::{DebugFile, DebugOut, Dir};
use crate::util::{place::Contained, rcu, task::TaskRef, Printbuf};

/// How a list's objects are shown: of the list's kind, read under RCU.
type ObjToText = unsafe fn(&mut Printbuf, &Fs, NonNull<c_void>);

// Each list's, named for it. SAFETY, for each: the caller's - but see the XXX

#[cold]
unsafe fn data_update_obj_to_text(out: &mut Printbuf, fs: &Fs, obj: NonNull<c_void>) {
    unsafe { obj.cast::<Update>().as_ref() }.to_text(out, fs)
}

#[cold]
unsafe fn rbio_obj_to_text(out: &mut Printbuf, _: &Fs, obj: NonNull<c_void>) {
    unsafe { obj.cast::<Rbio>().as_ref() }.to_text(out)
}

#[cold]
unsafe fn task_obj_to_text(out: &mut Printbuf, _: &Fs, obj: NonNull<c_void>) {
    unsafe { TaskRef::from_listed(obj) }.to_text(out)
}

macro_rules! list_table {
    ($(($name:ident, $nr:expr)),* $(,)?) => { crate::paste! {
        /// Each list's name, and how its objects are shown: indexed as
        /// async_objs[].
        const LISTS: [(&CStr, ObjToText); crate::debug::async_objs::AsyncObjKind::NR as usize] = [$((
            match CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes()) {
                Ok(name) => name,
                Err(_)   => panic!(),
            },
            [<$name _obj_to_text>],
        )),*];
    }};
}
AsyncObjKind_arms!(list_table);

impl AsyncObjList {
    /// The filesystem it's one of the async_objs[] of.
    fn fs(&self) -> &Fs {
        self.container()
    }
}

enum AsyncObjListFile {}

impl DebugFile for AsyncObjListFile {
    type Obj = AsyncObjList;

    async fn show(list: &AsyncObjList, out: &mut DebugOut) -> Result<(), BchError> {
        let fs = list.fs();
        let (_, to_text) = LISTS[list.idx.get() as usize];

        let mut next = 0;
        out.print_each(|out| {
            let rcu = rcu::read_lock();
            let Some((idx, obj)) = list.list.items_from(next, &rcu).next() else {
                return Ok(false);
            };

            // SAFETY: an object of the list's kind - but see the XXX
            unsafe { to_text(out, fs, obj) };
            next = idx + 1;
            Ok(true)
        }).await
    }
}

/// debug_init()'s, in its directory @parent.
pub(crate) fn debugfs_init(fs: &Fs, parent: Dir<'_>) {
    let Some(dir) = parent.subdir(c"async_objs") else { return };
    for (list, (name, _)) in fs.async_objs.iter().zip(LISTS) {
        // SAFETY: debug_exit() removes them first
        unsafe { dir.file::<AsyncObjListFile>(name, list) };
    }
}
}
