// SPDX-License-Identifier: GPL-2.0

//! A task's stack, for userspace: the running kthread's unwound by the
//! backtrace crate; another's, suspended, its frame records, from
//! bcachefs-sched; and an address's symbol, from the binary's debug info.

use core::cell::Cell;
use core::ffi::c_void;
use crate::util::ffi::c_ulong;
use std::sync::Mutex;

#[path = "../stacktrace.rs"]
mod common;
pub use common::*;

/// This thread's stack into the @size at @store: from the frame after
/// @own's - the function @own is the address of - and @skipnr more.
fn unwind(store: *mut c_ulong, size: usize, skipnr: u32, own: usize) -> usize {
    let (mut nr, mut skip, mut found) = (0, skipnr, false);

    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            // the end of the stack: no frame, nothing called from
            if frame.ip().is_null() {
                return false;
            }
            if !found {
                found = frame.symbol_address().addr() == own;
            } else if skip != 0 {
                skip -= 1;
            } else {
                store.add(nr).write(frame.ip().addr() as c_ulong);
                nr += 1;
            }
            nr < size
        });
    }
    nr
}

/// stack_trace_save_tsk(): @task's stack, @skipnr frames in, into the @size
/// at @store - how many there were.
///
/// # Safety
/// @task is live, and @store has room for @size.
#[inline(never)]
pub unsafe fn save_tsk(task: *mut super::sched::Thread, store: *mut c_ulong, size: usize, skipnr: u32) -> usize {
    if task.is_null() || size == 0 {
        return 0;
    }
    if task == super::sched::current() {
        return unwind(store, size, skipnr, save_tsk as *const () as usize);
    }

    let mut nr = 0;
    for ret in unsafe { super::sched::suspended_frames(task) }.skip(skipnr as usize).take(size) {
        unsafe { store.add(nr).write(ret as c_ulong) };
        nr += 1;
    }
    nr
}

/*
 * Symbols are resolved from the debug info, its caches filled as addresses
 * are looked up, unlocked: one thread at a time. A backtrace printed by the
 * thread resolving - from a signal handler, or a panic in the resolver -
 * would wait on itself: it goes with the dynamic symbol table's names - the
 * binary is linked -rdynamic - and no lines.
 */
static RESOLVE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static RESOLVING: Cell<bool> = const { Cell::new(false) };
}

fn dladdr_symbol(addr: c_ulong) -> String {
    unsafe {
        let mut info: libc::Dl_info = core::mem::zeroed();
        if libc::dladdr(addr as *const c_void, &mut info) != 0 && !info.dli_sname.is_null() {
            let name = core::ffi::CStr::from_ptr(info.dli_sname).to_string_lossy();
            return format!("{name}+{:#x}", addr - info.dli_saddr.addr() as c_ulong);
        }
    }
    format!("{addr:#x}")
}

/// @f's name, mangled as the binary has it: a function's address, so its own
/// symbol's, not the byte before's.
pub fn fn_name(f: c_ulong) -> String {
    if RESOLVING.get() {
        return dladdr_symbol(f);
    }
    let _lock = RESOLVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    RESOLVING.set(true);

    let mut name = None;
    unsafe {
        // the last, as symbolize(): the function's, not one inlined into it
        backtrace::resolve_unsynchronized(f as *mut c_void, |sym| {
            if let Some(n) = sym.name() {
                name = Some(String::from_utf8_lossy(n.as_bytes()).into_owned());
            }
        });
    }

    RESOLVING.set(false);
    name.unwrap_or_else(|| dladdr_symbol(f))
}

/// @addr's symbol: "name+0xoff", mangled as the binary has it, and
/// " file:line" where the debug info has it.
pub fn symbolize(addr: c_ulong) -> String {
    if RESOLVING.get() {
        return dladdr_symbol(addr);
    }
    let _lock = RESOLVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    RESOLVING.set(true);

    let (mut name, mut line) = (None, None);
    /*
     * A frame's address is where the call returns to, which can be the next
     * line, or no line at all: the call is the byte before, as %pB has it.
     * Inlined frames first, innermost first: the line is the innermost's,
     * the name the function's whose code it is - the last's.
     */
    unsafe {
        backtrace::resolve_unsynchronized((addr - 1) as *mut c_void, |sym| {
            if line.is_none() {
                if let (Some(file), Some(n)) = (sym.filename(), sym.lineno()) {
                    line = Some(format!(" {}:{n}", file.display()));
                }
            }
            if let Some(n) = sym.name() {
                name = Some(String::from_utf8_lossy(n.as_bytes()).into_owned());
            }
        });
    }

    RESOLVING.set(false);
    name.unwrap_or_else(|| dladdr_symbol(addr)) + line.as_deref().unwrap_or("")
}
