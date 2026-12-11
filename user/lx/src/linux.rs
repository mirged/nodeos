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

/// How many CPUs the kernel runs.
pub fn cpu_count() -> usize {
    // SAFETY: takes no arguments.
    let raw = unsafe { libnode::sys::syscall0(Syscall::CpuCount) };
    (raw.max(1) as usize).min(64)
}

/// Where a Linux binary's system directories live on NodeOS.
pub const ROOT: &str = "/system/linux";

/// The top-level directories of a Linux system that live under [`ROOT`]
/// (`/lib`, `/usr`, `/etc` ...). Everything else -- `/home`, `/system`,
/// `/proc`, `/dev`, `/tmp` -- is NodeOS's own.
const MAPPED: &[&str] = &["bin", "etc", "lib", "lib32", "lib64", "libx32", "opt", "sbin", "srv", "usr", "var"];

/// In Linux mode, `/usr/lib/x.so` is `/system/linux/usr/lib/x.so`: the
/// program's dynamic linker and libraries find their files where Linux keeps
/// them. `path` is absolute and normalised.
pub fn map_path(path: alloc::string::String) -> alloc::string::String {
    if !active() {
        return path;
    }
    let first = path[1..].split('/').next().unwrap_or("");
    if MAPPED.contains(&first) {
        alloc::format!("{ROOT}{path}")
    } else {
        path
    }
}

/// The Linux path a mapped NodeOS path stands for, for files liblx makes up
/// itself (`/etc/passwd`, `/etc/resolv.conf`).
pub fn unmap_path(path: &str) -> &str {
    match path.strip_prefix(ROOT) {
        Some(rest) if active() && rest.starts_with('/') => rest,
        _ => path,
    }
}

/// Files a Linux program reads about the machine and its user, made up
/// here: there is no procfs or sysfs, and no user database.
pub fn synthetic_file(path: &str) -> Option<alloc::string::String> {
    use alloc::string::String;
    let cpus = cpu_count();
    Some(match path {
        "/sys/devices/system/cpu/online" | "/sys/devices/system/cpu/possible" | "/sys/devices/system/cpu/present" => {
            if cpus == 1 { String::from("0\n") } else { alloc::format!("0-{}\n", cpus - 1) }
        }
        "/proc/cpuinfo" => {
            // One package of `cpus` cores, one thread each: programs size
            // their thread pools from "cpu cores" and "siblings".
            let flags = cpu_flags();
            let mut out = String::new();
            for cpu in 0..cpus {
                out.push_str(&alloc::format!(
                    "processor\t: {cpu}\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel\t\t: 0\nmodel name\t: NodeOS x86-64 \
                     processor\ncpu MHz\t\t: 2000.000\nphysical id\t: 0\nsiblings\t: {cpus}\ncore id\t\t: {cpu}\n\
                     cpu cores\t: {cpus}\napicid\t\t: {cpu}\nflags\t\t: {flags}\n\n"
                ));
            }
            out
        }
        "/proc/meminfo" => {
            let (total, free) = (crate::memory_stat(0) >> 10, crate::memory_stat(1) >> 10);
            alloc::format!("MemTotal:       {total} kB\nMemFree:        {free} kB\nMemAvailable:   {free} kB\n")
        }
        "/proc/self/status" => alloc::format!("Name:\t{}\nState:\tR (running)\nPid:\t2\nPPid:\t1\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t{}\n",
            exe().rsplit('/').next().unwrap_or("linux"), crate::thread::live()),
        // The clock since boot; the idle time is what was not spent
        // running anything liblx can see, which is all of it.
        "/proc/uptime" => {
            let centis = libnode::clock_ns() / 10_000_000;
            alloc::format!("{}.{:02} {}.{:02}\n", centis / 100, centis % 100, centis * cpus as u64 / 100, centis % 100)
        }
        // No run queue is visible from here: no load to report.
        "/proc/loadavg" => alloc::format!("0.00 0.00 0.00 1/{} {}\n", crate::thread::live(), crate::pid()),
        // Per-CPU time in USER_HZ (100 a second). NodeOS does not tell a
        // process how busy each CPU has been, so the time since boot is
        // all idle: meters show the machine at rest rather than invent load.
        "/proc/stat" => {
            let ticks = libnode::clock_ns() / 10_000_000;
            let boot = (crate::realtime_ns() - libnode::clock_ns()) / 1_000_000_000;
            let mut out = alloc::format!("cpu  0 0 0 {} 0 0 0 0 0 0\n", ticks * cpus as u64);
            for cpu in 0..cpus {
                out.push_str(&alloc::format!("cpu{cpu} 0 0 0 {ticks} 0 0 0 0 0 0\n"));
            }
            out.push_str(&alloc::format!("intr 0\nctxt 0\nbtime {boot}\nprocesses 1\nprocs_running 1\nprocs_blocked 0\n"));
            out
        }
        // The interfaces, without counters: the network service keeps none
        // a process can read.
        "/proc/net/dev" => String::from(
            "Inter-|   Receive                                                |  Transmit\n \
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
             lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n  \
             eth0:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n",
        ),
        "/proc/version" => String::from("Linux version 6.1.0-nodeos (nodeos) #1 SMP\n"),
        // uid 0 is the only user; its home is /home, where NodeOS keeps
        // the user's files.
        "/etc/passwd" => String::from("root:x:0:0:NodeOS user:/home:/bin/sh\n"),
        "/etc/group" => String::from("root:x:0:\n"),
        _ => return None,
    })
}

/// The `/proc/cpuinfo` flags this CPU has, from `cpuid`.
fn cpu_flags() -> alloc::string::String {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let (leaf1, leaf7) = (__cpuid(1), __cpuid_count(7, 0));
    let mut flags = alloc::string::String::from("fpu tsc cx8 cmov mmx fxsr sse sse2 syscall nx lm");
    let bits: [(u32, u32, &str); 15] = [
        (leaf1.ecx, 0, "pni"),
        (leaf1.ecx, 1, "pclmulqdq"),
        (leaf1.ecx, 9, "ssse3"),
        (leaf1.ecx, 12, "fma"),
        (leaf1.ecx, 13, "cx16"),
        (leaf1.ecx, 19, "sse4_1"),
        (leaf1.ecx, 20, "sse4_2"),
        (leaf1.ecx, 22, "movbe"),
        (leaf1.ecx, 23, "popcnt"),
        (leaf1.ecx, 25, "aes"),
        (leaf1.ecx, 28, "avx"),
        (leaf1.ecx, 29, "f16c"),
        (leaf7.ebx, 3, "bmi1"),
        (leaf7.ebx, 5, "avx2"),
        (leaf7.ebx, 8, "bmi2"),
    ];
    for (register, bit, name) in bits {
        if register & (1 << bit) != 0 {
            flags.push(' ');
            flags.push_str(name);
        }
    }
    flags
}

/// Answer a Linux program's `syscall` (the upcall's frame).
pub fn syscall(frame: &mut UpcallFrame) {
    let n = frame.rax as i64;
    let tracing = crate::TRACE.load(core::sync::atomic::Ordering::Relaxed);
    // A program aborting itself (glibc's abort after a failed check):
    // where it was, for the record, before its own handlers run.
    const SIGABRT: u64 = 6;
    let abort = match n {
        62 | 200 => frame.rsi == SIGABRT,
        234 => frame.rdx == SIGABRT,
        _ => false,
    };
    if crate::STATS.load(core::sync::atomic::Ordering::Relaxed) {
        crate::stats::count(n);
    }
    if abort {
        libnode::println!("lx: abort: from {:#x}", frame.rip);
        crate::signal::report_fault(frame.rip, frame.rsp);
    }
    if tracing {
        // The path, for calls that take one.
        let path = match n {
            2 | 4 | 6 | 21 | 59 | 83 | 84 | 87 | 89 => frame.rdi,
            257 | 262 | 263 | 267 | 269 | 280 => frame.rsi,
            _ => 0,
        };
        if path != 0 {
            // SAFETY: the Linux contract: a NUL-terminated string. A bad
            // pointer faults, as the call itself would have.
            let bytes = unsafe { core::ffi::CStr::from_ptr(path as *const core::ffi::c_char) }.to_bytes();
            libnode::println!(
                "lx: trace: [{}] {n} path {}",
                crate::thread::gettid(),
                core::str::from_utf8(bytes).unwrap_or("?")
            );
        }
        libnode::println!(
            "lx: trace: [{}] {n} ({:#x}, {:#x}, {:#x}, {:#x})",
            crate::thread::gettid(),
            frame.rdi,
            frame.rsi,
            frame.rdx,
            frame.r10
        );
    }
    loop {
        let slot = crate::signal::enter();
        let result = match n {
            nr::CLONE => clone(frame),
            // A copy serves for both: vfork's sharing is a promise the
            // child keeps by exec'ing, which a copy keeps too.
            nr::FORK | nr::VFORK => crate::fork::fork(frame, 0, 0),
            // glibc tries clone3 first and falls back on ENOSYS.
            nr::CLONE3 => -ENOSYS,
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
        if tracing {
            libnode::println!("lx: trace: [{}] {n} -> {result:#x}", crate::thread::gettid());
        }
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
    if flags & CLONE_THREAD == 0 {
        // A process: glibc's fork (no stack), or its posix_spawn's
        // clone(CLONE_VM|CLONE_VFORK) on a stack of its own. Both become a
        // copy (fork.rs); the vfork child resumes on its stack.
        const CLONE_VM: u64 = 0x100;
        const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
        let child_stack = if flags & CLONE_VM != 0 { stack } else { 0 };
        let settid = if flags & CLONE_CHILD_SETTID != 0 { ctid } else { 0 };
        let pid = crate::fork::fork(frame, child_stack, settid);
        if pid > 0 && flags & CLONE_PARENT_SETTID != 0 && ptid != 0 {
            // SAFETY: the clone contract: `ptid` is the parent's tid word.
            unsafe { (ptid as *mut i32).write_volatile(pid as i32) };
        }
        return pid;
    }
    if stack == 0 {
        return -EINVAL;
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
