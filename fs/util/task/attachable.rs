// SPDX-License-Identifier: GPL-2.0

//! A completion made before anything waits for it, which waits attach to and
//! detach from: a thread's stop, waited for by each of its sleeps in turn,
//! as an input of the sleep's Select. Its one completer completes it once,
//! and whatever's attached then with it; attached after, a wait is completed
//! at once - till it's rearmed, for the next thread.
//!
//! Its word is the synchronization: null, nothing attached; an Attached;
//! FIRING, its completer is completing the Attached it took; FIRED, it's done
//! with it. A detach that finds FIRING waits for FIRED: till then the
//! completer may be in the Select the Attached is an input of.

use core::cell::UnsafeCell;
use core::marker::PhantomPinned;
use core::pin::Pin;
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};
use crate::os::percpu::IrqGuard;
use crate::util::task::DynDone;

const FIRING: *mut () = ptr::without_provenance_mut(1);
const FIRED: *mut () = ptr::without_provenance_mut(2);

pub struct Attachable {
    word: AtomicPtr<()>,
}

impl Attachable {
    pub const fn new() -> Self {
        Attachable { word: AtomicPtr::new(null_mut()) }
    }

    pub fn done(&self) -> bool {
        let w = self.word.load(Ordering::Acquire);
        w == FIRING || w == FIRED
    }

    /// Completed, once - and what's attached with it.
    pub fn complete(&self) {
        // FIRING is a lock its detach spins on
        let _irq = IrqGuard::new();
        let w = self.word.swap(FIRING, Ordering::AcqRel);
        assert!(w != FIRING && w != FIRED, "an Attachable completed twice");
        if !w.is_null() {
            // its detach waits for FIRED: till then, ours
            let a = w.cast::<Attached<'_>>();
            drop(unsafe { (*UnsafeCell::raw_get(&raw const (*a).done)).take() });
        }
        self.word.store(FIRED, Ordering::Release);
    }

    /// Not done again, to be completed again: with nothing attached, nor
    /// being completed - a Daemon's stop, rearmed as it starts a thread, the
    /// last one gone.
    pub fn rearm(&self) {
        let w = self.word.swap(null_mut(), Ordering::Relaxed);
        assert!(w.is_null() || w == FIRED, "an Attachable rearmed while attached, or completing");
    }

    /// @done - a Select's input - completed when this is, or at once if it
    /// has been: till @slot's Attached drops, which detaches it.
    pub fn attach<'a>(&'a self, mut slot: Pin<&mut Option<Attached<'a>>>, done: DynDone<'a>) {
        slot.set(Some(Attached { src: self, done: UnsafeCell::new(Some(done)), _pin: PhantomPinned }));
        let a = slot.into_ref().get_ref().as_ref().expect("just set");

        let p = ptr::from_ref(a).cast_mut().cast::<()>();
        if let Err(w) = self.word.compare_exchange(null_mut(), p, Ordering::Release, Ordering::Acquire) {
            assert!(w == FIRING || w == FIRED, "an Attachable attached twice");
            // never published: ours
            drop(unsafe { (*a.done.get()).take() });
        }
    }
}

/// A wait attached to an Attachable: detached as it drops - completing its
/// input, a cancel, if the Attachable wasn't.
pub struct Attached<'a> {
    src:  &'a Attachable,
    done: UnsafeCell<Option<DynDone<'a>>>,
    _pin: PhantomPinned,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let me = ptr::from_mut(self).cast::<()>();
        if self.src.word.compare_exchange(me, null_mut(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            // completed, or being: its completer may be in our Select yet
            while self.src.word.load(Ordering::Acquire) == FIRING {
                core::hint::spin_loop();
            }
        }
    }
}
