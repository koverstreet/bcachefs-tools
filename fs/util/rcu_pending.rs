// SPDX-License-Identifier: GPL-2.0

//! An allocator of T's, over A: what's freed waits out an RCU or SRCU grace
//! period - per CPU, batched by the grace period it waits for - before it
//! goes back to A, and is handed out again before then if T says it can be.
//!
//! What's freed is dropped as T says: at its free, if nothing a reader
//! reaches goes with it - DropAnytime - or else once its grace period is
//! over, here. So the Allocator, whose users write a T over what allocate()
//! gives and drop it before deallocate(), is only for a DropAnytime T; for
//! any other, alloc() gives a T and free() takes one undropped.

use core::alloc::Layout;
use core::ffi::c_uint;
use core::marker::{PhantomData, PhantomPinned};
use core::cell::UnsafeCell;
use core::mem::{offset_of, MaybeUninit};
use core::ops::Deref;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};
use crate::c::{self, rcu_head};
use crate::data_structures::genradix::NewNode;
use crate::errcode::BchError;
use crate::locking::{Locked, SpinLockIrq};
use crate::os::percpu::{free_percpu, CpuShared, PerCpu, PerCpuRef};
use crate::os::rcu::NUM_ACTIVE_POLL_OLDSTATE;
use crate::os::workqueue::{Queue, RawWork};
use crate::types::GenRadix;
use crate::util::alloc::{charges_itself, charges_itself_gfp, flags, init_at, Alloc, AllocError, AllocGfp,
    AllocTag, Allocator, AtOnce, Flags, Global, Vec, WithAlloc};
use crate::util::ffi::Opaque;
use crate::util::maybe_rcu_alloc::RcuFreeing;
use crate::util::mempool::Mempool;
use crate::util::rcu::{GraceDomain, GpCookie, HasRcuHead, RcuHead, RcuOwned, Srcu};
use crate::{genradix_entry, new_lock, new_work, warn_on};
use pin_init::{pin_init_from_closure, PinInit, Zeroable};

const ACTIVE: usize = NUM_ACTIVE_POLL_OLDSTATE;

/// A T that may be handed out again - as a T, by RcuPending - while readers
/// from before its free may still be in it.
///
/// # Safety
/// Those readers are fine with what they find, until a grace period after its
/// free: the T, or another made there since.
pub unsafe trait RcuRealloc: HasRcuHead + Sized {
    /// What claiming one holds: its lock, say.
    type Claim<'a> where Self: 'a;

    /// This one, freed - and not dropped till its grace period's over -
    /// claimed, if it can be reused yet. Called under the CPU's lock:
    /// mustn't sleep. One dropped at its free is memory, any alloc()'s, and
    /// never asked.
    fn try_claim(&self) -> Option<Self::Claim<'_>>;
}

/// What alloc() gives: a T freed and claimed, still made - readers from before
/// its free may be in it - with its claim, or memory for one. Either is had
/// till it's freed.
pub enum Allocated<'p, T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> {
    Made(&'p T, T::Claim<'p>),
    Uninit(Uninit<'p, T, A, D>),
}

/// Memory for a T, from an RcuPending: back to its allocator if it's dropped
/// with no T made in it.
pub struct Uninit<'p, T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> {
    pending: &'p RcuPending<T, A, D>,
    p:       NonNull<T>,
}

impl<'p, T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Uninit<'p, T, A, D> {
    /// The T @init makes there: failing, the memory's given back.
    pub fn init<E>(self, init: impl PinInit<T, E>) -> Result<&'p T, E> {
        unsafe { init_at(init, self.p.as_ptr()) }?;
        Ok(unsafe { self.into_raw().as_ref() })
    }

    /// The memory, for what writes a T there itself.
    fn into_raw(self) -> NonNull<T> {
        core::mem::ManuallyDrop::new(self).p
    }
}

impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Drop for Uninit<'_, T, A, D> {
    fn drop(&mut self) {
        unsafe { self.pending.backing().deallocate(self.p.cast(), Layout::new::<T>()) }
    }
}

/// An item, given up: its rcu_head, what the lists thread through.
type Raw = NonNull<rcu_head>;

fn into_raw<T: HasRcuHead>(p: NonNull<T>) -> Raw {
    unsafe { p.byte_add(T::HEAD).cast() }
}

/// # Safety
/// @raw is into_raw()'s.
unsafe fn from_raw<T: HasRcuHead>(raw: Raw) -> NonNull<T> {
    unsafe { raw.byte_sub(T::HEAD).cast() }
}

/// @h's link: the kernel's next, or liburcu's next.next.
fn link(h: NonNull<rcu_head>) -> *mut Option<NonNull<rcu_head>> {
    #[cfg(kernel)]
    return unsafe { (&raw mut (*h.as_ptr()).next).cast() };
    #[cfg(not(kernel))]
    return unsafe { (&raw mut (*h.as_ptr()).next.next).cast() };
}

/// A list of queued items, through their heads - the list's while they're on
/// it.
#[derive(Default)]
struct List {
    head: Option<NonNull<rcu_head>>,
    tail: Option<NonNull<rcu_head>>,
    seq:  GpCookie,
}

impl List {
    fn add(&mut self, n: NonNull<rcu_head>) {
        match self.tail {
            None    => self.head = Some(n),
            Some(t) => unsafe { *link(t) = Some(n) },
        }
        self.tail = Some(n);
        unsafe { *link(n) = None };
    }

    fn merge(&mut self, l2: &mut List) {
        match self.tail {
            None    => self.head = l2.head,
            Some(t) => unsafe { *link(t) = l2.head },
        }
        self.tail = l2.tail;
        l2.head = None;
        l2.tail = None;
    }

    /// Emptied, its entries in order: each one's link read before it's
    /// handed out, so what's done with it may free it.
    fn drain(&mut self) -> Drain {
        self.tail = None;
        Drain(self.head.take())
    }

    /// The first entry @f is true of, unlinked.
    fn remove_where(&mut self, mut f: impl FnMut(NonNull<rcu_head>) -> bool) -> Option<NonNull<rcu_head>> {
        let mut prev = None;
        let mut cur = self.head;

        while let Some(c) = cur {
            let next = unsafe { *link(c) };

            if f(c) {
                match prev {
                    Some(p) => unsafe { *link(p) = next },
                    None    => self.head = next,
                }
                if self.tail == Some(c) {
                    self.tail = prev;
                }
                return Some(c);
            }

            prev = cur;
            cur = next;
        }
        None
    }
}

struct Drain(Option<NonNull<rcu_head>>);

impl Iterator for Drain {
    type Item = NonNull<rcu_head>;

    fn next(&mut self) -> Option<NonNull<rcu_head>> {
        let h = self.0?;
        self.0 = unsafe { *link(h) };
        Some(h)
    }
}

/// The items waiting for one grace period.
struct Seq {
    /*
     * We're using a radix tree like a vector - we're just pushing elements
     * onto the end; we're using a radix tree instead of an actual vector to
     * avoid reallocation overhead
     */
    objs:   GenRadix<Option<Raw>>,
    nr:     usize,
    seq:    GpCookie,
}
genradix_entry!(Option<Raw>);

impl Seq {
    fn new(seq: GpCookie) -> Self {
        Seq { objs: Zeroable::zeroed(), nr: 0, seq }
    }

    fn get(&self, i: usize) -> Raw {
        self.objs.get(i).copied().flatten().expect("a seq's entry, below its nr")
    }

    fn iter(&self) -> impl Iterator<Item = Raw> + '_ {
        (0..self.nr).map(|i| self.get(i))
    }

    /// Onto the end: false if that needs a node, and there's none to be had
    /// atomically - nor in @node.
    fn push(&mut self, raw: Raw, node: &mut NewNode<Option<Raw>>) -> bool {
        match self.objs.get_or_alloc_preallocated(self.nr, node, flags::ATOMIC | flags::NOWARN) {
            Ok(slot) => {
                *slot = Some(raw);
                self.nr += 1;
                true
            }
            Err(_) => false,
        }
    }

    /// The newest entry @f is true of, taken out.
    fn remove_where(&mut self, f: &mut impl FnMut(Raw) -> bool) -> Option<Raw> {
        let i = (0..self.nr).rev().find(|&i| f(self.get(i)))?;
        let ret = self.get(i);

        /* Shift later entries down to close the gap. */
        for j in i..self.nr - 1 {
            let next = self.get(j + 1);
            *self.objs.get_mut(j).expect("a seq's entry, below its nr") = Some(next);
        }

        self.nr -= 1;
        if self.nr == 0 {
            self.objs.free();
        }
        Some(ret)
    }
}

impl Drop for Seq {
    fn drop(&mut self) {
        self.objs.free()
    }
}

struct PcpuState {
    /*
     * We can't bound the number of unprocessed gp sequence numbers, and we
     * can't efficiently merge radix trees for expired grace periods, so we
     * need darray/vector:
     */
    objs:     Vec<Seq>,

    /* Third entry is for expired objects: */
    lists:    [List; ACTIVE + 1],

    cb_armed: bool,
}

// pointers to what's queued, and into its own radix trees: anywhere, under
// its lock
unsafe impl Send for PcpuState {}

/// What's expired, taken out under the lock to process outside it.
struct Expired {
    objs: Option<Seq>,
    list: Drain,
}

impl PcpuState {
    /// Items, not Seqs: one can be left empty, by a claim, or by an
    /// enqueue that made it and then found its item's grace period over -
    /// with nothing armed to process it, which counting it would wait on
    /// forever. take_expired() drops it once it's first and expired.
    fn has_pending(&self) -> bool {
        self.objs.iter().any(|o| o.nr != 0) || self.lists.iter().any(|l| l.head.is_some())
    }

    fn merge_expired_lists(&mut self, srcu: GraceDomain<'_>) {
        let (active, expired) = self.lists.split_at_mut(ACTIVE);
        for i in active {
            if i.head.is_some() && srcu.poll(i.seq) {
                expired[0].merge(i);
            }
        }
    }

    /// The first Seq, if its grace period is over, and the expired lists:
    /// None if there's nothing to process.
    fn take_expired(&mut self, srcu: GraceDomain<'_>) -> Option<Expired> {
        /*
         * XXX: we should grab the gp seq once and avoid multiple function
         * calls, this is called from __rcu_pending_enqueue() fastpath in
         * may_sleep==true mode
         */
        let first = self.objs.first().is_some_and(|o| srcu.poll(o.seq));
        if !first &&
           !self.lists[..ACTIVE].iter().any(|l| l.head.is_some() && srcu.poll(l.seq)) &&
           self.lists[ACTIVE].head.is_none() {
            return None;
        }

        let objs = if first {
            self.objs.rotate_left(1);
            self.objs.pop()
        } else {
            None
        };

        self.merge_expired_lists(srcu);
        Some(Expired { objs, list: self.lists[ACTIVE].drain() })
    }

    fn get_object_radix(&mut self, seq: GpCookie) -> Option<&mut Seq> {
        if let Some(i) = self.objs.iter().rposition(|o| o.seq == seq) {
            return Some(&mut self.objs[i]);
        }
        self.objs.push_gfp(Seq::new(seq), flags::ATOMIC).ok()?;
        self.objs.last_mut()
    }
}

#[repr(C)]
struct Pcpu<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> {
    parent: *const RcuPending<T, A, D>,
    lock:   Locked<SpinLockIrq, PcpuState>,
    /* what's queued here: added under the lock, taken off as it's processed */
    nr:     AtomicUsize,
    cpu:    u32,
    cb:     Opaque<rcu_head>,
    work:   RawWork,
}

/// A CPU's one callback, armed: whoever set cb_armed owns its head, until the
/// callback finds nothing pending and clears it.
struct Armed<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>>(NonNull<Pcpu<T, A, D>>);

// a CPU's state, which its lock serializes, the callback's on any CPU
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Send for Armed<T, A, D> {}

// cb_armed is the head's: set, it's the Armed's alone
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> RcuOwned for Armed<T, A, D> {
    fn into_head(self) -> NonNull<RcuHead> {
        unsafe { NonNull::new_unchecked((*self.0.as_ptr()).cb.as_ptr()).cast() }
    }

    unsafe fn from_head(head: NonNull<RcuHead>) -> Self {
        Armed(unsafe { head.byte_sub(offset_of!(Pcpu<T, A, D>, cb)).cast() })
    }
}

impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Armed<T, A, D> {
    /// A grace period's passed: the CPU's expired items processed, and the
    /// callback armed again while any are still waiting.
    fn run(self) {
        // a Pcpu outlives its RcuPending's barrier(), which waits for this
        let p = unsafe { self.0.as_ref() };
        let pending = unsafe { &*p.parent };

        unsafe { p.work.queue_on(Queue::system_percpu(), p.cpu) };

        let mut s = p.lock.lock();
        if s.has_pending() {
            drop(s);
            pending.domain().call(self, Self::run);
        } else {
            s.cb_armed = false;
        }
    }
}

// what other CPUs change is under the lock, or C's - cb and work
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> CpuShared for Pcpu<T, A, D> {}

/// Pinned: each CPU's state points back to it.
pub struct RcuPending<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> {
    p:    AtomicPtr<Pcpu<T, A, D>>,
    /* written by init(), dropped by exit(): there while p is */
    made: UnsafeCell<MaybeUninit<Made<A, D>>>,
    _p:   PhantomData<(fn() -> T, PhantomPinned)>,
}

/// What an RcuPending is over: its allocator, and the SRCU whose grace
/// periods it waits for - RCU's, with none.
struct Made<A, D> {
    alloc: A,
    srcu:  Option<D>,
}

// what's pending is T's, handed out on any CPU - and exit() drops A and D
// through a shared reference
unsafe impl<T: RcuRealloc + Send, A: Alloc + Send, D: Deref<Target = Srcu> + Send> Send
    for RcuPending<T, A, D> {}
unsafe impl<T: RcuRealloc + Send, A: Alloc + Send + Sync, D: Deref<Target = Srcu> + Send + Sync> Sync
    for RcuPending<T, A, D> {}

impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> RcuPending<T, A, D> {
    /// With @srcu's grace periods - RCU's, with none - over @alloc.
    pub fn new(srcu: Option<D>, alloc: A) -> impl PinInit<Self, AllocError> {
        unsafe { pin_init_from_closure(move |slot: *mut Self| Self::init(slot, srcu, alloc)) }
    }

    fn pcpu(&self) -> PerCpuRef<'_, Pcpu<T, A, D>> {
        unsafe { PerCpuRef::from_raw(self.p.load(Relaxed)) }
    }

    fn made(&self) -> &Made<A, D> {
        unsafe { (*self.made.get()).assume_init_ref() }
    }

    fn backing(&self) -> &A {
        &self.made().alloc
    }

    fn domain(&self) -> GraceDomain<'_> {
        self.made().srcu.as_deref().map_or(GraceDomain::RCU, Srcu::domain)
    }

    /// An item whose grace period is over, back to A: dropped first, if it
    /// wasn't at its free.
    fn process_raw(&self, raw: Raw) {
        let p = unsafe { from_raw::<T>(raw) };
        if !<T as RcuFreeing>::drops_at_free() {
            unsafe { ptr::drop_in_place(p.as_ptr()) };
        }
        unsafe { self.backing().deallocate(p.cast(), Layout::new::<T>()) }
    }

    /// What take_expired() took out of @p, processed - with the lock dropped.
    fn process_expired(&self, p: &Pcpu<T, A, D>, e: Expired) {
        for raw in e.objs.iter().flat_map(Seq::iter) {
            self.process_raw(raw);
            p.nr.fetch_sub(1, Relaxed);
        }
        drop(e.objs);

        for h in e.list {
            self.process_raw(h);
            p.nr.fetch_sub(1, Relaxed);
        }
    }

    unsafe extern "C" fn work_fn(work: *mut c::work_struct) {
        let p = unsafe { &*work.byte_sub(offset_of!(Pcpu<T, A, D>, work)).cast::<Pcpu<T, A, D>>() };
        let pending = unsafe { &*p.parent };

        loop {
            let e = p.lock.lock().take_expired(pending.domain());
            let Some(e) = e else { break };
            pending.process_expired(p, e);
        }
    }

    /// Onto a list, the radix being out of reach: whether the list is new,
    /// and wants a grace period started. None if the item's grace period is
    /// over, for it to be processed with the lock dropped.
    fn enqueue_list(&self, s: &mut PcpuState, seq: GpCookie, raw: Raw) -> Option<bool> {
        let i = loop {
            if let Some(i) = s.lists[..ACTIVE].iter().position(|l| l.seq == seq) {
                break i;
            }

            if let Some(i) = s.lists[..ACTIVE].iter().position(|l| l.head.is_none()) {
                break i;
            }

            s.merge_expired_lists(self.domain());

            /*
             * Both lists still waiting, on grace periods neither ours: then
             * ours is over - no more than ACTIVE are pending at once. It can
             * be, having dropped the lock since we took @seq: don't wait here
             * for one of theirs, which interrupts off may keep from ending.
             */
            if self.domain().poll(seq) {
                return None;
            }
        };

        /*
         * Empty, it wants a grace period started - as an empty Seq does -
         * even with our seq: a claim may have emptied it, and the callback
         * have found nothing pending since and disarmed
         */
        let l = &mut s.lists[i];
        let new = l.head.is_none();
        l.seq = seq;
        l.add(raw);
        Some(new)
    }

    /// Queue @p, to be processed once its grace period has elapsed.
    ///
    /// Attempt to enqueue items onto a radix tree; if memory allocation fails,
    /// fall back to a linked list. If @may_sleep, will do GFP_KERNEL memory
    /// allocations, and process expired items.
    fn enqueue(&self, p: NonNull<T>, mut may_sleep: bool) {
        let raw = into_raw(p);
        let mut node = NewNode::none();

        /* We could technically be scheduled before taking the lock and end up
         * using a different cpu's rcu_pending_pcpu: that's ok, it needs a lock
         * anyways
         *
         * And we have to do it this way to avoid breaking PREEMPT_RT, which
         * redefines how spinlocks work:
         */
        let mut p = self.pcpu().raw_this_cpu();
        let mut lock = Some(p.lock.lock());
        let seq = self.domain().get_state();

        'retry: loop {
            let s = match &mut lock {
                Some(s) => s,
                None => {
                    /* check_expired: */
                    if self.domain().poll(seq) {
                        self.process_raw(raw);
                        return;
                    }

                    p = self.pcpu().raw_this_cpu();
                    lock.insert(p.lock.lock())
                }
            };

            if may_sleep {
                if let Some(e) = s.take_expired(self.domain()) {
                    lock = None;
                    self.process_expired(p, e);
                    continue 'retry;
                }
            }

            let start_gp = 'add: {
                if let Some(objs) = s.get_object_radix(seq) {
                    let start = objs.nr == 0;
                    if objs.push(raw, &mut node) {
                        break 'add start;
                    }

                    /*
                     * New radix tree nodes must be added under @p->lock because the
                     * tree root is in a darray that can be resized (typically,
                     * genradix supports concurrent unlocked allocation of new
                     * nodes) - hence preallocation and the retry loop:
                     */
                    if may_sleep {
                        lock = None;
                        may_sleep = node.alloc().is_ok();
                        continue 'retry;
                    }
                }

                match self.enqueue_list(s, seq, raw) {
                    Some(start) => start,
                    None => {
                        lock = None;
                        continue 'retry;
                    }
                }
            };
            p.nr.fetch_add(1, Relaxed);

            if start_gp {
                /*
                 * We only have one callback (ideally, we would have one for
                 * every outstanding graceperiod) - so if our callback is
                 * already in flight, we may still have to start a grace period
                 * (since we used get_state() above, not start_poll())
                 */
                if !s.cb_armed {
                    s.cb_armed = true;
                    self.domain().call(Armed(NonNull::from(p)), Armed::run);
                } else {
                    self.domain().start_poll();
                }
            } else {
                // what's pending on a CPU has its callback armed
                debug_assert!(s.cb_armed, "rcu_pending: queued behind items with no callback armed");
            }
            return;
        }
    }

    /// The first of @p's items claimed, dequeued: most recent radix-tree
    /// entries first, then oldstate lists. One dropped at its free is memory:
    /// any is claimed; one still made is, if T::try_claim() claims it.
    fn claim(&self, p: &Pcpu<T, A, D>) -> Option<Allocated<'_, T, A, D>> {
        let mut claim = None;
        let mut claimed = |raw: Raw| {
            if <T as RcuFreeing>::drops_at_free() {
                return true;
            }
            let t = unsafe { from_raw::<T>(raw).as_ref() };
            claim = t.try_claim().map(|c| (t, c));
            claim.is_some()
        };
        let mut s = p.lock.lock();

        let raw = match s.objs.iter_mut().find_map(|o| o.remove_where(&mut claimed)) {
            Some(raw) => raw,
            None => s.lists.iter_mut().find_map(|l| l.remove_where(&mut claimed))?,
        };
        p.nr.fetch_sub(1, Relaxed);
        Some(match claim {
            Some((t, claim)) => Allocated::Made(t, claim),
            None => Allocated::Uninit(Uninit { pending: self, p: unsafe { from_raw(raw) } }),
        })
    }

    /// A T, or memory for one: one freed and claimed from this CPU, else fresh
    /// from A, else one claimed from any CPU.
    pub fn alloc(&self) -> Result<Allocated<'_, T, A, D>, AllocError> {
        self.alloc_from(|a| a.allocate_tagged(Layout::new::<T>(), AllocTag::of::<T>()))
    }

    /// alloc(), its fresh memory @fresh's.
    fn alloc_from(&self, fresh: impl FnOnce(&A) -> Result<NonNull<[u8]>, AllocError>)
        -> Result<Allocated<'_, T, A, D>, AllocError>
    {
        if let Some(a) = self.claim(self.pcpu().raw_this_cpu()) {
            return Ok(a);
        }
        if let Ok(p) = fresh(self.backing()) {
            return Ok(Allocated::Uninit(Uninit { pending: self, p: p.cast() }));
        }
        self.pcpu().each_cpu().find_map(|p| self.claim(p)).ok_or(AllocError)
    }

    /// The Allocator's alloc(): @layout, if it's within T's - memory, as T
    /// drops at its free, which the Allocator's users do.
    fn allocate_from(&self, layout: Layout, fresh: impl FnOnce(&A) -> Result<NonNull<[u8]>, AllocError>)
        -> Result<NonNull<[u8]>, AllocError>
    {
        <T as RcuFreeing>::assert_drops_at_free();

        let t = Layout::new::<T>();
        if layout.size() > t.size() || layout.align() > t.align() {
            return Err(AllocError);
        }
        let Allocated::Uninit(u) = self.alloc_from(fresh)? else {
            unreachable!("a T dropped at its free, claimed made")
        };
        Ok(NonNull::slice_from_raw_parts(u.into_raw().cast(), t.size()))
    }

    /// @p freed: dropped now, if T is DropAnytime, else once its grace period
    /// is over - its memory handed out again, or back to A, after that.
    ///
    /// # Safety
    /// @p is a T in memory from A - alloc()'s, or another RcuPending's over
    /// the same A - and nothing but readers from before this uses it after.
    pub unsafe fn free(&self, p: NonNull<T>) {
        if <T as RcuFreeing>::drops_at_free() {
            unsafe { ptr::drop_in_place(p.as_ptr()) };
        }
        self.enqueue(p, true)
    }

    /// How many items are queued, not yet processed or claimed.
    pub fn nr_pending(&self) -> usize {
        self.pcpu().each_cpu().map(|p| p.nr.load(Relaxed)).sum()
    }

    fn has_pending_or_armed(&self) -> bool {
        self.pcpu().each_cpu().any(|p| {
            let s = p.lock.lock();
            s.has_pending() || s.cb_armed
        })
    }

    unsafe extern "C" fn init_pcpu(slot: *mut Pcpu<T, A, D>, this: *mut Self, cpu: c_uint) {
        let lock = new_lock!(PcpuState {
            objs:     Vec::new(),
            lists:    Default::default(),
            cb_armed: false,
        }, "rcu_pending_pcpu.lock");
        let work = new_work!(Self::work_fn, "rcu_pending_pcpu.work");
        unsafe {
            (&raw mut (*slot).parent).write(this);
            (&raw mut (*slot).nr).write(AtomicUsize::new(0));
            (&raw mut (*slot).cpu).write(cpu);
            let Ok(()) = init_at(lock, &raw mut (*slot).lock);
            let Ok(()) = init_at(work, &raw mut (*slot).work);
        }
    }

    /// new(), at @this.
    ///
    /// # Safety
    /// @this doesn't move until it's freed.
    unsafe fn init(this: *mut Self, srcu: Option<D>, alloc: A) -> Result<(), AllocError> {
        let p = unsafe { PerCpu::alloc_init(Self::init_pcpu, this) }?.into_raw();

        unsafe {
            (&raw mut (*this).p).write(AtomicPtr::new(p));
            (&raw mut (*this).made).write(UnsafeCell::new(MaybeUninit::new(Made { alloc, srcu })));
        }
        Ok(())
    }

    /// Everything queued waited for, and processed - with what processing's
    /// queued run.
    fn drain(&self) {
        while self.has_pending_or_armed() {
            self.domain().barrier();

            for p in self.pcpu().each_cpu() {
                p.work.flush();
            }
        }

        for p in self.pcpu().each_cpu() {
            p.work.flush();
        }
    }

    /// Everything queued processed, and freed - and what it's over, its SRCU
    /// and allocator, dropped: for an owner whose processing uses what goes
    /// before the RcuPending is dropped. A no-op on one never init()ed, or
    /// exit()ed - as the drop is then.
    ///
    /// # Safety
    /// Nothing enqueues or dequeues meanwhile, or after.
    pub unsafe fn exit(&self) {
        if self.p.load(Relaxed).is_null() {
            return;
        }
        self.drain();

        for p in self.pcpu().cpus() {
            let p = p.as_ptr().cast_mut();
            {
                let s = unsafe { (*p).lock.lock() };
                for i in &s.lists {
                    warn_on!(i.head.is_some());
                }
                warn_on!(s.objs.iter().any(|o| o.nr != 0));
            }
            unsafe { ptr::drop_in_place(p) };
        }

        unsafe {
            free_percpu(self.p.swap(ptr::null_mut(), Relaxed).cast());
            (*self.made.get()).assume_init_drop();
        }
    }
}

// Zeroed, it's one never init()ed: its percpu state null, A not there
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Zeroable for RcuPending<T, A, D> {}

impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Drop for RcuPending<T, A, D> {
    fn drop(&mut self) {
        unsafe { self.exit() }
    }
}

/// A T's memory, as alloc() gives it, for its user to write a T over - and
/// to drop before deallocate(): a build error for a T whose drop waits for
/// its grace period.
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Allocator for RcuPending<T, A, D> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_from(layout, |a| a.allocate_tagged(Layout::new::<T>(), AllocTag::of::<T>()))
    }

    unsafe fn deallocate(&self, p: NonNull<u8>, _: Layout) {
        <T as RcuFreeing>::assert_drops_at_free();
        // a free, from any context - an endio's - so it doesn't sleep
        self.enqueue(p.cast(), false)
    }
}

/// Charging T, whatever it's asked to charge: it allocates nothing else.
unsafe impl<T: RcuRealloc, A: Alloc, D: Deref<Target = Srcu>> Alloc for RcuPending<T, A, D> {
    type Frees = AtOnce;
    charges_itself!();
}

/// A pool of T's, each RCU readers may still be in when it's handed out
/// again - as a T - and back to the port's allocator a grace period after
/// its free.
pub type RcuPool<T> = Mempool<T, RcuPending<T, Global, &'static Srcu>>;

/// A T with the pool it goes back to - a box's, from it: a pool's element.
/// A type of its own, so the pool it names is a pool of it.
#[repr(transparent)]
pub struct Pooled<T: RcuRealloc + 'static>(WithAlloc<T, &'static RcuPool<Pooled<T>>>);

impl<T: RcuRealloc + 'static> HasRcuHead for Pooled<T> {
    const HEAD: usize = <WithAlloc<T, &'static RcuPool<Pooled<T>>> as HasRcuHead>::HEAD;
    const WORK: bool = T::WORK;
}

// as reusable as its T
unsafe impl<T: RcuRealloc + 'static> RcuRealloc for Pooled<T> {
    type Claim<'a> = T::Claim<'a> where Self: 'a;

    fn try_claim(&self) -> Option<T::Claim<'_>> {
        self.0.t.try_claim()
    }
}

impl<T: RcuRealloc> RcuPool<T> {
    /// @min_nr T's held in reserve.
    pub fn rcu(min_nr: usize) -> impl PinInit<Self, BchError> {
        Mempool::with_layout_in(RcuPending::new(None, Global), min_nr, Ok(Layout::new::<T>()))
    }
}

/// A mempool's: its flags for what's fresh from A. One claimed is a T freed,
/// not zeroed: zeroed here if it's asked for.
unsafe impl<T: RcuRealloc, A: AllocGfp, D: Deref<Target = Srcu>> AllocGfp for RcuPending<T, A, D> {
    fn allocate_gfp(&self, layout: Layout, gfp: Flags) -> Result<NonNull<[u8]>, AllocError> {
        let p = self.allocate_from(layout, |a| a.allocate_gfp_tagged(Layout::new::<T>(), gfp, AllocTag::of::<T>()))?;
        if gfp.contains(flags::ZERO) {
            unsafe { p.cast::<u8>().write_bytes(0, p.len()) };
        }
        Ok(p)
    }

    unsafe fn grow_gfp(&self, _: NonNull<u8>, _: Layout, _: Layout, _: Flags) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    charges_itself_gfp!();
}
