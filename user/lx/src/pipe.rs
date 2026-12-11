//! Pipes, between processes: each one is a kernel channel pair.
//!
//! The write end sends the bytes as messages; the read end receives them
//! into [`Pipe::data`] and reads from there. Because the ends are channel
//! handles, a pipe survives `fork` (the child's handle table holds the same
//! handles at the same values, `fork.rs`), and end of file is the kernel's
//! `PEER_CLOSED`: it arrives once every write end, in every process, has
//! closed.
//!
//! ```text
//!   writer:  write(fd) --> send(W) ====kernel channel====> R: receive --> data --> read(fd)
//! ```
//!
//! Each process has its own `Pipe` (a forked child has a copy), and the
//! state in it is that process's view: its handles, the bytes it has
//! received and not yet read.
//!
//! A started program writing into a pipe through its console (`relay.rs`)
//! is served inside this process, which may be the pipe's reader too, so
//! the relay never blocks on a full pipe: what does not fit waits in
//! [`Pipe::backlog`] and goes at the next chance.

use alloc::collections::VecDeque;

use libnode::abi::message::MessageFlags;
use libnode::abi::Signals;
use libnode::{Channel, Error, Handle, HandleValue, Message};

use crate::errno::*;

/// The largest message a pipe sends: the kernel's payload limit.
const CHUNK: usize = 64 * 1024;
/// Message kind of a pipe's data.
const PIPE_DATA: u32 = 0x7001;

pub(crate) struct Pipe {
    /// Received and not yet read.
    pub(crate) data: VecDeque<u8>,
    /// False once every write end is closed and everything sent has arrived.
    pub(crate) writer_open: bool,
    /// False once a send found the read side gone.
    pub(crate) reader_open: bool,
    /// This process's read end, or 0 once it is closed here.
    read: u32,
    /// This process's write end, or 0 once it is closed here.
    write: u32,
    /// Bytes a relay accepted that the channel had no room for yet.
    backlog: VecDeque<u8>,
}

/// A borrowed view of a channel handle this process keeps.
fn borrow(raw: u32) -> core::mem::ManuallyDrop<Channel> {
    core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(raw))))
}

fn close_handle(raw: u32) {
    if raw != 0 {
        // SAFETY: scalar argument; the handle is this pipe's own.
        unsafe { libnode::sys::syscall1(nodeos_abi::Syscall::CapabilityClose, raw as u64) };
    }
}

impl Pipe {
    /// A new pipe, both ends open in this process.
    pub(crate) fn create() -> Result<Self, i64> {
        let (read, write) = Channel::create().map_err(|_| EMFILE)?;
        Ok(Self {
            data: VecDeque::new(),
            writer_open: true,
            reader_open: true,
            read: read.into_handle().into_raw().0,
            write: write.into_handle().into_raw().0,
            backlog: VecDeque::new(),
        })
    }

    /// One end of a pipe another process passed (`SCM_RIGHTS`): `read` or
    /// `write` is 0 for the end not held here.
    pub(crate) fn from_handles(read: u32, write: u32) -> Self {
        Self { data: VecDeque::new(), writer_open: true, reader_open: true, read, write, backlog: VecDeque::new() }
    }

    /// A duplicate of this process's read or write end, to pass on.
    pub(crate) fn duplicate(&self, write: bool) -> Option<Handle> {
        let raw = if write { self.write } else { self.read };
        if raw == 0 {
            return None;
        }
        borrow(raw).handle().duplicate(nodeos_abi::Rights(u32::MAX)).ok()
    }

    /// Move whatever has arrived into [`Self::data`], noting the end of
    /// input when the writers are all gone and nothing is left.
    pub(crate) fn fill(&mut self) {
        if self.read == 0 {
            return;
        }
        let channel = borrow(self.read);
        loop {
            match channel.receive_with(CHUNK, 0, true) {
                Ok(message) => self.data.extend(message.payload),
                Err(Error::ShouldWait) => break,
                Err(_) => {
                    self.writer_open = false;
                    break;
                }
            }
        }
    }

    /// Send as much of `data` as fits now. `Ok(n)` is how much went (0 when
    /// the pipe is full); `EPIPE` when nobody can read it any more.
    pub(crate) fn try_send(&mut self, data: &[u8]) -> Result<usize, i64> {
        if self.write == 0 {
            return Err(EBADF);
        }
        self.flush_backlog();
        if !self.backlog.is_empty() {
            return Ok(0);
        }
        self.send_now(data)
    }

    fn send_now(&mut self, data: &[u8]) -> Result<usize, i64> {
        let channel = borrow(self.write);
        let mut sent = 0;
        for chunk in data.chunks(CHUNK) {
            let mut message = Message::new(PIPE_DATA).with_payload(chunk);
            message.flags = MessageFlags::NON_BLOCKING;
            match channel.send(message) {
                Ok(()) => sent += chunk.len(),
                Err(Error::ShouldRetry) | Err(Error::ShouldWait) => break,
                Err(_) => {
                    self.reader_open = false;
                    if sent == 0 {
                        return Err(EPIPE);
                    }
                    break;
                }
            }
        }
        Ok(sent)
    }

    /// For a relay: take all of `data`, sending what fits and keeping the
    /// rest for later. `EPIPE` when nobody can read it.
    pub(crate) fn send_or_queue(&mut self, data: &[u8]) -> Result<(), i64> {
        self.flush_backlog();
        if self.backlog.is_empty() {
            let sent = self.send_now(data)?;
            self.backlog.extend(&data[sent..]);
        } else if !self.reader_open {
            return Err(EPIPE);
        } else {
            self.backlog.extend(data);
        }
        Ok(())
    }

    /// Send what a relay could not, as far as there is room.
    pub(crate) fn flush_backlog(&mut self) {
        while !self.backlog.is_empty() && self.write != 0 {
            let (front, _) = self.backlog.as_slices();
            let take = front.len().min(CHUNK);
            let chunk: alloc::vec::Vec<u8> = front[..take].to_vec();
            match self.send_now(&chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    self.backlog.drain(..n);
                }
            }
        }
    }

    /// Whether a read would not block: data, or the end of input.
    pub(crate) fn readable(&mut self) -> bool {
        self.fill();
        !self.data.is_empty() || !self.writer_open
    }

    /// What to wait on for the read end to become readable.
    pub(crate) fn read_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.read), Signals::READABLE.or(Signals::PEER_CLOSED))
    }

    /// What to wait on for the write end to take more.
    pub(crate) fn write_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.write), Signals::WRITABLE.or(Signals::PEER_CLOSED))
    }

    /// This process is done with its read end.
    pub(crate) fn close_read(&mut self) {
        close_handle(core::mem::take(&mut self.read));
        self.reader_open = false;
    }

    /// This process is done with its write end. Whatever a relay still held
    /// for it goes first, as far as the reader takes it.
    pub(crate) fn close_write(&mut self) {
        self.flush_backlog();
        close_handle(core::mem::take(&mut self.write));
    }
}
