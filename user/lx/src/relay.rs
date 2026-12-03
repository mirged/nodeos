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
    File(Entry),
    Null,
}

/// Where a child's input comes from.
#[allow(dead_code)] // as for `Sink`
pub enum Source {
    Console,
    Pipe(Entry, Arc<SpinLock<Pipe>>),
    File(Entry),
    Null,
}

struct Relay {
    channel: Channel,
    stdin: Source,
    stdout: Sink,
    stderr: Sink,
    /// A `CONSOLE_READ_LINE` waiting for a line to arrive in the pipe.
    pending: Option<Message>,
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
    relays.push(Relay { channel, stdin, stdout, stderr, pending: None, closed: false });
    COUNT.store(relays.len(), Ordering::Release);
}

/// Whether a child that is still running writes into `pipe`.
pub fn feeds(pipe: &Arc<SpinLock<Pipe>>) -> bool {
    if COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let feeds = |sink: &Sink| matches!(sink, Sink::Pipe(_, p) if Arc::ptr_eq(p, pipe));
    RELAYS.lock().iter().any(|relay| !relay.closed && (feeds(&relay.stdout) || feeds(&relay.stderr)))
}

/// The handles to wait on for a child's next request, with the signals that
/// mean one has come (or the child has gone).
pub fn wait_items() -> Vec<(HandleValue, Signals)> {
    if COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    RELAYS
        .lock()
        .iter()
        .filter(|relay| !relay.closed)
        .map(|relay| (relay.channel.handle().raw(), Signals::READABLE.or(Signals::PEER_CLOSED)))
        .collect()
}

/// Block until a child has a request for this process, or `deadline_ns`
/// (monotonic; 0 means none) passes. Returns at once if there are no
/// children to serve. Returns `true` if a signal cut the wait short.
pub fn wait(deadline_ns: u64) -> bool {
    let items = wait_items();
    if items.is_empty() {
        // Nothing to wait on but another thread of this program (a Unix
        // socket's other end): look again in a millisecond.
        let now = libnode::clock_ns();
        let until = if deadline_ns == 0 { now + 1_000_000 } else { deadline_ns.min(now + 1_000_000) };
        return !crate::sleep_until(until);
    }
    matches!(libnode::wait::wait_any(&items, deadline_ns), Err(Error::Interrupted))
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

fn serve(relay: &mut Relay, request: Message) {
    let reply = match request.kind {
        proto::CONSOLE_WRITE_TEXT => write_to(&relay.stdout, &request),
        proto::CONSOLE_WRITE_ERROR => write_to(&relay.stderr, &request),
        proto::CONSOLE_READ_LINE => match &relay.stdin {
            Source::Console => passthrough(&request),
            Source::Null => error_reply(&request, Error::PeerClosed),
            Source::File(entry) => read_line_from_file(entry, &request),
            Source::Pipe(..) => {
                // Answered by `answer_pending` once a line is there.
                relay.pending = Some(request);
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
        Sink::Pipe(_, pipe) => {
            let mut pipe = pipe.lock();
            if !pipe.reader_open {
                return error_reply(request, Error::PeerClosed);
            }
            pipe.data.extend(request.payload.iter().copied());
            ok_reply(request)
        }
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

/// Answer a waiting `CONSOLE_READ_LINE` from the pipe, if a whole line (or
/// the end of input) has arrived.
fn answer_pending(relay: &mut Relay) {
    let Source::Pipe(_, pipe) = &relay.stdin else { return };
    let Some(request) = relay.pending.as_ref() else { return };
    let reply = {
        let mut pipe = pipe.lock();
        let newline = pipe.data.iter().take(LINE_LIMIT).position(|b| *b == b'\n');
        if let Some(end) = newline {
            let line: Vec<u8> = pipe.data.drain(..=end).take(end).collect();
            let line = line.strip_suffix(b"\r").unwrap_or(&line).to_vec();
            ok_reply(request).with_payload(&line)
        } else if pipe.data.len() >= LINE_LIMIT || (!pipe.writer_open && !pipe.data.is_empty()) {
            let take = pipe.data.len().min(LINE_LIMIT);
            let line: Vec<u8> = pipe.data.drain(..take).collect();
            ok_reply(request).with_payload(&line)
        } else if !pipe.writer_open {
            error_reply(request, Error::PeerClosed)
        } else {
            return;
        }
    };
    let request = relay.pending.take().expect("checked above");
    let _ = relay.channel.reply(&request, reply);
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
