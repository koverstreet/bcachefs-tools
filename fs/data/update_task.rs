// SPDX-License-Identifier: GPL-2.0

//! A data update run as an async task: the update, an Update, is the home of
//! its task's box (util/task's TaskSlot, an Exclusive one), and the body - the
//! async fn that runs it, a mover's (moving_update.rs) or a promote's
//! (promote.rs) - its future, which has the update as its own.
//!
//! Each step of its life has a type:
//! - spawn() allocates the box, the update not made yet nor its task:
//!   Spawned - or a promote's, spawn_held(), with its InFlight, whose write
//!   ref its queue's found through.
//! - init() makes the update in it, in the spawner's transaction: Ready - or,
//!   on error, the box is dropped. A mover's starts at once, and reads itself,
//!   awaiting read_update() of a clone of the update's buffer; a promote's
//!   waits for the read it's made for to read into its buffer, lent it -
//!   AwaitingRead - which starts it with what it came to.
//! - The task's future is made as it starts, by its body, from a Body: the
//!   update, as the task's own, holding what init() took till exit() gives it
//!   back - or, if the task never starts, its Ready or AwaitingRead's drop.
//!
//! Body derefs to the DataUpdate. While its IO is in flight the IO writes the
//! update, so no other reference to it may be live then: write() takes the
//! Body by &mut until the IO is done - lending the op to the write path's
//! write(), awaited as a mover's read() is.
//!
//! An update in flight is on the DataUpdate async object list, which
//! debugfs walks under RCU, reading it racily: so the task's memory is freed
//! a grace period after it's done, as every task's is, and the Update dropped
//! then too - an RcuDropMember's.

use crate::btree::{bkey::BkeySC, iter::{BtreeIter, TransAttempt}};
use crate::util::errno::Errno;
use crate::alloc::write_point::WritePointSpecifier;
use crate::opts::IoOpts;
use crate::data::moving::{Moving, MovingRef, MovingShared};
use crate::data::read::ReadDone;
use crate::data::scrub_journal::BadRef;
use crate::data::update::{DataUpdate, DataUpdateOpts, DataUpdateType, UpdateRef, UpdateSide};
use crate::data_structures::fast_list::{FastList, Listed};
use crate::debug::async_objs::{AsyncObj, AsyncObjs};
use crate::errcode::{BchError, Errcode};
use crate::data::promote::InFlight;
use crate::fs::Fs;
use crate::os::bio::{Bio, Pages};
use crate::util::alloc::Global;
use crate::util::task::{Exclusive, MakeTask, Resume, Spawn, TaskList, TaskSlot, UninitSlot};
use crate::util::rcu::{Detach, NothingToDetach, RcuDropMember};
use crate::util::refcount::TryRefcount;
use crate::util::Printbuf;
use core::future::Future;
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use crate::util::place::Placed;
use cstruct_macros::Init;
use pin_init::{pin_data, PinInit};
use crate::format::Btree;

#[pin_data]
#[derive(Init)]
#[init_args(u: impl PinInit<DataUpdate, BchError>)]
pub struct Update {
    #[pin]
    #[init(Listed::none())]
    listed:    Placed<Listed<Update>, crate::at!(Update.listed)>,
    /// Read by the listing's walk
    #[pin]
    #[init(u)]
    u:         DataUpdate,
    /// The listing's walk may be reading its key; its drop doesn't sleep
    #[init(unsafe { RcuDropMember::new() })]
    rcu:       RcuDropMember,
}

impl Update {
    fn data(&self) -> &DataUpdate {
        &self.u
    }

    fn data_mut(self: Pin<&mut Self>) -> &mut DataUpdate {
        self.project().u.get_mut()
    }
}

type Slot<F> = TaskSlot<'static, Update, F, Global, Exclusive>;

/// The update's box, its home not made: allocated in @t's attempt, its locks
/// dropped if it has to wait - which init() mustn't, so it's apart. Out of
/// memory is reported as @enomem.
fn alloc<F: Future + Send>(t: &TransAttempt<'_, '_>, enomem: Errcode)
    -> Result<UninitSlot<'static, Update, F>, BchError>
{
    let fs = t.fs();
    t.allocate_dropping_locks(|| Ok(UninitSlot::new(Global)?))
        .map_err(|e| if e.matches(Errno::ENOMEM) { fs.err(enomem) } else { e })
}

/// Makes the update's box, its task to run on @moving's run queue, holding a
/// ref on it that its drop waits out. Also takes the update's ref on the
/// filesystem, as its @type_ needs: see UpdateRef. Out of memory is reported
/// as @enomem.
pub(crate) fn spawn<F: Future + Send>(t: &TransAttempt<'_, '_>, moving: &MovingShared, type_: DataUpdateType,
                                      enomem: Errcode) -> Result<Spawned<F, MovingRef>, BchError>
{
    let fs = t.fs();
    let fs_ref = if type_ == DataUpdateType::scrub_no_repair {
        UpdateRef::Read(fs.require(fs.ro_ref.tryget(), Errcode::erofs_data_update_no_ro_ref)?)
    } else {
        // live, not tryget(): copygc moves while going read-only waits for writes
        UpdateRef::Write(fs.require(fs.writes.tryget_live(), Errcode::erofs_no_writes_data_write)?)
    };
    Ok(Spawned { slot: alloc(t, enomem)?, on: moving.get(), fs_ref })
}

/// spawn(), for a promote: on promote_wq, in the filesystem @in_flight's write
/// ref keeps - which its task's box holds till it's done.
pub(crate) fn spawn_held<F: Future + Send>(t: &TransAttempt<'_, '_>, in_flight: InFlight, enomem: Errcode)
    -> Result<Spawned<F, InFlight>, BchError>
{
    let fs_ref = UpdateRef::Write(in_flight.write_ref());
    Ok(Spawned { slot: alloc(t, enomem)?, on: in_flight, fs_ref })
}

/// An update's box, its update not made yet, nor its task: freed a grace
/// period after it's done - the async object list's walk may still be
/// reading it.
pub struct Spawned<F: Future, K> {
    slot:    UninitSlot<'static, Update, F>,
    on:      K,
    fs_ref:  UpdateRef,
}

impl<F: Future + Send, K> Spawned<F, K> {
    /// The update made in its box by DataUpdate::init(), set up, and readied
    /// for its read: listed. On error the box is dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn init(self, t: &TransAttempt<'_, '_>, iter: Option<&BtreeIter<'_>>, moving: Option<&Moving<'_>>,
                wp: WritePointSpecifier, io_opts: &IoOpts, data_opts: DataUpdateOpts,
                btree: Btree, k: BkeySC<'_>) -> Result<Ready<F, K>, BchError> {
        let Spawned { slot, on, fs_ref } = self;
        let mut slot = slot.init(Update::init(DataUpdate::init(wp, io_opts, data_opts, btree, k, fs_ref)))?;
        slot.home().data_mut().setup(t, iter, moving, io_opts)?;

        // SAFETY: an update is done before its filesystem goes
        let _ = unsafe { slot.home().listed.list(&t.fs().async_objs.data_update) };

        Ok(Ready { slot: Unstarted(Some(slot)), on })
    }
}

/// An update's box, set up, its task not started. Dropped, what setup() took
/// is given back at once, not with the box a grace period on: a restart's
/// retry would find its own key still in flight.
struct Unstarted<F>(Option<Slot<F>>);

impl<F> Unstarted<F> {
    fn take(mut self) -> Slot<F> {
        self.0.take().expect("an update's task, started once")
    }
}

impl<F> Deref for Unstarted<F> {
    type Target = Slot<F>;

    fn deref(&self) -> &Slot<F> {
        self.0.as_ref().expect("an update's box, before its task's started")
    }
}

impl<F> DerefMut for Unstarted<F> {
    fn deref_mut(&mut self) -> &mut Slot<F> {
        self.0.as_mut().expect("an update's box, before its task's started")
    }
}

impl<F> Drop for Unstarted<F> {
    fn drop(&mut self) {
        if let Some(slot) = &mut self.0 {
            slot.home().data_mut().held = None;
        }
    }
}

/// An update that's set up, its box's task not made yet: the spawner makes it.
pub struct Ready<F, K> {
    slot: Unstarted<F>,
    on:   K,
}

/// What makes an update's task's future, as a MakeTask does: from its Body,
/// what its box holds - a mover's context's ref, a promote's InFlight - and
/// @I, what it's started with - a promote's read.
pub trait UpdateBody<R, I = ()>: Send + 'static {
    type Fut<'h>: Future<Output = ()> + Send where R: 'h;

    fn make<'h>(self, held: &'h R, u: Body<'h>, input: I) -> Self::Fut<'h>;
}

/// An update's body, and what it's started with: its task's MakeTask.
struct Start<B, I> {
    body:  B,
    input: I,
}

impl<R, I: 'static, B: UpdateBody<R, I>> MakeTask<Update, R> for Start<B, I> {
    type Fut<'h> = B::Fut<'h> where R: 'h;

    fn make<'h>(self, r: &'h R, up: Pin<&'h mut Update>) -> B::Fut<'h> where R: 'h, Self: 'h {
        self.body.make(r, Body { up }, self.input)
    }
}

impl<F: Future<Output = ()> + Send + 'static> Ready<F, MovingRef> {
    /// The task, its future made by @body, started on its moving context's
    /// run queue, on @tasks: its body reads.
    pub(crate) fn start<B: UpdateBody<MovingRef, Fut<'static> = F>>(self, tasks: &TaskList, body: B) {
        let Ready { slot, on } = self;
        slot.take().start_held(on, |m| Spawn::SingleThreadQueue(m.runq()), tasks, Start { body, input: () })
    }
}

impl<F: Future + Send> Ready<F, InFlight> {
    /// The task, to have its future made by @body, for a read another does
    /// into its buffer - a promote's - to start.
    pub fn awaiting_read<B: UpdateBody<InFlight, ReadDone, Fut<'static> = F>>(self, body: B) -> AwaitingRead<B> {
        let Ready { slot, on } = self;
        AwaitingRead { slot, on, body }
    }
}

impl<F: Future + Send, K> Deref for Ready<F, K> {
    type Target = DataUpdate;

    fn deref(&self) -> &DataUpdate {
        self.slot.data()
    }
}

impl<F: Future + Send, K> DerefMut for Ready<F, K> {
    fn deref_mut(&mut self) -> &mut DataUpdate {
        self.slot.home().data_mut()
    }
}

/// An update's task, waiting for the read into its buffer: made and started
/// only with what the read came to, its body's input. Dropped unstarted, the
/// update is never exit()ed.
pub struct AwaitingRead<B: UpdateBody<InFlight, ReadDone>> {
    slot: Unstarted<B::Fut<'static>>,
    on:   InFlight,
    body: B,
}

impl<B: UpdateBody<InFlight, ReadDone>> AwaitingRead<B> {
    /// Its buffer's pages and @bio's, traded: lent to the read's bounce, and
    /// given back once the read's done with them.
    pub fn swap_buf(&mut self, bio: &mut Bio<Pages>) {
        bio.swap_pages(&mut self.slot.home().data_mut().buf);
    }

    pub fn start(self, read: ReadDone) {
        let AwaitingRead { slot, on: in_flight, body } = self;
        // its list, through another ref: @in_flight goes to the box
        let fs = in_flight.write_ref();
        slot.take().start_held(in_flight, |p| Spawn::Queue(p.fs().promote_wq()), fs.tasks(),
                               Start { body, input: read })
    }
}

/// Off its list before its drop's grace period.
impl Detach for Update {
    fn detach(&self) {
        self.listed.unlist();
    }
}

impl !NothingToDetach for Update {}

// SAFETY: the task is dropped and its memory freed a grace period after it's
// done, its key buffer with it. A mover's doesn't read its context, which
// isn't freed a grace period after it's done
unsafe impl AsyncObj for Update {
    fn list(lists: &AsyncObjs) -> &FastList<Self> {
        &lists.data_update
    }

    #[cold]
    fn to_text(&self, out: &mut Printbuf, _: &Fs) {
        crate::data::update::data_update_inflight_to_text(out, self.data())
    }
}

// ── Body ─────────────────────────────────────────────────────────────────

/// The update, its task's own.
pub struct Body<'h> {
    up: Pin<&'h mut Update>,
}

impl Body<'_> {
    /// The write of what @read read, if read_done() says there is one,
    /// allocated @resume, as write() is: the update's result. A journal
    /// scrub's update puts what it finds bad to @found.
    pub async fn write(&mut self, read: ReadDone, found: Option<&BadRef>, resume: Resume<'_>)
        -> Result<(), BchError>
    {
        if self.read_done(read, found)? {
            let DataUpdate { op, side, buf, index, .. } = &mut **self;
            let UpdateSide::Write(res) = side else {
                panic!("a data update that writes, holding no write ref");
            };
            use crate::data::write::{write, WriteData, WriteFor};
            let len = op.crc.compressed_size << 9;
            write(op, res, WriteData::Update(buf, len), WriteFor::Update(index), resume).await.ret?;
        }
        Ok(())
    }

    /// Takes the update off its async object list, and exit()s it.
    pub fn exit(self, ret: Result<(), BchError>) {
        let Body { up } = self;
        up.listed.unlist();
        up.data_mut().exit(ret)
    }
}

impl Deref for Body<'_> {
    type Target = DataUpdate;

    fn deref(&self) -> &DataUpdate {
        self.up.data()
    }
}

impl DerefMut for Body<'_> {
    fn deref_mut(&mut self) -> &mut DataUpdate {
        self.up.as_mut().data_mut()
    }
}
