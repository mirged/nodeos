//! The display broker: the one holder of the screen, the keyboard and the
//! mouse.
//!
//! With no window manager it is a full-screen broker. No desktop, windows or
//! chrome: the shell console owns the base surface, an explicitly launched
//! program temporarily takes the screen, and its exit restores the console's
//! pixels. Keys and the mouse go to the surface in front; the pointer is the
//! client's to draw (surfaces are full-screen, so its coordinates are the
//! screen's).
//!
//! A client that sends `WM_MANAGE` becomes the window manager, and the broker
//! turns into a compositor (`manage.rs`, and the protocol comment in
//! `abi/src/proto.rs`): windows at the positions and sizes the manager gives
//! them, in its stacking order, with borders and a pointer drawn here. When
//! the manager goes, everything goes back to full screen.
#![no_std]
#![no_main]
extern crate alloc;
mod cursor;
mod keyboard;
mod manage;
mod mouse;
use alloc::{string::String, vec::Vec};
use libdraw::Canvas;
use libnode::abi::{
    message::MessageFlags,
    proto::{self, wm_button, wm_event, wm_mod},
    types::{MapFlags, MapWindow},
    Rights, Signals,
};
use libnode::device::Device;
use libnode::mem::{Mapping, Vmo};
use libnode::wait::wait_any;
use libnode::{println, Channel, Env, Error, Message};
libnode::main! { fn main(env: Env) -> i32 { run(env) } }

/// The most windows the display holds at once, across every client.
const MAX_WINDOWS: usize = 64;
/// The colour behind everything, until a manager picks another.
const BACKGROUND: u32 = 0x101010;

pub(crate) struct Client {
    pub(crate) id: u32,
    pub(crate) channel: Channel,
}
pub(crate) struct Surface {
    pub(crate) client: u32,
    /// Unique across the display: the protocol's surface identifier and,
    /// under a manager, the window's name.
    pub(crate) id: u32,
    pub(crate) title: String,
    pub(crate) canvas: Canvas,
    pub(crate) _mapping: Mapping,
    pub(crate) _vmo: Vmo,
    /// Where the outer edge (the border) is, on the screen. Under a manager
    /// only; a full-screen surface is at 0, 0.
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) border: u32,
    pub(crate) border_color: u32,
    /// Shown. Under a manager only: full-screen surfaces are all "mapped",
    /// and the one in front is the one on screen.
    pub(crate) mapped: bool,
}
pub(crate) struct Display {
    pub(crate) screen: Canvas,
    pub(crate) clients: Vec<Client>,
    /// Bottom first: the stacking order under a manager, the order of
    /// creation without one.
    pub(crate) surfaces: Vec<Surface>,
    /// The surface with the keyboard. Without a manager it is also the one
    /// on screen.
    pub(crate) focus: Option<u32>,
    pub(crate) next_client: u32,
    pub(crate) next_surface: u32,
    pub(crate) meta_used: bool,
    /// Where the pointer is, for a surface that comes to the front.
    pub(crate) pointer: mouse::Pointer,
    pub(crate) modifiers: u32,
    /// Window management, while a client has asked for it.
    pub(crate) manager: Option<manage::Manager>,
    /// Everything below the pointer, composed; what the framebuffer shows
    /// once the pointer is drawn over it. Allocated when a manager arrives.
    /// The screen as composed, kept in a memory object of its own: the
    /// heap is too small for a frame.
    pub(crate) shadow: Option<(Canvas, Mapping, Vmo)>,
    pub(crate) background: u32,
    /// The first surface ever made, the shell console's: the session. It is
    /// never closed or killed on anyone's request, here or under a manager.
    pub(crate) base: Option<u32>,
}
impl Display {
    pub(crate) fn index(&self, id: u32) -> Option<usize> {
        self.surfaces.iter().position(|s| s.id == id)
    }
    pub(crate) fn client(&self, id: u32) -> Option<&Client> {
        self.clients.iter().find(|c| c.id == id)
    }
}
fn run(mut env: Env) -> i32 {
    let Some(fb) = env.take_extra(0).map(Device::from_handle) else {
        return 1;
    };
    let Some(keyboard) = env.take_extra(0).map(Device::from_handle) else {
        return 1;
    };
    // The mouse: absent on a kernel that does not grant it.
    let mouse = env.take_extra(0).map(Device::from_handle);
    let Some(control) = env.take_bootstrap() else {
        return 1;
    };
    let Ok(info) = fb.info() else { return 1 };
    if info.bpp != 32 {
        return 1;
    }
    let Ok(mapping) = fb.map(
        info.pitch as u64 * info.height as u64,
        MapFlags::WRITE.or(MapFlags::WRITE_COMBINE),
    ) else {
        return 1;
    };
    // SAFETY: this broker alone owns the framebuffer mapping for its lifetime.
    let screen = unsafe {
        Canvas::from_raw(
            mapping.base() as *mut u8,
            info.width,
            info.height,
            info.pitch,
        )
    };
    let mut pointer = mouse::Decoder::new(info.width, info.height);
    let mut display = Display {
        screen,
        clients: Vec::new(),
        surfaces: Vec::new(),
        focus: None,
        next_client: 1,
        next_surface: 1,
        meta_used: false,
        pointer: pointer.pointer(),
        modifiers: 0,
        manager: None,
        shadow: None,
        background: BACKGROUND,
        base: None,
    };
    display.screen.clear(BACKGROUND);
    println!(
        "display: fullscreen {}x{}, keyboard{}",
        info.width,
        info.height,
        if mouse.is_some() { " and mouse" } else { " only" }
    );
    let mut decoder = keyboard::Decoder::new();
    loop {
        // Give input priority over a fast client's frame stream.
        let mut items = Vec::new();
        items.push((control.handle().raw(), Signals::READABLE));
        items.push((keyboard.handle().raw(), Signals::READABLE));
        if let Some(mouse) = &mouse {
            items.push((mouse.handle().raw(), Signals::READABLE));
        }
        let first_client = items.len();
        for client in &display.clients {
            items.push((
                client.channel.handle().raw(),
                Signals::READABLE.or(Signals::PEER_CLOSED),
            ));
        }
        let Ok((index, signals)) = wait_any(&items, 0) else {
            continue;
        };
        match index {
            0 => {
                if let Ok(mut m) = control.try_receive() {
                    if m.kind == proto::CONNECT && m.handles.len() == 1 {
                        add_client(&mut display, Channel::from_handle(m.handles.remove(0)));
                    }
                }
            }
            1 => {
                let mut bytes = [0; 64];
                if let Ok(count) = keyboard.read(&mut bytes) {
                    for byte in &bytes[..count] {
                        if let Some(key) = decoder.feed(*byte) {
                            display.modifiers = key.modifiers;
                            key_event(&mut display, key);
                        }
                    }
                }
            }
            2 if mouse.is_some() => {
                let mut bytes = [0; 96];
                if let Ok(count) = mouse.as_ref().unwrap().read(&mut bytes) {
                    for byte in &bytes[..count] {
                        let before = pointer.pointer();
                        if let Some(now) = pointer.feed(*byte) {
                            display.pointer = now;
                            pointer_event(&mut display, before, now);
                        }
                    }
                }
            }
            _ => {
                let client = index - first_client;
                if signals.contains(Signals::READABLE) {
                    if let Ok(message) = display.clients[client].channel.try_receive() {
                        request(&mut display, client, message);
                    }
                } else if signals.contains(Signals::PEER_CLOSED) {
                    let owner = display.clients[client].id;
                    remove_client(&mut display, owner);
                    println!("display: client {owner} disconnected");
                }
            }
        }
        // A pointer warped by the manager, or moved under a fresh frame.
        if display.manager.is_some() {
            if let Some(warp) = display.manager.as_mut().and_then(|m| m.warp.take()) {
                pointer.warp(warp.0, warp.1);
                let before = display.pointer;
                let now = pointer.pointer();
                display.pointer = now;
                pointer_event(&mut display, before, now);
            }
        }
    }
}
fn add_client(d: &mut Display, channel: Channel) {
    let id = d.next_client;
    d.next_client += 1;
    d.clients.push(Client { id, channel });
}
/// Drop a client and every window it had. The window manager's going puts
/// the display back to full screen.
pub(crate) fn remove_client(d: &mut Display, owner: u32) {
    let Some(at) = d.clients.iter().position(|c| c.id == owner) else {
        return;
    };
    d.clients.remove(at);
    if d.manager.as_ref().is_some_and(|m| m.client == owner) {
        d.surfaces.retain(|s| s.client != owner);
        manage::stop(d);
        return;
    }
    let gone: Vec<u32> = d
        .surfaces
        .iter()
        .filter(|s| s.client == owner)
        .map(|s| s.id)
        .collect();
    for id in gone {
        destroy_surface(d, id);
    }
    if d.manager.is_none() {
        repaint(d);
    }
}
fn fail(d: &Display, c: usize, m: &Message, error: Error) {
    // A one-way message has nobody waiting for an answer.
    if !m.flags.contains(MessageFlags::REQUEST) {
        return;
    }
    let mut reply =
        Message::new(proto::reply_kind(m.kind)).with_payload(&proto::encode_error(error));
    reply.flags = MessageFlags::ERROR;
    let _ = d.clients[c].channel.reply(m, reply);
}
fn ack(d: &Display, c: usize, m: &Message) {
    if m.flags.contains(MessageFlags::REQUEST) {
        let _ = d.clients[c]
            .channel
            .reply(m, Message::new(proto::reply_kind(m.kind)));
    }
}
/// A shared memory object of `width` x `height` pixels, mapped here, and a
/// handle to it for the client.
pub(crate) fn allocate(width: u32, height: u32) -> Result<(Canvas, Mapping, Vmo, libnode::Handle), Error> {
    let pitch = width * 4;
    let size = pitch as u64 * height as u64;
    let vmo = Vmo::create(size, false)?;
    let mapping = vmo.map(
        0,
        size,
        MapFlags::READ
            .or(MapFlags::WRITE)
            .or(MapFlags::SHARED)
            .or(MapFlags::POPULATE),
        MapWindow::Shared,
    )?;
    let handle = vmo.handle().duplicate(
        Rights::DUPLICATE
            .or(Rights::TRANSFER)
            .or(Rights::READ)
            .or(Rights::WRITE)
            .or(Rights::MAP)
            .or(Rights::GET_PROPERTY)
            .or(Rights::WAIT),
    )?;
    // SAFETY: mapping is the full surface and is kept alive with the canvas.
    let canvas = unsafe { Canvas::from_raw(mapping.base() as *mut u8, width, height, pitch) };
    Ok((canvas, mapping, vmo, handle))
}
fn request(d: &mut Display, c: usize, mut m: Message) {
    match m.kind {
        proto::CONNECT => {
            if m.handles.len() != 1 {
                return fail(d, c, &m, Error::InvalidArgument);
            }
            add_client(d, Channel::from_handle(m.handles.remove(0)));
            ack(d, c, &m);
        }
        proto::WM_CREATE_SURFACE => {
            let Some(asked) = proto::decode::<proto::WmCreateSurface>(&m.payload) else {
                return fail(d, c, &m, Error::InvalidArgument);
            };
            if d.surfaces.len() >= MAX_WINDOWS {
                return fail(d, c, &m, Error::LimitExceeded);
            }
            // Full screen without a manager. Under one, the size asked for
            // (or the screen's, for a client that asked for nothing): the
            // manager resizes it as it sees fit.
            let (sw, sh) = (d.screen.width(), d.screen.height());
            let (w, h) = if d.manager.is_some() && asked.width > 0 && asked.height > 0 {
                (asked.width.min(sw * 2), asked.height.min(sh * 2))
            } else {
                (sw, sh)
            };
            let Ok((canvas, mapping, vmo, handle)) = allocate(w, h) else {
                return fail(d, c, &m, Error::NoMemory);
            };
            let title = m
                .payload
                .get(core::mem::size_of::<proto::WmCreateSurface>()..)
                .and_then(|b| core::str::from_utf8(b).ok())
                .unwrap_or("program");
            let id = d.next_surface;
            d.next_surface += 1;
            d.base.get_or_insert(id);
            let client = d.clients[c].id;
            d.surfaces.push(Surface {
                client,
                id,
                title: String::from(title),
                canvas,
                _mapping: mapping,
                _vmo: vmo,
                x: 0,
                y: 0,
                border: 0,
                border_color: 0,
                mapped: d.manager.is_none(),
            });
            let info = proto::Encoded::new(proto::WmSurfaceInfo {
                surface: id,
                width: w,
                height: h,
                pitch: w * 4,
                size: w as u64 * 4 * h as u64,
            });
            let _ = d.clients[c].channel.reply(
                &m,
                Message::new(proto::reply_kind(m.kind))
                    .with_payload(info.bytes())
                    .with_handle(handle),
            );
            if d.manager.is_some() {
                manage::created(d, id);
                return;
            }
            let previous = d.focus;
            d.focus = Some(id);
            if let Some(previous) = previous {
                event(
                    d,
                    previous,
                    proto::WmEvent {
                        kind: wm_event::FOCUS_OUT,
                        ..Default::default()
                    },
                );
            }
            event(
                d,
                id,
                proto::WmEvent {
                    kind: wm_event::FOCUS_IN,
                    ..Default::default()
                },
            );
            repaint(d);
            println!("display: foreground {} surface {id} ({}x{})", title, w, h);
        }
        proto::WM_COMMIT => {
            let Some(damage) = proto::decode::<proto::WmDamage>(&m.payload) else {
                return fail(d, c, &m, Error::InvalidArgument);
            };
            let Some(index) = find(d, d.clients[c].id, damage.surface) else {
                return fail(d, c, &m, Error::NotFound);
            };
            if d.manager.is_some() {
                manage::commit(d, index, damage);
            } else if d.focus == Some(damage.surface) {
                let s = &d.surfaces[index].canvas;
                let x = damage.x.min(s.width());
                let y = damage.y.min(s.height());
                d.screen.blit(
                    x,
                    y,
                    s,
                    x,
                    y,
                    damage.w.min(s.width() - x),
                    damage.h.min(s.height() - y),
                );
            }
            ack(d, c, &m);
        }
        proto::WM_SET_TITLE | proto::WM_DESTROY_SURFACE => {
            let Some(target) = proto::decode::<proto::WmSurfaceRef>(&m.payload) else {
                return fail(d, c, &m, Error::InvalidArgument);
            };
            let Some(index) = find(d, d.clients[c].id, target.surface) else {
                return fail(d, c, &m, Error::NotFound);
            };
            if m.kind == proto::WM_DESTROY_SURFACE {
                destroy_surface(d, target.surface);
                if d.manager.is_none() {
                    repaint(d);
                }
            } else {
                let title = m
                    .payload
                    .get(core::mem::size_of::<proto::WmSurfaceRef>()..)
                    .and_then(|b| core::str::from_utf8(b).ok())
                    .unwrap_or("");
                d.surfaces[index].title = String::from(title);
                manage::retitled(d, target.surface);
            }
            ack(d, c, &m);
        }
        proto::WM_MANAGE..=proto::WM_SET_BACKGROUND => {
            let client = d.clients[c].id;
            match manage::request(d, client, &m) {
                Ok(Some(reply)) => {
                    let _ = d.clients[c].channel.reply(&m, reply);
                }
                Ok(None) => ack(d, c, &m),
                Err(error) => fail(d, c, &m, error),
            }
        }
        _ => fail(d, c, &m, Error::NotSupported),
    }
}
/// Forget a surface, and tell whoever needs to know.
fn destroy_surface(d: &mut Display, id: u32) {
    let Some(index) = d.index(id) else { return };
    let gone = d.surfaces.remove(index);
    if d.manager.is_some() {
        manage::destroyed(d, &gone);
        return;
    }
    if d.focus == Some(id) {
        d.focus = d.surfaces.last().map(|s| s.id);
    }
}
fn find(d: &Display, client: u32, id: u32) -> Option<usize> {
    d.surfaces
        .iter()
        .position(|s| s.client == client && s.id == id)
}
/// Send an event about surface `id` to its owner. Input is sent without
/// blocking and dropped if the owner has stopped reading: a stuck client
/// must not stall everyone else's windows.
pub(crate) fn event(d: &Display, id: u32, mut value: proto::WmEvent) {
    let Some(index) = d.index(id) else { return };
    let s = &d.surfaces[index];
    value.surface = s.id;
    if value.kind == wm_event::FOCUS_IN {
        // The pointer is over the surface now: say where.
        let (x, y) = manage::relative(d, index, d.pointer.x, d.pointer.y);
        (value.x, value.y, value.buttons) = (x, y, d.pointer.buttons);
    }
    if let Some(c) = d.client(s.client) {
        let mut m = Message::new(proto::WM_EVENT).with_payload(proto::Encoded::new(value).bytes());
        m.flags = MessageFlags::NON_BLOCKING;
        let _ = c.channel.send(m);
    }
}
fn repaint(d: &mut Display) {
    if let Some(index) = d.focus.and_then(|id| d.index(id)) {
        let s = &d.surfaces[index];
        d.screen
            .blit(0, 0, &s.canvas, 0, 0, s.canvas.width(), s.canvas.height());
        println!("display: active {}", s.title);
    } else {
        d.screen.clear(d.background);
    }
}
fn key_event(d: &mut Display, key: keyboard::KeyEvent) {
    if d.manager.is_some() {
        return manage::key(d, key);
    }
    if key.is_meta_key() {
        if key.pressed {
            d.meta_used = false;
        } else if !d.meta_used {
            cycle(d);
        }
        return;
    }
    if key.pressed && key.modifiers & wm_mod::META != 0 {
        d.meta_used = true;
        match key.scancode {
            0x0f => cycle(d),
            0x10 => {
                let first = d.surfaces.first().map(|s| s.id);
                if let Some(id) = d.focus.filter(|id| Some(*id) != first) {
                    event(
                        d,
                        id,
                        proto::WmEvent {
                            kind: wm_event::CLOSE,
                            ..Default::default()
                        },
                    );
                }
            }
            _ => {}
        }
        return;
    }
    if let Some(id) = d.focus {
        event(d, id, key_message(key));
    }
}
pub(crate) fn key_message(key: keyboard::KeyEvent) -> proto::WmEvent {
    proto::WmEvent {
        kind: wm_event::KEY,
        scancode: key.scancode,
        extended: key.extended as u8,
        pressed: key.pressed as u8,
        ascii: key.ascii,
        modifiers: key.modifiers,
        ..Default::default()
    }
}
/// Tell the surface in front what the mouse did: a motion event if it
/// moved, then one button event per button that changed.
fn pointer_event(d: &mut Display, before: mouse::Pointer, now: mouse::Pointer) {
    if d.manager.is_some() {
        return manage::pointer(d, before, now);
    }
    let Some(id) = d.focus else { return };
    let base = proto::WmEvent { x: now.x, y: now.y, buttons: now.buttons, ..Default::default() };
    if (now.x, now.y) != (before.x, before.y) {
        event(d, id, proto::WmEvent { kind: wm_event::POINTER_MOTION, ..base });
    }
    for button in [wm_button::LEFT, wm_button::RIGHT, wm_button::MIDDLE] {
        if (before.buttons ^ now.buttons) & button != 0 {
            let pressed = (now.buttons & button != 0) as u8;
            event(d, id, proto::WmEvent { kind: wm_event::POINTER_BUTTON, button, pressed, ..base });
        }
    }
}
fn cycle(d: &mut Display) {
    if d.surfaces.is_empty() {
        return;
    }
    let at = d.focus.and_then(|id| d.index(id));
    let next = d.surfaces[at.map(|i| (i + 1) % d.surfaces.len()).unwrap_or(0)].id;
    if let Some(old) = d.focus {
        event(
            d,
            old,
            proto::WmEvent {
                kind: wm_event::FOCUS_OUT,
                ..Default::default()
            },
        );
    }
    d.focus = Some(next);
    event(
        d,
        next,
        proto::WmEvent {
            kind: wm_event::FOCUS_IN,
            ..Default::default()
        },
    );
    repaint(d);
}
