//! The display under a window manager: a compositor that does what it is told.
//!
//! The manager (one client, which sent `WM_MANAGE`) decides where every other
//! client's window goes, how big it is, whether it shows and what is above
//! what. This module keeps those decisions and paints them: the windows are
//! composed bottom to top, with their borders, over the background, into a
//! shadow copy of the screen, and the changed rectangle is copied to the
//! framebuffer with the pointer drawn on top. Input goes where the manager's
//! grabs and focus say. See the protocol comment in `abi/src/proto.rs`.

use alloc::vec::Vec;
use libnode::abi::{
    message::MessageFlags,
    proto::{self, wm_button, wm_configure, wm_event, wm_grab, wm_notify, wm_notify_flags},
};
use libnode::{println, Error, Message};

use crate::{cursor, event, keyboard, mouse, Display, Surface};

pub(crate) struct Manager {
    /// The manager's connection.
    pub(crate) client: u32,
    /// Chords it grabbed: (modifiers, Linux key code).
    keys: Vec<(u32, u32)>,
    /// Chords it grabbed: (modifiers, X button number).
    buttons: Vec<(u32, u32)>,
    keyboard_grab: bool,
    pointer_grab: bool,
    observe_clicks: bool,
    /// Grabbed keys that are down, so their release goes where the press
    /// went.
    keys_down: Vec<u32>,
    /// Who the buttons held down belong to: the manager (a grabbed chord, or
    /// a press on the background), or a window. Pressing a button picks the
    /// target; it holds until every button is up, as X's implicit grab does.
    press: Option<Press>,
    /// The window the pointer is over, for `ENTER`.
    hover: u32,
    /// Where the pointer is drawn: its rectangle on the screen.
    drawn: Option<(i32, i32)>,
    /// A warp the manager asked for, for the main loop's decoder.
    pub(crate) warp: Option<(i32, i32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Press {
    Manager,
    Window(u32),
}

/// A rectangle on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn intersect(self, o: Rect) -> Option<Rect> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        (x1 > x0 && y1 > y0).then_some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

fn outer(s: &Surface) -> Rect {
    let b = s.border as i32;
    Rect { x: s.x, y: s.y, w: s.canvas.width() as i32 + 2 * b, h: s.canvas.height() as i32 + 2 * b }
}

fn content(s: &Surface) -> Rect {
    let b = s.border as i32;
    Rect { x: s.x + b, y: s.y + b, w: s.canvas.width() as i32, h: s.canvas.height() as i32 }
}

fn screen_rect(d: &Display) -> Rect {
    Rect { x: 0, y: 0, w: d.screen.width() as i32, h: d.screen.height() as i32 }
}

/// A pointer position relative to a surface's content.
pub(crate) fn relative(d: &Display, index: usize, x: i32, y: i32) -> (i32, i32) {
    let s = &d.surfaces[index];
    let b = s.border as i32;
    (x - s.x - b, y - s.y - b)
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

pub(crate) fn request(d: &mut Display, client: u32, m: &Message) -> Result<Option<Message>, Error> {
    if m.kind == proto::WM_MANAGE {
        if d.manager.as_ref().is_some_and(|mgr| mgr.client != client) {
            return Err(Error::AlreadyExists);
        }
        if d.manager.is_none() {
            start(d, client)?;
        }
        let screen = proto::WmScreen { width: d.screen.width(), height: d.screen.height() };
        return Ok(Some(
            Message::new(proto::reply_kind(m.kind)).with_payload(proto::Encoded::new(screen).bytes()),
        ));
    }
    if d.manager.as_ref().map(|mgr| mgr.client) != Some(client) {
        return Err(Error::AccessDenied);
    }
    match m.kind {
        proto::WM_WINDOW_CONFIGURE => {
            let c = proto::decode::<proto::WmConfigure>(&m.payload).ok_or(Error::InvalidArgument)?;
            configure(d, c)?;
        }
        proto::WM_WINDOW_MAP => {
            let r = proto::decode::<proto::WmWindowRef>(&m.payload).ok_or(Error::InvalidArgument)?;
            let index = d.index(r.window).ok_or(Error::NotFound)?;
            let mapped = r.value != 0;
            if d.surfaces[index].mapped != mapped {
                d.surfaces[index].mapped = mapped;
                let area = outer(&d.surfaces[index]);
                compose(d, area);
            }
        }
        proto::WM_WINDOW_FOCUS => {
            let r = proto::decode::<proto::WmWindowRef>(&m.payload).ok_or(Error::InvalidArgument)?;
            let to = (r.window != 0 && d.index(r.window).is_some()).then_some(r.window);
            set_focus(d, to);
        }
        proto::WM_WINDOW_CLOSE => {
            let r = proto::decode::<proto::WmWindowRef>(&m.payload).ok_or(Error::InvalidArgument)?;
            let index = d.index(r.window).ok_or(Error::NotFound)?;
            if d.base == Some(r.window) {
                println!("display: the console is the session; it does not close");
                return Err(Error::AccessDenied);
            }
            // Blocking: a close that is dropped is a window that never goes.
            if let Some(owner) = d.client(d.surfaces[index].client) {
                let value = proto::WmEvent { surface: r.window, kind: wm_event::CLOSE, ..Default::default() };
                let _ = owner.channel.send(Message::new(proto::WM_EVENT).with_payload(proto::Encoded::new(value).bytes()));
            }
        }
        proto::WM_WINDOW_KILL => {
            let r = proto::decode::<proto::WmWindowRef>(&m.payload).ok_or(Error::InvalidArgument)?;
            let index = d.index(r.window).ok_or(Error::NotFound)?;
            if d.base == Some(r.window) {
                println!("display: the console is the session; it is not killed");
                return Err(Error::AccessDenied);
            }
            let owner = d.surfaces[index].client;
            if owner == client {
                return Err(Error::InvalidArgument);
            }
            println!("display: the window manager disconnected client {owner}");
            crate::remove_client(d, owner);
        }
        proto::WM_GRAB => {
            let g = proto::decode::<proto::WmGrab>(&m.payload).ok_or(Error::InvalidArgument)?;
            grab(d, g);
        }
        proto::WM_WARP_POINTER => {
            let p = proto::decode::<proto::WmPoint>(&m.payload).ok_or(Error::InvalidArgument)?;
            if let Some(mgr) = d.manager.as_mut() {
                mgr.warp = Some((p.x, p.y));
            }
        }
        proto::WM_QUERY_POINTER => {
            let info = proto::WmPointerInfo {
                x: d.pointer.x,
                y: d.pointer.y,
                buttons: d.pointer.buttons,
                window: under(d, d.pointer.x, d.pointer.y).map(|i| d.surfaces[i].id).unwrap_or(0),
                mods: d.modifiers,
                _reserved: 0,
            };
            return Ok(Some(Message::new(proto::reply_kind(m.kind)).with_payload(proto::Encoded::new(info).bytes())));
        }
        proto::WM_SET_BACKGROUND => {
            let r = proto::decode::<proto::WmWindowRef>(&m.payload).ok_or(Error::InvalidArgument)?;
            d.background = r.value & 0x00ff_ffff;
            let all = screen_rect(d);
            compose(d, all);
        }
        _ => return Err(Error::NotSupported),
    }
    Ok(None)
}

fn start(d: &mut Display, client: u32) -> Result<(), Error> {
    let (w, h) = (d.screen.width(), d.screen.height());
    let (canvas, mapping, vmo, _shared) = crate::allocate(w, h)?;
    d.shadow = Some((canvas, mapping, vmo));
    d.manager = Some(Manager {
        client,
        keys: Vec::new(),
        buttons: Vec::new(),
        keyboard_grab: false,
        pointer_grab: false,
        observe_clicks: false,
        keys_down: Vec::new(),
        press: None,
        hover: 0,
        drawn: None,
        warp: None,
    });
    // Every window there already is waits for the manager to place it.
    set_focus(d, None);
    let existing: Vec<u32> = d.surfaces.iter().filter(|s| s.client != client).map(|s| s.id).collect();
    for s in d.surfaces.iter_mut() {
        s.mapped = false;
    }
    let all = screen_rect(d);
    compose(d, all);
    println!("display: client {client} manages the windows ({} waiting)", existing.len());
    for id in existing {
        created(d, id);
    }
    Ok(())
}

/// The manager went: every window back to full screen, the last one in
/// front.
pub(crate) fn stop(d: &mut Display) {
    d.manager = None;
    d.shadow = None;
    let (sw, sh) = (d.screen.width(), d.screen.height());
    let ids: Vec<u32> = d.surfaces.iter().map(|s| s.id).collect();
    for id in ids {
        let Some(index) = d.index(id) else { continue };
        let s = &mut d.surfaces[index];
        (s.x, s.y, s.border, s.mapped) = (0, 0, 0, true);
        if (s.canvas.width(), s.canvas.height()) != (sw, sh) {
            let _ = resize(d, index, sw, sh);
        }
    }
    d.focus = None;
    if let Some(top) = d.surfaces.last().map(|s| s.id) {
        d.focus = Some(top);
        event(d, top, proto::WmEvent { kind: wm_event::FOCUS_IN, ..Default::default() });
    }
    if let Some(index) = d.focus.and_then(|id| d.index(id)) {
        let s = &d.surfaces[index];
        d.screen.blit(0, 0, &s.canvas, 0, 0, s.canvas.width(), s.canvas.height());
    } else {
        d.screen.clear(d.background);
    }
    println!("display: the window manager is gone; back to full screen");
}

fn configure(d: &mut Display, c: proto::WmConfigure) -> Result<(), Error> {
    let index = d.index(c.window).ok_or(Error::NotFound)?;
    let before = outer(&d.surfaces[index]);
    {
        let s = &mut d.surfaces[index];
        if c.mask & wm_configure::X != 0 {
            s.x = c.x;
        }
        if c.mask & wm_configure::Y != 0 {
            s.y = c.y;
        }
        if c.mask & wm_configure::BORDER_WIDTH != 0 {
            s.border = c.border_width.min(64);
        }
        if c.mask & wm_configure::BORDER_COLOR != 0 {
            s.border_color = c.border_color & 0x00ff_ffff;
        }
    }
    let (mut w, mut h) = (d.surfaces[index].canvas.width(), d.surfaces[index].canvas.height());
    if c.mask & wm_configure::WIDTH != 0 {
        w = c.width.clamp(1, 8192);
    }
    if c.mask & wm_configure::HEIGHT != 0 {
        h = c.height.clamp(1, 8192);
    }
    let mut index = index;
    if (w, h) != (d.surfaces[index].canvas.width(), d.surfaces[index].canvas.height()) {
        resize(d, index, w, h)?;
    }
    if c.mask & (wm_configure::RAISE | wm_configure::LOWER) != 0 {
        let s = d.surfaces.remove(index);
        if c.mask & wm_configure::RAISE != 0 {
            d.surfaces.push(s);
            index = d.surfaces.len() - 1;
        } else {
            d.surfaces.insert(0, s);
            index = 0;
        }
    }
    let after = outer(&d.surfaces[index]);
    if d.surfaces[index].mapped && (before != after || c.mask & (wm_configure::RAISE | wm_configure::LOWER | wm_configure::BORDER_COLOR) != 0) {
        compose(d, before);
        compose(d, after);
    }
    Ok(())
}

/// Give a surface a new memory object of `width` x `height`, with as much of
/// the old picture as fits, and hand it to the owner.
fn resize(d: &mut Display, index: usize, width: u32, height: u32) -> Result<(), Error> {
    let (mut canvas, mapping, vmo, handle) = crate::allocate(width, height)?;
    let s = &mut d.surfaces[index];
    canvas.blit(0, 0, &s.canvas, 0, 0, s.canvas.width(), s.canvas.height());
    s.canvas = canvas;
    s._mapping = mapping;
    s._vmo = vmo;
    let value = proto::WmEvent { surface: s.id, kind: wm_event::CONFIGURE, width, height, ..Default::default() };
    let owner = s.client;
    // Blocking, and with the memory object: a client that missed this would
    // draw into memory nobody looks at any more.
    if let Some(owner) = d.client(owner) {
        let _ = owner
            .channel
            .send(Message::new(proto::WM_EVENT).with_payload(proto::Encoded::new(value).bytes()).with_handle(handle));
    }
    Ok(())
}

fn grab(d: &mut Display, g: proto::WmGrab) {
    let Some(mgr) = d.manager.as_mut() else { return };
    let chord = (g.mods, g.code);
    match (g.kind, g.take) {
        (wm_grab::KEY, 1) if !mgr.keys.contains(&chord) => mgr.keys.push(chord),
        (wm_grab::KEY, 0) => mgr.keys.retain(|k| *k != chord),
        (wm_grab::KEY, 2) => mgr.keys.clear(),
        (wm_grab::BUTTON, 1) if !mgr.buttons.contains(&chord) => mgr.buttons.push(chord),
        (wm_grab::BUTTON, 0) => mgr.buttons.retain(|b| *b != chord),
        (wm_grab::BUTTON, 2) => mgr.buttons.clear(),
        (wm_grab::KEYBOARD, take) => mgr.keyboard_grab = take != 0,
        (wm_grab::POINTER, take) => {
            mgr.pointer_grab = take != 0;
            if take == 0 && d.pointer.buttons == 0 {
                mgr.press = None;
            }
        }
        (wm_grab::OBSERVE_CLICKS, take) => mgr.observe_clicks = take != 0,
        _ => {}
    }
}

fn set_focus(d: &mut Display, to: Option<u32>) {
    if d.focus == to {
        return;
    }
    if let Some(old) = d.focus {
        event(d, old, proto::WmEvent { kind: wm_event::FOCUS_OUT, ..Default::default() });
    }
    d.focus = to;
    if let Some(new) = to {
        event(d, new, proto::WmEvent { kind: wm_event::FOCUS_IN, ..Default::default() });
    }
}

// ---------------------------------------------------------------------------
// What clients do
// ---------------------------------------------------------------------------

/// A window was created (or was there when the manager arrived).
pub(crate) fn created(d: &mut Display, id: u32) {
    let Some(index) = d.index(id) else { return };
    let s = &d.surfaces[index];
    let Some(mgr) = d.manager.as_ref() else { return };
    if s.client == mgr.client {
        return;
    }
    let n = proto::WmNotify {
        kind: wm_notify::MAP_REQUEST,
        window: id,
        client: s.client,
        w: s.canvas.width(),
        h: s.canvas.height(),
        ..Default::default()
    };
    let title = s.title.clone();
    notify(d, n, title.as_bytes(), true);
}

pub(crate) fn retitled(d: &mut Display, id: u32) {
    let Some(index) = d.index(id) else { return };
    let Some(mgr) = d.manager.as_ref() else { return };
    if d.surfaces[index].client == mgr.client {
        return;
    }
    let title = d.surfaces[index].title.clone();
    notify(d, proto::WmNotify { kind: wm_notify::TITLE, window: id, ..Default::default() }, title.as_bytes(), true);
}

pub(crate) fn destroyed(d: &mut Display, gone: &Surface) {
    if d.focus == Some(gone.id) {
        d.focus = None;
    }
    let Some(mgr) = d.manager.as_mut() else { return };
    if mgr.press == Some(Press::Window(gone.id)) {
        mgr.press = None;
    }
    if mgr.hover == gone.id {
        mgr.hover = 0;
    }
    let mine = gone.client == mgr.client;
    if gone.mapped {
        compose(d, outer(gone));
    }
    if !mine {
        notify(d, proto::WmNotify { kind: wm_notify::DESTROY, window: gone.id, ..Default::default() }, &[], true);
    }
}

/// A client published new pixels.
pub(crate) fn commit(d: &mut Display, index: usize, damage: proto::WmDamage) {
    let s = &d.surfaces[index];
    if !s.mapped {
        return;
    }
    let inside = content(s);
    let area = Rect { x: inside.x + damage.x as i32, y: inside.y + damage.y as i32, w: damage.w as i32, h: damage.h as i32 };
    if let Some(area) = area.intersect(inside) {
        compose(d, area);
    }
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Paint `area` of the screen from the windows down, then put it on the
/// framebuffer with the pointer over it.
fn compose(d: &mut Display, area: Rect) {
    let Some(area) = area.intersect(screen_rect(d)) else { return };
    let Some((shadow, _, _)) = d.shadow.as_mut() else { return };
    let mut covered = 0usize;
    // Skip what is hidden under an opaque window that covers all of `area`.
    for (i, s) in d.surfaces.iter().enumerate().rev() {
        if s.mapped && outer(s).intersect(area) == Some(area) {
            covered = i;
            break;
        }
    }
    let base = if d.surfaces.get(covered).is_some_and(|s| s.mapped && outer(s).intersect(area) == Some(area)) {
        covered
    } else {
        shadow.fill_rect(area.x as u32, area.y as u32, area.w as u32, area.h as u32, d.background);
        0
    };
    for s in d.surfaces[base..].iter().filter(|s| s.mapped) {
        let Some(edge) = outer(s).intersect(area) else { continue };
        if s.border > 0 {
            shadow.fill_rect(edge.x as u32, edge.y as u32, edge.w as u32, edge.h as u32, s.border_color);
        }
        let inside = content(s);
        if let Some(r) = inside.intersect(area) {
            shadow.blit(r.x as u32, r.y as u32, &s.canvas, (r.x - inside.x) as u32, (r.y - inside.y) as u32, r.w as u32, r.h as u32);
        }
    }
    d.screen.blit(area.x as u32, area.y as u32, shadow, area.x as u32, area.y as u32, area.w as u32, area.h as u32);
    let at = (d.pointer.x, d.pointer.y);
    let sprite = Rect { x: at.0, y: at.1, w: cursor::WIDTH, h: cursor::HEIGHT };
    if sprite.intersect(area).is_some() {
        cursor::draw(&mut d.screen, at.0, at.1);
    }
    if let Some(mgr) = d.manager.as_mut() {
        mgr.drawn = Some(at);
    }
}

/// Move the drawn pointer.
fn move_pointer(d: &mut Display) {
    let at = (d.pointer.x, d.pointer.y);
    let Some(mgr) = d.manager.as_mut() else { return };
    let old = mgr.drawn.replace(at);
    let Some((shadow, _, _)) = d.shadow.as_ref() else { return };
    if let Some((x, y)) = old {
        let r = Rect { x, y, w: cursor::WIDTH, h: cursor::HEIGHT };
        if let Some(r) = r.intersect(Rect { x: 0, y: 0, w: d.screen.width() as i32, h: d.screen.height() as i32 }) {
            d.screen.blit(r.x as u32, r.y as u32, shadow, r.x as u32, r.y as u32, r.w as u32, r.h as u32);
        }
    }
    cursor::draw(&mut d.screen, at.0, at.1);
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// The topmost shown window under a point.
fn under(d: &Display, x: i32, y: i32) -> Option<usize> {
    d.surfaces.iter().rposition(|s| s.mapped && outer(s).contains(x, y))
}

fn notify(d: &Display, n: proto::WmNotify, tail: &[u8], reliable: bool) {
    let Some(mgr) = d.manager.as_ref() else { return };
    let Some(c) = d.client(mgr.client) else { return };
    let mut payload = Vec::from(proto::Encoded::new(n).bytes());
    payload.extend_from_slice(&tail[..tail.len().min(512)]);
    let mut m = Message::new(proto::WM_NOTIFY).with_payload(&payload);
    if !reliable {
        m.flags = MessageFlags::NON_BLOCKING;
    }
    let _ = c.channel.send(m);
}

pub(crate) fn key(d: &mut Display, key: keyboard::KeyEvent) {
    let code = proto::evdev_key(key.scancode, key.extended);
    let Some(mgr) = d.manager.as_mut() else { return };
    let to_manager = if mgr.keyboard_grab {
        true
    } else if key.pressed && mgr.keys.contains(&(key.modifiers, code)) {
        if !mgr.keys_down.contains(&code) {
            mgr.keys_down.push(code);
        }
        true
    } else if !key.pressed && mgr.keys_down.contains(&code) {
        mgr.keys_down.retain(|k| *k != code);
        true
    } else {
        false
    };
    if to_manager {
        let n = proto::WmNotify {
            kind: wm_notify::KEY,
            mods: key.modifiers,
            detail: code,
            pressed: key.pressed as u32,
            root_x: d.pointer.x,
            root_y: d.pointer.y,
            ..Default::default()
        };
        notify(d, n, &[], true);
    } else if let Some(id) = d.focus {
        event(d, id, crate::key_message(key));
    }
}

/// X's button numbers.
fn button_number(bit: u32) -> u32 {
    match bit {
        wm_button::LEFT => 1,
        wm_button::MIDDLE => 2,
        _ => 3,
    }
}

pub(crate) fn pointer(d: &mut Display, before: mouse::Pointer, now: mouse::Pointer) {
    if (now.x, now.y) != (before.x, before.y) {
        move_pointer(d);
    }
    let target = under(d, now.x, now.y);
    let target_id = target.map(|i| d.surfaces[i].id).unwrap_or(0);
    let Some(mgr) = d.manager.as_ref() else { return };
    let (grabbed, press) = (mgr.pointer_grab, mgr.press);
    let manager_client = mgr.client;
    let base = proto::WmNotify {
        window: target_id,
        root_x: now.x,
        root_y: now.y,
        mods: d.modifiers,
        buttons: now.buttons,
        ..Default::default()
    };
    let with_xy = |d: &Display, mut n: proto::WmNotify| {
        if let Some(i) = target {
            (n.x, n.y) = relative(d, i, now.x, now.y);
        }
        n
    };
    // Motion.
    if (now.x, now.y) != (before.x, before.y) {
        match (grabbed, press) {
            (true, _) | (false, Some(Press::Manager)) => {
                notify(d, with_xy(d, proto::WmNotify { kind: wm_notify::MOTION, ..base }), &[], false);
            }
            (false, Some(Press::Window(id))) => window_pointer(d, id, now, wm_event::POINTER_MOTION, 0, 0),
            (false, None) => {
                if target_id != 0 {
                    window_pointer(d, target_id, now, wm_event::POINTER_MOTION, 0, 0);
                }
            }
        }
        if press.is_none() && !grabbed {
            hover(d, target_id, now);
        }
    }
    // Buttons, one event per button that changed.
    for bit in [wm_button::LEFT, wm_button::RIGHT, wm_button::MIDDLE] {
        if (before.buttons ^ now.buttons) & bit == 0 {
            continue;
        }
        let pressed = now.buttons & bit != 0;
        let number = button_number(bit);
        let n = with_xy(d, proto::WmNotify { kind: wm_notify::BUTTON, detail: number, pressed: pressed as u32, ..base });
        let Some(mgr) = d.manager.as_ref() else { return };
        let (pointer_grab, current) = (mgr.pointer_grab, mgr.press);
        let chord = mgr.buttons.contains(&(d.modifiers, number));
        if pointer_grab {
            notify(d, n, &[], true);
            continue;
        }
        // The first button down picks who gets everything until the last
        // one is up.
        let to = match current {
            Some(to) => to,
            None if !pressed => continue,
            None => {
                let to = if chord || target_id == 0 { Press::Manager } else { Press::Window(target_id) };
                if let Some(mgr) = d.manager.as_mut() {
                    mgr.press = Some(to);
                }
                to
            }
        };
        match to {
            Press::Manager => notify(d, n, &[], true),
            Press::Window(id) => {
                window_pointer(d, id, now, wm_event::POINTER_BUTTON, bit, pressed as u8);
                let owner = d.index(id).map(|i| d.surfaces[i].client);
                let observe = d.manager.as_ref().is_some_and(|m| m.observe_clicks);
                if pressed && observe && owner != Some(manager_client) {
                    notify(d, proto::WmNotify { window: id, flags: wm_notify_flags::OBSERVED, ..n }, &[], true);
                }
            }
        }
    }
    if now.buttons == 0 {
        if let Some(mgr) = d.manager.as_mut() {
            mgr.press = None;
        }
    }
}

fn window_pointer(d: &Display, id: u32, now: mouse::Pointer, kind: u32, button: u32, pressed: u8) {
    let Some(index) = d.index(id) else { return };
    let (x, y) = relative(d, index, now.x, now.y);
    event(d, id, proto::WmEvent { kind, x, y, buttons: now.buttons, button, pressed, modifiers: d.modifiers, ..Default::default() });
}

fn hover(d: &mut Display, id: u32, now: mouse::Pointer) {
    let Some(mgr) = d.manager.as_mut() else { return };
    if mgr.hover == id {
        return;
    }
    mgr.hover = id;
    notify(d, proto::WmNotify { kind: wm_notify::ENTER, window: id, root_x: now.x, root_y: now.y, ..Default::default() }, &[], false);
}
