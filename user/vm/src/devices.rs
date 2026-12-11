//! The legacy PC devices a Linux guest needs to boot and talk: a pair of
//! 8259 interrupt controllers, an 8254 timer, a 16550 serial port, and the
//! CMOS clock. Nothing here touches the host; each is a few registers and
//! the arithmetic behind them.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

// ---------------------------------------------------------------------------
// 8259 PIC
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Chip {
    irr: u8,
    isr: u8,
    imr: u8,
    base: u8,
    init_step: u8,
    wants_icw4: bool,
    auto_eoi: bool,
    read_isr: bool,
}

impl Chip {
    fn write_command(&mut self, value: u8) {
        if value & 0x10 != 0 {
            // ICW1: start initialization.
            *self = Chip { init_step: 1, wants_icw4: value & 1 != 0, ..Chip::default() };
        } else if value & 0x08 != 0 {
            // OCW3.
            if value & 2 != 0 {
                self.read_isr = value & 1 != 0;
            }
        } else if value & 0x20 != 0 {
            // OCW2: an end of interrupt, specific or not.
            if value & 0x40 != 0 {
                self.isr &= !(1 << (value & 7));
            } else if self.isr != 0 {
                self.isr &= self.isr - 1;
            }
        }
    }

    fn write_data(&mut self, value: u8) {
        match self.init_step {
            1 => {
                self.base = value & 0xF8;
                self.init_step = 2;
            }
            2 => self.init_step = if self.wants_icw4 { 3 } else { 0 },
            3 => {
                self.auto_eoi = value & 2 != 0;
                self.init_step = 0;
            }
            _ => self.imr = value,
        }
    }

    fn read_command(&self) -> u8 {
        if self.read_isr {
            self.isr
        } else {
            self.irr
        }
    }

    /// The highest-priority request that would interrupt now.
    fn pending(&self) -> Option<u8> {
        let ready = self.irr & !self.imr;
        if ready == 0 {
            return None;
        }
        let line = ready.trailing_zeros() as u8;
        // Anything in service at the same or higher priority holds it off.
        if self.isr != 0 && self.isr.trailing_zeros() as u8 <= line {
            return None;
        }
        Some(line)
    }

    fn acknowledge(&mut self, line: u8) {
        self.irr &= !(1 << line);
        if !self.auto_eoi {
            self.isr |= 1 << line;
        }
    }
}

/// Two 8259s, the second cascaded on the first's line 2.
#[derive(Default)]
pub struct Pic {
    master: Chip,
    slave: Chip,
}

impl Pic {
    pub fn raise(&mut self, irq: u8) {
        if irq < 8 {
            self.master.irr |= 1 << irq;
        } else {
            self.slave.irr |= 1 << (irq - 8);
        }
    }

    /// Take the next interrupt to deliver, as a vector, marking it in
    /// service: the guest's INTA cycle.
    pub fn acknowledge(&mut self) -> Option<u8> {
        if self.slave.pending().is_some() {
            self.master.irr |= 1 << 2;
        }
        let line = self.master.pending()?;
        if line == 2 {
            let Some(slave_line) = self.slave.pending() else {
                self.master.irr &= !(1 << 2);
                return None;
            };
            self.master.acknowledge(2);
            self.slave.acknowledge(slave_line);
            return Some(self.slave.base + slave_line);
        }
        self.master.acknowledge(line);
        Some(self.master.base + line)
    }

    pub fn read(&self, port: u16) -> u8 {
        match port {
            0x20 => self.master.read_command(),
            0x21 => self.master.imr,
            0xA0 => self.slave.read_command(),
            _ => self.slave.imr,
        }
    }

    pub fn write(&mut self, port: u16, value: u8) {
        match port {
            0x20 => self.master.write_command(value),
            0x21 => self.master.write_data(value),
            0xA0 => self.slave.write_command(value),
            _ => self.slave.write_data(value),
        }
    }
}

// ---------------------------------------------------------------------------
// 8254 PIT
// ---------------------------------------------------------------------------

/// The PIT's input clock.
const PIT_HZ: u64 = 1_193_182;

#[derive(Default, Clone, Copy)]
struct Channel {
    mode: u8,
    access: u8,
    reload: u32,
    /// When the count was loaded, in host nanoseconds; `None` until it is.
    start: Option<u64>,
    low_written: Option<u8>,
    read_high_next: bool,
    latch: Option<u16>,
    /// Channel 0's next interrupt.
    next_irq: Option<u64>,
}

impl Channel {
    fn elapsed_ticks(&self, now: u64) -> u64 {
        self.start.map_or(0, |start| ((now.saturating_sub(start)) as u128 * PIT_HZ as u128 / 1_000_000_000) as u64)
    }

    fn periodic(&self) -> bool {
        matches!(self.mode, 2 | 3 | 6 | 7)
    }

    fn count(&self, now: u64) -> u16 {
        let reload = self.reload as u64;
        let elapsed = self.elapsed_ticks(now);
        if self.periodic() {
            (reload - elapsed % reload) as u16
        } else {
            (reload.wrapping_sub(elapsed) & 0xFFFF) as u16
        }
    }

    fn output(&self, now: u64) -> bool {
        let elapsed = self.elapsed_ticks(now);
        match self.mode {
            0 | 1 => elapsed >= self.reload as u64,
            3 | 7 => elapsed % self.reload as u64 >= (self.reload as u64) / 2,
            _ => true,
        }
    }

    fn ticks_to_ns(ticks: u64) -> u64 {
        (ticks as u128 * 1_000_000_000 / PIT_HZ as u128) as u64
    }
}

/// The 8254 timer and port 0x61, which gates and reads its channel 2.
pub struct Pit {
    channels: [Channel; 3],
    port_b: u8,
    refresh: bool,
}

impl Pit {
    pub fn new() -> Self {
        let channel = Channel { reload: 0x10000, access: 3, ..Channel::default() };
        Self { channels: [channel; 3], port_b: 0, refresh: false }
    }

    /// When channel 0 next interrupts.
    pub fn next_irq(&self) -> Option<u64> {
        self.channels[0].next_irq
    }

    /// Raise IRQ 0 if channel 0 has come due.
    pub fn tick(&mut self, now: u64, pic: &mut Pic) {
        let channel = &mut self.channels[0];
        let Some(due) = channel.next_irq else { return };
        if now < due {
            return;
        }
        pic.raise(0);
        channel.next_irq = if channel.periodic() {
            let period = Channel::ticks_to_ns(channel.reload as u64).max(100_000);
            // A guest that fell far behind takes one tick, not a burst.
            let next = due + period;
            Some(if next <= now { now + period } else { next })
        } else {
            None
        };
    }

    fn load(&mut self, index: usize, value: u32, now: u64) {
        let channel = &mut self.channels[index];
        channel.reload = if value == 0 { 0x10000 } else { value };
        channel.start = Some(now);
        if index == 0 {
            channel.next_irq = Some(now + Channel::ticks_to_ns(channel.reload as u64));
        }
    }

    pub fn read(&mut self, port: u16, now: u64) -> u8 {
        if port == 0x61 {
            self.refresh = !self.refresh;
            let out = self.channels[2].output(now) as u8;
            return (self.port_b & 0x0F) | (out << 5) | ((self.refresh as u8) << 4);
        }
        let index = (port - 0x40) as usize;
        if index > 2 {
            return 0xFF;
        }
        let channel = &mut self.channels[index];
        let value = channel.latch.unwrap_or_else(|| channel.count(now));
        let byte = match channel.access {
            1 => value as u8,
            2 => (value >> 8) as u8,
            _ => {
                let high = channel.read_high_next;
                channel.read_high_next = !high;
                if high {
                    channel.latch = None;
                    (value >> 8) as u8
                } else {
                    value as u8
                }
            }
        };
        if channel.access != 3 {
            channel.latch = None;
        }
        byte
    }

    pub fn write(&mut self, port: u16, value: u8, now: u64) {
        match port {
            0x61 => {
                // Gate 2 rising restarts channel 2's count.
                if value & 1 != 0 && self.port_b & 1 == 0 {
                    self.channels[2].start = Some(now);
                }
                self.port_b = value;
            }
            0x43 => {
                let index = (value >> 6) as usize;
                if index == 3 {
                    // Read-back: latch the counts named.
                    for i in 0..3 {
                        if value & (2 << i) != 0 && value & 0x20 == 0 {
                            self.channels[i].latch = Some(self.channels[i].count(now));
                        }
                    }
                    return;
                }
                let channel = &mut self.channels[index];
                let access = (value >> 4) & 3;
                if access == 0 {
                    channel.latch = Some(channel.count(now));
                    channel.read_high_next = false;
                    return;
                }
                channel.access = access;
                channel.mode = (value >> 1) & 7;
                channel.low_written = None;
                channel.read_high_next = false;
                if index == 0 {
                    // Programming the mode stops the count until it loads.
                    channel.next_irq = None;
                }
            }
            0x40..=0x42 => {
                let index = (port - 0x40) as usize;
                let channel = &mut self.channels[index];
                match channel.access {
                    1 => self.load(index, value as u32, now),
                    2 => self.load(index, (value as u32) << 8, now),
                    _ => match channel.low_written.take() {
                        None => channel.low_written = Some(value),
                        Some(low) => self.load(index, low as u32 | ((value as u32) << 8), now),
                    },
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 16550 UART
// ---------------------------------------------------------------------------

/// A 16550A at 0x3F8 on IRQ 4.
#[derive(Default)]
pub struct Serial {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    fcr: u8,
    dll: u8,
    dlm: u8,
    /// Set when the transmitter has gone empty with its interrupt enabled,
    /// and cleared when IIR reports it.
    thre_pending: bool,
    pub input: VecDeque<u8>,
    pub output: Vec<u8>,
}

pub const SERIAL_IRQ: u8 = 4;

impl Serial {
    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    /// Whether the line wants an interrupt now.
    pub fn interrupt(&self) -> bool {
        (self.ier & 1 != 0 && !self.input.is_empty()) || (self.ier & 2 != 0 && self.thre_pending)
    }

    pub fn read(&mut self, offset: u16) -> u8 {
        match offset {
            0 if self.dlab() => self.dll,
            0 => self.input.pop_front().unwrap_or(0),
            1 if self.dlab() => self.dlm,
            1 => self.ier,
            2 => {
                let fifo = if self.fcr & 1 != 0 { 0xC0 } else { 0 };
                if self.ier & 1 != 0 && !self.input.is_empty() {
                    fifo | 0x04
                } else if self.ier & 2 != 0 && self.thre_pending {
                    self.thre_pending = false;
                    fifo | 0x02
                } else {
                    fifo | 0x01
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60 | !self.input.is_empty() as u8,
            6 => {
                if self.mcr & 0x10 != 0 {
                    // Loopback: the modem outputs come back as inputs.
                    ((self.mcr & 0x0C) << 4) | ((self.mcr & 0x01) << 5) | ((self.mcr & 0x02) << 3)
                } else {
                    0xB0
                }
            }
            _ => self.scr,
        }
    }

    /// A register write. Returns true if it should raise the interrupt line.
    pub fn write(&mut self, offset: u16, value: u8) -> bool {
        match offset {
            0 if self.dlab() => self.dll = value,
            0 => {
                if self.mcr & 0x10 != 0 {
                    self.input.push_back(value);
                } else {
                    self.output.push(value);
                }
                self.thre_pending = true;
                return self.interrupt();
            }
            1 if self.dlab() => self.dlm = value,
            1 => {
                let was = self.ier;
                self.ier = value & 0x0F;
                // Enabling the transmitter interrupt with the transmitter
                // empty interrupts at once.
                if self.ier & 2 != 0 && was & 2 == 0 {
                    self.thre_pending = true;
                }
                return self.interrupt();
            }
            2 => self.fcr = value,
            3 => self.lcr = value,
            4 => self.mcr = value & 0x1F,
            7 => self.scr = value,
            _ => {}
        }
        false
    }
}

// ---------------------------------------------------------------------------
// CMOS / RTC
// ---------------------------------------------------------------------------

/// The CMOS clock, telling the host's wall-clock time in BCD.
#[derive(Default)]
pub struct Cmos {
    index: u8,
}

fn bcd(value: u64) -> u8 {
    (((value / 10) << 4) | (value % 10)) as u8
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe as i64 + era * 400 + (month <= 2) as i64;
    (year, month, day)
}

impl Cmos {
    pub fn write(&mut self, port: u16, value: u8) {
        if port == 0x70 {
            self.index = value & 0x7F;
        }
    }

    pub fn read(&self, port: u16, realtime_ns: u64) -> u8 {
        if port == 0x70 {
            return self.index;
        }
        let secs = realtime_ns / 1_000_000_000;
        let (year, month, day) = civil((secs / 86_400) as i64);
        let of_day = secs % 86_400;
        match self.index {
            0x00 => bcd(of_day % 60),
            0x02 => bcd(of_day / 60 % 60),
            0x04 => bcd(of_day / 3600),
            0x06 => bcd(((secs / 86_400 + 4) % 7) + 1),
            0x07 => bcd(day),
            0x08 => bcd(month),
            0x09 => bcd(year as u64 % 100),
            0x32 => bcd(year as u64 / 100),
            0x0A => 0x26,
            0x0B => 0x02,
            0x0D => 0x80,
            _ => 0,
        }
    }
}
