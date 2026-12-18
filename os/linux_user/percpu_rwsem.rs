// SPDX-License-Identifier: GPL-2.0

//! PercpuRwSem, for userspace: the RwSem - readers share it, as the kernel's
//! do; there are no CPUs' counts to allocate, so init can't fail.

use super::rwsem::RwSem;
use crate::util::errno::Errno;
use crate::locking::{RawLock, RawLockBase, RawReadLock, RawRwLock};
use crate::os::lockdep::LockClass;
use core::ffi::CStr;

#[repr(transparent)]
pub struct PercpuRwSem(RwSem);

impl RawLockBase for PercpuRwSem {
    type GuardState = ();
    type InitError = Errno;

    unsafe fn init(l: *mut Self, name: &'static CStr, key: LockClass) -> Result<(), Errno> {
        let Ok(()) = unsafe { RwSem::init(l.cast(), name, key) };
        Ok(())
    }
}

impl RawLock for PercpuRwSem {
    fn lock(&self) {
        self.0.lock()
    }

    unsafe fn unlock(&self, _: ()) {
        unsafe { self.0.unlock(()) }
    }

    fn assert_held(&self) {}
}

impl RawReadLock for PercpuRwSem {
    fn lock_read(&self) {
        self.0.lock_read()
    }

    unsafe fn unlock_read(&self, _: ()) {
        unsafe { self.0.unlock_read(()) }
    }
}

impl RawRwLock for PercpuRwSem {
    fn assert_held_any(&self) {}
}
