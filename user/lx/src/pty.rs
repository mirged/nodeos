//! Pseudo-terminals: `/dev/ptmx`, `/dev/pts/N`, and the line discipline.
//!
//! A pty is a kernel channel pair. The master end is the terminal emulator's
//! (tmux's) side: what it writes is the keyboard, what it reads is the
//! screen. The slave end is the program's terminal. Because the ends are
//! channel handles, a pty crosses `fork` like a pipe does (`pipe.rs`), and
//! when every holder of one end has closed it, the other end sees the
//! kernel's `PEER_CLOSED`: a master reading after its programs have all gone
//! gets `EIO`, as on Linux.
//!
//! ```text
//!   master write --PTY_DATA--> slave: input  --(line discipline)--> read
//!   master read  <--PTY_DATA-- slave: write  <--(ONLCR)------------ write
//!   master TIOCSWINSZ --PTY_WINSZ--> slave: the size TIOCGWINSZ reports
//! ```
//!
//! The line discipline runs on the slave side, in whichever process reads
//! the slave, at the time it reads: canonical mode collects a line, with
//! erase and echo; raw mode hands the bytes over as they came. A program
//! started with `execve` reads its terminal through its console channel,
//! which this process serves (`relay.rs`): a `CONSOLE_READ_LINE` is a
//! canonical read, a `CONSOLE_READ_KEY` a raw one -- the program's own
//! `tcsetattr` decides which it sends.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use libnode::abi::message::MessageFlags;
use libnode::abi::Signals;
use libnode::sync::SpinLock;
use libnode::{Channel, Error, Handle, HandleValue, Message};

use crate::errno::*;

/// Bytes, either way.
const PTY_DATA: u32 = 0x7201;
/// The master set the window size: four u16s, as `struct winsize`.
const PTY_WINSZ: u32 = 0x7202;
const CHUNK: usize = 16 * 1024;

// termios bits this discipline acts on.
const ICRNL: u32 = 0o400;
const OPOST: u32 = 0o1;
const ONLCR: u32 = 0o4;
const ICANON: u32 = 0o2;
const ECHO: u32 = 0o10;
const ECHOE: u32 = 0o20;
const ISIG: u32 = 0o1;
const VINTR: usize = 0;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;

/// The kernel's `struct termios`: four flag words, the line discipline and
/// nineteen control characters.
#[derive(Clone, Copy)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub cc: [u8; 19],
}

impl Termios {
    /// What a new terminal starts with on Linux.
    pub const fn sane() -> Self {
        Self {
            iflag: 0o2400,  // ICRNL | IXON
            oflag: 0o5,     // OPOST | ONLCR
            cflag: 0o277,   // B38400 | CS8 | CREAD
            lflag: 0o105073, // ISIG ICANON ECHO ECHOE ECHOK IEXTEN ECHOCTL ECHOKE
            cc: [3, 0x1c, 0x7f, 0x15, 4, 0, 1, 0, 0x11, 0x13, 0x1a, 0, 0x12, 0x0f, 0x17, 0x16, 0, 0, 0],
        }
    }

    /// Write as the 36-byte kernel struct.
    ///
    /// # Safety
    /// `out` must have 36 writable bytes.
    pub unsafe fn store(&self, out: *mut u8) {
        // SAFETY: the caller's contract.
        unsafe {
            core::ptr::write_bytes(out, 0, 36);
            let words = out as *mut u32;
            words.write_unaligned(self.iflag);
            words.add(1).write_unaligned(self.oflag);
            words.add(2).write_unaligned(self.cflag);
            words.add(3).write_unaligned(self.lflag);
            core::ptr::copy_nonoverlapping(self.cc.as_ptr(), out.add(17), 19);
        }
    }

    /// Read the 36-byte kernel struct.
    ///
    /// # Safety
    /// `from` must have 36 readable bytes.
    pub unsafe fn load(from: *const u8) -> Self {
        // SAFETY: the caller's contract.
        unsafe {
            let words = from as *const u32;
            let mut cc = [0u8; 19];
            core::ptr::copy_nonoverlapping(from.add(17), cc.as_mut_ptr(), 19);
            Self {
                iflag: words.read_unaligned(),
                oflag: words.add(1).read_unaligned(),
                cflag: words.add(2).read_unaligned(),
                lflag: words.add(3).read_unaligned(),
                cc,
            }
        }
    }
}

/// One end of a pty, in this process.
pub struct PtyEnd {
    pub master: bool,
    /// The channel end, or 0 once closed here.
    handle: u32,
    /// What has arrived and is not yet read. On the slave, raw input the
    /// line discipline has not yet looked at.
    input: VecDeque<u8>,
    /// Slave, canonical mode: the line being edited.
    line: Vec<u8>,
    /// Slave: input the discipline has finished with, ready for `read`.
    ready: VecDeque<u8>,
    /// False once the other end is gone and everything it sent is here.
    peer_open: bool,
    pub number: u32,
    pub termios: Termios,
    /// rows, cols, xpixel, ypixel.
    pub winsize: [u16; 4],
    /// Master: the slave end, until something opens it.
    unclaimed: u32,
    pub nonblock: bool,
    /// Slave: a window size change not yet reported as `SIGWINCH`.
    pub resized: bool,
    /// Slave: the 0 bytes in `ready` that stand for an end of file (`VEOF`
    /// on an empty line), each a read of 0.
    eof_marks: usize,
}

pub type Shared = Arc<SpinLock<PtyEnd>>;

/// Ptys this process made or opened, by number, for `/dev/pts/N`.
struct Known {
    number: u32,
    master: Weak<SpinLock<PtyEnd>>,
    slave: Weak<SpinLock<PtyEnd>>,
}

static KNOWN: SpinLock<Vec<Known>> = SpinLock::new(Vec::new());
static NEXT: SpinLock<u32> = SpinLock::new(0);

fn borrow(raw: u32) -> core::mem::ManuallyDrop<Channel> {
    core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(raw))))
}

fn close_handle(raw: u32) {
    if raw != 0 {
        // SAFETY: scalar argument; the handle is this end's own.
        unsafe { libnode::sys::syscall1(nodeos_abi::Syscall::CapabilityClose, raw as u64) };
    }
}

impl Drop for PtyEnd {
    fn drop(&mut self) {
        close_handle(core::mem::take(&mut self.handle));
        close_handle(core::mem::take(&mut self.unclaimed));
    }
}

impl PtyEnd {
    fn new(master: bool, handle: u32, number: u32) -> Self {
        Self {
            master,
            handle,
            input: VecDeque::new(),
            line: Vec::new(),
            ready: VecDeque::new(),
            peer_open: true,
            number,
            termios: Termios::sane(),
            winsize: [24, 80, 0, 0],
            unclaimed: 0,
            nonblock: false,
            resized: false,
            eof_marks: 0,
        }
    }

    /// An end received from another process (`SCM_RIGHTS`).
    pub fn adopt(master: bool, handle: u32, number: u32) -> Shared {
        Arc::new(SpinLock::new(Self::new(master, handle, number)))
    }

    /// A duplicate of the channel end, to pass to another process.
    pub fn duplicate(&self) -> Option<Handle> {
        if self.handle == 0 {
            return None;
        }
        borrow(self.handle).handle().duplicate(nodeos_abi::Rights(u32::MAX)).ok()
    }

    /// Take in whatever the other end has sent.
    pub fn fill(&mut self) {
        if self.handle == 0 {
            return;
        }
        let channel = borrow(self.handle);
        loop {
            match channel.receive_with(CHUNK, 0, true) {
                Ok(message) if message.kind == PTY_WINSZ && message.payload.len() >= 8 => {
                    for (i, pair) in message.payload.chunks(2).take(4).enumerate() {
                        self.winsize[i] = u16::from_le_bytes([pair[0], pair[1]]);
                    }
                    self.resized = true;
                }
                Ok(message) => self.input.extend(message.payload),
                Err(Error::ShouldWait) => break,
                Err(_) => {
                    self.peer_open = false;
                    break;
                }
            }
        }
    }

    /// What to wait on for something to arrive.
    pub fn read_wait(&self) -> (HandleValue, Signals) {
        (HandleValue(self.handle), Signals::READABLE.or(Signals::PEER_CLOSED))
    }

    /// Send bytes to the other end, as far as there is room. `Ok(0)` when
    /// it is full; `EIO` when nobody is there.
    fn send(&mut self, data: &[u8]) -> Result<usize, i64> {
        if self.handle == 0 {
            return Err(EBADF);
        }
        let channel = borrow(self.handle);
        let mut sent = 0;
        for chunk in data.chunks(CHUNK) {
            let mut message = Message::new(PTY_DATA).with_payload(chunk);
            message.flags = MessageFlags::NON_BLOCKING;
            match channel.send(message) {
                Ok(()) => sent += chunk.len(),
                Err(Error::ShouldRetry) | Err(Error::ShouldWait) => break,
                Err(_) => {
                    self.peer_open = false;
                    return if sent == 0 { Err(EIO) } else { Ok(sent) };
                }
            }
        }
        Ok(sent)
    }

    /// The slave's output processing: `ONLCR` turns a newline into CR LF.
    fn cook_output(&self, data: &[u8]) -> Vec<u8> {
        if self.master || self.termios.oflag & (OPOST | ONLCR) != OPOST | ONLCR {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len() + 16);
        for &byte in data {
            if byte == b'\n' {
                out.push(b'\r');
            }
            out.push(byte);
        }
        out
    }

    /// Echo input back to the master, as the terminal shows it typed.
    fn echo(&mut self, bytes: &[u8]) {
        let mut out = Vec::new();
        for &byte in bytes {
            match byte {
                b'\n' => out.extend_from_slice(b"\r\n"),
                b'\r' | b'\t' => out.push(byte),
                0..=0x1f => out.extend_from_slice(&[b'^', byte + 0x40]),
                _ => out.push(byte),
            }
        }
        let _ = self.send(&out);
    }

    /// Run the slave's line discipline over what has arrived. In canonical
    /// mode (`canonical`) bytes become lines in `ready` when a newline or
    /// end-of-file character ends them; otherwise they go straight there.
    /// Returns a signal the input asked for (`ISIG`), if any.
    fn discipline(&mut self, canonical: bool, echo: bool) -> Option<i32> {
        let mut signal = None;
        while let Some(mut byte) = self.input.pop_front() {
            if byte == b'\r' && self.termios.iflag & ICRNL != 0 {
                byte = b'\n';
            }
            if self.termios.lflag & ISIG != 0 && byte == self.termios.cc[VINTR] && byte != 0 {
                self.line.clear();
                if echo {
                    self.echo(&[byte, b'\n']);
                }
                signal = Some(2); // SIGINT
                continue;
            }
            if !canonical {
                if echo {
                    self.echo(&[byte]);
                }
                self.ready.push_back(byte);
                continue;
            }
            if byte == self.termios.cc[VERASE] || byte == 0x08 {
                if self.line.pop().is_some() && echo {
                    let _ = self.send(if self.termios.lflag & ECHOE != 0 { b"\x08 \x08" } else { b"\x08" });
                }
            } else if byte == self.termios.cc[VKILL] {
                if echo {
                    for _ in 0..self.line.len() {
                        let _ = self.send(b"\x08 \x08");
                    }
                }
                self.line.clear();
            } else if byte == self.termios.cc[VEOF] {
                // End of file: whatever is on the line goes as it is, and an
                // empty line is a read of 0.
                let line = core::mem::take(&mut self.line);
                if line.is_empty() {
                    self.ready.push_back(0);
                    self.eof_marks += 1;
                } else {
                    self.ready.extend(line);
                }
            } else {
                self.line.push(byte);
                if echo {
                    self.echo(&[byte]);
                }
                if byte == b'\n' {
                    let line = core::mem::take(&mut self.line);
                    self.ready.extend(line);
                }
            }
        }
        signal
    }
}

/// `open("/dev/ptmx")`: a new pty. Returns the master.
pub fn open_master() -> Result<Shared, i64> {
    let (master, slave) = Channel::create().map_err(|_| EMFILE)?;
    let number = {
        let mut next = NEXT.lock();
        let number = (crate::pid() as u32 % 1000) * 100 + *next % 100;
        *next += 1;
        number
    };
    let mut end = PtyEnd::new(true, master.into_handle().into_raw().0, number);
    end.unclaimed = slave.into_handle().into_raw().0;
    let shared = Arc::new(SpinLock::new(end));
    let mut known = KNOWN.lock();
    known.retain(|k| k.master.strong_count() > 0 || k.slave.strong_count() > 0);
    known.push(Known { number, master: Arc::downgrade(&shared), slave: Weak::new() });
    Ok(shared)
}

/// The slave of pty `number` (`/dev/pts/N`, or `TIOCGPTPEER` on its master).
pub fn open_slave(number: u32) -> Result<Shared, i64> {
    let mut known = KNOWN.lock();
    let Some(entry) = known.iter_mut().find(|k| k.number == number) else { return Err(ENOENT) };
    if let Some(slave) = entry.slave.upgrade() {
        return Ok(slave);
    }
    let master = entry.master.upgrade().ok_or(EIO)?;
    let mut master = master.lock();
    let handle = core::mem::take(&mut master.unclaimed);
    if handle == 0 {
        return Err(EIO);
    }
    let mut end = PtyEnd::new(false, handle, number);
    end.winsize = master.winsize;
    let shared = Arc::new(SpinLock::new(end));
    entry.slave = Arc::downgrade(&shared);
    Ok(shared)
}

/// Whether a read would not block.
pub fn readable(pty: &Shared) -> bool {
    let mut end = pty.lock();
    end.fill();
    if end.master {
        return !end.input.is_empty() || !end.peer_open;
    }
    let canonical = end.termios.lflag & ICANON != 0;
    let echo = end.termios.lflag & ECHO != 0;
    if let Some(signal) = end.discipline(canonical, echo) {
        crate::signal::raise_process(signal);
    }
    !end.ready.is_empty() || !end.peer_open
}

/// `read` of either end. The slave reads through the line discipline its
/// termios asks for.
pub fn read(pty: &Shared, out: &mut [u8], nonblock: bool) -> i64 {
    loop {
        let wait = {
            let mut end = pty.lock();
            end.fill();
            if end.master {
                if !end.input.is_empty() {
                    let n = end.input.len().min(out.len());
                    for (slot, byte) in out.iter_mut().zip(end.input.drain(..n)) {
                        *slot = byte;
                    }
                    return n as i64;
                }
                if !end.peer_open {
                    return -EIO;
                }
            } else {
                let canonical = end.termios.lflag & ICANON != 0;
                let echo = end.termios.lflag & ECHO != 0;
                if let Some(signal) = end.discipline(canonical, echo) {
                    drop(end);
                    crate::signal::raise_process(signal);
                    return -EINTR;
                }
                if let Some(n) = take_ready(&mut end, out, canonical) {
                    return n;
                }
                if !end.peer_open {
                    return 0;
                }
            }
            end.read_wait()
        };
        if nonblock {
            return -EAGAIN;
        }
        if crate::relay::wait_with(0, &[wait]) {
            return -EINTR;
        }
        crate::relay::pump();
    }
}

/// Hand over what the discipline has ready: in canonical mode, up to the
/// end of one line (an end of file being a line of its own).
fn take_ready(end: &mut PtyEnd, out: &mut [u8], canonical: bool) -> Option<i64> {
    if end.ready.is_empty() {
        return None;
    }
    if canonical && end.eof_marks > 0 && end.ready.front() == Some(&0) {
        end.ready.pop_front();
        end.eof_marks -= 1;
        return Some(0);
    }
    let limit = if canonical {
        end.ready.iter().position(|b| *b == b'\n').map_or(end.ready.len(), |i| i + 1)
    } else {
        end.ready.len()
    };
    let n = limit.min(out.len());
    for (slot, byte) in out.iter_mut().zip(end.ready.drain(..n)) {
        *slot = byte;
    }
    Some(n as i64)
}

/// `write` to either end, waiting for room unless `nonblock`.
pub fn write(pty: &Shared, original: &[u8], nonblock: bool) -> i64 {
    let data = pty.lock().cook_output(original);
    let mut written = 0;
    while written < data.len() {
        let (sent, handle) = {
            let mut end = pty.lock();
            (end.send(&data[written..]), end.handle)
        };
        match sent {
            Ok(n) => written += n,
            Err(errno) => return if written > 0 { written as i64 } else { -errno },
        }
        if written == data.len() {
            break;
        }
        if nonblock {
            return if written > 0 { written as i64 } else { -EAGAIN };
        }
        crate::relay::pump();
        if crate::relay::wait_with(0, &[(HandleValue(handle), Signals::WRITABLE.or(Signals::PEER_CLOSED))]) {
            return if written > 0 { written as i64 } else { -EINTR };
        }
    }
    // The caller's count, not the cooked one: it wrote all of its bytes.
    original.len() as i64
}

/// For a relay (`relay.rs`): send a started program's output, cooked, as
/// far as there is room, keeping nothing back. Output that finds the
/// channel full waits here: the program asked for it to be written.
pub fn relay_write(pty: &Shared, data: &[u8]) -> Result<(), i64> {
    let cooked = pty.lock().cook_output(data);
    let mut written = 0;
    while written < cooked.len() {
        let (sent, handle) = {
            let mut end = pty.lock();
            (end.send(&cooked[written..]), end.handle)
        };
        written += sent?;
        if written < cooked.len() {
            let item = [(HandleValue(handle), Signals::WRITABLE.or(Signals::PEER_CLOSED))];
            let _ = libnode::wait::wait_any(&item, libnode::clock_ns() + 50_000_000);
        }
    }
    Ok(())
}

/// For a relay: a whole line, canonical and echoed, if one is there.
/// `Err(())` at end of input.
pub fn relay_line(pty: &Shared, limit: usize) -> Result<Option<Vec<u8>>, ()> {
    let mut end = pty.lock();
    end.fill();
    let _ = end.discipline(true, true);
    if end.eof_marks > 0 && end.ready.front() == Some(&0) {
        end.ready.pop_front();
        end.eof_marks -= 1;
        return Err(());
    }
    if let Some(at) = end.ready.iter().take(limit).position(|b| *b == b'\n') {
        let line: Vec<u8> = end.ready.drain(..=at).take(at).collect();
        return Ok(Some(line));
    }
    if end.ready.len() >= limit {
        return Ok(Some(end.ready.drain(..limit).collect()));
    }
    if !end.peer_open {
        if end.ready.is_empty() {
            return Err(());
        }
        return Ok(Some(end.ready.drain(..).collect()));
    }
    Ok(None)
}

/// For a relay: one raw byte, if one is there, with no echo and no
/// translation (a program reading keys does its own). `Err(())` at end of
/// input.
pub fn relay_byte(pty: &Shared) -> Result<Option<u8>, ()> {
    let mut end = pty.lock();
    end.fill();
    if let Some(byte) = end.ready.pop_front() {
        return Ok(Some(byte));
    }
    if let Some(byte) = end.input.pop_front() {
        return Ok(Some(byte));
    }
    if !end.peer_open {
        return Err(());
    }
    Ok(None)
}

/// The window size, after taking in any change the master sent.
pub fn winsize(pty: &Shared) -> [u16; 4] {
    let mut end = pty.lock();
    end.fill();
    end.winsize
}

/// `TIOCSWINSZ`. On the master it also tells the slave.
pub fn set_winsize(pty: &Shared, size: [u16; 4]) {
    let mut end = pty.lock();
    end.winsize = size;
    if end.master {
        let mut payload = [0u8; 8];
        for (i, value) in size.iter().enumerate() {
            payload[i * 2..i * 2 + 2].copy_from_slice(&value.to_le_bytes());
        }
        let mut message = Message::new(PTY_WINSZ).with_payload(&payload);
        message.flags = MessageFlags::NON_BLOCKING;
        if end.handle != 0 {
            let _ = borrow(end.handle).send(message);
        }
        // Not yet opened: the slave starts with this size.
    }
}

/// Bytes waiting to be read (`FIONREAD`).
pub fn pending(pty: &Shared) -> usize {
    let mut end = pty.lock();
    end.fill();
    if end.master {
        end.input.len()
    } else {
        end.ready.len() + if end.termios.lflag & ICANON == 0 { end.input.len() } else { 0 }
    }
}
