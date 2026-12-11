//! Serving a started program's console, so its standard streams can be
//! pipes, files or `/dev/null` in this process.
//!
//! A NodeOS program's standard input and output are not descriptors: they are
//! one console channel. When a program this process starts (`spawn.rs`)
//! should read from a pipe or write to a file, it is handed a channel whose
//! other end this process serves instead of the console -- the same thing the
//! shell does for `program > file` (`user/shell/src/redirect.rs`):
//!
//! ```text
//!   child: printf  --CONSOLE_WRITE_TEXT-->  relay  --> pipe / file / null / console
//!   child: perror  --CONSOLE_WRITE_ERROR->  relay  --> its standard error's target
//!   child: fgets   --CONSOLE_READ_LINE--->  relay  <-- pipe / file / null / console
//!   anything else (size, cursor, keys)      relay  --> the real console
//! ```
//!
//! A child on a pseudo-terminal (`pty.rs`) -- a program tmux started in a
//! pane -- has the pty as its whole terminal: its lines and keys come from
//! the pty, its output goes into it, and its size is the pty's.
//!
//! There is no thread doing the serving. A child's request waits in the
//! channel until this process next blocks on something the child could be
//! the answer to -- reading the pipe, `poll`, `wait4` -- or writes to or
//! closes a pipe the child reads. That is a pipe's backpressure, as on
//! Linux, except that `wait4` serves too, so a parent that waits for a child
//! without reading its output does not deadlock.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use libnode::abi::message::MessageFlags;
use libnode::abi::{proto, Signals};
use libnode::sync::SpinLock;
use libnode::{Channel, Error, Handle, HandleValue, Message};

use crate::fs::{Entry, Object, Pipe, Tty};

/// Largest request served, as the console itself accepts.
const REQUEST_CAPACITY: usize = 64 * 1024;
/// Longest line handed to a `CONSOLE_READ_LINE`: liblx reads lines into a
/// 1 KiB buffer, and a longer reply would not be delivered at all.
const LINE_LIMIT: usize = 1024;

/// Where a child's output goes. A pipe holds its descriptor's object as well
/// as the pipe: that is what keeps the write end open, so that its reader
/// sees end of file only once the child is done.
#[allow(dead_code)] // the entries are held, not read
pub enum Sink {
    Console(Tty),
    Pipe(Entry, Arc<SpinLock<Pipe>>),
    Pty(Entry, crate::pty::Shared),
    File(Entry),
    Null,
}

/// Where a child's input comes from.
#[allow(dead_code)] // as for `Sink`
pub enum Source {
    Console,
    Pipe(Entry, Arc<SpinLock<Pipe>>),
    Pty(Entry, crate::pty::Shared),
    File(Entry),
    Null,
}

struct Relay {
    channel: Channel,
    stdin: Source,
    stdout: Sink,
    stderr: Sink,
    /// Reads waiting for input to arrive in a pipe or pty: a
    /// `CONSOLE_READ_LINE`, or on a pty a `CONSOLE_READ_KEY`.
    pending: alloc::collections::VecDeque<Message>,
    closed: bool,
}

static RELAYS: SpinLock<Vec<Relay>> = SpinLock::new(Vec::new());
/// `RELAYS.len()`, readable without the lock: almost every program has none.
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// What a descriptor of this process means as a child's output.
pub fn sink(entry: Option<Entry>) -> Sink {
    let Some(entry) = entry else { return Sink::Null };
    let kind = match &*entry.lock() {
        Object::Tty(tty) => return Sink::Console(*tty),
        Object::Pty(pty) => {
            let pty = pty.clone();
            return Sink::Pty(entry.clone(), pty);
        }
        Object::Pipe(end) => Some(end.pipe.clone()),
        Object::File(_) => None,
        _ => return Sink::Null,
    };
    match kind {
        Some(pipe) => Sink::Pipe(entry, pipe),
        None => Sink::File(entry),
    }
}

/// What a descriptor of this process means as a child's input.
pub fn source(entry: Option<Entry>) -> Source {
    let Some(entry) = entry else { return Source::Null };
    let kind = match &*entry.lock() {
        Object::Tty(_) => return Source::Console,
        Object::Pty(pty) => {
            let pty = pty.clone();
            return Source::Pty(entry.clone(), pty);
        }
        Object::Pipe(end) => Some(end.pipe.clone()),
        Object::File(_) => None,
        _ => return Source::Null,
    };
    match kind {
        Some(pipe) => Source::Pipe(entry, pipe),
        None => Source::File(entry),
    }
}

/// Whether a child's streams are all the console, so it needs no relay.
pub fn is_plain(stdin: &Source, stdout: &Sink, stderr: &Sink) -> bool {
    matches!(stdin, Source::Console)
        && matches!(stdout, Sink::Console(Tty::Output))
        && matches!(stderr, Sink::Console(Tty::Error))
}

/// Start serving `channel` for a child.
pub fn add(channel: Channel, stdin: Source, stdout: Sink, stderr: Sink) {
    let mut relays = RELAYS.lock();
    relays.push(Relay { channel, stdin, stdout, stderr, pending: Default::default(), closed: false });
    COUNT.store(relays.len(), Ordering::Release);
}

/// The handles to wait on for a child's next request, with the signals that
/// mean one has come (or the child has gone).
pub fn wait_items() -> Vec<(HandleValue, Signals)> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let mut items = Vec::new();
    for relay in RELAYS.lock().iter().filter(|relay| !relay.closed) {
        items.push((relay.channel.handle().raw(), Signals::READABLE.or(Signals::PEER_CLOSED)));
        // A read waiting for a pipe: what arrives in the pipe answers it,
        // and may come from another process.
        if !relay.pending.is_empty() {
            match &relay.stdin {
                Source::Pipe(_, pipe) => items.push(pipe.lock().read_wait()),
                Source::Pty(_, pty) => items.push(pty.lock().read_wait()),
                _ => {}
            }
        }
    }
    items
}

/// Block until a child has a request for this process, one of `extra` is
/// signalled, or `deadline_ns` (monotonic; 0 means none) passes. Returns
/// `true` if a signal cut the wait short.
pub fn wait_with(deadline_ns: u64, extra: &[(HandleValue, Signals)]) -> bool {
    let mut items = wait_items();
    items.extend_from_slice(extra);
    if items.is_empty() {
        // Nothing to wait on but another thread of this program (a Unix
        // socket's other end): look again in a millisecond.
        let now = libnode::clock_ns();
        let until = if deadline_ns == 0 { now + 1_000_000 } else { deadline_ns.min(now + 1_000_000) };
        return !crate::sleep_until(until);
    }
    matches!(libnode::wait::wait_any(&items, deadline_ns), Err(Error::Interrupted))
}

/// In a forked child: the programs the parent serves are the parent's.
/// Forgotten rather than dropped, so that the files and pipes they write to
/// are not closed on the parent's behalf.
pub fn after_fork() {
    let relays = core::mem::take(&mut *RELAYS.lock());
    core::mem::forget(relays);
    COUNT.store(0, Ordering::Release);
}

/// Answer every request children have made so far, without blocking for
/// new ones.
pub fn pump() {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut relays = RELAYS.lock();
    for relay in relays.iter_mut() {
        loop {
            match relay.channel.receive_with(REQUEST_CAPACITY, 0, true) {
                Ok(request) => serve(relay, request),
                Err(Error::ShouldWait) => break,
                Err(_) => {
                    relay.closed = true;
                    break;
                }
            }
        }
        if relay.channel.handle().wait(Signals::PEER_CLOSED, 1).is_ok_and(|seen| seen.contains(Signals::PEER_CLOSED))
            && relay.channel.receive_with(REQUEST_CAPACITY, 0, true).is_err()
        {
            relay.closed = true;
        }
        answer_pending(relay);
        for sink in [&relay.stdout, &relay.stderr] {
            if let Sink::Pipe(_, pipe) = sink {
                pipe.lock().flush_backlog();
            }
        }
    }
    // A finished child's relay goes, and with it the pipe ends it held: a
    // reader then sees end of file.
    relays.retain(|relay| !relay.closed);
    COUNT.store(relays.len(), Ordering::Release);
}

fn ok_reply(request: &Message) -> Message {
    Message::new(proto::reply_kind(request.kind))
}

fn error_reply(request: &Message, error: Error) -> Message {
    let mut reply = Message::new(proto::reply_kind(request.kind)).with_payload(&proto::encode_error(error));
    reply.flags = MessageFlags::ERROR;
    reply
}

/// The pty a relay's child has as its terminal, if it has one.
fn terminal(relay: &Relay) -> Option<crate::pty::Shared> {
    match (&relay.stdin, &relay.stdout) {
        (Source::Pty(_, pty), _) | (_, Sink::Pty(_, pty)) => Some(pty.clone()),
        _ => None,
    }
}

/// A byte from a pty as the key press `CONSOLE_READ_KEY` reports: liblx
/// turns a key with a character and no scan code back into that byte.
fn key_reply(request: &Message, byte: u8) -> Message {
    let key = proto::ConsoleKey { scancode: 0, extended: 0, pressed: 1, ascii: byte, modifiers: 0, _reserved: 0 };
    ok_reply(request).with_payload(proto::Encoded::new(key).bytes())
}

/// Requests about the terminal itself, from a child whose terminal is a
/// pty: answered from the pty, never the real console.
fn serve_pty(relay: &mut Relay, pty: &crate::pty::Shared, request: Message) {
    let reply = match request.kind {
        proto::CONSOLE_GET_INFO => {
            let [rows, cols, ..] = crate::pty::winsize(pty);
            let info = proto::ConsoleInfo { width_px: cols as u32 * 8, height_px: rows as u32 * 16, cols: cols as u32, rows: rows as u32 };
            ok_reply(&request).with_payload(proto::Encoded::new(info).bytes())
        }
        proto::CONSOLE_STREAMS => {
            let input = u8::from(matches!(relay.stdin, Source::Pty(..)));
            let sink = |sink: &Sink| u8::from(matches!(sink, Sink::Pty(..)));
            ok_reply(&request).with_payload(&[input, sink(&relay.stdout), sink(&relay.stderr)])
        }
        proto::CONSOLE_TRY_READ_KEY => match &relay.stdin {
            Source::Pty(_, input) => match crate::pty::relay_byte(input) {
                Ok(Some(byte)) => key_reply(&request, byte),
                Ok(None) => error_reply(&request, Error::ShouldWait),
                Err(()) => error_reply(&request, Error::PeerClosed),
            },
            _ => error_reply(&request, Error::PeerClosed),
        },
        proto::CONSOLE_READ_KEY | proto::CONSOLE_READ_LINE if matches!(relay.stdin, Source::Pty(..)) => {
            relay.pending.push_back(request);
            answer_pending(relay);
            return;
        }
        proto::CONSOLE_CLEAR => {
            let _ = crate::pty::relay_write(pty, b"\x1b[H\x1b[2J");
            ok_reply(&request)
        }
        proto::CONSOLE_SET_CURSOR => {
            if let Some(cursor) = proto::decode::<proto::ConsoleCursor>(&request.payload) {
                let text = alloc::format!("\x1b[{};{}H", cursor.row + 1, cursor.col + 1);
                let _ = crate::pty::relay_write(pty, text.as_bytes());
            }
            ok_reply(&request)
        }
        proto::CONSOLE_GET_CURSOR => {
            let cursor = proto::ConsoleCursor { col: 0, row: 0 };
            ok_reply(&request).with_payload(proto::Encoded::new(cursor).bytes())
        }
        proto::CONSOLE_WRITE_TEXT => write_to(&relay.stdout, &request),
        proto::CONSOLE_WRITE_ERROR => write_to(&relay.stderr, &request),
        proto::CONSOLE_READ_LINE => match &relay.stdin {
            Source::File(entry) => read_line_from_file(entry, &request),
            Source::Pipe(..) => {
                relay.pending.push_back(request);
                answer_pending(relay);
                return;
            }
            _ => error_reply(&request, Error::PeerClosed),
        },
        // Drawing, fonts: a pty is text.
        _ => ok_reply(&request),
    };
    let _ = relay.channel.reply(&request, reply);
}

fn serve(relay: &mut Relay, request: Message) {
    if let Some(pty) = terminal(relay) {
        return serve_pty(relay, &pty, request);
    }
    let reply = match request.kind {
        proto::CONSOLE_STREAMS => {
            // A stream left on the console is a terminal if ours is.
            let sink = |sink: &Sink| u8::from(matches!(sink, Sink::Console(kind) if crate::fs::is_terminal(*kind)));
            let input = u8::from(matches!(relay.stdin, Source::Console) && crate::fs::is_terminal(Tty::Input));
            ok_reply(&request).with_payload(&[input, sink(&relay.stdout), sink(&relay.stderr)])
        }
        proto::CONSOLE_WRITE_TEXT => write_to(&relay.stdout, &request),
        proto::CONSOLE_WRITE_ERROR => write_to(&relay.stderr, &request),
        proto::CONSOLE_READ_LINE => match &relay.stdin {
            Source::Console => passthrough(&request),
            Source::Null => error_reply(&request, Error::PeerClosed),
            Source::File(entry) => read_line_from_file(entry, &request),
            Source::Pipe(..) | Source::Pty(..) => {
                // Answered by `answer_pending` once a line is there.
                relay.pending.push_back(request);
                return;
            }
        },
        // A program reading keys from something that is not a keyboard sees
        // its input end.
        proto::CONSOLE_READ_KEY if !matches!(relay.stdin, Source::Console) => error_reply(&request, Error::PeerClosed),
        _ => passthrough(&request),
    };
    let _ = relay.channel.reply(&request, reply);
}

fn write_to(sink: &Sink, request: &Message) -> Message {
    match sink {
        Sink::Console(kind) => {
            crate::fs::write_console(*kind, &request.payload);
            ok_reply(request)
        }
        Sink::Null => ok_reply(request),
        Sink::Pipe(_, pipe) => match pipe.lock().send_or_queue(&request.payload) {
            Ok(()) => ok_reply(request),
            Err(_) => error_reply(request, Error::PeerClosed),
        },
        Sink::Pty(_, pty) => match crate::pty::relay_write(pty, &request.payload) {
            Ok(()) => ok_reply(request),
            Err(_) => error_reply(request, Error::PeerClosed),
        },
        Sink::File(entry) => match crate::fs::write_entry(entry, &request.payload) {
            Ok(()) => ok_reply(request),
            Err(_) => error_reply(request, Error::NoSpace),
        },
    }
}

fn read_line_from_file(entry: &Entry, request: &Message) -> Message {
    match crate::fs::read_line_entry(entry, LINE_LIMIT) {
        Ok(Some(line)) => ok_reply(request).with_payload(&line),
        Ok(None) => error_reply(request, Error::PeerClosed),
        Err(_) => error_reply(request, Error::PeerClosed),
    }
}

/// Answer the waiting reads, in order, as far as input has arrived: a
/// whole line (or the end of input) for a `CONSOLE_READ_LINE`, a byte for
/// a `CONSOLE_READ_KEY`.
fn answer_pending(relay: &mut Relay) {
    while let Some(request) = relay.pending.front() {
        let reply = match &relay.stdin {
            Source::Pipe(_, pipe) => match pipe_line(pipe) {
                Some(Ok(line)) => ok_reply(request).with_payload(&line),
                Some(Err(())) => error_reply(request, Error::PeerClosed),
                None => return,
            },
            Source::Pty(_, pty) if request.kind == proto::CONSOLE_READ_KEY => match crate::pty::relay_byte(pty) {
                Ok(Some(byte)) => key_reply(request, byte),
                Ok(None) => return,
                Err(()) => error_reply(request, Error::PeerClosed),
            },
            Source::Pty(_, pty) => match crate::pty::relay_line(pty, LINE_LIMIT) {
                Ok(Some(line)) => ok_reply(request).with_payload(&line),
                Ok(None) => return,
                Err(()) => error_reply(request, Error::PeerClosed),
            },
            _ => error_reply(request, Error::PeerClosed),
        };
        let request = relay.pending.pop_front().expect("checked above");
        let _ = relay.channel.reply(&request, reply);
    }
}

/// A line from a pipe, if a whole one (or the end of input) has arrived.
fn pipe_line(pipe: &Arc<SpinLock<Pipe>>) -> Option<Result<Vec<u8>, ()>> {
    let mut pipe = pipe.lock();
    pipe.fill();
    let newline = pipe.data.iter().take(LINE_LIMIT).position(|b| *b == b'\n');
    if let Some(end) = newline {
        let line: Vec<u8> = pipe.data.drain(..=end).take(end).collect();
        let line = line.strip_suffix(b"\r").unwrap_or(&line).to_vec();
        Some(Ok(line))
    } else if pipe.data.len() >= LINE_LIMIT || (!pipe.writer_open && !pipe.data.is_empty()) {
        let take = pipe.data.len().min(LINE_LIMIT);
        Some(Ok(pipe.data.drain(..take).collect()))
    } else if !pipe.writer_open {
        Some(Err(()))
    } else {
        None
    }
}

/// Hand a request to the real console and relay its answer.
fn passthrough(request: &Message) -> Message {
    let (console, _) = crate::fs::session_channels();
    if console == 0 {
        return error_reply(request, Error::PeerClosed);
    }
    // A borrowed view of this process's console channel: it stays ours.
    let console = core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(console))));
    match console.call_with(Message::new(request.kind).with_payload(&request.payload), REQUEST_CAPACITY, 0) {
        Ok(answer) => {
            let mut reply = Message::new(answer.kind).with_payload(&answer.payload);
            if answer.flags.contains(MessageFlags::ERROR) {
                reply.flags = MessageFlags::ERROR;
            }
            reply
        }
        Err(error) => error_reply(request, error),
    }
}
