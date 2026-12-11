//! Unix-domain stream sockets and `memfd`s.
//!
//! A Unix socket is one of two things. Connected to the Wayland path, it
//! talks to liblx's own compositor (`wl.rs`), inside this process: a pair
//! of byte queues, each with a queue of passed descriptors beside it
//! (`SCM_RIGHTS`). Anything else -- a `socketpair`, a `bind`, a `connect`
//! to another path -- is a kernel channel, which reaches other processes
//! (`stream.rs`).
//!
//! A `memfd` is a memory object: `mmap` maps it shared, so two mappings --
//! a Wayland client's and the compositor's -- see the same pages.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;

use libnode::sync::SpinLock;
use nodeos_abi::types::{MapFlags, MapWindow};
use nodeos_abi::Syscall;

use crate::errno::*;
use crate::fs::Entry;

/// Where liblx's compositor listens: `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`
/// with the defaults the `linux` loader puts in the environment.
pub const WAYLAND_PATH: &[u8] = b"/run/nodeos/wayland-0";

/// One direction of a connection: bytes, and descriptors passed with them.
#[derive(Default)]
pub struct Queue {
    pub data: VecDeque<u8>,
    pub fds: VecDeque<Entry>,
}

/// Both directions; `queues[i]` is what end `i` reads.
pub struct Channel {
    pub queues: [Queue; 2],
    pub open: [bool; 2],
    /// End 1 is liblx's compositor, not a descriptor.
    pub compositor: bool,
}

pub struct UnixEnd {
    /// Connected to the compositor.
    pub channel: Option<Arc<SpinLock<Channel>>>,
    pub side: usize,
    pub nonblock: bool,
    /// Connected to another socket, through the kernel.
    pub stream: Option<crate::stream::Stream>,
    /// Bound to a path: connections arrive here.
    pub listener: Option<crate::stream::Listener>,
}

impl Drop for UnixEnd {
    fn drop(&mut self) {
        if let Some(channel) = &self.channel {
            let compositor = {
                let mut channel = channel.lock();
                channel.open[self.side] = false;
                channel.compositor
            };
            if compositor {
                crate::wl::disconnect();
            }
        }
    }
}

/// A fresh, unconnected socket.
pub fn socket(nonblock: bool) -> UnixEnd {
    UnixEnd { channel: None, side: 0, nonblock, stream: None, listener: None }
}

/// A connected end made from a stream.
pub fn from_stream(stream: crate::stream::Stream) -> UnixEnd {
    UnixEnd { channel: None, side: 0, nonblock: false, stream: Some(stream), listener: None }
}

/// Two connected ends.
pub fn pair() -> Result<(UnixEnd, UnixEnd), i64> {
    let (a, b) = crate::stream::Stream::pair()?;
    Ok((from_stream(a), from_stream(b)))
}

/// `connect(path)`: the compositor's path, or a socket bound to `path`
/// (`resolved` is the filesystem's name for it).
pub fn connect(end: &mut UnixEnd, path: &[u8], resolved: &str) -> i64 {
    if end.channel.is_some() || end.stream.is_some() {
        return -EISCONN;
    }
    if path != WAYLAND_PATH {
        return match crate::stream::connect(resolved) {
            Ok(stream) => {
                end.stream = Some(stream);
                0
            }
            Err(errno) => -errno,
        };
    }
    let channel = Arc::new(SpinLock::new(Channel {
        queues: [Queue::default(), Queue::default()],
        open: [true, true],
        compositor: true,
    }));
    if !crate::wl::connect(channel.clone()) {
        return -ECONNREFUSED;
    }
    end.channel = Some(channel);
    end.side = 0;
    0
}

/// Send bytes (and descriptors) to the other end. The compositor answers
/// at once.
pub fn send(end: &UnixEnd, data: &[u8], fds: Vec<Entry>) -> i64 {
    let Some(channel) = &end.channel else { return -ENOTCONN };
    let compositor = {
        let mut channel = channel.lock();
        let other = 1 - end.side;
        if !channel.open[other] {
            return -EPIPE;
        }
        channel.queues[other].data.extend(data.iter().copied());
        channel.queues[other].fds.extend(fds);
        channel.compositor
    };
    if compositor {
        crate::wl::dispatch();
    }
    data.len() as i64
}

/// The compositor's input arrives from the display broker, not from a
/// write: collect it whenever the client looks at its socket.
fn pump(end: &UnixEnd) {
    if end.channel.as_ref().is_some_and(|channel| channel.lock().compositor) {
        crate::wl::pump();
    }
}

/// Receive up to `out.len()` bytes and every descriptor queued so far.
/// `Ok(None)` means nothing is there yet.
pub fn receive(end: &mut UnixEnd, out: &mut [u8]) -> Result<Option<(usize, Vec<Entry>)>, i64> {
    if let Some(stream) = &mut end.stream {
        return Ok(stream.receive(out));
    }
    pump(end);
    let Some(channel) = &end.channel else { return Err(ENOTCONN) };
    let mut channel = channel.lock();
    let side = end.side;
    if channel.queues[side].data.is_empty() {
        return if channel.open[1 - side] { Ok(None) } else { Ok(Some((0, Vec::new()))) };
    }
    let n = channel.queues[side].data.len().min(out.len());
    for (slot, byte) in out.iter_mut().zip(channel.queues[side].data.drain(..n)) {
        *slot = byte;
    }
    let fds = channel.queues[side].fds.drain(..).collect();
    Ok(Some((n, fds)))
}

/// Whether a read would not block.
pub fn readable(end: &mut UnixEnd) -> bool {
    if let Some(stream) = &mut end.stream {
        return stream.readable();
    }
    if let Some(listener) = &end.listener {
        return listener.readable();
    }
    pump(end);
    match &end.channel {
        None => false,
        Some(channel) => {
            let channel = channel.lock();
            !channel.queues[end.side].data.is_empty() || !channel.open[1 - end.side]
        }
    }
}

// ---------------------------------------------------------------------------
// memfd
// ---------------------------------------------------------------------------

/// The most a memfd can grow to. Pages are committed when touched, so the
/// reservation costs nothing until used.
const MEMFD_CAPACITY: u64 = 256 << 20;

pub struct Memfd {
    /// The memory object, kept for every later `mmap`.
    pub vmo: u64,
    pub size: u64,
    pub offset: u64,
}

impl Drop for Memfd {
    fn drop(&mut self) {
        // SAFETY: scalar argument; mappings keep the object alive.
        unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, self.vmo) };
    }
}

pub fn memfd_create() -> Result<Memfd, i64> {
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall2(Syscall::MemoryAllocate, MEMFD_CAPACITY, 0) };
    match libnode::sys::status(raw) {
        Ok(vmo) => Ok(Memfd { vmo: vmo as u64, size: 0, offset: 0 }),
        Err(error) => Err(from_error(error)),
    }
}

/// `ftruncate`/`fallocate`: within the reservation.
pub fn resize(memfd: &mut Memfd, size: u64) -> i64 {
    if size > MEMFD_CAPACITY {
        return -ENOMEM;
    }
    memfd.size = size;
    0
}

/// `mmap` of a memfd: shared, so every mapping sees the same pages.
pub fn map(memfd: &Memfd, len: u64, offset: u64, writable: bool) -> i64 {
    let len = len.div_ceil(4096) * 4096;
    if offset + len > MEMFD_CAPACITY {
        return -ENXIO;
    }
    let flags = if writable { MapFlags::READ.or(MapFlags::WRITE) } else { MapFlags::READ };
    let encoded = flags.0 as u64 | ((MapWindow::Heap as u64) << 16);
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall6(Syscall::MemoryMap, 0, memfd.vmo, offset, len, encoded, 0) };
    match libnode::sys::status(raw) {
        Ok(base) => base,
        Err(error) => -from_error(error),
    }
}

/// `read`/`write` of a memfd, through the object.
pub fn transfer(memfd: &mut Memfd, buf: *mut u8, len: usize, write: bool) -> i64 {
    let len = if write {
        len.min((MEMFD_CAPACITY - memfd.offset) as usize)
    } else {
        len.min(memfd.size.saturating_sub(memfd.offset) as usize)
    };
    if len == 0 {
        return 0;
    }
    // SAFETY: `buf` has `len` bytes by the caller's contract.
    let raw = unsafe {
        libnode::sys::syscall6(Syscall::MemoryTransfer, memfd.vmo, memfd.offset, buf as u64, len as u64, write as u64, 0)
    };
    match libnode::sys::status(raw) {
        Ok(_) => {
            memfd.offset += len as u64;
            if write {
                memfd.size = memfd.size.max(memfd.offset);
            }
            len as i64
        }
        Err(error) => -from_error(error),
    }
}
