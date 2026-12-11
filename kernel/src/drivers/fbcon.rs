//! The kernel log, on the screen.
//!
//! QEMU has a serial port and `make run` connects it to the terminal, so the
//! kernel never needed anything else. A laptop has no serial port: when it
//! fails to boot, the log is the only thing that says why, and it has to be
//! on the screen. This draws it there, into the framebuffer the boot loader
//! set up, with the 8x8 font the userspace library uses, doubled.
//!
//! It runs in three phases:
//!
//! 1. Before the memory manager exists the framebuffer is not mapped (it is
//!    usually above 4 GiB, outside the boot page tables), so text is kept in a
//!    small buffer.
//! 2. [`map`] maps the framebuffer write-combining and replays the buffer;
//!    from then on every log line is drawn as it is written.
//! 3. [`handoff`] stops drawing when the display service takes the screen
//!    over, unless `nodeos.fblog` asked to keep it, so that the kernel never
//!    draws over a desktop.
//!
//! A panic undoes the handoff ([`panic_mode`]): a dead machine's last words
//! are worth more than whatever the display service last drew.
//!
//! The screen is never read back. Reads from a write-combining framebuffer --
//! worse, from a discrete GPU's aperture across PCIe -- are slow enough to
//! notice, so instead of scrolling, the console wraps to the top and clears
//! the line ahead of the cursor.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::IrqSpinLock;

#[path = "../../../user/libdraw/src/font.rs"]
#[allow(dead_code, missing_docs)]
mod font;

/// Each font pixel is drawn as a SCALE x SCALE block.
const SCALE: u32 = 2;
const CELL_W: u32 = 8 * SCALE;
const CELL_H: u32 = 8 * SCALE + 2;

const DEFAULT_FG: u32 = 0x00C0_C0C0;
const BACKGROUND: u32 = 0x0010_1010;
const PANIC_BG: u32 = 0x0060_0000;

/// Bytes of early text kept until the framebuffer is mapped.
const EARLY_LEN: usize = 16 * 1024;

struct Console {
    /// Physical address and geometry, from the loader.
    phys: u64,
    width: u32,
    height: u32,
    pitch: u32,
    /// Kernel virtual address of the first pixel, once mapped.
    base: Option<*mut u8>,
    col: u32,
    row: u32,
    fg: u32,
    bg: u32,
    /// ANSI escape parsing: 0 idle, 1 after ESC, 2 inside CSI.
    escape: u8,
    param: u32,
    params: [u32; 4],
    nparams: usize,
    early: [u8; EARLY_LEN],
    early_len: usize,
}

// SAFETY: the raw pointer is only dereferenced under the lock.
unsafe impl Send for Console {}

static CONSOLE: IrqSpinLock<Console> = IrqSpinLock::new(Console {
    phys: 0,
    width: 0,
    height: 0,
    pitch: 0,
    base: None,
    col: 0,
    row: 0,
    fg: DEFAULT_FG,
    bg: BACKGROUND,
    escape: 0,
    param: 0,
    params: [0; 4],
    nparams: 0,
    early: [0; EARLY_LEN],
    early_len: 0,
});

/// Whether text is drawn (or buffered) at all.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether the console keeps drawing after the display service starts.
static KEEP: AtomicBool = AtomicBool::new(false);

/// Record the loader's framebuffer. Only 32 bpp is drawn.
pub fn init(phys: u64, width: u32, height: u32, pitch: u32, bpp: u8, keep: bool) {
    if bpp != 32 || width < CELL_W * 20 || height < CELL_H * 5 {
        return;
    }
    let mut console = CONSOLE.lock();
    console.phys = phys;
    console.width = width;
    console.height = height;
    console.pitch = pitch;
    KEEP.store(keep, Ordering::Relaxed);
    ACTIVE.store(true, Ordering::Release);
}

/// Map the framebuffer into the kernel's I/O window and draw what was
/// written so far.
///
/// # Safety
/// Once, after `mm::init`, before anything else uses the I/O remap window's
/// first gigabyte.
pub unsafe fn map() {
    use crate::mm::layout::IOREMAP_BASE;
    use crate::mm::paging::PageFlags;

    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut console = CONSOLE.lock();
    let len = console.pitch as u64 * console.height as u64;
    if len > 1 << 30 {
        return;
    }
    let page = crate::arch::PAGE_SIZE as u64;
    let start = console.phys & !(page - 1);
    let end = (console.phys + len + page - 1) & !(page - 1);
    // PWT alone is write-combining under the kernel's PAT (cpu::init_pat).
    let flags = PageFlags::PRESENT
        .or(PageFlags::WRITABLE)
        .or(PageFlags::WRITE_THROUGH)
        .or(PageFlags::NO_EXECUTE);
    let mapper = crate::mm::kernel_mapper();
    let mut offset = 0;
    while start + offset < end {
        // SAFETY: the loader's framebuffer is device memory nothing else in
        // the kernel maps, and this window is reserved for it.
        if unsafe { mapper.map(IOREMAP_BASE + offset, start + offset, flags, true) }.is_err() {
            ACTIVE.store(false, Ordering::Release);
            return;
        }
        offset += page;
    }
    console.base = Some((IOREMAP_BASE + (console.phys - start)) as *mut u8);
    console.clear();
    let early_len = console.early_len;
    for index in 0..early_len {
        let byte = console.early[index];
        console.put(byte);
    }
    console.early_len = 0;
}

/// The display service is about to own the screen: stop drawing, unless the
/// command line said `nodeos.fblog`.
pub fn handoff() {
    if !KEEP.load(Ordering::Relaxed) {
        ACTIVE.store(false, Ordering::Release);
    }
}

/// A panic: draw from here on whatever the handoff said, on red.
///
/// # Safety
/// The machine is dying; the console lock is broken if this CPU held it.
pub unsafe fn panic_mode() {
    // SAFETY: as documented; a torn frame is better than silence.
    unsafe { CONSOLE.force_unlock() };
    let mut console = CONSOLE.lock();
    if console.base.is_none() {
        return;
    }
    console.bg = PANIC_BG;
    console.fg = 0x00FF_FFFF;
    if console.col != 0 {
        console.newline();
    }
    ACTIVE.store(true, Ordering::Release);
}

/// Draw (or buffer) `text`.
pub fn write_str(text: &str) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut console = CONSOLE.lock();
    if console.base.is_none() {
        for &byte in text.as_bytes() {
            if console.early_len < EARLY_LEN {
                let at = console.early_len;
                console.early[at] = byte;
                console.early_len += 1;
            }
        }
        return;
    }
    for &byte in text.as_bytes() {
        console.put(byte);
    }
}

impl Console {
    fn cols(&self) -> u32 {
        self.width / CELL_W
    }

    fn rows(&self) -> u32 {
        self.height / CELL_H
    }

    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, colour: u32) {
        let Some(base) = self.base else { return };
        for row in y..(y + h).min(self.height) {
            // SAFETY: inside the mapped framebuffer, row by row within pitch.
            let line = unsafe { base.add(row as usize * self.pitch as usize) as *mut u32 };
            for col in x..(x + w).min(self.width) {
                // SAFETY: as above; `col < width` and 4 bytes per pixel.
                unsafe { line.add(col as usize).write_volatile(colour) };
            }
        }
    }

    fn clear(&mut self) {
        let (width, height, bg) = (self.width, self.height, self.bg);
        self.fill(0, 0, width, height, bg);
        self.col = 0;
        self.row = 0;
    }

    fn clear_row(&mut self, row: u32) {
        let (width, bg) = (self.width, self.bg);
        self.fill(0, row * CELL_H, width, CELL_H, bg);
    }

    fn newline(&mut self) {
        self.col = 0;
        self.row += 1;
        if self.row >= self.rows() {
            self.row = 0;
        }
        self.clear_row(self.row);
        // Clear one more line ahead, so the newest line is always followed by
        // a gap that says where the log wrapped.
        let next = (self.row + 1) % self.rows();
        self.clear_row(next);
    }

    fn glyph(&mut self, byte: u8) {
        let Some(base) = self.base else { return };
        if self.col >= self.cols() {
            self.newline();
        }
        let rows = font::glyph(byte);
        let x0 = self.col * CELL_W;
        let y0 = self.row * CELL_H;
        for (gy, bits) in rows.iter().enumerate() {
            for sy in 0..SCALE {
                let y = y0 + gy as u32 * SCALE + sy;
                // SAFETY: `y < rows() * CELL_H <= height`.
                let line = unsafe { base.add(y as usize * self.pitch as usize) as *mut u32 };
                for gx in 0..8u32 {
                    let colour = if bits & (0x80 >> gx) != 0 { self.fg } else { self.bg };
                    for sx in 0..SCALE {
                        let x = x0 + gx * SCALE + sx;
                        // SAFETY: `x < cols() * CELL_W <= width`.
                        unsafe { line.add(x as usize).write_volatile(colour) };
                    }
                }
            }
        }
        self.col += 1;
    }

    /// Apply an SGR sequence: the handful of colours the kernel log uses.
    fn sgr(&mut self) {
        let panic = self.bg == PANIC_BG;
        for index in 0..self.nparams.max(1) {
            let code = if self.nparams == 0 { 0 } else { self.params[index] };
            self.fg = match code {
                0 => if panic { 0x00FF_FFFF } else { DEFAULT_FG },
                31 => 0x00FF_5555,
                32 => 0x0055_FF55,
                33 => 0x00FF_FF55,
                35 => 0x00FF_55FF,
                36 => 0x0055_FFFF,
                90 => 0x0080_8080,
                1 => continue,
                _ => self.fg,
            };
        }
    }

    fn put(&mut self, byte: u8) {
        match self.escape {
            1 => {
                self.escape = if byte == b'[' { 2 } else { 0 };
                self.param = 0;
                self.nparams = 0;
                return;
            }
            2 => {
                match byte {
                    b'0'..=b'9' => self.param = self.param * 10 + (byte - b'0') as u32,
                    b';' => {
                        if self.nparams < self.params.len() {
                            self.params[self.nparams] = self.param;
                            self.nparams += 1;
                        }
                        self.param = 0;
                    }
                    _ => {
                        if self.nparams < self.params.len() {
                            self.params[self.nparams] = self.param;
                            self.nparams += 1;
                        }
                        if byte == b'm' {
                            self.sgr();
                        }
                        self.escape = 0;
                    }
                }
                return;
            }
            _ => {}
        }
        match byte {
            0x1B => self.escape = 1,
            b'\n' => self.newline(),
            b'\r' => self.col = 0,
            b'\t' => {
                for _ in 0..(4 - self.col % 4) {
                    self.glyph(b' ');
                }
            }
            0x20..=0x7E => self.glyph(byte),
            _ => {}
        }
    }
}
