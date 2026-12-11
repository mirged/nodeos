//! Threads: `clone(CLONE_THREAD)`, `exit`, `futex`, `set_tid_address`.
//!
//! musl's `pthread_create` calls `__clone(start, stack, flags, arg, &tid,
//! tls, &__thread_list_lock)`. A thread here is a NodeOS thread in this
//! process, created with `thread_create`, whose first instructions set its
//! `FS` base to `tls` and call `start(arg)` on `stack`.
//!
//! Linux does two things on a thread's behalf that musl depends on:
//!
//! * `CLONE_PARENT_SETTID` stores the new tid before `clone` returns;
//! * `CLONE_CHILD_CLEARTID` stores 0 at `ctid` and wakes it once the thread
//!   is gone. musl points `ctid` at the thread-list lock, which an exiting
//!   thread holds into `SYS_exit`; the kernel's clear is the unlock.
//!
//! The second has to happen when the thread can no longer touch its stack,
//! because whoever is woken may free that stack at once (a joiner, or for a
//! detached thread, the thread itself). [`final_exit`] is therefore written
//! in assembly that uses only registers: store, `futex_wake`, `thread_exit`.
//! `__unmapself` goes through the same path with an unmap in front.
//!
//! Each thread is identified by its thread pointer, which musl keeps at
//! `%fs:0`, so liblx needs no thread-local storage of its own.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use libnode::sync::SpinLock;
use nodeos_abi::{Error, Syscall};

use crate::errno::*;

const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;

/// The main thread's tid, which `set_tid_address` reports to musl.
pub const MAIN_TID: i32 = 2;

struct Record {
    /// The thread pointer (`%fs:0`): how a thread finds its own record.
    tp: u64,
    tid: i32,
    /// `CLONE_CHILD_CLEARTID` / `set_tid_address`: cleared and woken at exit.
    ctid: u64,
    /// The NodeOS thread, for `tkill` from another thread; 0 for the main
    /// thread, which nobody holds a handle to.
    handle: u32,
}

static THREADS: SpinLock<Vec<Record>> = SpinLock::new(Vec::new());
static NEXT_TID: AtomicI32 = AtomicI32::new(1000);
/// Threads alive in this process, the main thread included.
static LIVE: AtomicUsize = AtomicUsize::new(1);

/// The calling thread's thread pointer, or 0 before TLS is set up.
pub(crate) fn thread_pointer() -> u64 {
    let tp: u64;
    // A thread with no FS base yet (the main thread before musl's
    // `__init_tp`) would fault reading `%fs:0`; liblx records the main
    // thread's pointer when it sets it, so ask first.
    if crate::linux::active() {
        // A foreign binary's thread pointer need not be at %fs:0 (Go's is
        // not); the FS base itself identifies the thread.
        return crate::linux::fs_base();
    }
    if !crate::fs_base_set() {
        return 0;
    }
    // SAFETY: the FS base is set, and musl keeps the thread pointer itself
    // in the first word of the thread control block.
    unsafe { core::arch::asm!("mov {}, fs:0", out(reg) tp, options(nostack, readonly, preserves_flags)) };
    tp
}

/// `gettid`.
pub fn gettid() -> i64 {
    let tp = thread_pointer();
    THREADS.lock().iter().find(|r| r.tp == tp).map_or(MAIN_TID, |r| r.tid) as i64
}

/// `set_tid_address(ctid)`: remember what to clear when this thread exits.
pub fn set_tid_address(ctid: u64) -> i64 {
    let tp = thread_pointer();
    let mut threads = THREADS.lock();
    if let Some(record) = threads.iter_mut().find(|r| r.tp == tp) {
        record.ctid = ctid;
        return record.tid as i64;
    }
    threads.push(Record { tp, tid: MAIN_TID, ctid, handle: 0 });
    MAIN_TID as i64
}

/// In a forked child: only the thread that forked, whose FS base is `tp`,
/// came along. The others' records (and handles to the parent's threads)
/// go.
pub fn after_fork(tp: u64) {
    let mut threads = THREADS.lock();
    for record in threads.iter_mut() {
        if record.handle != 0 {
            // SAFETY: scalar argument: this process's copy of the handle.
            unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, record.handle as u64) };
            record.handle = 0;
        }
    }
    threads.retain(|record| record.tp == tp);
    LIVE.store(1, Ordering::Release);
}

/// How many threads are running, the caller included.
pub fn live() -> usize {
    LIVE.load(Ordering::Acquire)
}

// A new thread starts here with `rsp` pointing at `[start, arg, tls, 0]`
// above the stack musl prepared. It sets its FS base, then calls
// `start(arg)` with the stack aligned as at any call, and exits with the
// result if `start` returns (musl's never does).
core::arch::global_asm!(
    ".text",
    ".global __lx_thread_entry",
    ".type __lx_thread_entry,@function",
    "__lx_thread_entry:",
    "    mov (%rsp), %r12",
    "    mov 8(%rsp), %r13",
    "    mov 16(%rsp), %rsi",
    "    add $32, %rsp",
    "    xor %edi, %edi",
    "    mov ${set_fs}, %eax",
    "    syscall",
    "    xor %ebp, %ebp",
    "    mov %r13, %rdi",
    "    call *%r12",
    "    mov %eax, %edi",
    "    call {returned}",
    "    ud2",
    ".size __lx_thread_entry, . - __lx_thread_entry",
    "",
    // final_exit(ctid, unmap_base, unmap_len): never touches the stack.
    ".global __lx_final_exit",
    ".type __lx_final_exit,@function",
    "__lx_final_exit:",
    "    mov %rdi, %r12",
    "    test %rdx, %rdx",
    "    jz 1f",
    "    mov %rsi, %r13",
    "    mov %rdx, %r14",
    "    xor %edi, %edi",
    "    mov %r13, %rsi",
    "    mov %r14, %rdx",
    "    mov ${unmap}, %eax",
    "    syscall",
    "1:",
    "    test %r12, %r12",
    "    jz 2f",
    "    movl $0, (%r12)",
    "    mov %r12, %rdi",
    "    mov $1, %esi",
    "    mov ${wake}, %eax",
    "    syscall",
    "2:",
    "    xor %edi, %edi",
    "    mov ${exit}, %eax",
    "    syscall",
    "    ud2",
    ".size __lx_final_exit, . - __lx_final_exit",
    set_fs = const Syscall::ThreadSetFsBase as u64,
    unmap = const Syscall::MemoryUnmapRange as u64,
    wake = const Syscall::FutexWake as u64,
    exit = const Syscall::ThreadExit as u64,
    returned = sym thread_returned,
    options(att_syntax),
);

extern "C" {
    fn __lx_thread_entry();
    fn __lx_final_exit(ctid: u64, unmap_base: u64, unmap_len: u64) -> !;
}

extern "C" fn thread_returned(code: i32) -> ! {
    exit_thread(code)
}

/// `__clone(func, stack, flags, arg, ptid, tls, ctid)` with `CLONE_THREAD`.
///
/// # Safety
/// The arguments are musl's: `stack` is the top of a writable stack that
/// belongs to the new thread, and `ptid`/`ctid` are valid when their flags
/// are set.
pub unsafe extern "C" fn clone_thread(func: u64, stack: u64, flags: u64, arg: u64, ptid: u64, tls: u64, ctid: u64) -> i64 {
    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    let tp = if flags & CLONE_SETTLS != 0 { tls } else { thread_pointer() };
    let ctid = if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 };
    if flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
        // SAFETY: the caller's contract.
        unsafe { (ptid as *mut i32).write_volatile(tid) };
    }

    // The trampoline's arguments, just below the stack musl gave.
    let top = stack & !15;
    let sp = top - 32;
    // SAFETY: the caller's contract: the stack is writable and unused.
    unsafe {
        let words = sp as *mut u64;
        words.write(func);
        words.add(1).write(arg);
        words.add(2).write(tp);
        words.add(3).write(0);
    }
    start(__lx_thread_entry as unsafe extern "C" fn() as usize as u64, sp, tp, tid, ctid)
}

/// Start a thread for a raw `clone` (linux.rs): `entry` on `sp`, with
/// thread pointer `tp`, reporting its tid at `ptid` and clearing `ctid` at
/// exit (either may be 0).
pub fn spawn_raw(entry: u64, sp: u64, tp: u64, ptid: u64, ctid: u64) -> i64 {
    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    if ptid != 0 {
        // SAFETY: the clone contract: `ptid` points at the parent's tid word.
        unsafe { (ptid as *mut i32).write_volatile(tid) };
    }
    start(entry, sp, tp, tid, ctid)
}

/// Record a thread and create it.
fn start(entry: u64, sp: u64, tp: u64, tid: i32, ctid: u64) -> i64 {
    // Recorded before the thread can run: it may exit before
    // `thread_create` even returns here. Its signal mask is ours.
    crate::signal::inherit(tp);
    THREADS.lock().push(Record { tp, tid, ctid, handle: 0 });
    LIVE.fetch_add(1, Ordering::AcqRel);

    // SAFETY: scalar arguments; the invalid handle is this process, and a
    // null parameter block means the default class.
    let raw = unsafe { libnode::sys::syscall4(Syscall::ThreadCreate, 0, entry, sp, 0) };
    match libnode::sys::status(raw) {
        Ok(handle) => {
            // Kept for `tkill`. If the thread has already gone, nobody will
            // close it at exit, so close it now.
            let mut threads = THREADS.lock();
            match threads.iter_mut().find(|r| r.tid == tid) {
                Some(record) => record.handle = handle as u32,
                // SAFETY: scalar argument.
                None => unsafe {
                    libnode::sys::syscall1(Syscall::CapabilityClose, handle as u64);
                },
            }
            tid as i64
        }
        Err(error) => {
            THREADS.lock().retain(|r| r.tid != tid);
            LIVE.fetch_sub(1, Ordering::AcqRel);
            match error {
                Error::NoMemory | Error::NoSpace | Error::LimitExceeded => -EAGAIN,
                other => -from_error(other),
            }
        }
    }
}

/// Take the calling thread's record out of the table and return its `ctid`.
/// Returns whether it was the last thread, too.
fn retire() -> (u64, bool) {
    let tp = thread_pointer();
    crate::signal::release();
    let (ctid, handle) = {
        let mut threads = THREADS.lock();
        match threads.iter().position(|r| r.tp == tp) {
            Some(index) => {
                let record = threads.swap_remove(index);
                (record.ctid, record.handle)
            }
            None => (0, 0),
        }
    };
    if handle != 0 {
        // SAFETY: scalar argument; the handle names this very thread, which
        // keeps running until it exits.
        unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, handle as u64) };
    }
    let last = LIVE.fetch_sub(1, Ordering::AcqRel) == 1;
    (ctid, last)
}

/// `exit` (as opposed to `exit_group`): end the calling thread. The last
/// thread out ends the process, through the same path `exit_group` takes,
/// so that output is flushed and the exit is reported.
pub fn exit_thread(code: i32) -> ! {
    if live() <= 1 {
        crate::exit(code);
    }
    let (ctid, last) = retire();
    if last {
        crate::exit(code);
    }
    // SAFETY: `ctid` came from musl for this thread; nothing is unmapped.
    unsafe { __lx_final_exit(ctid, 0, 0) }
}

/// `__unmapself(base, size)`: a detached thread frees its own stack and
/// exits. The unmap happens in [`__lx_final_exit`], after the last use of
/// the stack.
#[no_mangle]
pub extern "C" fn __lx_unmapself(base: u64, size: u64) -> ! {
    crate::mm::forget(base, size);
    let (ctid, last) = retire();
    if last {
        crate::exit(0);
    }
    // SAFETY: `base..base+size` is this thread's own stack mapping, which
    // nothing uses once `__lx_final_exit` has switched to registers only.
    unsafe { __lx_final_exit(ctid, base, size) }
}

/// `tkill(tid, signal)`: this thread, another thread of this process, or
/// the main thread (through the process, whose first thread it is).
pub fn kill(tid: i32, signal: i32) -> i64 {
    if !crate::signal::valid(signal) {
        return -EINVAL;
    }
    if tid as i64 == gettid() {
        if signal != 0 {
            crate::signal::raise_here(signal);
        }
        return 0;
    }
    let handle = {
        let threads = THREADS.lock();
        match threads.iter().find(|r| r.tid == tid) {
            Some(record) => record.handle,
            None if tid == MAIN_TID => 0,
            None => return -ESRCH,
        }
    };
    if signal == 0 {
        return 0;
    }
    let bits = 1u64 << signal;
    // SAFETY: scalar arguments.
    let raw = unsafe {
        if handle != 0 {
            libnode::sys::syscall2(Syscall::ThreadInterrupt, handle as u64, bits)
        } else {
            libnode::sys::syscall2(Syscall::ProcessInterrupt, 0, bits)
        }
    };
    match libnode::sys::status(raw) {
        Ok(_) => 0,
        Err(Error::BadState) => -ESRCH,
        Err(error) => -from_error(error),
    }
}

// ---------------------------------------------------------------------------
// futex
// ---------------------------------------------------------------------------

const FUTEX_WAIT: i32 = 0;
const FUTEX_WAKE: i32 = 1;
const FUTEX_REQUEUE: i32 = 3;
const FUTEX_CMP_REQUEUE: i32 = 4;
const FUTEX_WAIT_BITSET: i32 = 9;
const FUTEX_WAKE_BITSET: i32 = 10;
const FUTEX_PRIVATE_FLAG: i32 = 128;
const FUTEX_CLOCK_REALTIME: i32 = 256;

/// A monotonic deadline from a Linux futex timeout: relative for
/// `FUTEX_WAIT`, absolute on the chosen clock for `FUTEX_WAIT_BITSET`.
/// 0 means none.
unsafe fn deadline(timeout: *const i64, absolute: bool, realtime: bool) -> Result<u64, i64> {
    if timeout.is_null() {
        return Ok(0);
    }
    // SAFETY: the Linux contract: `timeout` points at a timespec.
    let (seconds, nanos) = unsafe { (timeout.read(), timeout.add(1).read()) };
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return Err(-EINVAL);
    }
    let ns = (seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64);
    let now = libnode::clock_ns();
    let deadline = if !absolute {
        now.saturating_add(ns)
    } else if realtime {
        let offset = crate::realtime_ns().saturating_sub(now);
        ns.saturating_sub(offset)
    } else {
        ns
    };
    // A deadline already past still has to report a timeout, not "none".
    Ok(deadline.max(1))
}

/// `futex(uaddr, op, val, timeout_or_val2, uaddr2, val3)`.
///
/// # Safety
/// The Linux contract for the pointer arguments.
pub unsafe fn futex(uaddr: u64, op: i32, val: u32, timeout: u64, uaddr2: u64, val3: u32) -> i64 {
    let realtime = op & FUTEX_CLOCK_REALTIME != 0;
    match op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) {
        command @ (FUTEX_WAIT | FUTEX_WAIT_BITSET) => {
            // SAFETY: forwarded.
            let deadline = match unsafe { deadline(timeout as *const i64, command == FUTEX_WAIT_BITSET, realtime) } {
                Ok(deadline) => deadline,
                Err(errno) => return errno,
            };
            wait(uaddr, val, deadline)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => wake(uaddr, val),
        // Requeueing moves waiters from one word to another without waking
        // them. Waking every waiter on both instead is correct -- futex
        // waiters re-check and wait again -- at the cost of a herd.
        command @ (FUTEX_REQUEUE | FUTEX_CMP_REQUEUE) => {
            if command == FUTEX_CMP_REQUEUE {
                // SAFETY: the Linux contract: `uaddr` is a valid futex word.
                if unsafe { (uaddr as *const u32).read_volatile() } != val3 {
                    return -EAGAIN;
                }
            }
            let woken = wake(uaddr, u32::MAX);
            if woken < 0 {
                return woken;
            }
            let moved = wake(uaddr2, u32::MAX).max(0);
            woken + moved
        }
        _ => -ENOSYS,
    }
}

/// Block while `*uaddr == val`, until `deadline` (monotonic ns, 0 = never).
pub fn wait(uaddr: u64, val: u32, deadline: u64) -> i64 {
    // SAFETY: scalar arguments; the kernel validates the address.
    let raw = unsafe { libnode::sys::syscall3(Syscall::FutexWait, uaddr, val as u64, deadline) };
    match libnode::sys::status(raw) {
        Ok(_) => 0,
        Err(Error::ShouldRetry) => -EAGAIN,
        Err(Error::TimedOut) => -ETIMEDOUT,
        Err(Error::BadAddress) => -EFAULT,
        Err(other) => -from_error(other),
    }
}

/// Wake up to `count` threads blocked on `uaddr`.
pub fn wake(uaddr: u64, count: u32) -> i64 {
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall2(Syscall::FutexWake, uaddr, count as u64) };
    match libnode::sys::status(raw) {
        Ok(woken) => woken as i64,
        Err(Error::BadAddress) => -EFAULT,
        Err(other) => -from_error(other),
    }
}
