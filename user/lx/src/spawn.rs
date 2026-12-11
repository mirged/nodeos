//! Starting programs: `clone(CLONE_VM | CLONE_VFORK)`, `execve` and `wait4`.
//!
//! This is the spawn-on-exec design of docs/MUSL.md §4.3, in the shape musl's
//! `posix_spawn` (and so `system`, `popen` and GCC's driver) uses it:
//!
//! ```text
//!   posix_spawn
//!     pipe2(p, O_CLOEXEC)
//!     __clone(child, stack, CLONE_VM|CLONE_VFORK) ---> __lx_clone
//!                                                        save the parent's registers,
//!                                                        descriptors and cwd;
//!                                                        call child(args) on `stack`
//!         child: close, dup2, ...   (on a private copy of the descriptor table)
//!         child: execve(path) ------------------------> launch the NXF, remember it,
//!                                                        put the parent's state back,
//!     <---------------------- pid -------------------- resume at __lx_clone's caller
//!     read(p[0])  -> EOF: the exec worked
//!     waitpid(pid) ----------------------------------> wait for PROCESS_TERMINATED
//! ```
//!
//! While the "child" runs, it is this process on another stack, borrowing the
//! parent's memory, which is exactly what `vfork` promises and no more. A
//! child that `_exit`s instead of exec'ing (because `execve` failed) becomes
//! a child that has already exited with that status.
//!
//! What a started program inherits: descriptors 0 to 2, the filesystem, the
//! network if this process has it, its arguments, its environment and the
//! working directory (as `PWD`). Descriptors 0 to 2 cross as a console
//! channel: the real console when they are the console, or one this process
//! serves when they are pipes, files or `/dev/null` (`relay.rs`). Other
//! descriptors do not cross: a NodeOS process has no way yet to hand another
//! one an open file.

use alloc::string::String;
use alloc::vec::Vec;

use libnode::abi::Signals;
use libnode::process::Process;
use libnode::sync::SpinLock;
use libnode::{Channel, Handle, HandleValue};

use crate::errno::*;

const CLONE_VM: u64 = 0x100;
const CLONE_VFORK: u64 = 0x4000;
const WNOHANG: i32 = 1;
const ECHILD: i64 = 10;

/// The parent's state while a child borrows the process.
struct ChildMode {
    /// The parent's stack pointer, with its callee-saved registers above it.
    resume_sp: u64,
    saved: crate::fs::Saved,
}

static CHILD_MODE: SpinLock<Option<ChildMode>> = SpinLock::new(None);

/// A program this process started.
struct Child {
    pid: i32,
    /// Running, until `wait4` reaps it.
    process: Option<Process>,
    /// Set when it is known to have ended: the raw NodeOS exit code.
    code: Option<i64>,
}

static CHILDREN: SpinLock<Vec<Child>> = SpinLock::new(Vec::new());
static NEXT_PID: SpinLock<i32> = SpinLock::new(100);

// `__lx_clone(func, stack, flags, arg)`, reached from musl's `__clone`.
//
// Saves the callee-saved registers on the parent's stack, enters child mode
// and calls `func(arg)` on `stack`. Child mode ends in `leave_child`, which
// jumps to `__lx_clone_resume` with the parent's stack pointer and the value
// `__clone` returns.
core::arch::global_asm!(
    ".text",
    ".global __lx_clone",
    ".type __lx_clone,@function",
    "__lx_clone:",
    // CLONE_THREAD: a real thread, which thread.rs makes. Its signature is
    // __clone's, so a jump leaves the arguments, the seventh on the stack
    // included, exactly where it expects them.
    "    test $0x10000, %edx",
    "    jnz {thread}",
    "    push %rbp",
    "    push %rbx",
    "    push %r12",
    "    push %r13",
    "    push %r14",
    "    push %r15",
    "    mov %rdi, %r12",
    "    mov %rsi, %r13",
    "    mov %rcx, %r14",
    "    mov %rdx, %rdi",
    "    mov %rsp, %rsi",
    "    sub $8, %rsp",
    "    call {enter}",
    "    add $8, %rsp",
    "    test %rax, %rax",
    "    jnz 1f",
    "    mov %r13, %rsp",
    "    and $-16, %rsp",
    "    mov %r14, %rdi",
    "    call *%r12",
    "    mov %eax, %edi",
    "    call {returned}",
    "    ud2",
    "1:",
    "    pop %r15",
    "    pop %r14",
    "    pop %r13",
    "    pop %r12",
    "    pop %rbx",
    "    pop %rbp",
    "    ret",
    ".size __lx_clone, . - __lx_clone",
    "",
    ".global __lx_clone_resume",
    ".type __lx_clone_resume,@function",
    "__lx_clone_resume:",
    "    mov %rdi, %rsp",
    "    mov %rsi, %rax",
    "    pop %r15",
    "    pop %r14",
    "    pop %r13",
    "    pop %r12",
    "    pop %rbx",
    "    pop %rbp",
    "    ret",
    ".size __lx_clone_resume, . - __lx_clone_resume",
    enter = sym clone_enter,
    thread = sym crate::thread::clone_thread,
    returned = sym child_returned,
    options(att_syntax),
);

extern "C" {
    fn __lx_clone_resume(resume_sp: u64, value: i64) -> !;
}

/// Enter child mode, or refuse the clone with `-errno`.
extern "C" fn clone_enter(flags: u64, resume_sp: u64) -> i64 {
    if flags & (CLONE_VM | CLONE_VFORK) != CLONE_VM | CLONE_VFORK {
        // A copying fork: not yet (docs/MUSL.md, K4 and K6). Threads never
        // get here; `__lx_clone` sends them to thread.rs.
        return -ENOSYS;
    }
    let mut mode = CHILD_MODE.lock();
    if mode.is_some() {
        // A vfork child starting a grandchild before exec'ing: no such program yet.
        return -EAGAIN;
    }
    *mode = Some(ChildMode { resume_sp, saved: crate::fs::save() });
    0
}

/// The child function returned rather than calling `_exit`: the same thing.
extern "C" fn child_returned(code: i32) -> ! {
    exit_child(code)
}

/// Whether a borrowed child is running.
pub fn in_child() -> bool {
    CHILD_MODE.lock().is_some()
}

/// End child mode: restore the parent and return `value` from its `__clone`.
fn leave_child(value: i64) -> ! {
    let mode = CHILD_MODE.lock().take().expect("leave_child outside child mode");
    crate::fs::restore(mode.saved);
    // SAFETY: `resume_sp` is the parent's stack as `__lx_clone` left it, with
    // its saved registers; the parent's frames below it are intact because
    // the child ran on its own stack.
    unsafe { __lx_clone_resume(mode.resume_sp, value) }
}

pub(crate) fn new_pid() -> i32 {
    let mut next = NEXT_PID.lock();
    let pid = *next;
    *next += 1;
    pid
}

/// A forked child (`fork.rs`), for `wait4` and `kill`.
pub(crate) fn add_forked(pid: i32, handle: u32) {
    let process = Process::from_handle(Handle::from_raw(HandleValue(handle)));
    CHILDREN.lock().push(Child { pid, process: Some(process), code: None });
}

/// In a forked child: the parent's children are not its own. Their handles
/// are this process's copies, and go.
pub(crate) fn after_fork() {
    CHILDREN.lock().clear();
    // A vfork child that forked: what it borrowed stays with the parent.
    core::mem::forget(CHILD_MODE.lock().take());
}

/// `_exit` in child mode: the child has ended before exec'ing.
pub fn exit_child(code: i32) -> ! {
    let pid = new_pid();
    CHILDREN.lock().push(Child { pid, process: None, code: Some((code & 0xff) as i64) });
    leave_child(pid as i64)
}

/// Read a NULL-terminated array of C strings.
unsafe fn strings(array: *const *const u8) -> Result<Vec<String>, i64> {
    let mut out = Vec::new();
    if array.is_null() {
        return Ok(out);
    }
    for index in 0.. {
        // SAFETY: the Linux contract: a NULL-terminated pointer array.
        let item = unsafe { array.add(index).read() };
        if item.is_null() {
            break;
        }
        // SAFETY: each element is a NUL-terminated string.
        let bytes = unsafe { core::ffi::CStr::from_ptr(item.cast()) }.to_bytes();
        out.push(String::from_utf8_lossy(bytes).into_owned());
    }
    Ok(out)
}

/// A script's `#!` line, as Linux reads it: the interpreter, and at most one
/// argument (the rest of the line, trimmed).
fn interpreter(path: &str) -> Option<(String, Option<String>)> {
    let head = crate::fs::read_head(path, 256)?;
    let line = head.strip_prefix(b"#!")?;
    let line = &line[..line.iter().position(|b| *b == b'\n').unwrap_or(line.len())];
    let line = core::str::from_utf8(line).ok()?.trim();
    let (program, argument) = match line.split_once([' ', '\t']) {
        Some((program, rest)) => (program, Some(rest.trim()).filter(|rest| !rest.is_empty())),
        None => (line, None),
    };
    if program.is_empty() {
        return None;
    }
    Some((String::from(program), argument.map(String::from)))
}

/// Start `path` with `argv` and `envp` and return its pid. A script starts
/// its `#!` interpreter with the script's path, as Linux does.
fn start(path: &str, argv: &[String], envp: &[String]) -> Result<i32, i64> {
    let mut path = String::from(path);
    let mut argv = argv.to_vec();
    // An interpreter may be a script too; Linux allows a few levels.
    for _ in 0..4 {
        let resolved = crate::fs::absolute(&path)?;
        if !crate::fs::is_file(&resolved) {
            return Err(ENOENT);
        }
        let Some((program, argument)) = interpreter(&resolved) else { break };
        let mut next = alloc::vec![program.clone()];
        next.extend(argument);
        next.push(path.clone());
        next.extend(argv.iter().skip(1).cloned());
        path = program;
        argv = next;
    }
    let argv = &argv[..];
    let path = crate::fs::absolute(&path)?;
    if !crate::fs::is_file(&path) {
        return Err(ENOENT);
    }
    let stdin = crate::relay::source(crate::fs::get(0).ok());
    let stdout = crate::relay::sink(crate::fs::get(1).ok());
    let stderr = crate::relay::sink(crate::fs::get(2).ok());
    let relayed = !crate::relay::is_plain(&stdin, &stdout, &stderr);
    // The child starts in our working directory: liblx and the shell's
    // programs both take it from PWD.
    let pwd = alloc::format!("PWD={}", crate::fs::cwd());
    let mut environment: Vec<&str> = envp.iter().map(String::as_str).filter(|var| !var.starts_with("PWD=")).collect();
    environment.push(&pwd);
    let arguments: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();

    let (console, files) = crate::fs::session_channels();
    let network = crate::net::channel();
    // Borrowed views of the session channels: they stay this process's.
    let borrow = |raw: u32| core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(raw))));
    let console = borrow(console);
    let files = borrow(files);
    let network = (network != 0).then(|| borrow(network));
    // A program that draws starts programs that draw: each child gets a
    // display connection of its own, through this one.
    let display = crate::wl::session_display();
    let display = (display != 0).then(|| borrow(display));
    // A child whose streams go elsewhere gets a console this process serves.
    let (served, handed) = if relayed {
        let (served, handed) = Channel::create().map_err(from_error)?;
        (Some(served), Some(handed))
    } else {
        (None, None)
    };
    let launched = libnode::session::launch(
        handed.as_ref().unwrap_or(&console),
        &files,
        display.as_deref(),
        None,
        network.as_deref(),
        &path,
        &arguments,
        &environment,
    );
    // The child holds its own duplicate of the handed end; ours would keep
    // the channel open after it exits, and the relay would never finish.
    drop(handed);
    if let (Ok(_), Some(served)) = (&launched, served) {
        crate::relay::add(served, stdin, stdout, stderr);
    }
    let process = launched
    .map_err(|error| match error {
        libnode::Error::InvalidArgument => ENOEXEC,
        libnode::Error::LimitExceeded => E2BIG,
        other => from_error(other),
    })?;
    let pid = new_pid();
    CHILDREN.lock().push(Child { pid, process: Some(process), code: None });
    Ok(pid)
}

const ENOEXEC: i64 = 8;
const E2BIG: i64 = 7;

/// `execve`. In child mode this is the spawn; otherwise there is no image to
/// replace this one with, so the program runs as a child and this process
/// exits with its status when it ends.
pub unsafe fn execve(path: *const u8, argv: *const *const u8, envp: *const *const u8) -> i64 {
    let parsed = (|| {
        if path.is_null() {
            return Err(EFAULT);
        }
        // SAFETY: the Linux contract: NUL-terminated path and arrays.
        let path = unsafe { core::ffi::CStr::from_ptr(path.cast()) }.to_str().map_err(|_| ENOENT)?;
        // SAFETY: as above.
        Ok((String::from(path), unsafe { strings(argv)? }, unsafe { strings(envp)? }))
    })();
    let (path, argv, envp) = match parsed {
        Ok(parsed) => parsed,
        Err(errno) => return -errno,
    };
    let pid = match start(&path, &argv, &envp) {
        Ok(pid) => pid,
        Err(errno) => return -errno,
    };
    if in_child() {
        drop((path, argv, envp));
        leave_child(pid as i64);
    }
    // This process now only stands in for the program, serving its console
    // and waiting for it: the old image's descriptors go, so that a pipe or
    // pty end the program was never going to hold does not stay open here.
    crate::fs::close_all();
    // Signals sent to this process are meant for the program: it is what
    // runs under this pid now. They go on to it, and this process ends the
    // way the program does.
    let mut status = 0i32;
    loop {
        // SAFETY: `status` is a valid int.
        let waited = unsafe { wait4(pid, &mut status, 0, core::ptr::null_mut()) };
        if waited == -EINTR {
            for signal in crate::signal::take_pending() {
                kill(pid, signal);
            }
            continue;
        }
        break;
    }
    if status & 0x7f != 0 {
        crate::signal::die(status & 0x7f);
    }
    crate::exit((status >> 8) & 0xff)
}

/// The Linux wait status for a NodeOS exit code: a fault ends a process with
/// a negative code (-11 for a page fault), which reads as that signal.
fn wait_status(code: i64) -> i32 {
    if code < 0 {
        (-code as i32) & 0x7f
    } else {
        ((code & 0xff) as i32) << 8
    }
}

/// `wait4`: the status of a child that has ended, waiting for one if asked.
pub unsafe fn wait4(pid: i32, status: *mut i32, options: i32, rusage: *mut u8) -> i64 {
    // Any pid other than a positive one means "any child": there are no
    // process groups.
    let matches = |child: &Child| pid <= 0 || child.pid == pid;
    loop {
        let mut handles: Vec<HandleValue> = Vec::new();
        {
            let mut children = CHILDREN.lock();
            if !children.iter().any(matches) {
                return -ECHILD;
            }
            for child in children.iter_mut().filter(|child| matches(child)) {
                if child.code.is_none() {
                    let process = child.process.as_ref().expect("running child without a process");
                    let ended = // Deadline 1 has passed already: a poll (0 would wait forever).
                    process.handle().wait(Signals::PROCESS_TERMINATED, 1).is_ok_and(|seen| seen.contains(Signals::PROCESS_TERMINATED));
                    if ended {
                        child.code = Some(process.handle().query().map_or(1, |info| info.exit_code));
                    } else {
                        handles.push(process.handle().raw());
                    }
                }
            }
            if let Some(index) = children.iter().position(|child| matches(child) && child.code.is_some()) {
                let child = children.remove(index);
                if !status.is_null() {
                    // SAFETY: the Linux contract: `status` points at an int.
                    unsafe { status.write(wait_status(child.code.unwrap_or(0))) };
                }
                if !rusage.is_null() {
                    // SAFETY: the Linux contract: `struct rusage` is 144 bytes.
                    unsafe { core::ptr::write_bytes(rusage, 0, 144) };
                }
                return child.pid as i64;
            }
        }
        if options & WNOHANG != 0 {
            return 0;
        }
        // A child may be blocked on a request to this process (its output
        // going into a pipe here): serve those while waiting, or neither
        // side would ever move.
        crate::relay::pump();
        let mut items: Vec<(HandleValue, Signals)> = handles.iter().map(|handle| (*handle, Signals::PROCESS_TERMINATED)).collect();
        items.extend(crate::relay::wait_items());
        match libnode::wait::wait_any(&items, 0) {
            Ok(_) => {}
            Err(libnode::Error::Interrupted) => return -EINTR,
            Err(_) => return -EIO,
        }
        crate::relay::pump();
    }
}

/// `kill(pid, signal)` for a child this process started. `SIGKILL` ends it
/// in the kernel (`process_kill`); any other signal interrupts it
/// (`process_interrupt`), so a Linux child runs its handler or takes the
/// default action, and a NodeOS program, which has no handlers, ends.
/// `wait4` then reports it as killed by that signal.
pub fn kill(pid: i32, signal: i32) -> i64 {
    let children = CHILDREN.lock();
    let Some(child) = children.iter().find(|child| child.pid == pid) else { return -ESRCH };
    let Some(process) = child.process.as_ref().filter(|_| child.code.is_none()) else {
        // Ended but not yet reaped: a zombie, which Linux lets you signal.
        return 0;
    };
    if signal == 0 {
        return 0;
    }
    let handle = process.handle().raw().0 as u64;
    // SAFETY: scalar arguments; the handle carries MANAGE_PROCESS, since
    // this process created the child.
    let raw = unsafe {
        if signal == crate::signal::SIGKILL {
            libnode::sys::syscall2(nodeos_abi::Syscall::ProcessKill, handle, (-(signal as i64)) as u64)
        } else {
            libnode::sys::syscall2(nodeos_abi::Syscall::ProcessInterrupt, handle, 1u64 << signal)
        }
    };
    match libnode::sys::status(raw) {
        Ok(_) => 0,
        // It ended on its own in the meantime.
        Err(libnode::Error::BadState) => 0,
        Err(error) => -from_error(error),
    }
}
