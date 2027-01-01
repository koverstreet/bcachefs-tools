// SPDX-License-Identifier: GPL-2.0

//! Recovery passes: scheduling and running them, at mount and online.
//!
//! The superblock records passes by stable id: recovery_passes_required, the
//! passes it needs run, and the recovery_passes section, when each last ran
//! and for how long, for ratelimiting. btrees_clean is written through, so
//! it's valid after an unclean shutdown.
//!
//! Ratelimiting: a pass is held off while its last runtime is over
//! 1/fraction of the time since it ran, unless set_no_ratelimit() - a repair
//! found more to do. SELF_HEAL_RATELIMIT keeps self healing from repeatedly
//! scheduling expensive passes. A failing pass backs off 2^n times its
//! runtime, up to FAILING_RATELIMIT: transient failures retry soon, while a
//! fixed 100x once left a pass unscheduled for 21 hours (tools#941). That's
//! in memory - a failing pass doesn't write the superblock - and ignores
//! no_ratelimit. Any pass succeeding resets it, as it may have fixed a
//! dependency; fsck ignores it.
//!
//! Scheduling - run_explicit():
//! - Persistent, in the superblock; or ephemeral, in memory, for callers
//!   holding btree locks - the need is re-derivable.
//! - A pass reruns each time damage is found, unless skip_if_complete: if
//!   it already ran it can't fix this, and rescheduling would force fsck on
//!   every mount. scan_for_btree_nodes is never persistent (check_topology
//!   runs it) and doesn't rerun: it's a prerequisite, not a fix.
//! - recovery_passes_skip_scheduled records without running, for tools that
//!   open a filesystem to inspect it.
//! - require() returns Ok if the pass ran recently, else restart_recovery or
//!   recovery_pass_will_run.
//!
//! While the pass loop runs (running_recovery_passes - the async runner
//! too), a scheduled pass runs in the current run, or if the loop is past it,
//! rewinds: restart_recovery to the caller, and the loop restores everything
//! scheduled this run and goes back.
//! - After BCH_FS_started only online passes run now; others are scheduled,
//!   not errored, so a repair request from the IO path isn't a hard error.
//! - No pass runs twice in a run (passes_attempted). Gating on completion
//!   looped on a pass that kept failing (delete_dead_snapshots <->
//!   check_subvols); re-queueing would loop too.
//! - Ephemeral schedules never rewind: the caller may be an atomic trigger.
//!   The async runner reruns the pass instead.
//! - restart_recovery with no rewind armed is the pass failing.
//!
//! At mount: set_may_go_rw can't be excluded, or we'd update through the
//! journal replay keys. Online passes with no offline dependents are
//! deferred to the async runner, except in debug builds, which rerun
//! recovery to check it left the filesystem clean. nochanges runs nothing in
//! the background: it isn't rw after recovery. go_rw_in_recovery(): any
//! scheduled work goes rw now; it can't later.
//!
//! The async runner reads recovery_passes_required under sb_lock: the
//! section that records a request also kicks the runner, and c->sb is updated
//! only when its write finishes. run_lock serializes runs.
//!
//! FsRecovery has one progress indicator: no pass has two live at once
//! (check_reconcile_work_data_btrees()). dropped: node keys repair removed
//! outside a transaction, whose triggers touch other btrees - check_topology
//! runs them once every btree is repaired.

pub use crate::init::passes_format::{PassFlags, RecoveryPass, RecoveryPasses, RecoveryPassStable, RecoveryPassStables};

use crate::btree::bkey_buf::BkeyBuf;
use crate::data_structures::{cuckoo::PendingSet, enum_array::{ArrayEnum, EnumArray}, indexed::Indexed};
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, Btrees, Sb, SbFeature, SbFieldExt};
use crate::fs::{Fs, FsFlag, SbLockGuard};
use crate::init::passes::pass::RUN;
use crate::init::passes::RecoveryRunner as Runner;
use crate::init::passes_format::{RecoveryPassEntry, SbFieldRecoveryPasses};
use crate::init::progress::ProgressIndicator;
use crate::locking::{ExclusiveGuard, Locked, Mutex, SpinLockIrq};
use crate::os::kernel::NSEC_PER_SEC;
use crate::os::time::{CoarseRealtime, Instant, Monotonic, UNIX_EPOCH};
use crate::os::workqueue::{Queue, ReffedWork};
use crate::posix::{inode, inode_format::BCACHEFS_ROOT_INO};
use crate::sb::io::{SbFieldOps, SbResize, SbWrite};
use crate::snapshots::{format::BCACHEFS_ROOT_SUBVOL, subvolume::{self, SubvolInum}};
use crate::sb::errors_format::SbErrorIds;
use crate::types::{Le32, Le64};
use crate::util::place::Contained;
use crate::util::vstructs::{Head, Unvalidated, Validated};
use crate::util::{alloc::Vec, DateTime, Nsecs, Printbuf};
use crate::{here, message, new_lock, prt};
use cstruct_macros::{stable_enum, placed, Init, MaybeZeroable, Publish, TypeInfo};
use pin_init::pin_data;

#[stable_enum(closed)]
#[mask(RunRecoveryPassFlags: u32)]
#[repr(u32)]
pub enum RunRecoveryPassFlag {
    ratelimit = 0,
    ephemeral = 1,
    skip_if_complete = 2,
}

#[derive(Clone, Copy, MaybeZeroable, TypeInfo)]
pub struct RecoveryRunner {
    pub pass_start_time: Instant<Monotonic>,
    pub rewound_from: RecoveryPass,
    pub rewound_to: RecoveryPass,
    pub passes_attempted: RecoveryPasses,
    pub passes_failing: RecoveryPasses,
    pub passes_ratelimiting: RecoveryPasses,
    pub passes_failing_ratelimit: EnumArray<RecoveryPass, RecoveryPassEntry>,
    pub passes_failing_nr: EnumArray<RecoveryPass, u8>,
}

#[repr(C)]
#[derive(MaybeZeroable, Publish)]
pub struct RecoveryWords {
    pub scheduled_passes_ephemeral: RecoveryPasses,
    pub current_passes: RecoveryPasses,
    pub current_pass: RecoveryPass,
    pub pass_done: RecoveryPass,
    pub passes_complete: RecoveryPasses,
}

#[placed(Fs.recovery)]
#[pin_data]
#[derive(MaybeZeroable, TypeInfo, Init)]
pub struct FsRecovery {
    pub progress: ProgressIndicator,

    #[pin]
    #[init(new_lock!(::pin_init::zeroed(), ::pin_init::zeroed(), "FsRecovery::runner"))]
    pub runner: Locked<SpinLockIrq, RecoveryRunner, RecoveryWords>,

    #[pin]
    #[init(new_lock!((), "FsRecovery::run_lock"))]
    pub run_lock: Locked<Mutex>,

    #[pin]
    #[init(new_lock!(Vec::new()))]
    pub(crate) dropped: Locked<Mutex, Vec<(Btree, u32, BkeyBuf)>>,

    #[pin]
    #[init(PendingSet::new())]
    pub(crate) recount_subdirs: PendingSet<u64>,

    #[pin]
    pub(crate) work: ReffedWork<async_runner, crate::field!(super.writes)>,
}

#[macro_export]
macro_rules! recovery_pass {
    ($name:ident => $pass:expr) => {
        impl $crate::init::passes::Run for $crate::init::passes::pass::$name {
            fn run(fs: &$crate::fs::Fs) -> Result<(), $crate::errcode::BchError> {
                ($pass)(fs).map_err(Into::into)
            }
        }
    };
}

pub trait Run {
    fn run(fs: &Fs) -> Result<(), BchError>;
}

type Pass = RecoveryPass;
type Flags = RunRecoveryPassFlags;

const NR: usize = Pass::NR as usize;

pub const LAST: Pass = Pass::from_bits(NR as u32 - 1);

#[allow(non_camel_case_types)]
pub mod pass {
    use crate::init::passes_format::RecoveryPass_arms;

    macro_rules! pass_types {
        ($(($name:ident, $($rest:tt)*)),* $(,)?) => {
            $(pub struct $name;)*

            pub(super) const RUN: [fn(&crate::fs::Fs) -> Result<(), crate::errcode::BchError>; super::NR] =
                [$(<$name as super::Run>::run),*];
        };
    }
    RecoveryPass_arms!(pass_types);
}

const NONE: Pass = Pass::recovery_pass_empty;

pub fn passes_match(flags: PassFlags) -> RecoveryPasses {
    Pass::ALL.iter().copied().filter(|p| p.when().intersects(flags)).collect()
}

pub fn fsck_passes() -> RecoveryPasses {
    passes_match(PassFlags::FSCK)
}

fn passes_from(pass: Pass) -> RecoveryPasses {
    Pass::ALL.iter().copied().filter(|&p| p >= pass).collect()
}

fn recovery_pass_empty(_fs: &Fs) -> Result<(), BchError> {
    Ok(())
}
crate::recovery_pass!(recovery_pass_empty => recovery_pass_empty);

fn lookup_root_inode(fs: &Fs) -> Result<(), BchError> {
    let inum = SubvolInum { subvol: BCACHEFS_ROOT_SUBVOL.into(), inum: BCACHEFS_ROOT_INO.into() };
    let trans = crate::btree_trans!(fs);
    trans.lockrestart_do(|t| {
        subvolume::lookup_not_deleted(t, BCACHEFS_ROOT_SUBVOL)?;
        inode::find_by_inum_trans(t, inum, here!()).map(drop)
    })
}
crate::recovery_pass!(lookup_root_inode => lookup_root_inode);

const STABLE_NR: usize = {
    let (mut nr, mut i) = (0, 0);
    while i < NR {
        let id = Pass::from_bits(i as u32).stable().0 as usize;
        if id >= nr {
            nr = id + 1;
        }
        i += 1;
    }
    nr
};

const _: () = assert!(STABLE_NR <= 128);

const FROM_STABLE: [Option<Pass>; STABLE_NR] = {
    let (mut map, mut i) = ([None; STABLE_NR], 0);
    while i < NR {
        let pass = Pass::from_bits(i as u32);
        let id = pass.stable().0 as usize;
        assert!(map[id].is_none(), "recovery pass stable id reused");
        map[id] = Some(pass);
        i += 1;
    }
    map
};

impl RecoveryPassStable {
    pub const fn pass(self) -> Option<Pass> {
        let id = self.0 as usize;
        if id < STABLE_NR { FROM_STABLE[id] } else { None }
    }
}

impl RecoveryPasses {
    pub fn stable(self) -> RecoveryPassStables {
        self.into_iter().map(Pass::stable).collect()
    }
}

impl RecoveryPassStables {
    pub fn passes(self) -> RecoveryPasses {
        self.into_iter().filter_map(RecoveryPassStable::pass).collect()
    }
}

impl SbFieldOps for SbFieldRecoveryPasses<Validated> {
    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                r: &SbFieldRecoveryPasses<Unvalidated>) {
        while out.nr_tabstops() < 2 {
            out.tabstop_push(32);
        }

        write!(out, "Pass\tLast run\tLast runtime\n");
        for (stable, e) in r.start().iter().enumerate().filter(|(_, e)| e.last_run.get() != 0) {
            prt!(out, "{}\t{}\t{}{}\n", RecoveryPassStable(stable as u32), DateTime(e.last_run.get() as i64),
                 Nsecs(u64::from(e.last_runtime.get()) * NSEC_PER_SEC),
                 if e.no_ratelimit() { " (no ratelimit)" } else { "" });
        }
    }
}

type Section = SbFieldRecoveryPasses<Validated>;

const SELF_HEAL_RATELIMIT: u32 = 100;

fn entry(sb: &Sb, pass: Pass) -> Option<RecoveryPassEntry> {
    sb.field::<Section>()?.start().get(pass.stable().0 as usize).copied()
}

fn entry_mut<'a>(fs: &Fs, sb: &'a mut SbLockGuard<'_>, pass: Pass) -> Option<&'a mut RecoveryPassEntry> {
    let stable = pass.stable().0 as usize;
    let bytes = size_of::<Head<Section>>() + (stable + 1) * size_of::<RecoveryPassEntry>();
    if fs.sb_resize(sb).field_get_minsize::<Section>((bytes / size_of::<u64>()) as u32).is_none() {
        fs.log().err(message!("error creating recovery_passes sb section"));
        return None;
    }
    Some(&mut sb.field_mut::<Section>().expect("recovery_passes: just made").start_mut()[stable])
}

pub fn entry_ratelimited(e: &RecoveryPassEntry, runtime_fraction: u32) -> bool {
    let now = UNIX_EPOCH.elapsed().as_secs();
    !e.no_ratelimit() &&
        u64::from(e.last_runtime.get()) * u64::from(runtime_fraction) > now.wrapping_sub(e.last_run.get())
}

fn want_ratelimit_locked(sb: &Sb, pass: Pass, runtime_fraction: u32) -> bool {
    entry(sb, pass).is_some_and(|e| entry_ratelimited(&e, runtime_fraction))
}

pub fn want_ratelimit(fs: &Fs, pass: Pass, runtime_fraction: u32) -> bool {
    want_ratelimit_locked(fs.sb_lock().sb(), pass, runtime_fraction)
}

pub fn set_no_ratelimit(fs: &Fs, pass: Pass) {
    let mut sb = fs.sb_lock();
    if let Some(e) = entry_mut(fs, &mut sb, pass).filter(|e| !e.no_ratelimit()) {
        e.set_no_ratelimit(true);
        fs.write_super(&mut sb);
    }
}

fn pass_complete(fs: &Fs, pass: Pass, start_time: Instant<CoarseRealtime>) {
    let mut sb = fs.sb_lock();
    let ext = sb.field_mut::<SbFieldExt<Validated>>().expect("an ext section");
    ext.recovery_passes_required -= pass.stable();
    if fs.recovery.runner.current_passes.get().is_empty() {
        ext.errors_silent = SbErrorIds::empty();
    }

    if let Some(e) = entry_mut(fs, &mut sb, pass) {
        let end_time = Instant::now();
        e.last_run = Le64::new((end_time - Instant::UNIX_EPOCH).as_secs());
        e.last_runtime = Le32::new((end_time - start_time).as_secs() as u32);
        e.set_no_ratelimit(false);
    }
    fs.write_super(&mut sb);
}

pub fn btree_is_clean(fs: &Fs, btree: Btree) -> bool {
    fs.sb.btrees_clean.get().has(btree)
}

pub fn set_btree_clean(fs: &Fs, btree: Btree) {
    set_btree_clean_to(fs, btree, true)
}

pub fn clear_btree_clean(fs: &Fs, btree: Btree) {
    set_btree_clean_to(fs, btree, false)
}

fn set_btree_clean_to(fs: &Fs, btree: Btree, clean: bool) {
    if btree_is_clean(fs, btree) == clean {
        return;
    }
    let mut w = fs.sb_write();
    if btree_is_clean(fs, btree) == clean {
        return;
    }

    let to = |s: Btrees| if clean { s | btree } else { s - btree };
    let ext = &mut w.ext_mut().btrees_clean;
    *ext = to(*ext);
    let cpu = &w.published().btrees_clean;
    cpu.set(to(cpu.get()));
    w.dirty();
}

type Recovery<'a> = ExclusiveGuard<'a, SpinLockIrq, Runner, RecoveryWords>;

fn lock(fs: &Fs) -> Recovery<'_> {
    fs.recovery.runner.lock()
}

pub fn will_run(fs: &Fs, pass: Pass) -> bool {
    fs.flags.get(FsFlag::in_recovery) && fs.recovery.runner.current_passes.get().has(pass)
}

pub fn cancelled(fs: &Fs) -> Result<(), BchError> {
    if fs.flags.get(FsFlag::going_ro) {
        return fs.throw(Errcode::erofs_recovery_cancelled);
    }
    if fs.flags.get(FsFlag::recovery_cancelled) {
        return fs.throw(Errcode::recovery_cancelled);
    }
    Ok(())
}

pub fn assert_run_lock_held(fs: &Fs) {
    fs.recovery.run_lock.assert_held()
}

pub fn run_lock(fs: &Fs) -> ExclusiveGuard<'_, Mutex> {
    fs.recovery.run_lock.lock()
}

pub(crate) fn set_pass_done(fs: &Fs, pass: Pass) {
    lock(fs).published().pass_done.set(pass);
}

fn pass_dependents(pass: Pass) -> RecoveryPasses {
    let mut passes = RecoveryPasses::of(pass);
    loop {
        let more: RecoveryPasses = Pass::ALL.iter().copied()
            .filter(|&p| !passes.has(p) && p.depends().intersects(passes))
            .collect();
        if more.is_empty() {
            return passes;
        }
        passes |= more;
    }
}

fn should_defer(pass: Pass, passes: RecoveryPasses) -> bool {
    passes_match(PassFlags::ONLINE).contains((passes & pass_dependents(pass)) | pass)
}

fn may_run_now(fs: &Fs, pass: Pass) -> bool {
    !fs.flags.get(FsFlag::started) || pass.when().intersects(PassFlags::ONLINE)
}

fn needs_rewind(fs: &Fs, r: &Recovery<'_>, pass: Pass) -> bool {
    fs.flags.get(FsFlag::running_recovery_passes) &&
        fs.recovery.runner.current_pass.get() > pass &&
        !r.passes_attempted.has(pass)
}

fn is_persistent(pass: Pass) -> bool {
    pass != Pass::scan_for_btree_nodes
}

fn needs_set(fs: &Fs, r: &Recovery<'_>, pass: Pass, flags: &mut Flags, sb: Option<&Sb>) -> bool {
    if flags.contains(Flags::skip_if_complete) &&
       fs.recovery.runner.passes_complete.get().has(pass) {
        return false;
    }

    if flags.contains(Flags::ratelimit) &&
       !want_ratelimit_locked(sb.expect("sb_lock, to ratelimit"), pass, SELF_HEAL_RATELIMIT) {
        *flags -= Flags::ratelimit;
    }

    let in_recovery = fs.flags.get(FsFlag::in_recovery);
    let already_running = if !in_recovery || is_persistent(pass) {
        fs.sb.recovery_passes_required.get()
    } else {
        fs.recovery.runner.current_passes.get()
    };

    if !already_running.has(pass) {
        return true;
    }

    if !flags.contains(Flags::ratelimit) && r.passes_ratelimiting.has(pass) {
        return true;
    }

    needs_rewind(fs, r, pass)
}

pub(crate) fn run_explicit_sb(fs: &Fs, out: &mut Printbuf, pass: Pass, mut flags: Flags, w: Option<&mut SbWrite<'_>>)
    -> Result<(), BchError>
{
    debug_assert_eq!(w.is_none(), flags.contains(Flags::ephemeral));

    let opts = fs.opts();
    if opts.norecovery.get() ||
       opts.recovery_passes_exclude.get().has(pass) {
        return Ok(());
    }

    out.make_room(1024);
    let mut r = lock(fs);
    let rec = &fs.recovery.runner;

    if !needs_set(fs, &r, pass, &mut flags, w.as_ref().map(|w| w.sb())) {
        return Ok(());
    }

    out.set_suppressed(false);

    let running = fs.flags.get(FsFlag::running_recovery_passes);
    let ratelimit = flags.contains(Flags::ratelimit);

    if flags.contains(Flags::ephemeral) || !is_persistent(pass) {
        *r.published().scheduled_passes_ephemeral.place() |= pass;
    } else {
        let w = w.expect("not ephemeral: an sb_write");
        let ext = w.field_mut::<SbFieldExt<Validated>>().expect("an ext section");
        let new = !ext.recovery_passes_required.has(pass.stable());
        ext.recovery_passes_required |= pass.stable();
        w.record(new);
    }

    if opts.recovery_passes_skip_scheduled.get() {
        return Ok(());
    }

    if pass < Pass::set_may_go_rw &&
       fs.flags.get(FsFlag::may_go_rw) {
        write!(out, "need recovery pass {} ({}), but already rw\n", pass.name(), pass as u32);
        return fs.throw(Errcode::cannot_rewind_recovery);
    }

    r.passes_ratelimiting.set(pass, ratelimit);

    let rewind = needs_rewind(fs, &r, pass);

    let run_now = may_run_now(fs, pass) &&
        (rewind ||
         (!should_defer(pass, rec.current_passes.get()) && !r.passes_attempted.has(pass)));

    if running && !ratelimit && run_now && !(rewind && flags.contains(Flags::ephemeral)) {
        write!(out, "running recovery pass {} ({}), currently at {} ({}){}\n",
               pass.name(), pass as u32, rec.current_pass.get().name(), rec.current_pass.get() as u32,
               if rewind { " - rewinding" } else { "" });

        *r.published().current_passes.place() |= pass;

        if rewind {
            let rewound_to = if r.rewound_to != NONE { r.rewound_to.min(pass) } else { pass };
            let current = rec.current_pass.get();
            let changed = rewound_to != r.rewound_to;
            r.rewound_to = rewound_to;
            drop(r);
            if changed {
                fs.log().info(message!("recovery: rewinding to {} ({}), currently running {} ({})",
                                       pass.name(), pass as u32, current.name(), current as u32));
            }
            return fs.throw(Errcode::restart_recovery);
        }
    } else {
        write!(out, "scheduling recovery pass {} ({}){}\n", pass.name(), pass as u32,
               if ratelimit { " - ratelimiting" } else { "" });

        if !ratelimit && pass.when().intersects(PassFlags::ONLINE) {
            run_async(fs);
        }
    }

    Ok(())
}

pub fn run_explicit(fs: &Fs, out: &mut Printbuf, pass: Pass, mut flags: Flags) -> Result<(), BchError> {
    if !flags.contains(Flags::ratelimit) &&
       !needs_set(fs, &lock(fs), pass, &mut flags, None) {
        return Ok(());
    }

    if flags.contains(Flags::ephemeral) {
        return run_explicit_sb(fs, out, pass, flags, None);
    }

    run_explicit_sb(fs, out, pass, flags, Some(&mut fs.sb_write()))
}

pub fn require(fs: &Fs, out: &mut Printbuf, pass: Pass) -> Result<(), BchError> {
    if fs.flags.get(FsFlag::running_recovery_passes) &&
       fs.recovery.runner.passes_complete.get().has(pass) {
        return Ok(());
    }

    let mut w = fs.sb_write();

    if want_ratelimit_locked(w.sb(), pass, SELF_HEAL_RATELIMIT) {
        return Ok(());
    }

    run_explicit_sb(fs, out, pass, Flags::empty(), Some(&mut w))?;
    fs.throw(Errcode::recovery_pass_will_run)
}

const FAILING_RATELIMIT: u32 = 20;

fn failing_pass_backoff(r: &Runner, pass: Pass) -> u32 {
    match r.passes_failing_nr[pass] {
        nr @ 0..5 => (1 << nr).min(FAILING_RATELIMIT),
        _ => FAILING_RATELIMIT,
    }
}

fn run_pass(fs: &Fs, pass: Pass) -> Result<(), BchError> {
    let silent = pass.when().intersects(PassFlags::SILENT);
    if !silent {
        fs.log().info_start(message!("{}...", pass.name()));
    }

    let start_time = Instant::<CoarseRealtime>::now();
    let ret = RUN[pass as usize](fs);

    if let Err(e) = &ret {
        let rewound_to = lock(fs).rewound_to;

        if e.matches(Errcode::restart_recovery) && rewound_to != NONE {
            if silent {
                fs.log().info(message!("{}: rewinding to {}", pass.name(), rewound_to.name()));
            } else {
                fs.log().cont(message!(" rewinding to {}", rewound_to.name()));
            }
        } else {
            let end_time = Instant::now();
            let runtime = (end_time - start_time).as_secs();

            let mut r = lock(fs);
            r.passes_failing |= pass;
            r.passes_failing_nr[pass] = r.passes_failing_nr[pass].saturating_add(1);
            let (nr, backoff) = (r.passes_failing_nr[pass], failing_pass_backoff(&r, pass));
            r.passes_failing_ratelimit[pass] = RecoveryPassEntry {
                last_run:     Le64::new((end_time - Instant::UNIX_EPOCH).as_secs()),
                last_runtime: Le32::new(runtime as u32),
                ..Default::default()
            };
            drop(r);

            fs.log().err(message!("{}(): error {} - failure {}, not retried automatically for {}s",
                                  pass.name(), e, nr, runtime * u64::from(backoff)));
        }
        return ret;
    }

    if !silent {
        fs.log().cont(message!(" done ({} seconds)", start_time.elapsed().as_secs()));
    }

    let mut r = lock(fs);
    r.passes_failing = RecoveryPasses::empty();
    r.passes_failing_nr[pass] = 0;
    drop(r);

    if !fs.flags.get(FsFlag::error) {
        pass_complete(fs, pass, start_time);
    }
    Ok(())
}

pub fn run_passes(fs: &Fs, mut passes: RecoveryPasses, failfast: bool) -> Result<(), BchError> {
    fs.flags.set(FsFlag::running_recovery_passes, true);

    let rec = &fs.recovery.runner;
    let mut r = lock(fs);

    if fs.feature(SbFeature::no_alloc_info) {
        passes -= passes_match(PassFlags::ALLOC);
    }

    if !fs.flags.get(FsFlag::in_fsck) {
        for p in r.passes_failing {
            if entry_ratelimited(&r.passes_failing_ratelimit[p], failing_pass_backoff(&r, p)) {
                passes -= p;
            }
        }
    }

    r.published().current_passes.set(passes);
    r.passes_attempted = RecoveryPasses::empty();

    let mut scheduled = passes;
    let mut ret = Ok(());
    let mut prev = NONE;

    while let Some(pass) = rec.current_passes.get().into_iter().next() {
        scheduled |= rec.current_passes.get();

        let (runner, w) = r.parts();
        w.current_pass.set(pass);
        runner.pass_start_time = Instant::now();
        *w.current_passes.place() -= pass;
        *w.scheduled_passes_ephemeral.place() -= pass;
        runner.passes_attempted |= pass;

        drop(r);
        let ret2 = run_pass(fs, pass).and_then(|()| fs.journal_flush());
        r = lock(fs);

        if r.rewound_to != NONE {
            r.rewound_from = r.rewound_from.max(pass);
            let (runner, w) = r.parts();
            *w.current_passes.place() |= scheduled & passes_from(runner.rewound_to);
            runner.rewound_to = NONE;
        } else if ret2.is_ok() {
            let w = r.published();
            w.pass_done.set(w.pass_done.get().max(pass));
            *w.passes_complete.place() |= pass;
        } else {
            ret = ret2;
        }

        if ret.is_err() && failfast {
            break;
        }

        if prev <= Pass::resume_logged_ops_early && pass > Pass::resume_logged_ops_early {
            fs.reconcile_wakeup();
        }

        prev = pass;
    }

    r.published().current_pass.set(NONE);
    drop(r);

    fs.flags.set(FsFlag::running_recovery_passes, false);
    ret
}

pub(crate) fn async_runner(recovery: &FsRecovery) {
    let fs = recovery.container();
    let Some(_run) = recovery.run_lock.try_lock() else { return };

    let required = {
        let _sb = fs.sb_lock();
        fs.sb.recovery_passes_required.get()
    };

    let ratelimiting = lock(fs).passes_ratelimiting;
    let passes = ((required | recovery.runner.scheduled_passes_ephemeral.get()) - ratelimiting) & passes_match(PassFlags::ONLINE);
    fs.flags.set(FsFlag::recovery_cancelled, false);
    let _ = run_passes(fs, passes, false);
}

pub fn run_async(fs: &Fs) {
    if fs.opts().nochanges.get() {
        return;
    }

    fs.recovery.work.queue(Queue::system_long());
}

#[inline(never)]
fn note_deferred(fs: &Fs, defer: RecoveryPasses) {
    let mut msg = fs.log().msg().notice();
    prt!(msg, "Running the following recovery passes in the background:\n{}", defer);
}

pub fn run_passes_startup(fs: &Fs, from: Pass) -> Result<(), BchError> {
    *fs.opts_writer(&mut fs.sb_lock()).recovery_passes_exclude.place() -= RecoveryPasses::set_may_go_rw;
    let opts = fs.opts();
    let (explicit, excluded) = (opts.recovery_passes.get(),
                                opts.recovery_passes_exclude.get());

    lock(fs).published().scheduled_passes_ephemeral.set(explicit);

    let none = RecoveryPasses::empty();
    let mut passes = passes_match(PassFlags::ALWAYS)
        | if !fs.sb.clean.get() { passes_match(PassFlags::UNCLEAN) } else { none }
        | if opts.fsck.get() { fsck_passes() } else { none }
        | explicit
        | if !opts.recovery_passes_skip_scheduled.get() { fs.sb.recovery_passes_required.get() } else { none };

    let last = opts.recovery_pass_last.get();
    if last != Pass::recovery_pass_empty {
        if let Some(after) = Pass::try_from_bits(last.into_bits() + 1) {
            passes -= passes_from(after);
        }
    }

    passes -= excluded;

    passes &= passes_from(from);

    let mut defer = RecoveryPasses::empty();
    if !opts.fsck.get() && !cfg!(CONFIG_BCACHEFS_DEBUG) {
        for p in passes - explicit {
            if !p.when().intersects(PassFlags::NODEFER) && should_defer(p, passes) {
                defer |= p;
                passes -= p;
            }
        }
    }

    {
        let _run = run_lock(fs);
        run_passes(fs, passes, true)?;
    }

    fs.flags.set(FsFlag::in_recovery, false);

    if !defer.is_empty() {
        note_deferred(fs, defer);
        *lock(fs).published().scheduled_passes_ephemeral.place() |= defer;
    }

    if !fs.recovery.runner.scheduled_passes_ephemeral.get().is_empty() {
        run_async(fs);
    }

    Ok(())
}

#[cold]
pub fn status_to_text(fs: &Fs, out: &mut Printbuf) {
    let r = &fs.recovery;
    let (failing, start_time, rewound_from) = {
        let runner = lock(fs);
        (runner.passes_failing, runner.pass_start_time, runner.rewound_from)
    };
    let line = |out: &mut Printbuf, what: &str, passes: RecoveryPasses| prt!(out, "{what}:\t{}\n", passes);

    out.tabstop_push(32);
    line(out, "Scheduled (superblock)", fs.sb.recovery_passes_required.get());
    line(out, "Scheduled (ephemeral)", r.runner.scheduled_passes_ephemeral.get());

    line(out, "Completed", r.runner.passes_complete.get());
    line(out, "Failing", failing);

    let current = r.runner.current_pass.get();
    if current != NONE {
        write!(out, "Currently running:\t{} ({})\n", current.name(), current as u32);

        prt!(out, "Elapsed:\t{}\n", start_time.elapsed());

        if r.progress.has_total() {
            write!(out, "Progress:\t");
            prt!(out, "{}", r.progress);
            out.newline();
        }

        line(out, "Next", r.runner.current_passes.get());

        if fs.flags.get(FsFlag::in_recovery) && rewound_from != NONE {
            write!(out, "Rewound from:\t{} ({})\n", rewound_from.name(), rewound_from as u32);
        }
    }
}

pub fn go_rw_in_recovery(fs: &Fs) -> bool {
    fs.flags.get(FsFlag::may_upgrade_downgrade) &&
        (fs.journal_keys_get().is_some_and(|jk| !jk.value().keys().is_empty()) ||
         !fs.opts().read_only.get() ||
         !fs.sb.clean.get() ||
         !fs.opts().recovery_passes.get().is_empty() ||
         !fs.sb.recovery_passes_required.get().is_empty() ||
         !fs.recovery.runner.scheduled_passes_ephemeral.get().is_empty() ||
         (fs.opts().fsck.get() && !fs.feature(SbFeature::no_alloc_info)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids() {
        for &p in Pass::ALL {
            assert_eq!(p.stable().pass(), Some(p));
        }
        assert_eq!(RecoveryPassStable(STABLE_NR as u32).pass(), None);

        assert_eq!(RecoveryPasses::all().stable().passes(), RecoveryPasses::all());

        let pass = Pass::check_topology;
        assert_eq!((pass.stable().0, pass.name()), (4, "check_topology"));
    }
}
