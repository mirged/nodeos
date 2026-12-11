//! Unix-domain stream sockets between processes.
//!
//! A connected socket is one end of a kernel channel pair: what one end
//! sends, the other receives, and when every holder of one end has closed
//! it, the other sees `PEER_CLOSED` -- end of file. That makes a
//! `socketpair` survive `fork` the way a pipe does (`pipe.rs`).
//!
//! A socket with a name has the filesystem service as its meeting point:
//! `bind` hands the service one end of a new channel pair (`FS_BIND`) and
//! keeps the other as the listener; `connect` makes a pair, keeps one end
//! and asks the service to pass the other to the listener
//! (`FS_CONNECT`); `accept` takes those ends off the listener's channel.
//!
//! ```text
//!   server: bind(path) --FS_BIND [L']--> fs            (fs keeps L')
//!   client: connect(path) --FS_CONNECT [B]--> fs --FS_SOCKET_CONNECTION [B]--> L
//!   server: accept() <-- B;  client keeps A;  A <====channel====> B
//! ```
//!
//! Descriptors passed with `SCM_RIGHTS` travel as handles beside the bytes
//! (`fs::export_entry` and `fs::import_entry` say what each kind becomes).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use libnode::abi::message::MessageFlags;
use libnode::abi::{proto, Signals};
use libnode::{Channel, Error, Handle, HandleValue, Message};

use crate::errno::*;
use crate::fs::Entry;

/// Bytes, with descriptors. Payload: the descriptors' descriptions
/// (`fs::export_entry`), then the bytes; the first u32 is the length of
/// the descriptions.
const UNIX_DATA: u32 = 0x7101;
/// `shutdown(SHUT_WR)`: no more bytes are coming.
const UNIX_EOF: u32 = 0x7102;
/// The largest message: the kernel's payload limit, less room for the
/// descriptions.
const CHUNK: usize = 60 * 1024;
const MAX_FDS: usize = 16;
const ECONNREFUSED: i64 = 111;
const EADDRINUSE: i64 = 98;

/// Bytes that arrived together, and the descriptors that came with them.
struct Chunk {
    data: Vec<u8>,
    at: usize,
    fds: Vec<Entry>,
}

/// A connected socket's end.
pub struct Stream {
    handle: u32,
    chunks: VecDeque<Chunk>,
    /// False once the other end has shut down or gone, and everything it
    /// sent is here.
    peer_open: bool,
    /// The path connected to, for `getpeername`.
    pub peer: Option<String>,
}

/// A bound socket's end: connections arrive on its channel.
pub struct Listener {
    handle: u32,
    pub path: String,
}

fn borrow(raw: u32) -> core::mem::ManuallyDrop<Channel> {
    core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(raw))))
}

fn close_handle(raw: u32) {
    if raw != 0 {
        // SAFETY: scalar argument; the handle is this socket's own.
        unsafe { libnode::sys::syscall1(nodeos_abi::Syscall::CapabilityClose, raw as u64) };
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        close_handle(core::mem::take(&mut self.handle));
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        close_handle(core::mem::take(&mut self.handle));
    }
}

impl Stream {
    pub fn from_handle(handle: u32) -> Self {
        Self { handle, chunks: VecDeque::new(), peer_open: true, peer: None }
    }

    /// Two connected ends.
    pub fn pair() -> Result<(Self, Self), i64> {
        let (a, b) = Channel::create().map_err(|_| EMFILE)?;
        Ok((Self::from_handle(a.into_handle().into_raw().0), Self::from_handle(b.into_handle().into_raw().0)))
    }

    /// A duplicate of the channel end, to pass to another process.
    pub fn duplicate(&self) -> Option<Handle> {
        borrow(self.handle).handle().duplicate(nodeos_abi::Rights(u32::MAX)).ok()
    }

    /// Take in whatever has arrived.
    fn fill(&mut self) {
        if self.handle == 0 || !self.peer_open {
            return;
        }
        let channel = borrow(self.handle);
        loop {
            match channel.receive_with(64 * 1024, MAX_FDS, true) {
                Ok(message) if message.kind == UNIX_EOF => {
                    self.peer_open = false;
                    break;
                }
                Ok(message) => {
                    let (data, fds) = decode(message);
                    if !data.is_empty() || !fds.is_empty() {
                        self.chunks.push_back(Chunk { data, at: 0, fds });
                    }
                }
                Err(Error::ShouldWait) => break,
                Err(_) => {
                    self.peer_open = false;
                    break;
                }
            }
        }
    }

    /// Whether a read would not block.
    pub fn readable(&mut self) -> bool {
        self.fill();
        !self.chunks.is_empty() || !self.peer_open
    }

    /// Whether the other end is gone.
    pub fn hung_up(&mut self) -> bool {
        self.fill();
        !self.peer_open
    }

    pub fn read_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.handle), Signals::READABLE.or(Signals::PEER_CLOSED))
    }

    pub fn write_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.handle), Signals::WRITABLE.or(Signals::PEER_CLOSED))
    }

    /// Up to `out.len()` bytes and the descriptors that came with them.
    /// `None`: nothing yet. A chunk carrying descriptors starts a read of
    /// its own, so descriptors arrive with the bytes they were sent with.
    pub fn receive(&mut self, out: &mut [u8]) -> Option<(usize, Vec<Entry>)> {
        self.fill();
        if self.chunks.is_empty() {
            return if self.peer_open { None } else { Some((0, Vec::new())) };
        }
        let mut got = 0;
        let mut fds = Vec::new();
        while got < out.len() {
            let Some(chunk) = self.chunks.front_mut() else { break };
            if got > 0 && !chunk.fds.is_empty() {
                break;
            }
            fds.append(&mut chunk.fds);
            let n = (chunk.data.len() - chunk.at).min(out.len() - got);
            out[got..got + n].copy_from_slice(&chunk.data[chunk.at..chunk.at + n]);
            chunk.at += n;
            got += n;
            if chunk.at == chunk.data.len() {
                self.chunks.pop_front();
            }
        }
        Some((got, fds))
    }

    /// Bytes waiting (`FIONREAD`).
    pub fn pending(&mut self) -> usize {
        self.fill();
        self.chunks.iter().map(|chunk| chunk.data.len() - chunk.at).sum()
    }

    /// Send as much as there is room for. `Ok(0)`: full. `EPIPE`: nobody
    /// is there. Descriptors go with the first message.
    pub fn send(&mut self, data: &[u8], fds: &mut Vec<(Vec<u8>, Option<Handle>)>) -> Result<usize, i64> {
        if self.handle == 0 {
            return Err(EBADF);
        }
        let channel = borrow(self.handle);
        let mut sent = 0;
        loop {
            let take = (data.len() - sent).min(CHUNK);
            let mut descriptions = Vec::new();
            let carried = core::mem::take(fds);
            for (description, handle) in &carried {
                descriptions.extend_from_slice(&(description.len() as u32).to_le_bytes());
                descriptions.extend_from_slice(description);
                descriptions.push(u8::from(handle.is_some()));
            }
            let mut payload = Vec::with_capacity(4 + descriptions.len() + take);
            payload.extend_from_slice(&(carried.len() as u32).to_le_bytes());
            payload.extend_from_slice(&descriptions);
            payload.extend_from_slice(&data[sent..sent + take]);
            let mut message = Message::new(UNIX_DATA).with_payload(&payload);
            message.flags = MessageFlags::NON_BLOCKING;
            message.handles = carried.into_iter().filter_map(|(_, handle)| handle).collect();
            match channel.send(message) {
                Ok(()) => sent += take,
                // Full: the caller waits for room and sends the rest. (A
                // refused message's descriptors are lost with it; the
                // caller only passes them when the channel has room.)
                Err(Error::ShouldRetry) | Err(Error::ShouldWait) => return Ok(sent),
                Err(_) => return if sent == 0 { Err(EPIPE) } else { Ok(sent) },
            }
            if sent >= data.len() {
                return Ok(sent);
            }
        }
    }

    /// `shutdown(SHUT_WR)`.
    pub fn shutdown_write(&mut self) {
        if self.handle != 0 {
            let mut message = Message::new(UNIX_EOF);
            message.flags = MessageFlags::NON_BLOCKING;
            let _ = borrow(self.handle).send(message);
        }
    }
}

/// Split a received message into its bytes and descriptors.
fn decode(message: Message) -> (Vec<u8>, Vec<Entry>) {
    let payload = message.payload;
    let mut handles: VecDeque<Handle> = message.handles.into_iter().collect();
    if payload.len() < 4 {
        return (payload, Vec::new());
    }
    let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
    let mut at = 4;
    let mut fds = Vec::new();
    for _ in 0..count {
        if at + 4 > payload.len() {
            break;
        }
        let len = u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let description = payload.get(at..at + len).unwrap_or(&[]).to_vec();
        at += len;
        let has_handle = payload.get(at).copied().unwrap_or(0) != 0;
        at += 1;
        let handle = if has_handle { handles.pop_front() } else { None };
        if let Some(entry) = crate::fs::import_entry(&description, handle) {
            fds.push(entry);
        }
    }
    (payload.get(at..).unwrap_or(&[]).to_vec(), fds)
}

/// `connect(path)`.
pub fn connect(path: &str) -> Result<Stream, i64> {
    let (mine, theirs) = Channel::create().map_err(|_| EMFILE)?;
    match crate::fs::files_call_with_handle(proto::FS_CONNECT, path.as_bytes(), theirs.into_handle()) {
        Ok(()) => {
            let mut stream = Stream::from_handle(mine.into_handle().into_raw().0);
            stream.peer = Some(String::from(path));
            Ok(stream)
        }
        Err(Error::NotFound) => Err(ENOENT),
        Err(Error::ShouldRetry) | Err(Error::ShouldWait) => Err(EAGAIN),
        Err(_) => Err(ECONNREFUSED),
    }
}

/// `bind(path)`: from here on, connections to `path` queue for `accept`.
pub fn bind(path: &str) -> Result<Listener, i64> {
    let (mine, theirs) = Channel::create().map_err(|_| EMFILE)?;
    match crate::fs::files_call_with_handle(proto::FS_BIND, path.as_bytes(), theirs.into_handle()) {
        Ok(()) => Ok(Listener { handle: mine.into_handle().into_raw().0, path: String::from(path) }),
        Err(Error::AlreadyExists) => Err(EADDRINUSE),
        Err(Error::NotFound) => Err(ENOENT),
        Err(error) => Err(from_error(error)),
    }
}

impl Listener {
    /// A connection, if one is waiting.
    pub fn accept(&self) -> Result<Option<Stream>, i64> {
        loop {
            match borrow(self.handle).receive_with(64, 1, true) {
                Ok(mut message) if message.kind == proto::FS_SOCKET_CONNECTION && !message.handles.is_empty() => {
                    let handle = message.handles.remove(0);
                    return Ok(Some(Stream::from_handle(handle.into_raw().0)));
                }
                Ok(_) => continue,
                Err(Error::ShouldWait) => return Ok(None),
                Err(_) => return Err(EINVAL),
            }
        }
    }

    /// Whether a connection is waiting.
    pub fn readable(&self) -> bool {
        let wanted = Signals::READABLE;
        borrow(self.handle).handle().wait(wanted, 1).is_ok_and(|seen| seen.contains(wanted))
    }

    pub fn read_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.handle), Signals::READABLE)
    }
}
