// SPDX-License-Identifier: GPL-2.0

//! Disk groups: a tree of device labels, named by dotted paths ("ssd.fast")
//! in targets and options. c->disk_groups, the in-memory table, is rebuilt
//! from the superblock section under sb_lock and read under RCU.
//!
//! A group's parent is its index + 1, 0 for a root. Deleted groups stay in
//! place, so indices are stable.

/* DOC_LATEX(failure-domains)
 * A \emph{failure domain} is a set of devices expected to fail together: a
 * shared controller, host, or rack. Spreading a filesystem's replicas across
 * failure domains is what lets it survive one failing --- losing a whole
 * domain then costs at most one replica of any extent.
 *
 * Each device may be given a failure domain: a free-form string, set with the
 * \texttt{failure\_domain} device option at format time, at device add time,
 * or at runtime. Two devices are in the same failure domain when their strings
 * are equal; a device with no failure domain set is a domain of its own.
 *
 * This is a flat, intrinsic device property with no relationship to the disk
 * label tree used for \hyperref[sec:io-path-options]{targeting}: a device's
 * label positions it for target options, its failure domain describes physical
 * fault isolation, and the two need not agree --- devices labeled by
 * performance class (\texttt{ssd}, \texttt{hdd}) may sit in racks that cut
 * across those classes.
 *
 * \subsubsection{Spreading replicas}
 *
 * When allocating, candidate devices are sorted by how many replicas of the
 * current write already sit in each device's failure domain, so each replica
 * goes to the least occupied domain, ties broken by the usual free space round
 * robin. The journal spreads its replicas the same way.
 *
 * For replicated data this is a preference, not a requirement: if every
 * remaining domain already holds a replica --- too few domains for the
 * replication level, or the empty ones are full --- replicas double up rather
 * than failing the allocation. Data sharing a domain with another of its
 * replicas is still intact; it just isn't protected against that domain's loss.
 *
 * \subsubsection{Erasure coding}
 *
 * For erasure coding, distinct failure domains are a hard requirement rather
 * than a preference: a stripe survives losing a domain only if no more than
 * \texttt{nr\_redundant} of its blocks are in it, and a stripe that loses too
 * many blocks cannot be reconstructed --- landing poorly is not merely
 * unprotected, as for replicated data, but unrecoverable. So stripe block
 * allocation excludes devices sharing an already-placed block's domain, and
 * stripe width is capped at the number of failure domains with allocatable
 * devices: if a domain becomes unavailable, new stripes are allocated narrower
 * rather than doubling up.
 *
 * \subsubsection{Checking failure domains}
 *
 * \texttt{bcachefs fs failure-domains} shows the failure domains and what
 * losing each would cost, computed from the replicas accounting: for each
 * domain, the data that would be lost if it failed --- too few copies or stripe
 * blocks left to reconstruct --- and the data that would survive degraded.
 * Nonzero lost data means failure domain separation is being violated. With no
 * failure domains configured each device is its own domain, so this becomes the
 * per device view.
 *
 * Existing data is not rewritten when failure domains change: the report shows
 * what a future rewrite pass would need to move.
 */

use crate::alloc::disk_groups_format::{DiskGroupEntry, DiskGroupFlags, DiskLabel, LABEL_SIZE,
    SbFieldDiskGroups, TargetEncoded};
use crate::btree::bkey::ValidateFlags;
use crate::errcode::{BchError, Errcode};
use crate::data_structures::array_vec::ArrayVec;
use crate::format::{DataType, Sb, BKEY_PTRS_MAX};
use crate::fs::{Fs, SbLockGuard};
#[cfg(not(CONFIG_BCACHEFS_NO_LATENCY_ACCT))]
use crate::init::dev::CONGESTED_MAX;
use crate::init::dev::{DiskSb, DevsMask};
use crate::locking::Guard as _;
use crate::opts::{parsed, Bounds, Opt, OptShowFlags, OptValueType};
use crate::sb::io::{sb_field_u64s, SbFieldOps, SbResize, SbState};
use crate::sb::members;
use crate::sb::members_format::{self, MEMBER_INVALID};
use crate::types::IntRepr;
use crate::util::rcu::{read_lock, RcuArray, ReadGuard};
use crate::util::vstructs::{Unvalidated, Validated};
use crate::util::Printbuf;
use crate::{prt, sb_err_on};
use cstruct_macros::TypeInfo;

/* a target is 0 for none, then a device's index, then a disk group's */
pub const TARGET_DEV_START: u32 = 1;
pub const TARGET_GROUP_START: u32 = 256 + TARGET_DEV_START;

/// A group in c->disk_groups: its superblock entry's, and the devices in it
/// or in a group under it.
#[derive(Clone, Copy, Default, TypeInfo, zerocopy_derive::FromZeros)]
pub struct DiskGroup {
    pub deleted: bool,
    pub parent: u16,
    pub label: [u8; LABEL_SIZE as usize],
    pub devs: DevsMask,
}

/// c->disk_groups, published under RCU.
pub type DiskGroups = RcuArray<DiskGroup>;

// ── Targets ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Null,
    Dev(u32),
    Group(u32),
}

impl Target {
    pub fn decode(target: u32) -> Self {
        if target >= TARGET_GROUP_START {
            Target::Group(target - TARGET_GROUP_START)
        } else if target >= TARGET_DEV_START {
            Target::Dev(target - TARGET_DEV_START)
        } else {
            Target::Null
        }
    }
}

impl From<TargetEncoded> for Target {
    fn from(t: TargetEncoded) -> Self {
        Target::decode(t.into_bits().into())
    }
}

/// Err for one ten bits don't hold: a device past the members there can be,
/// a group past 766.
impl TryFrom<Target> for TargetEncoded {
    type Error = ();

    fn try_from(t: Target) -> Result<Self, ()> {
        let v = match t {
            Target::Null     => 0,
            Target::Dev(d) if d < members_format::MEMBERS_MAX => TARGET_DEV_START + d,
            Target::Dev(_)   => return Err(()),
            Target::Group(g) => g.checked_add(TARGET_GROUP_START).ok_or(())?,
        };
        u16::try_from(v).ok().and_then(TargetEncoded::try_from_bits).ok_or(())
    }
}

// ── Groups, and their paths ──────────────────────────────────────────────

const DISK_PATH_MAX: usize = 32;

/// NUL terminated only if shorter than the field.
fn label_bytes(label: &[u8; LABEL_SIZE as usize]) -> &[u8] {
    let len = label.iter().position(|&b| b == 0).unwrap_or(label.len());
    &label[..len]
}

/// A group in the superblock section or in c->disk_groups.
trait GroupEntry {
    fn deleted(&self) -> bool;
    /// Its parent's index plus one; 0 for a root.
    fn parent(&self) -> u32;
    fn label(&self) -> &[u8];
}

impl GroupEntry for DiskGroupEntry {
    fn deleted(&self) -> bool { self.flags0.deleted() }
    fn parent(&self)  -> u32  { self.flags0.parent() }
    fn label(&self)   -> &[u8] { label_bytes(&self.label) }
}

impl GroupEntry for DiskGroup {
    fn deleted(&self) -> bool { self.deleted }
    fn parent(&self)  -> u32  { self.parent.into() }
    fn label(&self)   -> &[u8] { label_bytes(&self.label) }
}

/// "invalid label N" if the walk up hits a missing or deleted group (N), or
/// nests too deep.
fn disk_path_to_text_in<G: GroupEntry>(out: &mut Printbuf, groups: &[G], mut v: u32) {
    let mut path = ArrayVec::<u16, DISK_PATH_MAX>::new();

    loop {
        let e = groups.get(v as usize).filter(|e| !e.deleted());
        let Some(e) = e.filter(|_| !path.is_full()) else {
            write!(out, "invalid label {v}");
            return;
        };

        path.push(v as u16);

        if e.parent() == 0 {
            break;
        }
        v = e.parent() - 1;
    }

    out.join(".", path.iter().rev(), |out, &g| out.write_bytes(groups[g as usize].label()));
}

fn sb_groups<S: SbState>(sb: &Sb<S>) -> &[DiskGroupEntry] {
    S::field::<SbFieldDiskGroups>(sb).map_or(&[], |g| &g.entries)
}

/// "ssd.fast." is "ssd.fast".
fn path_labels(name: &[u8]) -> impl Iterator<Item = &[u8]> + Clone {
    name.strip_suffix(b".").unwrap_or(name).split(|&b| b == b'.')
}

fn label_valid(name: &[u8]) -> bool {
    !name.is_empty() && name.len() <= LABEL_SIZE as usize
}

fn group_find(groups: &[DiskGroupEntry], parent: u32, name: &[u8]) -> Option<u32> {
    if !label_valid(name) {
        return None;
    }
    groups.iter()
        .position(|g| !g.deleted() && g.parent() == parent && g.label() == name)
        .map(|i| i as u32)
}

/// At least @n deleted slots, growing the section if need be: so the adds
/// after can't fail, and a path is made whole or not at all.
fn groups_reserve(sb: &mut (impl SbResize + ?Sized), n: usize) -> Result<(), BchError> {
    let groups = sb_groups(sb.sb());
    let nr = groups.len();
    let free = groups.iter().filter(|g| g.deleted()).count();
    if free >= n {
        return Ok(());
    }

    let u64s = sb_field_u64s::<SbFieldDiskGroups>(nr + n - free);
    let groups = sb.field_resize::<SbFieldDiskGroups>(u64s)
        .ok_or(BchError::from(Errcode::ENOSPC_disk_label_add))?;

    for g in &mut groups.entries[nr..] {
        g.flags0.set_deleted(true);
    }
    Ok(())
}

/// In the first deleted slot: groups_reserve() first.
fn group_add(sb: &mut (impl SbResize + ?Sized), parent: u32, name: &[u8]) -> u32 {
    let groups = sb.field_mut::<SbFieldDiskGroups>()
        .expect("disk groups section: reserved");
    let i = groups.entries.iter().position(|g| g.deleted())
        .expect("disk groups section: reserved");
    let g = &mut groups.entries[i];

    g.label = Default::default();
    g.label[..name.len()].copy_from_slice(name);
    g.flags0.set_deleted(false);
    g.flags0.set_parent(parent);
    g.flags0.set_data_allowed(DiskGroupFlags::DATA_ALLOWED_MAX);

    i as u32
}

impl DiskSb {
    pub fn disk_path_find(&self, name: &[u8]) -> Option<u32> {
        let groups = sb_groups(self.sb());
        // index + 1: path_labels() yields at least one label
        let mut v = 0;
        for l in path_labels(name) {
            v = group_find(groups, v, l)? + 1;
        }
        Some(v - 1)
    }
}

impl Fs {
    /// Takes its own rcu read lock, @out held atomic.
    pub fn disk_path_to_text(&self, out: &mut Printbuf, v: u32) {
        disk_path_to_text(out, Some(self), v);
    }

    fn group_devs<'g>(&'g self, g: u32, rcu: &'g ReadGuard) -> Option<&'g DevsMask> {
        self.disk_groups.read(rcu).get(g as usize).filter(|e| !e.deleted).map(|e| &e.devs)
    }

    /// The devices that take @data_type writes now, in @target - all of them
    /// if @target names no devices.
    pub fn target_rw_devs(&self, data_type: DataType, target: Target) -> DevsMask {
        let mut devs: DevsMask = self.allocator.rw_devs[data_type].iter_ones().collect();
        let rcu = read_lock();
        if let Some(t) = self.target_to_mask(target, &rcu) {
            devs &= t;
        }
        devs
    }

    /// How many distinct failure domains @devs spans: each set domain
    /// counted once, at its first device, and each device with no domain as
    /// its own. This caps stripe width when failure domains are a hard
    /// requirement - a stripe can't have more blocks than domains to spread
    /// them across.
    pub fn target_nr_domains(&self, devs: &DevsMask) -> u32 {
        let rcu = read_lock();
        let domain = |dev| self.dev_failure_domain(dev, &rcu);

        devs.iter_ones()
            .filter(|&i| match domain(i) {
                0 => true,
                d => !devs.iter_ones().take_while(|&j| j < i).any(|j| domain(j) == d),
            })
            .count() as u32
    }

    /// Whether to skip a promote to @target: randomly, in proportion to its
    /// devices' congestion. Never without latency accounting.
    #[allow(unused_variables)]
    pub fn target_congested(&self, target: Target) -> bool {
        #[cfg(not(CONFIG_BCACHEFS_NO_LATENCY_ACCT))]
        {
            let now = crate::os::kernel::local_clock();
            let rcu = read_lock();
            let rw: DevsMask = self.allocator.rw_devs[DataType::user].iter_ones().collect();
            let devs = self.target_to_mask(target, &rcu).unwrap_or(&rw);

            let (nr, total) = self.devs_rcu_in(devs.iter_ones(), &rcu)
                .fold((0u64, 0u64), |(nr, total), ca| (nr + 1, total + u64::from(ca.congested_read(now))));
            // no devices: not congested
            nr != 0 && crate::os::kernel::random_u64_below(nr * u64::from(CONGESTED_MAX)) < total
        }
        #[cfg(CONFIG_BCACHEFS_NO_LATENCY_ACCT)]
        false
    }

    pub fn target_to_mask<'g>(&'g self, target: Target, rcu: &'g ReadGuard) -> Option<&'g DevsMask> {
        match target {
            Target::Null     => None,
            Target::Dev(d)   => self.dev_rcu(d, rcu).map(|ca| &ca.self_mask),
            Target::Group(g) => self.group_devs(g, rcu),
        }
    }

    pub fn dev_in_target(&self, dev: u32, target: Target, rcu: &ReadGuard) -> bool {
        if dev == MEMBER_INVALID {
            return false;
        }

        match target {
            Target::Null     => false,
            Target::Dev(d)   => dev == d,
            Target::Group(g) => self.group_devs(g, rcu).is_some_and(|m| m.test(dev as usize)),
        }
    }

    pub fn target_to_text(&self, out: &mut Printbuf, target: Target) {
        match target {
            Target::Null => write!(out, "none"),
            Target::Dev(d) => {
                let rcu = read_lock();

                match self.dev_rcu(d, &rcu) {
                    Some(ca) if !ca.disk_sb.bdev.get().is_null() => {
                        write!(out, "/dev/{ca}");
                    }
                    Some(_) => write!(out, "offline device {d}"),
                    None    => write!(out, "invalid device {d}"),
                }
            }
            Target::Group(g) => self.disk_path_to_text(out, g),
        }
    }

    /// 0: no failure domain, or no such device.
    fn dev_failure_domain(&self, dev: usize, rcu: &ReadGuard) -> u16 {
        self.dev_rcu(dev as u32, rcu).map_or(0, |ca| ca.mi.get().failure_domain)
    }

}

/// The failure domains of the copies chosen so far - a request's existing
/// copies, or a stripe's blocks, and those it's placed - one for each that
/// has one.
pub(crate) struct ChosenDomains(ArrayVec<u16, { 2 * BKEY_PTRS_MAX as usize }>);

impl ChosenDomains {
    /// Those of the devices @chosen has.
    pub(crate) fn new(fs: &Fs, chosen: &DevsMask, rcu: &ReadGuard) -> Self {
        ChosenDomains(chosen.iter_ones().map(|i| fs.dev_failure_domain(i, rcu)).filter(|&d| d != 0).collect())
    }

    /// Spreading key for candidate device @dev: the number of copies already
    /// chosen in its failure domain. Sorting candidates by this ascending
    /// fills empty domains first, then doubles up. A device with no failure
    /// domain (id 0) always keys 0: it never shares a domain, so it sorts
    /// first and is never excluded.
    pub(crate) fn key(&self, fs: &Fs, dev: usize, rcu: &ReadGuard) -> u64 {
        match fs.dev_failure_domain(dev, rcu) {
            0 => 0,
            d => self.0.iter().filter(|&&x| x == d).count() as u64,
        }
    }
}

/// A superblock's disk groups added to: which superblock it is says what
/// grows with it.
pub trait SbDiskGroupsMut: SbResize {
    /// All or nothing: an error leaves the superblock as it was.
    fn disk_path_find_or_create(&mut self, name: &[u8]) -> Result<u32, BchError> {
        if !path_labels(name).all(label_valid) {
            return Err(Errcode::EINVAL_disk_label_invalid.into());
        }

        let mut labels = path_labels(name).peekable();
        let mut v = 0;
        {
            let groups = sb_groups(self.sb());
            while let Some(g) = labels.peek().and_then(|l| group_find(groups, v, l)) {
                v = g + 1;
                labels.next();
            }
        }

        groups_reserve(self, labels.clone().count())?;

        for l in labels {
            v = group_add(self, v, l) + 1;
        }
        Ok(v - 1)
    }
}

impl<T: SbResize + ?Sized> SbDiskGroupsMut for T {}

fn disk_path_to_text(out: &mut Printbuf, fs: Option<&Fs>, v: u32) {
    let rcu = read_lock();
    let groups = fs.map_or(&[][..], |fs| fs.disk_groups.read(&rcu));

    disk_path_to_text_in(out, groups, v);
}

fn target_to_text_sb<S: SbState>(out: &mut Printbuf, sb: &Sb<S>, target: Target) {
    match target {
        Target::Null => write!(out, "none"),
        Target::Dev(d) => {
            let m = members::sb_member(sb, d).filter(|m| d < u32::from(sb.nr_devices) && m.alive());
            match m {
                Some(m) => prt!(out, "Device {} ({d})", m.uuid),
                None    => write!(out, "Bad device {d}"),
            }
        }
        Target::Group(g) => disk_path_to_text_in(out, sb_groups(sb), g),
    }
}

// ── The table ────────────────────────────────────────────────────────────

fn groups_to_cpu(dst: &mut [DiskGroup], src: &[DiskGroupEntry], sb: &Sb) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        d.deleted = s.flags0.deleted();
        d.parent  = s.flags0.parent() as u16;
        d.label   = s.label;
    }

    for i in 0..u32::from(sb.nr_devices) {
        let m = members::sb_member(sb, i);
        let Some(m) = m.filter(|m| m.alive()) else { continue };

        // validate allows parent cycles: bound the walk up
        let mut g = m.group().get();
        for _ in 0..dst.len() {
            let Some(d) = g.and_then(|g| dst.get_mut(g as usize)) else { break };
            d.devs.set(i as usize, true);
            g = u32::from(d.parent).checked_sub(1);
        }
    }
}

pub(crate) fn dev_group_set(fs: &Fs, sb: &mut SbLockGuard<'_>, dev: u32, name: &[u8]) -> Result<(), BchError> {
    let label = dev_label_resolve(&mut fs.sb_resize(sb), name)?;
    sb.fs_member_mut(dev).set_group(label);
    SbFieldDiskGroups::<Validated>::to_cpu(fs, sb)
}

/// @name's label: none for "" or "none", else its disk group, created if it's
/// new - ENOSPC for more groups than a member's label can name.
fn dev_label_resolve(sb: &mut (impl SbResize + ?Sized), name: &[u8]) -> Result<DiskLabel, BchError> {
    if name.is_empty() || name == b"none" {
        return Ok(DiskLabel::NONE);
    }
    DiskLabel::new(Some(sb.disk_path_find_or_create(name)?)).map_err(|()| Errcode::ENOSPC_disk_label_add.into())
}

pub fn disk_path_to_text_sb<S: SbState>(out: &mut Printbuf, sb: &Sb<S>, v: u32) {
    disk_path_to_text_in(out, sb_groups(sb), v);
}

impl Fs {
    /// sysfs disk_groups.
    #[cold]
    pub fn disk_groups_to_text(&self, out: &mut Printbuf) {
        out.make_room(4096);

        let rcu = read_lock();
        let groups = self.disk_groups.read(&rcu);

        for (i, e) in groups.iter().enumerate() {
            write!(out, "{i:2}: ");

            if !e.deleted {
                disk_path_to_text_in(out, groups, i as u32);

                write!(out, " devs");
                for ca in self.devs_rcu_in(e.devs.iter_ones(), &rcu) {
                    write!(out, " {ca}");
                }
            } else {
                write!(out, "[deleted]");
            }

            out.newline();
        }
    }
}

// ── Options: target, and disk_label ──────────────────────────────────────

fn opt_target_parse(fs: &Fs, val: &[u8], err: Option<&mut Printbuf>) -> Result<Target, BchError> {
    if val.is_empty() || val == b"none" {
        return Ok(Target::Null);
    }

    // as dev_lookup(): by name, with or without /dev/
    let name = val.strip_prefix(b"/dev/").unwrap_or(val);
    let dev = {
        let rcu = read_lock();
        let dev = fs.devs_rcu(&rcu).find(|ca| ca.name().to_bytes() == name).map(|ca| ca.dev_idx);
        dev
    };
    if let Some(dev) = dev {
        return Ok(Target::Dev(dev.into()));
    }

    let g = fs.sb_lock().disk_path_find(val);
    if let Some(g) = g {
        return Ok(Target::Group(g));
    }

    if let Some(err) = err {
        write!(err, "no device or disk label ");
        err.write_bytes(val);
        writeln!(err);
    }
    fs.throw(Errcode::EINVAL_opt_target_parse_not_found)
}

/// A target's, a label's filesystem, whose names they are.
fn opt_fs(fs: Option<&Fs>) -> Result<&Fs, BchError> {
    fs.ok_or(Errcode::option_needs_open_fs.into())
}

fn target_opt_parse(fs: Option<&Fs>, val: &[u8], mut err: Option<&mut Printbuf>) -> Result<TargetEncoded, BchError> {
    let t = opt_target_parse(opt_fs(fs)?, val, err.as_deref_mut())?;
    TargetEncoded::try_from(t).map_err(|()| {
        if let Some(err) = err {
            write!(err, "{t:?}: past what a target holds ({} bits)", TargetEncoded::BITS);
        }
        Errcode::ERANGE_option_too_big.into()
    })
}

/// metadata_target= and the rest: a device, a disk label, or none.
impl OptValueType for TargetEncoded {
    const NO_VALUE: Result<&'static [u8], Errcode> = Err(Errcode::option_target_no_value);

    fn parse(opt: &dyn Opt, fs: Option<&Fs>, val: &[u8], _: Bounds<Self>, mut err: Option<&mut Printbuf>)
        -> Result<Self, BchError>
    {
        parsed(opt, target_opt_parse(fs, val, err.as_deref_mut()), err)
    }

    fn opt_to_text(self, out: &mut Printbuf, _: &dyn Opt, fs: Option<&Fs>, sb: Option<&Sb<Unvalidated>>,
                   _: OptShowFlags) {
        let t = Target::from(self);
        match (fs, sb) {
            (Some(fs), _)    => fs.target_to_text(out, t),
            (None, Some(sb)) => target_to_text_sb(out, sb, t),
            (None, None)     => write!(out, "{self}"),
        }
    }
}

/// label=: a device's disk label, by path - created if it's new.
impl OptValueType for DiskLabel {
    const NO_VALUE: Result<&'static [u8], Errcode> = Err(Errcode::option_target_no_value);

    fn parse(opt: &dyn Opt, fs: Option<&Fs>, val: &[u8], _: Bounds<Self>, err: Option<&mut Printbuf>)
        -> Result<Self, BchError>
    {
        let r = opt_fs(fs).and_then(|fs| dev_label_resolve(&mut fs.sb_resize(&mut fs.sb_lock()), val));
        parsed(opt, r, err)
    }

    fn opt_to_text(self, out: &mut Printbuf, _: &dyn Opt, fs: Option<&Fs>, sb: Option<&Sb<Unvalidated>>,
                   _: OptShowFlags) {
        let Some(v) = self.get() else {
            write!(out, "none");
            return;
        };
        match (fs, sb) {
            (Some(fs), _)    => fs.disk_path_to_text(out, v),
            (None, Some(sb)) => disk_path_to_text_in(out, sb_groups(sb), v),
            (None, None)     => write!(out, "{v}"),
        }
    }
}

// ── The superblock section ───────────────────────────────────────────────

fn invalid() -> Result<(), BchError> {
    Err(Errcode::invalid_sb_disk_groups.into())
}

/// Parents are walked, so must be in range; a deleted parent is allowed.
fn disk_groups_validate<S: SbState>(sb: &Sb<S>, groups: &[DiskGroupEntry], err: &mut Printbuf)
    -> Result<(), BchError>
{
    let nr = groups.len();

    for i in 0..u32::from(sb.nr_devices) {
        let Some(m) = members::sb_member(sb, i) else { continue };
        let Some(g) = m.group().get().map(|g| g as usize) else { continue };

        match groups.get(g) {
            None => {
                write!(err, "disk {i} has invalid label {g} (have {nr})");
                return invalid();
            }
            Some(e) if e.deleted() => {
                write!(err, "disk {i} has deleted label {g}");
                return invalid();
            }
            Some(_) => {}
        }
    }

    let live = || groups.iter().enumerate().filter(|(_, g)| !g.deleted());

    for (i, g) in live() {
        sb_err_on!(err, g.label().is_empty(), invalid_sb_disk_groups, "label {i} empty")?;
    }

    for (i, g) in live() {
        sb_err_on!(err, g.parent() as usize > nr, invalid_sb_disk_groups,
                   "label {i} has invalid parent {} (have {nr})", g.parent() - 1)?;
    }

    for (i, g) in live() {
        if live().any(|(j, h)| j > i && h.parent() == g.parent() && h.label() == g.label()) {
            write!(err, "duplicate label {}.", g.parent());
            err.write_bytes(g.label());
            return invalid();
        }
    }

    Ok(())
}

impl SbFieldOps for SbFieldDiskGroups<Validated> {
    fn validate(sb: &Sb<Unvalidated>, f: &SbFieldDiskGroups<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        disk_groups_validate(sb, &f.entries, err)
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                f: &SbFieldDiskGroups<Unvalidated>) {
        out.join(" ", f.entries.iter(), |out, g| {
            if g.deleted() {
                write!(out, "[deleted]");
            } else {
                write!(out, "[parent {} name ", g.parent());
                out.write_bytes(g.label());
                write!(out, "]");
            }
        });
    }

    /// The table. Without a disk groups section it's left as it is.
    fn to_cpu(fs: &Fs, sb: &mut SbLockGuard<'_>) -> Result<(), BchError> {
        let Some(groups) = sb.field::<SbFieldDiskGroups>() else {
            return Ok(());
        };
        let src = &groups.entries;

        sb.writer::<crate::field!(disk_groups)>().rebuild(src.len(), |dst| groups_to_cpu(dst, src, sb.sb()))
            .map_err(|_| fs.err(Errcode::ENOMEM_disk_groups_to_cpu))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::errno::Errno;
    use crate::init::dev::SbHandle;
    use crate::sb::members_format::{Member, SbFieldMembersV2};
    use crate::util::vstructs::Head;

    fn new_sb() -> SbHandle {
        let mut sb = SbHandle::default();
        sb.sb_realloc(0).unwrap();
        sb
    }

    /// (alive, group) per member, group an index + 1.
    fn add_members(sb: &mut SbHandle, members: &[(bool, u8)]) {
        let bytes = size_of::<Head<SbFieldMembersV2>>() +
                    size_of::<Member>() * members.len();
        let mi = sb.field_resize::<SbFieldMembersV2>((bytes / 8) as u32).unwrap();
        mi.member_bytes = (size_of::<Member>() as u16).into();
        sb.sb_mut().nr_devices = members.len() as u8;

        for (i, &(alive, group)) in members.iter().enumerate() {
            let m = sb.member_mut(i as u32).unwrap();
            m.uuid.b = [alive as u8; 16];
            m.set_group(DiskLabel::from_bits(group));
        }
    }

    fn label(s: &str) -> [u8; LABEL_SIZE as usize] {
        let mut l = [0; LABEL_SIZE as usize];
        l[..s.len()].copy_from_slice(s.as_bytes());
        l
    }

    /// @parent: index + 1.
    fn group(name: &str, parent: u32, deleted: bool) -> DiskGroupEntry {
        let mut g = DiskGroupEntry { label: label(name), ..Default::default() };
        g.flags0.set_parent(parent);
        g.flags0.set_deleted(deleted);
        g
    }

    fn path<G: GroupEntry>(groups: &[G], v: u32) -> String {
        let mut out = Printbuf::new();
        disk_path_to_text_in(&mut out, groups, v);
        out.as_str().to_owned()
    }

    fn validate(sb: &SbHandle, groups: &[DiskGroupEntry]) -> Result<(), String> {
        let mut err = Printbuf::new();
        disk_groups_validate(sb.sb(), groups, &mut err).map_err(|e| {
            assert_eq!(e, Errcode::invalid_sb_disk_groups.into());
            err.as_str().to_owned()
        })
    }

    #[test]
    fn path_labels_split_at_dots() {
        let split = |s: &'static [u8]| path_labels(s).collect::<Vec<_>>();
        assert_eq!(split(b"ssd.fast"), [&b"ssd"[..], b"fast"]);
        assert_eq!(split(b"ssd."),     [&b"ssd"[..]]);
        assert_eq!(split(b"a..b"),     [&b"a"[..], b"", b"b"]);
        assert_eq!(split(b".a"),       [&b""[..], b"a"]);
        assert_eq!(split(b""),         [&b""[..]]);
    }

    #[test]
    fn disk_paths_find_and_create() {
        let mut sb = new_sb();
        assert_eq!(sb.disk_path_find(b"ssd"), None);

        assert_eq!(sb.disk_path_find_or_create(b"ssd.fast").unwrap(), 1);
        assert_eq!(sb.disk_path_find_or_create(b"ssd.slow").unwrap(), 2);
        assert_eq!(sb.disk_path_find_or_create(b"hdd").unwrap(), 3);
        assert_eq!(sb.disk_path_find_or_create(b"ssd.fast").unwrap(), 1);

        assert_eq!(sb.disk_path_find(b"ssd"),       Some(0));
        assert_eq!(sb.disk_path_find(b"ssd.slow."), Some(2));
        assert_eq!(sb.disk_path_find(b"fast"),      None);
        assert_eq!(sb.disk_path_find(b"hdd.fast"),  None);
        assert_eq!(sb.disk_path_find(b""),          None);

        let groups = sb_groups(sb.sb());
        assert_eq!(groups.iter().map(|g| g.parent()).collect::<Vec<_>>(), [0, 1, 1, 0]);
        assert!(groups.iter().all(|g| !g.deleted() &&
            g.flags0.data_allowed() == DiskGroupFlags::DATA_ALLOWED_MAX));
        assert_eq!(path(groups, 2), "ssd.slow");
    }

    #[test]
    fn disk_path_label_lengths() {
        let mut sb = new_sb();
        let full = [b'x'; LABEL_SIZE as usize];
        let over = [b'x'; LABEL_SIZE as usize + 1];

        assert_eq!(sb.disk_path_find_or_create(&full).unwrap(), 0);
        assert_eq!(sb.disk_path_find(&full), Some(0));
        assert_eq!(path(sb_groups(sb.sb()), 0).as_bytes(), full);

        for bad in [&over[..], b"", b".a", b"x..", b"x..y"] {
            assert!(sb.disk_path_find_or_create(bad).unwrap_err().matches(Errno::EINVAL));
        }
        assert_eq!(sb_groups(sb.sb()).len(), 1);
    }

    #[test]
    fn deleted_slot_is_reused() {
        let mut sb = new_sb();
        sb.disk_path_find_or_create(b"a_longer_label").unwrap();
        sb.disk_path_find_or_create(b"b").unwrap();
        sb.field_mut::<SbFieldDiskGroups>().unwrap().entries[0].flags0.set_deleted(true);

        assert_eq!(sb.disk_path_find(b"a_longer_label"), None);
        assert_eq!(sb.disk_path_find_or_create(b"c").unwrap(), 0);

        let groups = sb_groups(sb.sb());
        assert_eq!(groups.len(), 2);
        assert!(!groups[0].deleted());
        assert_eq!(groups[0].label, label("c"));
    }

    #[test]
    fn disk_path_invalid() {
        let groups = [group("ssd", 0, false), group("fast", 1, false),
                      group("gone", 0, true), group("orphan", 3, false)];

        assert_eq!(path(&groups, 0), "ssd");
        assert_eq!(path(&groups, 1), "ssd.fast");
        assert_eq!(path(&groups, 2), "invalid label 2");
        assert_eq!(path(&groups, 3), "invalid label 2");
        assert_eq!(path(&groups, 4), "invalid label 4");
    }

    /// validate allows parent cycles.
    #[test]
    fn parent_cycles_end() {
        let groups = [group("a", 2, false), group("b", 1, false)];
        assert!(path(&groups, 0).starts_with("invalid label"));

        let mut sb = new_sb();
        add_members(&mut sb, &[(true, 1)]);
        let mut dst = [DiskGroup::default(); 2];
        groups_to_cpu(&mut dst, &groups, sb.sb());
        assert!(dst.iter().all(|d| d.devs[0]));
    }

    #[test]
    fn groups_to_cpu_sets_ancestors() {
        let groups = [group("ssd", 0, false), group("fast", 1, false), group("hdd", 0, false)];
        let mut sb = new_sb();
        add_members(&mut sb, &[(true, 2), (true, 3), (false, 2), (true, 0)]);

        let mut dst = [DiskGroup::default(); 3];
        groups_to_cpu(&mut dst, &groups, sb.sb());

        let devs = |g: usize| dst[g].devs.iter_ones().collect::<Vec<_>>();
        assert_eq!((devs(0), devs(1), devs(2)), (vec![0], vec![0], vec![1]));
        assert_eq!((dst[1].parent, dst[1].label), (1, label("fast")));
    }

    #[test]
    fn validate_groups() {
        let mut sb = new_sb();
        add_members(&mut sb, &[(true, 2), (true, 0)]);

        let ok = [group("ssd", 0, false), group("fast", 1, false),
                  group("fast", 0, false), group("fast", 1, true)];
        assert_eq!(validate(&sb, &ok), Ok(()));

        let bad = |groups: &[DiskGroupEntry]| validate(&sb, groups).unwrap_err();
        assert_eq!(bad(&[group("ssd", 0, false), group("ssd", 0, false)]),
                   "duplicate label 0.ssd");
        assert_eq!(bad(&[group("a", 0, false), group("b", 1, false), group("c", 0, false),
                         group("b", 1, false)]),
                   "duplicate label 1.b");
        assert_eq!(bad(&[group("ssd", 0, false), group("", 0, false)]),
                   "label 1 empty");
        assert_eq!(bad(&[group("ssd", 0, false), group("x", 3, false)]),
                   "label 1 has invalid parent 2 (have 2)");
    }

    /// Dead members are checked too.
    #[test]
    fn validate_member_labels() {
        let groups = [group("ssd", 0, false), group("old", 0, true)];

        let mut sb = new_sb();
        add_members(&mut sb, &[(true, 3)]);
        assert_eq!(validate(&sb, &groups).unwrap_err(), "disk 0 has invalid label 2 (have 2)");

        let mut sb = new_sb();
        add_members(&mut sb, &[(false, 2)]);
        assert_eq!(validate(&sb, &groups).unwrap_err(), "disk 0 has deleted label 1");
    }
}
