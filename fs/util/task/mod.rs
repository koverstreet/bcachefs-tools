// SPDX-License-Identifier: GPL-2.0

//! An async executor.
//!
//! A Task is a future plus a Header, the part the executor needs to run it
//! without knowing the future's type. A task lives in memory its owner
//! provides - a field of the object it's the task of, a bio's front pad, or a
//! box (box.rs) - and the executor never allocates or frees one. Its future is
//! initialized in place and never moves, so a large future is never built on
//! the spawner's stack. (An awaited future is the opposite: rustc builds it on
//! the poller's stack and moves it into the awaiting future, so large state
//! belongs in the task's own locals, with stack_pin_init!().)
//!
//! When the future returns, the executor takes its output, marks the task
//! finished - its last access to the task - and calls the owner's done
//! function with the output, a TaskDone: where the owner learns the task has
//! finished, and may free it. Dropping a task that started and hasn't
//! finished panics.
//!
//! A task is entered by one function, its future's and its done's: its
//! header's work function, which a workqueue runs and every other dispatcher
//! calls - the one indirect call a run makes. It polls, parks and finishes
//! the task with direct calls; what's the same for every task is out of line,
//! not generic: park(), finishing(), and the header's drop.
//!
//! # Where a task runs
//!
//! A task is spawned on a workqueue, a SingleThreadQueue (queue.rs: run by its
//! owner, between the owner's own work), or a kthread of its own; a kthread
//! task always runs there. Or inline: its first poll run by start(), in the
//! caller's context. Every await says where its task resumes, with
//! resume_on():
//! - Queue(q): on workqueue q - or with resume_on_cpu(q, cpu), on q on cpu,
//!   for the part of a task that wants it there.
//! - FreezeInPlace(q): as Queue, each run in a FreezableScope (os/work.rs):
//!   for a task that may wait on work the freezer stops.
//! - SingleThreadQueue(q): on q, by its owner's run() - a thread's, or a worked
//!   one's work.
//! - Inline: in the completer's context, an endio, where everything up to the
//!   next await runs. It must not sleep, or take a lock that isn't irqsave -
//!   C's continue_at(cl, fn, NULL), and as unchecked.
//! The target is recorded in the header (@target) while the await is pending.
//! requeue(at) moves a running task to @at - a queue, or any Resume - an
//! await of nothing: out of an endio's context, say, before it allocates. On
//! @at already, it runs on.
//!
//! Or Spawn::Leased(lease): its first poll, and every resume - an inline one
//! too - on the lease's CallerQueue, on its caller's stack, which the caller
//! runs while it waits for the task: an fsync's writeback, run in the fsync's
//! thread instead of waking a worker for each step. The task gives the lease
//! back as it finishes, after its done function: on its caller's thread.
//!
//! # Running and waiting
//!
//! A task is either running, or parked on exactly one Done (completion.rs),
//! and the header's @waiting says which: that Done's address, or null. Null is
//! every state in which someone owns the task - running, dispatched, not yet
//! started, or finished. @waiting is the task's lock: to run a parked task you
//! change @waiting from its Done to null, and only one party can, so a task is
//! never polled twice at once.
//!
//! An await of a Completion that isn't done names its Done in the poll's
//! Polled - lent to every poll through its Context's Waker - and returns
//! Pending. An await waits on one thing: two named in one poll is a bug, and
//! panics - eager!() starts a future without awaiting it. When the poll
//! returns, park() publishes the Done in @waiting - not before, because only
//! then has every level of the state machine stored where it resumes.
//! The IO's completer marks the Done and calls wake(), which takes @waiting
//! from that Done to null if that's what it holds, and dispatches the task.
//! If the task isn't parked on that Done - it's running, and will see the
//! Done when it next looks, or it's parked on another - wake() writes nothing.
//!
//! The two sides are the wait_event()/wake_up() protocol: park() stores
//! @waiting, then checks the Done; the completer stores the Done, then checks
//! @waiting. Each side's store must be ordered before its load, or both can
//! miss the other and the wakeup is lost. park()'s store is SeqCst, an xchg
//! on x86 as smp_store_mb() is; the completer's compare-exchange is a full
//! barrier by itself. If park() finds the Done completed after publishing,
//! it races the completer for @waiting with the same compare-exchange.
//!
//! Each side reads memory the other may already be finished with. Once
//! @waiting is published, a completer can take the task, run it to the end
//! and free it before park() checks the Done; once the Done is marked, the
//! task can see it, finish and be freed before the completer reads @waiting.
//! So a task - and so every Done in its memory - is freed only after an RCU
//! grace period, and both sides make that last access under rcu_read_lock().
//!
//! Its owner may reuse the memory for another task at once, though: a task
//! made where a finished one was. A late completer of the old one then
//! reaches the new one's header, and its compare-exchange succeeds only if
//! the new task is parked on a Done at the same address - so it dispatches a
//! parked task, as a wake does, and the task's poll finds that Done not done
//! and parks again. That's a spurious wakeup, which the protocol takes like
//! any other: even on an Inline target nothing past the await runs.
//!
//! A poll finds its task through its Context's Waker (current_task()), which
//! is one of ours: its vtable is POLLED, which is how a poll knows it's in a
//! task of ours - a pointer compare, not a downcast's virtual call - and its
//! data is the run's Polled. Nothing wakes a task through a Waker: POLLED's
//! wakes do nothing, and its clone is Waker::noop(), as a clone may outlive
//! the poll.
//!
//! A kthread task's thread runs the task whenever @waiting is null - which,
//! as the task runs nowhere else, means it's been dispatched there - and
//! sleeps otherwise. The done function runs on that thread, so the thread
//! exits on its own when the task finishes; the task's drop stops the thread
//! only if the task never started.
//!
//! Also here: completion.rs, the Done and Completion an IO's end is waited on
//! through; queue.rs, the SingleThreadQueue; box.rs, a task in a box with
//! what it's the task of (TaskBox).

mod attachable;
mod r#box;
pub mod completion;
mod list;
mod queue;
mod select;
mod start_list;
mod wait_llist;
mod waitlist;

pub use attachable::Attachable;
pub use completion::{waiter, Armable, Completion, CompletionReturn, Done, DoneWith, DynDone, Return, Waiter};
pub use list::{TaskList, TASKS};
pub use queue::{CallerQueue, RunqLease, SingleThreadQueue, TaskQueue};
pub use select::{Select, SelectWait};
pub use start_list::StartList;
pub use wait_llist::{WaitLlist, WaitLlistCompletion};
pub use waitlist::{Complete, DynComplete, WaitList, WaitlistCompletion};
pub use r#box::{spawn, Exclusive, Join, MakeTask, NoOwner, OwnerDone, PooledTask, Shared, TaskBox, TaskPool, TaskSlot,
    UninitSlot};

use core::cell::Cell;
use core::fmt;
use core::future::Future;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use crate::data_structures::{fast_list::Listed, llist::LlistNode};
use crate::os::kthread::{self, KthreadRef};
use crate::os::workqueue::{run_raw, FreezeInPlaceQueue, Queue, WorkAt, WorkFn};
use crate::util::errno::Errno;
use crate::util::{alloc::init_at, place::Placed};
use crate::util::rcu::{self, HasRcuHead, RcuHead, RcuMember, RcuWorkHead};
use crate::util::sleep::{sleep_until, Sleep};
use crate::util::Printbuf;
use crate::{new_work, prt};
use pin_init::{pin_data, pin_init, pin_init_from_closure, pinned_drop, PinInit};

/// Where an await resumes its task: one word, in every await - a queue, a
/// SingleThreadQueue or a CallerQueue, its type tagged in its low two bits,
/// or a value none is at. Each is aligned to 4 at least: a workqueue_struct's
/// fields are pointers, wherever it's allocated.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Resume<'a>(NonNull<Queue>, PhantomData<&'a Queue>);

unsafe impl Send for Resume<'_> {}
unsafe impl Sync for Resume<'_> {}

/// A Resume, to match on.
pub enum ResumeAt<'a> {
    Inline,
    Queue(&'a Queue),
    FreezeInPlace(&'a FreezeInPlaceQueue),
    SingleThreadQueue(Pin<&'a SingleThreadQueue>),
    Caller(&'a CallerQueue),
}

const TAG_SINGLE_THREAD_QUEUE: usize = 1;
const TAG_CALLER: usize = 2;
const TAG_FREEZE_IN_PLACE: usize = 3;
const TAGS: usize = 3;

impl<'a> Resume<'a> {
    pub const INLINE: Self = Self::at(1);

    const fn at(v: usize) -> Self {
        Resume(unsafe { NonNull::new_unchecked(core::ptr::without_provenance_mut(v)) }, PhantomData)
    }

    fn tagged<Q>(q: NonNull<Q>, tag: usize) -> Self {
        const { assert!(align_of::<Q>() > TAGS) };
        Resume(q.map_addr(|a| a | tag).cast(), PhantomData)
    }

    pub const fn queue(q: &'a Queue) -> Self {
        Resume(unsafe { NonNull::new_unchecked(core::ptr::from_ref(q).cast_mut()) }, PhantomData)
    }

    pub fn freeze_in_place(q: &'a FreezeInPlaceQueue) -> Self {
        Self::tagged(NonNull::from(q), TAG_FREEZE_IN_PLACE)
    }

    pub fn single_thread_queue(q: Pin<&'a SingleThreadQueue>) -> Self {
        Self::tagged(NonNull::from(q.get_ref()), TAG_SINGLE_THREAD_QUEUE)
    }

    fn caller(q: NonNull<CallerQueue>) -> Self {
        Self::tagged(q, TAG_CALLER)
    }

    /// As a task's header keeps it, past the borrow it was made with.
    fn erased(self) -> Resume<'static> {
        Resume(self.0, PhantomData)
    }

    pub fn get(self) -> ResumeAt<'a> {
        const { assert!(align_of::<Queue>() > TAGS) };
        let p = self.0.as_ptr();
        if p.addr() == 1 {
            return ResumeAt::Inline;
        }
        let q = p.map_addr(|a| a & !TAGS);
        match p.addr() & TAGS {
            TAG_SINGLE_THREAD_QUEUE => ResumeAt::SingleThreadQueue(unsafe { Pin::new_unchecked(&*q.cast()) }),
            TAG_CALLER              => ResumeAt::Caller(unsafe { &*q.cast() }),
            TAG_FREEZE_IN_PLACE     => ResumeAt::FreezeInPlace(unsafe { &*q.cast() }),
            _                       => ResumeAt::Queue(unsafe { self.0.as_ref() }),
        }
    }
}

impl<'a> From<&'a Queue> for Resume<'a> {
    fn from(q: &'a Queue) -> Self {
        Resume::queue(q)
    }
}

impl<'a> From<&'a FreezeInPlaceQueue> for Resume<'a> {
    fn from(q: &'a FreezeInPlaceQueue) -> Self {
        Resume::freeze_in_place(q)
    }
}

/// What a thread waits on - a Completion, a Gather, a Select - sleeping as
/// @how says, to its end: a task's is Resumable, awaited.
pub trait WaitSync {
    type Output;

    fn wait_sync(self, how: Sleep) -> Self::Output;
}

pub trait Resumable {
    type Output;

    fn poll_resume(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output>;

    fn resume_on(self, r: Resume<'_>) -> Resumed<'_, Self>
    where
        Self: Sized,
    {
        Resumed { inner: self, target: r, cpu: None, recorded: None, _pin: PhantomPinned }
    }

    /// resume_on() workqueue @q, on @cpu: queue_work_on().
    fn resume_on_cpu(self, q: &Queue, cpu: u32) -> Resumed<'_, Self>
    where
        Self: Sized,
    {
        Resumed { inner: self, target: Resume::queue(q), cpu: Some(cpu), recorded: None, _pin: PhantomPinned }
    }

    /// Polled from a function that isn't inlined. An awaited future is
    /// normally inlined into its awaiter's poll, so its locals make that frame
    /// bigger on every poll, even polls that never reach it. Use this for an
    /// await on an uncommon path, and box the future first to keep its state
    /// out of the awaiter's future as well.
    fn outlined(self) -> Outlined<Self>
    where
        Self: Sized,
    {
        Outlined { inner: self }
    }
}

impl<F: Future> Resumable for F {
    type Output = F::Output;

    fn poll_resume(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        Future::poll(self, cx)
    }
}

#[must_use = "a future does nothing unless awaited"]
#[pin_data(PinnedDrop)]
pub struct Resumed<'r, A> {
    #[pin]
    inner:    A,
    target:   Resume<'r>,
    cpu:      Option<u32>,
    recorded: Option<Recorded>,
    #[pin]
    _pin:     PhantomPinned,
}

#[derive(Clone, Copy)]
struct Recorded {
    task: TaskRef,
    ours: Target,
    prev: Target,
}

impl<A: Resumable> Future for Resumed<'_, A> {
    type Output = A::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<A::Output> {
        let this = self.project();

        let Some(task) = task_in(cx) else {
            return this.inner.poll_resume(cx);
        };

        let header = unsafe { task.0.as_ref() };
        let ours = match header.target.get() {
            leased if leased.caller().is_some() => leased,
            _ => Target { at: this.target.erased(), cpu: *this.cpu },
        };
        match *this.recorded {
            None => *this.recorded = Some(Recorded { task, ours, prev: header.target.get() }),
            Some(recorded) => assert!(recorded.task == task, "an await moved from one task to another"),
        }
        header.target.set(ours);
        let result = this.inner.poll_resume(cx);
        if result.is_ready() {
            if let Some(recorded) = this.recorded.take() {
                if header.target.get() == recorded.ours {
                    header.target.set(recorded.prev);
                }
            }
        }
        result
    }
}

#[pinned_drop]
impl<A> PinnedDrop for Resumed<'_, A> {
    fn drop(self: Pin<&mut Self>) {
        if let Some(recorded) = self.recorded {
            let target = &unsafe { recorded.task.0.as_ref() }.target;
            if target.get() == recorded.ours {
                target.set(recorded.prev);
            }
        }
    }
}

#[must_use = "a future does nothing unless awaited"]
#[pin_data]
pub struct Outlined<A> {
    #[pin]
    inner: A,
}

impl<A: Resumable> Future for Outlined<A> {
    type Output = A::Output;

    // not inlined: that's the point
    #[inline(never)]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<A::Output> {
        self.project().inner.poll_resume(cx)
    }
}

pub fn requeue<'a>(at: impl Into<Resume<'a>>) -> Resumed<'a, Requeue> {
    Requeue { done: Done::completed(), parked: false }.resume_on(at.into())
}

/// requeue(), onto @q on @cpu.
pub fn requeue_on_cpu(q: &Queue, cpu: u32) -> Resumed<'_, Requeue> {
    Requeue { done: Done::completed(), parked: false }.resume_on_cpu(q, cpu)
}

/// Pending once, on a Done that's done: run() moves the task to its target.
pub struct Requeue {
    done:   Done,
    parked: bool,
}

impl Resumable for Requeue {
    type Output = ();

    fn poll_resume(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.parked {
            return Poll::Ready(());
        }
        self.parked = true;
        park_on(cx, &self.done);
        Poll::Pending
    }
}

/// Where a task runs next: a Resume, and the cpu, where its await names one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Target {
    at:  Resume<'static>,
    cpu: Option<u32>,
}

impl Target {
    const INLINE: Target = Target::of(Resume::INLINE);

    const fn of(at: Resume<'static>) -> Self {
        Target { at, cpu: None }
    }
}

pub enum Spawn<'q, 'n> {
    /// Its first poll run by start(), in the caller's context.
    Inline,
    Queue(&'q Queue),
    FreezeInPlace(&'q FreezeInPlaceQueue),
    SingleThreadQueue(Pin<&'q SingleThreadQueue>),
    Thread(fmt::Arguments<'n>),
    /// On the lease's CallerQueue, its first poll and every resume, till it
    /// gives the lease back.
    Leased(RunqLease),
}

#[repr(C)]
#[pin_data]
#[derive(cstruct_macros::Init)]
#[init(error = Errno)]
#[init_args(target: Target, entry: WorkFn, name: fn() -> &'static str)]
pub struct Header {
    #[pin]
    #[init(RcuWorkHead::new_work(new_work!(entry, "bcachefs task")))]
    work:      RcuWorkHead,
    waiting:   AtomicPtr<Done>,
    /* where it runs next; a Spawn::Leased task's is its CallerQueue for good, holding its lease */
    #[init(Cell::new(target))]
    target:    Cell<Target>,
    #[init(None)]
    thread:    Option<KthreadRef>,
    #[init(Cell::new(false))]
    started:   Cell<bool>,
    /* the executor's done with its memory: set by finish(), read by its drop */
    finished:  AtomicBool,
    #[pin]
    #[init(Listed::none())]
    listed:    Placed<Listed<Header>, crate::at!(Header.listed)>,
    #[init(LlistNode::new())]
    runq_next: LlistNode,
    #[init(name)]
    name:      fn() -> &'static str,
    #[init(RcuMember::default())]
    _rcu:      RcuMember,
}

// What isn't atomic is its owner's alone - starting it, running it,
// dispatching it, dropping it - and @waiting, its lock, hands it from one to
// the next
unsafe impl Sync for Header {}

impl Header {
    /// The task is being dropped: if it never started, takes it off its list
    /// and stops its thread. Returns whether it never started - a started
    /// task dropped its future when it finished.
    #[inline(never)]
    fn dropping(&mut self) -> bool {
        let started = self.started.get();
        assert!(!started || self.finished.load(Ordering::Acquire), "a task freed while it runs");
        if !started {
            self.unlist();
        }
        if let Some(thread) = self.thread.take() {
            if !started {
                thread.stop();
            }
        }
        !started
    }
}

impl Target {
    /// A Spawn::Leased task's caller's queue: its lease.
    fn caller(self) -> Option<NonNull<CallerQueue>> {
        match self.at.get() {
            ResumeAt::Caller(q) => Some(NonNull::from(q)),
            _                   => None,
        }
    }
}

// The free's head is @work, dead once the task has finished: only dispatch()
// queues it. What's still reached locklessly after - a late completer's
// compare-exchange of @waiting, which then fails - must stay outside the head.
impl HasRcuHead for Header {
    const HEAD: usize = core::mem::offset_of!(Header, work);
    const WORK: bool = true;
}

#[repr(C)]
#[pin_data(PinnedDrop)]
#[derive(RcuHead)]
pub struct Task<'q, F: Future> {
    #[pin]
    #[rcu_head]
    header: Header,
    #[pin]
    future: ManuallyDrop<F>,
    _q:     PhantomData<&'q Queue>,
}

unsafe impl<F: Future + Send> Send for Task<'_, F> where F::Output: Send {}
unsafe impl<F: Future + Send> Sync for Task<'_, F> where F::Output: Send {}

/// What a task does when its future returns: given the task and the output.
pub trait TaskDone<'q, F: Future> {
    /// # Safety
    /// @task has finished, and the executor doesn't touch it again.
    unsafe fn done(task: NonNull<Task<'q, F>>, out: F::Output);
}

struct Entry<'q, F, D>(PhantomData<(&'q Queue, F, D)>);

impl<'q, F: Future + Send, D: TaskDone<'q, F>> WorkAt for Entry<'q, F, D> {
    const WORK: usize = core::mem::offset_of!(Header, work);

    #[inline(always)]
    unsafe fn run(entry: NonNull<Self>) {
        unsafe { Task::<'q, F>::run::<D>(entry.cast()) };
    }
}

impl<'q, F: Future + Send> Task<'q, F> {
    pub fn new<'n, D: TaskDone<'q, F>>(spawn: Spawn<'q, 'n>, list: &'n TaskList, make: impl FnOnce() -> F + 'n)
        -> impl PinInit<Self, Errno> + 'n
    where
        F: 'n,
        'q: 'n,
    {
        let thread = if let Spawn::Thread(name) = &spawn { Some(*name) } else { None };
        let target = match spawn {
            Spawn::Inline               => Target::INLINE,
            Spawn::Queue(wq)            => Target::of(Resume::queue(wq).erased()),
            Spawn::FreezeInPlace(wq)    => Target::of(Resume::freeze_in_place(wq).erased()),
            Spawn::SingleThreadQueue(q) => Target::of(Resume::single_thread_queue(q).erased()),
            Spawn::Thread(_)            => Target::INLINE,
            Spawn::Leased(l)            => Target::of(Resume::caller(l.into_raw())),
        };
        // made where it lives, by @make: a future is its whole state machine,
        // and a move of one is a copy of all of it
        let future = unsafe {
            pin_init_from_closure(move |slot: *mut ManuallyDrop<F>| {
                slot.cast::<F>().write(make());
                Ok::<_, core::convert::Infallible>(())
            })
        };
        pin_init!(Self {
            header <- Header::init(target, run_raw::<Entry<'q, F, D>>, core::any::type_name::<F>),
            future <- future,
            _q:     PhantomData,
        }? Errno)
        .pin_chain(move |task| {
            list.add(&task.header.listed);
            if let Some(name) = thread {
                let task_ref = task.task();
                let thread_fn = move || unsafe { Self::run_thread::<D>(task_ref) };
                let thread = unsafe { KthreadRef::create(name, thread_fn) }?;
                *task.project().header.project().thread = Some(thread);
            }
            Ok(())
        })
    }

    pub fn task(&self) -> TaskRef {
        TaskRef(NonNull::from(&self.header))
    }

    /// Polls the task until it finishes, parks, or moves to another target.
    /// Returns whether it finished, its output given to D.
    #[inline(always)]
    unsafe fn run<D: TaskDone<'q, F>>(header: NonNull<Header>) -> bool {
        let task = header.cast::<Self>();
        let h = unsafe { header.as_ref() };
        debug_assert!(h.waiting.load(Ordering::Relaxed).is_null() && !h.finished.load(Ordering::Relaxed));
        let running_on = h.target.get();
        let _freezable = matches!(running_on.at.get(), ResumeAt::FreezeInPlace(_)).then(kthread::freezable_scope);
        let mut polled = Polled { task: TaskRef(header), parks_on: None };

        loop {
            let waker = ManuallyDrop::new(unsafe {
                Waker::from_raw(RawWaker::new((&raw mut polled).cast_const().cast(), &POLLED))
            });
            let mut cx = Context::from_waker(&waker);
            let future = unsafe { (&raw mut (*task.as_ptr()).future).cast::<F>() };
            match unsafe { Pin::new_unchecked(&mut *future) }.poll(&mut cx) {
                Poll::Ready(output) => {
                    unsafe { core::ptr::drop_in_place(future) };
                    let lease = unsafe { polled.task.finishing() };
                    unsafe { D::done(task, output) };
                    drop(lease);
                    return true;
                }
                Poll::Pending => {
                    if unsafe { polled.task.park(polled.parks_on.take(), running_on) } {
                        return false;
                    }
                }
            }
        }
    }

    unsafe fn run_thread<D: TaskDone<'q, F>>(task: TaskRef) {
        let header = unsafe { task.0.as_ref() };
        // stopped before it started: the drop's stop runs us, here
        if !header.started.get() {
            return;
        }
        loop {
            let Ok(()) = sleep_until(Sleep::IDLE.freezable(),
                || header.waiting.load(Ordering::Acquire).is_null().then_some(()));
            if unsafe { Self::run::<D>(task.0) } {
                return;
            }
        }
    }
}

#[pinned_drop]
impl<F: Future> PinnedDrop for Task<'_, F> {
    fn drop(self: Pin<&mut Self>) {
        let task = unsafe { self.get_unchecked_mut() };
        if task.header.dropping() {
            unsafe { ManuallyDrop::drop(&mut task.future) };
        }
    }
}

/// Where a task is made again for each run, in place of the last - which has
/// finished, or never started: dropping one that runs panics. For work done
/// again and again in memory made once. None, till start().
///
/// Started safely, as its task is 'static: what the future borrows outlives
/// it, and it's pinned, so its memory lasts till the task's done - a drop
/// while it runs panics, and what holds it is freed a grace period on, past
/// its late completers.
#[pin_data(PinnedDrop)]
pub struct TaskInPlace<'q, F: Future> {
    #[pin]
    task: core::mem::MaybeUninit<Task<'q, F>>,
    made: bool,
    _rcu: RcuMember,
}

impl<F: Future + Send + 'static> TaskInPlace<'static, F> {
    /// A task of the future @make makes, made where the last one was - dropped
    /// first - and started.
    pub fn start<'n, D: TaskDone<'static, F>>(self: Pin<&mut Self>, spawn: Spawn<'static, 'n>,
                                              list: &'static TaskList, make: impl FnOnce() -> F + 'n)
        -> Result<(), Errno>
    {
        let task = self.make(Task::new::<D>(spawn, list, make))?;
        unsafe { task.task().start() };
        Ok(())
    }
}

impl<'q, F: Future + Send> TaskInPlace<'q, F> {
    pub fn new<E>() -> impl PinInit<Self, E> {
        pin_init!(Self { task: core::mem::MaybeUninit::uninit(), made: false, _rcu: RcuMember::default() }? E)
    }

    fn make(self: Pin<&mut Self>, init: impl PinInit<Task<'q, F>, Errno>) -> Result<Pin<&mut Task<'q, F>>, Errno> {
        let this = unsafe { self.get_unchecked_mut() };
        if core::mem::replace(&mut this.made, false) {
            unsafe { this.task.assume_init_drop() };
        }
        unsafe { init_at(init, this.task.as_mut_ptr()) }?;
        this.made = true;
        Ok(unsafe { Pin::new_unchecked(this.task.assume_init_mut()) })
    }

    pub fn get(&self) -> Option<&Task<'q, F>> {
        self.made.then(|| unsafe { self.task.assume_init_ref() })
    }
}

#[pinned_drop]
impl<F: Future> PinnedDrop for TaskInPlace<'_, F> {
    fn drop(self: Pin<&mut Self>) {
        let this = unsafe { self.get_unchecked_mut() };
        if this.made {
            unsafe { this.task.assume_init_drop() };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TaskRef(NonNull<Header>);

unsafe impl Send for TaskRef {}
unsafe impl Sync for TaskRef {}

impl TaskRef {
    /// Its kthread's, if it has one of its own.
    pub fn thread(&self) -> Option<crate::os::sched::ThreadRef> {
        unsafe { self.0.as_ref() }.thread.as_ref().map(KthreadRef::thread)
    }

    pub fn to_text(&self, out: &mut Printbuf) {
        let h = unsafe { self.0.as_ref() };
        let waiting = h.waiting.load(Ordering::Relaxed);

        prt!(out, "{} ", (h.name)());
        if !h.started.get() {
            prt!(out, "not started\n");
        } else if h.finished.load(Ordering::Relaxed) {
            prt!(out, "finished\n");
        } else if !waiting.is_null() {
            prt!(out, "waiting on {waiting:p}\n");
        } else {
            prt!(out, "running\n");
        }
    }

    /// # Safety
    /// The task's memory lasts till its done function runs, and what its
    /// future borrows outlives it.
    pub unsafe fn start(self) {
        assert!(!unsafe { self.0.as_ref() }.started.replace(true), "a task started twice");
        unsafe { self.dispatch() };
    }

    unsafe fn dispatch(self) {
        let header = unsafe { self.0.as_ref() };
        if let Some(thread) = &header.thread {
            thread.wake();
            return;
        }
        let target = header.target.get();
        match target.at.get() {
            ResumeAt::Inline => unsafe { self.run() },
            ResumeAt::Queue(wq) => {
                match target.cpu {
                    Some(cpu) => unsafe { header.work.work().queue_on(wq, cpu) },
                    None      => unsafe { header.work.work().queue(wq) },
                };
            }
            ResumeAt::FreezeInPlace(wq) => {
                let wq = wq.queue();
                match target.cpu {
                    Some(cpu) => unsafe { header.work.work().queue_on(wq, cpu) },
                    None      => unsafe { header.work.work().queue(wq) },
                };
            }
            ResumeAt::SingleThreadQueue(q) => unsafe { q.dispatch(self.0) },
            ResumeAt::Caller(q)            => unsafe { q.dispatch(self.0) },
        }
    }

    unsafe fn run(self) {
        unsafe { self.0.as_ref().work.work().run_now() };
    }

    /// Marks the task finished and takes it off its list. A leased task's
    /// lease is returned to be dropped after the done function: the done
    /// function may free the task, and dropping the lease lets the caller
    /// go.
    #[inline(never)]
    unsafe fn finishing(self) -> Option<RunqLease> {
        let header = unsafe { self.0.as_ref() };
        let lease = header.target.get().caller().map(|q| unsafe { RunqLease::from_raw(q) });
        header.unlist();
        header.finished.store(true, Ordering::Release);
        lease
    }

    /// After a Pending poll: parks the task on @parks_on, or dispatches it if
    /// its target is no longer @running_on. Returns false if @parks_on is
    /// already done and the task should be polled again here.
    #[inline(never)]
    unsafe fn park(self, parks_on: Option<NonNull<Done>>, running_on: Target) -> bool {
        let header = unsafe { self.0.as_ref() };
        let parked_on = parks_on.expect("a task pending on nothing: nothing will run it again");
        if !unsafe { parked_on.as_ref() }.done() {
            let _rcu = rcu::read_lock();
            header.waiting.store(parked_on.as_ptr(), Ordering::SeqCst);
            if !unsafe { parked_on.as_ref() }.done_ordered() {
                return true;
            }
            let took_it_back = header.waiting
                .compare_exchange(parked_on.as_ptr(), null_mut(), Ordering::SeqCst, Ordering::Relaxed)
                .is_ok();
            if !took_it_back {
                return true;
            }
        }

        if header.thread.is_none() && header.target.get() != running_on {
            unsafe { self.dispatch() };
            return true;
        }
        false
    }

    pub(super) unsafe fn wake(self, done: NonNull<Done>) {
        let header = unsafe { self.0.as_ref() };
        let was_parked_on_it = header.waiting
            .compare_exchange(done.as_ptr(), null_mut(), Ordering::SeqCst, Ordering::Relaxed)
            .is_ok();
        if was_parked_on_it {
            unsafe { self.dispatch() };
        }
    }
}

pub fn current_task() -> impl Future<Output = TaskRef> {
    core::future::poll_fn(|cx| Poll::Ready(task_in(cx).expect("polled outside a task of ours")))
}

/// @f, a pinned future, polled once, in this task's poll, and gone on from:
/// started, and awaited later. What it parks on is forgotten - wake() writes
/// nothing to a task not parked on that Done, and @f, awaited later, looks at
/// it again - and the task's target is put back as it was. Where it resumes
/// is the task's when it's awaited: an await of something already done
/// doesn't move the task.
///
/// ```ignore
/// let read = pin!(read::read(fs, rbio, inum, flags));
/// let read = eager!(read);
/// ...
/// read.await
/// ```
#[macro_export]
macro_rules! eager {
    ($f:expr) => {
        $crate::util::task::eager_start($f).await
    };
}

#[doc(hidden)]
pub fn eager_start<F: Future>(f: Pin<&mut F>) -> impl Future<Output = Eager<'_, F>> {
    let mut f = Some(f);
    core::future::poll_fn(move |cx| {
        let task = task_in(cx).expect("polled outside a task of ours");
        debug_assert!(polled_of(cx).parks_on.is_none());
        let target = &unsafe { task.0.as_ref() }.target;
        let was = target.get();

        let mut f = f.take().expect("eager!(), polled again");
        let ret = f.as_mut().poll(cx);

        polled_of(cx).parks_on = None;
        target.set(was);
        Poll::Ready(match ret {
            Poll::Ready(out) => Eager::Done(Some(out)),
            Poll::Pending    => Eager::Started(f),
        })
    })
}

/// A future eager!() started: what it came to, if that first poll finished it.
pub enum Eager<'f, F: Future> {
    Done(Option<F::Output>),
    Started(Pin<&'f mut F>),
}

// the output is moved out, never pinned
impl<F: Future> Unpin for Eager<'_, F> {}

impl<F: Future> Future for Eager<'_, F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        match self.get_mut() {
            Eager::Done(out) => Poll::Ready(out.take().expect("an eager future's output, awaited twice")),
            Eager::Started(f) => f.as_mut().poll(cx),
        }
    }
}

struct Polled {
    task:     TaskRef,
    parks_on: Option<NonNull<Done>>,
}

static POLLED: RawWakerVTable = RawWakerVTable::new(
    |_| RawWaker::new(Waker::noop().data(), Waker::noop().vtable()),
    |_| {}, |_| {}, |_| {});

fn polled_in<'a>(cx: &'a mut Context<'_>) -> Option<&'a mut Polled> {
    let w = cx.waker();
    core::ptr::eq(w.vtable(), &POLLED).then(|| unsafe { &mut *w.data().cast_mut().cast::<Polled>() })
}

fn task_in(cx: &mut Context<'_>) -> Option<TaskRef> {
    polled_in(cx).map(|polled| polled.task)
}

fn polled_of<'a>(cx: &'a mut Context<'_>) -> &'a mut Polled {
    polled_in(cx).expect("polled outside a task of ours")
}

fn park_on(cx: &mut Context<'_>, done: &Done) {
    let already = polled_of(cx).parks_on.replace(NonNull::from(done));
    assert!(already.is_none(), "two awaits pending in one poll: a task waits on one thing at a time");
}
