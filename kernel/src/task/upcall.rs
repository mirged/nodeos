//! Upcalls: diverting a thread into its own runtime.
//!
//! This is the one mechanism behind asynchronous signals, Ctrl+C and
//! catching your own faults. A process registers an entry point with
//! `upcall_register`. Something with authority over one of its threads raises
//! *interrupt bits* on it (`thread_interrupt`, or `process_interrupt`, which
//! picks a thread). The next time that thread returns to user mode -- from a
//! syscall, or from the timer interrupt that preempted a loop -- the kernel
//! writes an [`UpcallFrame`] holding its registers onto its stack (or its
//! alternate stack) and resumes it at the entry point with a pointer to the
//! frame. The runtime does whatever the bits mean to it and calls
//! `upcall_return(frame)`, which puts the registers back.
//!
//! A thread blocked in the kernel is woken, and its call returns
//! [`Error::Interrupted`] before the upcall runs, so a program waiting for a
//! line of input can still be interrupted.
//!
//! A fault the kernel cannot resolve takes the same path with
//! [`UPCALL_FAULT`], so the runtime can turn it into `SIGSEGV`.
//!
//! The bits mean nothing to the kernel: liblx uses bit `n` for signal `n`.
//! The one policy is the default when nobody is listening: a process with no
//! entry point is ended, with the number of the lowest bit as the signal it
//! died of (exit code `-n`), which is what `SIGKILL` would do.

use alloc::sync::Arc;

use nodeos_abi::types::{UpcallFrame, UPCALL_FAULT, UPCALL_INTERRUPT, UPCALL_SYSCALL};
use nodeos_abi::Error;

use crate::arch::x86_64::trap::TrapFrame;
use crate::mm::{layout, uaccess};
use crate::sched;
use crate::task::{Process, Thread};

/// x86 red zone: the 128 bytes below `rsp` a leaf function may use without
/// moving it. A frame written there would corrupt them.
const RED_ZONE: u64 = 128;

/// Flags userspace may set in `rflags` on `upcall_return`: the arithmetic
/// flags, direction and alignment check. Never IOPL, never IF cleared.
const USER_RFLAGS: u64 = 0x0001 | 0x0004 | 0x0010 | 0x0040 | 0x0080 | 0x0400 | 0x0800 | 0x4_0000;
const RFLAGS_FIXED: u64 = 0x0202; // reserved bit 1, IF
const RFLAGS_TF: u64 = 0x0100;
const RFLAGS_DF: u64 = 0x0400;

fn exit_code_for(bits: u64) -> i64 {
    -(bits.trailing_zeros().min(63) as i64)
}

/// Write an upcall frame for the current thread and point `frame` at the
/// entry. Returns `false` if there is no entry or the frame could not be
/// written (the stack is gone), in which case `frame` is unchanged.
fn divert(frame: &mut TrapFrame, kind: u64, bits: u64, vector: u64, error_code: u64, address: u64) -> bool {
    let Some(process) = sched::current_process() else { return false };
    let entry = process.upcall_entry();
    if entry == 0 {
        return false;
    }
    let Some(thread) = sched::current_thread() else { return false };

    let (base, size) = thread.altstack();
    let on_altstack = size != 0 && frame.rsp >= base && frame.rsp < base.saturating_add(size);
    let top = if size != 0 && !on_altstack { base.saturating_add(size) } else { frame.rsp.wrapping_sub(RED_ZONE) };
    let at = top.wrapping_sub(core::mem::size_of::<UpcallFrame>() as u64) & !15;
    if at >= layout::USER_END || at < 4096 {
        return false;
    }

    let saved = UpcallFrame {
        kind,
        bits,
        vector,
        error_code,
        address,
        rax: frame.rax,
        rbx: frame.rbx,
        rcx: frame.rcx,
        rdx: frame.rdx,
        rsi: frame.rsi,
        rdi: frame.rdi,
        rbp: frame.rbp,
        r8: frame.r8,
        r9: frame.r9,
        r10: frame.r10,
        r11: frame.r11,
        r12: frame.r12,
        r13: frame.r13,
        r14: frame.r14,
        r15: frame.r15,
        rip: frame.rip,
        rflags: frame.rflags,
        rsp: frame.rsp,
        _reserved: 0,
    };
    if uaccess::write_struct(at, &saved).is_err() {
        return false;
    }
    frame.rip = entry;
    frame.rdi = at;
    // As if called: a return-address slot below a 16-byte-aligned frame.
    frame.rsp = at - 8;
    frame.rflags &= !(RFLAGS_DF | RFLAGS_TF);
    true
}

/// On the way back to user mode: deliver pending interrupt bits, if any.
///
/// A thread whose stack cannot take the frame is beyond help: its process
/// ends as if killed by the lowest bit.
pub fn deliver_pending(frame: &mut TrapFrame) {
    if !frame.from_user() {
        return;
    }
    let Some(thread) = sched::current_thread() else { return };
    if !thread.upcall_pending() {
        return;
    }
    let bits = thread.take_upcall();
    if bits == 0 || divert(frame, UPCALL_INTERRUPT, bits, 0, 0, 0) {
        return;
    }
    if let Some(process) = thread.process() {
        process.terminate(exit_code_for(bits));
        sched::schedule();
    }
}

/// The user fault hook (`exception::set_user_fault_handler`): hand a fault
/// the kernel could not resolve to the process's runtime. `false` leaves it
/// to the default, which ends the process.
pub fn user_fault(frame: &mut TrapFrame) -> bool {
    let address = if frame.vector == 14 { crate::arch::x86_64::cpu::read_cr2() } else { 0 };
    let (vector, error_code) = (frame.vector, frame.error_code);
    divert(frame, UPCALL_FAULT, 0, vector, error_code, address)
}

/// A `syscall` instruction outside the process's native range: hand it to
/// the runtime, with the registers as the instruction left them. A process
/// whose runtime cannot take it ends as if by `SIGSYS` (31).
pub fn foreign_syscall(frame: &mut TrapFrame) {
    if divert(frame, UPCALL_SYSCALL, 0, 0, 0, 0) {
        return;
    }
    if let Some(process) = sched::current_process() {
        crate::warn!("process {}: foreign syscall {} with no upcall to take it", process.pid(), frame.rax);
        process.terminate(-31);
        sched::schedule();
    }
}

/// `upcall_return(frame_ptr)`: resume the context saved at `frame_ptr`.
/// Returns the value to leave in `rax`, which is the interrupted context's.
pub fn resume(frame: &mut TrapFrame, at: u64) -> Result<i64, Error> {
    let saved: UpcallFrame = uaccess::read_struct(at)?;
    if saved.rip >= layout::USER_END || saved.rsp >= layout::USER_END {
        return Err(Error::InvalidArgument);
    }
    frame.rbx = saved.rbx;
    frame.rcx = saved.rcx;
    frame.rdx = saved.rdx;
    frame.rsi = saved.rsi;
    frame.rdi = saved.rdi;
    frame.rbp = saved.rbp;
    frame.r8 = saved.r8;
    frame.r9 = saved.r9;
    frame.r10 = saved.r10;
    frame.r11 = saved.r11;
    frame.r12 = saved.r12;
    frame.r13 = saved.r13;
    frame.r14 = saved.r14;
    frame.r15 = saved.r15;
    frame.rip = saved.rip;
    frame.rsp = saved.rsp;
    frame.rflags = (saved.rflags & USER_RFLAGS) | RFLAGS_FIXED;
    // The dispatcher stores the result in `rax`.
    Ok(saved.rax as i64)
}

/// Raise `bits` on `thread`. Without an entry point in its process, the
/// process ends instead. A blocked thread is woken so that its call returns
/// [`Error::Interrupted`].
pub fn interrupt_thread(process: &Arc<Process>, thread: &Arc<Thread>, bits: u64) {
    if bits == 0 {
        return;
    }
    if process.upcall_entry() == 0 {
        end(process, exit_code_for(bits));
        return;
    }
    thread.raise_upcall(bits);
    sched::wake(thread);
}

/// Raise `bits` on `process`, on its first live thread.
pub fn interrupt_process(process: &Arc<Process>, bits: u64) {
    if bits == 0 {
        return;
    }
    if process.upcall_entry() == 0 {
        end(process, exit_code_for(bits));
        return;
    }
    if let Some(thread) = process.first_live_thread() {
        thread.raise_upcall(bits);
        sched::wake(&thread);
    }
}

fn end(process: &Arc<Process>, code: i64) {
    let is_self = sched::current_process().is_some_and(|current| Arc::ptr_eq(&current, process));
    process.terminate(code);
    if is_self {
        // Only a borrow here; the caller's own reference must not outlive
        // this either (see `sys_process_exit`).
        sched::exit_current(code);
    }
}
