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
//! What a started program inherits: the console as descriptors 0 to 2, the
//! filesystem, the network if this process has it, its arguments, its
//! environment and the working directory (as `PWD`). Other descriptors do
//! not cross: a NodeOS process has no way yet to hand another one an open
//! file. A child whose standard streams were redirected elsewhere is still
//! started, on the console, and liblx logs that it did so.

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
    returned = sym child_returned,
    options(att_syntax),
);

extern "C" {
    fn __lx_clone_resume(resume_sp: u64, value: i64) -> !;
}

/// Enter child mode, or refuse the clone with `-errno`.
extern "C" fn clone_enter(flags: u64, resume_sp: u64) -> i64 {
    if flags & (CLONE_VM | CLONE_VFORK) != CLONE_VM | CLONE_VFORK {
        // A thread: not yet (docs/MUSL.md, K2). pthread_create sees EAGAIN.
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

fn new_pid() -> i32 {
    let mut next = NEXT_PID.lock();
    let pid = *next;
    *next += 1;
    pid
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

/// Start `path` with `argv` and `envp` and return its pid.
fn start(path: &str, argv: &[String], envp: &[String]) -> Result<i32, i64> {
    let path = crate::fs::absolute(path)?;
    if !crate::fs::is_file(&path) {
        return Err(ENOENT);
    }
    for fd in 0..3 {
        if !crate::fs::is_console(fd) {
            libnode::println!("lx: {path}: descriptor {fd} is not the console; the child gets the console");
        }
    }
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
    let process = libnode::session::launch(
        &console,
        &files,
        None,
        None,
        network.as_deref(),
        &path,
        &arguments,
        &environment,
    )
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
    let mut status = 0i32;
    // SAFETY: `status` is a valid int.
    unsafe { wait4(pid, &mut status, 0, core::ptr::null_mut()) };
    let code = if status & 0x7f != 0 { 128 + (status & 0x7f) } else { (status >> 8) & 0xff };
    crate::exit(code)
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
        let items: Vec<(HandleValue, Signals)> = handles.iter().map(|handle| (*handle, Signals::PROCESS_TERMINATED)).collect();
        if libnode::wait::wait_any(&items, 0).is_err() {
            return -EIO;
        }
    }
}
