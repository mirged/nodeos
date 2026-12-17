//! Descriptors: the console as a terminal, and files over the filesystem
//! channel.
//!
//! A descriptor names an [`Object`] in a table owned by this process. Nothing
//! about it means anything to another process -- the capability behind it is
//! the channel, and the node identifier the filesystem service handed back is
//! scoped to that channel -- which is why `dup` is a table operation here and
//! not a request to anyone.
//!
//! Requests go out with raw `channel_call`s into caller-owned buffers rather
//! than through `libnode::Channel::call`: a `read` replies straight into the
//! program's own buffer, and libnode's allocator never reclaims the large
//! reply buffers `call` would allocate for each one.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use libnode::sync::SpinLock;
use net::ready;
use nodeos_abi::message::{MessageDescriptor, MessageFlags};
use nodeos_abi::{proto, Syscall};

use crate::errno::*;
use crate::AT_FDCWD;

/// Largest read or write the filesystem service performs in one request.
const MAX_IO: usize = 32 * 1024;
const MAX_PATH: usize = 4096;

static CONSOLE: AtomicU32 = AtomicU32::new(0);
static FILES: AtomicU32 = AtomicU32::new(0);
static CWD: SpinLock<String> = SpinLock::new(String::new());

/// Console input mode, as the last `tcsetattr` set it: non-zero when a program
/// turned off `ICANON` and `ECHO` and is reading keys itself.
static CONSOLE_RAW: AtomicU32 = AtomicU32::new(0);

/// Record the session channels. Called once, by startup.
pub fn init(console: Option<u32>, files: Option<u32>, cwd: Option<&str>) {
    CONSOLE.store(console.unwrap_or(0), Ordering::Relaxed);
    FILES.store(files.unwrap_or(0), Ordering::Relaxed);
    // The launcher's working directory (the shell passes PWD), or the root.
    match cwd {
        Some(path) if path.starts_with('/') => CWD.lock().push_str(path),
        _ => CWD.lock().push('/'),
    }
    let mut table = TABLE.lock();
    for kind in [Tty::Input, Tty::Output, Tty::Error] {
        table.push(Some(Arc::new(SpinLock::new(Object::Tty(kind)))));
    }
}

// ---------------------------------------------------------------------------
// Channel calls
// ---------------------------------------------------------------------------

/// A request buffer: a header and up to [`MAX_IO`] bytes of data. A call
/// can block for as long as a person takes to type a line, so a thread that
/// finds the buffer in use builds its request on the heap instead of waiting.
struct Scratch(UnsafeCell<[u8; MAX_IO + 256]>);
// SAFETY: used only by the thread that set `SCRATCH_BUSY`.
unsafe impl Sync for Scratch {}
static SCRATCH: Scratch = Scratch(UnsafeCell::new([0; MAX_IO + 256]));
static SCRATCH_BUSY: AtomicBool = AtomicBool::new(false);

/// Releases [`SCRATCH`] when the call that claimed it returns.
struct ScratchClaim;

impl Drop for ScratchClaim {
    fn drop(&mut self) {
        SCRATCH_BUSY.store(false, Ordering::Release);
    }
}

/// Send `kind` with the concatenation of `parts` as its payload, and receive
/// the reply payload into `reply`. Returns the reply's length, or the errno
/// the failure means.
pub(crate) fn call(
    channel: u32,
    kind: u32,
    parts: &[&[u8]],
    reply: &mut [u8],
) -> Result<usize, i64> {
    if channel == 0 {
        return Err(EBADF);
    }
    let mut heap = Vec::new();
    let (_claim, scratch): (Option<ScratchClaim>, &mut [u8]) = if !SCRATCH_BUSY.swap(true, Ordering::Acquire) {
        // SAFETY: this thread set `SCRATCH_BUSY`, so this is the only
        // reference until the claim drops.
        (Some(ScratchClaim), unsafe { &mut *SCRATCH.0.get() })
    } else {
        heap.resize(parts.iter().map(|part| part.len()).sum(), 0);
        (None, &mut heap[..])
    };
    let mut len = 0;
    for part in parts {
        if len + part.len() > scratch.len() {
            return Err(EINVAL);
        }
        scratch[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    // An error reply carries a four-byte status, which needs somewhere to
    // land even when the caller expects no payload.
    let mut status = [0u8; 4];
    let (reply_ptr, reply_cap) = if reply.len() >= 4 {
        (reply.as_mut_ptr(), reply.len())
    } else {
        (status.as_mut_ptr(), status.len())
    };
    let request = MessageDescriptor {
        kind,
        flags: MessageFlags::REQUEST.0,
        txid: 0,
        payload: scratch.as_ptr() as u64,
        payload_len: len as u32,
        handle_count: 0,
        handles: 0,
    };
    let mut response = MessageDescriptor {
        kind: 0,
        flags: 0,
        txid: 0,
        payload: reply_ptr as u64,
        payload_len: reply_cap as u32,
        handle_count: 0,
        handles: 0,
    };
    // SAFETY: both descriptors point at live buffers of the declared sizes.
    let raw = unsafe {
        libnode::sys::syscall3(
            Syscall::ChannelCall,
            channel as u64,
            &request as *const _ as u64,
            &mut response as *mut _ as u64,
        )
    };
    libnode::sys::ok(raw).map_err(from_error)?;
    let got = response.payload_len as usize;
    if MessageFlags(response.flags).contains(MessageFlags::ERROR) {
        // SAFETY: `reply_ptr` has at least four bytes.
        let bytes = unsafe { core::slice::from_raw_parts(reply_ptr, 4) };
        return Err(proto::decode_error(bytes).map(from_error).unwrap_or(EIO));
    }
    // A caller that passed no buffer wanted only success or failure.
    if reply.len() < 4 {
        return Ok(0);
    }
    Ok(got)
}

fn files() -> u32 {
    FILES.load(Ordering::Relaxed)
}

fn decode<T: Copy>(bytes: &[u8]) -> Result<T, i64> {
    proto::decode::<T>(bytes).ok_or(EIO)
}

fn fs_open(path: &str) -> Result<proto::FsOpenReply, i64> {
    let mut reply = [0u8; 64];
    let len = call(files(), proto::FS_OPEN, &[path.as_bytes()], &mut reply)?;
    decode(&reply[..len])
}

fn fs_create(path: &str, directory: bool) -> Result<proto::FsOpenReply, i64> {
    let kind = if directory { proto::FS_MKDIR } else { proto::FS_CREATE };
    let mut reply = [0u8; 64];
    let len = call(files(), kind, &[path.as_bytes()], &mut reply)?;
    decode(&reply[..len])
}

fn fs_close(node: u64) {
    let request = proto::Encoded::new(proto::FsCloseRequest { node });
    let _ = call(files(), proto::FS_CLOSE, &[request.bytes()], &mut []);
}

fn fs_stat(path: &str) -> Result<proto::FsStat, i64> {
    let mut reply = [0u8; 64];
    let len = call(files(), proto::FS_STAT, &[path.as_bytes()], &mut reply)?;
    decode(&reply[..len])
}

fn fs_read(node: u64, offset: u64, out: &mut [u8]) -> Result<usize, i64> {
    let mut done = 0;
    while done < out.len() {
        let want = (out.len() - done).min(MAX_IO);
        let request = proto::Encoded::new(proto::FsReadRequest {
            node,
            offset: offset + done as u64,
            length: want as u32,
            _reserved: 0,
        });
        // `call` reads a reply buffer under four bytes as "no payload wanted"
        // (an error status needs four), so a 1-3 byte read -- which musl's
        // stdio makes all the time, as the first part of a `readv` -- goes
        // through a buffer of four and is copied out.
        let got = if want < 4 {
            let mut small = [0u8; 4];
            let got = call(files(), proto::FS_READ, &[request.bytes()], &mut small)?.min(want);
            out[done..done + got].copy_from_slice(&small[..got]);
            got
        } else {
            call(files(), proto::FS_READ, &[request.bytes()], &mut out[done..done + want])?
        };
        done += got;
        if got < want {
            break;
        }
    }
    Ok(done)
}

fn fs_write(node: u64, offset: u64, data: &[u8]) -> Result<usize, i64> {
    let mut done = 0;
    while done < data.len() {
        let chunk = &data[done..(done + MAX_IO).min(data.len())];
        let header = proto::Encoded::new(proto::FsWriteHeader {
            node,
            offset: offset + done as u64,
            length: chunk.len() as u32,
            _reserved: 0,
        });
        let mut reply = [0u8; 64];
        let len = call(files(), proto::FS_WRITE, &[header.bytes(), chunk], &mut reply)?;
        let written = decode::<proto::FsWriteHeader>(&reply[..len])?.length as usize;
        done += written;
        if written < chunk.len() {
            break;
        }
    }
    Ok(done)
}

fn fs_truncate(node: u64, length: u64) -> Result<(), i64> {
    let request = proto::Encoded::new(proto::FsTruncateRequest { node, length });
    call(files(), proto::FS_TRUNCATE, &[request.bytes()], &mut []).map(|_| ())
}

// ---------------------------------------------------------------------------
// The descriptor table
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tty {
    Input,
    Output,
    Error,
}

pub(crate) struct File {
    node: u64,
    path: String,
    offset: u64,
    size: u64,
    flags: i32,
}

pub(crate) struct Dir {
    node: u64,
    path: String,
    /// `(name, is_directory)`, fetched on the first `getdents64`.
    entries: Option<Vec<(String, bool)>>,
    position: usize,
}

/// A file this process answers itself, such as `/etc/resolv.conf`: the bytes
/// come from the network service, not from the disk.
pub(crate) struct MemFile {
    content: Vec<u8>,
    offset: usize,
}

/// One end of a pipe (`pipe.rs`). A program this process starts can be on
/// the other end: its console is then served by this process (`relay.rs`),
/// which moves what it writes into the pipe and answers its reads from it.
pub(crate) struct PipeEnd {
    pub(crate) pipe: Arc<SpinLock<Pipe>>,
    write: bool,
    nonblock: bool,
}

pub(crate) use crate::pipe::Pipe;

pub(crate) enum Object {
    Tty(Tty),
    /// `/dev/null`: reads end at once, writes vanish.
    Null,
    /// `/dev/urandom` and `/dev/random`: reads are random bytes, writes
    /// (entropy a program offers) vanish.
    Random,
    /// One end of a Unix-domain stream socket (`unix.rs`).
    Unix(crate::unix::UnixEnd),
    /// A `memfd`: a memory object (`unix.rs`).
    Memfd(crate::unix::Memfd),
    /// An `epoll` instance: the descriptors it watches.
    Epoll(Vec<EpollInterest>),
    /// An `eventfd`: a counter.
    EventFd(EventFd),
    File(File),
    Dir(Dir),
    Socket(crate::net::Socket),
    Mem(MemFile),
    Pipe(PipeEnd),
    /// A NodeOS handle the program holds, for `poll` (`native.rs`).
    Handle(u32),
    /// One end of a pseudo-terminal (`pty.rs`).
    Pty(crate::pty::Shared),
    /// A terminal another process passed this one (`SCM_RIGHTS`): its
    /// console channel.
    Term(Term),
}

/// A console channel received from another process, used as a terminal:
/// what `Object::Tty` is for this process's own console.
pub(crate) struct Term {
    handle: u32,
    kind: Tty,
    /// Raw mode, as `tcsetattr` on this descriptor set it.
    raw: bool,
    /// The rest of the last line or key read.
    pending: (Vec<u8>, usize),
    /// [`STREAMS`]'s answer for this console: 0 until asked.
    streams: u32,
}

impl Drop for Term {
    fn drop(&mut self) {
        // SAFETY: scalar argument; the handle is this descriptor's own.
        unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, self.handle as u64) };
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        match self {
            Object::File(file) => fs_close(file.node),
            // Node 0: a listing liblx made up (`synthetic_dir`).
            Object::Dir(dir) if dir.node == 0 => {}
            Object::Dir(dir) => fs_close(dir.node),
            Object::Socket(socket) => crate::net::close(socket),
            Object::Pipe(end) => {
                let mut pipe = end.pipe.lock();
                if end.write {
                    pipe.close_write();
                } else {
                    pipe.close_read();
                }
            }
            Object::Tty(_) | Object::Mem(_) | Object::Null | Object::Random | Object::Unix(_) | Object::Memfd(_) | Object::Epoll(_)
            | Object::EventFd(_) | Object::Handle(_) | Object::Pty(_) | Object::Term(_) => {}
        }
    }
}

pub(crate) type Entry = Arc<SpinLock<Object>>;

static TABLE: SpinLock<Vec<Option<Entry>>> = SpinLock::new(Vec::new());

/// Highest descriptor plus one, like `RLIMIT_NOFILE`.
const MAX_FDS: usize = 256;

pub(crate) fn get(fd: i32) -> Result<Entry, i64> {
    let table = TABLE.lock();
    table.get(fd as usize).and_then(|slot| slot.clone()).ok_or(EBADF)
}

fn install_at_least(entry: Entry, minimum: usize) -> i64 {
    let mut table = TABLE.lock();
    let free = (minimum..table.len()).find(|&fd| table[fd].is_none());
    let fd = match free {
        Some(fd) => fd,
        None => {
            let fd = table.len().max(minimum);
            if fd >= MAX_FDS {
                return -EMFILE;
            }
            table.resize(fd + 1, None);
            fd
        }
    };
    table[fd] = Some(entry);
    fd as i64
}

pub fn close(fd: i32) -> i64 {
    let entry = {
        let mut table = TABLE.lock();
        match table.get_mut(fd as usize) {
            Some(slot @ Some(_)) => slot.take(),
            _ => return -EBADF,
        }
    };
    // The object (and its FS_CLOSE) goes when the last descriptor sharing it
    // does, outside the table lock.
    drop(entry);
    // Closing a pipe a started program reads from is its end of file.
    crate::relay::pump();
    0
}

/// Put a freshly opened socket in the descriptor table, and return its number.
pub fn install_socket(socket: crate::net::Socket) -> i64 {
    install_at_least(Arc::new(SpinLock::new(Object::Socket(socket))), 0)
}

pub fn dup(fd: i32, minimum: usize) -> i64 {
    match get(fd) {
        Ok(entry) => install_at_least(entry, minimum),
        Err(errno) => -errno,
    }
}

pub fn dup2(old: i32, new: i32) -> i64 {
    let entry = match get(old) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    if old == new {
        return new as i64;
    }
    if new < 0 || new as usize >= MAX_FDS {
        return -EBADF;
    }
    let previous = {
        let mut table = TABLE.lock();
        if table.len() <= new as usize {
            table.resize(new as usize + 1, None);
        }
        table[new as usize].replace(entry)
    };
    drop(previous);
    new as i64
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

unsafe fn c_str<'a>(pointer: *const u8) -> Result<&'a str, i64> {
    if pointer.is_null() {
        return Err(EFAULT);
    }
    let mut len = 0;
    // SAFETY: the Linux contract: a NUL-terminated string.
    while unsafe { pointer.add(len).read() } != 0 {
        len += 1;
        if len >= MAX_PATH {
            return Err(ENAMETOOLONG);
        }
    }
    // SAFETY: `len` bytes were just read.
    let bytes = unsafe { core::slice::from_raw_parts(pointer, len) };
    core::str::from_utf8(bytes).map_err(|_| EINVAL)
}

/// Turn `path`, relative to `dirfd`, into the absolute, normalised path the
/// filesystem service expects.
fn resolve(dirfd: i32, path: &str) -> Result<String, i64> {
    let base = if path.starts_with('/') {
        String::from("/")
    } else if dirfd == AT_FDCWD {
        CWD.lock().clone()
    } else {
        let entry = get(dirfd)?;
        let object = entry.lock();
        match &*object {
            Object::Dir(dir) => dir.path.clone(),
            _ => return Err(ENOTDIR),
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    let mut out = String::new();
    for part in &parts {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(crate::linux::map_path(out))
}

// ---------------------------------------------------------------------------
// open / read / write
// ---------------------------------------------------------------------------

const O_ACCMODE: i32 = 3;
const O_RDONLY: i32 = 0;
const O_CREAT: i32 = 0x40;
const O_EXCL: i32 = 0x80;
const O_TRUNC: i32 = 0x200;
const O_APPEND: i32 = 0x400;
const O_DIRECTORY: i32 = 0x10000;
const O_RDWR: i32 = 2;
const O_NONBLOCK: i32 = 0o4000;

pub unsafe fn openat(dirfd: i32, path: *const u8, flags: i32) -> i64 {
    // SAFETY: forwarded contract.
    match unsafe { c_str(path) }.and_then(|path| open_path(dirfd, path, flags)) {
        Ok(fd) => fd,
        Err(errno) => -errno,
    }
}

fn open_path(dirfd: i32, path: &str, flags: i32) -> Result<i64, i64> {
    let path = resolve(dirfd, path)?;
    // Files the network service supplies, for musl's resolver: there is no
    // `/etc` on the disk, and these two are the only paths a program reads
    // before it can reach the network at all.
    if path == "/dev/null" {
        return Ok(install_at_least(Arc::new(SpinLock::new(Object::Null)), 0));
    }
    if path == "/dev/urandom" || path == "/dev/random" {
        return Ok(install_at_least(Arc::new(SpinLock::new(Object::Random)), 0));
    }
    if path == "/dev/ptmx" {
        let master = crate::pty::open_master()?;
        return Ok(install_at_least(Arc::new(SpinLock::new(Object::Pty(master))), 0));
    }
    if let Some(number) = path.strip_prefix("/dev/pts/").and_then(|n| n.parse::<u32>().ok()) {
        let slave = crate::pty::open_slave(number)?;
        return Ok(install_at_least(Arc::new(SpinLock::new(Object::Pty(slave))), 0));
    }
    if let Some(entries) = synthetic_dir(&path) {
        if flags & O_ACCMODE != O_RDONLY {
            return Err(EISDIR);
        }
        let object = Object::Dir(Dir { node: 0, path, entries: Some(entries), position: 0 });
        return Ok(install_at_least(Arc::new(SpinLock::new(object)), 0));
    }
    if path == "/dev/tty" {
        // The controlling terminal: this process's console.
        return Ok(install_at_least(Arc::new(SpinLock::new(Object::Tty(Tty::Output))), 0));
    }
    let linux_path = crate::linux::unmap_path(&path);
    if let Some(content) = crate::net::synthetic_file(linux_path).or_else(|| crate::linux::synthetic_file(linux_path)) {
        if flags & O_ACCMODE != O_RDONLY {
            return Err(EACCES);
        }
        let object = Object::Mem(MemFile { content: content.into_bytes(), offset: 0 });
        return Ok(install_at_least(Arc::new(SpinLock::new(object)), 0));
    }
    let node = match fs_open(&path) {
        Ok(node) => {
            if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
                fs_close(node.node);
                return Err(EEXIST);
            }
            node
        }
        Err(ENOENT) if flags & O_CREAT != 0 => fs_create(&path, false)?,
        Err(errno) => return Err(errno),
    };
    let object = if node.kind == proto::fs_kind::DIRECTORY {
        if flags & O_ACCMODE != O_RDONLY {
            fs_close(node.node);
            return Err(EISDIR);
        }
        Object::Dir(Dir { node: node.node, path, entries: None, position: 0 })
    } else {
        if flags & O_DIRECTORY != 0 {
            fs_close(node.node);
            return Err(ENOTDIR);
        }
        let mut size = node.size;
        if flags & O_TRUNC != 0 && flags & O_ACCMODE != O_RDONLY && size != 0 {
            if let Err(errno) = fs_truncate(node.node, 0) {
                fs_close(node.node);
                return Err(errno);
            }
            size = 0;
        }
        Object::File(File { node: node.node, path, offset: 0, size, flags })
    };
    Ok(install_at_least(Arc::new(SpinLock::new(object)), 0))
}

pub unsafe fn read(fd: i32, buf: *mut u8, len: usize) -> i64 {
    // SAFETY: the Linux contract: `buf` has `len` writable bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    match &mut *object {
        Object::Tty(Tty::Input) => read_console(out),
        // `/dev/tty` opened for reading and writing.
        Object::Tty(_) => read_console(out),
        Object::Term(term) => read_term(term, out),
        Object::Pty(pty) => {
            let (pty, nonblock) = (pty.clone(), pty.lock().nonblock);
            drop(object);
            crate::pty::read(&pty, out, nonblock)
        }
        Object::Null => 0,
        Object::Random => {
            crate::fill_random(out);
            out.len() as i64
        }
        Object::Memfd(memfd) => crate::unix::transfer(memfd, out.as_mut_ptr(), out.len(), false),
        Object::Epoll(_) | Object::Handle(_) => -EINVAL,
        Object::EventFd(_) => {
            drop(object);
            return read_eventfd(fd, out);
        }
        Object::Unix(end) => {
            let nonblock = end.nonblock;
            drop(object);
            return read_unix(fd, out, nonblock).0;
        }
        Object::Dir(_) => -EISDIR,
        Object::Socket(socket) => crate::net::recv(socket, out, None),
        Object::Pipe(end) if end.write => -EBADF,
        Object::Pipe(end) => {
            // Not under the descriptor's lock: waiting here serves the
            // programs that write into the pipe, which locks their ends.
            let (pipe, nonblock) = (end.pipe.clone(), end.nonblock);
            drop(object);
            read_pipe(&pipe, out, nonblock)
        }
        Object::Mem(mem) => {
            let available = mem.content.len().saturating_sub(mem.offset);
            let got = available.min(out.len());
            out[..got].copy_from_slice(&mem.content[mem.offset..mem.offset + got]);
            mem.offset += got;
            got as i64
        }
        Object::File(file) => match fs_read(file.node, file.offset, out) {
            Ok(got) => {
                file.offset += got as u64;
                got as i64
            }
            Err(errno) => -errno,
        },
    }
}

fn read_pipe(pipe: &Arc<SpinLock<Pipe>>, out: &mut [u8], nonblock: bool) -> i64 {
    loop {
        let wait = {
            let mut pipe = pipe.lock();
            pipe.fill();
            if !pipe.data.is_empty() {
                let got = pipe.data.len().min(out.len());
                for (slot, byte) in out.iter_mut().zip(pipe.data.drain(..got)) {
                    *slot = byte;
                }
                return got as i64;
            }
            if !pipe.writer_open {
                return 0;
            }
            pipe.read_wait()
        };
        if nonblock {
            return -EAGAIN;
        }
        // Programs this process started may be what fills it: serve them
        // while waiting.
        if crate::relay::wait_with(0, &[wait]) {
            return -EINTR;
        }
        crate::relay::pump();
    }
}

/// Whether a read of the pipe would not block: it has data, or it is at end
/// of file.
fn pipe_readable(pipe: &Arc<SpinLock<Pipe>>) -> bool {
    pipe.lock().readable()
}

/// Write all of `data` into a pipe, waiting for room unless `nonblock`.
fn write_pipe(pipe: &Arc<SpinLock<Pipe>>, data: &[u8], nonblock: bool) -> i64 {
    let mut written = 0;
    loop {
        let (sent, wait) = {
            let mut pipe = pipe.lock();
            (pipe.try_send(&data[written..]), pipe.write_wait())
        };
        match sent {
            Ok(n) => written += n,
            Err(errno) => {
                if errno == EPIPE {
                    crate::signal::raise_process(13); // SIGPIPE
                }
                return if written > 0 { written as i64 } else { -errno };
            }
        }
        if written == data.len() {
            break;
        }
        if nonblock {
            return if written > 0 { written as i64 } else { -EAGAIN };
        }
        crate::relay::pump();
        if crate::relay::wait_with(0, &[wait]) {
            return if written > 0 { written as i64 } else { -EINTR };
        }
    }
    // A started program may be waiting for this line.
    crate::relay::pump();
    written as i64
}

pub unsafe fn pread(fd: i32, buf: *mut u8, len: usize, offset: u64) -> i64 {
    // SAFETY: as `read`.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let object = entry.lock();
    match &*object {
        Object::File(file) => fs_read(file.node, offset, out).map_or_else(|e| -e, |n| n as i64),
        _ => -ESPIPE,
    }
}

pub unsafe fn write(fd: i32, buf: *const u8, len: usize) -> i64 {
    // SAFETY: the Linux contract: `buf` has `len` readable bytes.
    let data = unsafe { core::slice::from_raw_parts(buf, len) };
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    match &mut *object {
        Object::Tty(Tty::Input) => write_console(Tty::Output, data),
        Object::Tty(kind) => write_console(*kind, data),
        Object::Term(term) => write_console_on(term.handle, term.kind, data),
        Object::Pty(pty) => {
            let (pty, nonblock) = (pty.clone(), pty.lock().nonblock);
            drop(object);
            crate::pty::write(&pty, data, nonblock)
        }
        Object::Dir(_) => -EISDIR,
        Object::Socket(socket) => crate::net::send(socket, data, None),
        Object::Mem(_) => -EACCES,
        Object::Null | Object::Random => data.len() as i64,
        Object::Memfd(memfd) => crate::unix::transfer(memfd, data.as_ptr() as *mut u8, data.len(), true),
        Object::Unix(end) if end.stream.is_some() => {
            let nonblock = end.nonblock;
            drop(object);
            write_unix(fd, data, Vec::new(), nonblock)
        }
        Object::Unix(end) => crate::unix::send(end, data, Vec::new()),
        Object::Epoll(_) | Object::Handle(_) => -EINVAL,
        Object::EventFd(counter) => {
            if data.len() < 8 {
                return -EINVAL;
            }
            let add = u64::from_ne_bytes(data[..8].try_into().unwrap());
            counter.value = counter.value.saturating_add(add);
            8
        }
        Object::Pipe(end) if !end.write => -EBADF,
        Object::Pipe(end) => {
            let (pipe, nonblock) = (end.pipe.clone(), end.nonblock);
            drop(object);
            write_pipe(&pipe, data, nonblock)
        }
        Object::File(file) => {
            if file.flags & O_ACCMODE == O_RDONLY {
                return -EBADF;
            }
            if file.flags & O_APPEND != 0 {
                // The end as it is now: another process (a forked child
                // sharing this descriptor) may have written since.
                if let Ok(stat) = fs_stat(&file.path) {
                    file.size = file.size.max(stat.size);
                }
                file.offset = file.size;
            }
            match fs_write(file.node, file.offset, data) {
                Ok(written) => {
                    file.offset += written as u64;
                    file.size = file.size.max(file.offset);
                    written as i64
                }
                Err(errno) => -errno,
            }
        }
    }
}

pub unsafe fn pwrite(fd: i32, buf: *const u8, len: usize, offset: u64) -> i64 {
    // SAFETY: as `write`.
    let data = unsafe { core::slice::from_raw_parts(buf, len) };
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    match &mut *object {
        Object::File(file) => match fs_write(file.node, offset, data) {
            Ok(written) => {
                file.size = file.size.max(offset + written as u64);
                written as i64
            }
            Err(errno) => -errno,
        },
        _ => -ESPIPE,
    }
}

/// `struct iovec`.
#[repr(C)]
pub struct IoVec {
    base: *mut u8,
    len: usize,
}

pub unsafe fn readv(fd: i32, iov: *const IoVec, count: usize) -> i64 {
    let mut total = 0i64;
    for index in 0..count {
        // SAFETY: the Linux contract: `count` iovecs.
        let vec = unsafe { &*iov.add(index) };
        // SAFETY: forwarded contract.
        let got = unsafe { read(fd, vec.base, vec.len) };
        if got < 0 {
            return if total > 0 { total } else { got };
        }
        total += got;
        if (got as usize) < vec.len {
            break;
        }
    }
    total
}

pub unsafe fn writev(fd: i32, iov: *const IoVec, count: usize) -> i64 {
    let mut total = 0i64;
    for index in 0..count {
        // SAFETY: the Linux contract: `count` iovecs.
        let vec = unsafe { &*iov.add(index) };
        if vec.len == 0 {
            continue;
        }
        // SAFETY: forwarded contract.
        let wrote = unsafe { write(fd, vec.base, vec.len) };
        if wrote < 0 {
            return if total > 0 { total } else { wrote };
        }
        total += wrote;
        if (wrote as usize) < vec.len {
            break;
        }
    }
    total
}

pub fn lseek(fd: i32, offset: i64, whence: i32) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    if let Object::Mem(mem) = &mut *object {
        let base = match whence {
            0 => 0,
            1 => mem.offset as i64,
            2 => mem.content.len() as i64,
            _ => return -EINVAL,
        };
        let target = base + offset;
        if target < 0 {
            return -EINVAL;
        }
        mem.offset = target as usize;
        return target;
    }
    let Object::File(file) = &mut *object else { return -ESPIPE };
    let base = match whence {
        0 => 0,
        1 => file.offset as i64,
        2 => file.size as i64,
        _ => return -EINVAL,
    };
    let target = base + offset;
    if target < 0 {
        return -EINVAL;
    }
    file.offset = target as u64;
    target
}

pub fn ftruncate(fd: i32, length: u64) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    if let Object::Memfd(memfd) = &mut *object {
        return crate::unix::resize(memfd, length);
    }
    let Object::File(file) = &mut *object else { return -EINVAL };
    match fs_truncate(file.node, length) {
        Ok(()) => {
            file.size = length;
            0
        }
        Err(errno) => -errno,
    }
}

/// Copy `len` bytes of file `fd` at `offset` into memory object `vmo`, for a
/// private file mapping. Bytes past the end of the file stay zero.
/// The path of the file open on `fd`, if it is one (for `mm`'s record of
/// what each mapping came from).
pub fn file_path(fd: i32) -> Option<String> {
    let entry = get(fd).ok()?;
    let object = entry.lock();
    match &*object {
        Object::File(file) => Some(file.path.clone()),
        _ => None,
    }
}

pub fn fill_vmo(fd: i32, vmo: u64, offset: u64, len: u64) -> Result<(), i64> {
    let entry = get(fd)?;
    let object = entry.lock();
    let Object::File(file) = &*object else { return Err(EACCES) };
    let mut chunk = alloc::vec![0u8; MAX_IO];
    let mut done = 0u64;
    while done < len {
        let want = (len - done).min(MAX_IO as u64) as usize;
        let got = fs_read(file.node, offset + done, &mut chunk[..want])?;
        if got == 0 {
            break;
        }
        // SAFETY: `chunk[..got]` is a valid readable slice.
        let raw = unsafe {
            libnode::sys::syscall6(Syscall::MemoryTransfer, vmo, done, chunk.as_ptr() as u64, got as u64, 1, 0)
        };
        libnode::sys::ok(raw).map_err(from_error)?;
        done += got as u64;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The console as a terminal
// ---------------------------------------------------------------------------

/// What remains of the last line the console returned, for reads smaller
/// than a line.
static PENDING_INPUT: SpinLock<(Vec<u8>, usize)> = SpinLock::new((Vec::new(), 0));

fn read_console(out: &mut [u8]) -> i64 {
    let mut pending = PENDING_INPUT.lock();
    if pending.1 >= pending.0.len() {
        if console_raw() {
            // Raw mode, as `tcsetattr` asked for: the console hands over one
            // key press at a time, does no editing and echoes nothing. Control
            // keys, arrows and the delete/home/end block become the bytes a
            // Linux program expects, because the program is doing its own
            // editing and drawing.
            let mut key = [0u8; 32];
            let got = match call(
                CONSOLE.load(Ordering::Relaxed),
                proto::CONSOLE_READ_KEY,
                &[],
                &mut key,
            ) {
                Ok(got) => got,
                Err(EINTR) => return -EINTR,
                Err(_) => {
                    // A console that went away is end of file.
                    hang_up(CONSOLE.load(Ordering::Relaxed));
                    return 0;
                }
            };
            let key = match decode::<proto::ConsoleKey>(&key[..got]) {
                Ok(key) => key,
                Err(errno) => return errno,
            };
            let mut bytes = [0u8; 8];
            let n = key_bytes(key, &mut bytes);
            *pending = (bytes[..n].to_vec(), 0);
        } else {
            // Canonical mode, as the console provides it: it edits and echoes
            // the line itself and replies when Enter is pressed.
            let mut line = alloc::vec![0u8; 1024];
            let got = match call(
                CONSOLE.load(Ordering::Relaxed),
                proto::CONSOLE_READ_LINE,
                &[],
                &mut line,
            ) {
                Ok(got) => got,
                // A signal, or Ctrl+C abandoning the line.
                Err(EINTR) => return -EINTR,
                Err(_) => {
                    hang_up(CONSOLE.load(Ordering::Relaxed));
                    return 0;
                }
            };
            line.truncate(got);
            line.push(b'\n');
            *pending = (line, 0);
        }
    }
    let available = &pending.0[pending.1..];
    let n = available.len().min(out.len());
    out[..n].copy_from_slice(&available[..n]);
    pending.1 += n;
    n as i64
}

/// `read` of a passed terminal: as [`read_console`], on its channel and
/// in its own mode.
fn read_term(term: &mut Term, out: &mut [u8]) -> i64 {
    if term.pending.1 >= term.pending.0.len() {
        let mut reply = [0u8; 1024];
        if term.raw {
            let got = match call(term.handle, proto::CONSOLE_READ_KEY, &[], &mut reply) {
                Ok(got) => got,
                Err(EINTR) => return -EINTR,
                Err(_) => return 0,
            };
            let key = match decode::<proto::ConsoleKey>(&reply[..got]) {
                Ok(key) => key,
                Err(errno) => return -errno,
            };
            let mut bytes = [0u8; 8];
            let n = key_bytes(key, &mut bytes);
            term.pending = (bytes[..n].to_vec(), 0);
        } else {
            let got = match call(term.handle, proto::CONSOLE_READ_LINE, &[], &mut reply) {
                Ok(got) => got,
                Err(EINTR) => return -EINTR,
                Err(_) => return 0,
            };
            let mut line = reply[..got].to_vec();
            line.push(b'\n');
            term.pending = (line, 0);
        }
    }
    let available = &term.pending.0[term.pending.1..];
    let n = available.len().min(out.len());
    out[..n].copy_from_slice(&available[..n]);
    term.pending.1 += n;
    n as i64
}

/// Whether a read of a passed terminal would return at once: as
/// [`tty_input_ready`].
fn term_ready(term: &mut Term) -> bool {
    if term.pending.1 < term.pending.0.len() || !term.raw {
        return true;
    }
    let mut reply = [0u8; 32];
    let Ok(got) = call(term.handle, proto::CONSOLE_TRY_READ_KEY, &[], &mut reply) else { return false };
    let Ok(key) = decode::<proto::ConsoleKey>(&reply[..got]) else { return false };
    let mut bytes = [0u8; 8];
    let n = key_bytes(key, &mut bytes);
    term.pending = (bytes[..n].to_vec(), 0);
    n > 0
}

/// Whether a passed terminal's stream is a terminal: as [`is_terminal`].
fn term_is_terminal(term: &mut Term) -> bool {
    if term.streams == 0 {
        let mut reply = [0u8; 8];
        term.streams = match call(term.handle, proto::CONSOLE_STREAMS, &[], &mut reply) {
            Ok(3..) => 8 | (reply[0] & 1) as u32 | ((reply[1] & 1) as u32) << 1 | ((reply[2] & 1) as u32) << 2,
            _ => 0xF,
        };
    }
    let bit = match term.kind {
        Tty::Input => 1,
        Tty::Output => 2,
        Tty::Error => 4,
    };
    term.streams & bit != 0
}

/// The console's size in characters: rows, columns.
fn console_size(console: u32) -> (u16, u16) {
    let mut reply = [0u8; 32];
    match call(console, proto::CONSOLE_GET_INFO, &[], &mut reply).and_then(|len| decode::<proto::ConsoleInfo>(&reply[..len])) {
        Ok(info) => (info.rows as u16, info.cols as u16),
        Err(_) => (25, 80),
    }
}

/// Which standard streams are the terminal, as the console's server says
/// (`CONSOLE_STREAMS`): bit 3 set once asked, bits 0-2 input, output, error.
static STREAMS: AtomicU32 = AtomicU32::new(0);

/// Whether the console stream `kind` is a terminal, rather than a pipe or
/// file that whoever serves this process's console sends it to.
pub(crate) fn is_terminal(kind: Tty) -> bool {
    let mut streams = STREAMS.load(Ordering::Relaxed);
    if streams == 0 {
        let mut reply = [0u8; 8];
        streams = match call(CONSOLE.load(Ordering::Relaxed), proto::CONSOLE_STREAMS, &[], &mut reply) {
            Ok(3..) => 8 | (reply[0] & 1) as u32 | ((reply[1] & 1) as u32) << 1 | ((reply[2] & 1) as u32) << 2,
            // A server that does not know the question: all terminal, as
            // it always was.
            _ => 0xF,
        };
        STREAMS.store(streams, Ordering::Relaxed);
    }
    let bit = match kind {
        Tty::Input => 1,
        Tty::Output => 2,
        Tty::Error => 4,
    };
    streams & bit != 0
}

/// Whether a read of the console would return at once. A canonical read
/// waits inside `read` (the console edits the line), so it counts as ready,
/// as it always has; in raw mode a key press waiting at the console is taken
/// now and kept for the read that follows.
fn tty_input_ready() -> bool {
    let mut pending = PENDING_INPUT.lock();
    if pending.1 < pending.0.len() || !console_raw() {
        return true;
    }
    let mut key = [0u8; 32];
    let Ok(got) = call(CONSOLE.load(Ordering::Relaxed), proto::CONSOLE_TRY_READ_KEY, &[], &mut key) else {
        return false;
    };
    let Ok(key) = decode::<proto::ConsoleKey>(&key[..got]) else {
        return false;
    };
    let mut bytes = [0u8; 8];
    let n = key_bytes(key, &mut bytes);
    *pending = (bytes[..n].to_vec(), 0);
    n > 0
}

/// The bytes one key press means to a Linux program reading a raw terminal.
///
/// Printable keys are their character, with control held reducing a letter to
/// the control code it has always been. Enter is CR because the program is
/// reading keys, not lines: a canonical read is what turns it into a newline.
/// The keys with no character of their own become the ANSI sequences a
/// full-screen program parses (`\x1b[A` and friends).
fn key_bytes(key: proto::ConsoleKey, out: &mut [u8; 8]) -> usize {
    let sequence: &[u8] = if key.extended != 0 {
        match key.scancode {
            0x48 => b"\x1b[A", // Up
            0x50 => b"\x1b[B", // Down
            0x4D => b"\x1b[C", // Right
            0x4B => b"\x1b[D", // Left
            0x47 => b"\x1b[H", // Home
            0x4F => b"\x1b[F", // End
            0x52 => b"\x1b[2~", // Insert
            0x53 => b"\x1b[3~", // Delete
            0x49 => b"\x1b[5~", // Page Up
            0x51 => b"\x1b[6~", // Page Down
            _ => b"",
        }
    } else {
        match key.scancode {
            0x1C => b"\r",  // Enter
            0x0E => b"\x7f", // Backspace deletes, in a raw Linux terminal
            0x0F => b"\t",  // Tab
            0x01 => b"\x1b", // Escape
            _ if key.ascii != 0 => {
                let byte = if key.modifiers & proto::wm_mod::CTRL != 0 {
                    key.ascii & 0x1f
                } else {
                    key.ascii
                };
                out[0] = byte;
                return 1;
            }
            _ => b"",
        }
    };
    out[..sequence.len()].copy_from_slice(sequence);
    sequence.len()
}

/// Everything written to stdout and stderr is also copied, a line at a time,
/// to the kernel log as `lx: | <line>`. That is what lets a headless test read
/// a program's output, and it is the only record when the console is gone.
static MIRROR: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());

/// Whether the console takes [`proto::CONSOLE_WRITE_ERROR`]: 0 unknown,
/// 1 yes, 2 no (fall back to plain text).
static ERROR_STREAM: AtomicU32 = AtomicU32::new(0);

pub(crate) fn write_console(kind: Tty, data: &[u8]) -> i64 {
    write_console_on(CONSOLE.load(Ordering::Relaxed), kind, data)
}

/// Write to the console channel `console`: this process's own, or one
/// another process passed it (`Object::Term`).
fn write_console_on(console: u32, kind: Tty, data: &[u8]) -> i64 {
    for chunk in data.chunks(MAX_IO) {
        let text = utf8_for(console, chunk);
        if text.is_empty() {
            continue;
        }
        if kind == Tty::Error && ERROR_STREAM.load(Ordering::Relaxed) != 2 {
            match call(console, proto::CONSOLE_WRITE_ERROR, &[&text], &mut []) {
                Ok(_) => {
                    ERROR_STREAM.store(1, Ordering::Relaxed);
                    continue;
                }
                // A console with one stream; and it never will have two.
                Err(EINVAL) if ERROR_STREAM.load(Ordering::Relaxed) == 0 => ERROR_STREAM.store(2, Ordering::Relaxed),
                Err(_) => continue,
            }
        }
        if let Err(EPIPE) = call(console, proto::CONSOLE_WRITE_TEXT, &[&text], &mut []) {
            hang_up(console);
        }
    }
    // The log copy is of this process's own console output: a terminal
    // passed from elsewhere is a screen another program draws (tmux).
    if console == CONSOLE.load(Ordering::Relaxed) {
        let mut mirror = MIRROR.lock();
        for &byte in data {
            if byte == b'\n' {
                emit_mirror(&mut mirror);
            } else if mirror.len() < 480 {
                mirror.push(byte);
            }
        }
    }
    data.len() as i64
}

/// This process's terminal has gone -- whoever served its console (a
/// relay for a pty, `relay.rs`) has exited, as a pane's does when tmux
/// closes it. On Linux that is a hangup: `SIGHUP`, once, whose default is
/// to end the process. Without it a program drawing to a gone terminal
/// would draw to nothing forever.
///
/// Only when the channel itself is gone: a relay also answers "peer
/// closed" for the end of a pipe a program reads, which is end of file and
/// nothing more.
fn hang_up(console: u32) {
    static HUNG_UP: AtomicBool = AtomicBool::new(false);
    if console != CONSOLE.load(Ordering::Relaxed) || HUNG_UP.load(Ordering::Relaxed) {
        return;
    }
    let handle = core::mem::ManuallyDrop::new(libnode::Handle::from_raw(libnode::HandleValue(console)));
    let gone = handle
        .wait(libnode::abi::Signals::PEER_CLOSED, 1)
        .is_ok_and(|seen| seen.contains(libnode::abi::Signals::PEER_CLOSED));
    if gone && !HUNG_UP.swap(true, Ordering::Relaxed) {
        crate::signal::raise_process(1);
    }
}

/// The end of a character a write split, per console, until the next write
/// brings the rest.
static SPLIT: SpinLock<Vec<(u32, Vec<u8>)>> = SpinLock::new(Vec::new());

/// `chunk` as the UTF-8 the console takes. Bytes that are not UTF-8 show
/// as '?'; a character cut off at the end of the chunk is kept back and
/// finished by the next write, which a program writing a large screen in
/// pieces (tmux) does all the time.
fn utf8_for(console: u32, chunk: &[u8]) -> Vec<u8> {
    let mut text = {
        let mut split = SPLIT.lock();
        match split.iter().position(|(c, _)| *c == console) {
            Some(index) => split.swap_remove(index).1,
            None => Vec::new(),
        }
    };
    if text.is_empty() && core::str::from_utf8(chunk).is_ok() {
        return chunk.to_vec();
    }
    text.extend_from_slice(chunk);
    let mut out = Vec::with_capacity(text.len());
    let mut rest = &text[..];
    loop {
        match core::str::from_utf8(rest) {
            Ok(_) => {
                out.extend_from_slice(rest);
                break;
            }
            Err(error) => {
                let good = error.valid_up_to();
                out.extend_from_slice(&rest[..good]);
                match error.error_len() {
                    None => {
                        SPLIT.lock().push((console, rest[good..].to_vec()));
                        break;
                    }
                    Some(bad) => {
                        out.push(b'?');
                        rest = &rest[good + bad..];
                    }
                }
            }
        }
    }
    out
}

fn emit_mirror(line: &mut Vec<u8>) {
    let text = String::from_utf8_lossy(line);
    libnode::println!("lx: | {text}");
    line.clear();
}

/// Write out a final unterminated line, at exit.
pub fn flush_mirrors() {
    let mut mirror = MIRROR.lock();
    if !mirror.is_empty() {
        emit_mirror(&mut mirror);
    }
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

const ENOTSOCK: i64 = 88;
const EDESTADDRREQ: i64 = 89;
const EOPNOTSUPP: i64 = 95;

/// Run `f` on the socket behind `fd`.
fn with_socket<T>(fd: i32, f: impl FnOnce(&mut crate::net::Socket) -> T) -> Result<T, i64> {
    let entry = get(fd)?;
    let mut object = entry.lock();
    let Object::Socket(socket) = &mut *object else { return Err(ENOTSOCK) };
    Ok(f(socket))
}

pub unsafe fn connect_socket(fd: i32, addr: *const u8, len: u32) -> i64 {
    // `sockaddr_un`: the family, then a NUL-terminated path.
    if let Ok(entry) = get(fd) {
        let mut object = entry.lock();
        if let Object::Unix(end) = &mut *object {
            if addr.is_null() || len < 3 {
                return -EINVAL;
            }
            // SAFETY: the Linux contract: `addr` has `len` bytes.
            let path = unsafe { core::slice::from_raw_parts(addr.add(2), len as usize - 2) };
            let path = path.split(|b| *b == 0).next().unwrap_or(&[]);
            let resolved = match core::str::from_utf8(path).map_err(|_| EINVAL).and_then(|p| resolve(AT_FDCWD, p)) {
                Ok(resolved) => resolved,
                Err(errno) => return -errno,
            };
            return crate::unix::connect(end, path, &resolved);
        }
    }
    // SAFETY: the Linux contract: `addr` has `len` bytes.
    let address = match unsafe { crate::net::read_address(addr, len) } {
        Ok(address) => address,
        Err(errno) => return -errno,
    };
    match with_socket(fd, |socket| crate::net::connect(socket, address)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

pub unsafe fn sendto(
    fd: i32,
    buf: *const u8,
    len: usize,
    addr: *const u8,
    addrlen: u32,
) -> i64 {
    // SAFETY: the Linux contract: `buf` has `len` readable bytes.
    let data = unsafe { core::slice::from_raw_parts(buf, len) };
    let to = if addr.is_null() {
        None
    } else {
        // SAFETY: the Linux contract: `addr` has `addrlen` bytes.
        match unsafe { crate::net::read_address(addr, addrlen) } {
            Ok(address) => Some(address),
            Err(errno) => return -errno,
        }
    };
    match with_socket(fd, |socket| crate::net::send(socket, data, to)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

pub unsafe fn recvfrom(
    fd: i32,
    buf: *mut u8,
    len: usize,
    addr: *mut u8,
    addrlen: *mut u32,
) -> i64 {
    // SAFETY: the Linux contract: `buf` has `len` writable bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, len) };
    let mut from = crate::net::Address { address: [0; 4], port: 0 };
    let got = match with_socket(fd, |socket| crate::net::recv(socket, out, Some(&mut from))) {
        Ok(result) => result,
        Err(errno) => return -errno,
    };
    if got >= 0 && !addr.is_null() && !addrlen.is_null() {
        if from.address != [0; 4] {
            // SAFETY: the Linux contract: `addr` has room for a sockaddr_in
            // and `addrlen` is a writable socklen_t.
            unsafe { crate::net::write_address(addr, addrlen, from.address, from.port) };
        }
    }
    got
}

pub unsafe fn sendmsg(fd: i32, message: *const u8) -> i64 {
    if message.is_null() {
        return -EFAULT;
    }
    if is_unix(fd) {
        // SAFETY: forwarded contract.
        return unsafe { sendmsg_unix(fd, message) };
    }
    // `struct msghdr`: name, namelen, iov, iovlen, control, controllen, flags.
    // SAFETY: the Linux contract: `message` points at an msghdr.
    let (name, namelen, iov, iovlen) = unsafe {
        (
            (message as *const u64).read_unaligned() as *const u8,
            (message.add(8) as *const u32).read_unaligned(),
            (message.add(16) as *const *const IoVec).read_unaligned(),
            (message.add(24) as *const usize).read_unaligned(),
        )
    };
    let to = if name.is_null() {
        None
    } else {
        // SAFETY: the Linux contract: `name` has `namelen` bytes.
        match unsafe { crate::net::read_address(name, namelen) } {
            Ok(address) => Some(address),
            Err(errno) => return -errno,
        }
    };
    let mut total = 0i64;
    for index in 0..iovlen {
        // SAFETY: the Linux contract: `iovlen` iovecs at `iov`.
        let vec = unsafe { &*iov.add(index) };
        if vec.len == 0 {
            continue;
        }
        // SAFETY: the contract for each iovec.
        let data = unsafe { core::slice::from_raw_parts(vec.base, vec.len) };
        let sent = match with_socket(fd, |socket| crate::net::send(socket, data, to)) {
            Ok(result) => result,
            Err(errno) => return if total > 0 { total } else { -errno },
        };
        if sent < 0 {
            return if total > 0 { total } else { sent };
        }
        total += sent;
        if (sent as usize) < vec.len {
            break;
        }
    }
    total
}

pub unsafe fn recvmsg(fd: i32, message: *mut u8, flags: i32) -> i64 {
    if message.is_null() {
        return -EFAULT;
    }
    if is_unix(fd) {
        // SAFETY: forwarded contract.
        return unsafe { recvmsg_unix(fd, message, flags) };
    }
    // `struct msghdr`: name, namelen, iov, iovlen, control, controllen, flags.
    // SAFETY: the Linux contract: `message` points at an msghdr.
    let (name, iov, iovlen) = unsafe {
        (
            (message as *const u64).read_unaligned() as *mut u8,
            (message.add(16) as *const *mut IoVec).read_unaligned(),
            (message.add(24) as *const usize).read_unaligned(),
        )
    };
    if iovlen == 0 {
        return 0;
    }
    // The receive fills the first iovec, which is the whole of what a DNS
    // reply or an HTTP read ever asks for; extra iovecs would mean receiving
    // into a scratch buffer first.
    // SAFETY: the Linux contract: one iovec at `iov`.
    let vec = unsafe { &mut *iov };
    let out = unsafe { core::slice::from_raw_parts_mut(vec.base, vec.len) };
    // A slot the receive fills in with the sender, whether or not the caller
    // asked for it: `recvmsg` reports it to musl's resolver, which checks it
    // against the name servers it actually sent to.
    let mut from = crate::net::Address { address: [0; 4], port: 0 };
    let got = match with_socket(fd, |socket| crate::net::recv(socket, out, Some(&mut from))) {
        Ok(result) => result,
        Err(errno) => return -errno,
    };
    if got >= 0 && !name.is_null() && from.address != [0; 4] {
        // SAFETY: the Linux contract: `name` has room for a sockaddr and the
        // length field at msghdr+8 is a writable socklen_t.
        unsafe {
            crate::net::write_address(name, message.add(8) as *mut u32, from.address, from.port);
            (message.add(48) as *mut i32).write_unaligned(0);
        }
    }
    got
}

fn is_unix(fd: i32) -> bool {
    get(fd).is_ok_and(|entry| matches!(&*entry.lock(), Object::Unix(_)))
}

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;

/// `sendmsg` on a Unix socket: the iovecs' bytes, and any descriptors in an
/// `SCM_RIGHTS` control message, which travel as the objects themselves.
unsafe fn sendmsg_unix(fd: i32, message: *const u8) -> i64 {
    // SAFETY: the Linux contract: `message` points at an msghdr.
    let (iov, iovlen, control, controllen) = unsafe {
        (
            (message.add(16) as *const *const IoVec).read_unaligned(),
            (message.add(24) as *const usize).read_unaligned(),
            (message.add(32) as *const *const u8).read_unaligned(),
            (message.add(40) as *const usize).read_unaligned(),
        )
    };
    let mut fds = Vec::new();
    let mut at = 0;
    while !control.is_null() && at + 16 <= controllen {
        // SAFETY: `struct cmsghdr` within the control buffer.
        let (len, level, kind) = unsafe {
            (
                (control.add(at) as *const u64).read_unaligned() as usize,
                (control.add(at + 8) as *const i32).read_unaligned(),
                (control.add(at + 12) as *const i32).read_unaligned(),
            )
        };
        if len < 16 {
            break;
        }
        if level == SOL_SOCKET && kind == SCM_RIGHTS {
            for i in 0..(len - 16) / 4 {
                // SAFETY: the descriptors follow the header.
                let passed = unsafe { (control.add(at + 16 + i * 4) as *const i32).read_unaligned() };
                match get(passed) {
                    Ok(entry) => fds.push(entry),
                    Err(errno) => return -errno,
                }
            }
        }
        // SCM_CREDENTIALS and the rest: nothing to send.
        at += (len + 7) & !7;
    }
    let mut data = Vec::new();
    for index in 0..iovlen {
        // SAFETY: the Linux contract: `iovlen` iovecs at `iov`.
        let vec = unsafe { &*iov.add(index) };
        if vec.len != 0 {
            // SAFETY: each iovec's contract.
            data.extend_from_slice(unsafe { core::slice::from_raw_parts(vec.base, vec.len) });
        }
    }
    let nonblock = {
        let Ok(entry) = get(fd) else { return -EBADF };
        let object = entry.lock();
        let Object::Unix(end) = &*object else { return -ENOTSOCK };
        if end.stream.is_none() {
            return crate::unix::send(end, &data, fds);
        }
        end.nonblock
    };
    write_unix(fd, &data, fds, nonblock)
}

/// Write to a socket connected through the kernel (`stream.rs`), waiting
/// for room unless `nonblock`. `fds` go with the first bytes.
fn write_unix(fd: i32, data: &[u8], fds: Vec<Entry>, nonblock: bool) -> i64 {
    let mut exported = Vec::new();
    for entry in &fds {
        match export_entry(entry) {
            Ok(description) => exported.push(description),
            Err(errno) => return -errno,
        }
    }
    let mut written = 0;
    loop {
        let (sent, wait) = {
            let Ok(entry) = get(fd) else { return -EBADF };
            let mut object = entry.lock();
            let Object::Unix(end) = &mut *object else { return -ENOTSOCK };
            let Some(stream) = &mut end.stream else { return -ENOTCONN };
            (stream.send(&data[written..], &mut exported), stream.write_wait())
        };
        match sent {
            Ok(n) => written += n,
            Err(errno) => {
                if errno == EPIPE {
                    crate::signal::raise_process(13); // SIGPIPE
                }
                return if written > 0 { written as i64 } else { -errno };
            }
        }
        if written >= data.len() && exported.is_empty() {
            return written as i64;
        }
        if nonblock {
            return if written > 0 { written as i64 } else { -EAGAIN };
        }
        if crate::relay::wait_with(0, &[wait]) {
            return if written > 0 { written as i64 } else { -EINTR };
        }
        crate::relay::pump();
    }
}

/// Read from a Unix socket, waiting (unless non-blocking) for the other
/// end -- the compositor, or the program's other end -- to write. Returns
/// the result and any descriptors that came with the bytes.
fn read_unix(fd: i32, out: &mut [u8], nonblock: bool) -> (i64, Vec<Entry>) {
    loop {
        let (result, wait) = {
            let Ok(entry) = get(fd) else { return (-EBADF, Vec::new()) };
            let mut object = entry.lock();
            let Object::Unix(end) = &mut *object else { return (-ENOTSOCK, Vec::new()) };
            let wait = end.stream.as_ref().map(|stream| stream.read_wait());
            (crate::unix::receive(end, out), wait)
        };
        match result {
            Ok(Some((n, fds))) => return (n as i64, fds),
            Ok(None) if nonblock => return (-EAGAIN, Vec::new()),
            Ok(None) if wait.is_some() => {
                if crate::relay::wait_with(0, &[wait.unwrap()]) {
                    return (-EINTR, Vec::new());
                }
                crate::relay::pump();
            }
            Ok(None) => {
                // Nothing will arrive from an in-process peer while this
                // thread waits for it, except from another thread: yield.
                if !crate::sleep_until(libnode::clock_ns() + 1_000_000) {
                    return (-EINTR, Vec::new());
                }
            }
            Err(errno) => return (-errno, Vec::new()),
        }
    }
}

/// `recvmsg` on a Unix socket: bytes into the iovecs, descriptors into the
/// descriptor table and an `SCM_RIGHTS` control message.
unsafe fn recvmsg_unix(fd: i32, message: *mut u8, flags: i32) -> i64 {
    const MSG_DONTWAIT: i32 = 0x40;
    // SAFETY: the Linux contract: `message` points at an msghdr.
    let (iov, iovlen, control, controllen) = unsafe {
        (
            (message.add(16) as *const *mut IoVec).read_unaligned(),
            (message.add(24) as *const usize).read_unaligned(),
            (message.add(32) as *const *mut u8).read_unaligned(),
            (message.add(40) as *const usize).read_unaligned(),
        )
    };
    let total: usize = (0..iovlen).map(|i| unsafe { (*iov.add(i)).len }).sum();
    let nonblock = flags & MSG_DONTWAIT != 0
        || get(fd).is_ok_and(|entry| matches!(&*entry.lock(), Object::Unix(end) if end.nonblock));
    let mut buffer = alloc::vec![0u8; total];
    let (got, fds) = read_unix(fd, &mut buffer, nonblock);
    if got < 0 {
        return got;
    }
    let mut copied = 0;
    for i in 0..iovlen {
        // SAFETY: the Linux contract for each iovec.
        let vec = unsafe { &*iov.add(i) };
        let n = vec.len.min(got as usize - copied);
        // SAFETY: as above.
        unsafe { core::ptr::copy_nonoverlapping(buffer.as_ptr().add(copied), vec.base, n) };
        copied += n;
    }
    let mut used = 0usize;
    let mut flags = 0i32;
    if !fds.is_empty() {
        let room = controllen.saturating_sub(16) / 4;
        if control.is_null() || room < fds.len() {
            flags |= 0x8; // MSG_CTRUNC; the descriptors are dropped
        } else {
            let mut installed = Vec::new();
            for entry in fds {
                installed.push(install_at_least(entry, 0) as i32);
            }
            let len = 16 + installed.len() * 4;
            // SAFETY: the control buffer has room, checked above.
            unsafe {
                (control as *mut u64).write_unaligned(len as u64);
                (control.add(8) as *mut i32).write_unaligned(SOL_SOCKET);
                (control.add(12) as *mut i32).write_unaligned(SCM_RIGHTS);
                for (i, fd) in installed.iter().enumerate() {
                    (control.add(16 + i * 4) as *mut i32).write_unaligned(*fd);
                }
            }
            used = (len + 7) & !7;
        }
    }
    // SAFETY: msghdr fields: controllen and flags are the caller's to read.
    unsafe {
        (message.add(40) as *mut usize).write_unaligned(used);
        (message.add(48) as *mut i32).write_unaligned(flags);
    }
    got
}

// ---------------------------------------------------------------------------
// epoll and eventfd
// ---------------------------------------------------------------------------

/// One descriptor an epoll instance watches.
#[derive(Clone, Copy)]
pub(crate) struct EpollInterest {
    fd: i32,
    events: u32,
    data: u64,
}

pub(crate) struct EventFd {
    value: u64,
    nonblock: bool,
    semaphore: bool,
}

const EPOLL_CTL_ADD: i32 = 1;
const EPOLL_CTL_DEL: i32 = 2;
const EPOLL_CTL_MOD: i32 = 3;
const EPOLLIN: u32 = 0x1;
const EPOLLOUT: u32 = 0x4;
const EPOLLERR: u32 = 0x8;
const EPOLLHUP: u32 = 0x10;
const EPOLLONESHOT: u32 = 1 << 30;

/// `epoll_create1`.
pub fn epoll_create() -> i64 {
    install_at_least(Arc::new(SpinLock::new(Object::Epoll(Vec::new()))), 0)
}

/// `epoll_ctl`. `struct epoll_event` is packed: a u32 then a u64.
pub unsafe fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *const u8) -> i64 {
    if get(fd).is_err() {
        return -EBADF;
    }
    let Ok(entry) = get(epfd) else { return -EBADF };
    let mut object = entry.lock();
    let Object::Epoll(interest) = &mut *object else { return -EINVAL };
    let read = || {
        // SAFETY: the Linux contract: `event` points at an epoll_event.
        unsafe { ((event as *const u32).read_unaligned(), (event.add(4) as *const u64).read_unaligned()) }
    };
    let position = interest.iter().position(|i| i.fd == fd);
    match op {
        EPOLL_CTL_ADD if position.is_some() => -EEXIST,
        EPOLL_CTL_ADD => {
            let (events, data) = read();
            interest.push(EpollInterest { fd, events, data });
            0
        }
        EPOLL_CTL_MOD => match position {
            Some(index) => {
                let (events, data) = read();
                interest[index] = EpollInterest { fd, events, data };
                0
            }
            None => -ENOENT,
        },
        EPOLL_CTL_DEL => match position {
            Some(index) => {
                interest.remove(index);
                0
            }
            None => -ENOENT,
        },
        _ => -EINVAL,
    }
}

/// `epoll_wait`: level-triggered readiness of the watched descriptors,
/// through `poll` (so everything `poll` can wait for, `epoll` can).
/// Edge-triggered interest is reported as level-triggered, which only ever
/// means extra wakeups.
pub unsafe fn epoll_wait(epfd: i32, events: *mut u8, max: i32, timeout_ms: i32) -> i64 {
    if max <= 0 {
        return -EINVAL;
    }
    let interest: Vec<EpollInterest> = {
        let Ok(entry) = get(epfd) else { return -EBADF };
        let object = entry.lock();
        let Object::Epoll(interest) = &*object else { return -EINVAL };
        interest.clone()
    };
    let mut fds: Vec<PollFd> = interest
        .iter()
        .map(|i| PollFd { fd: i.fd, events: (i.events & (EPOLLIN | EPOLLOUT)) as i16, revents: 0 })
        .collect();
    let ready = if fds.is_empty() {
        if timeout_ms != 0 && !crate::sleep_until(
            libnode::clock_ns().saturating_add(if timeout_ms < 0 { u64::MAX / 2 } else { timeout_ms as u64 * 1_000_000 }),
        ) {
            return -EINTR;
        }
        0
    } else {
        // SAFETY: `fds` is a live array of `fds.len()` pollfds.
        unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout_ms) }
    };
    if ready <= 0 {
        return ready;
    }
    let mut written = 0usize;
    let mut fired = Vec::new();
    for (i, item) in fds.iter().enumerate() {
        if item.revents == 0 || written >= max as usize {
            continue;
        }
        let revents = item.revents as u32 & (EPOLLIN | EPOLLOUT | EPOLLERR | EPOLLHUP);
        // SAFETY: the Linux contract: `max` epoll_events at `events`.
        unsafe {
            let at = events.add(written * 12);
            (at as *mut u32).write_unaligned(revents);
            (at.add(4) as *mut u64).write_unaligned(interest[i].data);
        }
        if interest[i].events & EPOLLONESHOT != 0 {
            fired.push(interest[i].fd);
        }
        written += 1;
    }
    // A one-shot interest is disarmed after it fires.
    if !fired.is_empty() {
        if let Ok(entry) = get(epfd) {
            if let Object::Epoll(interest) = &mut *entry.lock() {
                for i in interest.iter_mut().filter(|i| fired.contains(&i.fd)) {
                    i.events &= !(EPOLLIN | EPOLLOUT);
                }
            }
        }
    }
    written as i64
}

/// A descriptor `poll` can wait on for a NodeOS handle (`native.rs`).
pub fn handle_fd(handle: u32) -> i64 {
    install_at_least(Arc::new(SpinLock::new(Object::Handle(handle))), 0)
}

/// Whether a handle behind a descriptor has something to say: a message, or
/// its peer gone.
fn handle_ready(handle: u32) -> bool {
    let handle = core::mem::ManuallyDrop::new(libnode::Handle::from_raw(libnode::HandleValue(handle)));
    let wanted = libnode::abi::Signals::READABLE.or(libnode::abi::Signals::PEER_CLOSED);
    handle.wait(wanted, 1).is_ok_and(|seen| seen.0 & wanted.0 != 0)
}

/// `eventfd2(initial, flags)`.
pub fn eventfd(initial: u32, flags: i32) -> i64 {
    const EFD_SEMAPHORE: i32 = 1;
    let counter = EventFd { value: initial as u64, nonblock: flags & O_NONBLOCK != 0, semaphore: flags & EFD_SEMAPHORE != 0 };
    install_at_least(Arc::new(SpinLock::new(Object::EventFd(counter))), 0)
}

/// Read an eventfd: its value (or 1, as a semaphore), waiting while it is 0.
fn read_eventfd(fd: i32, out: &mut [u8]) -> i64 {
    if out.len() < 8 {
        return -EINVAL;
    }
    loop {
        {
            let Ok(entry) = get(fd) else { return -EBADF };
            let mut object = entry.lock();
            let Object::EventFd(counter) = &mut *object else { return -EINVAL };
            if counter.value > 0 {
                let value = if counter.semaphore { 1 } else { counter.value };
                counter.value -= value;
                out[..8].copy_from_slice(&value.to_ne_bytes());
                return 8;
            }
            if counter.nonblock {
                return -EAGAIN;
            }
        }
        if !crate::sleep_until(libnode::clock_ns() + 1_000_000) {
            return -EINTR;
        }
    }
}

/// `socket(AF_UNIX, SOCK_STREAM, ...)`.
pub fn unix_socket(kind: i32) -> i64 {
    const SOCK_NONBLOCK: i32 = 0o4000;
    let end = crate::unix::socket(kind & SOCK_NONBLOCK != 0);
    install_at_least(Arc::new(SpinLock::new(Object::Unix(end))), 0)
}

/// `socketpair(AF_UNIX, ...)`.
pub unsafe fn socketpair(out: *mut i32) -> i64 {
    let (a, b) = match crate::unix::pair() {
        Ok(pair) => pair,
        Err(errno) => return -errno,
    };
    let first = install_at_least(Arc::new(SpinLock::new(Object::Unix(a))), 0);
    let second = install_at_least(Arc::new(SpinLock::new(Object::Unix(b))), 0);
    // SAFETY: the Linux contract: two ints.
    unsafe {
        out.write(first as i32);
        out.add(1).write(second as i32);
    }
    0
}

/// `memfd_create`.
pub fn memfd_create() -> i64 {
    match crate::unix::memfd_create() {
        Ok(memfd) => install_at_least(Arc::new(SpinLock::new(Object::Memfd(memfd))), 0),
        Err(errno) => -errno,
    }
}

/// `mmap` of a memfd descriptor, if `fd` is one: `Some(result)`.
pub fn mmap_memfd(fd: i32, len: u64, offset: u64, writable: bool) -> Option<i64> {
    let entry = get(fd).ok()?;
    let object = entry.lock();
    let Object::Memfd(memfd) = &*object else { return None };
    Some(crate::unix::map(memfd, len, offset, writable))
}

/// `fallocate` on a memfd grows it; elsewhere there is nothing to reserve.
pub fn fallocate(fd: i32, offset: u64, len: u64) -> i64 {
    let Ok(entry) = get(fd) else { return -EBADF };
    let mut object = entry.lock();
    match &mut *object {
        Object::Memfd(memfd) => {
            let end = offset + len;
            if end > memfd.size {
                return crate::unix::resize(memfd, end);
            }
            0
        }
        _ => 0,
    }
}

/// A whole file, by NodeOS path (for liblx's own use).
pub(crate) fn read_file(path: &str) -> Option<Vec<u8>> {
    let node = fs_open(path).ok()?;
    let mut out = alloc::vec![0u8; node.size as usize];
    let mut done = 0;
    while done < out.len() {
        match fs_read(node.node, done as u64, &mut out[done..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => done += n,
        }
    }
    fs_close(node.node);
    out.truncate(done);
    Some(out)
}

pub fn shutdown_socket(fd: i32, how: i32) -> i64 {
    if let Ok(entry) = get(fd) {
        if let Object::Unix(end) = &mut *entry.lock() {
            // SHUT_WR or SHUT_RDWR: the other end reads end of file.
            if how >= 1 {
                if let Some(stream) = &mut end.stream {
                    stream.shutdown_write();
                }
            }
            return 0;
        }
    }
    match with_socket(fd, |socket| crate::net::shutdown(socket, how)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

/// The path in a `sockaddr_un`.
unsafe fn unix_path(addr: *const u8, len: u32) -> Result<String, i64> {
    if addr.is_null() || len < 3 {
        return Err(EINVAL);
    }
    // SAFETY: the Linux contract: `addr` has `len` bytes.
    let path = unsafe { core::slice::from_raw_parts(addr.add(2), len as usize - 2) };
    let path = path.split(|b| *b == 0).next().unwrap_or(&[]);
    if path.is_empty() {
        // The abstract namespace (a leading NUL): no paths to meet at.
        return Err(EOPNOTSUPP);
    }
    let path = core::str::from_utf8(path).map_err(|_| EINVAL)?;
    resolve(AT_FDCWD, path)
}

/// Write a `sockaddr_un` for `path` (a Linux path).
unsafe fn write_unix_address(addr: *mut u8, len: *mut u32, path: &str) {
    if addr.is_null() || len.is_null() {
        return;
    }
    let mut bytes = [0u8; 110];
    bytes[0] = 1; // AF_UNIX
    let path = crate::linux::unmap_path(path).as_bytes();
    let n = path.len().min(107);
    bytes[2..2 + n].copy_from_slice(&path[..n]);
    // SAFETY: the Linux contract: `*len` bytes at `addr`.
    unsafe {
        let room = (len.read() as usize).min(bytes.len());
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr, room);
        len.write((2 + n + 1) as u32);
    }
}

pub unsafe fn bind_socket(fd: i32, addr: *const u8, len: u32) -> i64 {
    if let Ok(entry) = get(fd) {
        if let Object::Unix(end) = &mut *entry.lock() {
            // SAFETY: forwarded contract.
            let path = match unsafe { unix_path(addr, len) } {
                Ok(path) => path,
                Err(errno) => return -errno,
            };
            if end.listener.is_some() || end.stream.is_some() {
                return -EINVAL;
            }
            return match crate::stream::bind(&path) {
                Ok(listener) => {
                    end.listener = Some(listener);
                    0
                }
                Err(errno) => -errno,
            };
        }
    }
    // SAFETY: the Linux contract: `addr` has `len` bytes.
    let address = match unsafe { crate::net::read_address(addr, len) } {
        Ok(address) => address,
        Err(errno) => return -errno,
    };
    // Any local address: the interface has one.
    match with_socket(fd, |socket| crate::net::bind(socket, address.port)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

pub fn listen_socket(fd: i32, backlog: i32) -> i64 {
    if let Ok(entry) = get(fd) {
        if let Object::Unix(end) = &*entry.lock() {
            // Connections queue from `bind` on.
            return if end.listener.is_some() { 0 } else { -EINVAL };
        }
    }
    match with_socket(fd, |socket| crate::net::listen(socket, backlog)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

/// `accept4`: the next connection to a bound socket, waiting for one
/// unless the socket is non-blocking.
pub unsafe fn accept(fd: i32, addr: *mut u8, len: *mut u32, flags: i32) -> i64 {
    const SOCK_NONBLOCK: i32 = 0o4000;
    loop {
        let (accepted, wait, nonblock, path) = {
            let Ok(entry) = get(fd) else { return -EBADF };
            let object = entry.lock();
            if let Object::Socket(socket) = &*object {
                return match crate::net::accept(socket, if flags & SOCK_NONBLOCK != 0 { 0o4000 } else { 0 }) {
                    Ok((new, peer)) => {
                        drop(object);
                        // SAFETY: the Linux contract for accept; a null
                        // address means the caller does not want it.
                        if !addr.is_null() {
                            unsafe { crate::net::write_address(addr, len, peer.address, peer.port) };
                        }
                        install_socket(new)
                    }
                    Err(errno) => -errno,
                };
            }
            let Object::Unix(end) = &*object else { return -EOPNOTSUPP };
            let Some(listener) = &end.listener else { return -EINVAL };
            (listener.accept(), listener.read_wait(), end.nonblock, listener.path.clone())
        };
        match accepted {
            Ok(Some(stream)) => {
                let mut end = crate::unix::from_stream(stream);
                end.nonblock = flags & SOCK_NONBLOCK != 0;
                // SAFETY: the Linux contract for accept.
                unsafe { write_unix_address(addr, len, &path) };
                return install_at_least(Arc::new(SpinLock::new(Object::Unix(end))), 0);
            }
            Ok(None) if nonblock => return -EAGAIN,
            Ok(None) => {
                if crate::relay::wait_with(0, &[wait]) {
                    return -EINTR;
                }
                crate::relay::pump();
            }
            Err(errno) => return -errno,
        }
    }
}

pub unsafe fn getsockname(fd: i32, addr: *mut u8, len: *mut u32) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let object = entry.lock();
    if let Object::Unix(end) = &*object {
        let path = end.listener.as_ref().map(|l| l.path.clone()).unwrap_or_default();
        // SAFETY: forwarded contract.
        unsafe { write_unix_address(addr, len, &path) };
        return 0;
    }
    let Object::Socket(socket) = &*object else { return -ENOTSOCK };
    // SAFETY: the Linux contract for getsockname.
    unsafe { crate::net::local_address(socket, addr, len) }
}

pub unsafe fn getpeername(fd: i32, addr: *mut u8, len: *mut u32) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let object = entry.lock();
    if let Object::Unix(end) = &*object {
        let Some(stream) = &end.stream else { return -ENOTCONN };
        let path = stream.peer.clone().unwrap_or_default();
        // SAFETY: forwarded contract.
        unsafe { write_unix_address(addr, len, &path) };
        return 0;
    }
    let Object::Socket(socket) = &*object else { return -ENOTSOCK };
    // SAFETY: the Linux contract for getpeername.
    unsafe { crate::net::peer_address(socket, addr, len) }
}

pub fn setsockopt(fd: i32, level: i32, name: i32) -> i64 {
    if is_unix(fd) {
        // Buffer sizes, credentials passing: nothing to change.
        return 0;
    }
    match with_socket(fd, |_| crate::net::option(level, name)) {
        Ok(result) => result,
        Err(errno) => -errno,
    }
}

pub unsafe fn getsockopt(fd: i32, level: i32, name: i32, value: *mut u8, len: *mut u32) -> i64 {
    const SO_ERROR: i32 = 4;
    if value.is_null() || len.is_null() {
        return -EFAULT;
    }
    if is_unix(fd) {
        const SO_TYPE: i32 = 3;
        const SO_PEERCRED: i32 = 17;
        // SAFETY: the Linux contract for getsockopt.
        unsafe {
            if level == SOL_SOCKET && name == SO_PEERCRED && len.read() >= 12 {
                // `struct ucred`: the peer is root, as everyone is.
                (value as *mut i32).write_unaligned(crate::pid() as i32);
                (value.add(4) as *mut u32).write_unaligned(0);
                (value.add(8) as *mut u32).write_unaligned(0);
                len.write(12);
            } else {
                (value as *mut i32).write_unaligned(if name == SO_TYPE { 1 } else { 0 });
                len.write(4);
            }
        }
        return 0;
    }
    let pending = match with_socket(fd, |socket| {
        if level == 1 && name == SO_ERROR {
            crate::net::pending_error(socket)
        } else {
            crate::net::option(level, name)
        }
    }) {
        Ok(result) => result,
        Err(errno) => return -errno,
    };
    if pending < 0 {
        return pending;
    }
    // SAFETY: the Linux contract for getsockopt: `value` is an int.
    unsafe {
        (value as *mut i32).write_unaligned(0);
        len.write(4);
    }
    0
}

// ---------------------------------------------------------------------------
// ioctl, fcntl, poll
// ---------------------------------------------------------------------------

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TIOCGWINSZ: u64 = 0x5413;
const TCGETS2: u64 = 0x802C_542A;
const TCSETS2: u64 = 0x402C_542B;
const TCSETSW2: u64 = 0x402C_542C;
const TCSETSF2: u64 = 0x402C_542D;
const TIOCGPGRP: u64 = 0x540F;
/// `c_lflag` bits: line editing with echo, or the program reading keys.
const ICANON: u32 = 0o2;
const ECHO: u32 = 0o10;

/// Whether the console is in the raw mode a program asked for.
fn console_raw() -> bool {
    CONSOLE_RAW.load(Ordering::Relaxed) != 0
}

/// Put the console back in canonical mode, for a program on its way out.
///
/// The console's mode belongs to the terminal, not to the process that set it:
/// a program that exits mid-raw-mode would otherwise leave the next one reading
/// keys instead of lines, exactly as a real terminal would.
pub fn reset_console_mode() {
    CONSOLE_RAW.store(0, Ordering::Relaxed);
}

pub unsafe fn ioctl(fd: i32, request: u64, arg: *mut u8) -> i64 {
    const FIONBIO: u64 = 0x5421;
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    if request == FIONBIO {
        if arg.is_null() {
            return -EFAULT;
        }
        // SAFETY: the Linux contract: `arg` points at an int.
        let on = unsafe { (arg as *const i32).read() } != 0;
        match &mut *object {
            Object::Socket(socket) if on => socket.flags |= O_NONBLOCK,
            Object::Socket(socket) => socket.flags &= !O_NONBLOCK,
            Object::Pipe(end) => end.nonblock = on,
            Object::Unix(end) => end.nonblock = on,
            Object::Pty(pty) => pty.lock().nonblock = on,
            // Files, the console and /dev/null never make a reader wait on
            // anything a non-blocking flag would change.
            _ => {}
        }
        return 0;
    }
    const FIONREAD: u64 = 0x541B;
    if request == FIONREAD {
        let pending = match &mut *object {
            Object::Pty(pty) => crate::pty::pending(pty),
            Object::Unix(end) => end.stream.as_mut().map_or(0, |stream| stream.pending()),
            Object::Pipe(end) => {
                let mut pipe = end.pipe.lock();
                pipe.fill();
                pipe.data.len()
            }
            _ => 0,
        };
        // SAFETY: the Linux contract: `arg` points at an int.
        unsafe { (arg as *mut i32).write_unaligned(pending as i32) };
        return 0;
    }
    if let Object::Socket(_) = &*object {
        return -ENOTTY;
    }
    if let Object::Pty(pty) = &*object {
        let pty = pty.clone();
        drop(object);
        // SAFETY: forwarded contract.
        return unsafe { pty_ioctl(&pty, request, arg) };
    }
    if let Object::Term(term) = &mut *object {
        if !term_is_terminal(term) {
            return -ENOTTY;
        }
        if let Some(result) = terminal_common(request, arg) {
            return result;
        }
        return match request {
            TIOCGWINSZ => {
                let (rows, cols) = console_size(term.handle);
                // SAFETY: the Linux contract: a `struct winsize`.
                unsafe { write_winsize(arg, [rows, cols, 0, 0]) };
                0
            }
            TCGETS | TCGETS2 => {
                let mut termios = crate::pty::Termios::sane();
                if term.raw {
                    termios.lflag = 0;
                }
                // SAFETY: the Linux contract: a termios (termios2 for TCGETS2).
                unsafe { store_termios(&termios, request, arg) };
                0
            }
            TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
                if arg.is_null() {
                    return -EFAULT;
                }
                // SAFETY: the Linux contract: `c_lflag` is the fourth word.
                let lflag = unsafe { (arg.add(12) as *const u32).read_unaligned() };
                term.raw = lflag & (ICANON | ECHO) == 0;
                0
            }
            _ => -EINVAL,
        };
    }
    let is_tty = matches!(&*object, Object::Tty(kind) if is_terminal(*kind));
    if !is_tty {
        return -ENOTTY;
    }
    if let Some(result) = terminal_common(request, arg) {
        return result;
    }
    match request {
        TIOCGWINSZ => {
            let mut reply = [0u8; 32];
            let (rows, cols) = match call(CONSOLE.load(Ordering::Relaxed), proto::CONSOLE_GET_INFO, &[], &mut reply)
                .and_then(|len| decode::<proto::ConsoleInfo>(&reply[..len]))
            {
                Ok(info) => (info.rows as u16, info.cols as u16),
                Err(_) => (25, 80),
            };
            // SAFETY: the Linux contract: `arg` points at a `struct winsize`.
            unsafe {
                let ws = arg as *mut u16;
                ws.write(rows);
                ws.add(1).write(cols);
                ws.add(2).write(0);
                ws.add(3).write(0);
            }
            0
        }
        TCGETS | TCGETS2 => {
            // The kernel's `struct termios`: four flag words, `c_line` and
            // nineteen control characters, 36 bytes -- not a C library's
            // larger userspace struct. glibc passes a 36-byte buffer on its
            // stack, so writing more smashes it. `termios2` adds the two
            // speeds. The flags: canonical mode with echo, which is what the
            // console's line input actually does -- unless a program asked
            // for raw mode with `tcsetattr`, in which case the flags it asked
            // for are what it reads back.
            // SAFETY: the Linux contract: `arg` points at a termios (or a
            // termios2 for TCGETS2).
            unsafe {
                core::ptr::write_bytes(arg, 0, 36);
                if request == TCGETS2 {
                    (arg.add(36) as *mut u32).write_unaligned(38400); // c_ispeed
                    (arg.add(40) as *mut u32).write_unaligned(38400); // c_ospeed
                }
                let words = arg as *mut u32;
                words.write(0o2400); // c_iflag: ICRNL | IXON
                words.add(1).write(0o5); // c_oflag: OPOST | ONLCR
                words.add(2).write(0o277); // c_cflag: B38400 | CS8 | CREAD
                words.add(3).write(if console_raw() {
                    0 // no ICANON, no ECHO: the program reads keys itself
                } else {
                    0o105073 // c_lflag: ISIG ICANON ECHO ECHOE ECHOK IEXTEN ECHOCTL ECHOKE
                });
            }
            0
        }
        TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
            // Only one thing about a termios matters here: whether the program
            // wants the console to edit and echo lines, or wants the keys. The
            // console has no other modes to set, so the rest is read and kept
            // only insofar as `TCGETS` reports it back.
            if arg.is_null() {
                return -EFAULT;
            }
            // SAFETY: the Linux contract: `arg` points at a termios, and
            // `c_lflag` is its fourth word.
            let lflag = unsafe { (arg.add(12) as *const u32).read_unaligned() };
            CONSOLE_RAW.store(
                u32::from(lflag & (ICANON | ECHO) == 0),
                Ordering::Relaxed,
            );
            0
        }
        TIOCGPGRP => {
            // SAFETY: the Linux contract: `arg` points at a pid_t.
            unsafe { (arg as *mut i32).write(crate::pid() as i32) };
            0
        }
        _ => -EINVAL,
    }
}

const TIOCSWINSZ: u64 = 0x5414;
const TIOCGPTN: u64 = 0x8004_5430;
const TIOCSPTLCK: u64 = 0x4004_5431;
const TIOCGPTPEER: u64 = 0x5441;

/// Terminal requests with nothing behind them here, on any terminal:
/// controlling terminals, process groups and flow control, in a system
/// with one session.
fn terminal_common(request: u64, arg: *mut u8) -> Option<i64> {
    const TIOCSCTTY: u64 = 0x540E;
    const TIOCNOTTY: u64 = 0x5422;
    const TIOCSPGRP: u64 = 0x5410;
    const TIOCGSID: u64 = 0x5429;
    const TCSBRK: u64 = 0x5409;
    const TCXONC: u64 = 0x540A;
    const TCFLSH: u64 = 0x540B;
    const TIOCEXCL: u64 = 0x540C;
    const TIOCNXCL: u64 = 0x540D;
    const TIOCSBRK: u64 = 0x5427;
    const TIOCCBRK: u64 = 0x5428;
    match request {
        TIOCSCTTY | TIOCNOTTY | TIOCSPGRP | TCSBRK | TCXONC | TCFLSH | TIOCEXCL | TIOCNXCL | TIOCSBRK | TIOCCBRK => Some(0),
        TIOCGPGRP | TIOCGSID => {
            if arg.is_null() {
                return Some(-EFAULT);
            }
            // SAFETY: the Linux contract: `arg` points at a pid_t.
            unsafe { (arg as *mut i32).write_unaligned(crate::pid() as i32) };
            Some(0)
        }
        _ => None,
    }
}

/// # Safety
/// `arg` must point at a `struct winsize`.
unsafe fn write_winsize(arg: *mut u8, size: [u16; 4]) {
    // SAFETY: the caller's contract.
    unsafe {
        for (i, value) in size.iter().enumerate() {
            (arg.add(i * 2) as *mut u16).write_unaligned(*value);
        }
    }
}

/// # Safety
/// `arg` must point at a termios, or a termios2 for the `*2` requests.
unsafe fn store_termios(termios: &crate::pty::Termios, request: u64, arg: *mut u8) {
    // SAFETY: the caller's contract.
    unsafe {
        termios.store(arg);
        if request == TCGETS2 {
            (arg.add(36) as *mut u32).write_unaligned(38400);
            (arg.add(40) as *mut u32).write_unaligned(38400);
        }
    }
}

/// `ioctl` on a pty end.
///
/// # Safety
/// The Linux contract for each request.
unsafe fn pty_ioctl(pty: &crate::pty::Shared, request: u64, arg: *mut u8) -> i64 {
    if let Some(result) = terminal_common(request, arg) {
        return result;
    }
    if arg.is_null() && request != TIOCGPTPEER {
        return -EFAULT;
    }
    match request {
        TCGETS | TCGETS2 => {
            let termios = pty.lock().termios;
            // SAFETY: forwarded contract.
            unsafe { store_termios(&termios, request, arg) };
            0
        }
        TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
            // SAFETY: forwarded contract.
            pty.lock().termios = unsafe { crate::pty::Termios::load(arg) };
            0
        }
        TIOCGWINSZ => {
            let size = crate::pty::winsize(pty);
            // SAFETY: forwarded contract.
            unsafe { write_winsize(arg, size) };
            0
        }
        TIOCSWINSZ => {
            let mut size = [0u16; 4];
            for (i, value) in size.iter_mut().enumerate() {
                // SAFETY: forwarded contract.
                *value = unsafe { (arg.add(i * 2) as *const u16).read_unaligned() };
            }
            crate::pty::set_winsize(pty, size);
            0
        }
        TIOCGPTN => {
            let number = pty.lock().number;
            // SAFETY: forwarded contract: an unsigned int.
            unsafe { (arg as *mut u32).write_unaligned(number) };
            0
        }
        TIOCSPTLCK => 0,
        TIOCGPTPEER => {
            let (master, number) = {
                let end = pty.lock();
                (end.master, end.number)
            };
            if !master {
                return -ENOTTY;
            }
            match crate::pty::open_slave(number) {
                Ok(slave) => install_at_least(Arc::new(SpinLock::new(Object::Pty(slave))), 0),
                Err(errno) => -errno,
            }
        }
        _ => -EINVAL,
    }
}

const F_DUPFD: i32 = 0;
const F_GETFD: i32 = 1;
const F_SETFD: i32 = 2;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const F_DUPFD_CLOEXEC: i32 = 1030;

pub fn fcntl(fd: i32, command: i32, arg: i64) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    match command {
        F_DUPFD | F_DUPFD_CLOEXEC => install_at_least(entry, arg.max(0) as usize),
        // A program started by `execve` inherits no descriptors beyond the
        // console (`spawn.rs`), so every descriptor is in effect close-on-exec
        // and there is no flag to keep.
        F_GETFD | F_SETFD => 0,
        F_GETFL => match &*entry.lock() {
            Object::File(file) => file.flags as i64,
            Object::Socket(socket) => (socket.flags | O_RDWR) as i64,
            Object::Mem(_) => O_RDONLY as i64,
            Object::Pipe(end) => end.write as i64 | if end.nonblock { O_NONBLOCK as i64 } else { 0 },
            Object::Null | Object::Random | Object::Memfd(_) | Object::Epoll(_) | Object::Handle(_) => O_RDWR as i64,
            Object::EventFd(counter) => O_RDWR as i64 | if counter.nonblock { O_NONBLOCK as i64 } else { 0 },
            Object::Unix(end) => O_RDWR as i64 | if end.nonblock { O_NONBLOCK as i64 } else { 0 },
            Object::Tty(Tty::Input) | Object::Dir(_) => 0,
            Object::Tty(_) | Object::Term(_) => O_RDWR as i64,
            Object::Pty(pty) => O_RDWR as i64 | if pty.lock().nonblock { O_NONBLOCK as i64 } else { 0 },
        },
        F_SETFL => {
            let requested = arg as i32;
            match &mut *entry.lock() {
                Object::Socket(socket) => socket.flags = (socket.flags & !O_NONBLOCK) | (requested & O_NONBLOCK),
                Object::Pipe(end) => end.nonblock = requested & O_NONBLOCK != 0,
                Object::Unix(end) => end.nonblock = requested & O_NONBLOCK != 0,
                Object::EventFd(counter) => counter.nonblock = requested & O_NONBLOCK != 0,
                Object::Pty(pty) => pty.lock().nonblock = requested & O_NONBLOCK != 0,
                _ => {}
            }
            0
        }
        // memfd seals (F_ADD_SEALS, F_GET_SEALS): nothing is ever sealed,
        // and nothing needs to be: one process holds the memory.
        1033 | 1034 => 0,
        _ => -EINVAL,
    }
}

/// `struct pollfd`.
#[repr(C)]
pub struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x1;

/// `poll`. Pipes that a started program writes into are ready only once it
/// has written (or exited), so while one is the only thing that could become
/// ready, this serves started programs until it does or the timeout passes.
pub unsafe fn poll(fds: *mut PollFd, count: usize, timeout_ms: i32) -> i64 {
    let deadline = (timeout_ms >= 0).then(|| libnode::clock_ns().saturating_add(timeout_ms as u64 * 1_000_000));
    loop {
        let mut waiting_on_children = false;
        let mut sockets = false;
        let mut handles = crate::native::Waits::new();
        // SAFETY: forwarded contract.
        let ready = unsafe { poll_once(fds, count, timeout_ms, &mut waiting_on_children, &mut sockets, &mut handles) };
        if ready != 0 || !waiting_on_children {
            return ready;
        }
        let now = libnode::clock_ns();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return 0;
        }
        // With sockets in the set too, come back for them every 10 ms.
        let slice = if sockets { Some(now + 10_000_000) } else { None };
        let until = match (deadline, slice) {
            (Some(deadline), Some(slice)) => deadline.min(slice),
            (deadline, slice) => deadline.or(slice).unwrap_or(0),
        };
        if crate::relay::wait_with(until, &handles) {
            return -EINTR;
        }
        crate::relay::pump();
    }
}

unsafe fn poll_once(
    fds: *mut PollFd,
    count: usize,
    timeout_ms: i32,
    waiting_on_children: &mut bool,
    sockets: &mut bool,
    handles: &mut crate::native::Waits,
) -> i64 {
    const POLLOUT: i16 = 0x4;
    const POLLERR: i16 = 0x8;
    const POLLHUP: i16 = 0x10;
    const POLLNVAL: i16 = 0x20;
    const MAX_WATCHED: usize = 32;

    // Files and the console are ready the moment they are asked about: a
    // console line input blocks inside `read` rather than signalling anything
    // a program could wait on. Sockets are the descriptors that need waiting
    // for, so they are collected into one request to the network service.
    let mut watched: [(u32, u8); MAX_WATCHED] = [(0, 0); MAX_WATCHED];
    let mut positions: [usize; MAX_WATCHED] = [0; MAX_WATCHED];
    let mut socket_count = 0;
    let mut ready = 0i64;
    let mut immediate = false;

    for index in 0..count {
        // SAFETY: the Linux contract: `count` pollfds.
        let item = unsafe { &mut *fds.add(index) };
        if item.fd < 0 {
            item.revents = 0;
            continue;
        }
        match get(item.fd) {
            Ok(entry) => {
                let mut guard = entry.lock();
                let object = &mut *guard;
                if let Object::Socket(socket) = &*object {
                    item.revents = 0;
                    if socket_count < MAX_WATCHED {
                        let mut interest = 0;
                        if item.events & POLLIN != 0 {
                            interest |= ready::READ;
                        }
                        if item.events & POLLOUT != 0 {
                            interest |= ready::WRITE;
                        }
                        watched[socket_count] = (socket.id, interest);
                        positions[socket_count] = index;
                        socket_count += 1;
                    }
                } else if let Object::EventFd(counter) = &*object {
                    let readable = counter.value > 0;
                    item.revents = (item.events & POLLOUT) | if readable { item.events & POLLIN } else { 0 };
                    if !readable {
                        // Written by another thread: `poll` looks again shortly.
                        *waiting_on_children = true;
                    }
                    if item.revents != 0 {
                        immediate = true;
                        ready += 1;
                    }
                } else if let Object::Unix(end) = &mut *object {
                    let readable = crate::unix::readable(end);
                    let hung_up = end.stream.as_mut().is_some_and(|stream| stream.hung_up());
                    item.revents = (item.events & POLLOUT) | if readable { item.events & POLLIN } else { 0 };
                    if hung_up {
                        item.revents |= POLLHUP;
                    }
                    let wait = match (&end.stream, &end.listener) {
                        (Some(stream), _) => Some(stream.read_wait()),
                        (None, Some(listener)) => Some(listener.read_wait()),
                        _ => None,
                    };
                    if let (false, Some((handle, signals))) = (readable, wait) {
                        // A kernel channel: `poll` waits on it.
                        handles.push((handle, signals));
                        *waiting_on_children = true;
                    } else if !readable {
                        // Filled by another thread (or, for the compositor,
                        // by input): `poll` looks again shortly.
                        *waiting_on_children = true;
                    }
                    if item.revents != 0 {
                        immediate = true;
                        ready += 1;
                    }
                } else if let Object::Handle(handle) = &*object {
                    let readable = handle_ready(*handle);
                    item.revents = if readable { item.events & POLLIN } else { 0 };
                    if readable {
                        immediate = true;
                        ready += 1;
                    } else {
                        // `poll` waits on it with the children's channels.
                        handles.push((
                            libnode::HandleValue(*handle),
                            libnode::abi::Signals::READABLE.or(libnode::abi::Signals::PEER_CLOSED),
                        ));
                        *waiting_on_children = true;
                    }
                } else if let Object::Tty(Tty::Input) = &*object {
                    let readable = tty_input_ready();
                    item.revents = if readable { item.events & POLLIN } else { 0 };
                    if readable {
                        immediate = true;
                        ready += 1;
                    } else {
                        // Keys arrive at the console, which signals nothing
                        // a program could wait on: look again shortly.
                        *waiting_on_children = true;
                        *sockets = true;
                    }
                } else if let Object::Pty(pty) = &*object {
                    let pty = pty.clone();
                    let readable = crate::pty::readable(&pty);
                    item.revents = (item.events & POLLOUT) | if readable { item.events & POLLIN } else { 0 };
                    if !readable {
                        handles.push(pty.lock().read_wait());
                        *waiting_on_children = true;
                    }
                    if item.revents != 0 {
                        immediate = true;
                        ready += 1;
                    }
                } else if let Object::Term(term) = &mut *object {
                    let readable = term.kind == Tty::Input && term_ready(term) || term.kind != Tty::Input && term.raw && term_ready(term);
                    item.revents = (item.events & POLLOUT) | if readable { item.events & POLLIN } else { 0 };
                    if !readable && item.events & POLLIN != 0 {
                        // Keys arrive at the console, which signals nothing
                        // to wait on: look again shortly.
                        *waiting_on_children = true;
                        *sockets = true;
                    }
                    if item.revents != 0 {
                        immediate = true;
                        ready += 1;
                    }
                } else if let Object::Pipe(end) = &*object {
                    let readable = !end.write && pipe_readable(&end.pipe);
                    item.revents = if end.write { item.events & POLLOUT } else if readable { item.events & POLLIN } else { 0 };
                    if !end.write && !readable {
                        // `poll` waits on the read end with the children's
                        // channels: a write anywhere wakes it.
                        let (handle, signals) = end.pipe.lock().read_wait();
                        handles.push((handle, signals));
                        *waiting_on_children = true;
                    }
                    if item.revents != 0 {
                        immediate = true;
                        ready += 1;
                    }
                } else {
                    item.revents = item.events & (POLLIN | POLLOUT);
                    immediate = true;
                    ready += 1;
                }
            }
            Err(_) => {
                item.revents = POLLNVAL;
                immediate = true;
                ready += 1;
            }
        }
    }

    if socket_count == 0 {
        // Nothing but files and the console: there is nothing to wait on. A
        // timeout is still a timeout, so honour it rather than spinning.
        // (Pipes a started program fills are `poll`'s to wait for.)
        if !immediate && timeout_ms > 0 && !*waiting_on_children {
            crate::sleep_until(
                libnode::clock_ns().saturating_add(timeout_ms as u64 * 1_000_000),
            );
        }
        return ready;
    }

    // A file or the console being ready does not mean nothing else is: a
    // program that polls its keyboard and its socket together expects both
    // answers. Ask the network service without waiting when something is
    // already ready, and with the caller's timeout when nothing is.
    let timeout = if immediate {
        0
    } else if *waiting_on_children {
        // Sockets and children both: look at the sockets without waiting;
        // `poll` then waits a short while for a child and comes round again.
        *sockets = true;
        0
    } else if timeout_ms < 0 {
        u32::MAX
    } else {
        timeout_ms as u32
    };
    let mut bits = [0u8; MAX_WATCHED];
    if crate::net::poll(&watched[..socket_count], timeout, &mut bits) < 0 {
        return -EIO;
    }
    for index in 0..socket_count {
        let ready_bits = bits[index];
        let mut revents = 0;
        if ready_bits & ready::READ != 0 {
            revents |= POLLIN;
        }
        if ready_bits & ready::WRITE != 0 {
            revents |= POLLOUT;
        }
        if ready_bits & ready::CLOSED != 0 {
            revents |= POLLERR | POLLHUP;
        }
        // SAFETY: `positions` records indices below `count`.
        let item = unsafe { &mut *fds.add(positions[index]) };
        item.revents = revents;
        if revents != 0 {
            ready += 1;
        }
    }
    ready
}

// ---------------------------------------------------------------------------
// stat and the namespace
// ---------------------------------------------------------------------------

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFCHR: u32 = 0o020000;
const S_IFSOCK: u32 = 0o140000;
const AT_EMPTY_PATH: i32 = 0x1000;
const AT_REMOVEDIR: i32 = 0x200;

/// Linux's `makedev`.
fn dev_number(major: u32, minor: u32) -> u64 {
    let (major, minor) = (major as u64, minor as u64);
    ((major & 0xffff_f000) << 32) | ((major & 0xfff) << 8) | ((minor & 0xffff_ff00) << 12) | (minor & 0xff)
}

/// Fill a Linux x86-64 `struct stat` (144 bytes).
unsafe fn fill_stat(out: *mut u8, ino: u64, mode: u32, size: u64, mtime_ns: u64) {
    // SAFETY: the Linux contract: `out` points at a `struct stat`.
    unsafe {
        core::ptr::write_bytes(out, 0, 144);
        let at = |offset: usize| out.add(offset);
        (at(0) as *mut u64).write(1); // st_dev
        (at(8) as *mut u64).write(ino); // st_ino
        (at(16) as *mut u64).write(1); // st_nlink
        (at(24) as *mut u32).write(mode); // st_mode
        (at(48) as *mut i64).write(size as i64); // st_size
        (at(56) as *mut i64).write(4096); // st_blksize
        (at(64) as *mut i64).write(size.div_ceil(512) as i64); // st_blocks
        for time in [72, 88, 104] {
            // st_atim, st_mtim, st_ctim
            (at(time) as *mut i64).write((mtime_ns / 1_000_000_000) as i64);
            (at(time + 8) as *mut i64).write((mtime_ns % 1_000_000_000) as i64);
        }
    }
}

/// The mode and size of a path liblx answers itself: the devices, the
/// synthetic `/proc` and `/sys` files, and the directories they sit in (a
/// program checks `access("/proc")` before it trusts `/proc/self/exe`).
fn synthetic_stat(path: &str) -> Option<(u32, u64)> {
    let path = crate::linux::unmap_path(path);
    match path {
        "/dev/null" | "/dev/urandom" | "/dev/random" | "/dev/ptmx" | "/dev/tty" => return Some((S_IFCHR | 0o666, 0)),
        "/dev/pts" => return Some((S_IFDIR | 0o755, 0)),
        _ if path.starts_with("/dev/pts/") => return Some((S_IFCHR | 0o620, 0)),
        "/dev" | "/proc" | "/proc/self" | "/proc/net" | "/sys" | "/sys/devices" | "/sys/devices/system" | "/sys/devices/system/cpu" => {
            return Some((S_IFDIR | 0o555, 0))
        }
        // A symbolic link, to the program.
        "/proc/self/exe" => return Some((S_IFREG | 0o755, 0)),
        _ => {}
    }
    crate::net::synthetic_file(path)
        .or_else(|| crate::linux::synthetic_file(path))
        .map(|content| (S_IFREG | 0o444, content.len() as u64))
}

/// The directories liblx answers itself, and what is in them: the devices
/// it provides, and the parts of `/proc` and `/sys` it makes up.
fn synthetic_dir(path: &str) -> Option<Vec<(String, bool)>> {
    let names: &[(&str, bool)] = match crate::linux::unmap_path(path) {
        "/dev" => &[("null", false), ("random", false), ("urandom", false), ("tty", false), ("ptmx", false), ("pts", true)],
        "/dev/pts" => &[],
        "/proc" => &[
            ("self", true),
            ("net", true),
            ("cpuinfo", false),
            ("meminfo", false),
            ("uptime", false),
            ("loadavg", false),
            ("stat", false),
            ("version", false),
        ],
        "/proc/net" => &[("dev", false)],
        "/proc/self" => &[("exe", false), ("status", false)],
        "/sys" => &[("devices", true)],
        "/sys/devices" => &[("system", true)],
        "/sys/devices/system" => &[("cpu", true)],
        "/sys/devices/system/cpu" => &[("online", false), ("possible", false), ("present", false)],
        _ => return None,
    };
    let mut entries = alloc::vec![(String::from("."), true), (String::from(".."), true)];
    entries.extend(names.iter().map(|(name, dir)| (String::from(*name), *dir)));
    Some(entries)
}

unsafe fn stat_path(path: &str, out: *mut u8) -> i64 {
    if let Some((mode, size)) = synthetic_stat(path) {
        // SAFETY: forwarded contract.
        unsafe { fill_stat(out, 0, mode, size, 0) };
        return 0;
    }
    match fs_stat(path) {
        Ok(stat) => {
            // Directories are the owner's alone, as a program making a
            // private directory (tmux's /tmp/tmux-0) checks they are: there
            // is one user, so nothing is lost.
            let mode = match stat.kind {
                proto::fs_kind::DIRECTORY => S_IFDIR | 0o700,
                proto::fs_kind::SOCKET => S_IFSOCK | 0o777,
                _ => S_IFREG | 0o644,
            };
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, stat.node, mode, stat.size, stat.modified_ns) };
            0
        }
        Err(errno) => -errno,
    }
}

pub unsafe fn fstat(fd: i32, out: *mut u8) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    let path = match &mut *object {
        Object::Tty(kind) => {
            // What the console's server does with the stream: the terminal,
            // or (a pipe or file it relays to) something read in order.
            const S_IFIFO: u32 = 0o010000;
            let mode = if is_terminal(*kind) { S_IFCHR | 0o620 } else { S_IFIFO | 0o600 };
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, mode, 0, 0) };
            return 0;
        }
        Object::Socket(_) => {
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, S_IFSOCK | 0o777, 0, 0) };
            return 0;
        }
        Object::Mem(mem) => {
            let size = mem.content.len() as u64;
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, S_IFREG | 0o444, size, 0) };
            return 0;
        }
        Object::Null | Object::Random | Object::Handle(_) => {
            // The device numbers Linux gives them: glibc's `daemon()`
            // checks that what it opened as /dev/null is 1:3.
            let rdev = match &*object {
                Object::Null => dev_number(1, 3),
                Object::Random => dev_number(1, 9),
                _ => 0,
            };
            // SAFETY: forwarded contract.
            unsafe {
                fill_stat(out, 0, S_IFCHR | 0o666, 0, 0);
                (out.add(40) as *mut u64).write(rdev);
            }
            return 0;
        }
        Object::Unix(_) => {
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, S_IFSOCK | 0o777, 0, 0) };
            return 0;
        }
        Object::Memfd(memfd) => {
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, S_IFREG | 0o600, memfd.size, 0) };
            return 0;
        }
        Object::Epoll(_) | Object::EventFd(_) => {
            // SAFETY: forwarded contract. Anonymous inodes, as on Linux.
            unsafe { fill_stat(out, 0, 0o600, 0, 0) };
            return 0;
        }
        Object::Pipe(_) => {
            const S_IFIFO: u32 = 0o010000;
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, S_IFIFO | 0o600, 0, 0) };
            return 0;
        }
        Object::Pty(pty) => {
            let (master, number) = {
                let end = pty.lock();
                (end.master, end.number)
            };
            // `/dev/ptmx` is 5:2; a slave is 136:N, which is how glibc's
            // `ttyname` and `ptsname` recognise one.
            let ino = if master { 0x502 } else { 0x8800 + number as u64 };
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, ino, S_IFCHR | 0o620, 0, 0) };
            if !master {
                // st_rdev: makedev(136, N).
                // SAFETY: forwarded contract.
                unsafe { (out.add(40) as *mut u64).write(dev_number(136, number)) };
            }
            return 0;
        }
        Object::Term(term) => {
            let mode = if term_is_terminal(term) { S_IFCHR | 0o620 } else { 0o010000 | 0o600 };
            // SAFETY: forwarded contract.
            unsafe { fill_stat(out, 0, mode, 0, 0) };
            return 0;
        }
        Object::File(file) => file.path.clone(),
        Object::Dir(dir) => dir.path.clone(),
    };
    // SAFETY: forwarded contract.
    unsafe { stat_path(&path, out) }
}

pub unsafe fn fstatat(dirfd: i32, path: *const u8, out: *mut u8, flags: i32) -> i64 {
    // SAFETY: forwarded contract.
    let path = match unsafe { c_str(path) } {
        Ok(path) => path,
        Err(errno) => return -errno,
    };
    if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
        // SAFETY: forwarded contract.
        return unsafe { fstat(dirfd, out) };
    }
    match resolve(dirfd, path) {
        // SAFETY: forwarded contract.
        Ok(path) => unsafe { stat_path(&path, out) },
        Err(errno) => -errno,
    }
}

pub unsafe fn faccessat(dirfd: i32, path: *const u8) -> i64 {
    // There are no permissions to check: a path is accessible if it exists.
    // SAFETY: forwarded contract.
    let path = match unsafe { c_str(path) }.and_then(|path| resolve(dirfd, path)) {
        Ok(path) => path,
        Err(errno) => return -errno,
    };
    if synthetic_stat(&path).is_some() {
        return 0;
    }
    match fs_stat(&path) {
        Ok(_) => 0,
        Err(errno) => -errno,
    }
}

pub unsafe fn getdents64(fd: i32, buf: *mut u8, len: usize) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let mut object = entry.lock();
    let Object::Dir(dir) = &mut *object else { return -ENOTDIR };
    if dir.entries.is_none() {
        // The listing comes in pages of at most 60 KiB ("path\0start"); an
        // empty page is the end.
        let mut listing = alloc::vec![0u8; 60 * 1024];
        let mut entries = alloc::vec![(String::from("."), true), (String::from(".."), true)];
        loop {
            let start = alloc::format!("{}", entries.len() - 2);
            let got = match call(files(), proto::FS_LIST, &[dir.path.as_bytes(), b"\0", start.as_bytes()], &mut listing) {
                Ok(got) => got,
                Err(errno) => return -errno,
            };
            let before = entries.len();
            // Each record is "name\t{d|f}\tsize", NUL-terminated.
            for record in listing[..got].split(|b| *b == 0).filter(|r| !r.is_empty()) {
                let mut fields = record.split(|b| *b == b'\t');
                let name = String::from_utf8_lossy(fields.next().unwrap_or_default()).into_owned();
                let is_dir = fields.next() == Some(b"d");
                entries.push((name, is_dir));
            }
            if entries.len() == before {
                break;
            }
        }
        dir.entries = Some(entries);
    }
    let entries = dir.entries.as_ref().map_or(&[][..], |e| &e[..]);
    let mut written = 0;
    while dir.position < entries.len() {
        let (name, is_dir) = &entries[dir.position];
        // `struct linux_dirent64`: ino, off, reclen, type, name, NUL, padded to 8.
        let reclen = (19 + name.len() + 1).div_ceil(8) * 8;
        if written + reclen > len {
            break;
        }
        // SAFETY: the Linux contract: `buf` has `len` bytes; `reclen` fits.
        unsafe {
            let at = buf.add(written);
            core::ptr::write_bytes(at, 0, reclen);
            (at as *mut u64).write_unaligned(dir.position as u64 + 1);
            (at.add(8) as *mut i64).write_unaligned(dir.position as i64 + 1);
            (at.add(16) as *mut u16).write_unaligned(reclen as u16);
            at.add(18).write(if *is_dir { 4 } else { 8 }); // DT_DIR, DT_REG
            core::ptr::copy_nonoverlapping(name.as_ptr(), at.add(19), name.len());
        }
        written += reclen;
        dir.position += 1;
    }
    if written == 0 && dir.position < entries.len() {
        return -EINVAL;
    }
    written as i64
}

pub unsafe fn getcwd(buf: *mut u8, len: usize) -> i64 {
    let cwd = CWD.lock();
    if cwd.len() + 1 > len {
        return -ERANGE;
    }
    // SAFETY: the Linux contract: `buf` has `len` bytes; checked above.
    unsafe {
        core::ptr::copy_nonoverlapping(cwd.as_ptr(), buf, cwd.len());
        buf.add(cwd.len()).write(0);
    }
    cwd.len() as i64 + 1
}

pub unsafe fn chdir(path: *const u8) -> i64 {
    // SAFETY: forwarded contract.
    let path = match unsafe { c_str(path) }.and_then(|path| resolve(AT_FDCWD, path)) {
        Ok(path) => path,
        Err(errno) => return -errno,
    };
    if synthetic_dir(&path).is_some() {
        *CWD.lock() = path;
        return 0;
    }
    match fs_stat(&path) {
        Ok(stat) if stat.kind == proto::fs_kind::DIRECTORY => {
            *CWD.lock() = path;
            0
        }
        Ok(_) => -ENOTDIR,
        Err(errno) => -errno,
    }
}

pub unsafe fn mkdirat(dirfd: i32, path: *const u8) -> i64 {
    // SAFETY: forwarded contract.
    match unsafe { c_str(path) }.and_then(|path| resolve(dirfd, path)).and_then(|path| fs_create(&path, true)) {
        Ok(node) => {
            fs_close(node.node);
            0
        }
        Err(errno) => -errno,
    }
}

pub unsafe fn unlinkat(dirfd: i32, path: *const u8) -> i64 {
    let _ = AT_REMOVEDIR; // the service removes either kind
    // SAFETY: forwarded contract.
    let result = unsafe { c_str(path) }
        .and_then(|path| resolve(dirfd, path))
        .and_then(|path| call(files(), proto::FS_UNLINK, &[path.as_bytes()], &mut []));
    match result {
        Ok(_) => 0,
        Err(errno) => -errno,
    }
}

/// `FS_RENAME`: atomic on NodeFS, files and directories alike. FAT cannot
/// rename; there a regular file is copied and the original removed, which is
/// not atomic, and a directory cannot be moved at all.
pub unsafe fn renameat(old_dirfd: i32, old: *const u8, new_dirfd: i32, new: *const u8) -> i64 {
    // SAFETY: forwarded contract.
    let paths = unsafe { c_str(old) }
        .and_then(|old| resolve(old_dirfd, old))
        .and_then(|old| Ok((old, unsafe { c_str(new) }.and_then(|new| resolve(new_dirfd, new))?)));
    let (old, new) = match paths {
        Ok(paths) => paths,
        Err(errno) => return -errno,
    };
    if old == new {
        return 0;
    }
    // The volume renames atomically if it can (NodeFS); FAT cannot, and
    // answers ENOSYS, and then the file is copied and the old one removed.
    match call(files(), proto::FS_RENAME, &[old.as_bytes(), b"\0", new.as_bytes()], &mut []) {
        Ok(_) => 0,
        Err(ENOSYS) => match rename_by_copy(&old, &new) {
            Ok(()) => 0,
            Err(errno) => -errno,
        },
        Err(errno) => -errno,
    }
}

/// `fsync` and friends: ask the filesystem to make everything durable.
pub fn sync() -> i64 {
    match call(files(), proto::FS_SYNC, &[], &mut []) {
        Ok(_) | Err(ENOSYS) => 0,
        Err(errno) => -errno,
    }
}

fn rename_by_copy(old: &str, new: &str) -> Result<(), i64> {
    if old == new {
        return Ok(());
    }
    let source = fs_open(old)?;
    if source.kind == proto::fs_kind::DIRECTORY {
        fs_close(source.node);
        return Err(ENOSYS);
    }
    // rename replaces an existing file, as a linker writing over last
    // build's output expects.
    match fs_stat(new) {
        Ok(stat) if stat.kind == proto::fs_kind::DIRECTORY => {
            fs_close(source.node);
            return Err(EISDIR);
        }
        Ok(_) => {
            if let Err(errno) = call(files(), proto::FS_UNLINK, &[new.as_bytes()], &mut []) {
                fs_close(source.node);
                return Err(errno);
            }
        }
        Err(_) => {}
    }
    let target = match fs_create(new, false) {
        Ok(target) => target,
        Err(errno) => {
            fs_close(source.node);
            return Err(errno);
        }
    };
    let mut chunk = alloc::vec![0u8; MAX_IO];
    let mut offset = 0;
    let result = loop {
        match fs_read(source.node, offset, &mut chunk) {
            Ok(0) => break Ok(()),
            Ok(got) => match fs_write(target.node, offset, &chunk[..got]) {
                Ok(_) => offset += got as u64,
                Err(errno) => break Err(errno),
            },
            Err(errno) => break Err(errno),
        }
    };
    fs_close(source.node);
    fs_close(target.node);
    result?;
    call(files(), proto::FS_UNLINK, &[old.as_bytes()], &mut []).map(|_| ())
}

// ---------------------------------------------------------------------------
// Pipes, and the state a spawned child borrows (spawn.rs)
// ---------------------------------------------------------------------------

/// `pipe2`: two descriptors on the two ends of one pipe (`pipe.rs`).
pub unsafe fn pipe2(fds: *mut i32, flags: i32) -> i64 {
    let pipe = match Pipe::create() {
        Ok(pipe) => Arc::new(SpinLock::new(pipe)),
        Err(errno) => return -errno,
    };
    let nonblock = flags & O_NONBLOCK != 0;
    let end = |write| Arc::new(SpinLock::new(Object::Pipe(PipeEnd { pipe: pipe.clone(), write, nonblock })));
    let read = install_at_least(end(false), 0);
    if read < 0 {
        return read;
    }
    let write = install_at_least(end(true), 0);
    if write < 0 {
        close(read as i32);
        return write;
    }
    // SAFETY: the Linux contract: `fds` points at two ints.
    unsafe {
        fds.write(read as i32);
        fds.add(1).write(write as i32);
    }
    0
}

/// Before a fork: open every open file again, and put the new node in the
/// descriptor for the child's copy of memory to keep. The filesystem
/// service closes a node when either process closes it, so each process
/// needs its own. Returns what [`fork_finish`] gives back to the parent.
pub fn fork_prepare() -> Vec<(Entry, u64)> {
    let entries: Vec<Entry> = {
        let table = TABLE.lock();
        let mut seen: Vec<Entry> = Vec::new();
        for entry in table.iter().flatten() {
            if !seen.iter().any(|e| Arc::ptr_eq(e, entry)) {
                seen.push(entry.clone());
            }
        }
        seen
    };
    let mut swapped = Vec::new();
    for entry in entries {
        let mut object = entry.lock();
        let (node, path) = match &mut *object {
            Object::File(file) => (&mut file.node, file.path.clone()),
            Object::Dir(dir) => (&mut dir.node, dir.path.clone()),
            _ => continue,
        };
        if let Ok(reply) = fs_open(&path) {
            let parent = core::mem::replace(node, reply.node);
            drop(object);
            swapped.push((entry, parent));
        }
    }
    swapped
}

/// After the clone: the parent's descriptors get their own nodes back.
pub fn fork_finish(swapped: Vec<(Entry, u64)>) {
    for (entry, parent) in swapped {
        let mut object = entry.lock();
        match &mut *object {
            Object::File(file) => file.node = parent,
            Object::Dir(dir) => dir.node = parent,
            _ => {}
        }
    }
}

/// In a forked child: half-read input and half-written log lines were the
/// parent's.
pub fn after_fork() {
    *PENDING_INPUT.lock() = (Vec::new(), 0);
    MIRROR.lock().clear();
}

/// The descriptor table and working directory, as `clone(CLONE_VFORK)` found
/// them: the parent's state, put back when the child execs or exits.
pub struct Saved {
    table: Vec<Option<Entry>>,
    cwd: String,
}

/// Copy the parent's state. The child then works on the live table, so that
/// its `close`, `dup2` and `chdir` do not reach the parent. Descriptors share
/// their objects, as they would after a fork.
pub fn save() -> Saved {
    Saved { table: TABLE.lock().clone(), cwd: CWD.lock().clone() }
}

/// Put the parent's state back, dropping whatever the child had open.
pub fn restore(saved: Saved) {
    let child = core::mem::replace(&mut *TABLE.lock(), saved.table);
    *CWD.lock() = saved.cwd;
    drop(child);
}

/// Append `data` to a file descriptor's object, at its offset, for a
/// started program writing into it (`relay.rs`).
pub(crate) fn write_entry(entry: &Entry, data: &[u8]) -> Result<(), i64> {
    let mut object = entry.lock();
    let Object::File(file) = &mut *object else { return Err(EBADF) };
    if file.flags & O_APPEND != 0 {
        file.offset = file.size;
    }
    let mut done = 0;
    while done < data.len() {
        let written = fs_write(file.node, file.offset, &data[done..])?;
        if written == 0 {
            return Err(ENOSPC);
        }
        file.offset += written as u64;
        file.size = file.size.max(file.offset);
        done += written;
    }
    Ok(())
}

/// The next line of a file descriptor's object, without its newline, for a
/// started program reading from it (`relay.rs`). `None` at end of file.
pub(crate) fn read_line_entry(entry: &Entry, limit: usize) -> Result<Option<Vec<u8>>, i64> {
    let mut object = entry.lock();
    let Object::File(file) = &mut *object else { return Err(EBADF) };
    let mut buffer = alloc::vec![0u8; limit];
    let got = fs_read(file.node, file.offset, &mut buffer)?;
    if got == 0 {
        return Ok(None);
    }
    let (line, consumed) = match buffer[..got].iter().position(|b| *b == b'\n') {
        Some(end) => (&buffer[..end], end + 1),
        None => (&buffer[..got], got),
    };
    file.offset += consumed as u64;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    Ok(Some(line.to_vec()))
}

/// The session's console and filesystem channels.
pub fn session_channels() -> (u32, u32) {
    (CONSOLE.load(Ordering::Relaxed), FILES.load(Ordering::Relaxed))
}

/// The working directory.
pub fn cwd() -> String {
    CWD.lock().clone()
}

/// `path` resolved against the working directory.
pub fn absolute(path: &str) -> Result<String, i64> {
    resolve(AT_FDCWD, path)
}

/// Whether `path` names an existing file (not a directory).
pub fn is_file(path: &str) -> bool {
    fs_stat(path).is_ok_and(|stat| stat.kind == proto::fs_kind::FILE)
}

// ---------------------------------------------------------------------------
// Passing descriptors to another process
// ---------------------------------------------------------------------------

/// Kinds of description `export_entry` writes.
mod passed {
    pub const NULL: u8 = 0;
    pub const RANDOM: u8 = 1;
    pub const TERMINAL: u8 = 2;
    pub const PIPE_READ: u8 = 3;
    pub const PIPE_WRITE: u8 = 4;
    pub const UNIX: u8 = 5;
    pub const PTY_MASTER: u8 = 6;
    pub const PTY_SLAVE: u8 = 7;
    pub const FILE: u8 = 8;
}

/// What a descriptor becomes for another process (`SCM_RIGHTS`): a
/// description, and the handle, if any, that carries it. Channels go as
/// duplicates of this process's handle, so both sides hold the object, as
/// they would on Linux; a file goes as its path and offset, opened again
/// there.
pub(crate) fn export_entry(entry: &Entry) -> Result<(Vec<u8>, Option<libnode::Handle>), i64> {
    let duplicate = |raw: u32| {
        let handle = core::mem::ManuallyDrop::new(libnode::Handle::from_raw(libnode::HandleValue(raw)));
        handle.duplicate(nodeos_abi::Rights(u32::MAX)).ok()
    };
    let object = entry.lock();
    let (description, handle) = match &*object {
        Object::Null => (alloc::vec![passed::NULL], None),
        Object::Random => (alloc::vec![passed::RANDOM], None),
        Object::Tty(kind) => (alloc::vec![passed::TERMINAL, *kind as u8], duplicate(CONSOLE.load(Ordering::Relaxed))),
        Object::Term(term) => (alloc::vec![passed::TERMINAL, term.kind as u8], duplicate(term.handle)),
        Object::Pipe(end) => {
            let kind = if end.write { passed::PIPE_WRITE } else { passed::PIPE_READ };
            (alloc::vec![kind], end.pipe.lock().duplicate(end.write))
        }
        Object::Unix(end) => match &end.stream {
            Some(stream) => (alloc::vec![passed::UNIX], stream.duplicate()),
            None => return Err(EINVAL),
        },
        Object::Pty(pty) => {
            let end = pty.lock();
            let mut description = alloc::vec![if end.master { passed::PTY_MASTER } else { passed::PTY_SLAVE }];
            description.extend_from_slice(&end.number.to_le_bytes());
            (description, end.duplicate())
        }
        Object::File(file) => {
            let mut description = alloc::vec![passed::FILE];
            description.extend_from_slice(&file.flags.to_le_bytes());
            description.extend_from_slice(&file.offset.to_le_bytes());
            description.extend_from_slice(file.path.as_bytes());
            (description, None)
        }
        _ => return Err(EINVAL),
    };
    Ok((description, handle))
}

/// A descriptor another process passed: the object `export_entry`
/// described, around the handle that came with it.
pub(crate) fn import_entry(description: &[u8], handle: Option<libnode::Handle>) -> Option<Entry> {
    let raw = handle.map(|handle| handle.into_raw().0);
    let kind = *description.first()?;
    let object = match (kind, raw) {
        (passed::NULL, _) => Object::Null,
        (passed::RANDOM, _) => Object::Random,
        (passed::TERMINAL, Some(handle)) => {
            let kind = match description.get(1) {
                Some(0) => Tty::Input,
                Some(2) => Tty::Error,
                _ => Tty::Output,
            };
            Object::Term(Term { handle, kind, raw: false, pending: (Vec::new(), 0), streams: 0 })
        }
        (passed::PIPE_READ, Some(handle)) => Object::Pipe(PipeEnd {
            pipe: Arc::new(SpinLock::new(Pipe::from_handles(handle, 0))),
            write: false,
            nonblock: false,
        }),
        (passed::PIPE_WRITE, Some(handle)) => Object::Pipe(PipeEnd {
            pipe: Arc::new(SpinLock::new(Pipe::from_handles(0, handle))),
            write: true,
            nonblock: false,
        }),
        (passed::UNIX, Some(handle)) => Object::Unix(crate::unix::from_stream(crate::stream::Stream::from_handle(handle))),
        (passed::PTY_MASTER | passed::PTY_SLAVE, Some(handle)) => {
            let number = u32::from_le_bytes(description.get(1..5)?.try_into().ok()?);
            Object::Pty(crate::pty::PtyEnd::adopt(kind == passed::PTY_MASTER, handle, number))
        }
        (passed::FILE, _) => {
            let flags = i32::from_le_bytes(description.get(1..5)?.try_into().ok()?);
            let offset = u64::from_le_bytes(description.get(5..13)?.try_into().ok()?);
            let path = String::from(core::str::from_utf8(description.get(13..)?).ok()?);
            let node = fs_open(&path).ok()?;
            Object::File(File { node: node.node, path, offset, size: node.size, flags })
        }
        (_, raw) => {
            if let Some(raw) = raw {
                // SAFETY: scalar argument; a handle nobody else will use.
                unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, raw as u64) };
            }
            return None;
        }
    };
    Some(Arc::new(SpinLock::new(object)))
}

/// A request to the filesystem service that carries a handle
/// (`FS_BIND`, `FS_CONNECT`).
pub(crate) fn files_call_with_handle(kind: u32, payload: &[u8], handle: libnode::Handle) -> Result<(), libnode::Error> {
    let files = files();
    if files == 0 {
        return Err(libnode::Error::BadHandle);
    }
    let channel = core::mem::ManuallyDrop::new(libnode::Channel::from_handle(libnode::Handle::from_raw(libnode::HandleValue(files))));
    let reply = channel.call_with(libnode::Message::new(kind).with_payload(payload).with_handle(handle), 64, 0)?;
    if reply.flags.contains(MessageFlags::ERROR) {
        return Err(proto::decode_error(&reply.payload).unwrap_or(libnode::Error::BadState));
    }
    Ok(())
}

/// `execve` from a forked process: the program now running in its place
/// has descriptors 0 to 2 through its console, which this process serves
/// (`relay.rs`), and no others. Everything else this process held is the
/// old image's, and goes -- as close-on-exec descriptors do, and as the
/// rest might as well, since the new image cannot reach them.
pub fn close_all() {
    let table = core::mem::take(&mut *TABLE.lock());
    drop(table);
}

/// `select` and `pselect6`, through `poll`: the descriptor sets become
/// pollfds, and what `poll` reports becomes the sets again.
///
/// # Safety
/// The Linux contract: each non-null set has room for `nfds` bits.
pub unsafe fn select(nfds: i32, readfds: *mut u64, writefds: *mut u64, exceptfds: *mut u64, timeout_ms: i32) -> i64 {
    const POLLOUT: i16 = 0x4;
    const POLLERR: i16 = 0x8;
    const POLLHUP: i16 = 0x10;
    const POLLNVAL: i16 = 0x20;
    let nfds = nfds.clamp(0, 1024) as usize;
    let words = nfds.div_ceil(64);
    // SAFETY: the caller's contract.
    let test = |set: *mut u64, fd: usize| !set.is_null() && unsafe { set.add(fd / 64).read_unaligned() } & (1 << (fd % 64)) != 0;
    let mut fds = Vec::new();
    for fd in 0..nfds {
        let (read, write) = (test(readfds, fd), test(writefds, fd));
        if read || write {
            let events = if read { POLLIN } else { 0 } | if write { POLLOUT } else { 0 };
            fds.push(PollFd { fd: fd as i32, events, revents: 0 });
        }
    }
    // SAFETY: `fds` is a live array.
    let ready = unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout_ms) };
    if ready < 0 {
        return ready;
    }
    for set in [readfds, writefds, exceptfds] {
        if !set.is_null() {
            for word in 0..words {
                // SAFETY: the caller's contract.
                unsafe { set.add(word).write_unaligned(0) };
            }
        }
    }
    let mut count = 0;
    for item in &fds {
        if item.revents & POLLNVAL != 0 {
            return -EBADF;
        }
        let fd = item.fd as usize;
        let mut mark = |set: *mut u64| {
            // SAFETY: the caller's contract.
            unsafe {
                let at = set.add(fd / 64);
                at.write_unaligned(at.read_unaligned() | 1 << (fd % 64));
            }
            count += 1;
        };
        if item.events & POLLIN != 0 && item.revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            mark(readfds);
        }
        if item.events & POLLOUT != 0 && item.revents & (POLLOUT | POLLERR) != 0 {
            mark(writefds);
        }
    }
    count
}

/// The first `len` bytes of a file, by NodeOS path.
pub(crate) fn read_head(path: &str, len: usize) -> Option<Vec<u8>> {
    let node = fs_open(path).ok()?;
    let mut out = alloc::vec![0u8; len.min(node.size as usize)];
    let got = fs_read(node.node, 0, &mut out).unwrap_or(0);
    fs_close(node.node);
    out.truncate(got);
    Some(out)
}

/// `fchdir`: into the directory a descriptor has open.
pub fn fchdir(fd: i32) -> i64 {
    let entry = match get(fd) {
        Ok(entry) => entry,
        Err(errno) => return -errno,
    };
    let path = match &*entry.lock() {
        Object::Dir(dir) => dir.path.clone(),
        _ => return -ENOTDIR,
    };
    *CWD.lock() = path;
    0
}
