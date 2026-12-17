//! `httpd` -- serve the documentation (or any directory) over HTTP from the
//! running system.
//!
//! ```text
//!   httpd                    /system/docs on port 80
//!   httpd 8080               another port
//!   httpd 8080 /home         another directory
//! ```
//!
//! HTTP/1.0, `GET` and `HEAD` only, one connection at a time, closed after
//! each answer. A directory gets an index; a Markdown file is rendered to
//! plain HTML (add `?raw` for the text); anything else goes out with a type
//! guessed from its extension. Paths with `..` are refused, so nothing
//! outside the root is reachable through it. Under QEMU, forward a host port
//! to reach it: `-netdev user,id=net0,hostfwd=tcp::8080-:80`.
//!
//! It is a native program: it speaks the net and fs protocols directly, with
//! no libc, which is also what makes it a test of listening sockets that
//! does not go through liblx.

#![no_std]
#![no_main]

extern crate alloc;

mod markdown;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use libnode::abi::message::MessageFlags;
use libnode::abi::proto;
use libnode::{println, Channel, Env, Error, Message};
use net::{socket_kind, status, Received, SocketClient};

const DEFAULT_PORT: u16 = 80;
const DEFAULT_ROOT: &str = "/system/docs";
/// Largest request head read; anything longer is answered 431.
const MAX_REQUEST: usize = 8 * 1024;
/// Largest file served.
const MAX_FILE: u64 = 16 * 1024 * 1024;
/// How long a client gets to send its request.
const REQUEST_TIMEOUT_MS: u32 = 5_000;

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

fn run(mut env: Env) -> i32 {
    let args: Vec<String> = env.args().iter().skip(1).cloned().collect();
    let port = match args.first().map(|text| text.parse::<u16>()) {
        None => DEFAULT_PORT,
        Some(Ok(port)) if port != 0 => port,
        _ => {
            println!("usage: httpd [port] [directory]");
            return 2;
        }
    };
    let root = String::from(args.get(1).map(String::as_str).unwrap_or(DEFAULT_ROOT).trim_end_matches('/'));

    // The shell's session: console, files, then display, audio and network
    // as granted, the network last.
    let extras = env.extras().len();
    if extras < 3 {
        println!("httpd: needs the filesystem and the network");
        return 1;
    }
    let net_handle = env.take_extra(extras - 1);
    let files = env.take_extra(1).map(Channel::from_handle);
    let (Some(net_handle), Some(files)) = (net_handle, files) else {
        println!("httpd: needs the filesystem and the network");
        return 1;
    };
    let client = SocketClient::from_channel(Channel::from_handle(net_handle));
    let Ok(info) = client.info() else {
        println!("httpd: the network service did not answer");
        return 1;
    };

    let listener = match client.open(socket_kind::TCP, port) {
        Ok(id) => id,
        Err(error) => {
            println!("httpd: no socket ({error:?})");
            return 1;
        }
    };
    match client.listen(listener, net::stack::MAX_BACKLOG as u8) {
        Ok(status::OK) => {}
        Ok(_) => {
            println!("httpd: port {port} is already in use");
            return 1;
        }
        Err(error) => {
            println!("httpd: listen failed ({error:?})");
            return 1;
        }
    }
    let a = info.config.address;
    println!("httpd: serving {root} at http://{}.{}.{}.{}:{port}/", a[0], a[1], a[2], a[3]);

    loop {
        let (connection, peer, peer_port) = match client.accept(listener, u32::MAX) {
            Ok(Some(accepted)) => accepted,
            Ok(None) => continue,
            Err(error) => {
                println!("httpd: accept failed ({error:?})");
                return 1;
            }
        };
        let (code, path) = serve(&client, &files, &root, connection);
        println!("httpd: {}.{}.{}.{}:{peer_port} {path} {code}", peer[0], peer[1], peer[2], peer[3]);
        let _ = client.shutdown(connection, 1);
        let _ = client.close(connection);
    }
}

/// Answer one connection; the status code and the path, for the log.
fn serve(client: &SocketClient, files: &Channel, root: &str, connection: u32) -> (u16, String) {
    let Some(head) = read_head(client, connection) else {
        return (0, String::from("(no request)"));
    };
    let line = head.lines().next().unwrap_or("");
    let mut words = line.split(' ');
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let target = String::from(target);
    if method != "GET" && method != "HEAD" {
        respond(client, connection, 405, "text/plain", b"only GET and HEAD\n", false);
        return (405, target);
    }
    let head_only = method == "HEAD";
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let path = percent_decode(path);
    if !path.starts_with('/') || path.split('/').any(|part| part == "..") {
        respond(client, connection, 400, "text/plain", b"bad path\n", head_only);
        return (400, target);
    }
    let full = format!("{root}{}", path.trim_end_matches('/'));
    let full = if full.is_empty() { String::from("/") } else { full };

    if let Some(listing) = list(files, &full) {
        let page = index_page(&path, &listing);
        respond(client, connection, 200, "text/html; charset=utf-8", page.as_bytes(), head_only);
        return (200, target);
    }
    match read_file(files, &full) {
        Ok(bytes) => {
            let markdown = path.ends_with(".md") && query != "raw";
            if markdown {
                let text = String::from_utf8_lossy(&bytes);
                let page = markdown::page(&path, &text);
                respond(client, connection, 200, "text/html; charset=utf-8", page.as_bytes(), head_only);
            } else {
                respond(client, connection, 200, content_type(&path), &bytes, head_only);
            }
            (200, target)
        }
        Err(Error::NotFound) => {
            respond(client, connection, 404, "text/plain", b"not found\n", head_only);
            (404, target)
        }
        Err(_) => {
            respond(client, connection, 500, "text/plain", b"could not read it\n", head_only);
            (500, target)
        }
    }
}

/// The request line and headers, up to the blank line.
fn read_head(client: &SocketClient, connection: u32) -> Option<String> {
    let mut head: Vec<u8> = Vec::new();
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && !head.windows(2).any(|w| w == b"\n\n") {
        if head.len() > MAX_REQUEST {
            respond(client, connection, 431, "text/plain", b"request too large\n", false);
            return None;
        }
        match client.receive(connection, 2048, REQUEST_TIMEOUT_MS).ok()? {
            Received::Data { bytes, .. } if !bytes.is_empty() => head.extend_from_slice(&bytes),
            _ => break,
        }
    }
    if head.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

fn respond(client: &SocketClient, connection: u32, code: u16, kind: &str, body: &[u8], head_only: bool) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.0 {code} {reason}\r\nServer: NodeOS httpd\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    send_all(client, connection, header.as_bytes());
    if !head_only {
        send_all(client, connection, body);
    }
}

/// Send everything, waiting for room in the connection's buffer.
fn send_all(client: &SocketClient, connection: u32, mut data: &[u8]) {
    while !data.is_empty() {
        let chunk = &data[..data.len().min(16 * 1024)];
        match client.send(connection, chunk) {
            Ok((status::OK, sent)) if sent > 0 => data = &data[sent..],
            Ok((status::OK | status::AGAIN, _)) => {
                // Full: wait until the peer has taken some.
                if client.poll(&[(connection, net::ready::WRITE)], 10_000).is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

fn call(files: &Channel, request: Message, capacity: usize) -> Result<Message, Error> {
    let reply = files.call_with(request, capacity, 0)?;
    if reply.flags.contains(MessageFlags::ERROR) {
        return Err(proto::decode_error(&reply.payload).unwrap_or(Error::BadState));
    }
    Ok(reply)
}

/// A directory's entries, `(name, is_directory)`, or `None` if `path` is not one.
fn list(files: &Channel, path: &str) -> Option<Vec<(String, bool)>> {
    let stat = call(files, Message::new(proto::FS_STAT).with_payload(path.as_bytes()), 256).ok()?;
    let stat = proto::decode::<proto::FsStat>(&stat.payload)?;
    if stat.kind != proto::fs_kind::DIRECTORY {
        return None;
    }
    let reply = call(files, Message::new(proto::FS_LIST).with_payload(path.as_bytes()), 64 * 1024).ok()?;
    let mut entries: Vec<(String, bool)> = reply
        .payload
        .split(|b| *b == 0)
        .filter_map(|record| {
            let text = core::str::from_utf8(record).ok()?;
            let mut fields = text.split('\t');
            let name = fields.next().filter(|name| !name.is_empty())?;
            Some((String::from(name), fields.next() == Some("d")))
        })
        .collect();
    entries.sort();
    Some(entries)
}

fn read_file(files: &Channel, path: &str) -> Result<Vec<u8>, Error> {
    let reply = call(files, Message::new(proto::FS_OPEN).with_payload(path.as_bytes()), 256)?;
    let node = proto::decode::<proto::FsOpenReply>(&reply.payload).ok_or(Error::BadState)?;
    let result = (|| {
        if node.size > MAX_FILE {
            return Err(Error::LimitExceeded);
        }
        let mut out = Vec::with_capacity(node.size as usize);
        while (out.len() as u64) < node.size {
            let request = proto::Encoded::new(proto::FsReadRequest {
                node: node.node,
                offset: out.len() as u64,
                length: 32768,
                _reserved: 0,
            });
            let reply = call(files, Message::new(proto::FS_READ).with_payload(request.bytes()), 32768)?;
            if reply.payload.is_empty() {
                break;
            }
            out.extend_from_slice(&reply.payload);
        }
        Ok(out)
    })();
    let close = proto::Encoded::new(proto::FsCloseRequest { node: node.node });
    let _ = call(files, Message::new(proto::FS_CLOSE).with_payload(close.bytes()), 64);
    result
}

fn index_page(path: &str, entries: &[(String, bool)]) -> String {
    let base = if path.ends_with('/') { String::from(path) } else { format!("{path}/") };
    let mut body = format!("<h1>Index of {}</h1>\n<ul>\n", markdown::escape(&base));
    if base != "/" {
        body.push_str("<li><a href=\"../\">../</a></li>\n");
    }
    for (name, directory) in entries {
        let slash = if *directory { "/" } else { "" };
        let name = markdown::escape(name);
        body.push_str(&format!("<li><a href=\"{base}{name}{slash}\">{name}{slash}</a></li>\n"));
    }
    body.push_str("</ul>\n");
    markdown::wrap(&base, &body)
}

fn content_type(path: &str) -> &'static str {
    let extension = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "txt" | "c" | "h" | "rs" | "sh" | "lua" | "cfg" => "text/plain; charset=utf-8",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = core::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
