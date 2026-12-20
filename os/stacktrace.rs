// SPDX-License-Identifier: GPL-2.0

//! What of saving a task's stack both ports have alike: each port's
//! stacktrace.rs brings it in beside its own save_tsk().

use crate::os::kernel::{LiveThread, ThreadId};
use crate::os::sched::ThreadRef;
use crate::util::alloc::{AllocError, Vec};

/// @thread's stack, @skipnr frames in - and the frame saving it, for current -
/// into @stack, grown till it fits: an error if it can't be, what fit kept.
#[inline(never)]
pub fn save(stack: &mut Vec<usize>, thread: LiveThread<'_>, skipnr: u32) -> Result<(), AllocError> {
    #[cfg(CONFIG_STACKTRACE)]
    {
        stack.clear();
        stack.reserve(32)?;

        let skipnr = skipnr + (thread.id() == ThreadId::current()) as u32;
        loop {
            let size = stack.capacity();
            stack.clear();
            let nr = unsafe { super::save_tsk(thread.id().task().as_ptr(), stack.as_mut_ptr(), size, skipnr) };
            unsafe { stack.inc_len(nr) };
            if nr < size {
                return Ok(());
            }
            stack.reserve(size)?;
        }
    }
    #[cfg(not(CONFIG_STACKTRACE))]
    {
        let _ = (stack, thread, skipnr);
        Ok(())
    }
}

/// @thread's stack.
pub fn save_thread(stack: &mut Vec<usize>, thread: &ThreadRef) -> Result<(), AllocError> {
    save(stack, thread.live(), 0)
}

/// This thread's stack, @skipnr frames in from the caller's: inline, so it's
/// no frame of its own.
#[inline(always)]
pub fn save_current(stack: &mut Vec<usize>, skipnr: u32) -> Result<(), AllocError> {
    save(stack, LiveThread::current(), skipnr)
}

/// save_current(), into @store - as much as fits, without allocating: how
/// many frames it holds.
#[inline(always)]
pub fn save_current_into(store: &mut [usize], skipnr: u32) -> usize {
    #[cfg(CONFIG_STACKTRACE)]
    {
        let task = LiveThread::current().id().task().as_ptr();
        unsafe { super::save_tsk(task, store.as_mut_ptr(), store.len(), skipnr) }
    }
    #[cfg(not(CONFIG_STACKTRACE))]
    {
        let _ = (store, skipnr);
        0
    }
}
