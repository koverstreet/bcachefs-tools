// SPDX-License-Identifier: GPL-2.0

//! The open filesystems, the ones being opened, and the ones closing.
//!
//! - FsKey: what a filesystem is found by: the devices an opener names, or -
//!   once their superblocks are read - a multi-device filesystem's UUID.
//!   Copies of a single-device image share a UUID, and may be open at once.
//! - Opening: a filesystem being opened, by a mount or an offline fsck: the
//!   Holder its devices are claimed for, and its devices, then its UUID.
//! - FsEntry: a filesystem open, by whom, and - from close() until its
//!   devices are released and it deregisters - closing.
//! - FsHandle: what an opener gets for its devices, from FsHandle::get(): the
//!   filesystem, already open, or an Opening, making the caller the one to
//!   open it.
//!
//! A filesystem being opened, stopping or closing is busy: an opener waits
//! for it, then looks again. A mount that finds another mount's filesystem
//! gets it; any other conflict is EBUSY. This is the only place that decides:
//! a superblock is found through what it says, never in place of it - the
//! VFS calls a superblock dead before its filesystem has let go of its
//! devices.

use core::ffi::CStr;
use core::ptr::NonNull;
use crate::errcode::{BchError, Errcode};
use crate::format::__uuid_t;
use crate::fs::{Claimed, Fs, FsFlag, OpenFs};
use crate::locking::{ByteLock, Locked};
use crate::opts::Opts;
use crate::os::blkdev;
use crate::posix::dev::dev_t;
use crate::prt;
use crate::sb::io::Holder;
use crate::util::alloc::{flags, Arc, Vec};
use crate::util::backref::BackRef;
use crate::util::futex::EventCount;
use crate::util::log::Log;
use crate::util::rcu::read_lock;
use crate::util::sleep::Sleep;
use crate::util::{Printbuf, ToText};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Opener {
    Mount,
    Fsck,
}

impl Opener {
    /// Only mounts share a filesystem, open or being opened
    fn shares(self) -> bool {
        self == Opener::Mount
    }

    fn name(self) -> &'static str {
        match self {
            Opener::Mount => "a mount",
            Opener::Fsck => "an offline fsck",
        }
    }
}

#[derive(Clone, Copy)]
pub enum FsKey<'a> {
    Devs(&'a [dev_t]),
    Uuid([u8; 16]),
}

/// @paths' devices, by number: no IO, nothing claimed
pub fn devs<'a>(paths: impl Iterator<Item = &'a CStr>) -> Result<Vec<dev_t>, BchError> {
    let mut devs = Vec::new();
    for path in paths {
        let dev = blkdev::lookup(path).inspect_err(|e| {
            Log::NO_FS.err(crate::message!("cannot open with device {}: {}",
                                                     path.to_str().unwrap_or("?"), e));
        })?;
        devs.push(dev)?;
    }
    if devs.is_empty() {
        return Err(Errcode::EINVAL_registry_no_devices.into());
    }
    Ok(devs)
}

impl ToText for FsKey<'_> {
    fn to_text(&self, out: &mut Printbuf) {
        match *self {
            FsKey::Devs(devs) => {
                prt!(out, "on device{}", if devs.len() > 1 { "s" } else { "" });
                for (i, dev) in devs.iter().enumerate() {
                    prt!(out, "{}{dev}", if i > 0 { ", " } else { " " });
                }
            }
            FsKey::Uuid(b) => __uuid_t { b }.to_text(out),
        }
    }
}
crate::display_via_to_text!(impl['a] FsKey<'a>);

struct OpeningEntry {
    holder: Arc<Holder>,
    by:     Opener,
    devs:   Vec<dev_t>,
    uuid:   Option<[u8; 16]>,
}

/// A registered filesystem. Alive while it's here: exit() deregisters it
/// before freeing it.
struct FsEntry {
    fs:     BackRef<Fs>,
    /// Who opened it: None for an open no Opening was for, userspace's
    by:     Option<Opener>,
    /// From close(): the devices it still holds. Its Devs aren't read after
    /// that - exit() frees them.
    closed: Option<Vec<dev_t>>,
}

struct Registry {
    fs:      Vec<FsEntry>,
    opening: Vec<OpeningEntry>,
}

static REGISTRY: Locked<ByteLock, Registry> =
    Locked::new_const(Registry { fs: Vec::new(), opening: Vec::new() }, ());

/// Woken when an Opening ends, and when a filesystem deregisters
static CHANGED: EventCount = EventCount::new();

fn fs_uuid(fs: &Fs) -> [u8; 16] {
    fs.sb.uuid.each_ref().map(|b| b.get())
}

enum Found {
    Free,
    Open(NonNull<Fs>),
    /// Being opened by another mount, stopping or closing
    Busy,
}

impl Registry {
    fn find(&self, key: FsKey<'_>) -> Option<&FsEntry> {
        let rcu = read_lock();
        self.fs.iter().find(|e| match (key, &e.closed) {
            (FsKey::Devs(devs), None) => devs.iter().all(|&dev| {
                e.fs.devs_rcu(&rcu).any(|ca| !ca.disk_sb.bdev.get().is_null() && ca.dev.get() == dev)
            }),
            (FsKey::Devs(devs), Some(held)) => held.iter().any(|d| devs.contains(d)),
            (FsKey::Uuid(uuid), _) => e.fs.sb.multi_device.get() && fs_uuid(&e.fs) == uuid,
        })
    }

    /// What @key finds for @by, but @ours - or EBUSY
    fn lookup(&self, key: FsKey<'_>, by: Opener, ours: Option<&Arc<Holder>>) -> Result<Found, BchError> {
        let other = self.opening.iter()
            .filter(|o| ours.is_none_or(|h| !Arc::ptr_eq(&o.holder, h)))
            .find(|o| match key {
                FsKey::Devs(devs) => o.devs.iter().any(|d| devs.contains(d)),
                FsKey::Uuid(uuid) => o.uuid == Some(uuid),
            });
        if let Some(other) = other {
            if !(by.shares() && other.by.shares()) {
                Log::NO_FS.err(crate::message!("filesystem {key} is being opened by {}",
                                                         other.by.name()));
                return Err(Errcode::EBUSY_fs_opening_by_other.into());
            }
            return Ok(Found::Busy);
        }

        let Some(e) = self.find(key) else { return Ok(Found::Free) };

        if e.closed.is_some() || e.fs.flags.get(FsFlag::stopping) {
            return Ok(Found::Busy);
        }
        if !by.shares() {
            Log::NO_FS.err(crate::message!("filesystem {key} already open: mounted?"));
            return Err(Errcode::EBUSY_fs_already_open.into());
        }
        if e.by != Some(Opener::Mount) {
            Log::NO_FS.err(crate::message!("filesystem {key} open but not mounted - by an offline fsck?"));
            return Err(Errcode::EBUSY_mount_open_not_mounted.into());
        }
        Ok(Found::Open(NonNull::from(&*e.fs)))
    }
}

fn wait_changed(seen: u32) -> Result<(), BchError> {
    CHANGED.wait(seen, Sleep::KILLABLE).map_err(|_| Errcode::EINTR_wait_registry.into())
}

pub enum FsHandle {
    /// Not pinned - it may be freed at any time - so only to be compared with
    /// the filesystem a superblock pins
    Open(NonNull<Fs>),
    Opening(Opening),
}

/// Ends when dropped
pub struct Opening {
    holder: Arc<Holder>,
    by:     Opener,
}

impl Drop for Opening {
    fn drop(&mut self) {
        let mut registry = REGISTRY.lock();
        registry.opening.retain(|o| !Arc::ptr_eq(&o.holder, &self.holder));
        // the last out frees the storage: nothing's left of it at rmmod
        if registry.opening.is_empty() {
            registry.opening = Vec::new();
        }
        drop(registry);
        CHANGED.wake();
    }
}

impl FsHandle {
    pub fn get(devs: &[dev_t], by: Opener) -> Result<FsHandle, BchError> {
        loop {
            let seen = CHANGED.snapshot();
            let mut registry = REGISTRY.lock();

            match registry.lookup(FsKey::Devs(devs), by, None)? {
                Found::Open(fs) => return Ok(FsHandle::Open(fs)),
                Found::Busy => {
                    drop(registry);
                    wait_changed(seen)?;
                    continue;
                }
                Found::Free => {}
            }

            let holder = Holder::new()?;
            let mut d = Vec::with_capacity(devs.len())?;
            d.extend_from_slice(devs)?;
            registry.opening.push(OpeningEntry { holder: holder.clone(), by, devs: d, uuid: None })?;
            return Ok(FsHandle::Opening(Opening { holder, by }));
        }
    }
}

pub enum Claim {
    /// Ours to open; the Opening ends when it's dropped
    Ours(Opening, Claimed),
    /// Its UUID already open: not pinned, as FsHandle::Open
    Open(NonNull<Fs>, [u8; 16]),
    /// Another mount was opening it, and has finished: look again
    Retry,
}

impl Opening {
    /// Its devices claimed and read: a multi-device filesystem is then found
    /// by its UUID too
    pub fn claim<'a>(self, devs: impl ExactSizeIterator<Item = &'a CStr>, opts: &mut Opts)
        -> Result<Claim, BchError>
    {
        let claimed = OpenFs::claim(devs, opts, &self.holder)?;
        let Some(uuid) = claimed.uuid() else { return Ok(Claim::Ours(self, claimed)) };

        let seen = CHANGED.snapshot();
        let mut registry = REGISTRY.lock();
        match registry.lookup(FsKey::Uuid(uuid), self.by, Some(&self.holder))? {
            Found::Open(fs) => Ok(Claim::Open(fs, uuid)),
            Found::Busy => {
                drop(registry);
                drop((claimed, self));
                wait_changed(seen)?;
                Ok(Claim::Retry)
            }
            Found::Free => {
                if let Some(o) = registry.opening.iter_mut().find(|o| Arc::ptr_eq(&o.holder, &self.holder)) {
                    o.uuid = Some(uuid);
                }
                Ok(Claim::Ours(self, claimed))
            }
        }
    }
}

/// Open and not closing: not pinned, as FsHandle::Open
pub fn find(key: FsKey<'_>) -> Option<NonNull<Fs>> {
    REGISTRY.lock().find(key).filter(|e| e.closed.is_none()).map(|e| NonNull::from(&*e.fs))
}

pub fn register(fs: &Fs) -> Result<(), BchError> {
    let mut registry = REGISTRY.lock();

    if fs.sb.multi_device.get() && registry.fs.iter().any(|e| fs_uuid(&e.fs) == fs_uuid(fs)) {
        return fs.throw(Errcode::filesystem_uuid_already_open);
    }
    let by = fs.holder.as_ref()
        .and_then(|h| registry.opening.iter().find(|o| Arc::ptr_eq(&o.holder, h)))
        .map(|o| o.by);
    // SAFETY: exit() deregisters it before freeing it
    Ok(registry.fs.push(FsEntry { fs: unsafe { BackRef::new(fs) }, by, closed: None })?)
}

/// @fs, stopped, closing: the devices it holds recorded, as exit() is about
/// to free its Devs. Busy till it deregisters, once they're released.
pub fn close(fs: &Fs) {
    let mut held = Vec::new();
    held.reserve_gfp(fs.nr_devices() as usize, flags::NOFAIL).expect("a NOFAIL allocation");
    {
        let rcu = read_lock();
        for ca in fs.devs_rcu(&rcu).filter(|ca| !ca.disk_sb.bdev.get().is_null()) {
            assert!(held.push_within_capacity(ca.dev.get()).is_ok(), "more devices than nr_devices");
        }
    }

    let mut registry = REGISTRY.lock();
    if let Some(e) = registry.fs.iter_mut().find(|e| core::ptr::eq(&*e.fs, fs)) {
        e.closed = Some(held);
    }
}

/// @fs gone, its devices released: openers waiting on it look again
pub fn deregister(fs: &Fs) {
    let mut registry = REGISTRY.lock();
    registry.fs.retain(|e| !core::ptr::eq(&*e.fs, fs));
    if registry.fs.is_empty() {
        registry.fs = Vec::new();
    }
    drop(registry);
    CHANGED.wake();
}
