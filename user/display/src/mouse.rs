//! PS/2 mouse packets, turned into a pointer position on the screen.
//!
//! The kernel programs the mouse (`arch/x86_64/ps2.rs`: defaults, then
//! reporting) and queues its bytes on the device the display broker holds.
//! In the default mode every movement is a three-byte packet:
//!
//! ```text
//! byte 0: Yov Xov Ysign Xsign 1 Middle Right Left
//! byte 1: X movement (9-bit two's complement with Xsign)
//! byte 2: Y movement (likewise; up is positive)
//! ```
//!
//! Bit 3 of the first byte is always set, which is how a decoder that lost a
//! byte finds the start of the next packet.

use nodeos_abi::proto::wm_button;

/// The pointer after a packet: where it is and which buttons are down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub x: i32,
    pub y: i32,
    /// [`wm_button`] bits.
    pub buttons: u32,
}

pub struct Decoder {
    packet: [u8; 3],
    have: usize,
    pointer: Pointer,
    width: i32,
    height: i32,
}

impl Decoder {
    /// A pointer in the middle of a `width` x `height` screen.
    pub fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as i32, height as i32);
        Self {
            packet: [0; 3],
            have: 0,
            pointer: Pointer { x: width / 2, y: height / 2, buttons: 0 },
            width,
            height,
        }
    }

    pub fn pointer(&self) -> Pointer {
        self.pointer
    }

    /// Put the pointer somewhere else (the window manager asked), keeping
    /// the buttons.
    pub fn warp(&mut self, x: i32, y: i32) {
        self.pointer.x = x.clamp(0, self.width - 1);
        self.pointer.y = y.clamp(0, self.height - 1);
    }

    /// Take one byte from the device. Returns the pointer once a packet is
    /// complete.
    pub fn feed(&mut self, byte: u8) -> Option<Pointer> {
        if self.have == 0 && byte & 0x08 == 0 {
            // Not the first byte of a packet: out of step, skip it.
            return None;
        }
        self.packet[self.have] = byte;
        self.have += 1;
        if self.have < 3 {
            return None;
        }
        self.have = 0;
        let [flags, dx, dy] = self.packet;
        // An overflowed axis carries no usable distance.
        let dx = if flags & 0x40 != 0 { 0 } else { dx as i32 - if flags & 0x10 != 0 { 256 } else { 0 } };
        let dy = if flags & 0x80 != 0 { 0 } else { dy as i32 - if flags & 0x20 != 0 { 256 } else { 0 } };
        let mut buttons = 0;
        if flags & 0x01 != 0 {
            buttons |= wm_button::LEFT;
        }
        if flags & 0x02 != 0 {
            buttons |= wm_button::RIGHT;
        }
        if flags & 0x04 != 0 {
            buttons |= wm_button::MIDDLE;
        }
        self.pointer = Pointer {
            x: (self.pointer.x + dx).clamp(0, self.width - 1),
            // Screen rows grow downwards; the mouse reports up as positive.
            y: (self.pointer.y - dy).clamp(0, self.height - 1),
            buttons,
        };
        Some(self.pointer)
    }
}
