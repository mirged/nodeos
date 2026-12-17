//! `fs` -- the filesystem service.
//!
//! Holds the virtio block device the boot launcher grants under
//! `CapClass::Device`, and serves `abi::proto`'s `FS_*` kinds over a channel
//! to anyone the launcher introduces. Nothing else in NodeOS can reach a
//! sector, and nothing else needs to: a client asks for a path and gets bytes.
//!
//! ```text
//!   shell ──FS_OPEN "/docs/notes.txt"──► fs ──► FAT16 ──► virtio-blk ──► disk
//!         ◄──node id, size──────────────
//!         ──FS_READ(node, offset, len)─►
//! ```
//!
//! # One process, two layers
//!
//! The block driver (`virtio`) and the filesystem (`fat`) are modules in this
//! process rather than two processes with a protocol between them. That is a
//! departure from how `compositor` and `console` are split, and it is
//! deliberate: the only client a block driver would ever have here is this
//! filesystem, so the split would buy isolation between two halves that fail
//! together anyway, at the cost of a second address space and a protocol on
//! the path of every sector. The layering is still real -- `fat` names no
//! port and `virtio` knows nothing about files -- it is just not a process
//! boundary. `docs/FILESYSTEM.md` argues this at greater length.
//!
//! # Node identifiers are not capabilities
//!
//! `FS_OPEN` returns a `u64` that indexes a table in this service, scoped to
//! the channel it was issued on. It is not a handle: a client cannot pass it
//! to another process and have it mean anything, and this service will not
//! honour one from a channel that did not open it. That is weaker than the
//! rest of NodeOS, where authority travels as handles, and it is the reason
//! `FS_CLOSE` has to exist -- see the note on it in `abi::proto`.

#![no_std]
#![no_main]

extern crate alloc;

mod fat;
mod block;
mod virtio;
mod volume;

use alloc::string::String;
use alloc::vec::Vec;

use libnode::abi::message::MessageFlags;
use libnode::abi::proto::{self, fs_kind};
use libnode::abi::types::device_kind;
use libnode::abi::Signals;
use libnode::device::Device;
use libnode::wait::wait_any;
use libnode::{println, Channel, Env, Error, Message};

use block::{BlockDev, RamDisk};
use virtio::VirtioBlk;
use volume::{Node, Volume};

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

/// Largest read or write in one request.
///
/// The kernel's message payload limit is 64 KiB, and a request that asks for
/// more gets what fits rather than an error: a client reading a file loops
/// until it has what it wanted, and telling it "too much" would only mean it
/// had to know this constant.
const MAX_IO: usize = 32 * 1024;

/// An open file or directory, and who has it open.
struct Open {
    /// Identifier handed to the client.
    id: u64,
    /// Which client's table this belongs to.
    client: usize,
    node: Node,
}

/// A Unix-domain socket's name (`FS_BIND`), and where its connections go.
struct Socket {
    path: String,
    listener: Channel,
}

struct Service {
    volume: Volume,
    clients: Vec<Channel>,
    open: Vec<Open>,
    next_id: u64,
    /// Sockets bound to a path. They are kept here, not on the disk: a
    /// socket is a meeting point for running programs, and means nothing
    /// once they and this service are gone.
    sockets: Vec<Socket>,
}

fn run(mut env: Env) -> i32 {
    let Some(device_handle) = env.take_extra(0) else {
        println!("fs: no disk granted; exiting");
        return 1;
    };
    let Some(bootstrap) = env.take_bootstrap() else {
        println!("fs: no bootstrap channel; exiting");
        return 1;
    };

    let device = Device::from_handle(device_handle);
    let info = match device.info() {
        Ok(info) => info,
        Err(error) => {
            println!("fs: device_info failed ({error:?}); exiting");
            return 1;
        }
    };
    let disk = match info.kind {
        device_kind::VIRTIO_BLK => match VirtioBlk::new(device) {
            Ok(disk) => {
                println!("fs: virtio disk with {} sectors ({} MiB)", disk.capacity(), disk.capacity() / 2048);
                BlockDev::Virtio(disk)
            }
            Err(error) => {
                println!("fs: could not initialise the disk ({error:?}); exiting");
                return 1;
            }
        },
        device_kind::RAM_DISK => match RamDisk::new(&device, info.mmio_len) {
            Ok(disk) => {
                println!("fs: disk image in RAM, {} MiB; changes are lost at power-off", info.mmio_len >> 20);
                BlockDev::Ram(disk)
            }
            Err(error) => {
                println!("fs: could not map the RAM disk ({error:?}); exiting");
                return 1;
            }
        },
        kind => {
            println!("fs: device is kind {kind}, not a disk; exiting");
            return 1;
        }
    };

    let volume = match Volume::mount(disk) {
        Ok(volume) => volume,
        Err(error) => {
            println!("fs: no filesystem on the disk ({error:?}); exiting");
            return 1;
        }
    };
    println!("fs: {} mounted, {} byte blocks", volume.name(), volume.block_size());

    let mut service = Service { volume, clients: Vec::new(), open: Vec::new(), next_id: 1, sockets: Vec::new() };
    serve(&mut service, &bootstrap);
    0
}

fn serve(service: &mut Service, bootstrap: &Channel) {
    loop {
        let mut items = Vec::with_capacity(service.clients.len() + 1);
        items.push((bootstrap.handle().raw(), Signals::READABLE));
        for client in &service.clients {
            items.push((client.handle().raw(), Signals::READABLE.or(Signals::PEER_CLOSED)));
        }

        // With changes not yet durable, wait only so long: a commit happens
        // once the service has been idle for COMMIT_IDLE_NS, so a burst of
        // writes is one commit and a crash loses at most that much.
        let deadline = if service.volume.is_dirty() { libnode::clock_ns() + COMMIT_IDLE_NS } else { 0 };
        let (index, observed) = match wait_any(&items, deadline) {
            Ok(ready) => ready,
            Err(Error::TimedOut) => {
                commit(service);
                continue;
            }
            Err(error) => {
                println!("fs: wait failed ({error:?})");
                continue;
            }
        };
        if index == 0 {
            accept_client(service, bootstrap);
            continue;
        }

        let client = index - 1;
        if observed.contains(Signals::READABLE) {
            // Sized for a whole write request rather than the 4 KiB default:
            // an `FS_WRITE` carries its bytes inline. One handle: the
            // endpoint an `FS_BIND` or `FS_CONNECT` brings.
            if let Ok(message) = service.clients[client].receive_with(64 * 1024, 1, true) {
                handle_request(service, client, message);
            }
        } else if observed.contains(Signals::PEER_CLOSED) {
            disconnect(service, client);
        }
    }
}

/// How long the service waits, with uncommitted changes, before committing.
const COMMIT_IDLE_NS: u64 = 50_000_000;

fn commit(service: &mut Service) {
    if !service.volume.is_dirty() {
        return;
    }
    match service.volume.sync() {
        Ok(()) => println!("fs: committed"),
        Err(error) => println!("fs: commit failed ({error:?})"),
    }
}

fn accept_client(service: &mut Service, bootstrap: &Channel) {
    let Ok(message) = bootstrap.try_receive() else { return };
    if message.kind != proto::CONNECT || message.handles.is_empty() {
        println!("fs: ignoring bootstrap message of kind {:#x}", message.kind);
        return;
    }
    let mut handles = message.handles;
    service.clients.push(Channel::from_handle(handles.remove(0)));
    println!("fs: client {} connected", service.clients.len());
}

fn disconnect(service: &mut Service, client: usize) {
    // Everything the departing client had open goes with it, and every
    // *later* client's index shifts down by one -- the open table stores an
    // index into `clients`, so it has to be renumbered here or the next
    // client's reads would be answered from a dead client's files.
    service.open.retain(|open| open.client != client);
    for open in service.open.iter_mut() {
        if open.client > client {
            open.client -= 1;
        }
    }
    service.clients.remove(client);
    println!("fs: client disconnected");
    // A program that exits has written everything it will write.
    commit(service);
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

fn handle_request(service: &mut Service, client: usize, message: Message) {
    match message.kind {
        proto::FS_OPEN => open(service, client, message),
        proto::FS_CREATE => create(service, client, message, false),
        proto::FS_MKDIR => create(service, client, message, true),
        proto::FS_READ => read(service, client, message),
        proto::FS_WRITE => write(service, client, message),
        proto::FS_TRUNCATE => truncate(service, client, message),
        proto::FS_CLOSE => close(service, client, message),
        proto::FS_STAT => stat(service, client, message),
        proto::FS_LIST => list(service, client, message),
        proto::FS_UNLINK => unlink(service, client, message),
        proto::FS_STATFS => statfs(service, client, message),
        proto::FS_RENAME => rename(service, client, message),
        proto::FS_SNAPSHOT => snapshot(service, client, message),
        proto::FS_BIND => bind(service, client, message),
        proto::FS_CONNECT => connect(service, client, message),
        proto::FS_SYNC => {
            match service.volume.sync() {
                Ok(()) => succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_SYNC))),
                Err(error) => fail(service, client, &message, error),
            }
        }
        other => {
            println!("fs: unknown request kind {other:#x}");
            fail(service, client, &message, Error::InvalidArgument);
        }
    }
}

fn open(service: &mut Service, client: usize, message: Message) {
    let Some(path) = path_of(&message) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    let info = match service.volume.lookup(&path, false) {
        Ok(info) => info,
        Err(error) => return fail(service, client, &message, error),
    };

    let id = service.next_id;
    service.next_id += 1;
    let reply = proto::Encoded::new(proto::FsOpenReply {
        node: id,
        size: info.size,
        kind: if info.directory { fs_kind::DIRECTORY } else { fs_kind::FILE },
        _reserved: 0,
    });
    service.open.push(Open { id, client, node: info.node });
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_OPEN)).with_payload(reply.bytes()));
}

fn create(service: &mut Service, client: usize, message: Message, directory: bool) {
    let Some(path) = path_of(&message) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    // Creating over an existing file truncates it, which is what every caller
    // of "create" means and saves them an FS_TRUNCATE round trip.
    match service.volume.create(&path, directory) {
        Ok(info) => {
            let id = service.next_id;
            service.next_id += 1;
            let reply = proto::Encoded::new(proto::FsOpenReply {
                node: id,
                size: info.size,
                kind: if directory { fs_kind::DIRECTORY } else { fs_kind::FILE },
                _reserved: 0,
            });
            service.open.push(Open { id, client, node: info.node });
            succeed(
                service,
                client,
                &message,
                Message::new(proto::reply_kind(message.kind)).with_payload(reply.bytes()),
            );
        }
        Err(error) => fail(service, client, &message, error),
    }
}

fn read(service: &mut Service, client: usize, message: Message) {
    let Some(request) = proto::decode::<proto::FsReadRequest>(&message.payload) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    let Some(index) = find_open(service, client, request.node) else {
        fail(service, client, &message, Error::BadHandle);
        return;
    };
    let node = service.open[index].node.clone();
    let length = (request.length as usize).min(MAX_IO);
    match service.volume.read(&node, request.offset, length) {
        Ok(bytes) => succeed(
            service,
            client,
            &message,
            Message::new(proto::reply_kind(proto::FS_READ)).with_payload(&bytes),
        ),
        Err(error) => fail(service, client, &message, error),
    }
}

fn write(service: &mut Service, client: usize, message: Message) {
    let Some(header) = proto::decode::<proto::FsWriteHeader>(&message.payload) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    let Some(index) = find_open(service, client, header.node) else {
        fail(service, client, &message, Error::BadHandle);
        return;
    };
    let start = core::mem::size_of::<proto::FsWriteHeader>();
    let available = message.payload.len().saturating_sub(start);
    let length = (header.length as usize).min(available).min(MAX_IO);
    let data: Vec<u8> = message.payload[start..start + length].to_vec();

    let mut node = service.open[index].node.clone();
    match service.volume.write(&mut node, header.offset, &data) {
        Ok(written) => {
            // A FAT entry's size and first cluster may both have changed; the
            // open table has to learn about it or the next read through this
            // node would stop at the old length.
            service.open[index].node = node;
            let reply = proto::Encoded::new(proto::FsWriteHeader {
                node: header.node,
                offset: header.offset,
                length: written as u32,
                _reserved: 0,
            });
            succeed(
                service,
                client,
                &message,
                Message::new(proto::reply_kind(proto::FS_WRITE)).with_payload(reply.bytes()),
            );
        }
        Err(error) => fail(service, client, &message, error),
    }
}

fn truncate(service: &mut Service, client: usize, message: Message) {
    let Some(request) = proto::decode::<proto::FsTruncateRequest>(&message.payload) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    let Some(index) = find_open(service, client, request.node) else {
        fail(service, client, &message, Error::BadHandle);
        return;
    };
    let mut node = service.open[index].node.clone();
    match service.volume.truncate(&mut node, request.length) {
        Ok(()) => {
            service.open[index].node = node;
            succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_TRUNCATE)));
        }
        Err(error) => fail(service, client, &message, error),
    }
}

fn close(service: &mut Service, client: usize, message: Message) {
    if let Some(request) = proto::decode::<proto::FsCloseRequest>(&message.payload) {
        if let Some(index) = find_open(service, client, request.node) {
            service.open.remove(index);
        }
    }
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_CLOSE)));
}

fn stat(service: &mut Service, client: usize, message: Message) {
    let Some(path) = path_of(&message) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    if let Some(index) = service.sockets.iter().position(|socket| socket.path == path) {
        let stat = proto::Encoded::new(proto::FsStat {
            node: u64::MAX - index as u64,
            size: 0,
            entries: 0,
            kind: fs_kind::SOCKET,
            created_ns: 0,
            modified_ns: 0,
        });
        return succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_STAT)).with_payload(stat.bytes()));
    }
    let info = match service.volume.lookup(&path, true) {
        Ok(info) => info,
        Err(error) => return fail(service, client, &message, error),
    };
    let stat = proto::Encoded::new(proto::FsStat {
        node: info.id,
        size: info.size,
        entries: info.entries,
        kind: if info.directory { fs_kind::DIRECTORY } else { fs_kind::FILE },
        created_ns: info.created_ns,
        modified_ns: info.modified_ns,
    });
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_STAT)).with_payload(stat.bytes()));
}

/// The most listing one reply carries: under the 64 KiB message limit,
/// and what liblx's buffer holds.
const LIST_PAGE: usize = 60 * 1024;

fn list(service: &mut Service, client: usize, message: Message) {
    // "path", or "path\0start": a directory too big for one message is read
    // in pages, each starting at the entry the last one stopped before; a
    // page with no entries is the end.
    let (path_bytes, start) = match message.payload.iter().position(|b| *b == 0) {
        Some(at) => {
            let start = core::str::from_utf8(&message.payload[at + 1..]).ok().and_then(|s| s.trim().parse::<usize>().ok());
            (&message.payload[..at], start)
        }
        None => (&message.payload[..], Some(0)),
    };
    let (Some(path), Some(start)) = (core::str::from_utf8(path_bytes).ok().map(|p| String::from(p.trim())), start) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    let listing = match service.volume.list(&path) {
        Ok(listing) => listing,
        Err(error) => return fail(service, client, &message, error),
    };

    // One NUL-separated record per entry: name, then a tab, then the type and
    // size. The protocol says "NUL-separated names"; the extra columns ride
    // along after a tab so a client that only wants names can cut at it, and
    // `ls` does not have to stat every entry it just listed.
    let mut payload = Vec::new();
    for item in listing.into_iter().skip(start) {
        // name, tab, type, tab, up to 20 digits, NUL.
        if payload.len() + item.name.len() + 24 > LIST_PAGE {
            break;
        }
        payload.extend_from_slice(item.name.as_bytes());
        payload.push(b'\t');
        payload.push(if item.directory { b'd' } else { b'f' });
        payload.push(b'\t');
        let mut number = alloc::string::String::new();
        write_number(&mut number, item.size);
        payload.extend_from_slice(number.as_bytes());
        payload.push(0);
    }
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_LIST)).with_payload(&payload));
}

fn unlink(service: &mut Service, client: usize, message: Message) {
    let Some(path) = path_of(&message) else {
        fail(service, client, &message, Error::InvalidArgument);
        return;
    };
    if let Some(index) = service.sockets.iter().position(|socket| socket.path == path) {
        service.sockets.remove(index);
        return succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_UNLINK)));
    }
    match service.volume.unlink(&path) {
        Ok(()) => succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_UNLINK))),
        Err(error) => fail(service, client, &message, error),
    }
}

fn statfs(service: &mut Service, client: usize, message: Message) {
    let (total, free, requests) = service.volume.usage();
    let mut tag = [0u8; 8];
    let name = service.volume.name().as_bytes();
    tag[..name.len().min(8)].copy_from_slice(&name[..name.len().min(8)]);
    let kind = u64::from_le_bytes(tag);
    let stat = proto::Encoded::new(proto::FsStatFs {
        nodes: service.open.iter().filter(|open| open.client == client).count() as u64,
        bytes: total,
        free,
        requests,
        block_size: service.volume.block_size(),
        kind,
    });
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_STATFS)).with_payload(stat.bytes()));
}

/// `FS_SNAPSHOT`. Any client may ask: a client can already unlink every
/// file, so taking or restoring a snapshot gives it no authority it lacks.
fn snapshot(service: &mut Service, client: usize, message: Message) {
    let Some((&op, name)) = message.payload.split_first() else {
        return fail(service, client, &message, Error::InvalidArgument);
    };
    let Ok(name) = core::str::from_utf8(name) else {
        return fail(service, client, &message, Error::InvalidArgument);
    };
    // The wall clock, for the snapshot's date; 0 ("unknown") if unreadable.
    // SAFETY: no arguments.
    let now = libnode::sys::status(unsafe { libnode::sys::syscall0(libnode::abi::Syscall::ClockRealtime) }).unwrap_or(0);
    match service.volume.snapshot(op, name.trim(), now as u64) {
        Ok(listing) => {
            println!("fs: snapshot operation {op} {name}: done");
            let reply = Message::new(proto::reply_kind(proto::FS_SNAPSHOT)).with_payload(listing.as_bytes());
            succeed(service, client, &message, reply)
        }
        Err(error) => fail(service, client, &message, error),
    }
}

fn rename(service: &mut Service, client: usize, message: Message) {
    let paths = core::str::from_utf8(&message.payload).ok().and_then(|text| text.split_once('\0'));
    let Some((from, to)) = paths else {
        return fail(service, client, &message, Error::InvalidArgument);
    };
    match service.volume.rename(from.trim(), to.trim_end_matches('\0').trim()) {
        Ok(()) => succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_RENAME))),
        Err(error) => fail(service, client, &message, error),
    }
}

/// `FS_BIND`: name a listener. A path that is already a file, a directory
/// or a socket somebody still listens on is taken.
fn bind(service: &mut Service, client: usize, mut message: Message) {
    let Some(path) = path_of(&message) else {
        return fail(service, client, &message, Error::InvalidArgument);
    };
    if message.handles.is_empty() {
        return fail(service, client, &message, Error::InvalidArgument);
    }
    // A socket whose listener has gone is a name nobody answers to: Linux
    // keeps it until it is unlinked, but a program binding it again would
    // only unlink it first, so it goes now.
    service.sockets.retain(|socket| !peer_gone(&socket.listener));
    if service.sockets.iter().any(|socket| socket.path == path) || service.volume.lookup(&path, true).is_ok() {
        return fail(service, client, &message, Error::AlreadyExists);
    }
    let listener = Channel::from_handle(message.handles.remove(0));
    service.sockets.push(Socket { path, listener });
    succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_BIND)));
}

/// `FS_CONNECT`: hand the connecting side's endpoint to the listener.
fn connect(service: &mut Service, client: usize, mut message: Message) {
    let Some(path) = path_of(&message) else {
        return fail(service, client, &message, Error::InvalidArgument);
    };
    if message.handles.is_empty() {
        return fail(service, client, &message, Error::InvalidArgument);
    }
    let Some(socket) = service.sockets.iter().find(|socket| socket.path == path) else {
        return fail(service, client, &message, Error::NotFound);
    };
    let mut connection = Message::new(proto::FS_SOCKET_CONNECTION).with_handle(message.handles.remove(0));
    // Never wait on a listener: a full backlog refuses the connection.
    connection.flags = MessageFlags::NON_BLOCKING;
    match socket.listener.send(connection) {
        Ok(()) => succeed(service, client, &message, Message::new(proto::reply_kind(proto::FS_CONNECT))),
        Err(Error::ShouldWait) | Err(Error::ShouldRetry) => fail(service, client, &message, Error::ShouldRetry),
        Err(_) => fail(service, client, &message, Error::PeerClosed),
    }
}

/// Whether nobody holds the other end of `channel` any more.
fn peer_gone(channel: &Channel) -> bool {
    channel.handle().wait(Signals::PEER_CLOSED, 1).is_ok_and(|seen| seen.contains(Signals::PEER_CLOSED))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The path a request names, as text.
fn path_of(message: &Message) -> Option<String> {
    let text = core::str::from_utf8(&message.payload).ok()?;
    Some(String::from(text.trim()))
}

/// Find an open node, refusing one that belongs to another client.
fn find_open(service: &Service, client: usize, node: u64) -> Option<usize> {
    service.open.iter().position(|open| open.id == node && open.client == client)
}

fn succeed(service: &Service, client: usize, request: &Message, reply: Message) {
    // A reply that cannot be sent (too big for a message) must still answer
    // the call, or the caller waits forever.
    if service.clients[client].reply(request, reply).is_err() {
        fail(service, client, request, Error::NoSpace);
    }
}

fn fail(service: &Service, client: usize, request: &Message, status: Error) {
    let mut reply = Message::new(proto::reply_kind(request.kind));
    reply.flags = MessageFlags::ERROR;
    reply.payload = Vec::from(proto::encode_error(status));
    let _ = service.clients[client].reply(request, reply);
}

/// Append a decimal number. `core::fmt` would do this, and pulling in its
/// machinery for one field in a listing is most of a kilobyte of code.
fn write_number(out: &mut String, mut value: u64) {
    if value == 0 {
        out.push('0');
        return;
    }
    let mut digits = [0u8; 20];
    let mut length = 0;
    while value > 0 {
        digits[length] = b'0' + (value % 10) as u8;
        value /= 10;
        length += 1;
    }
    for index in (0..length).rev() {
        out.push(digits[index] as char);
    }
}
