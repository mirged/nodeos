//! An xHCI host controller driver, in ring 3, for keyboards and mice.
//!
//! This is deliberately the smallest xHCI driver that makes a real machine's
//! USB keyboard and mouse work, and it is organised the way the specification
//! is:
//!
//! * **Ownership.** Firmware drives USB itself until an OS takes over -- that
//!   is how the keyboard works in the boot menu -- and an xHCI controller says
//!   so in its "USB legacy support" capability. The driver asks for the
//!   controller, waits for the firmware to let go, and turns its SMIs off;
//!   without this, firmware and driver both program the controller.
//! * **Rings.** Commands, transfers and events all travel in rings of 16-byte
//!   TRBs in DMA memory, each owned alternately by the driver and the
//!   controller according to a cycle bit. There is one command ring, one
//!   event ring, and a transfer ring per endpoint in use.
//! * **Contexts.** Each device has a slot context and endpoint contexts the
//!   controller keeps; the driver proposes changes through an input context.
//! * **Enumeration.** Reset the port, enable a slot, address the device,
//!   read its descriptors, configure it, and set up an interrupt endpoint
//!   for each keyboard, mouse or hub interface found.
//!
//! Interrupts are not used: the main loop polls the event ring every
//! millisecond, which is as often as a full-speed mouse reports anyway.
//! Hubs are supported (USB 2.0 ones; the keyboard and mouse ports of a USB 3
//! hub are on its USB 2.0 half), so is hot-plugging. Keyboards and mice speak
//! the HID boot protocol, which every keyboard and nearly every mouse offers.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};

use libnode::device::Device;
use libnode::mem::Mapping;
use libnode::{println, Error};
use nodeos_abi::types::MapFlags;

use crate::dma::{Page, Pool};
use crate::hid::{self, Keyboard};
use crate::{now, sleep_ms, Input};

// TRB types.
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_ENDPOINT: u32 = 14;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const EVENT_TRANSFER: u32 = 32;
const EVENT_COMMAND: u32 = 33;
const EVENT_PORT: u32 = 34;

// Completion codes.
const CC_SUCCESS: u32 = 1;
const CC_STALL: u32 = 6;
const CC_SHORT_PACKET: u32 = 13;

/// TRBs in a one-page ring; the last one is the link back to the start.
const RING_TRBS: usize = 256;

// Operational registers.
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;
const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const STS_HALTED: u32 = 1 << 0;
const STS_NOT_READY: u32 = 1 << 11;

// PORTSC.
const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_POWER: u32 = 1 << 9;
const PORT_CONNECT_CHANGE: u32 = 1 << 17;
const PORT_RESET_CHANGE: u32 = 1 << 21;
/// Every write-1-to-clear change bit.
const PORT_CHANGES: u32 = 0x7F << 17;

// Protocol speed ids, as PORTSC and the slot context use them.
const SPEED_FULL: u8 = 1;
const SPEED_LOW: u8 = 2;
const SPEED_HIGH: u8 = 3;

/// The bits of PORTSC that are safe to write back as read: everything that
/// is neither write-1-to-clear (which would acknowledge a change) nor PED
/// (which would disable the port).
fn port_neutral(value: u32) -> u32 {
    value & ((1 << 0) | (1 << 3) | (0xF << 10) | (1 << 30) | (0xF << 5) | (1 << 9) | (0x3 << 14) | (0x7 << 25))
}

/// Why a transfer or command did not succeed. (Read through `Debug`.)
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub enum Fail {
    /// The controller reported this completion code.
    Code(u32),
    TimedOut,
    Kernel(Error),
    /// Nothing to drive here.
    Unsupported,
}

impl From<Error> for Fail {
    fn from(error: Error) -> Self {
        Fail::Kernel(error)
    }
}

type R<T> = Result<T, Fail>;

/// The controller's registers.
struct Mmio {
    base: u64,
}

impl Mmio {
    fn r32(&self, offset: u64) -> u32 {
        // SAFETY: `offset` is inside the controller's mapped register window.
        unsafe { core::ptr::read_volatile((self.base + offset) as *const u32) }
    }

    fn w32(&self, offset: u64, value: u32) {
        // SAFETY: as `r32`.
        unsafe { core::ptr::write_volatile((self.base + offset) as *mut u32, value) }
    }

    fn w64(&self, offset: u64, value: u64) {
        self.w32(offset, value as u32);
        self.w32(offset + 4, (value >> 32) as u32);
    }
}

/// A one-page ring of TRBs the driver produces and the controller consumes.
struct Ring {
    page: Page,
    index: usize,
    cycle: bool,
}

impl Ring {
    fn new(page: Page) -> Self {
        let link = (RING_TRBS - 1) * 16;
        page.write64(link, page.phys);
        // Toggle Cycle: the controller flips its cycle state on the way past.
        page.write32(link + 12, (TRB_LINK << 10) | (1 << 1));
        Self { page, index: 0, cycle: true }
    }

    /// Hand one TRB to the controller; returns its physical address.
    fn push(&mut self, trb: [u32; 4]) -> u64 {
        let at = self.index * 16;
        self.page.write32(at, trb[0]);
        self.page.write32(at + 4, trb[1]);
        self.page.write32(at + 8, trb[2]);
        // The cycle bit goes last: it is what makes the TRB the controller's.
        fence(Ordering::SeqCst);
        self.page.write32(at + 12, (trb[3] & !1) | self.cycle as u32);
        let phys = self.page.phys + at as u64;
        self.index += 1;
        if self.index == RING_TRBS - 1 {
            let link = (RING_TRBS - 1) * 16;
            let control = self.page.read32(link + 12);
            fence(Ordering::SeqCst);
            self.page.write32(link + 12, (control & !1) | self.cycle as u32);
            self.index = 0;
            self.cycle = !self.cycle;
        }
        phys
    }

    /// The dequeue pointer a context should start this ring at: where the
    /// next TRB will go, with the cycle state in bit 0.
    fn dequeue(&self) -> u64 {
        (self.page.phys + self.index as u64 * 16) | self.cycle as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PortState {
    Empty,
    Device(u8),
    /// Enumeration failed; try again after the device is unplugged.
    Failed,
}

enum Kind {
    Keyboard(Keyboard),
    Mouse,
    Hub,
}

/// An interrupt IN endpoint with a transfer always outstanding.
struct Endpoint {
    dci: u8,
    ring: Ring,
    buffer: Page,
    len: u16,
    interval: u8,
    kind: Kind,
}

struct HubPorts {
    ports: Vec<PortState>,
}

/// One addressed device.
struct Slot {
    speed: u8,
    route: u32,
    root_port: u8,
    depth: u8,
    /// The high-speed hub and port a low- or full-speed device's traffic is
    /// translated by, or zeros.
    tt: (u8, u8),
    input: Page,
    output: Page,
    ep0: Ring,
    /// Data stage buffer for control transfers.
    buffer: Page,
    mps0: u16,
    endpoints: Vec<Endpoint>,
    hub: Option<HubPorts>,
    label: String,
}

/// What a configuration descriptor offers that this driver can use.
struct Wanted {
    interface: u8,
    subclass: u8,
    kind: u8, // 1 keyboard, 2 mouse, 9 hub
    endpoint: u8,
    mps: u16,
    interval: u8,
}

pub struct Controller {
    pub name: String,
    device: Device,
    _mapping: Mapping,
    regs: Mmio,
    op: u64,
    rt: u64,
    db: u64,
    /// Context size: 32 or 64 bytes.
    ctx: usize,
    ports: u8,
    pool: Pool,
    dcbaa: Page,
    cmd: Ring,
    events: Page,
    event_index: usize,
    event_cycle: bool,
    slots: Vec<Option<Slot>>,
    root: Vec<PortState>,
    cmd_done: Option<(u64, u32, u8)>,
    ctl_done: Option<(u8, u32)>,
    root_changed: bool,
    hubs_changed: Vec<u8>,
    halted: Vec<(u8, u8)>,
    next_scan: u64,
}

impl Controller {
    /// Take the controller from the firmware, reset it, and start it.
    pub fn new(device: Device, name: String) -> R<Self> {
        let info = device.info()?;
        if info.mmio_len == 0 {
            return Err(Fail::Unsupported);
        }
        let mapping = device.map(info.mmio_len, MapFlags::READ.or(MapFlags::WRITE).or(MapFlags::DEVICE))?;
        let regs = Mmio { base: mapping.base() };
        let caplength = (regs.r32(0) & 0xFF) as u64;
        let hcs1 = regs.r32(0x04);
        let hcs2 = regs.r32(0x08);
        let hcc1 = regs.r32(0x10);
        let db = (regs.r32(0x14) & !0x3) as u64;
        let rt = (regs.r32(0x18) & !0x1F) as u64;
        let max_slots = (hcs1 & 0xFF) as u8;
        let ports = (hcs1 >> 24) as u8;
        let ctx = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
        let op = caplength;
        println!(
            "{name}: xHCI {:04x}:{:04x}, {} ports, {} slots, {}-byte contexts",
            info.vendor, info.device, ports, max_slots, ctx
        );

        take_from_firmware(&regs, hcc1, &name);

        // Stop, then reset.
        if regs.r32(op + USBCMD) & CMD_RUN != 0 {
            regs.w32(op + USBCMD, regs.r32(op + USBCMD) & !CMD_RUN);
            wait_for(|| regs.r32(op + USBSTS) & STS_HALTED != 0, 50);
        }
        regs.w32(op + USBCMD, CMD_RESET);
        // Some Intel controllers must not be touched for a moment after reset.
        sleep_ms(10);
        if !wait_for(|| regs.r32(op + USBCMD) & CMD_RESET == 0 && regs.r32(op + USBSTS) & STS_NOT_READY == 0, 1000) {
            println!("{name}: controller did not come out of reset");
            return Err(Fail::TimedOut);
        }

        regs.w32(op + CONFIG, max_slots as u32);
        let mut pool = Pool::new();
        let dcbaa = pool.alloc(&device)?;

        let scratchpads = (((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F);
        if scratchpads > 0 {
            if scratchpads > 512 {
                return Err(Fail::Unsupported);
            }
            let array = pool.alloc(&device)?;
            for index in 0..scratchpads as usize {
                let page = pool.alloc(&device)?;
                array.write64(index * 8, page.phys);
            }
            dcbaa.write64(0, array.phys);
        }
        regs.w64(op + DCBAAP, dcbaa.phys);

        let cmd = Ring::new(pool.alloc(&device)?);
        regs.w64(op + CRCR, cmd.page.phys | 1);

        // One event ring segment, one page, on interrupter 0. Polled: its
        // interrupt stays disabled.
        let events = pool.alloc(&device)?;
        let erst = pool.alloc(&device)?;
        erst.write64(0, events.phys);
        erst.write32(8, RING_TRBS as u32);
        let interrupter = rt + 0x20;
        regs.w32(interrupter + 0x08, 1);
        regs.w64(interrupter + 0x18, events.phys);
        regs.w64(interrupter + 0x10, erst.phys);

        regs.w32(op + USBCMD, CMD_RUN);
        if !wait_for(|| regs.r32(op + USBSTS) & STS_HALTED == 0, 100) {
            println!("{name}: controller did not start");
            return Err(Fail::TimedOut);
        }

        // Port power, where the controller leaves it to software.
        if hcc1 & (1 << 3) != 0 {
            for port in 0..ports as u64 {
                let at = op + 0x400 + 0x10 * port;
                let value = regs.r32(at);
                if value & PORT_POWER == 0 {
                    regs.w32(at, port_neutral(value) | PORT_POWER);
                }
            }
            sleep_ms(20);
        }

        let mut slots = Vec::new();
        slots.resize_with(max_slots as usize + 1, || None);
        Ok(Self {
            name,
            device,
            _mapping: mapping,
            regs,
            op,
            rt,
            db,
            ctx,
            ports,
            pool,
            dcbaa,
            cmd,
            events,
            event_index: 0,
            event_cycle: true,
            slots,
            root: vec![PortState::Empty; ports as usize],
            cmd_done: None,
            ctl_done: None,
            root_changed: true,
            hubs_changed: Vec::new(),
            halted: Vec::new(),
            next_scan: 0,
        })
    }

    /// One turn of the driver: events, then whatever they asked for.
    pub fn service(&mut self, input: &Input) {
        self.poll(input);
        let now = now();
        // Ports are also rescanned every second, in case an event was missed.
        if self.root_changed || now >= self.next_scan {
            self.root_changed = false;
            self.next_scan = now + 1_000_000_000;
            self.scan_root(input);
        }
        while let Some(hub) = self.hubs_changed.pop() {
            self.scan_hub(hub, input);
        }
        while let Some((slot, dci)) = self.halted.pop() {
            self.recover(slot, dci, input);
        }
        for slot in self.slots.iter_mut().flatten() {
            for endpoint in &mut slot.endpoints {
                if let Kind::Keyboard(keyboard) = &mut endpoint.kind {
                    keyboard.tick(&input.keyboard, now);
                }
            }
        }
    }

    // ---- Events ------------------------------------------------------------

    fn poll(&mut self, input: &Input) {
        let mut consumed = false;
        loop {
            let at = self.event_index * 16;
            let control = self.events.read32(at + 12);
            if (control & 1 != 0) != self.event_cycle {
                break;
            }
            fence(Ordering::SeqCst);
            let trb = [self.events.read32(at), self.events.read32(at + 4), self.events.read32(at + 8), control];
            self.event_index += 1;
            if self.event_index == RING_TRBS {
                self.event_index = 0;
                self.event_cycle = !self.event_cycle;
            }
            consumed = true;
            self.event(trb, input);
        }
        if consumed {
            // Tell the controller how far the driver has read; bit 3 clears
            // the event handler busy flag.
            let dequeue = self.events.phys + self.event_index as u64 * 16;
            self.regs.w64(self.rt + 0x20 + 0x18, dequeue | (1 << 3));
        }
    }

    fn event(&mut self, trb: [u32; 4], input: &Input) {
        let kind = (trb[3] >> 10) & 0x3F;
        let code = trb[2] >> 24;
        let slot = (trb[3] >> 24) as u8;
        match kind {
            EVENT_COMMAND => self.cmd_done = Some((trb[0] as u64 | (trb[1] as u64) << 32, code, slot)),
            EVENT_PORT => self.root_changed = true,
            EVENT_TRANSFER => {
                let dci = ((trb[3] >> 16) & 0x1F) as u8;
                if dci == 1 {
                    self.ctl_done = Some((slot, code));
                    return;
                }
                let residual = trb[2] & 0xFF_FFFF;
                let Some(Some(device)) = self.slots.get_mut(slot as usize) else { return };
                let Some(endpoint) = device.endpoints.iter_mut().find(|endpoint| endpoint.dci == dci) else {
                    return;
                };
                if code != CC_SUCCESS && code != CC_SHORT_PACKET {
                    // Unplugged mid-transfer, or stalled: the port scan deals
                    // with the first, `recover` with the second.
                    if code == CC_STALL {
                        self.halted.push((slot, dci));
                    }
                    return;
                }
                let length = (endpoint.len as u32).saturating_sub(residual) as usize;
                let mut report = [0u8; 64];
                let length = length.min(report.len());
                report[..length].copy_from_slice(endpoint.buffer.bytes(0, length));
                match &mut endpoint.kind {
                    Kind::Keyboard(keyboard) => keyboard.report(&report[..length], &input.keyboard, now()),
                    Kind::Mouse => hid::mouse_report(&report[..length], &input.mouse),
                    Kind::Hub => self.hubs_changed.push(slot),
                }
                let trb = interrupt_trb(endpoint);
                endpoint.ring.push(trb);
                self.regs.w32(self.db + 4 * slot as u64, dci as u32);
            }
            _ => {}
        }
    }

    /// Wait for `done` to be filled by an event, polling meanwhile.
    fn wait_event<T: Copy>(&mut self, input: &Input, timeout_ms: u64, take: fn(&mut Self) -> Option<T>) -> R<T> {
        let deadline = now() + timeout_ms * 1_000_000;
        let mut spins = 0u32;
        loop {
            self.poll(input);
            if let Some(value) = take(self) {
                return Ok(value);
            }
            if now() > deadline {
                return Err(Fail::TimedOut);
            }
            spins += 1;
            if spins < 200 {
                libnode::yield_now();
            } else {
                sleep_ms(1);
            }
        }
    }

    fn command(&mut self, trb: [u32; 4], input: &Input) -> R<u8> {
        self.cmd_done = None;
        let pointer = self.cmd.push(trb);
        self.regs.w32(self.db, 0);
        loop {
            let (done, code, slot) = self.wait_event(input, 3000, |this| this.cmd_done.take())?;
            if done != pointer {
                continue;
            }
            return if code == CC_SUCCESS { Ok(slot) } else { Err(Fail::Code(code)) };
        }
    }

    fn doorbell(&self, slot: u8, dci: u8) {
        self.regs.w32(self.db + 4 * slot as u64, dci as u32);
    }

    // ---- Control transfers -------------------------------------------------

    /// A control transfer on endpoint 0, with no data stage or an IN one:
    /// the data lands in the slot's buffer, `length` bytes of it.
    #[allow(clippy::too_many_arguments)]
    fn control(
        &mut self,
        slot: u8,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        input: &Input,
    ) -> R<()> {
        let device = self.slots[slot as usize].as_mut().ok_or(Fail::Unsupported)?;
        let inbound = request_type & 0x80 != 0;
        let transfer_type = if length == 0 { 0 } else if inbound { 3 } else { 2 };
        device.ep0.push([
            request_type as u32 | (request as u32) << 8 | (value as u32) << 16,
            index as u32 | (length as u32) << 16,
            8,
            (TRB_SETUP << 10) | (1 << 6) | (transfer_type << 16),
        ]);
        if length > 0 {
            let buffer = device.buffer.phys;
            device.ep0.push([buffer as u32, (buffer >> 32) as u32, length as u32, (TRB_DATA << 10) | ((inbound as u32) << 16)]);
        }
        // The status stage goes the other way from the data, IN when none.
        let status_in = !(length > 0 && inbound);
        device.ep0.push([0, 0, 0, (TRB_STATUS << 10) | (1 << 5) | ((status_in as u32) << 16)]);
        self.ctl_done = None;
        self.doorbell(slot, 1);
        let code = loop {
            let (done, code) = self.wait_event(input, 2000, |this| this.ctl_done.take())?;
            if done == slot {
                break code;
            }
        };
        match code {
            CC_SUCCESS | CC_SHORT_PACKET => Ok(()),
            CC_STALL => {
                // A stall halts endpoint 0. Reset it and move its dequeue
                // pointer past the abandoned TRBs, so the next request works.
                let _ = self.command([0, 0, 0, (TRB_RESET_ENDPOINT << 10) | (1 << 16) | (slot as u32) << 24], input);
                if let Some(device) = self.slots[slot as usize].as_ref() {
                    let dequeue = device.ep0.dequeue();
                    let _ = self.command(
                        [dequeue as u32, (dequeue >> 32) as u32, 0, (TRB_SET_TR_DEQUEUE << 10) | (1 << 16) | (slot as u32) << 24],
                        input,
                    );
                }
                Err(Fail::Code(code))
            }
            code => Err(Fail::Code(code)),
        }
    }

    fn data(&self, slot: u8, length: usize) -> Vec<u8> {
        match self.slots[slot as usize].as_ref() {
            Some(device) => device.buffer.bytes(0, length).to_vec(),
            None => vec![0; length],
        }
    }

    // ---- Root ports ----------------------------------------------------------

    fn scan_root(&mut self, input: &Input) {
        for port in 1..=self.ports {
            let at = self.op + 0x400 + 0x10 * (port as u64 - 1);
            let value = self.regs.r32(at);
            if value & PORT_CHANGES != 0 {
                self.regs.w32(at, port_neutral(value) | (value & PORT_CHANGES));
            }
            let index = port as usize - 1;
            let connected = value & PORT_CONNECTED != 0;
            if !connected || value & PORT_CONNECT_CHANGE != 0 {
                if let PortState::Device(slot) = self.root[index] {
                    self.detach(slot, input);
                }
                self.root[index] = PortState::Empty;
            }
            if !connected || self.root[index] != PortState::Empty {
                continue;
            }
            // USB 2.0 ports need a reset to be enabled; USB 3 ports enable
            // themselves once the link trains.
            if value & PORT_ENABLED == 0 {
                let value = self.regs.r32(at);
                self.regs.w32(at, port_neutral(value) | PORT_RESET);
                let regs = &self.regs;
                wait_for(|| regs.r32(at) & PORT_RESET_CHANGE != 0, 500);
                let value = self.regs.r32(at);
                self.regs.w32(at, port_neutral(value) | (value & PORT_CHANGES));
                if value & PORT_ENABLED == 0 {
                    continue;
                }
                sleep_ms(10);
            }
            let speed = ((self.regs.r32(at) >> 10) & 0xF) as u8;
            self.root[index] = match self.attach(speed, port, 0, 0, (0, 0), input) {
                Ok(slot) => PortState::Device(slot),
                Err(error) => {
                    println!("{}: port {port}: device not set up ({error:?})", self.name);
                    PortState::Failed
                }
            };
        }
    }

    // ---- Hubs ------------------------------------------------------------

    fn scan_hub(&mut self, hub: u8, input: &Input) {
        let Some(device) = self.slots[hub as usize].as_ref() else { return };
        let Some(ports) = device.hub.as_ref().map(|hub| hub.ports.len() as u8) else { return };
        let (hub_speed, hub_route, hub_depth, hub_root, hub_tt) =
            (device.speed, device.route, device.depth, device.root_port, device.tt);
        for port in 1..=ports {
            let Some((status, change)) = self.hub_port_status(hub, port, input) else { continue };
            for (bit, feature) in [(0, 16u16), (1, 17), (2, 18), (3, 19), (4, 20)] {
                if change & (1 << bit) != 0 {
                    let _ = self.control(hub, 0x23, 1, feature, port as u16, 0, input);
                }
            }
            let state = match self.slots[hub as usize].as_ref().and_then(|device| device.hub.as_ref()) {
                Some(ports) => ports.ports[port as usize - 1],
                None => return,
            };
            let connected = status & 1 != 0;
            let mut state_now = state;
            if !connected || change & 1 != 0 {
                if let PortState::Device(slot) = state {
                    self.detach(slot, input);
                }
                state_now = PortState::Empty;
            }
            if connected && state_now == PortState::Empty && hub_depth < 4 {
                state_now = match self.hub_port_attach(hub, port, hub_speed, hub_route, hub_depth, hub_root, hub_tt, input) {
                    Ok(slot) => PortState::Device(slot),
                    Err(error) => {
                        println!("{}: hub {hub} port {port}: device not set up ({error:?})", self.name);
                        PortState::Failed
                    }
                };
            }
            if let Some(ports) = self.slots[hub as usize].as_mut().and_then(|device| device.hub.as_mut()) {
                ports.ports[port as usize - 1] = state_now;
            }
        }
    }

    fn hub_port_status(&mut self, hub: u8, port: u8, input: &Input) -> Option<(u16, u16)> {
        self.control(hub, 0xA3, 0, 0, port as u16, 4, input).ok()?;
        let data = self.data(hub, 4);
        Some((u16::from_le_bytes([data[0], data[1]]), u16::from_le_bytes([data[2], data[3]])))
    }

    #[allow(clippy::too_many_arguments)]
    fn hub_port_attach(
        &mut self,
        hub: u8,
        port: u8,
        hub_speed: u8,
        hub_route: u32,
        hub_depth: u8,
        hub_root: u8,
        hub_tt: (u8, u8),
        input: &Input,
    ) -> R<u8> {
        // Debounce, then reset the port and wait for the reset to finish.
        sleep_ms(100);
        self.control(hub, 0x23, 3, 4, port as u16, 0, input)?;
        let deadline = now() + 500_000_000;
        let status = loop {
            sleep_ms(10);
            if let Some((status, change)) = self.hub_port_status(hub, port, input) {
                if change & (1 << 4) != 0 {
                    let _ = self.control(hub, 0x23, 1, 20, port as u16, 0, input);
                    break status;
                }
            }
            if now() > deadline {
                return Err(Fail::TimedOut);
            }
        };
        if status & 2 == 0 {
            return Err(Fail::Unsupported);
        }
        sleep_ms(10);
        let speed = if status & (1 << 9) != 0 {
            SPEED_LOW
        } else if status & (1 << 10) != 0 {
            SPEED_HIGH
        } else {
            SPEED_FULL
        };
        let route = hub_route | ((port.min(15) as u32) << (4 * hub_depth as u32));
        // A low- or full-speed device behind a high-speed hub talks through
        // that hub's transaction translator; behind a slower hub, through
        // whichever translator that hub uses.
        let tt = if hub_speed == SPEED_HIGH && speed != SPEED_HIGH { (hub, port) } else { hub_tt };
        self.attach(speed, hub_root, route, hub_depth + 1, tt, input)
    }

    // ---- Devices -----------------------------------------------------------

    /// Enumerate the device behind a freshly reset port.
    fn attach(&mut self, speed: u8, root_port: u8, route: u32, depth: u8, tt: (u8, u8), input: &Input) -> R<u8> {
        let slot = self.command([0, 0, 0, TRB_ENABLE_SLOT << 10], input)?;
        if slot as usize >= self.slots.len() {
            return Err(Fail::Unsupported);
        }
        let pages = (|| -> Result<[Page; 4], Error> {
            Ok([
                self.pool.alloc(&self.device)?,
                self.pool.alloc(&self.device)?,
                self.pool.alloc(&self.device)?,
                self.pool.alloc(&self.device)?,
            ])
        })();
        let [input_ctx, output, ring, buffer] = match pages {
            Ok(pages) => pages,
            Err(error) => {
                let _ = self.command([0, 0, 0, (TRB_DISABLE_SLOT << 10) | (slot as u32) << 24], input);
                return Err(Fail::Kernel(error));
            }
        };
        self.dcbaa.write64(slot as usize * 8, output.phys);
        let mps0 = match speed {
            SPEED_LOW | SPEED_FULL => 8,
            SPEED_HIGH => 64,
            _ => 512,
        };
        self.slots[slot as usize] = Some(Slot {
            speed,
            route,
            root_port,
            depth,
            tt,
            input: input_ctx,
            output,
            ep0: Ring::new(ring),
            buffer,
            mps0,
            endpoints: Vec::new(),
            hub: None,
            label: String::new(),
        });
        match self.setup(slot, input) {
            Ok(()) => Ok(slot),
            Err(error) => {
                self.detach(slot, input);
                Err(error)
            }
        }
    }

    fn slot_context(&self, device: &Slot, entries: u8) -> [u32; 3] {
        let mut dw0 = device.route & 0xF_FFFF | (device.speed as u32) << 20 | (entries as u32) << 27;
        let mut dw1 = (device.root_port as u32) << 16;
        let mut dw2 = device.tt.0 as u32 | (device.tt.1 as u32) << 8;
        if let Some(hub) = &device.hub {
            dw0 |= 1 << 26;
            dw1 |= (hub.ports.len() as u32) << 24;
            // Think time: the longest, which is always safe.
            if device.speed == SPEED_HIGH {
                dw2 |= 3 << 16;
            }
        }
        [dw0, dw1, dw2]
    }

    fn setup(&mut self, slot: u8, input: &Input) -> R<()> {
        let ctx = self.ctx;
        {
            let device = self.slots[slot as usize].as_ref().ok_or(Fail::Unsupported)?;
            let page = device.input;
            page.zero();
            page.write32(4, 0b11); // add the slot and endpoint 0
            let slot_ctx = self.slot_context(device, 1);
            for (index, word) in slot_ctx.iter().enumerate() {
                page.write32(ctx + index * 4, *word);
            }
            let ep0 = ctx * 2;
            page.write32(ep0 + 4, (3 << 1) | (4 << 3) | (device.mps0 as u32) << 16);
            page.write64(ep0 + 8, device.ep0.dequeue());
            page.write32(ep0 + 16, 8);
            let phys = page.phys;
            self.command([phys as u32, (phys >> 32) as u32, 0, (TRB_ADDRESS_DEVICE << 10) | (slot as u32) << 24], input)?;
        }
        sleep_ms(2);

        // The first eight bytes of the device descriptor say how large
        // endpoint 0's packets really are.
        self.control(slot, 0x80, 6, 0x0100, 0, 8, input)?;
        let head = self.data(slot, 8);
        let speed = self.slots[slot as usize].as_ref().map_or(0, |device| device.speed);
        let mps0 = if speed >= 4 { 1u16 << head[7].min(10) } else { head[7] as u16 };
        let current = self.slots[slot as usize].as_ref().map_or(0, |device| device.mps0);
        if mps0 != 0 && mps0 != current {
            let device = self.slots[slot as usize].as_mut().ok_or(Fail::Unsupported)?;
            device.mps0 = mps0;
            let page = device.input;
            page.zero();
            page.write32(4, 0b10);
            let ep0 = ctx * 2;
            page.write32(ep0 + 4, (3 << 1) | (4 << 3) | (mps0 as u32) << 16);
            page.write64(ep0 + 8, device.ep0.dequeue());
            page.write32(ep0 + 16, 8);
            let phys = page.phys;
            self.command([phys as u32, (phys >> 32) as u32, 0, (TRB_EVALUATE_CONTEXT << 10) | (slot as u32) << 24], input)?;
        }

        self.control(slot, 0x80, 6, 0x0100, 0, 18, input)?;
        let descriptor = self.data(slot, 18);
        let vendor = u16::from_le_bytes([descriptor[8], descriptor[9]]);
        let product = u16::from_le_bytes([descriptor[10], descriptor[11]]);
        let device_class = descriptor[4];

        self.control(slot, 0x80, 6, 0x0200, 0, 9, input)?;
        let total = u16::from_le_bytes([self.data(slot, 9)[2], self.data(slot, 9)[3]]).clamp(9, 4096);
        self.control(slot, 0x80, 6, 0x0200, 0, total, input)?;
        let config = self.data(slot, total as usize);
        let configuration = config[5];
        let wanted = parse_configuration(&config, device_class);

        let label = alloc::format!("{vendor:04x}:{product:04x}");
        if let Some(device) = self.slots[slot as usize].as_mut() {
            device.label = label.clone();
        }
        if wanted.is_empty() {
            println!("{}: {label} (class {device_class:#04x}) is not a keyboard, mouse or hub; left alone", self.name);
            return Ok(());
        }

        self.control(slot, 0x00, 9, configuration as u16, 0, 0, input)?;

        // A hub's port count goes in its slot context, so it is read first.
        if wanted.iter().any(|want| want.kind == 9) {
            if speed > SPEED_HIGH {
                println!("{}: {label} is a USB 3 hub; its USB 2.0 half carries keyboards and mice", self.name);
                return Ok(());
            }
            self.control(slot, 0xA0, 6, 0x2900, 0, 9, input)?;
            let hub = self.data(slot, 9);
            let ports = hub[2].min(15);
            let power_on_ms = hub[5] as u64 * 2;
            if let Some(device) = self.slots[slot as usize].as_mut() {
                device.hub = Some(HubPorts { ports: vec![PortState::Empty; ports as usize] });
            }
            for port in 1..=ports {
                let _ = self.control(slot, 0x23, 3, 8, port as u16, 0, input);
            }
            sleep_ms(power_on_ms.max(100));
            println!("{}: {label}: hub with {ports} ports", self.name);
        }

        // Interrupt endpoints: a ring and a buffer each.
        let mut endpoints = Vec::new();
        for want in &wanted {
            let dci = (want.endpoint & 0x0F) * 2 + 1;
            let ring = Ring::new(self.pool.alloc(&self.device)?);
            let buffer = self.pool.alloc(&self.device)?;
            let interval = match speed {
                SPEED_LOW | SPEED_FULL => {
                    // bInterval is in milliseconds; xHCI wants 2^n x 125 us.
                    let frames = want.interval.max(1) as u32;
                    (31 - frames.leading_zeros() + 3).clamp(3, 10) as u8
                }
                _ => want.interval.clamp(1, 16) - 1,
            };
            let kind = match want.kind {
                1 => Kind::Keyboard(Keyboard::new()),
                2 => Kind::Mouse,
                _ => Kind::Hub,
            };
            endpoints.push(Endpoint { dci, ring, buffer, len: want.mps.min(64), interval, kind });
        }
        let max_dci = endpoints.iter().map(|endpoint| endpoint.dci).max().unwrap_or(1);
        {
            let device = self.slots[slot as usize].as_mut().ok_or(Fail::Unsupported)?;
            device.endpoints = endpoints;
        }
        {
            let device = self.slots[slot as usize].as_ref().ok_or(Fail::Unsupported)?;
            let page = device.input;
            page.zero();
            let mut add = 1u32;
            for endpoint in &device.endpoints {
                add |= 1 << endpoint.dci;
            }
            page.write32(4, add);
            let slot_ctx = self.slot_context(device, max_dci);
            for (index, word) in slot_ctx.iter().enumerate() {
                page.write32(ctx + index * 4, *word);
            }
            for endpoint in &device.endpoints {
                let at = ctx * (1 + endpoint.dci as usize);
                let mps = endpoint.len as u32;
                page.write32(at, (endpoint.interval as u32) << 16);
                page.write32(at + 4, (3 << 1) | (7 << 3) | mps << 16);
                page.write64(at + 8, endpoint.ring.dequeue());
                page.write32(at + 16, mps | mps << 16);
            }
            let phys = page.phys;
            self.command([phys as u32, (phys >> 32) as u32, 0, (TRB_CONFIGURE_ENDPOINT << 10) | (slot as u32) << 24], input)?;
        }

        for want in &wanted {
            match want.kind {
                1 | 2 => {
                    // Boot protocol, and (for keyboards) reports only on
                    // change. Either may stall on a device that only does
                    // the one thing anyway, which is fine.
                    if want.subclass == 1 {
                        let _ = self.control(slot, 0x21, 0x0B, 0, want.interface as u16, 0, input);
                    }
                    if want.kind == 1 {
                        let _ = self.control(slot, 0x21, 0x0A, 0, want.interface as u16, 0, input);
                    }
                    println!(
                        "{}: {label}: {} attached",
                        self.name,
                        if want.kind == 1 { "keyboard" } else { "mouse" }
                    );
                }
                _ => self.hubs_changed.push(slot),
            }
        }

        // Start every endpoint listening.
        let device = self.slots[slot as usize].as_mut().ok_or(Fail::Unsupported)?;
        let mut doorbells = Vec::new();
        for endpoint in &mut device.endpoints {
            let trb = interrupt_trb(endpoint);
            endpoint.ring.push(trb);
            doorbells.push(endpoint.dci);
        }
        for dci in doorbells {
            self.doorbell(slot, dci);
        }
        Ok(())
    }

    /// A stalled interrupt endpoint: reset it and listen again.
    fn recover(&mut self, slot: u8, dci: u8, input: &Input) {
        if self.slots.get(slot as usize).and_then(|device| device.as_ref()).is_none() {
            return;
        }
        let _ = self.command([0, 0, 0, (TRB_RESET_ENDPOINT << 10) | (dci as u32) << 16 | (slot as u32) << 24], input);
        let Some(device) = self.slots[slot as usize].as_mut() else { return };
        let Some(endpoint) = device.endpoints.iter_mut().find(|endpoint| endpoint.dci == dci) else { return };
        let dequeue = endpoint.ring.dequeue();
        let trb = interrupt_trb(endpoint);
        let _ = self.command(
            [dequeue as u32, (dequeue >> 32) as u32, 0, (TRB_SET_TR_DEQUEUE << 10) | (dci as u32) << 16 | (slot as u32) << 24],
            input,
        );
        if let Some(endpoint) =
            self.slots[slot as usize].as_mut().and_then(|device| device.endpoints.iter_mut().find(|endpoint| endpoint.dci == dci))
        {
            endpoint.ring.push(trb);
        }
        self.doorbell(slot, dci);
    }

    /// Forget a device (and, for a hub, everything behind it).
    fn detach(&mut self, slot: u8, input: &Input) {
        let Some(mut device) = self.slots.get_mut(slot as usize).and_then(Option::take) else { return };
        if let Some(hub) = device.hub.take() {
            for state in hub.ports {
                if let PortState::Device(child) = state {
                    self.detach(child, input);
                }
            }
        }
        for endpoint in &mut device.endpoints {
            if let Kind::Keyboard(keyboard) = &mut endpoint.kind {
                keyboard.release_all(&input.keyboard);
            }
        }
        if !device.label.is_empty() {
            println!("{}: {} detached", self.name, device.label);
        }
        let _ = self.command([0, 0, 0, (TRB_DISABLE_SLOT << 10) | (slot as u32) << 24], input);
        self.dcbaa.write64(slot as usize * 8, 0);
        for page in [device.input, device.output, device.ep0.page, device.buffer] {
            self.pool.free(page);
        }
        for endpoint in device.endpoints {
            self.pool.free(endpoint.ring.page);
            self.pool.free(endpoint.buffer);
        }
        self.hubs_changed.retain(|&hub| hub != slot);
        self.halted.retain(|&(halted, _)| halted != slot);
    }
}

/// The Normal TRB that asks for the next report.
fn interrupt_trb(endpoint: &Endpoint) -> [u32; 4] {
    let buffer = endpoint.buffer.phys;
    // Interrupt On Completion and On Short Packet.
    [buffer as u32, (buffer >> 32) as u32, endpoint.len as u32, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2)]
}

/// The keyboard, mouse and hub interfaces of a configuration, each with its
/// interrupt IN endpoint.
fn parse_configuration(config: &[u8], device_class: u8) -> Vec<Wanted> {
    let mut wanted = Vec::new();
    let mut at = 0;
    // (number, alternate, class, subclass, protocol) of the interface whose
    // endpoints come next.
    let mut current: Option<(u8, u8, u8, u8, u8)> = None;
    while at + 2 <= config.len() {
        let length = config[at] as usize;
        if length < 2 || at + length > config.len() {
            break;
        }
        let descriptor = &config[at..at + length];
        match descriptor[1] {
            4 if length >= 9 => {
                current = Some((descriptor[2], descriptor[3], descriptor[5], descriptor[6], descriptor[7]));
            }
            5 if length >= 7 => {
                if let Some((interface, alternate, class, subclass, protocol)) = current {
                    let address = descriptor[2];
                    let interrupt_in = address & 0x80 != 0 && descriptor[3] & 0x3 == 3;
                    let kind = match (class, protocol) {
                        (3, 1) => Some(1),
                        (3, 2) => Some(2),
                        (9, _) => Some(9),
                        _ if device_class == 9 => Some(9),
                        _ => None,
                    };
                    let taken = wanted.iter().any(|want: &Wanted| want.interface == interface);
                    if let (Some(kind), true, 0, false) = (kind, interrupt_in, alternate, taken) {
                        wanted.push(Wanted {
                            interface,
                            subclass,
                            kind,
                            endpoint: address,
                            mps: u16::from_le_bytes([descriptor[4], descriptor[5]]) & 0x7FF,
                            interval: descriptor[6],
                        });
                    }
                }
            }
            _ => {}
        }
        at += length;
    }
    wanted
}

/// Ask the firmware to let go of the controller, and stop its SMIs.
fn take_from_firmware(regs: &Mmio, hcc1: u32, name: &str) {
    let mut offset = ((hcc1 >> 16) & 0xFFFF) as u64 * 4;
    let mut guard = 0;
    while offset != 0 && guard < 64 {
        guard += 1;
        let value = regs.r32(offset);
        if value & 0xFF == 1 {
            const BIOS_OWNED: u32 = 1 << 16;
            const OS_OWNED: u32 = 1 << 24;
            if value & BIOS_OWNED != 0 {
                regs.w32(offset, value | OS_OWNED);
                if !wait_for(|| regs.r32(offset) & BIOS_OWNED == 0, 1000) {
                    println!("{name}: firmware did not release the controller; taking it anyway");
                    regs.w32(offset, (regs.r32(offset) & !BIOS_OWNED) | OS_OWNED);
                }
            }
            // Turn every SMI enable off and acknowledge the pending events,
            // as Linux does.
            let control = regs.r32(offset + 4);
            regs.w32(offset + 4, (control & ((0x7 << 1) | (0xFF << 5) | (0x7 << 17))) | (0x7 << 29));
            return;
        }
        let next = (value >> 8) & 0xFF;
        if next == 0 {
            break;
        }
        offset += next as u64 * 4;
    }
}

/// Poll `condition` for up to `timeout_ms`.
fn wait_for(mut condition: impl FnMut() -> bool, timeout_ms: u64) -> bool {
    let deadline = now() + timeout_ms * 1_000_000;
    loop {
        if condition() {
            return true;
        }
        if now() > deadline {
            return condition();
        }
        sleep_ms(1);
    }
}
