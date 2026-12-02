// SPDX-License-Identifier: GPL-2.0

//! The io clocks - c->io_clock[READ] and [WRITE] - and waiting on them. A
//! clock's time is sectors of IO done: increment() adds to a per-CPU batch,
//! and every IO_CLOCK_PCPU_SECTORS a CPU's batch goes to the clock, by
//! advance(); an IO that big goes to it at once. So it's
//! approximate: up to that many sectors a CPU behind. Clocks are only moved
//! from task context, IO submission, so the batch's add is a load and a store
//! with preemption off.
//!
//! A wait on a clock is a Timer: a Select's input, completed once the clock
//! reaches its time - a daemon's sleep, wait_until(), selects it with its
//! kicks and its stop. On the clock, a Timer is its input, its time, and
//! where it waits from, for the debug output. The clock's timers are a vec,
//! sorted latest first, under timer_lock: the next to expire is the last, so
//! expiring is a pop. There are a few - copygc's and reconcile's - so an
//! insert's shift is nothing. The vec grows on demand, NOFAIL: a waiter that
//! finds it full makes it room with the lock dropped.
//!
//! A clock moving on completes - and drops - the timers it's passed, under
//! the lock, from IO submission. A Timer's drop takes it off, if it's still
//! there, under the same lock. So the clock holds a Timer's input with no
//! lifetime, as a wait_queue_entry holds its task with no ref: once the
//! Timer's drop has had the lock, the input's done with, either way.
//!
//! now is read and added to Relaxed: the lock orders a timer's add against
//! an advance().

use core::marker::PhantomPinned;
use core::mem;
use core::panic::Location;
use core::pin::{pin, Pin};
use core::ptr;
use core::sync::atomic::{AtomicI64, Ordering::Relaxed};
use crate::locking::{Locked, SpinLockIrq};
use crate::os::kthread::Daemon;
use crate::os::percpu::{CpuGuard, PerCpu};
use crate::util::alloc::{flags, Vec};
use crate::util::sleep::Sleep;
use crate::util::task::{waiter, DynDone, Select, WaitSync};
use crate::util::errno::Errno;
use crate::util::{Printbuf, ToText};
use crate::{new_lock, prt};
use cstruct_macros::{Init, MaybeZeroable};
use pin_init::pin_data;

/* Amount to buffer up on a percpu counter */
pub const IO_CLOCK_PCPU_SECTORS: u32 = 128;

#[allow(non_camel_case_types)]
#[pin_data]
#[repr(C)]
#[derive(MaybeZeroable, Init)]
#[init(error = Errno)]
pub struct IoClock {
    pub now: AtomicI64,
    #[init(PerCpu::init())]
    pub pcpu_buf: PerCpu<u16>,

    /// The waiters, latest first: Rust's alone.
    #[pin]
    #[init(new_lock!(Vec::new(), (), "&clock->timer_lock"))]
    timers: Locked<SpinLockIrq, Vec<OnClock>>,
}

/// A Timer, on its clock: its input, completed when the clock reaches
/// @expire.
pub struct OnClock {
    expire: u64,
    done:   DynDone<'static>,
    /// Its Timer, by address: whose drop takes it off
    timer:  usize,
    caller: &'static Location<'static>,
}

/// A wait on an io clock: a Select's input completed once the clock reaches
/// its time - or as the Timer's dropped, if that's first.
struct Timer<'a> {
    clock: &'a IoClock,
    _pin:  PhantomPinned,
}

impl<'a> Timer<'a> {
    /// @done completed when @clock reaches @expire: held in @slot.
    #[track_caller]
    fn new(mut slot: Pin<&mut Option<Self>>, clock: &'a IoClock, expire: u64, done: DynDone<'a>) {
        let caller = Location::caller();
        slot.set(Some(Timer { clock, _pin: PhantomPinned }));
        let timer = ptr::from_ref(slot.as_ref().get_ref().as_ref().expect("just set")).addr();
        // its drop takes it off, or finds it completed, within 'a
        let done = unsafe { mem::transmute::<DynDone<'a>, DynDone<'static>>(done) };
        clock.add(OnClock { expire, done, timer, caller });
    }
}

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        let me = ptr::from_mut(self).addr();
        // not there, advance() completed it, under the lock
        let mine = {
            let mut timers = self.clock.timers.lock();
            timers.iter().position(|t| t.timer == me).map(|i| timers.remove(i))
        };
        drop(mine);
    }
}

/// time_after_eq64(now, t): wrapping, where the timers' order is plain u64,
/// as C's heap's was
fn reached(now: u64, t: u64) -> bool {
    now.wrapping_sub(t) as i64 >= 0
}

impl IoClock {
    fn now(&self) -> u64 {
        self.now.load(Relaxed) as u64
    }

    /// Puts @t on the clock, making room if it's full - or completes it, if
    /// the clock's reached its time.
    fn add(&self, mut t: OnClock) {
        loop {
            let cap = {
                let mut timers = self.timers.lock();
                if reached(self.now(), t.expire) {
                    break;
                }

                let i = timers.partition_point(|x| x.expire >= t.expire);
                match timers.push_within_capacity(t) {
                    Ok(()) => {
                        timers[i..].rotate_right(1);
                        return;
                    }
                    Err(full) => t = full.0,
                }
                timers.capacity()
            };
            self.grow(cap);
        }
        t.done.complete();
    }

    /// Room for twice @cap timers, unless another waiter's made it since:
    /// allocated unlocked, NOFAIL, swapped in under the lock, and the old
    /// buffer - empty - freed once the lock's dropped.
    fn grow(&self, cap: usize) {
        let mut new = Vec::new();
        new.reserve_gfp((cap * 2).max(4), flags::NOFAIL).expect("io clock timers past isize::MAX bytes");
        let mut timers = self.timers.lock();
        if timers.capacity() == cap {
            for t in timers.drain_all() {
                // no more than @cap of them
                let pushed = new.push_within_capacity(t).is_ok();
                debug_assert!(pushed);
            }
            core::mem::swap(&mut *timers, &mut new);
        }
    }

    /// A daemon's sleep: till the clock reaches @until, or @me's kicked since
    /// @seen, or told to stop.
    #[track_caller]
    pub fn wait_until(&self, until: u64, me: &Daemon, seen: u32) {
        let mut select = pin!(None);
        let (mut wait, [clock, kicked, stopped]) = Select::new(select.as_mut(), waiter::Sync::current());
        let (mut timer, mut kick, mut stop) = (pin!(None), pin!(None), pin!(None));
        Timer::new(timer.as_mut(), self, until, clock);
        me.on_kick(kick.as_mut(), seen, kicked);
        me.on_stop(stop.as_mut(), stopped);
        (&mut wait).wait_sync(Sleep::IDLE.freezable());
    }
}

impl IoClock {
    /// @sectors of IO done, from task context: into this CPU's batch, or the
    /// clock at once - past a batch, which is a u16, a bucket would wrap it.
    pub fn increment(&self, sectors: u64) {
        let batch = u64::from(IO_CLOCK_PCPU_SECTORS);
        if sectors >= batch {
            return self.advance(sectors);
        }

        let v = {
            let cpu = CpuGuard::new();
            let b = self.pcpu_buf.this_cpu(&cpu);
            let v = u64::from(b.get()) + sectors;
            b.set(if v >= batch { 0 } else { v as u16 });
            v
        };
        if v >= batch {
            self.advance(v);
        }
    }

    /// The clock moving on @sectors - a CPU's batch, or one IO bigger than a
    /// batch, from increment(): completes the timers it's passed.
    fn advance(&self, sectors: u64) {
        let now = (self.now.fetch_add(sectors as i64, Relaxed) as u64).wrapping_add(sectors);

        let mut timers = self.timers.lock();
        while timers.last().is_some_and(|t| reached(now, t.expire)) {
            let Some(t) = timers.pop() else { break };
            // under the lock, which the Timer's drop takes
            t.done.complete();
        }
    }
}

impl ToText for IoClock {
    /// The clock, and its waiters, soonest first.
    fn to_text(&self, out: &mut Printbuf) {
        out.tabstop_push(40);
        prt!(out, "current time:\t{}\n", self.now());

        for t in self.timers.lock().iter().rev() {
            prt!(out, "{}:\t{}\n", t.caller, t.expire);
        }
    }
}
