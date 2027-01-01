// SPDX-License-Identifier: GPL-2.0

//! Changing an option on a running filesystem: OptChange, the option change
//! lock held, and the hooks either side of the change - before, what it
//! needs, and whether it may be: the reconcile scans of what it changes the
//! io options of registered, feature bits, a device's state; after, what it
//! starts. The pre-set hooks run at mount too, for every option, with no
//! change to register: opts_hooks_pre_set().

use crate::alloc::disk_groups_format::{SbFieldDiskGroups, TargetEncoded};
use crate::bcachefs_ioctl::ForceIf;
use crate::data::{compress, reconcile::check::rotational_changed};
use crate::errcode::{BchError, Errcode};
use crate::format::{MemberState, SbFeature, VersionUpgradeOpt};
use crate::fs::{Dev, Fs, FsFlag, StateLockWrite};
use crate::locking::{ExclusiveGuard, Mutex};
use crate::opts::{opt, OPTS, Opt, OptShowFlags, OptValue};
use crate::sb::io::SbFieldOps;
use crate::util::vstructs::Validated;
use crate::util::Printbuf;

impl Fs {
    /// Before setting @v's option to it, for device @ca or the filesystem,
    /// without an OptChange - offline: as OptChange::pre_set().
    pub fn opt_hook_pre_set(&self, ca: Option<&Dev>, v: OptValue) -> Result<(), BchError> {
        opt_hook_pre_set(self, None, ca, 0, v, true)
    }
}

/// The reconcile scans an option change needs, registered before it and
/// done after: those of what it changes the io options of. @v None: an
/// inode's, unset - inherited.
fn opt_hook_io(fs: &Fs, ca: Option<&Dev>, inum: u64, opt: &dyn Opt, v: Option<OptValue>, post: bool)
    -> Result<(), BchError>
{
    use crate::data::reconcile::work::ReconcileScan as S;
    let id = opt.index();

    if !fs.flags.get(FsFlag::started) {
        return Ok(());
    }

    let bracket = |s: S| if post { fs.opt_change_scan_post(s) } else { fs.opt_change_scan_pre(s) };
    let dev = || u32::from(ca.expect("a device option").dev_idx);

    match id {
        // Reconcile sees foreground_target only through the targets that
        // default to it: an extent's background_target (fixups()), and the
        // metadata's, without a metadata_target (get_fs()). With a filesystem
        // wide background_target, no extent's reconcile state depends on it,
        // and a filesystem scan would walk every extent for nothing
        opt::foreground_target::INDEX if inum == 0 && fs.opts.background_target.get() != TargetEncoded::NONE => {
            if fs.opts.metadata_target.get() == TargetEncoded::NONE {
                bracket(S::Metadata)?;
            }
        }
        opt::foreground_target::INDEX |
        opt::background_target::INDEX |
        opt::promote_target::INDEX |
        opt::compression::INDEX |
        opt::background_compression::INDEX |
        opt::data_checksum::INDEX |
        opt::data_replicas::INDEX |
        opt::erasure_code::INDEX |
        opt::nocow::INDEX => bracket(if inum == 0 {
            S::Fs
        } else {
            S::Inum(inum)
        })?,
        opt::metadata_target::INDEX |
        opt::metadata_checksum::INDEX |
        opt::metadata_replicas::INDEX => bracket(S::Metadata)?,
        opt::durability::INDEX => {
            if let (false, Some(OptValue::durability(d))) = (post, v) &&
               d > ca.expect("a device option").mi.durability() {
                fs.request_scan(S::Pending, false)?;
            }
            bracket(S::Device(dev()))?;
        }
        // The cap is in stripe.can_widen: existing stripes converge to it
        opt::ec_max_data_blocks::INDEX => bracket(S::Stripes)?,
        opt::label::INDEX | opt::failure_domain::INDEX => {
            // The in-memory label tree before the scan wakes: reconcile reads
            // the groups' devs masks. An error (ENOMEM) leaves it stale until
            // the next superblock swap
            if post {
                let _ = fs.log().err_fn(SbFieldDiskGroups::<Validated>::to_cpu(fs, &mut fs.sb_lock()));
            }

            // Only the label is in targets: a failure domain only spreads
            // future allocations
            if id == opt::label::INDEX {
                bracket(S::Pending)?;
                // Data on the device may now be outside its target
                bracket(S::Device(dev()))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Before setting @v's option to it - for device @ca, or inode @inum, or with
/// neither (0) the filesystem: what it needs, and whether it may be; with
/// @change, the scans it needs registered.
fn opt_hook_pre_set(fs: &Fs, state: Option<&StateLockWrite<'_>>, ca: Option<&Dev>, inum: u64, v: OptValue,
                    change: bool) -> Result<(), BchError>
{
    match v {
        OptValue::state(new_state) => {
            if let Some(ca) = ca {
                return match state {
                    Some(state) => state.dev_set_state_unless_removing(ca, new_state, ForceIf::DEGRADED, None),
                    None        => fs.dev_set_state(ca, new_state, ForceIf::DEGRADED, None),
                };
            }
        }
        OptValue::compression(c) | OptValue::background_compression(c) => {
            compress::check_set_has_compressed_data(fs, c.type_())?;
        }
        OptValue::erasure_code(true) => fs.check_set_feature(SbFeature::ec),
        OptValue::rotational(rotational) => {
            // Offline: there's no post hook, and nothing to race with
            if let Some(ca) = ca {
                if change && rotational != ca.mi.rotational() && !fs.flags.get(FsFlag::started) {
                    rotational_changed(fs, ca);
                }
            }
        }
        OptValue::casefold_disabled(true) if fs.feature(SbFeature::casefolding) => {
            fs.log().err(crate::message!(
                "cannot mount with casefolding disabled: casefolding already in use"));
            return fs.throw(Errcode::casefolding_in_use);
        }
        _ => {}
    }

    if change {
        opt_hook_io(fs, ca, inum, v.opt(), Some(v), false)?;
    }
    Ok(())
}

/// Each option's pre-set hook, for c->opts as they are: at mount.
pub(crate) fn opts_hooks_pre_set(fs: &Fs) -> Result<(), BchError> {
    for &opt in &OPTS {
        opt_hook_pre_set(fs, None, None, 0, fs.opts.get(opt), false)?;
    }
    Ok(())
}

/// After setting @opt to @v, as opt_hook_pre_set(): logged, and what the
/// change starts. @v None: an inode's, unset - inherited.
fn opt_hook_post_set(fs: &Fs, state: Option<&StateLockWrite<'_>>, ca: Option<&Dev>, inum: u64, opt: &dyn Opt,
                     v: Option<OptValue>) {
    let id = opt.index();
    if fs.flags.get(FsFlag::started) {
        let mut buf = Printbuf::new();
        write!(buf, "opt change: {}=", opt.name());
        match v {
            Some(v) => v.to_text(&mut buf, Some(fs), None, OptShowFlags::empty()),
            None    => write!(buf, "(inherited)"),
        }
        if let Some(ca) = ca {
            write!(buf, " dev {}", ca.dev_idx);
        }
        if inum != 0 {
            write!(buf, " inum {inum}");
        }
        // Into the journal - or, while it's stopped (read-only), into the
        // entries it starts with
        let _ = fs.fs_log_msg(&buf);
    }

    let _ = opt_hook_io(fs, ca, inum, opt, v, true);

    match id {
        opt::reconcile_enabled::INDEX | opt::read_only::INDEX => fs.reconcile_wakeup(),
        opt::copygc_enabled::INDEX => fs.copygc_wakeup(),
        opt::gc_reserve_percent::INDEX | opt::gc_reserve_bytes::INDEX => match state {
            Some(state) => state.recalc_capacity(),
            None        => fs.state_lock_read().recalc_capacity(),
        },
        opt::discard::INDEX => {
            if ca.is_none() {
                let mut sb = fs.sb_lock();
                for ca in fs.members() {
                    sb.fs_member_mut(ca.dev_idx.into()).set_discard(fs.opts.discard());
                }
                fs.write_super(&mut sb);
            }
        }
        opt::durability::INDEX => {
            if let Some(ca) = ca {
                let set_rw = || {
                    let rw = fs.flags.get(FsFlag::rw) && ca.is_online() && ca.mi.state() == MemberState::rw;
                    if rw {
                        fs.dev_allocator_set_rw(ca.dev_idx.into(), true);
                    }
                    rw
                };
                match state {
                    Some(state) => if set_rw() { state.recalc_capacity() },
                    None => {
                        let state = fs.state_lock_read();
                        if set_rw() { state.recalc_capacity() }
                    }
                }
            }
        }
        // XXX: in the future we'll likely want to do compatible upgrades at
        // runtime as well, but right now there's nothing that does that
        opt::version_upgrade::INDEX => {
            if v == Some(OptValue::version_upgrade(VersionUpgradeOpt::incompatible)) {
                fs.upgrade_incompat();
            }
        }
        // Online: the new value has to be live before the pass runs
        opt::rotational::INDEX => {
            if let Some(ca) = ca {
                if fs.flags.get(FsFlag::started) {
                    rotational_changed(fs, ca);
                }
            }
        }
        opt::btree_cache_shrinker_seeks::INDEX => {
            if let Some(OptValue::btree_cache_shrinker_seeks(seeks)) = v {
                fs.btree.cache.set_shrinker_seeks(seeks as _);
            }
        }
        _ => {}
    }
}

/// An option change in progress: the option change lock held, and the scans
/// its pre-set hooks request registered as in flight - the reconcile thread
/// doesn't start them (data/reconcile/scan.rs). Both are released on drop,
/// the registrations first - drop()'s, then the guard's.
///
/// c->opt_change_cookie is odd while it's held: io options read under an
/// even one are as the options are.
///
/// A device or filesystem option's hooks may need state_lock, and going
/// read-only holds it while it waits for write refs: whoever holds a write ref
/// across the change takes state_lock first, and makes the change with_state()
/// - the hooks use that, and don't take it again.
pub struct OptChange<'f> {
    fs:    &'f Fs,
    state: Option<&'f StateLockWrite<'f>>,
    _lock: ExclusiveGuard<'f, Mutex>,
}

impl<'f> OptChange<'f> {
    pub fn new(fs: &'f Fs) -> Self {
        Self::make(fs, None)
    }

    pub fn with_state(state: &'f StateLockWrite<'f>) -> Self {
        Self::make(state.fs(), Some(state))
    }

    fn make(fs: &'f Fs, state: Option<&'f StateLockWrite<'f>>) -> Self {
        let _lock = fs.opt_change_lock.lock();
        let cookie = fs.opt_change_cookie.get();
        assert!(cookie & 1 == 0);
        // the lock makes us its one writer
        fs.opt_change_cookie.set(cookie + 1);
        OptChange { fs, state, _lock }
    }

    /// Before setting @v's option to it - for device @ca, or inode @inum, or
    /// with neither (0) the filesystem: records what the change needs, and
    /// fails if it may not.
    pub fn pre_set(&mut self, ca: Option<&Dev>, inum: u64, v: OptValue) -> Result<(), BchError> {
        opt_hook_pre_set(self.fs, self.state, ca, inum, v, true)
    }

    /// After setting @opt to @v - None: an inode's, unset.
    pub fn post_set(&self, ca: Option<&Dev>, inum: u64, opt: &dyn Opt, v: Option<OptValue>) {
        opt_hook_post_set(self.fs, self.state, ca, inum, opt, v)
    }

    /// Set @v's option to it - in the superblock if it's a field of it, @ca's
    /// member for a device option - and for a filesystem option in c->opts,
    /// no longer as mount set it; both under one sb_lock. Whether it changed.
    pub fn set(&self, ca: Option<&Dev>, v: OptValue) -> Result<bool, BchError> {
        let fs = self.fs;
        let opt = v.opt();
        let mut sb = fs.sb_lock();

        assert!(opt.in_sb() || ca.is_none(), "device option {} isn't a superblock option: not supported", opt.name());

        // What's in use may be from mount, not the superblock
        let mut changed = ca.is_none() && fs.opts().get(opt) != v;

        if opt.in_sb() && v.to_sb(&mut sb, ca.map(|ca| ca.dev_idx.into()))? {
            fs.write_super(&mut sb);
            changed = true;
        }

        if changed && ca.is_none() {
            fs.opts_writer(&mut sb).set_value(v);
            fs.mount_opts.set_aliased(opt.index(), false);
        }
        Ok(changed)
    }
}

impl Drop for OptChange<'_> {
    fn drop(&mut self) {
        self.fs.opt_change_scans_done();
        let cookie = self.fs.opt_change_cookie.get();
        assert!(cookie & 1 != 0);
        self.fs.opt_change_cookie.set(cookie + 1);
    }
}
