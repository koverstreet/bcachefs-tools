// SPDX-License-Identifier: GPL-2.0

//! Data structures that need nothing of the filesystem's, below bcachefs-sched
//! so its timers and the filesystem share them: intrusive lists, heaps, sorts,
//! a range's gaps.

// no_std comes from the kernel builds' command lines, as fs/mod.rs says.
// The kernel build's cfgs are its .config's, which this crate doesn't declare,
// as fs/mod.rs says.
#![cfg_attr(kernel, allow(unexpected_cfgs))]

/// An invariant - of a node's format, its keys, its sets; of a buffer sized
/// for what's written to it: checked in builds with cfg(debug_invariants),
/// otherwise assumed, and the checks it implies optimized out - code that
/// breaks it is then undefined behaviour, as in C. Each is a precondition for
/// formal verification to prove.
/// Several are checked together, so the optimizer can merge their compares,
/// and assumed one by one - it doesn't split an assumed conjunction. A
/// condition is evaluated before it's assumed: its own arithmetic stays
/// checked, so it compares values the code computes anyway. The conditions
/// are the message, with the caller's location: a message's arguments would
/// cost the fastpaths they're on.
///
/// Where one is says what it is as a dependent type would carry it, and so
/// what proves it: in a field's accessor, the field's refinement - proved by
/// each constructor and each assignment; first in a function, its
/// precondition - proved by each caller, an unsafe fn's contract; after a
/// call, the callee's postcondition - proved by its body, an unsafe trait's
/// impls.
#[macro_export]
macro_rules! invariant {
    ($($cond:expr),+ $(,)?) => {
        if !cfg!(debug_invariants) {
            $(#[allow(unused_unsafe)] unsafe { core::hint::assert_unchecked($cond) };)+
        } else if !($($cond)&&+) {
            panic!(concat!("invariant failed: ", $(stringify!($cond), "; "),+))
        }
    };
}

pub mod gaps;
pub mod heap;
pub mod indexed;
pub mod list;
pub mod sort;

use pin_init::PinInit;

/// @init run on @slot: PinInit's __init().
///
/// # Safety
/// As PinInit's: @slot is a T's, and stays put if @init needs it to.
pub unsafe fn init_at<T: ?Sized, E>(init: impl PinInit<T, E>, slot: *mut T) -> Result<(), E> {
    unsafe { init.__init(slot) }
}
