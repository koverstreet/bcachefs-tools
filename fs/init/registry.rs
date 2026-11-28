// SPDX-License-Identifier: GPL-2.0

//! The open filesystems, and the ones being opened.
//!
//! - FsKey: what a filesystem is found by: the devices an opener names, or -
//!   once their superblocks are read - a multi-device filesystem's UUID.
//!   Copies of a single-device image share a UUID, and may be open at once.
//! - Opening: a filesystem being opened, by a mount or an offline fsck: the
//!   Holder its devices are claimed for, and its devices, then its UUID.
//! - FsHandle: what an opener gets for its devices, from FsHandle::get(): the
//!   filesystem, already open, or an Opening, making the caller the one to
//!   open it.
//!
//! A mount that finds another mount's Opening waits for it to end, then gets
//! the filesystem it opened; any other conflict is EBUSY.

use core::ffi::CStr;
use core::ptr::NonNull;
use crate::errcode::{BchError, Errcode};
use crate::format::__uuid_t;
use crate::fs::{Claimed, Fs, OpenFs};
use crate::locking::{ByteLock, Locked};
use crate::opts::Opts;
use crate::os::blkdev;
use crate::posix::dev::dev_t;
use crate::prt;
use crate::sb::io::Holder;
use crate::util::alloc::{Arc, Vec};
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
                                                     path.to_str().unwrap_or("?"), e.msg()));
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

struct Registry {
    open:    Vec<BackRef<Fs>>,
    opening: Vec<OpeningEntry>,
}

static REGISTRY: Locked<ByteLock, Registry> =
    Locked::new_const(Registry { open: Vec::new(), opening: Vec::new() }, ());

/// Woken when an Opening ends
static OPENING_DONE: EventCount = EventCount::new();

fn fs_uuid(fs: &Fs) -> [u8; 16] {
    fs.sb.uuid.each_ref().map(|b| b.get())
}

enum Found {
    Free,
    Open(NonNull<Fs>),
    /// Another mount is opening it
    Busy,
}

impl Registry {
    fn find(&self, key: FsKey<'_>) -> Option<NonNull<Fs>> {
        let rcu = read_lock();
        let fs = self.open.iter().find(|fs| match key {
            FsKey::Devs(devs) => devs.iter().all(|&dev| {
                fs.devs_rcu(&rcu).any(|ca| !ca.disk_sb.bdev.get().is_null() && ca.dev.get() == dev)
            }),
            FsKey::Uuid(uuid) => fs.sb.multi_device.get() && fs_uuid(fs) == uuid,
        });
        fs.map(|fs| NonNull::from(&**fs))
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

        if let Some(fs) = self.find(key) {
            if !by.shares() {
                Log::NO_FS.err(crate::message!("filesystem {key} already open: mounted?"));
                return Err(Errcode::EBUSY_fs_already_open.into());
            }
            return Ok(Found::Open(fs));
        }
        Ok(Found::Free)
    }
}

fn wait_opening(seen: u32) -> Result<(), BchError> {
    OPENING_DONE.wait(seen, Sleep::KILLABLE).map_err(|_| Errcode::EINTR_wait_opening.into())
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
        OPENING_DONE.wake();
    }
}

impl FsHandle {
    pub fn get(devs: &[dev_t], by: Opener) -> Result<FsHandle, BchError> {
        loop {
            let seen = OPENING_DONE.snapshot();
            let mut registry = REGISTRY.lock();

            match registry.lookup(FsKey::Devs(devs), by, None)? {
                Found::Open(fs) => return Ok(FsHandle::Open(fs)),
                Found::Busy => {
                    drop(registry);
                    wait_opening(seen)?;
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

        let seen = OPENING_DONE.snapshot();
        let mut registry = REGISTRY.lock();
        match registry.lookup(FsKey::Uuid(uuid), self.by, Some(&self.holder))? {
            Found::Open(fs) => Ok(Claim::Open(fs, uuid)),
            Found::Busy => {
                drop(registry);
                drop((claimed, self));
                wait_opening(seen)?;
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

/// Not pinned, as FsHandle::Open
pub fn find(key: FsKey<'_>) -> Option<NonNull<Fs>> {
    REGISTRY.lock().find(key)
}

pub fn register(fs: &Fs) -> Result<(), BchError> {
    let mut registry = REGISTRY.lock();

    if fs.sb.multi_device.get() && registry.open.iter().any(|f| fs_uuid(f) == fs_uuid(fs)) {
        return fs.throw(Errcode::filesystem_uuid_already_open);
    }
    // SAFETY: exit() deregisters it before freeing it
    Ok(registry.open.push(unsafe { BackRef::new(fs) })?)
}

pub fn deregister(fs: &Fs) {
    let mut registry = REGISTRY.lock();
    registry.open.retain(|f| !core::ptr::eq(&**f, fs));
    if registry.open.is_empty() {
        registry.open = Vec::new();
    }
}
