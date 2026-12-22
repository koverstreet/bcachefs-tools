// SPDX-License-Identifier: GPL-2.0

//! A shrinker: memory reclaim asking what it frees - a Shrink - how much it
//! could, and to free some, from any thread while it's registered.
//!
//! The Shrink holds its own Shrinker, and is placed: so the owner the
//! callbacks are given stays where it is, as long as what it's in. Its
//! PlacedDrop unregisters it, while what count() and scan() use is still
//! there; the Shrinker's own drop checks that it did.
//!
//! The port's reclaim is here too: the registered shrinkers, run when an
//! allocation fails - run_shrinkers(), alloc.rs's - and once a second by the
//! shrinkers thread, when free memory's short. It counts and scans in bytes, a
//! Shrink's objects times object_bytes().

use core::ffi::{c_int, c_void, CStr};
use core::marker::PhantomData;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering::{AcqRel, Acquire, Relaxed}};
use crate::locking::{Locked, Mutex};

use super::kthread::kthread_create_name;
use super::sched::{kthread_should_stop, wake_up_process};
use crate::os::time::{Duration, Slack};
use crate::util::sleep::{sleep_until, Sleep};
use crate::util::alloc::{flags, AllocError, Flags};
use crate::util::place::{Contained, PlacedDrop};

pub trait Shrink: Contained + PlacedDrop + Sync {
    fn shrinker(&self) -> &Shrinker<Self>;

    /// How many objects scan() could free now.
    fn count(&self) -> usize;

    /// Free up to @nr: how many were freed - or None, for reclaim to stop
    /// asking for now: SHRINK_STOP.
    fn scan(&self, nr: usize) -> Option<usize>;

    fn object_bytes(&self) -> usize;
}

/// A registered shrinker: its owner, and count::<T>() and scan::<T>() of it.
struct Registered {
    owner: *const (),
    count: unsafe fn(*const ()) -> usize,
    scan:  unsafe fn(*const (), usize) -> Option<usize>,
}

/// The registered shrinkers
struct Shrinkers(Vec<*mut Registered>);

// SAFETY: what it points to is SHRINKERS's
unsafe impl Send for Shrinkers {}

static SHRINKERS: Locked<Mutex, Shrinkers> = Locked::new_const(Shrinkers(Vec::new()), ());

/// Null until register(), and after unregister().
#[repr(transparent)]
pub struct Shrinker<T> {
    raw: AtomicPtr<Registered>,
    _t:  PhantomData<fn(&T)>,
}

// SAFETY: null, unregistered
unsafe impl<T> pin_init::Zeroable for Shrinker<T> {}

impl<T: Shrink> Shrinker<T> {
    /// @owner's, registered: @seeks is what an object costs to recreate,
    /// DEFAULT_SEEKS 2; @batch how many objects a scan() is asked to free, 0
    /// for the default. Neither is kept, nor its name: nothing here reads them.
    pub fn register(owner: &T, name: &CStr, _seeks: i32, _batch: usize) -> Result<(), AllocError> {
        let s = Box::into_raw(Box::new(Registered {
            owner: core::ptr::from_ref(owner).cast(),
            count: count::<T>,
            scan:  scan::<T>,
        }));

        // published only registered: unregister() frees only what is
        if owner.shrinker().raw.compare_exchange(null_mut(), s, AcqRel, Relaxed).is_err() {
            drop(unsafe { Box::from_raw(s) });
            panic!("shrinker {name:?} registered twice");
        }
        SHRINKERS.lock().0.push(s);
        Ok(())
    }

    /// What an object costs to recreate, changed: nothing here reads it.
    pub fn set_seeks(&self, _seeks: i32) {}

    /// Unregistered, any count() or scan() still running waited out: they
    /// run under the lock this takes.
    ///
    /// # Safety
    /// Nothing else uses it meanwhile: the owner's placed_drop() calls this.
    pub unsafe fn unregister(&self) {
        let s = self.raw.swap(null_mut(), Acquire);
        if !s.is_null() {
            SHRINKERS.lock().0.retain(|&i| i != s);
            drop(unsafe { Box::from_raw(s) });
        }
    }
}

impl<T> Drop for Shrinker<T> {
    fn drop(&mut self) {
        assert!(self.raw.get_mut().is_null(), "a shrinker dropped registered: its owner's placed_drop() wasn't called");
    }
}

unsafe fn count<T: Shrink>(owner: *const ()) -> usize {
    let owner = unsafe { &*owner.cast::<T>() };
    owner.count() * owner.object_bytes()
}

unsafe fn scan<T: Shrink>(owner: *const (), bytes: usize) -> Option<usize> {
    let owner = unsafe { &*owner.cast::<T>() };
    let object_bytes = owner.object_bytes();
    owner.scan(bytes.div_ceil(object_bytes)).map(|freed| freed * object_bytes)
}

// ── Reclaim ────────────────────────────────────────────────────────────────

fn run_shrinkers_allocation_failed() {
    for &s in &SHRINKERS.lock().0 {
        unsafe {
            let have = ((*s).count)((*s).owner);
            ((*s).scan)((*s).owner, have / 8);
        }
    }
}

pub fn run_shrinkers(gfp: Flags, allocation_failed: bool) {
    if gfp.intersects(flags::NOWAIT | flags::ATOMIC | flags::NOIO) {
        return;
    }

    /* Fast out if there are no shrinkers to run. */
    if SHRINKERS.lock().0.is_empty() {
        return;
    }

    if allocation_failed {
        run_shrinkers_allocation_failed();
        return;
    }

    let info = rustix::system::sysinfo();

    /* Aim for 6% of physical RAM free without anything in swap */
    let want_shrink = (info.totalram >> 4) as i64 - info.freeram as i64
        + info.totalswap as i64 - info.freeswap as i64;
    if want_shrink <= 0 {
        return;
    }

    for &s in &SHRINKERS.lock().0 {
        unsafe { ((*s).scan)((*s).owner, want_shrink as usize) };
    }
}

unsafe extern "C" fn shrinker_thread(_arg: *mut c_void) -> c_int {
    while !kthread_should_stop() {
        let stopped = || kthread_should_stop().then_some(());
        if sleep_until(Sleep::INTERRUPTIBLE.timeout(Duration::from_secs(1), Slack::Quarter), stopped).is_ok() {
            break;
        }
        run_shrinkers(Flags::empty(), false);
    }
    0
}

pub fn linux_shrinkers_init() {
    let task = unsafe { kthread_create_name(shrinker_thread, null_mut(), c"shrinkers".as_ptr()) }
        .unwrap_or_else(|e| panic!("error creating the shrinkers thread: {e}"));
    unsafe { wake_up_process(task.as_ptr()) };
}
