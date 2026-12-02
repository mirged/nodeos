//! Running unmodified Linux binaries: their own `syscall` instructions.
//!
//! A program linked against musl and liblx never executes `syscall`; musl
//! calls [`crate::__lx_syscall`]. A Linux binary built elsewhere -- static
//! glibc, Go -- executes the instruction itself, with Linux numbers. The
//! `linux` loader (user/lx/linux/linux.c) maps such a binary into its own
//! process and calls [`__lx_enter_linux`], which tells the kernel that only
//! this image's code makes NodeOS syscalls (`process_set_native_range`).
//! From then on a `syscall` anywhere else reaches liblx as an upcall
//! (`UPCALL_SYSCALL`), and [`syscall`] answers it with the same dispatcher
//! musl's calls go through, then resumes the program after the instruction.
//!
//! Two things differ from musl programs:
//!
//! * **The thread pointer.** musl keeps it at `%fs:0`, so liblx reads that.
//!   glibc does too, but Go does not, so in Linux mode liblx asks the kernel
//!   for the thread's FS base instead ([`fs_base`]).
//! * **`clone`.** glibc and Go call it raw: the child continues after the
//!   `syscall` instruction with the parent's registers, `rax = 0` and a new
//!   stack. liblx copies the parent's frame onto the child's stack and starts
//!   a NodeOS thread whose first act is `upcall_return` on that copy.

use core::sync::atomic::{AtomicBool, Ordering};

use libnode::sync::SpinLock;
use nodeos_abi::types::UpcallFrame;
use nodeos_abi::Syscall;

use crate::errno::*;

static LINUX_MODE: AtomicBool = AtomicBool::new(false);
/// The program's path, for `readlink("/proc/self/exe")` and `AT_EXECFN`.
static EXE: SpinLock<alloc::string::String> = SpinLock::new(alloc::string::String::new());

/// Whether this process is running a foreign Linux binary.
pub fn active() -> bool {
    LINUX_MODE.load(Ordering::Acquire)
}

/// The calling thread's FS base, from the kernel.
pub fn fs_base() -> u64 {
    // SAFETY: takes no arguments.
    unsafe { libnode::sys::syscall0(Syscall::ThreadGetFsBase) as u64 }
}

/// The path `/proc/self/exe` names.
pub fn exe() -> alloc::string::String {
    EXE.lock().clone()
}

extern "C" {
    static __text_start: u8;
    static __text_end: u8;
}

/// Hand the process to a Linux binary: `entry` with the stack `sp` the
/// loader built. Never returns.
///
/// # Safety
/// `entry` and `sp` must be a mapped Linux program and its initial stack.
#[no_mangle]
pub unsafe extern "C" fn __lx_enter_linux(entry: u64, sp: u64, exe: *const u8) -> ! {
    // SAFETY: the loader passes a NUL-terminated path.
    if let Ok(path) = unsafe { core::ffi::CStr::from_ptr(exe.cast()) }.to_str() {
        // Absolute, as the kernel's link is: glibc asserts it.
        *EXE.lock() = crate::fs::absolute(path).unwrap_or_else(|_| alloc::string::String::from(path));
    }
    LINUX_MODE.store(true, Ordering::Release);
    // SAFETY: the linker script defines both bounds of this image's text.
    let (start, end) = unsafe { (&__text_start as *const u8 as u64, &__text_end as *const u8 as u64) };
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall2(Syscall::ProcessSetNativeRange, start, end) };
    if libnode::sys::status(raw).is_err() {
        libnode::println!("lx: linux: the kernel refused the native range");
        crate::exit(126);
    }
    // SAFETY: the Linux process ABI at entry: `rsp` at argc, `rdx` the
    // dynamic linker's finaliser (none), every other register unspecified.
    unsafe {
        core::arch::asm!(
            "mov rsp, {sp}",
            "xor ebp, ebp",
            "xor edx, edx",
            "jmp {entry}",
            sp = in(reg) sp,
            entry = in(reg) entry,
            options(noreturn),
        )
    }
}

/// Answer a Linux program's `syscall` (the upcall's frame).
pub fn syscall(frame: &mut UpcallFrame) {
    let n = frame.rax as i64;
    loop {
        let slot = crate::signal::enter();
        let result = match n {
            nr::CLONE => clone(frame),
            // glibc tries clone3 first and falls back on ENOSYS.
            nr::CLONE3 | nr::FORK | nr::VFORK => -ENOSYS,
            // SAFETY: the arguments are the program's, with the meaning the
            // Linux ABI gives them, exactly as musl would have passed them.
            _ => unsafe {
                crate::dispatch(
                    n,
                    frame.rdi as i64,
                    frame.rsi as i64,
                    frame.rdx as i64,
                    frame.r10 as i64,
                    frame.r8 as i64,
                    frame.r9 as i64,
                )
            },
        };
        let restart = crate::signal::leave(slot, result == -EINTR);
        if !(restart && crate::restartable(n)) {
            frame.rax = result as u64;
            return;
        }
    }
}

mod nr {
    pub const CLONE: i64 = 56;
    pub const FORK: i64 = 57;
    pub const VFORK: i64 = 58;
    pub const CLONE3: i64 = 435;
}

const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;

// A thread made by a raw `clone` starts here, with `rsp` at a copy of its
// parent's frame (FS base in `_reserved`). It sets the FS base and resumes
// the frame: the child returns from `clone` with 0, on its own stack.
core::arch::global_asm!(
    ".text",
    ".global __lx_clone_child",
    ".type __lx_clone_child,@function",
    "__lx_clone_child:",
    "    xor %edi, %edi",
    "    mov {fs}(%rsp), %rsi",
    "    mov ${set_fs}, %eax",
    "    syscall",
    "    mov %rsp, %rdi",
    "    mov ${ret}, %eax",
    "    syscall",
    "    ud2",
    ".size __lx_clone_child, . - __lx_clone_child",
    fs = const core::mem::offset_of!(UpcallFrame, _reserved),
    set_fs = const Syscall::ThreadSetFsBase as u64,
    ret = const Syscall::UpcallReturn as u64,
    options(att_syntax),
);

extern "C" {
    fn __lx_clone_child();
}

/// `clone(flags, stack, parent_tid, child_tid, tls)`, raw.
fn clone(frame: &UpcallFrame) -> i64 {
    let (flags, stack, ptid, ctid, tls) = (frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8);
    if flags & CLONE_THREAD == 0 || stack == 0 {
        // A process copy (fork) needs K4/K6; vfork is not done for foreign
        // binaries yet.
        return -ENOSYS;
    }
    let fs = if flags & CLONE_SETTLS != 0 { tls } else { fs_base() };
    let mut child = *frame;
    child.rax = 0;
    child.rsp = stack;
    child._reserved = fs;
    let at = (stack - core::mem::size_of::<UpcallFrame>() as u64 - 64) & !15;
    // SAFETY: `stack` is the new thread's, by the clone contract, and nothing
    // runs on it yet.
    unsafe { (at as *mut UpcallFrame).write(child) };
    crate::thread::spawn_raw(
        __lx_clone_child as unsafe extern "C" fn() as usize as u64,
        at,
        fs,
        if flags & CLONE_PARENT_SETTID != 0 { ptid } else { 0 },
        if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
    )
}
