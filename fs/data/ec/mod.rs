// SPDX-License-Identifier: GPL-2.0

#![allow(non_camel_case_types)]

pub mod buf;
pub mod check;
pub mod delete;
pub mod format;
pub mod head;
pub mod io;
pub mod open;
pub mod repair;
pub mod stripe;
pub mod stripe_new;
pub mod stripe_new_blocks;
pub mod stripe_new_reuse;
pub mod stripe_new_tasks;
pub mod trigger;
pub mod update;

use crate::data::{ec::head::{EcDevStripeState, EcStripeHead}, ec::trigger::GcStripe};
use crate::fs::Fs;
use crate::locking::{ByteLock, Locked, Lockdep, Mutex, SpinLockIrq};
use crate::new_lock;
use crate::util::{alloc::{KBox, Vec}, futex::EventCount};
use crate::os::{bio::BioSet, workqueue::{ReffedWork, Workqueue, WqFlags}};
use crate::data_structures::{cuckoo::Cuckoo, genradix::SharedGenRadix};
use core::pin::Pin;
use core::sync::atomic::{AtomicI64, AtomicU64};
use cstruct_macros::{placed, MaybeZeroable, Init, TypeInfo};
use pin_init::pin_data;
use delete::delete_empty_stripes;
use io::EcBio;
use stripe_new::NewStripes;

#[placed(Fs.ec)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsEc {
    #[pin]
    #[init(new_lock!(0))]
    pub(crate) stripe_buf_bytes: Locked<SpinLockIrq, usize>,
    pub(crate) stripe_buf_freed: EventCount,

    /// See open.rs
    #[pin]
    #[init(::pin_init::init_zeroed())]
    pub(crate) stripes_open: Cuckoo,
    #[pin]
    #[init(::pin_init::init_zeroed())]
    pub(crate) stripes_new_buckets: Cuckoo,

    /// Boxed: their users hold them without this lock
    #[pin]
    #[init(new_lock!(Vec::new()))]
    pub(crate) stripe_heads: Locked<Lockdep<ByteLock>, Vec<Pin<KBox<EcStripeHead>>>>,

    /// Boxed: stripe heads point at them
    #[pin]
    #[init(new_lock!(Vec::new()))]
    pub(crate) dev_stripe_states: Locked<Lockdep<ByteLock>, Vec<Pin<KBox<EcDevStripeState>>>>,

    /// See stripe_new.rs
    #[pin]
    #[init(new_lock!(NewStripes::new()))]
    pub(crate) new_stripes: Locked<Mutex, NewStripes>,
    /// Woken as a stripe goes in flight, and as one's freed: for the flushes
    pub(crate) new_stripes_changed: EventCount,
    pub stripe_new_seq: AtomicI64,

    /// Destroying it drains the tasks' last runs: see stripe_new.rs
    #[init(Workqueue::new(c"bcachefs_ec_create", WqFlags::UNBOUND, 0))]
    pub stripe_create_wq: Workqueue,
    /// Raced on by stripe heads' allocations, each under its own lock
    pub stripe_hint: AtomicU64,

    #[pin]
    pub(crate) stripe_delete_work: ReffedWork<delete_empty_stripes, crate::field!(super.writes)>,

    #[pin]
    #[init(BioSet::new(1))]
    pub block_bioset: BioSet<EcBio<&'static mut [u8]>>,

    /// Allocated as gc's triggers find them, from several threads at once
    pub(crate) gc_stripes: SharedGenRadix<GcStripe>,
}
