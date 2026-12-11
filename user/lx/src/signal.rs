//! Signals: `sigaction`, masks, delivery, faults, `sigaltstack`.
//!
//! The kernel knows nothing about signals. It knows *interrupt bits* and an
//! *upcall* (kernel `task/upcall.rs`): when a bit is raised on a thread, the
//! thread's next return to user mode is diverted to [`__lx_upcall`] with its
//! registers saved in an [`UpcallFrame`], and `upcall_return` resumes it.
//! liblx uses bit `n` for signal `n`, and turns the upcall into Linux signal
//! delivery:
//!
//! ```text
//!   another process:  kill(pid, SIGINT)  -> process_interrupt(child, 1<<2)
//!   the shell:        Ctrl+C             -> process_interrupt(fg,    1<<2)
//!   another thread:   pthread_kill(t, s) -> thread_interrupt(t,      1<<s)
//!   this thread:      raise(s)           -> pending here, no kernel at all
//!   a fault:          *NULL              -> upcall with the exception vector
//! ```
//!
//! **Where handlers run.** Only where the interrupted code holds none of
//! liblx's locks: either in the upcall itself, when the thread was running
//! program code, or on the way out of [`crate::__lx_syscall`], when it was
//! inside liblx. A signal arriving while a thread is in liblx is recorded and
//! the blocking call it was in returns `EINTR` (the kernel ends a blocking
//! call when a bit is raised), so the handler still runs promptly. A handler
//! can therefore call anything a Linux handler may call without deadlocking
//! on liblx itself.
//!
//! **Per-thread state** (mask, pending set, whether the thread is inside
//! liblx) lives in a fixed table of slots found by the thread pointer, with
//! no lock: the upcall may interrupt a thread anywhere.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use libnode::sync::SpinLock;
use nodeos_abi::types::{UpcallFrame, UPCALL_FAULT, UPCALL_SYSCALL};
use nodeos_abi::Syscall;

use crate::errno::*;

pub const SIGKILL: i32 = 9;
pub const SIGSTOP: i32 = 19;
const NSIG: usize = 65;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;
const SA_SIGINFO: u64 = 4;
const SA_RESTART: u64 = 0x1000_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

/// Signals that cannot be blocked, caught or ignored.
const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

/// A signal's bit in a Linux `sigset_t`: signal `n` is bit `n - 1`. (The
/// kernel's interrupt bits are numbered from 0, so signal `n` is bit `n`
/// there; [`upcall_dispatch`] converts.)
fn bit(signal: i32) -> u64 {
    1u64 << (signal - 1)
}

// ---------------------------------------------------------------------------
// Dispositions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Action {
    handler: u64,
    flags: u64,
    mask: u64,
    restorer: u64,
}

const DEFAULT: Action = Action { handler: SIG_DFL, flags: 0, mask: 0, restorer: 0 };

static ACTIONS: SpinLock<[Action; NSIG]> = SpinLock::new([DEFAULT; NSIG]);

/// `rt_sigaction(signal, act, oldact)`, with the kernel's `struct
/// k_sigaction`: handler, flags, restorer, mask.
pub unsafe fn sigaction(signal: i32, new: *const u64, old: *mut u64) -> i64 {
    if !(1..NSIG as i32).contains(&signal) {
        return -EINVAL;
    }
    if !new.is_null() && bit(signal) & UNBLOCKABLE != 0 {
        return -EINVAL;
    }
    let mut actions = ACTIONS.lock();
    let previous = actions[signal as usize];
    if !old.is_null() {
        // SAFETY: the Linux contract: `old` has room for a k_sigaction.
        unsafe {
            old.write(previous.handler);
            old.add(1).write(previous.flags);
            old.add(2).write(previous.restorer);
            old.add(3).write(previous.mask);
        }
    }
    if !new.is_null() {
        // SAFETY: the Linux contract: `new` points at a k_sigaction.
        let action = unsafe {
            Action { handler: new.read(), flags: new.add(1).read(), restorer: new.add(2).read(), mask: new.add(3).read() }
        };
        actions[signal as usize] = action;
    }
    0
}

// ---------------------------------------------------------------------------
// Per-thread state
// ---------------------------------------------------------------------------

pub struct Slot {
    used: AtomicBool,
    /// The thread pointer (`%fs:0`), or 0 for the main thread before musl
    /// has set one up.
    tp: AtomicU64,
    mask: AtomicU64,
    pending: AtomicU64,
    /// How deep this thread is in `__lx_syscall`: non-zero means liblx code
    /// is running and may hold its locks.
    depth: AtomicU32,
    /// `sigaltstack`, as the program last set it.
    alt_sp: AtomicU64,
    alt_size: AtomicU64,
}

#[allow(clippy::declare_interior_mutable_const)]
const FREE: Slot = Slot {
    used: AtomicBool::new(false),
    tp: AtomicU64::new(0),
    mask: AtomicU64::new(0),
    pending: AtomicU64::new(0),
    depth: AtomicU32::new(0),
    alt_sp: AtomicU64::new(0),
    alt_size: AtomicU64::new(0),
};

const SLOTS: usize = 256;
static TABLE: [Slot; SLOTS] = [FREE; SLOTS];
/// What the table holds when it is full: shared, which is wrong only for a
/// program with more than 256 threads.
static OVERFLOW: Slot = FREE;

/// The calling thread's slot, claimed on first use.
fn slot() -> &'static Slot {
    let tp = crate::thread::thread_pointer();
    if let Some(slot) = TABLE.iter().find(|s| s.used.load(Ordering::Acquire) && s.tp.load(Ordering::Acquire) == tp) {
        return slot;
    }
    claim(tp, 0)
}

fn claim(tp: u64, mask: u64) -> &'static Slot {
    for slot in TABLE.iter() {
        if slot.used.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            slot.mask.store(mask, Ordering::Relaxed);
            slot.pending.store(0, Ordering::Relaxed);
            slot.depth.store(0, Ordering::Relaxed);
            slot.alt_sp.store(0, Ordering::Relaxed);
            slot.alt_size.store(0, Ordering::Relaxed);
            slot.tp.store(tp, Ordering::Release);
            return slot;
        }
    }
    &OVERFLOW
}

/// A new thread starts with its creator's mask, as on Linux.
pub fn inherit(tp: u64) {
    let mask = slot().mask.load(Ordering::Relaxed);
    claim(tp, mask);
}

/// The main thread got its thread pointer: move its state to the new key.
pub fn rekey(old: u64, new: u64) {
    if let Some(slot) = TABLE.iter().find(|s| s.used.load(Ordering::Acquire) && s.tp.load(Ordering::Acquire) == old) {
        slot.tp.store(new, Ordering::Release);
    }
}

/// In a forked child: the forking thread (FS base `tp`) is its only one,
/// and it is no longer inside liblx -- it resumes straight into the
/// program -- so its depth starts again at zero.
pub fn after_fork(tp: u64) {
    for slot in TABLE.iter() {
        if slot.used.load(Ordering::Acquire) && slot.tp.load(Ordering::Acquire) == tp {
            slot.depth.store(0, Ordering::Release);
            slot.pending.store(0, Ordering::Release);
        } else {
            slot.used.store(false, Ordering::Release);
        }
    }
}

/// A thread is exiting: free its slot.
pub fn release() {
    let tp = crate::thread::thread_pointer();
    if let Some(slot) = TABLE.iter().find(|s| s.used.load(Ordering::Acquire) && s.tp.load(Ordering::Acquire) == tp) {
        slot.used.store(false, Ordering::Release);
    }
}

/// Entering liblx from musl.
pub fn enter() -> &'static Slot {
    let slot = slot();
    slot.depth.fetch_add(1, Ordering::AcqRel);
    slot
}

/// Leaving liblx: run what arrived meanwhile. Returns whether the call
/// should be restarted: it was interrupted (`EINTR`) and every handler that
/// ran asked for `SA_RESTART`.
pub fn leave(slot: &'static Slot, interrupted: bool) -> bool {
    if slot.depth.fetch_sub(1, Ordering::AcqRel) != 1 {
        return false;
    }
    let outcome = deliver(slot, None);
    interrupted && outcome.ran && outcome.all_restart
}

impl Slot {
    fn deliverable(&self) -> u64 {
        self.pending.load(Ordering::Acquire) & !(self.mask.load(Ordering::Acquire) & !UNBLOCKABLE)
    }
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

struct Outcome {
    ran: bool,
    all_restart: bool,
}

/// Run every pending, unblocked signal on this thread. `context` is the
/// interrupted register state when there is one (delivery from the upcall),
/// which handlers see and may change through their `ucontext_t`.
fn deliver(slot: &'static Slot, mut context: Option<&mut UpcallFrame>) -> Outcome {
    let mut outcome = Outcome { ran: false, all_restart: true };
    loop {
        let ready = slot.deliverable();
        if ready == 0 {
            return outcome;
        }
        let signal = ready.trailing_zeros() as i32 + 1;
        slot.pending.fetch_and(!bit(signal), Ordering::AcqRel);
        let action = ACTIONS.lock()[signal as usize];
        match action.handler {
            SIG_IGN if bit(signal) & UNBLOCKABLE == 0 => {}
            SIG_DFL | SIG_IGN => default_action(signal),
            handler => {
                outcome.ran = true;
                outcome.all_restart &= action.flags & SA_RESTART != 0;
                let info = SigInfo::new(signal, SI_USER, 0);
                run_handler(slot, signal, action, handler, info, context.as_deref_mut());
            }
        }
    }
}

/// What a signal nobody handles does: end the process, or nothing.
fn default_action(signal: i32) {
    match signal {
        // SIGCHLD, SIGCONT, SIGURG, SIGWINCH: ignored.
        17 | 18 | 23 | 28 => {}
        // Stop signals: there is no job control to stop for.
        19..=22 => {}
        _ => die(signal),
    }
}

/// End the process as killed by `signal`: its parent's `wait4` reports that
/// signal, as Linux's would.
pub fn die(signal: i32) -> ! {
    crate::fs::reset_console_mode();
    crate::fs::flush_mirrors();
    libnode::println!("lx: killed by signal {signal}");
    libnode::exit(-signal)
}

const SI_USER: i32 = 0;
const SI_KERNEL: i32 = 0x80;
const SEGV_MAPERR: i32 = 1;
const SEGV_ACCERR: i32 = 2;

/// Linux's `siginfo_t`, 128 bytes: the fields every signal has, and the
/// address of a fault.
#[repr(C)]
struct SigInfo {
    signo: i32,
    errno: i32,
    code: i32,
    _pad: i32,
    /// `si_addr` for a fault; `si_pid`/`si_uid` otherwise.
    address: u64,
    _rest: [u64; 13],
}

impl SigInfo {
    fn new(signal: i32, code: i32, address: u64) -> Self {
        Self { signo: signal, errno: 0, code, _pad: 0, address, _rest: [0; 13] }
    }
}

/// Linux x86-64 `ucontext_t`, as far as handlers read it: the register file
/// (`uc_mcontext.gregs`, at byte 40) and the signal mask (at byte 296).
#[repr(C, align(16))]
struct UContext {
    bytes: [u64; 128],
}

// `gregs` indices.
const REG_R8: usize = 0;
const REG_RDI: usize = 8;
const REG_RSI: usize = 9;
const REG_RBP: usize = 10;
const REG_RBX: usize = 11;
const REG_RDX: usize = 12;
const REG_RAX: usize = 13;
const REG_RCX: usize = 14;
const REG_RSP: usize = 15;
const REG_RIP: usize = 16;
const REG_EFL: usize = 17;
const REG_ERR: usize = 19;
const REG_TRAPNO: usize = 20;
const REG_CR2: usize = 22;
const GREGS: usize = 5; // byte 40, in words
const SIGMASK: usize = 37; // byte 296, in words

impl UContext {
    fn new(frame: Option<&UpcallFrame>, mask: u64) -> Self {
        let mut uc = Self { bytes: [0; 128] };
        if let Some(f) = frame {
            let regs = [f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14, f.r15];
            uc.bytes[GREGS + REG_R8..GREGS + REG_R8 + 8].copy_from_slice(&regs);
            let g = &mut uc.bytes[GREGS..GREGS + 23];
            g[REG_RDI] = f.rdi;
            g[REG_RSI] = f.rsi;
            g[REG_RBP] = f.rbp;
            g[REG_RBX] = f.rbx;
            g[REG_RDX] = f.rdx;
            g[REG_RAX] = f.rax;
            g[REG_RCX] = f.rcx;
            g[REG_RSP] = f.rsp;
            g[REG_RIP] = f.rip;
            g[REG_EFL] = f.rflags;
            g[REG_ERR] = f.error_code;
            g[REG_TRAPNO] = f.vector;
            g[REG_CR2] = f.address;
        }
        uc.bytes[SIGMASK] = mask;
        uc
    }

    /// Copy back what a handler may have changed.
    fn apply(&self, f: &mut UpcallFrame) {
        let g = &self.bytes[GREGS..GREGS + 23];
        [f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14, f.r15] = g[REG_R8..REG_R8 + 8].try_into().unwrap();
        f.rdi = g[REG_RDI];
        f.rsi = g[REG_RSI];
        f.rbp = g[REG_RBP];
        f.rbx = g[REG_RBX];
        f.rdx = g[REG_RDX];
        f.rax = g[REG_RAX];
        f.rcx = g[REG_RCX];
        f.rsp = g[REG_RSP];
        f.rip = g[REG_RIP];
        f.rflags = g[REG_EFL];
    }
}

fn run_handler(
    slot: &'static Slot,
    signal: i32,
    action: Action,
    handler: u64,
    mut info: SigInfo,
    context: Option<&mut UpcallFrame>,
) {
    let old_mask = slot.mask.load(Ordering::Acquire);
    let mut during = old_mask | action.mask;
    if action.flags & SA_NODEFER == 0 {
        during |= bit(signal);
    }
    slot.mask.store(during & !UNBLOCKABLE, Ordering::Release);
    if action.flags & SA_RESETHAND != 0 {
        ACTIONS.lock()[signal as usize] = DEFAULT;
    }
    let mut uc = UContext::new(context.as_deref(), old_mask);
    // A plain handler takes one argument; passing three to it is harmless
    // in the SysV calling convention.
    let _ = SA_SIGINFO;
    // SAFETY: the program installed `handler` with sigaction as a function
    // of this signature.
    let function: extern "C" fn(i32, *mut SigInfo, *mut UContext) = unsafe { core::mem::transmute(handler as usize) };
    function(signal, &mut info, &mut uc);
    if let Some(frame) = context {
        uc.apply(frame);
    }
    // The mask the handler left in its ucontext is the one to return to.
    slot.mask.store(uc.bytes[SIGMASK] & !UNBLOCKABLE, Ordering::Release);
}

/// The signal a CPU exception means.
fn fault_signal(vector: u64) -> i32 {
    match vector {
        0 | 16 | 19 => 8,   // divide error, x87, SIMD: SIGFPE
        6 => 4,             // invalid opcode: SIGILL
        1 | 3 => 5,         // debug, breakpoint: SIGTRAP
        17 => 7,            // alignment check: SIGBUS
        _ => 11,            // page fault, protection, segment: SIGSEGV
    }
}

/// Name where a fatal fault happened: the library and offset, and the
/// library addresses on the stack, which are mostly return addresses -- a
/// rough backtrace, for `addr2line`. A fault while reading the stack ends
/// the report, not the process twice over.
pub(crate) fn report_fault(rip: u64, rsp: u64) {
    static REPORTING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if REPORTING.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some((path, offset)) = crate::mm::describe(rip) {
        libnode::println!("lx: fault: in {path} at {offset:#x}");
    }
    if rsp % 8 != 0 || rsp == 0 {
        return;
    }
    let mut shown = 0;
    for i in 0..512u64 {
        let at = rsp + i * 8;
        // The stack ends somewhere: stop at the first page that is not
        // there, rather than fault in here and report the wrong signal.
        if i == 0 || at % 4096 == 0 {
            // SAFETY: scalar arguments.
            let raw = unsafe { libnode::sys::syscall2(Syscall::MemoryQuery, 0, at & !4095) };
            if libnode::sys::status(raw).is_err() {
                break;
            }
        }
        // SAFETY: a read of the faulting thread's stack, on a page that is
        // mapped; a fault here anyway is caught by REPORTING above.
        let word = unsafe { (at as *const u64).read_volatile() };
        if let Some((path, offset)) = crate::mm::describe(word) {
            libnode::println!("lx: fault:   stack+{:#x}: {path} at {offset:#x}", i * 8);
            shown += 1;
            if shown == 40 {
                break;
            }
        }
    }
}

/// Called by [`__lx_upcall`] with the frame the kernel wrote.
extern "C" fn upcall_dispatch(frame: &mut UpcallFrame) {
    if frame.kind == UPCALL_SYSCALL {
        // A foreign binary's own `syscall` instruction (linux.rs).
        crate::linux::syscall(frame);
        return;
    }
    let slot = slot();
    if frame.kind == UPCALL_FAULT {
        // Synchronous: the faulting instruction runs again on return, so
        // the handler runs now, wherever the thread was, and a fault that
        // nobody handles (or that is blocked) is fatal.
        let signal = fault_signal(frame.vector);
        let action = ACTIONS.lock()[signal as usize];
        if action.handler == SIG_DFL || action.handler == SIG_IGN || slot.mask.load(Ordering::Acquire) & bit(signal) != 0 {
            libnode::println!(
                "lx: fault: vector {} at {:#x}, address {:#x}",
                frame.vector, frame.rip, frame.address
            );
            report_fault(frame.rip, frame.rsp);
            die(signal);
        }
        let code = match (frame.vector, frame.error_code & 1) {
            (14, 0) => SEGV_MAPERR,
            (14, _) => SEGV_ACCERR,
            _ => SI_KERNEL,
        };
        let info = SigInfo::new(signal, code, frame.address);
        run_handler(slot, signal, action, action.handler, info, Some(frame));
        return;
    }
    slot.pending.fetch_or(frame.bits >> 1, Ordering::AcqRel);
    if slot.depth.load(Ordering::Acquire) == 0 {
        deliver(slot, Some(frame));
    }
    // Otherwise the thread is inside liblx: `leave` runs them.
}

// The upcall entry. The kernel calls it with `rdi` = the frame and `rsp`
// just below it, as if by a `call`. Every register is in the frame, so
// nothing needs preserving here except the x87/SSE state, which the kernel
// does not save and the handler may change.
core::arch::global_asm!(
    ".text",
    ".global __lx_upcall",
    ".type __lx_upcall,@function",
    "__lx_upcall:",
    "    push %rbp",
    "    mov %rsp, %rbp",
    "    mov %rdi, %r12",
    "    sub $512, %rsp",
    "    and $-16, %rsp",
    "    fxsave64 (%rsp)",
    "    mov %r12, %rdi",
    "    call {dispatch}",
    "    fxrstor64 (%rsp)",
    "    mov %r12, %rdi",
    "    mov ${ret}, %eax",
    "    syscall",
    "    ud2",
    ".size __lx_upcall, . - __lx_upcall",
    dispatch = sym upcall_dispatch,
    ret = const Syscall::UpcallReturn as u64,
    options(att_syntax),
);

extern "C" {
    fn __lx_upcall();
}

/// Register the upcall entry. Called once, at startup.
pub fn init() {
    // SAFETY: scalar argument: the address of the entry above.
    unsafe { libnode::sys::syscall1(Syscall::UpcallRegister, __lx_upcall as unsafe extern "C" fn() as usize as u64) };
}

// ---------------------------------------------------------------------------
// The syscalls
// ---------------------------------------------------------------------------

const SIG_BLOCK: i32 = 0;
const SIG_UNBLOCK: i32 = 1;
const SIG_SETMASK: i32 = 2;

/// `rt_sigprocmask(how, set, old)`. A signal unblocked here runs as this
/// call returns, on the way out of liblx.
pub unsafe fn sigprocmask(how: i32, set: *const u64, old: *mut u64) -> i64 {
    let slot = slot();
    let current = slot.mask.load(Ordering::Acquire);
    if !old.is_null() {
        // SAFETY: the Linux contract: `old` points at a sigset.
        unsafe { old.write(current) };
    }
    if set.is_null() {
        return 0;
    }
    // SAFETY: the Linux contract: `set` points at a sigset.
    let set = unsafe { set.read() };
    let next = match how {
        SIG_BLOCK => current | set,
        SIG_UNBLOCK => current & !set,
        SIG_SETMASK => set,
        _ => return -EINVAL,
    };
    slot.mask.store(next & !UNBLOCKABLE, Ordering::Release);
    0
}

/// `rt_sigpending(set)`.
pub unsafe fn sigpending(set: *mut u64) -> i64 {
    // SAFETY: the Linux contract: `set` points at a sigset.
    unsafe { set.write(slot().pending.load(Ordering::Acquire)) };
    0
}

/// `rt_sigsuspend(mask)` (and `pause`, with `mask` null): wait, with `mask`
/// in force, until a handler runs. Always `EINTR`, as on Linux.
pub unsafe fn sigsuspend(mask: *const u64) -> i64 {
    let slot = slot();
    let saved = slot.mask.load(Ordering::Acquire);
    if !mask.is_null() {
        // SAFETY: the Linux contract: `mask` points at a sigset.
        slot.mask.store(unsafe { mask.read() } & !UNBLOCKABLE, Ordering::Release);
    }
    static NEVER: AtomicU64 = AtomicU64::new(0);
    while slot.deliverable() == 0 {
        // Sleeps until the kernel interrupts the thread; the upcall then
        // records the signal in `pending` and this returns EINTR.
        crate::thread::wait(&NEVER as *const AtomicU64 as u64, 0, 0);
    }
    // Run them under the temporary mask -- the one that let them through --
    // and only then put the old one back.
    deliver(slot, None);
    slot.mask.store(saved, Ordering::Release);
    -EINTR
}

/// `sigaltstack(new, old)`, `stack_t` being `{ sp, flags, size }`.
pub unsafe fn sigaltstack(new: *const u64, old: *mut u64) -> i64 {
    const SS_ONSTACK: u64 = 1;
    const SS_DISABLE: u64 = 2;
    const MINSIGSTKSZ: u64 = 2048;
    let slot = slot();
    if !old.is_null() {
        let (sp, size) = (slot.alt_sp.load(Ordering::Relaxed), slot.alt_size.load(Ordering::Relaxed));
        let here = &slot as *const _ as u64;
        let flags = if size == 0 {
            SS_DISABLE
        } else if (sp..sp + size).contains(&here) {
            SS_ONSTACK
        } else {
            0
        };
        // SAFETY: the Linux contract: `old` points at a stack_t.
        unsafe {
            old.write(sp);
            old.add(1).write(flags);
            old.add(2).write(size);
        }
    }
    if new.is_null() {
        return 0;
    }
    // SAFETY: the Linux contract: `new` points at a stack_t.
    let (sp, flags, size) = unsafe { (new.read(), new.add(1).read() & 0xffff_ffff, new.add(2).read()) };
    let (sp, size) = if flags & SS_DISABLE != 0 {
        (0, 0)
    } else if size < MINSIGSTKSZ {
        return -ENOMEM;
    } else {
        (sp, size)
    };
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall2(Syscall::ThreadSetAltStack, sp, size) };
    if let Err(error) = libnode::sys::status(raw) {
        return -from_error(error);
    }
    slot.alt_sp.store(sp, Ordering::Relaxed);
    slot.alt_size.store(size, Ordering::Relaxed);
    0
}

/// A signal for this thread: pending here, delivered on the way out.
/// Take the signals pending on this thread without running anything: for a
/// process that passes them on (`spawn::execve`). `SIGCHLD` is its own.
pub fn take_pending() -> Vec<i32> {
    let slot = slot();
    let pending = slot.pending.swap(0, Ordering::AcqRel);
    (1..NSIG as i32).filter(|signal| pending & bit(*signal) != 0 && *signal != 17).collect()
}

pub fn raise_here(signal: i32) {
    slot().pending.fetch_or(bit(signal), Ordering::AcqRel);
}

/// A signal for this whole process. Linux picks any thread that does not
/// block it; this one is as good as any.
pub fn raise_process(signal: i32) {
    raise_here(signal)
}

/// Whether `signal` is a number `kill` accepts.
pub fn valid(signal: i32) -> bool {
    (0..NSIG as i32).contains(&signal)
}
