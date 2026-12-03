//! A Wayland compositor for one client: the program it runs in.
//!
//! A Linux program that draws through Wayland (SDL's Wayland backend, Mesa's
//! EGL) connects to `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`. On NodeOS that
//! socket is a liblx Unix socket whose other end is this module
//! (`unix.rs`), and the program is full-screen, so there is one client and
//! one window. Requests are handled as the client writes them, on its own
//! thread, and the answers are queued for it to read: there is no compositor
//! thread and no other process.
//!
//! What it implements is the subset `tools/wl-headless` proved enough for
//! SDL and Mesa on Linux (docs/hoi4-census.md): `wl_compositor`, `wl_shm`
//! (pools are `memfd`s, mapped here too), `xdg_wm_base` with one
//! full-screen toplevel, `wl_seat` with a keyboard and a pointer, and
//! `wl_output`. A committed buffer is copied into a NodeOS display surface
//! (the same `0x00RRGGBB` pixels) and published with `WM_COMMIT`, whose reply
//! paces the client to the screen; then the buffer is released and the frame
//! callbacks fire.
//!
//! Input comes from the display broker as `WM_EVENT`s on the same channel.
//! They are collected whenever the client looks at its socket (`pump`, from
//! `unix.rs`) and become `wl_keyboard` and `wl_pointer` events: keys as evdev
//! codes (the keymap is xkb's evdev one), the pointer in screen coordinates,
//! which are the surface's. The cursor the client sets is drawn over its
//! frames here, as a compositor's hardware cursor would be.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use libnode::abi::proto;
use libnode::sync::SpinLock;
use libnode::{Channel, Handle, HandleValue, Message};
use nodeos_abi::types::{MapFlags, MapWindow};
use nodeos_abi::Syscall;

use crate::fs::{Entry, Object};
use crate::unix;

/// Log every request (set by `LX_WL_TRACE` in the environment).
pub static TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The display connection the shell gave this program (`start.rs`).
static DISPLAY: AtomicU32 = AtomicU32::new(0);

pub fn set_display(handle: u32) {
    DISPLAY.store(handle, Ordering::Relaxed);
}

/// The globals offered: name (index + 1), interface, version.
const GLOBALS: &[(&str, u32)] = &[("wl_compositor", 4), ("wl_shm", 1), ("xdg_wm_base", 3), ("wl_seat", 5), ("wl_output", 3)];

enum Obj {
    Display,
    Registry,
    Callback,
    Compositor,
    Region,
    Surface(Surface),
    Shm,
    Pool(Pool),
    Buffer(Buffer),
    WmBase,
    Positioner,
    XdgSurface(u32),
    Toplevel,
    Popup,
    Seat,
    Keyboard,
    Pointer,
    Touch,
    Output,
}

#[derive(Default)]
struct Surface {
    /// The surface is the pointer's cursor image (`wl_pointer.set_cursor`).
    cursor: bool,
    buffer: Option<u32>,
    attached: bool,
    frames: Vec<u32>,
    toplevel: bool,
    xdg: u32,
    configured: bool,
}

/// A pool's memory, mapped here. Buffers share it: a client may destroy
/// the pool (or resize it, which maps it anew) and keep drawing into the
/// buffers it made, so the mapping lives as long as any of them.
struct PoolMap {
    base: u64,
    size: u64,
    /// The memfd, kept so its object outlives the client's descriptor.
    fd: Entry,
}

impl Drop for PoolMap {
    fn drop(&mut self) {
        unmap(self.base, self.size);
    }
}

struct Pool {
    map: Arc<PoolMap>,
}

struct Buffer {
    pool: Arc<PoolMap>,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
}

struct Screen {
    surface: u32,
    base: u64,
    width: u32,
    height: u32,
    pitch: u32,
}

struct Compositor {
    channel: Arc<SpinLock<unix::Channel>>,
    objects: BTreeMap<u32, Obj>,
    /// Bytes of a request not yet complete.
    partial: Vec<u8>,
    fds: Vec<Entry>,
    serial: u32,
    screen: Option<Screen>,
    output: u32,
    input: Input,
}

/// The seat's state: who has been told the focus is theirs, and where the
/// pointer is.
#[derive(Default)]
struct Input {
    keyboards: Vec<u32>,
    pointers: Vec<u32>,
    /// The toplevel's surface, once configured: what keys and the pointer
    /// are for.
    surface: u32,
    /// Whether the display broker has this program in front.
    focused: bool,
    /// Whether `enter` has gone to the keyboards and pointers.
    entered: bool,
    x: i32,
    y: i32,
    /// The version the client bound `wl_seat` at, which its keyboards and
    /// pointers have: `wl_pointer.frame` is version 5, `repeat_info` 4.
    seat_version: u32,
    /// xkb modifier mask last sent.
    modifiers: u32,
    cursor: Option<Cursor>,
}

/// The cursor image, copied out of the client's buffer, and the screen
/// pixels it covers, so it can move without a new frame.
struct Cursor {
    surface: u32,
    hot_x: i32,
    hot_y: i32,
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    /// Where it is drawn now (top-left), and what was there before.
    drawn: Option<(i32, i32)>,
    under: Vec<u32>,
}

static STATE: SpinLock<Option<Compositor>> = SpinLock::new(None);

/// A client connects (`connect` to the Wayland path). One at a time.
pub fn connect(channel: Arc<SpinLock<unix::Channel>>) -> bool {
    let mut state = STATE.lock();
    if state.is_some() {
        return false;
    }
    let mut objects = BTreeMap::new();
    objects.insert(1, Obj::Display);
    *state = Some(Compositor {
        channel,
        objects,
        partial: Vec::new(),
        fds: Vec::new(),
        serial: 1,
        screen: None,
        output: 0,
        input: Input { focused: true, ..Default::default() },
    });
    libnode::println!("lx: wl: client connected");
    true
}

/// The client closed its socket.
pub fn disconnect() {
    let gone = STATE.lock().take();
    if gone.is_some() {
        libnode::println!("lx: wl: client gone after {} frames", FRAMES.load(Ordering::Relaxed));
    }
    if let Some(compositor) = gone {
        if let Some(screen) = &compositor.screen {
            let display = display_channel();
            let request = proto::Encoded::new(proto::WmSurfaceRef { surface: screen.surface, _reserved: 0 });
            let _ = display.call_with(Message::new(proto::WM_DESTROY_SURFACE).with_payload(request.bytes()), 64, 0);
        }
    }
}

fn display_channel() -> core::mem::ManuallyDrop<Channel> {
    core::mem::ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(DISPLAY.load(Ordering::Relaxed)))))
}

/// Answer everything the client has sent so far.
pub fn dispatch() {
    let mut state = STATE.lock();
    let Some(compositor) = state.as_mut() else { return };
    {
        let mut channel = compositor.channel.lock();
        compositor.partial.extend(channel.queues[1].data.drain(..));
        compositor.fds.extend(channel.queues[1].fds.drain(..));
    }
    let mut out = Events::default();
    let mut at = 0;
    while compositor.partial.len() - at >= 8 {
        let word = |i: usize| u32::from_le_bytes(compositor.partial[at + i..at + i + 4].try_into().unwrap());
        let (object, header) = (word(0), word(4));
        let (size, opcode) = ((header >> 16) as usize, (header & 0xffff) as u16);
        if size < 8 || compositor.partial.len() - at < size {
            break;
        }
        let args: Vec<u8> = compositor.partial[at + 8..at + size].to_vec();
        at += size;
        if TRACE.load(Ordering::Relaxed) {
            libnode::println!("lx: wl: request {object}.{opcode} ({} bytes)", size - 8);
        }
        request(compositor, &mut out, object, opcode, &args);
    }
    compositor.partial.drain(..at);
    let mut channel = compositor.channel.lock();
    channel.queues[0].data.extend(out.data);
    channel.queues[0].fds.extend(out.fds);
}

/// Turn the input the display broker has sent into events for the client.
/// Called when the client looks at its socket.
pub fn pump() {
    if DISPLAY.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut state = STATE.lock();
    let Some(c) = state.as_mut() else { return };
    if c.screen.is_none() {
        return;
    }
    let display = display_channel();
    let mut out = Events::default();
    let mut moved = false;
    while let Ok(message) = display.receive_with(64, 1, true) {
        if message.kind != proto::WM_EVENT {
            continue;
        }
        let Some(event) = proto::decode::<proto::WmEvent>(&message.payload) else { continue };
        input_event(c, &mut out, &event, &mut moved);
    }
    if moved {
        move_cursor(c);
    }
    if !out.data.is_empty() {
        let mut channel = c.channel.lock();
        channel.queues[0].data.extend(out.data);
    }
}

// ---------------------------------------------------------------------------
// The wire format
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Events {
    data: Vec<u8>,
    fds: Vec<Entry>,
}

enum Arg<'a> {
    U(u32),
    I(i32),
    S(&'a str),
    A(&'a [u8]),
}

impl Events {
    fn send(&mut self, object: u32, opcode: u16, args: &[Arg]) {
        let mut body = Vec::new();
        for arg in args {
            match arg {
                Arg::U(v) => body.extend_from_slice(&v.to_le_bytes()),
                Arg::I(v) => body.extend_from_slice(&v.to_le_bytes()),
                Arg::S(s) => {
                    body.extend_from_slice(&(s.len() as u32 + 1).to_le_bytes());
                    body.extend_from_slice(s.as_bytes());
                    body.push(0);
                    while body.len() % 4 != 0 {
                        body.push(0);
                    }
                }
                Arg::A(a) => {
                    body.extend_from_slice(&(a.len() as u32).to_le_bytes());
                    body.extend_from_slice(a);
                    while body.len() % 4 != 0 {
                        body.push(0);
                    }
                }
            }
        }
        let size = 8 + body.len() as u32;
        self.data.extend_from_slice(&object.to_le_bytes());
        self.data.extend_from_slice(&((size << 16) | opcode as u32).to_le_bytes());
        self.data.extend_from_slice(&body);
    }

    fn delete_id(&mut self, id: u32) {
        self.send(1, 1, &[Arg::U(id)]);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn u(&mut self) -> u32 {
        let v = self.bytes.get(self.at..self.at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
        self.at += 4;
        v
    }
    fn i(&mut self) -> i32 {
        self.u() as i32
    }
    fn s(&mut self) -> &'a str {
        let len = self.u() as usize;
        let text = self.bytes.get(self.at..self.at + len.saturating_sub(1)).unwrap_or(&[]);
        self.at += len.div_ceil(4) * 4;
        core::str::from_utf8(text).unwrap_or("")
    }
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

fn request(c: &mut Compositor, out: &mut Events, object: u32, opcode: u16, args: &[u8]) {
    let mut r = Reader { bytes: args, at: 0 };
    let Some(kind) = c.objects.get(&object) else { return };
    // Requests that destroy their object: opcode 0 on most interfaces.
    let destroys = match kind {
        Obj::Region | Obj::Surface(_) | Obj::Buffer(_) | Obj::WmBase | Obj::Positioner | Obj::XdgSurface(_)
        | Obj::Toplevel | Obj::Popup | Obj::Keyboard | Obj::Touch | Obj::Output => opcode == 0,
        Obj::Pool(_) => opcode == 1,
        Obj::Pointer => opcode == 1,
        Obj::Seat => opcode == 3,
        _ => false,
    };
    if destroys {
        c.objects.remove(&object);
        c.input.keyboards.retain(|id| *id != object);
        c.input.pointers.retain(|id| *id != object);
        if c.input.cursor.as_ref().is_some_and(|cursor| cursor.surface == object) {
            hide_cursor(c);
            c.input.cursor = None;
        }
        out.delete_id(object);
        return;
    }
    match (kind, opcode) {
        (Obj::Display, 0) => {
            // sync: answer at once.
            let id = r.u();
            out.send(id, 0, &[Arg::U(c.serial)]);
            out.delete_id(id);
        }
        (Obj::Display, 1) => {
            let id = r.u();
            c.objects.insert(id, Obj::Registry);
            for (index, (name, version)) in GLOBALS.iter().enumerate() {
                out.send(id, 0, &[Arg::U(index as u32 + 1), Arg::S(name), Arg::U(*version)]);
            }
        }
        (Obj::Registry, 0) => {
            let (name, _interface, version, id) = (r.u(), r.s(), r.u(), r.u());
            bind(c, out, name, version, id);
        }
        (Obj::Compositor, 0) => {
            c.objects.insert(r.u(), Obj::Surface(Surface::default()));
        }
        (Obj::Compositor, 1) => {
            c.objects.insert(r.u(), Obj::Region);
        }
        (Obj::Surface(_), 1) => {
            let (buffer, _x, _y) = (r.u(), r.i(), r.i());
            if let Some(Obj::Surface(s)) = c.objects.get_mut(&object) {
                s.buffer = (buffer != 0).then_some(buffer);
                s.attached = true;
            }
        }
        (Obj::Surface(_), 3) => {
            let id = r.u();
            c.objects.insert(id, Obj::Callback);
            if let Some(Obj::Surface(s)) = c.objects.get_mut(&object) {
                s.frames.push(id);
            }
        }
        (Obj::Surface(_), 6) => commit(c, out, object),
        (Obj::Shm, 0) => {
            let (id, size) = (r.u(), r.i());
            let fd = if c.fds.is_empty() { None } else { Some(c.fds.remove(0)) };
            if let Some(fd) = fd {
                if let Some(base) = map_fd(&fd, size as u64) {
                    c.objects.insert(id, Obj::Pool(Pool { map: Arc::new(PoolMap { base, size: size as u64, fd }) }));
                }
            }
        }
        (Obj::Pool(_), 0) => {
            let (id, offset, width, height, stride, _format) = (r.u(), r.i(), r.i(), r.i(), r.i(), r.u());
            let Some(Obj::Pool(pool)) = c.objects.get(&object) else { return };
            let pool = pool.map.clone();
            c.objects.insert(
                id,
                Obj::Buffer(Buffer {
                    pool,
                    offset: offset as u32,
                    width: width as u32,
                    height: height as u32,
                    stride: stride as u32,
                }),
            );
        }
        (Obj::Pool(_), 2) => {
            let size = r.i() as u64;
            if let Some(Obj::Pool(pool)) = c.objects.get_mut(&object) {
                if let Some(base) = map_fd(&pool.map.fd, size) {
                    let fd = pool.map.fd.clone();
                    pool.map = Arc::new(PoolMap { base, size, fd });
                }
            }
        }
        (Obj::WmBase, 1) => {
            c.objects.insert(r.u(), Obj::Positioner);
        }
        (Obj::WmBase, 2) => {
            let (id, surface) = (r.u(), r.u());
            c.objects.insert(id, Obj::XdgSurface(surface));
            if let Some(Obj::Surface(s)) = c.objects.get_mut(&surface) {
                s.xdg = id;
            }
        }
        (Obj::XdgSurface(surface), 1) => {
            let (surface, id) = (*surface, r.u());
            c.objects.insert(id, Obj::Toplevel);
            if let Some(Obj::Surface(s)) = c.objects.get_mut(&surface) {
                s.toplevel = true;
            }
            TOPLEVEL.store(id, Ordering::Relaxed);
        }
        (Obj::XdgSurface(_), 2) => {
            // No popups for a full-screen program: dismiss at once.
            let id = r.u();
            c.objects.insert(id, Obj::Popup);
            out.send(id, 1, &[]);
        }
        (Obj::Seat, 0) => {
            let id = r.u();
            c.objects.insert(id, Obj::Pointer);
            c.input.pointers.push(id);
            if c.input.entered {
                c.serial += 1;
                pointer_enter(out, id, c.serial, &c.input);
            }
        }
        (Obj::Seat, 1) => {
            let id = r.u();
            c.objects.insert(id, Obj::Keyboard);
            c.input.keyboards.push(id);
            keymap(out, id, c.input.seat_version);
            if c.input.entered {
                c.serial += 1;
                keyboard_enter(out, id, c.serial, c.input.surface, c.input.modifiers);
            }
        }
        (Obj::Pointer, 0) => {
            // set_cursor: a surface becomes the cursor, or none is shown.
            let (_serial, surface, hot_x, hot_y) = (r.u(), r.u(), r.i(), r.i());
            set_cursor(c, surface, hot_x, hot_y);
        }
        (Obj::Seat, 2) => {
            c.objects.insert(r.u(), Obj::Touch);
        }
        // Everything else (damage, regions, titles, acks, pongs, cursors)
        // changes nothing a full-screen single-window display shows.
        _ => {}
    }
}

/// The id of the toplevel, for configure events.
static TOPLEVEL: AtomicU32 = AtomicU32::new(0);

fn bind(c: &mut Compositor, out: &mut Events, name: u32, version: u32, id: u32) {
    match name {
        1 => {
            c.objects.insert(id, Obj::Compositor);
        }
        2 => {
            c.objects.insert(id, Obj::Shm);
            out.send(id, 0, &[Arg::U(0)]); // ARGB8888
            out.send(id, 0, &[Arg::U(1)]); // XRGB8888
        }
        3 => {
            c.objects.insert(id, Obj::WmBase);
        }
        4 => {
            c.objects.insert(id, Obj::Seat);
            c.input.seat_version = version;
            out.send(id, 0, &[Arg::U(3)]); // pointer | keyboard
            out.send(id, 1, &[Arg::S("seat0")]);
        }
        5 => {
            c.objects.insert(id, Obj::Output);
            c.output = id;
            let (width, height) = screen_size(c);
            out.send(
                id,
                0,
                &[Arg::I(0), Arg::I(0), Arg::I(520), Arg::I(290), Arg::I(0), Arg::S("NodeOS"), Arg::S("display"), Arg::I(0)],
            );
            out.send(id, 1, &[Arg::U(3), Arg::I(width as i32), Arg::I(height as i32), Arg::I(60000)]);
            out.send(id, 3, &[Arg::I(1)]);
            out.send(id, 2, &[]);
        }
        _ => {}
    }
}

/// Frames presented, for `LX_STATS`.
pub static PRESENTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn commit(c: &mut Compositor, out: &mut Events, surface: u32) {
    let Some(Obj::Surface(s)) = c.objects.get_mut(&surface) else { return };
    let toplevel = s.toplevel;
    if s.toplevel && !s.configured {
        // xdg-shell: the first commit asks for a configure. One full-screen,
        // activated toplevel the size of the screen.
        s.configured = true;
        let xdg = s.xdg;
        let (width, height) = screen_size(c);
        let states: Vec<u8> = [2u32, 4].iter().flat_map(|v| v.to_le_bytes()).collect();
        out.send(TOPLEVEL.load(Ordering::Relaxed), 0, &[Arg::I(width as i32), Arg::I(height as i32), Arg::A(&states)]);
        c.serial += 1;
        out.send(xdg, 0, &[Arg::U(c.serial)]);
        if c.output != 0 {
            out.send(surface, 0, &[Arg::U(c.output)]);
        }
    }
    if toplevel && c.input.surface == 0 {
        c.input.surface = surface;
        enter(c, out);
    }
    let Some(Obj::Surface(s)) = c.objects.get_mut(&surface) else { return };
    let buffer = if s.attached { s.buffer } else { None };
    s.attached = false;
    let cursor = s.cursor;
    let frames = core::mem::take(&mut s.frames);
    if let Some(buffer) = buffer {
        if cursor {
            cursor_image(c, surface, buffer);
            move_cursor(c);
        } else if toplevel {
            present(c, buffer);
            PRESENTS.fetch_add(1, Ordering::Relaxed);
        }
        // Any other surface (a cursor image before `set_cursor` names it)
        // keeps its buffer for when it gets a role.
        out.send(buffer, 0, &[]); // wl_buffer.release
    }
    let now = (libnode::clock_ns() / 1_000_000) as u32;
    for id in frames {
        out.send(id, 0, &[Arg::U(now)]);
        c.objects.remove(&id);
        out.delete_id(id);
    }
}

// ---------------------------------------------------------------------------
// The screen
// ---------------------------------------------------------------------------

fn screen_size(c: &mut Compositor) -> (u32, u32) {
    ensure_screen(c);
    c.screen.as_ref().map_or((1280, 720), |s| (s.width, s.height))
}

/// Create the NodeOS display surface, the size of the screen.
fn ensure_screen(c: &mut Compositor) {
    if c.screen.is_some() || DISPLAY.load(Ordering::Relaxed) == 0 {
        return;
    }
    let display = display_channel();
    let request = proto::Encoded::new(proto::WmCreateSurface { width: 8192, height: 8192, flags: 0, _reserved: 0 });
    let Ok(reply) = display.call_with(Message::new(proto::WM_CREATE_SURFACE).with_payload(request.bytes()), 256, 4) else {
        return;
    };
    let Some(info) = proto::decode::<proto::WmSurfaceInfo>(&reply.payload) else { return };
    let Some(vmo) = reply.handles.into_iter().next() else { return };
    let encoded = MapFlags::READ.or(MapFlags::WRITE).0 as u64 | ((MapWindow::Heap as u64) << 16);
    // SAFETY: scalar arguments; the reply's memory object is the surface.
    let raw = unsafe { libnode::sys::syscall6(Syscall::MemoryMap, 0, vmo.raw().0 as u64, 0, info.size, encoded, 0) };
    let Ok(base) = libnode::sys::status(raw) else { return };
    core::mem::forget(vmo);
    libnode::println!("lx: wl: screen {}x{}", info.width, info.height);
    c.screen = Some(Screen { surface: info.surface, base: base as u64, width: info.width, height: info.height, pitch: info.pitch });
    // The broker's first event says the surface is in front and where the
    // pointer is: take it now, before anything is told to `enter`.
    while let Ok(message) = display.receive_with(64, 1, true) {
        let Some(event) = proto::decode::<proto::WmEvent>(&message.payload) else { continue };
        if message.kind == proto::WM_EVENT && event.kind == proto::wm_event::FOCUS_IN {
            (c.input.focused, c.input.x, c.input.y) = (true, event.x, event.y);
        }
    }
}

/// Copy a buffer to the screen and publish it.
fn present(c: &mut Compositor, buffer: u32) {
    ensure_screen(c);
    let Some(Obj::Buffer(b)) = c.objects.get(&buffer) else { return };
    let pool = &b.pool;
    let Some(screen) = &c.screen else { return };
    let rows = b.height.min(screen.height) as u64;
    let bytes = (b.width.min(screen.width) * 4) as usize;
    for y in 0..rows {
        let from = pool.base + b.offset as u64 + y * b.stride as u64;
        if from + bytes as u64 > pool.base + pool.size {
            break;
        }
        // SAFETY: both rows lie inside their mappings (checked against the
        // pool's size; the screen's by its geometry).
        unsafe {
            core::ptr::copy_nonoverlapping(
                from as *const u8,
                (screen.base + y * screen.pitch as u64) as *mut u8,
                bytes,
            )
        };
    }
    let (w, h) = (b.width.min(screen.width), rows as u32);
    // The frame replaced whatever was under the cursor: draw it afresh.
    if let Some(cursor) = &mut c.input.cursor {
        cursor.drawn = None;
    }
    draw_cursor(c);
    commit_screen(c, 0, 0, w, h);
    FRAMES.fetch_add(1, Ordering::Relaxed);
}

/// Publish a rectangle of the screen surface.
fn commit_screen(c: &Compositor, x: u32, y: u32, w: u32, h: u32) {
    let Some(screen) = &c.screen else { return };
    let damage = proto::Encoded::new(proto::WmDamage { surface: screen.surface, x, y, w, h, _reserved: 0 });
    let display = display_channel();
    let _ = display.call_with(Message::new(proto::WM_COMMIT).with_payload(damage.bytes()), 64, 0);
}

/// Frames shown, for the log line at exit.
pub static FRAMES: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

const POINTER_FRAME_VERSION: u32 = 5;

fn input_event(c: &mut Compositor, out: &mut Events, event: &proto::WmEvent, moved: &mut bool) {
    use proto::{wm_button, wm_event};
    let time = (libnode::clock_ns() / 1_000_000) as u32;
    match event.kind {
        wm_event::KEY if c.input.entered => {
            let key = evdev_key(event.scancode, event.extended != 0);
            if key == 0 {
                return;
            }
            c.serial += 1;
            for &keyboard in &c.input.keyboards {
                out.send(keyboard, 3, &[Arg::U(c.serial), Arg::U(time), Arg::U(key), Arg::U(event.pressed as u32)]);
            }
            let modifiers = xkb_modifiers(event.modifiers);
            if modifiers != c.input.modifiers {
                c.input.modifiers = modifiers;
                c.serial += 1;
                for &keyboard in &c.input.keyboards {
                    out.send(keyboard, 4, &[Arg::U(c.serial), Arg::U(modifiers), Arg::U(0), Arg::U(0), Arg::U(0)]);
                }
            }
        }
        wm_event::POINTER_MOTION => {
            (c.input.x, c.input.y) = (event.x, event.y);
            *moved = true;
            if c.input.entered {
                for &pointer in &c.input.pointers {
                    out.send(pointer, 2, &[Arg::U(time), Arg::I(event.x * 256), Arg::I(event.y * 256)]);
                    pointer_frame(out, pointer, c.input.seat_version);
                }
            }
        }
        wm_event::POINTER_BUTTON if c.input.entered => {
            // Linux's BTN_LEFT, BTN_RIGHT, BTN_MIDDLE.
            let button = match event.button {
                wm_button::LEFT => 0x110,
                wm_button::RIGHT => 0x111,
                wm_button::MIDDLE => 0x112,
                _ => return,
            };
            c.serial += 1;
            for &pointer in &c.input.pointers {
                out.send(pointer, 3, &[Arg::U(c.serial), Arg::U(time), Arg::U(button), Arg::U(event.pressed as u32)]);
                pointer_frame(out, pointer, c.input.seat_version);
            }
        }
        wm_event::FOCUS_IN => {
            (c.input.focused, c.input.x, c.input.y) = (true, event.x, event.y);
            enter(c, out);
        }
        wm_event::FOCUS_OUT => {
            leave(c, out);
            c.input.focused = false;
        }
        wm_event::CLOSE => {
            let toplevel = TOPLEVEL.load(Ordering::Relaxed);
            if toplevel != 0 {
                out.send(toplevel, 1, &[]); // xdg_toplevel.close
            }
        }
        _ => {}
    }
}

/// The toplevel has the keyboard and the pointer: tell every keyboard and
/// pointer, once it is configured and the program is in front.
fn enter(c: &mut Compositor, out: &mut Events) {
    if c.input.entered || !c.input.focused || c.input.surface == 0 {
        return;
    }
    c.input.entered = true;
    c.serial += 1;
    for &keyboard in &c.input.keyboards {
        keyboard_enter(out, keyboard, c.serial, c.input.surface, c.input.modifiers);
    }
    for &pointer in &c.input.pointers {
        pointer_enter(out, pointer, c.serial, &c.input);
    }
}

fn leave(c: &mut Compositor, out: &mut Events) {
    if !c.input.entered {
        return;
    }
    c.input.entered = false;
    c.serial += 1;
    for &keyboard in &c.input.keyboards {
        out.send(keyboard, 2, &[Arg::U(c.serial), Arg::U(c.input.surface)]);
    }
    for &pointer in &c.input.pointers {
        out.send(pointer, 1, &[Arg::U(c.serial), Arg::U(c.input.surface)]);
        pointer_frame(out, pointer, c.input.seat_version);
    }
}

fn keyboard_enter(out: &mut Events, keyboard: u32, serial: u32, surface: u32, modifiers: u32) {
    out.send(keyboard, 1, &[Arg::U(serial), Arg::U(surface), Arg::A(&[])]);
    out.send(keyboard, 4, &[Arg::U(serial), Arg::U(modifiers), Arg::U(0), Arg::U(0), Arg::U(0)]);
}

fn pointer_enter(out: &mut Events, pointer: u32, serial: u32, input: &Input) {
    out.send(pointer, 0, &[Arg::U(serial), Arg::U(input.surface), Arg::I(input.x * 256), Arg::I(input.y * 256)]);
    pointer_frame(out, pointer, input.seat_version);
}

fn pointer_frame(out: &mut Events, pointer: u32, version: u32) {
    if version >= POINTER_FRAME_VERSION {
        out.send(pointer, 5, &[]);
    }
}

/// `wm_mod` bits as the depressed-modifier mask of xkb's evdev keymap:
/// Shift, Control, Mod1 (Alt), Mod4 (Super).
fn xkb_modifiers(modifiers: u32) -> u32 {
    use proto::wm_mod;
    let mut mask = 0;
    for (bit, xkb) in [(wm_mod::SHIFT, 1 << 0), (wm_mod::CTRL, 1 << 2), (wm_mod::ALT, 1 << 3), (wm_mod::META, 1 << 6)] {
        if modifiers & bit != 0 {
            mask |= xkb;
        }
    }
    mask
}

/// A PS/2 set 1 make code as a Linux key code (what `wl_keyboard.key`
/// carries). Unprefixed codes up to F12 are the same numbers; `0xE0` ones
/// need the table. 0: no such key.
fn evdev_key(scancode: u8, extended: bool) -> u32 {
    if !extended {
        return match scancode {
            0x01..=0x58 => scancode as u32,
            _ => 0,
        };
    }
    match scancode {
        0x1C => 96,  // KP Enter
        0x1D => 97,  // Right Ctrl
        0x35 => 98,  // KP /
        0x37 => 99,  // Print Screen
        0x38 => 100, // Right Alt
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // Page Up
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // Page Down
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        0x5B => 125, // Left Meta
        0x5C => 126, // Right Meta
        0x5D => 127, // Menu
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// The cursor
// ---------------------------------------------------------------------------

/// The largest cursor image kept.
const CURSOR_MAX: u32 = 256;

fn set_cursor(c: &mut Compositor, surface: u32, hot_x: i32, hot_y: i32) {
    hide_cursor(c);
    if let Some(old) = c.input.cursor.take() {
        if let Some(Obj::Surface(s)) = c.objects.get_mut(&old.surface) {
            s.cursor = false;
        }
    }
    if let Some(Obj::Surface(s)) = c.objects.get_mut(&surface) {
        s.cursor = true;
        let committed = s.buffer;
        c.input.cursor = Some(Cursor {
            surface,
            hot_x,
            hot_y,
            width: 0,
            height: 0,
            pixels: Vec::new(),
            drawn: None,
            under: Vec::new(),
        });
        // Clients usually draw the cursor surface first and name it after.
        if let Some(buffer) = committed {
            cursor_image(c, surface, buffer);
        }
    }
    move_cursor(c);
}

/// A buffer committed to the cursor surface: keep a copy of its pixels.
fn cursor_image(c: &mut Compositor, surface: u32, buffer: u32) {
    let Some(Obj::Buffer(b)) = c.objects.get(&buffer) else { return };
    let (width, height) = (b.width.min(CURSOR_MAX), b.height.min(CURSOR_MAX));
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for y in 0..height as u64 {
        let row = b.pool.base + b.offset as u64 + y * b.stride as u64;
        if row + width as u64 * 4 > b.pool.base + b.pool.size {
            return;
        }
        for x in 0..width as u64 {
            // SAFETY: inside the pool's mapping (checked above).
            pixels.push(unsafe { ((row + x * 4) as *const u32).read_unaligned() });
        }
    }
    hide_cursor(c);
    if let Some(cursor) = c.input.cursor.as_mut().filter(|cursor| cursor.surface == surface) {
        (cursor.width, cursor.height, cursor.pixels) = (width, height, pixels);
    }
}

/// The part of the screen a cursor at `(left, top)` covers, clipped.
fn cursor_rect(screen: &Screen, cursor: &Cursor, left: i32, top: i32) -> (u32, u32, u32, u32) {
    let x0 = left.clamp(0, screen.width as i32) as u32;
    let y0 = top.clamp(0, screen.height as i32) as u32;
    let x1 = (left + cursor.width as i32).clamp(0, screen.width as i32) as u32;
    let y1 = (top + cursor.height as i32).clamp(0, screen.height as i32) as u32;
    (x0, y0, x1, y1)
}

fn pixel(screen: &Screen, x: u32, y: u32) -> *mut u32 {
    (screen.base + y as u64 * screen.pitch as u64 + x as u64 * 4) as *mut u32
}

/// Put back what the cursor covers. Returns the rectangle that changed.
fn hide_cursor(c: &mut Compositor) -> Option<(u32, u32, u32, u32)> {
    let screen = c.screen.as_ref()?;
    let cursor = c.input.cursor.as_mut()?;
    let (left, top) = cursor.drawn.take()?;
    let rect @ (x0, y0, x1, y1) = cursor_rect(screen, cursor, left, top);
    let mut saved = cursor.under.iter();
    for y in y0..y1 {
        for x in x0..x1 {
            if let Some(value) = saved.next() {
                // SAFETY: inside the screen (clipped).
                unsafe { pixel(screen, x, y).write(*value) };
            }
        }
    }
    Some(rect)
}

/// Draw the cursor at the pointer, over the screen. Returns the rectangle
/// that changed.
fn draw_cursor(c: &mut Compositor) -> Option<(u32, u32, u32, u32)> {
    if !c.input.entered {
        return None;
    }
    let screen = c.screen.as_ref()?;
    let cursor = c.input.cursor.as_mut()?;
    if cursor.pixels.is_empty() {
        return None;
    }
    let (left, top) = (c.input.x - cursor.hot_x, c.input.y - cursor.hot_y);
    let rect @ (x0, y0, x1, y1) = cursor_rect(screen, cursor, left, top);
    cursor.under.clear();
    for y in y0..y1 {
        for x in x0..x1 {
            // SAFETY: inside the screen (clipped).
            let below = unsafe { pixel(screen, x, y).read() };
            cursor.under.push(below);
            let source = cursor.pixels[((y as i32 - top) as u32 * cursor.width + (x as i32 - left) as u32) as usize];
            // SAFETY: as above.
            unsafe { pixel(screen, x, y).write(blend(source, below)) };
        }
    }
    cursor.drawn = Some((left, top));
    Some(rect)
}

/// Premultiplied ARGB over opaque RGB.
fn blend(source: u32, below: u32) -> u32 {
    let alpha = source >> 24;
    if alpha == 255 {
        return source & 0xff_ffff;
    }
    let mut result = 0;
    for shift in [0, 8, 16] {
        let s = (source >> shift) & 0xff;
        let d = (below >> shift) & 0xff;
        result |= ((s + d * (255 - alpha) / 255).min(255)) << shift;
    }
    result
}

/// Redraw the cursor where the pointer is now, and publish the change.
fn move_cursor(c: &mut Compositor) {
    let old = hide_cursor(c);
    let new = draw_cursor(c);
    let rect = match (old, new) {
        (Some(a), Some(b)) => (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        (Some(r), None) | (None, Some(r)) => r,
        (None, None) => return,
    };
    if rect.2 > rect.0 && rect.3 > rect.1 {
        commit_screen(c, rect.0, rect.1, rect.2 - rect.0, rect.3 - rect.1);
    }
}

// ---------------------------------------------------------------------------
// Pools and the keymap
// ---------------------------------------------------------------------------

/// Map a pool's memfd, read-only, here.
fn map_fd(fd: &Entry, size: u64) -> Option<u64> {
    let object = fd.lock();
    let Object::Memfd(memfd) = &*object else { return None };
    let base = unix::map(memfd, size.max(4096), 0, false);
    (base > 0).then_some(base as u64)
}

fn unmap(base: u64, size: u64) {
    crate::mm::munmap(base, size.div_ceil(4096) * 4096);
}

/// The xkb keymap the keyboard uses, from the Linux root
/// (scripts/build-linux-root.sh), in a memfd.
fn keymap(out: &mut Events, keyboard: u32, version: u32) {
    let Some(text) = crate::fs::read_file("/system/linux/usr/share/nodeos/keymap.xkb") else { return };
    let Ok(mut memfd) = unix::memfd_create() else { return };
    let mut bytes = text;
    bytes.push(0);
    unix::transfer(&mut memfd, bytes.as_mut_ptr(), bytes.len(), true);
    let size = bytes.len() as u32;
    out.fds.push(Arc::new(SpinLock::new(Object::Memfd(memfd))));
    out.send(keyboard, 0, &[Arg::U(1), Arg::U(size)]); // XKB_V1; the fd travels out of band
    if version >= 4 {
        out.send(keyboard, 5, &[Arg::I(25), Arg::I(600)]);
    }
}
