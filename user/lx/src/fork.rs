//! `fork`: a copy of this process, built in userspace (docs/MUSL.md, phase 4).
//!
//! ```text
//!   parent (in the upcall for glibc's clone/fork)
//!     process_create                     an empty child
//!     write STATE: the frame (rax = 0),  read back by the child
//!       its pid, the FS base
//!     reopen every open file             so each process closes its own node
//!     process_clone_into(child)  ------> the child: a copy of the memory, the
//!                                        same handles at the same values
//!     thread_create(child, __lx_fork_child)
//!                                        child: liblx forgets what was the
//!                                        parent's alone (its other threads, its
//!                                        children, the programs it serves), then
//!                                        upcall_return(STATE.frame): glibc's
//!                                        clone returns 0 in the child
//!     remember the child for wait4
//!     return its pid
//! ```
//!
//! What is shared after a fork is what the kernel shares: channels, so the
//! console, the filesystem session and pipes (`pipe.rs`) work from both
//! sides, and a pipe reaches end of file only when both have closed it.

use core::sync::atomic::{AtomicBool, Ordering};

use nodeos_abi::types::UpcallFrame;
use nodeos_abi::Syscall;

use crate::errno::*;

/// What the child reads, in its copy of memory, to resume.
#[repr(C, align(16))]
struct State {
    frame: UpcallFrame,
    pid: i64,
    parent: i64,
    /// The parent's handle to the child, which the child holds a copy of.
    child_handle: u64,
    /// `CLONE_CHILD_SETTID`'s address, or 0.
    ctid: u64,
}

/// Written by the parent before the clone and only read by the child after
/// it: never touched by two threads of one process at once (`FORKING`).
static mut STATE: core::mem::MaybeUninit<State> = core::mem::MaybeUninit::uninit();
/// One fork at a time. Not a lock: the child would inherit it held.
static FORKING: AtomicBool = AtomicBool::new(false);

const STACK_SIZE: usize = 64 * 1024;
/// The stack the child's first thread runs liblx's fixups on, before it
/// resumes on the program's own stack.
#[repr(C, align(16))]
struct Stack([u8; STACK_SIZE]);
static mut STACK: Stack = Stack([0; STACK_SIZE]);

// The child's first thread: liblx's fixups on `STACK`, then resume the
// frame they return (`__lx_clone_child` sets the FS base and returns into
// the program).
core::arch::global_asm!(
    ".text",
    ".global __lx_fork_child",
    ".type __lx_fork_child,@function",
    "__lx_fork_child:",
    "    lea {stack}(%rip), %rsp",
    "    add ${size}, %rsp",
    "    call {setup}",
    "    mov %rax, %rsp",
    "    jmp __lx_clone_child",
    ".size __lx_fork_child, . - __lx_fork_child",
    stack = sym STACK,
    size = const STACK_SIZE,
    setup = sym child_setup,
    options(att_syntax),
);

extern "C" {
    fn __lx_fork_child();
}

fn close(handle: u64) {
    // SAFETY: scalar argument.
    unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, handle) };
}

/// Fork, resuming the child from `frame` with `rax = 0` (on `stack`, when
/// not 0). Returns the child's pid, or `-errno`.
pub fn fork(frame: &UpcallFrame, stack: u64, ctid: u64) -> i64 {
    if FORKING.swap(true, Ordering::AcqRel) {
        return -EAGAIN;
    }
    let result = fork_locked(frame, stack, ctid);
    FORKING.store(false, Ordering::Release);
    result
}

fn fork_locked(frame: &UpcallFrame, stack: u64, ctid: u64) -> i64 {
    let name = b"fork";
    // Every class this process holds: the kernel grants no more.
    // SAFETY: the name is a live buffer of the given length.
    let raw = unsafe { libnode::sys::syscall3(Syscall::ProcessCreate, name.as_ptr() as u64, name.len() as u64, u32::MAX as u64) };
    let child = match libnode::sys::status(raw) {
        Ok(handle) => handle as u64,
        Err(error) => return -from_error(error),
    };

    let pid = crate::spawn::new_pid();
    let mut resume = *frame;
    resume.rax = 0;
    if stack != 0 {
        resume.rsp = stack;
    }
    resume._reserved = crate::linux::fs_base();
    // SAFETY: only this thread writes STATE (FORKING is held), and nothing
    // reads it in this process.
    unsafe {
        (*core::ptr::addr_of_mut!(STATE)).write(State {
            frame: resume,
            pid: pid as i64,
            parent: crate::pid(),
            child_handle: child,
            ctid,
        });
    }

    let reopened = crate::fs::fork_prepare();
    // SAFETY: scalar argument.
    let raw = unsafe { libnode::sys::syscall1(Syscall::ProcessCloneInto, child) };
    crate::fs::fork_finish(reopened);
    if let Err(error) = libnode::sys::status(raw) {
        close(child);
        return -from_error(error);
    }

    // The thread's stack is set by `__lx_fork_child` itself.
    // SAFETY: scalar arguments; a null parameter block means the default class.
    let raw = unsafe { libnode::sys::syscall4(Syscall::ThreadCreate, child, __lx_fork_child as unsafe extern "C" fn() as usize as u64, 0, 0) };
    match libnode::sys::status(raw) {
        Ok(thread) => close(thread as u64),
        Err(error) => {
            // SAFETY: scalar arguments; the child never ran.
            unsafe { libnode::sys::syscall2(Syscall::ProcessKill, child, 1) };
            close(child);
            return -from_error(error);
        }
    }
    crate::spawn::add_forked(pid, child as u32);
    pid as i64
}

/// The child's first code: make liblx's state this process's, and return
/// the frame to resume.
extern "C" fn child_setup() -> *const UpcallFrame {
    // SAFETY: the parent wrote STATE before the clone; this is the child's
    // copy, and only this thread is running.
    let state = unsafe { (*core::ptr::addr_of!(STATE)).assume_init_ref() };
    let tp = state.frame._reserved;
    // The FS base first: liblx finds the thread's records by it.
    // SAFETY: scalar arguments; 0 is the calling thread.
    unsafe { libnode::sys::syscall2(Syscall::ThreadSetFsBase, 0, tp) };
    crate::set_pid(state.pid, state.parent);
    // The copy of the parent's handle to this process stays open: it is
    // what keeps this process alive. A thread holds its process only
    // weakly, so without a handle of its own (`process_start` gives every
    // other process one) the child would be freed under its running thread
    // the moment the parent exits -- which is exactly what `daemon()` does.
    // Exit breaks the cycle by clearing the handle table.
    let _ = state.child_handle;
    crate::thread::after_fork(tp);
    crate::signal::after_fork(tp);
    crate::spawn::after_fork();
    crate::relay::after_fork();
    crate::fs::after_fork();
    if state.ctid != 0 {
        // SAFETY: the clone contract: `ctid` is the child's tid word.
        unsafe { (state.ctid as *mut i32).write_volatile(crate::thread::gettid() as i32) };
    }
    FORKING.store(false, Ordering::Release);
    &state.frame
}
