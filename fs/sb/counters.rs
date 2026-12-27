// SPDX-License-Identifier: GPL-2.0

//! Counters - sb/counters.h's event_inc() and event_add() - for Rust; C's
//! macros are as they were.
//!
//! A counter is one of BCH_PERSISTENT_COUNTERS() (counters_format.rs), in the
//! filesystem's counters.now[], per CPU, with the tracepoint of the same name
//! every counter has (debug/trace.rs). Its type, events::<name>, carries what
//! it counts - occurrences or sectors - so
//! event_inc() takes the one and event_add() the other, as C's
//! counter_typecheck() checks.
//!
//! Counters are os::percpu's PerCpu, added to on this CPU.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use crate::data_structures::enum_array::ArrayEnum;
use crate::debug::trace::{events, TraceEvent};
use crate::errcode::BchError;
use crate::format::Sb;
use crate::fs::{Fs, SbLockGuard};
use crate::os::{percpu::PerCpu, time::{Deadline, Duration, Slack}, workqueue::Queue};
use crate::prt;
use crate::sb::counters_format::{PersistentCounter, PersistentCounterStable,
    PersistentCounter_arms, SbFieldCounters};
use crate::sb::io::{sb_field_u64s, SbFieldOps, SbResize};
use crate::types::Le64;
use crate::util::{vstructs::{Unvalidated, Validated}, Printbuf};
use cstruct_macros::{Init, MaybeZeroable, TypeInfo};
use pin_init::pin_data;

pub const NR_RECENT_COUNTERS: u32 = 20;

#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsCounters {
    mount: [AtomicU64; PersistentCounter::NR as usize],
    #[init(PerCpu::init())]
    pub now: PerCpu<[u64; PersistentCounter::NR as usize]>,

    recent: [[AtomicU64; PersistentCounter::NR as usize]; NR_RECENT_COUNTERS as usize],
}

/// What an event's counter counts.
pub trait Kind {}

/// Occurrences, counted with event_inc().
pub enum Count {}

/// An amount in sectors, added with event_add().
pub enum Sectors {}

impl Kind for Count {}
impl Kind for Sectors {}

/// One of BCH_PERSISTENT_COUNTERS(): its tracepoint, and its counter.
pub trait Event: TraceEvent {
    type Kind: Kind;

    const COUNTER: PersistentCounter;
}

macro_rules! event_kind {
    (counter) => { Count };
    (sectors) => { Sectors };
}

macro_rules! counter_events {
    ($(($name:ident, $nr:expr, [$id:tt], [$ty:tt])),* $(,)?) => {
        $(
            impl Event for events::$name {
                type Kind = event_kind!($ty);

                const COUNTER: PersistentCounter = PersistentCounter::$name;
            }
        )*
    };
}
PersistentCounter_arms!(counter_events);

impl Fs {
    /// Count @_e once: event_inc().
    #[inline(always)]
    pub fn event_inc<E: Event<Kind = Count>>(&self, _e: E) {
        self.event_count::<E>(1);
    }

    /// Add @nr sectors to @_e: event_add().
    #[inline(always)]
    pub fn event_add<E: Event<Kind = Sectors>>(&self, _e: E, nr: u64) {
        self.event_count::<E>(nr);
    }

    #[inline(always)]
    fn event_count<E: Event>(&self, nr: u64) {
        self.counters.now.at(E::COUNTER as usize).add(nr);
    }

    /// event_trace(), then event_inc(): event_inc_trace().
    #[inline(always)]
    pub fn event_inc_trace<E: Event<Kind = Count>>(&self, e: E, msg: impl FnOnce(&mut Printbuf)) {
        self.event_trace(e, msg);
        self.event_inc(e);
    }

    /// event_trace(), then event_add(): event_add_trace().
    #[inline(always)]
    pub fn event_add_trace<E: Event<Kind = Sectors>>(&self, e: E, nr: u64,
                                                    msg: impl FnOnce(&mut Printbuf)) {
        self.event_trace(e, msg);
        self.event_add(e, nr);
    }
}

// ── The counters, in memory and in the superblock ──────────────────────────
//
// In memory by counter; in the superblock and the ioctl by stable id.
// mount[] and recent[] are written racing readers that only print them, as in
// C: each a u64 on its own, so relaxed atomics.

const NR_STABLE: usize = PersistentCounterStable::NR as usize;

/// @c's slot in the superblock's counters and the ioctl's: its stable id.
fn slot(c: PersistentCounter) -> usize {
    c.stable().0 as usize
}

impl FsCounters {
    /// Counter @c, every CPU's count summed.
    fn now(&self, c: PersistentCounter) -> u64 {
        self.now.at(c as usize).sum()
    }

    /// Counter @c set to @v: an event counted as it's set may as well not
    /// have been.
    fn set_now(&self, c: PersistentCounter, v: u64) {
        self.now.at(c as usize).set(v)
    }

    /// Counter @c at mount.
    pub fn mount(&self, c: PersistentCounter) -> u64 {
        self.mount[c].load(Relaxed)
    }

    /// The counts now, as recent[]'s newest sample, the rest moved down one.
    fn sample(&self) {
        for j in (1..self.recent.len()).rev() {
            for (to, from) in self.recent[j].iter().zip(&self.recent[j - 1]) {
                to.store(from.load(Relaxed), Relaxed);
            }
        }
        for &c in PersistentCounter::ALL {
            self.recent[0][c].store(self.now(c), Relaxed);
        }
    }

    /// What's relative to counter @c zeroed with it: its count at mount and
    /// its recent samples.
    fn reset_relative(&self, c: PersistentCounter) {
        self.mount[c].store(0, Relaxed);
        for sample in &self.recent {
            sample[c].store(0, Relaxed);
        }
    }

    /// The counters that changed in the last ten seconds: each with what
    /// it's gone up by in each half second since, newest first.
    pub fn recent_to_text(&self, out: &mut Printbuf) {
        let oldest = &self.recent[NR_RECENT_COUNTERS as usize - 1];

        for &c in PersistentCounter::ALL {
            let mut prev = self.now(c);
            if oldest[c].load(Relaxed) == prev {
                continue;
            }

            prt!(out, "{c}:");
            for sample in &self.recent {
                let s = sample[c].load(Relaxed);
                prt!(out, "\t{}", prev.wrapping_sub(s));
                prev = s;
            }
            prt!(out, "\n");
        }
    }
}

impl Fs {
    pub fn counter_read(&self, c: PersistentCounter) -> u64 {
        self.counters.now(c)
    }

    /// Zero counter @c - and what's relative to it, its count at mount and
    /// its recent samples, which would otherwise read as having gone backwards.
    pub fn counter_reset(&self, c: PersistentCounter) {
        self.counters.set_now(c, 0);
        self.counters.reset_relative(c);
    }
}

impl SbFieldOps for SbFieldCounters<Validated> {
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldCounters<Unvalidated>) {
        for &c in PersistentCounter::ALL {
            if let Some(v) = f.d().get(slot(c)) {
                prt!(out, "{c} \t{}\n", v.get());
            }
        }
    }

    /// The counts now; those it has no slot for are left as they are.
    fn to_cpu(fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        let d: &[Le64] = sb.field::<SbFieldCounters>().map_or(&[], |f| f.d());
        for &c in PersistentCounter::ALL {
            if let Some(v) = d.get(slot(c)) {
                fs.counters.set_now(c, v.get());
            }
        }
        Ok(())
    }

    /// The counters - memory's - with the field grown to a slot for every
    /// stable id if it can be, else as it is.
    fn from_cpu(fs: &Fs, guard: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        let mut sb = fs.sb_resize(guard);

        let u64s = sb_field_u64s::<SbFieldCounters>(NR_STABLE);
        let _ = sb.field_get_minsize::<SbFieldCounters>(u64s);
        let Some(f) = sb.field_mut::<SbFieldCounters>() else { return Ok(()) };

        for &c in PersistentCounter::ALL {
            if let Some(d) = f.d_mut().get_mut(slot(c)) {
                *d = Le64::new(fs.counters.now(c));
            }
        }
        Ok(())
    }
}

/// Every half second: the counters sampled into recent[], newest first.
pub(crate) fn recent_counters(fs: &Fs) {
    fs.counters.sample();
    queue_recent(fs);
}

pub(crate) fn queue_recent(fs: &Fs) {
    fs.counters_recent.queue(Queue::system_dfl(), Deadline::after(Duration::from_millis(500), Slack::Quarter));
}

/// The superblock's counters into memory, as both the counts now and at
/// mount. A counter the superblock has no slot for starts at 0.
pub fn counters_init(fs: &Fs) {
    let mut sb = fs.sb_lock();
    let _ = SbFieldCounters::<Validated>::to_cpu(fs, &mut sb);

    let d: &[Le64] = sb.field::<SbFieldCounters>().map_or(&[], |f| f.d());
    for &c in PersistentCounter::ALL {
        fs.counters.mount[c].store(d.get(slot(c)).map_or(0, |v| v.get()), Relaxed);
    }
}

// ── BCH_IOCTL_QUERY_COUNTERS ─────────────────────────────────────────────────

#[cfg(kernel)]
pub mod ioctl {
    use super::*;
    use crate::bcachefs_ioctl::{IoctlQueryCounters, QueryCountersFlags};
    use crate::errcode::Errcode;
    use crate::os::ioctl::UserVstruct;

    /// The counters, by stable id, up to the user's @nr of them: now, or at
    /// mount (QueryCountersFlags::MOUNT). @nr comes back as the number
    /// filled.
    pub fn query_counters(fs: &Fs, user: UserVstruct<IoctlQueryCounters>)
        -> Result<(), BchError>
    {
        let mut arg = user.head()?;

        let Some(flags) = arg.flags.known().filter(|_| arg.pad == 0) else {
            return fs.throw(Errcode::EINVAL_ioctl_query_counters_bad_flags);
        };
        let mount = flags.contains(QueryCountersFlags::MOUNT);

        arg.nr = arg.nr.min(NR_STABLE as u16);
        user.set_head(&arg)?;

        let d = user.tail(&arg);
        for &c in PersistentCounter::ALL {
            if slot(c) < usize::from(arg.nr) {
                let v = if mount { fs.counters.mount(c) } else { fs.counters.now(c) };
                d.set(slot(c), &v)?;
            }
        }
        Ok(())
    }
}
