//! # liblx -- a Linux personality for C programs on NodeOS
//!
//! musl, built with the overlay in `user/lx/musl/`, never executes a
//! `syscall` instruction. Every Linux syscall it would have made arrives here
//! instead, as an ordinary call to [`__lx_syscall`] with the Linux number and
//! the Linux arguments, and is answered in-process with the handles this
//! program was given: the console channel becomes descriptors 0-2, the
//! filesystem channel becomes `open`, memory objects become `mmap`.
//!
//! ```text
//!   C program  --printf-->  musl  --__lx_syscall(SYS_writev)-->  liblx
//!                                                                  |
//!                               CONSOLE_WRITE_TEXT on channel 0 <--+
//! ```
//!
//! liblx holds no authority of its own. It can do exactly what the handles in
//! the bootstrap message allow, which is what keeps "what can this program
//! do?" answerable on NodeOS even for code written for Linux.
//!
//! Threads are NodeOS threads in this process (see `thread.rs`), so the
//! state below is guarded by spin locks that may be contended; they yield
//! while they wait. See docs/MUSL.md for what is still missing.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

mod errno;
mod fork;
mod fs;
mod linux;
mod unix;
mod wl;
mod mm;
mod native;
mod net;
mod pipe;
mod pty;
mod stream;
mod relay;
mod signal;
mod spawn;
mod start;
mod sysnames;
mod thread;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use nodeos_abi::Syscall;

use errno::*;

/// Linux x86-64 syscall numbers that liblx answers.
#[allow(missing_docs)]
mod nr {
    pub const READ: i64 = 0;
    pub const WRITE: i64 = 1;
    pub const OPEN: i64 = 2;
    pub const CLOSE: i64 = 3;
    pub const STAT: i64 = 4;
    pub const FSTAT: i64 = 5;
    pub const LSTAT: i64 = 6;
    pub const POLL: i64 = 7;
    pub const PIPE: i64 = 22;
    pub const LSEEK: i64 = 8;
    pub const MMAP: i64 = 9;
    pub const MPROTECT: i64 = 10;
    pub const MUNMAP: i64 = 11;
    pub const BRK: i64 = 12;
    pub const RT_SIGACTION: i64 = 13;
    pub const RT_SIGPROCMASK: i64 = 14;
    pub const PAUSE: i64 = 34;
    pub const RT_SIGPENDING: i64 = 127;
    pub const RT_SIGSUSPEND: i64 = 130;
    pub const MINCORE: i64 = 27;
    pub const FLOCK: i64 = 73;
    pub const UTIMENSAT: i64 = 280;
    pub const INOTIFY_INIT: i64 = 253;
    pub const INOTIFY_ADD_WATCH: i64 = 254;
    pub const INOTIFY_RM_WATCH: i64 = 255;
    pub const INOTIFY_INIT1: i64 = 294;
    pub const GETRESUID: i64 = 118;
    pub const GETRESGID: i64 = 120;
    pub const STATFS: i64 = 137;
    pub const FSTATFS: i64 = 138;
    pub const GETPRIORITY: i64 = 140;
    pub const SETPRIORITY: i64 = 141;
    pub const SCHED_SETPARAM: i64 = 142;
    pub const SCHED_GETPARAM: i64 = 143;
    pub const SCHED_SETSCHEDULER: i64 = 144;
    pub const SCHED_GETSCHEDULER: i64 = 145;
    pub const SCHED_GET_PRIORITY_MAX: i64 = 146;
    pub const SCHED_GET_PRIORITY_MIN: i64 = 147;
    pub const MLOCK: i64 = 149;
    pub const MUNLOCK: i64 = 150;
    pub const PRCTL: i64 = 157;
    pub const SCHED_SETAFFINITY: i64 = 203;
    pub const SCHED_GETAFFINITY: i64 = 204;
    pub const FADVISE64: i64 = 221;
    pub const FALLOCATE: i64 = 285;
    pub const MEMFD_CREATE: i64 = 319;
    pub const EPOLL_CREATE: i64 = 213;
    pub const EPOLL_WAIT: i64 = 232;
    pub const EPOLL_CTL: i64 = 233;
    pub const EPOLL_PWAIT: i64 = 281;
    pub const EVENTFD: i64 = 284;
    pub const EVENTFD2: i64 = 290;
    pub const EPOLL_CREATE1: i64 = 291;
    pub const IOCTL: i64 = 16;
    pub const PREAD64: i64 = 17;
    pub const PWRITE64: i64 = 18;
    pub const READV: i64 = 19;
    pub const WRITEV: i64 = 20;
    pub const ACCESS: i64 = 21;
    pub const SCHED_YIELD: i64 = 24;
    pub const MREMAP: i64 = 25;
    pub const MADVISE: i64 = 28;
    pub const DUP: i64 = 32;
    pub const DUP2: i64 = 33;
    pub const NANOSLEEP: i64 = 35;
    pub const GETPID: i64 = 39;
    pub const SOCKET: i64 = 41;
    pub const CONNECT: i64 = 42;
    pub const ACCEPT: i64 = 43;
    pub const SENDTO: i64 = 44;
    pub const RECVFROM: i64 = 45;
    pub const SENDMSG: i64 = 46;
    pub const RECVMSG: i64 = 47;
    pub const SHUTDOWN: i64 = 48;
    pub const BIND: i64 = 49;
    pub const LISTEN: i64 = 50;
    pub const GETSOCKNAME: i64 = 51;
    pub const GETPEERNAME: i64 = 52;
    pub const SOCKETPAIR: i64 = 53;
    pub const SETSOCKOPT: i64 = 54;
    pub const GETSOCKOPT: i64 = 55;
    pub const CLONE: i64 = 56;
    pub const FORK: i64 = 57;
    pub const VFORK: i64 = 58;
    pub const EXECVE: i64 = 59;
    pub const EXIT: i64 = 60;
    pub const WAIT4: i64 = 61;
    pub const KILL: i64 = 62;
    pub const UNAME: i64 = 63;
    pub const FCNTL: i64 = 72;
    pub const FSYNC: i64 = 74;
    pub const FDATASYNC: i64 = 75;
    pub const SYNC: i64 = 162;
    pub const FTRUNCATE: i64 = 77;
    pub const GETCWD: i64 = 79;
    pub const CHDIR: i64 = 80;
    pub const RENAME: i64 = 82;
    pub const MKDIR: i64 = 83;
    pub const RMDIR: i64 = 84;
    pub const UNLINK: i64 = 87;
    pub const READLINK: i64 = 89;
    pub const CHMOD: i64 = 90;
    pub const FCHMOD: i64 = 91;
    pub const UMASK: i64 = 95;
    pub const GETTIMEOFDAY: i64 = 96;
    pub const GETRLIMIT: i64 = 97;
    pub const GETRUSAGE: i64 = 98;
    pub const SYSINFO: i64 = 99;
    pub const GETUID: i64 = 102;
    pub const GETGID: i64 = 104;
    pub const SETUID: i64 = 105;
    pub const SETGID: i64 = 106;
    pub const GETEUID: i64 = 107;
    pub const GETEGID: i64 = 108;
    pub const GETPPID: i64 = 110;
    pub const GETPGRP: i64 = 111;
    pub const SETFSUID: i64 = 122;
    pub const SETFSGID: i64 = 123;
    pub const SIGALTSTACK: i64 = 131;
    pub const ARCH_PRCTL: i64 = 158;
    pub const GETTID: i64 = 186;
    pub const TKILL: i64 = 200;
    pub const TIME: i64 = 201;
    pub const FUTEX: i64 = 202;
    pub const GETDENTS64: i64 = 217;
    pub const SET_TID_ADDRESS: i64 = 218;
    pub const CLOCK_GETTIME: i64 = 228;
    pub const CLOCK_GETRES: i64 = 229;
    pub const CLOCK_NANOSLEEP: i64 = 230;
    pub const EXIT_GROUP: i64 = 231;
    pub const TGKILL: i64 = 234;
    pub const OPENAT: i64 = 257;
    pub const MKDIRAT: i64 = 258;
    pub const NEWFSTATAT: i64 = 262;
    pub const UNLINKAT: i64 = 263;
    pub const RENAMEAT: i64 = 264;
    pub const READLINKAT: i64 = 267;
    pub const FCHMODAT: i64 = 268;
    pub const FACCESSAT: i64 = 269;
    pub const PPOLL: i64 = 271;
    pub const SELECT: i64 = 23;
    pub const PSELECT6: i64 = 270;
    pub const CLOSE_RANGE: i64 = 436;
    pub const SET_ROBUST_LIST: i64 = 273;
    pub const ACCEPT4: i64 = 288;
    pub const SETPGID: i64 = 109;
    pub const FCHDIR: i64 = 81;
    pub const SETREUID: i64 = 113;
    pub const SETREGID: i64 = 114;
    pub const GETGROUPS: i64 = 115;
    pub const SETGROUPS: i64 = 116;
    pub const SETRESUID: i64 = 117;
    pub const SETRESGID: i64 = 119;
    pub const SETSID: i64 = 112;
    pub const GETPGID: i64 = 121;
    pub const GETSID: i64 = 124;
    pub const DUP3: i64 = 292;
    pub const PIPE2: i64 = 293;
    pub const PRLIMIT64: i64 = 302;
    pub const GETRANDOM: i64 = 318;
    pub const STATX: i64 = 332;
    pub const RSEQ: i64 = 334;
    pub const FACCESSAT2: i64 = 439;
}

/// The one entry point musl calls instead of executing `syscall`.
///
/// Returns what the Linux kernel would: a non-negative result, or `-errno`.
/// musl's `__syscall_ret` turns the latter into `errno` and `-1`.
///
/// # Safety
/// Called by musl with the arguments of the Linux syscall `n`. Pointer
/// arguments are trusted as far as the Linux contract makes them valid; a
/// wrong one faults this process, as it would on Linux.
#[no_mangle]
pub unsafe extern "C" fn __lx_syscall(n: i64, a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64 {
    // While liblx runs, signals wait (signal.rs): it may hold locks a
    // handler would need. They run on the way out, and an interrupted call
    // starts again if every handler asked for SA_RESTART.
    loop {
        let slot = signal::enter();
        if TRACE.load(Ordering::Relaxed) {
            libnode::println!("lx: trace: [{}] {n} ({a:#x}, {b:#x}, {c:#x})", thread::gettid());
        }
        // SAFETY: forwarded contract.
        let result = unsafe { dispatch(n, a, b, c, d, e, f) };
        if TRACE.load(Ordering::Relaxed) {
            libnode::println!("lx: trace: [{}] {n} -> {result}", thread::gettid());
        }
        let restart = signal::leave(slot, result == -EINTR);
        if !(restart && restartable(n)) {
            return result;
        }
    }
}

/// Log every Linux syscall and its result (`LX_TRACE` in the environment).
pub(crate) static TRACE: AtomicBool = AtomicBool::new(false);

/// Count Linux syscalls and print the busiest every ten seconds
/// (`LX_STATS`): what a program costs in calls, without a trace's slowdown.
pub(crate) static STATS: AtomicBool = AtomicBool::new(false);

/// Count, time and tally the errors of every Linux syscall, and print a
/// table when the program exits (`LX_SUMMARY`), like `strace -c`.
pub(crate) static SUMMARY: AtomicBool = AtomicBool::new(false);

/// Log every executable file mapping (`LX_MAPS`), so profiler samples
/// (`prof`, `scripts/prof-report.py`) can be named.
pub(crate) static MAPS: AtomicBool = AtomicBool::new(false);

pub(crate) mod summary {
    use core::sync::atomic::{AtomicU64, Ordering};

    const SLOTS: usize = crate::sysnames::NAMES.len();
    static CALLS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static NANOS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static ERRORS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static MISSING: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static OTHER: AtomicU64 = AtomicU64::new(0);

    pub fn record(n: i64, result: i64, nanos: u64) {
        let Some(i) = usize::try_from(n).ok().filter(|&i| i < SLOTS) else {
            OTHER.fetch_add(1, Ordering::Relaxed);
            return;
        };
        CALLS[i].fetch_add(1, Ordering::Relaxed);
        NANOS[i].fetch_add(nanos, Ordering::Relaxed);
        if (-4095..0).contains(&result) {
            ERRORS[i].fetch_add(1, Ordering::Relaxed);
            if result == -crate::errno::ENOSYS {
                MISSING[i].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// The table, busiest by time first, to the kernel log.
    pub fn print() {
        let mut rows: alloc::vec::Vec<usize> = (0..SLOTS).filter(|&i| CALLS[i].load(Ordering::Relaxed) > 0).collect();
        rows.sort_unstable_by_key(|&i| core::cmp::Reverse(NANOS[i].load(Ordering::Relaxed)));
        let total_ns: u64 = rows.iter().map(|&i| NANOS[i].load(Ordering::Relaxed)).sum();
        let total_calls: u64 = rows.iter().map(|&i| CALLS[i].load(Ordering::Relaxed)).sum();
        libnode::println!("lx: summary: % time     seconds  usecs/call     calls    errors syscall");
        for &i in &rows {
            let (calls, ns, errors) =
                (CALLS[i].load(Ordering::Relaxed), NANOS[i].load(Ordering::Relaxed), ERRORS[i].load(Ordering::Relaxed));
            let percent = if total_ns == 0 { 0.0 } else { ns as f64 * 100.0 / total_ns as f64 };
            let missing = if MISSING[i].load(Ordering::Relaxed) > 0 { "  (ENOSYS)" } else { "" };
            libnode::println!(
                "lx: summary: {percent:6.2} {:11.6} {:11} {calls:9} {errors:9} {}{missing}",
                ns as f64 / 1e9,
                ns / 1000 / calls,
                crate::sysnames::name(i as i64),
            );
        }
        libnode::println!(
            "lx: summary: 100.00 {:11.6} {:>11} {total_calls:9} {:>9} total ({} out of range)",
            total_ns as f64 / 1e9,
            "",
            "",
            OTHER.load(Ordering::Relaxed)
        );
        let missing: alloc::vec::Vec<_> =
            (0..SLOTS).filter(|&i| MISSING[i].load(Ordering::Relaxed) > 0).map(|i| crate::sysnames::name(i as i64)).collect();
        if !missing.is_empty() {
            libnode::println!("lx: summary: answered ENOSYS: {}", missing.join(" "));
        }
    }
}

pub(crate) mod stats {
    use core::sync::atomic::{AtomicU64, Ordering};

    const SLOTS: usize = 512;
    static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static LAST: AtomicU64 = AtomicU64::new(0);

    pub fn count(n: i64) {
        if (0..SLOTS as i64).contains(&n) {
            COUNTS[n as usize].fetch_add(1, Ordering::Relaxed);
        }
        let now = libnode::clock_ns();
        let last = LAST.load(Ordering::Relaxed);
        if last == 0 {
            LAST.store(now, Ordering::Relaxed);
        } else if now.saturating_sub(last) >= 10_000_000_000 && LAST.compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            let mut top: alloc::vec::Vec<(u64, usize)> =
                (0..SLOTS).map(|i| (COUNTS[i].swap(0, Ordering::Relaxed), i)).filter(|(c, _)| *c > 0).collect();
            top.sort_unstable_by(|a, b| b.cmp(a));
            let total: u64 = top.iter().map(|(c, _)| c).sum();
            let frames = crate::wl::PRESENTS.swap(0, Ordering::Relaxed);
            let mut line = alloc::format!(
                "lx: stats: {} frames/s, {} syscalls/s:",
                frames as f64 * 1e9 / (now - last) as f64,
                total * 1_000_000_000 / (now - last)
            );
            for (c, n) in top.iter().take(8) {
                line.push_str(&alloc::format!(" {n}={}", c * 1_000_000_000 / (now - last)));
            }
            libnode::println!("{line}");
        }
    }
}

/// Calls `SA_RESTART` restarts. Sleeps and waits for a signal never are,
/// as on Linux.
pub(crate) fn restartable(n: i64) -> bool {
    !matches!(n, nr::NANOSLEEP | nr::CLOCK_NANOSLEEP | nr::PAUSE | nr::RT_SIGSUSPEND | nr::POLL | nr::PPOLL | nr::SELECT | nr::PSELECT6)
}

pub(crate) unsafe fn dispatch(n: i64, a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64 {
    if !SUMMARY.load(Ordering::Relaxed) {
        // SAFETY: forwarded contract.
        return unsafe { dispatch_call(n, a, b, c, d, e, f) };
    }
    let start = libnode::clock_ns();
    // SAFETY: forwarded contract.
    let result = unsafe { dispatch_call(n, a, b, c, d, e, f) };
    summary::record(n, result, libnode::clock_ns().saturating_sub(start));
    result
}

unsafe fn dispatch_call(n: i64, a: i64, b: i64, c: i64, d: i64, e: i64, f: i64) -> i64 {
    // SAFETY (for every arm): the pointer arguments come from musl with the
    // meaning the Linux ABI gives them; see `__lx_syscall`.
    unsafe {
        match n {
            nr::READ => fs::read(a as i32, b as *mut u8, c as usize),
            nr::WRITE => fs::write(a as i32, b as *const u8, c as usize),
            nr::PREAD64 => fs::pread(a as i32, b as *mut u8, c as usize, d as u64),
            nr::PWRITE64 => fs::pwrite(a as i32, b as *const u8, c as usize, d as u64),
            nr::READV => fs::readv(a as i32, b as *const fs::IoVec, c as usize),
            nr::WRITEV => fs::writev(a as i32, b as *const fs::IoVec, c as usize),
            nr::OPEN => fs::openat(AT_FDCWD, a as *const u8, b as i32),
            nr::OPENAT => fs::openat(a as i32, b as *const u8, c as i32),
            nr::CLOSE => fs::close(a as i32),
            nr::LSEEK => fs::lseek(a as i32, b, c as i32),
            nr::STAT | nr::LSTAT => fs::fstatat(AT_FDCWD, a as *const u8, b as *mut u8, 0),
            nr::FSTAT => fs::fstat(a as i32, b as *mut u8),
            nr::NEWFSTATAT => fs::fstatat(a as i32, b as *const u8, c as *mut u8, d as i32),
            nr::STATX => -ENOSYS, // musl falls back to newfstatat
            nr::ACCESS => fs::faccessat(AT_FDCWD, a as *const u8),
            nr::FACCESSAT | nr::FACCESSAT2 => fs::faccessat(a as i32, b as *const u8),
            nr::GETDENTS64 => fs::getdents64(a as i32, b as *mut u8, c as usize),
            nr::IOCTL => fs::ioctl(a as i32, b as u64, c as *mut u8),
            nr::FCNTL => fs::fcntl(a as i32, b as i32, c),
            nr::DUP => fs::dup(a as i32, 0),
            nr::DUP2 => fs::dup2(a as i32, b as i32),
            nr::DUP3 => fs::dup2(a as i32, b as i32),
            nr::FTRUNCATE => fs::ftruncate(a as i32, b as u64),
            nr::FSYNC | nr::FDATASYNC | nr::SYNC => fs::sync(),
            nr::GETCWD => fs::getcwd(a as *mut u8, b as usize),
            nr::CHDIR => fs::chdir(a as *const u8),
            nr::MKDIR => fs::mkdirat(AT_FDCWD, a as *const u8),
            nr::MKDIRAT => fs::mkdirat(a as i32, b as *const u8),
            nr::UNLINK | nr::RMDIR => fs::unlinkat(AT_FDCWD, a as *const u8),
            nr::UNLINKAT => fs::unlinkat(a as i32, b as *const u8),
            nr::RENAME => fs::renameat(AT_FDCWD, a as *const u8, AT_FDCWD, b as *const u8),
            nr::RENAMEAT => fs::renameat(a as i32, b as *const u8, c as i32, d as *const u8),
            // FAT has no symbolic links, so nothing is one.
            nr::READLINK => readlink(a as *const u8, b as *mut u8, c as usize),
            nr::READLINKAT => readlink(b as *const u8, c as *mut u8, d as usize),
            nr::POLL => fs::poll(a as *mut fs::PollFd, b as usize, c as i32),
            nr::PPOLL => fs::poll(a as *mut fs::PollFd, b as usize, ppoll_timeout(c as *const i64)),
            nr::SELECT => fs::select(a as i32, b as *mut u64, c as *mut u64, d as *mut u64, select_timeout(e as *const i64)),
            nr::PSELECT6 => fs::select(a as i32, b as *mut u64, c as *mut u64, d as *mut u64, ppoll_timeout(e as *const i64)),
            nr::CLOSE_RANGE => close_range(a as u32, b as u32, c as u32),
            nr::UMASK => 0o022,
            // File modes are synthesized (there are no users); setting one
            // succeeds and changes nothing, as `ld` expects for its output.
            nr::CHMOD | nr::FCHMOD | nr::FCHMODAT => 0,

            // Sockets. The work is in `net`, over the network service; these
            // arms only unpack the Linux argument order.
            nr::SOCKET if a == 1 => fs::unix_socket(b as i32),
            nr::SOCKET => net::open(a as i32, b as i32, c as i32, d as i32),
            nr::CONNECT => fs::connect_socket(a as i32, b as *const u8, c as u32),
            nr::SENDTO => {
                fs::sendto(a as i32, b as *const u8, c as usize, e as *const u8, f as u32)
            }
            nr::RECVFROM => {
                fs::recvfrom(a as i32, b as *mut u8, c as usize, e as *mut u8, f as *mut u32)
            }
            nr::SENDMSG => fs::sendmsg(a as i32, b as *const u8),
            nr::RECVMSG => fs::recvmsg(a as i32, b as *mut u8, c as i32),
            nr::SHUTDOWN => fs::shutdown_socket(a as i32, b as i32),
            nr::BIND => fs::bind_socket(a as i32, b as *const u8, c as u32),
            nr::LISTEN => fs::listen_socket(a as i32, b as i32),
            nr::GETSOCKNAME => fs::getsockname(a as i32, b as *mut u8, c as *mut u32),
            nr::GETPEERNAME => fs::getpeername(a as i32, b as *mut u8, c as *mut u32),
            nr::SETSOCKOPT => fs::setsockopt(a as i32, b as i32, c as i32),
            nr::GETSOCKOPT => fs::getsockopt(a as i32, b as i32, c as i32, d as *mut u8, e as *mut u32),
            // Nothing listens: there is no way to accept a connection, and no
            // program in this tree asks to.
            nr::ACCEPT => fs::accept(a as i32, b as *mut u8, c as *mut u32, 0),
            nr::ACCEPT4 => fs::accept(a as i32, b as *mut u8, c as *mut u32, d as i32),
            nr::SOCKETPAIR if a == 1 => fs::socketpair(d as *mut i32),
            nr::SOCKETPAIR => -EOPNOTSUPP,
            nr::MEMFD_CREATE => fs::memfd_create(),
            nr::EPOLL_CREATE | nr::EPOLL_CREATE1 => fs::epoll_create(),
            nr::EPOLL_CTL => fs::epoll_ctl(a as i32, b as i32, c as i32, d as *const u8),
            // The signal mask of epoll_pwait is not applied: signals run
            // on the way out of liblx regardless (signal.rs).
            nr::EPOLL_WAIT | nr::EPOLL_PWAIT => fs::epoll_wait(a as i32, b as *mut u8, c as i32, d as i32),
            nr::EVENTFD => fs::eventfd(a as u32, 0),
            nr::EVENTFD2 => fs::eventfd(a as u32, b as i32),
            nr::FALLOCATE => fs::fallocate(a as i32, c as u64, d as u64),

            nr::MMAP => mm::mmap(a as u64, b as u64, c as i32, d as i32, e as i32, f as u64),
            nr::MUNMAP => mm::munmap(a as u64, b as u64),
            nr::MREMAP => -ENOMEM, // mallocng falls back to malloc + copy
            nr::BRK => 0,          // and to mmap, permanently, on the first refusal
            nr::MPROTECT => mm::mprotect(a as u64, b as u64, c as i32),
            nr::MADVISE => mm::madvise(a as u64, b as u64, c as i32),

            nr::ARCH_PRCTL => arch_prctl(a as i32, b as u64),
            nr::SET_TID_ADDRESS => thread::set_tid_address(a as u64),
            nr::SET_ROBUST_LIST | nr::RSEQ => -ENOSYS,
            nr::FUTEX => thread::futex(a as u64, b as i32, c as u32, d as u64, e as u64, f as u32),
            nr::GETTID => thread::gettid(),
            nr::GETPID => pid(),
            nr::GETPPID => PPID.load(Ordering::Relaxed),
            // Every process leads its own group: there are no others.
            nr::GETPGRP => pid(),
            // One session, with every process leading its own group in it:
            // asking to lead a new one succeeds and changes nothing.
            nr::SETSID | nr::GETPGID | nr::GETSID => pid(),
            nr::SETPGID => 0,
            // The one user is root: the old file-system id, which nothing
            // changes.
            nr::SETFSUID | nr::SETFSGID => 0,
            // There are no users: authority is the handles a process holds.
            // Reporting root satisfies programs that check for it.
            nr::GETUID | nr::GETEUID | nr::GETGID | nr::GETEGID => 0,
            nr::SETUID | nr::SETGID => 0,
            // Root becoming root, and no supplementary groups.
            nr::SETREUID | nr::SETREGID | nr::SETRESUID | nr::SETRESGID | nr::SETGROUPS | nr::GETGROUPS => 0,
            nr::FCHDIR => fs::fchdir(a as i32),
            nr::UNAME => uname(a as *mut u8),
            nr::PRCTL => prctl(a as i32, b as *mut u8),
            nr::STATFS | nr::FSTATFS => statfs(b as *mut u8),
            nr::SCHED_GETAFFINITY => sched_getaffinity(b as usize, c as *mut u8),
            // One policy (SCHED_OTHER) and one priority; asking for others
            // succeeds and changes nothing, as an unprivileged Linux process
            // asking for a nicer priority would see.
            nr::SCHED_SETAFFINITY | nr::SCHED_SETPARAM | nr::SCHED_SETSCHEDULER | nr::SETPRIORITY => 0,
            nr::SCHED_GETSCHEDULER | nr::SCHED_GET_PRIORITY_MAX | nr::SCHED_GET_PRIORITY_MIN | nr::GETPRIORITY => 0,
            nr::SCHED_GETPARAM => {
                if !b.is_null_ptr() {
                    (b as *mut i32).write(0);
                }
                0
            }
            // Advice and locks with one process on the file: nothing to do.
            nr::FADVISE64 | nr::FLOCK | nr::MLOCK | nr::MUNLOCK => 0,
            // File times are not kept: setting them changes nothing anyone reads.
            nr::UTIMENSAT => 0,
            // inotify: nothing changes a file behind a program's back that
            // anyone would report, so an inotify descriptor is one that
            // never becomes readable (an eventfd at zero), and watches are
            // numbers.
            nr::INOTIFY_INIT => fs::eventfd(0, 0),
            nr::INOTIFY_INIT1 => fs::eventfd(0, a as i32 & 0o4000),
            nr::INOTIFY_ADD_WATCH => {
                static WATCHES: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(1);
                WATCHES.fetch_add(1, Ordering::Relaxed)
            }
            nr::INOTIFY_RM_WATCH => 0,
            nr::MINCORE => mincore(a as u64, b as u64, c as *mut u8),
            nr::GETRESUID | nr::GETRESGID => {
                for p in [a, b, c] {
                    if !p.is_null_ptr() {
                        (p as *mut u32).write(0);
                    }
                }
                0
            }
            nr::SYSINFO => sysinfo(a as *mut u8),
            nr::GETRLIMIT | nr::PRLIMIT64 => -ENOSYS,
            // No accounting: every counter in `struct rusage` (144 bytes) is zero.
            nr::GETRUSAGE => {
                core::ptr::write_bytes(b as *mut u8, 0, 144);
                0
            }
            nr::GETRANDOM => getrandom(a as *mut u8, b as usize),

            nr::CLOCK_GETTIME => clock_gettime(a as i32, b as *mut i64),
            nr::CLOCK_GETRES => clock_getres(b as *mut i64),
            nr::GETTIMEOFDAY => gettimeofday(a as *mut i64),
            nr::TIME => time(a as *mut i64),
            nr::NANOSLEEP => nanosleep(a as *const i64, b as *mut i64),
            nr::CLOCK_NANOSLEEP => clock_nanosleep(a as i32, b as i32, c as *const i64),
            nr::SCHED_YIELD => {
                libnode::yield_now();
                0
            }

            // Signals are not delivered (docs/MUSL.md, phase 5); recording
            // the disposition and the mask is all a single-threaded program
            // that never receives one can observe.
            nr::RT_SIGACTION => signal::sigaction(a as i32, b as *const u64, c as *mut u64),
            nr::RT_SIGPROCMASK => signal::sigprocmask(a as i32, b as *const u64, c as *mut u64),
            nr::RT_SIGPENDING => signal::sigpending(a as *mut u64),
            nr::RT_SIGSUSPEND => signal::sigsuspend(a as *const u64),
            nr::PAUSE => signal::sigsuspend(core::ptr::null()),
            nr::SIGALTSTACK => signal::sigaltstack(a as *const u64, b as *mut u64),
            nr::KILL => kill(a as i32, b as i32),
            nr::TKILL => thread::kill(a as i32, b as i32),
            nr::TGKILL => {
                if a as i64 != pid() {
                    -ESRCH
                } else {
                    thread::kill(b as i32, c as i32)
                }
            }

            // Programs start programs through posix_spawn, whose
            // clone(CLONE_VM|CLONE_VFORK) reaches spawn.rs through musl's
            // __clone, not this syscall. A copying fork needs K4 and K6.
            nr::CLONE | nr::FORK | nr::VFORK => -ENOSYS,
            nr::EXECVE => spawn::execve(a as *const u8, b as *const *const u8, c as *const *const u8),
            nr::WAIT4 => spawn::wait4(a as i32, b as *mut i32, c as i32, d as *mut u8),
            nr::PIPE2 => fs::pipe2(a as *mut i32, b as i32),
            nr::PIPE => fs::pipe2(a as *mut i32, 0),

            nr::EXIT => {
                if spawn::in_child() {
                    exit(a as i32)
                } else {
                    thread::exit_thread(a as i32)
                }
            }
            nr::EXIT_GROUP => exit(a as i32),

            _ => unimplemented(n),
        }
    }
}

/// Value of `AT_FDCWD`.
pub(crate) const AT_FDCWD: i32 = -100;

/// What `getpid` reports: 2 for a process the shell started (any number
/// other than 0 and 1 serves: a process does not know its own koid unless
/// the launcher sent its process handle, and the shell does not), and the
/// number its parent gave it for a forked child (`fork.rs`).
static PID: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(2);
/// What `getppid` reports.
static PPID: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(1);

/// This process's pid.
pub(crate) fn pid() -> i64 {
    PID.load(Ordering::Relaxed)
}

/// A forked child takes the pid its parent gave it.
pub(crate) fn set_pid(pid: i64, parent: i64) {
    PID.store(pid, Ordering::Relaxed);
    PPID.store(parent, Ordering::Relaxed);
}

fn unimplemented(n: i64) -> i64 {
    // Report each missing syscall once: the kernel log then reads as the
    // to-do list for the next program to port.
    static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
    if (0..512).contains(&n) {
        let word = &SEEN[n as usize / 64];
        let bit = 1u64 << (n % 64);
        if word.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
            libnode::println!("lx: unimplemented Linux syscall {n}");
        }
    }
    -ENOSYS
}

// ---------------------------------------------------------------------------
// Threads and process
// ---------------------------------------------------------------------------

const ARCH_SET_FS: i32 = 0x1002;
const ARCH_GET_FS: i32 = 0x1003;

static FS_BASE: AtomicU64 = AtomicU64::new(0);
static FS_BASE_SET: AtomicBool = AtomicBool::new(false);

/// Whether musl has set up its thread pointer, so that `%fs:0` is readable
/// on every thread (each new thread sets its own before running any C).
pub(crate) fn fs_base_set() -> bool {
    FS_BASE_SET.load(Ordering::Acquire)
}

unsafe fn arch_prctl(code: i32, value: u64) -> i64 {
    match code {
        ARCH_SET_FS => {
            // SAFETY: both arguments are scalars; the kernel validates the
            // value. The invalid handle (0) means the calling thread.
            let raw = unsafe { libnode::sys::syscall2(Syscall::ThreadSetFsBase, 0, value) };
            match libnode::sys::ok(raw) {
                Ok(()) => {
                    // The main thread's signal state was keyed by "no
                    // thread pointer yet"; it has one now.
                    let first = !FS_BASE_SET.load(Ordering::Acquire);
                    FS_BASE.store(value, Ordering::Relaxed);
                    FS_BASE_SET.store(true, Ordering::Release);
                    if first {
                        signal::rekey(0, thread::thread_pointer());
                    }
                    0
                }
                Err(error) => -errno::from_error(error),
            }
        }
        ARCH_GET_FS => {
            // Per thread: musl keeps the thread pointer at `%fs:0`; a
            // foreign binary's may be anywhere, so ask the kernel.
            let base = if linux::active() {
                linux::fs_base()
            } else if fs_base_set() {
                let tp: u64;
                // SAFETY: the FS base is set on every thread once it is set.
                unsafe { core::arch::asm!("mov {}, fs:0", out(reg) tp, options(nostack, readonly, preserves_flags)) };
                tp
            } else {
                FS_BASE.load(Ordering::Relaxed)
            };
            // SAFETY: the Linux contract: `value` points at a u64.
            unsafe { (value as *mut u64).write(base) };
            0
        }
        _ => -EINVAL,
    }
}

pub(crate) fn exit(code: i32) -> ! {
    // A posix_spawn child that could not exec: it ends, this process does not.
    if spawn::in_child() {
        spawn::exit_child(code);
    }
    // The terminal outlives the program: a raw-mode program that exits without
    // restoring the console would leave the next reader getting keys.
    fs::reset_console_mode();
    fs::flush_mirrors();
    if SUMMARY.load(Ordering::Relaxed) {
        // exit_group never returns to be timed: count it here.
        summary::record(nr::EXIT_GROUP, 0, 0);
        summary::print();
    }
    libnode::println!("lx: exited with {code}");
    libnode::exit(code)
}

/// `readlink`. The only links on NodeOS are `/proc/self/exe` (and
/// `/proc/<pid>/exe` for this process): the program a Linux binary was
/// loaded from, which glibc uses for `$ORIGIN`.
unsafe fn readlink(path: *const u8, out: *mut u8, len: usize) -> i64 {
    if path.is_null() {
        return -EFAULT;
    }
    // SAFETY: the Linux contract: a NUL-terminated path.
    let path = unsafe { core::ffi::CStr::from_ptr(path.cast()) }.to_bytes();
    let own = alloc::format!("/proc/{}/exe", pid());
    if path != b"/proc/self/exe" && path != own.as_bytes() {
        return -EINVAL;
    }
    let target = linux::exe();
    if target.is_empty() {
        return -ENOENT;
    }
    let n = target.len().min(len);
    // SAFETY: the Linux contract: `out` has `len` writable bytes.
    unsafe { core::ptr::copy_nonoverlapping(target.as_ptr(), out, n) };
    n as i64
}

/// An argument register that holds a pointer, tested for null.
trait NullPtr {
    fn is_null_ptr(self) -> bool;
}

impl NullPtr for i64 {
    fn is_null_ptr(self) -> bool {
        self == 0
    }
}

const PR_SET_NAME: i32 = 15;
const PR_GET_NAME: i32 = 16;

/// `prctl`: a thread's name (kept nowhere; programs set it for debuggers),
/// and success for the process attributes there is nothing to change about.
unsafe fn prctl(option: i32, arg: *mut u8) -> i64 {
    match option {
        PR_SET_NAME => 0,
        PR_GET_NAME => {
            if !arg.is_null() {
                // SAFETY: the Linux contract: 16 bytes for the name.
                unsafe {
                    core::ptr::write_bytes(arg, 0, 16);
                    core::ptr::copy_nonoverlapping(b"main".as_ptr(), arg, 4);
                }
            }
            0
        }
        // PR_SET_PDEATHSIG, PR_SET_DUMPABLE, PR_SET_TIMERSLACK and the like.
        1 | 4 | 29 | 38 => 0,
        _ => -EINVAL,
    }
}

/// `statfs`/`fstatfs`: one filesystem, sized like the disk's default.
unsafe fn statfs(out: *mut u8) -> i64 {
    // SAFETY: the Linux contract: `struct statfs` is 120 bytes.
    unsafe {
        core::ptr::write_bytes(out, 0, 120);
        let words = out as *mut i64;
        words.write(0x4E4F_4445); // f_type: "NODE"
        words.add(1).write(4096); // f_bsize
        words.add(2).write(65536); // f_blocks: 256 MiB
        words.add(3).write(32768); // f_bfree
        words.add(4).write(32768); // f_bavail
        words.add(5).write(65536); // f_files
        words.add(6).write(32768); // f_ffree
        words.add(8).write(255); // f_namelen
        words.add(9).write(4096); // f_frsize
    }
    0
}

/// `sched_getaffinity`: the CPUs this thread may run on (all of them).
unsafe fn sched_getaffinity(size: usize, mask: *mut u8) -> i64 {
    if size < 8 || mask.is_null() {
        return -EINVAL;
    }
    let cpus = linux::cpu_count().min(size * 8);
    // SAFETY: the Linux contract: `mask` has `size` bytes.
    unsafe {
        core::ptr::write_bytes(mask, 0, size);
        for cpu in 0..cpus {
            *mask.add(cpu / 8) |= 1 << (cpu % 8);
        }
    }
    8
}

/// `mincore`: every page reads as resident (they fault in on demand, which
/// a caller deciding whether to prefetch cannot tell from resident).
/// `mincore`: every mapped page counts as resident (pages are committed
/// when touched, and nothing is ever swapped). A page with no mapping is
/// `ENOMEM`, as on Linux -- Mesa asks this to tell a pointer from a small
/// integer.
unsafe fn mincore(addr: u64, len: u64, vec: *mut u8) -> i64 {
    if addr % 4096 != 0 {
        return -EINVAL;
    }
    let pages = len.div_ceil(4096);
    for page in 0..pages {
        // SAFETY: scalar arguments.
        let raw = unsafe { libnode::sys::syscall2(nodeos_abi::Syscall::MemoryQuery, 0, addr + page * 4096) };
        if libnode::sys::status(raw).is_err() {
            return -ENOMEM;
        }
    }
    // SAFETY: the Linux contract: one byte per page.
    unsafe { core::ptr::write_bytes(vec, 1, pages as usize) };
    0
}

/// `kill(pid, signal)`: this process (its own pid, 0 for its group, -1 for
/// everything it may signal), or a child it started.
fn kill(pid: i32, signal: i32) -> i64 {
    if !signal::valid(signal) {
        return -EINVAL;
    }
    if pid > 0 && pid as i64 != self::pid() {
        return spawn::kill(pid, signal);
    }
    // A process group: every process leads its own (`setsid`, `setpgid`
    // change nothing), so group N is process N -- a child's, which is how
    // tmux signals what runs in a pane.
    if pid < -1 && -pid as i64 != self::pid() {
        return spawn::kill(-pid, signal);
    }
    if signal != 0 {
        signal::raise_process(signal);
    }
    0
}

/// `sysinfo`. GCC sizes its garbage collector from the physical memory it
/// reports. NodeOS does not tell a process how much memory the machine has,
/// and what matters is the process's own envelope anyway, so this reports a
/// modest fixed machine: 512 MiB, half of it free, no swap.
/// The machine's memory in bytes: 0 all of it, 1 what is free.
pub(crate) fn memory_stat(which: u64) -> u64 {
    // SAFETY: scalar argument.
    let raw = unsafe { libnode::sys::syscall1(nodeos_abi::Syscall::MemoryStats, which) };
    libnode::sys::status(raw).map_or(512 << 20, |bytes| bytes as u64)
}

unsafe fn sysinfo(out: *mut u8) -> i64 {
    // SAFETY: the Linux contract: `out` points at a 112-byte `struct sysinfo`.
    unsafe {
        core::ptr::write_bytes(out, 0, 112);
        (out as *mut i64).write((libnode::clock_ns() / 1_000_000_000) as i64); // uptime
        (out.add(32) as *mut u64).write(memory_stat(0)); // totalram
        (out.add(40) as *mut u64).write(memory_stat(1)); // freeram
        (out.add(80) as *mut u16).write(1); // procs
        (out.add(104) as *mut u32).write(1); // mem_unit
    }
    0
}

unsafe fn uname(out: *mut u8) -> i64 {
    // `struct utsname`: six fields of 65 bytes.
    const FIELD: usize = 65;
    let fields: [&[u8]; 6] = [b"NodeOS", b"nodeos", b"0.1-lx", b"musl", b"x86_64", b""];
    for (index, value) in fields.iter().enumerate() {
        // SAFETY: the Linux contract: `out` points at a 390-byte utsname.
        unsafe {
            let field = out.add(index * FIELD);
            core::ptr::write_bytes(field, 0, FIELD);
            core::ptr::copy_nonoverlapping(value.as_ptr(), field, value.len());
        }
    }
    0
}

/// Fill `out` from the kernel's generator (the `entropy` syscall, at most
/// 256 bytes a call).
pub(crate) fn fill_random(out: &mut [u8]) {
    for chunk in out.chunks_mut(256) {
        // SAFETY: `chunk` is writable for its length.
        unsafe { libnode::sys::syscall2(Syscall::Entropy, chunk.as_mut_ptr() as u64, chunk.len() as u64) };
    }
}

unsafe fn getrandom(out: *mut u8, len: usize) -> i64 {
    // SAFETY: the Linux contract: `out` has `len` writable bytes.
    fill_random(unsafe { core::slice::from_raw_parts_mut(out, len) });
    len as i64
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

const CLOCK_REALTIME: i32 = 0;
const CLOCK_REALTIME_COARSE: i32 = 5;
const CLOCK_REALTIME_ALARM: i32 = 8;
const CLOCK_TAI: i32 = 11;

/// Nanoseconds since the Unix epoch: the RTC at boot plus the monotonic
/// clock since.
pub(crate) fn realtime_ns() -> u64 {
    // SAFETY: takes no arguments.
    unsafe { libnode::sys::syscall0(Syscall::ClockRealtime) as u64 }
}

/// Nanoseconds on `clock`: the wall clock for the realtime clocks, and the
/// monotonic clock since boot for every other one.
fn now_ns(clock: i32) -> u64 {
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE | CLOCK_REALTIME_ALARM | CLOCK_TAI => realtime_ns(),
        _ => libnode::clock_ns(),
    }
}

unsafe fn clock_gettime(clock: i32, out: *mut i64) -> i64 {
    let ns = now_ns(clock);
    // SAFETY: the Linux contract: `out` points at a timespec.
    unsafe {
        out.write((ns / 1_000_000_000) as i64);
        out.add(1).write((ns % 1_000_000_000) as i64);
    }
    0
}

unsafe fn clock_getres(out: *mut i64) -> i64 {
    if !out.is_null() {
        // SAFETY: as above.
        unsafe {
            out.write(0);
            out.add(1).write(1);
        }
    }
    0
}

unsafe fn gettimeofday(out: *mut i64) -> i64 {
    if !out.is_null() {
        let ns = now_ns(CLOCK_REALTIME);
        // SAFETY: the Linux contract: `out` points at a timeval.
        unsafe {
            out.write((ns / 1_000_000_000) as i64);
            out.add(1).write(((ns % 1_000_000_000) / 1000) as i64);
        }
    }
    0
}

unsafe fn time(out: *mut i64) -> i64 {
    let seconds = (now_ns(CLOCK_REALTIME) / 1_000_000_000) as i64;
    if !out.is_null() {
        // SAFETY: the Linux contract: `out` points at a time_t.
        unsafe { out.write(seconds) };
    }
    seconds
}

unsafe fn nanosleep(request: *const i64, remaining: *mut i64) -> i64 {
    // SAFETY: the Linux contract: `request` points at a timespec.
    let ns = unsafe { request.read() as u64 * 1_000_000_000 + request.add(1).read() as u64 };
    let deadline = libnode::clock_ns().saturating_add(ns);
    if sleep_until(deadline) {
        return 0;
    }
    if !remaining.is_null() {
        let left = deadline.saturating_sub(libnode::clock_ns());
        // SAFETY: the Linux contract: `remaining` points at a timespec.
        unsafe {
            remaining.write((left / 1_000_000_000) as i64);
            remaining.add(1).write((left % 1_000_000_000) as i64);
        }
    }
    -EINTR
}

unsafe fn clock_nanosleep(clock: i32, flags: i32, request: *const i64) -> i64 {
    const TIMER_ABSTIME: i32 = 1;
    // SAFETY: as above.
    let ns = unsafe { request.read() as u64 * 1_000_000_000 + request.add(1).read() as u64 };
    let deadline = if flags & TIMER_ABSTIME == 0 {
        libnode::clock_ns().saturating_add(ns)
    } else if now_ns(clock) != libnode::clock_ns() {
        // An absolute wall-clock time: the same distance from now on the
        // monotonic clock.
        libnode::clock_ns().saturating_add(ns.saturating_sub(now_ns(clock)))
    } else {
        ns
    };
    if sleep_until(deadline) {
        0
    } else {
        -EINTR
    }
}

/// `ppoll`'s timeout is a `timespec`; `poll`'s is milliseconds.
/// `select`'s `struct timeval` as milliseconds; null is forever.
unsafe fn select_timeout(request: *const i64) -> i32 {
    if request.is_null() {
        return -1;
    }
    // SAFETY: the Linux contract: `request` points at a timeval.
    let (seconds, microseconds) = unsafe { (request.read(), request.add(1).read()) };
    seconds.saturating_mul(1000).saturating_add(microseconds / 1000).clamp(0, i32::MAX as i64) as i32
}

/// `close_range(first, last, flags)`. With `CLOSE_RANGE_CLOEXEC` the
/// descriptors are only marked, and nothing here keeps that mark: every
/// descriptor already stays behind at `execve` (`spawn.rs`).
fn close_range(first: u32, last: u32, flags: u32) -> i64 {
    const CLOSE_RANGE_CLOEXEC: u32 = 4;
    if flags & CLOSE_RANGE_CLOEXEC != 0 {
        return 0;
    }
    for fd in first..=last.min(255) {
        fs::close(fd as i32);
    }
    0
}

unsafe fn ppoll_timeout(request: *const i64) -> i32 {
    if request.is_null() {
        return -1;
    }
    // SAFETY: the Linux contract: `request` points at a timespec.
    let (seconds, nanoseconds) = unsafe { (request.read(), request.add(1).read()) };
    let milliseconds = seconds.saturating_mul(1000) + nanoseconds / 1_000_000;
    if milliseconds > i32::MAX as i64 {
        i32::MAX
    } else {
        milliseconds as i32
    }
}

/// Sleep until the monotonic clock reaches `deadline`. Returns `false` if a
/// signal cut the sleep short.
pub(crate) fn sleep_until(deadline: u64) -> bool {
    // A futex nobody wakes, with a deadline: the kernel parks the thread on
    // its sleeper list, so a sleeping program costs nothing until it is due.
    static NEVER: AtomicU64 = AtomicU64::new(0);
    while libnode::clock_ns() < deadline {
        let word = &NEVER as *const AtomicU64 as u64;
        match thread::wait(word, 0, deadline) {
            result if result == -EINTR => return false,
            result if result == -ENOSYS => libnode::yield_now(),
            _ => {}
        }
    }
    true
}
