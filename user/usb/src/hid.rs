//! USB HID boot reports, turned into the PS/2 byte streams the display
//! broker already understands.
//!
//! The display broker decodes PS/2 scancode set 1 from the keyboard device
//! and three-byte PS/2 packets from the mouse device. Rather than teach it a
//! second input protocol, this driver speaks the first one: a USB keyboard's
//! boot report becomes make and break codes, a USB mouse's boot report
//! becomes a PS/2 packet, and both are queued on the same kernel devices the
//! PS/2 controller feeds. The built-in keyboard and a USB one then work side
//! by side, and nothing above this file knows which one was used.
//!
//! USB keyboards do not repeat a held key -- the host is expected to -- while
//! PS/2 keyboards do, and the console relies on that. So [`Keyboard`] repeats
//! the most recent key itself, at the PS/2 default rate.

use alloc::vec::Vec;

use libnode::device::Device;

/// Delay before a held key starts repeating.
const REPEAT_DELAY_NS: u64 = 500_000_000;
/// Interval between repeats (about 30 per second).
const REPEAT_INTERVAL_NS: u64 = 33_000_000;

/// Set 1 make code for a HID usage on the keyboard page, and whether it is
/// `0xE0`-prefixed. Zero for usages with no PS/2 equivalent.
fn set1(usage: u8) -> (u8, bool) {
    const PLAIN: [u8; 0x66] = [
        0x00, 0x00, 0x00, 0x00, // 0x00..0x03: no event, errors
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, // a..h
        0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19, // i..p
        0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, // q..x
        0x15, 0x2C, // y z
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, // 1..0
        0x1C, 0x01, 0x0E, 0x0F, 0x39, // enter esc backspace tab space
        0x0C, 0x0D, 0x1A, 0x1B, 0x2B, 0x2B, // - = [ ] \ non-US #
        0x27, 0x28, 0x29, 0x33, 0x34, 0x35, // ; ' ` , . /
        0x3A, // caps lock
        0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58, // F1..F12
        0x37, 0x46, 0x00, // print screen (E0), scroll lock, pause (special)
        0x52, 0x47, 0x49, 0x53, 0x4F, 0x51, // insert home pgup delete end pgdn (E0)
        0x4D, 0x4B, 0x50, 0x48, // right left down up (E0)
        0x45, 0x35, 0x37, 0x4A, 0x4E, 0x1C, // numlock, kp / * - + enter
        0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x52, 0x53, // kp 1..9 0 .
        0x56, 0x5D, // non-US \, application (E0)
    ];
    let Some(&code) = PLAIN.get(usage as usize) else {
        return (0, false);
    };
    let extended = matches!(usage, 0x46 | 0x49..=0x52 | 0x54 | 0x58 | 0x65);
    (code, extended)
}

/// Set 1 make codes for the eight modifier bits, in bit order.
const MODIFIERS: [(u8, bool); 8] = [
    (0x1D, false), // left ctrl
    (0x2A, false), // left shift
    (0x38, false), // left alt
    (0x5B, true),  // left meta
    (0x1D, true),  // right ctrl
    (0x36, false), // right shift
    (0x38, true),  // right alt
    (0x5C, true),  // right meta
];

/// Queue one make or break code on `device`.
fn emit(device: &Device, code: u8, extended: bool, pressed: bool) {
    if code == 0 {
        return;
    }
    let code = if pressed { code } else { code | 0x80 };
    let _ = if extended { device.write(&[0xE0, code]) } else { device.write(&[code]) };
}

/// The state of one USB keyboard.
pub struct Keyboard {
    /// The last boot report: modifier bits, then up to six usages.
    modifiers: u8,
    keys: Vec<u8>,
    /// The key that repeats while held, and when it next does.
    repeat: Option<(u8, u64)>,
}

impl Keyboard {
    pub fn new() -> Self {
        Self { modifiers: 0, keys: Vec::new(), repeat: None }
    }

    /// Take a boot-protocol report: `[modifiers, reserved, key0..key5]`.
    pub fn report(&mut self, report: &[u8], device: &Device, now: u64) {
        if report.len() < 3 {
            return;
        }
        let keys: Vec<u8> = report[2..report.len().min(8)].iter().copied().filter(|&usage| usage != 0).collect();
        // Phantom state: too many keys down for the keyboard to say which.
        if keys.contains(&0x01) {
            return;
        }
        let modifiers = report[0];
        for (bit, &(code, extended)) in MODIFIERS.iter().enumerate() {
            let mask = 1u8 << bit;
            if (modifiers ^ self.modifiers) & mask != 0 {
                emit(device, code, extended, modifiers & mask != 0);
            }
        }
        for &usage in &self.keys {
            if !keys.contains(&usage) {
                let (code, extended) = set1(usage);
                emit(device, code, extended, false);
                if self.repeat.is_some_and(|(held, _)| held == usage) {
                    self.repeat = None;
                }
            }
        }
        for &usage in &keys {
            if !self.keys.contains(&usage) {
                let (code, extended) = set1(usage);
                emit(device, code, extended, true);
                // Caps Lock and the like do not repeat on PS/2 either.
                if code != 0 && usage != 0x39 && usage != 0x53 && usage != 0x47 {
                    self.repeat = Some((usage, now + REPEAT_DELAY_NS));
                }
            }
        }
        self.modifiers = modifiers;
        self.keys = keys;
    }

    /// Repeat the held key if its time has come.
    pub fn tick(&mut self, device: &Device, now: u64) {
        if let Some((usage, due)) = self.repeat {
            if now >= due {
                let (code, extended) = set1(usage);
                emit(device, code, extended, true);
                self.repeat = Some((usage, now + REPEAT_INTERVAL_NS));
            }
        }
    }

    /// The keyboard went away: release everything it was holding, so no key
    /// or modifier stays stuck down.
    pub fn release_all(&mut self, device: &Device) {
        self.report(&[0, 0, 0, 0, 0, 0, 0, 0], device, 0);
        self.repeat = None;
    }
}

/// Turn a boot-protocol mouse report, `[buttons, dx, dy, ...]`, into PS/2
/// packets. A movement larger than a PS/2 packet carries is split.
pub fn mouse_report(report: &[u8], device: &Device) {
    if report.len() < 3 {
        return;
    }
    let buttons = report[0] & 0x07;
    let mut dx = report[1] as i8 as i32;
    // USB reports down as positive, PS/2 up.
    let mut dy = -(report[2] as i8 as i32);
    loop {
        let step_x = dx.clamp(-255, 255);
        let step_y = dy.clamp(-255, 255);
        let mut flags = 0x08 | buttons;
        if step_x < 0 {
            flags |= 0x10;
        }
        if step_y < 0 {
            flags |= 0x20;
        }
        let _ = device.write(&[flags, step_x as u8, step_y as u8]);
        dx -= step_x;
        dy -= step_y;
        if dx == 0 && dy == 0 {
            break;
        }
    }
}
