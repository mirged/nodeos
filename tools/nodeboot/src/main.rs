//! nodeboot: put the boot display on the monitor that is plugged in.
//!
//! NodeOS draws into the framebuffer the boot loader leaves behind, which on
//! a UEFI machine is whatever GOP (Graphics Output Protocol) instance GRUB
//! happens to find first. On a laptop with two GPUs that is the integrated
//! one, driving the built-in panel -- and on most gaming laptops the HDMI
//! port is wired to the *discrete* GPU, whose GOP firmware often does not
//! even start. A monitor on HDMI then stays dark however the kernel tries,
//! because the only thing that could light it, short of a full GPU driver, is
//! that GPU's own UEFI driver.
//!
//! So this runs first, as `\EFI\BOOT\BOOTX64.EFI`, and:
//!
//! 1. connects every controller (what the UEFI shell's `connect -r` does), so
//!    every GPU's GOP driver gets started;
//! 2. failing that, loads the GOP driver from the discrete GPU's option ROM;
//! 3. lists every GOP, the GPU it belongs to, and whether a monitor answered
//!    (EDID);
//! 4. picks the external monitor's GOP (or keeps the built-in screen, if told
//!    to) and disconnects every other GPU's, so that GRUB -- and through it
//!    the kernel -- can only find the one that was picked;
//! 5. writes what it saw to `\EFI\NODEOS\NODEBOOT.LOG` on the USB stick and
//!    starts GRUB from `\EFI\NODEOS\GRUBX64.EFI`.
//!
//! `\EFI\NODEOS\DISPLAY.CFG` holds `auto` (the default: an external monitor
//! if one answered), `external` or `internal`; pressing E or I during the
//! countdown does the same for one boot.

#![no_std]
#![no_main]

mod efi;

use core::ffi::c_void;
use core::fmt::Write;
use core::ptr::{null, null_mut};

use efi::*;

static mut SYSTEM: *mut SystemTable = null_mut();
static mut IMAGE: Handle = null_mut();

const LOG_LEN: usize = 32 * 1024;
static mut LOG: [u8; LOG_LEN] = [0; LOG_LEN];
static mut LOG_USED: usize = 0;

fn system() -> &'static SystemTable {
    // SAFETY: set once at entry, before anything reads it.
    unsafe { &*SYSTEM }
}

fn boot() -> &'static BootServices {
    // SAFETY: boot services are live for this program's whole run.
    unsafe { &*system().boot_services }
}

fn image() -> Handle {
    // SAFETY: as `system`.
    unsafe { IMAGE }
}

/// Console and log output.
struct Out;

impl Write for Out {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let mut buffer = [0u16; 130];
        let mut used = 0;
        let console = system().con_out;
        let flush = |buffer: &mut [u16; 130], used: &mut usize| {
            buffer[*used] = 0;
            if !console.is_null() {
                // SAFETY: a valid console protocol and a NUL-terminated string.
                unsafe { ((*console).output_string)(console, buffer.as_ptr()) };
            }
            *used = 0;
        };
        for ch in text.chars() {
            // SAFETY: single-threaded UEFI application.
            unsafe {
                let mut bytes = [0u8; 4];
                for &byte in ch.encode_utf8(&mut bytes).as_bytes() {
                    if LOG_USED < LOG_LEN {
                        LOG[LOG_USED] = byte;
                        LOG_USED += 1;
                    }
                }
            }
            if ch == '\n' {
                buffer[used] = b'\r' as u16;
                used += 1;
            }
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                buffer[used] = *unit;
                used += 1;
            }
            if used >= 126 {
                flush(&mut buffer, &mut used);
            }
        }
        flush(&mut buffer, &mut used);
        Ok(())
    }
}

macro_rules! say {
    ($($arg:tt)*) => {{ let _ = write!(Out, $($arg)*); }};
}

/// A NUL-terminated UTF-16 copy of `text`.
fn wide<const N: usize>(text: &str) -> [u16; N] {
    let mut out = [0u16; N];
    for (slot, unit) in out.iter_mut().zip(text.encode_utf16()).take(N - 1) {
        *slot = unit;
    }
    out
}

fn handles(by: u32, protocol: Option<&Guid>) -> &'static [Handle] {
    let mut count = 0usize;
    let mut buffer: *mut Handle = null_mut();
    let status = (boot().locate_handle_buffer)(
        by,
        protocol.map_or(null(), |guid| guid as *const Guid),
        null_mut(),
        &mut count,
        &mut buffer,
    );
    if is_error(status) || buffer.is_null() {
        return &[];
    }
    // SAFETY: the firmware allocated `count` handles at `buffer`; it is never
    // freed, which costs a few bytes of loader memory.
    unsafe { core::slice::from_raw_parts(buffer, count) }
}

fn protocol<T>(handle: Handle, guid: &Guid) -> Option<*mut T> {
    let mut interface: *mut c_void = null_mut();
    let status = (boot().handle_protocol)(handle, guid, &mut interface);
    if is_error(status) || interface.is_null() {
        None
    } else {
        Some(interface as *mut T)
    }
}

fn stall_ms(ms: usize) {
    (boot().stall)(ms * 1000);
}

/// What one GOP is attached to.
#[derive(Clone, Copy)]
struct Gop {
    handle: Handle,
    gop: *mut GraphicsOutput,
    /// The PCI function of the GPU that produced it, if found.
    gpu: Handle,
    bus: usize,
    device: usize,
    function: usize,
    vendor: u16,
    device_id: u16,
    monitor: bool,
    name: [u8; 14],
}

const MAX_GOPS: usize = 16;

fn pci_ids(pci: *mut PciIo) -> (u16, u16, u8) {
    let mut ids = 0u32;
    let mut class = 0u32;
    // SAFETY: a PciIo instance from the firmware; width 2 is 32-bit.
    unsafe {
        ((*pci).pci.read)(pci, 2, 0, 1, &mut ids as *mut u32 as *mut c_void);
        ((*pci).pci.read)(pci, 2, 8, 1, &mut class as *mut u32 as *mut c_void);
    }
    (ids as u16, (ids >> 16) as u16, (class >> 24) as u8)
}

fn location(pci: *mut PciIo) -> (usize, usize, usize) {
    let (mut segment, mut bus, mut device, mut function) = (0, 0, 0, 0);
    // SAFETY: as `pci_ids`.
    unsafe { ((*pci).get_location)(pci, &mut segment, &mut bus, &mut device, &mut function) };
    (bus, device, function)
}

fn vendor_name(vendor: u16) -> &'static str {
    match vendor {
        0x8086 => "Intel",
        0x10de => "NVIDIA",
        0x1002 => "AMD",
        0x1234 => "QEMU",
        0x1af4 => "virtio",
        _ => "unknown",
    }
}

/// The monitor name in an EDID, if it carries one.
fn monitor_name(edid: &[u8]) -> [u8; 14] {
    let mut name = [0u8; 14];
    for block in 0..4 {
        let at = 54 + block * 18;
        if edid.len() >= at + 18 && edid[at] == 0 && edid[at + 1] == 0 && edid[at + 3] == 0xFC {
            for (index, &byte) in edid[at + 5..at + 18].iter().enumerate() {
                if byte == b'\n' {
                    break;
                }
                name[index] = if byte.is_ascii_graphic() || byte == b' ' { byte } else { b'?' };
            }
        }
    }
    name
}

fn describe(handle: Handle) -> Option<Gop> {
    let gop = protocol::<GraphicsOutput>(handle, &GRAPHICS_OUTPUT)?;
    let mut gop_info = Gop {
        handle,
        gop,
        gpu: null_mut(),
        bus: 0,
        device: 0,
        function: 0,
        vendor: 0,
        device_id: 0,
        monitor: false,
        name: [0; 14],
    };
    if let Some(path) = protocol::<DevicePath>(handle, &DEVICE_PATH) {
        let mut cursor = path;
        let mut gpu: Handle = null_mut();
        if !is_error((boot().locate_device_path)(&PCI_IO, &mut cursor, &mut gpu)) {
            if let Some(pci) = protocol::<PciIo>(gpu, &PCI_IO) {
                let (vendor, device_id, _) = pci_ids(pci);
                let (bus, device, function) = location(pci);
                gop_info = Gop { gpu, bus, device, function, vendor, device_id, ..gop_info };
            }
        }
    }
    for guid in [&EDID_ACTIVE, &EDID_DISCOVERED] {
        if let Some(edid) = protocol::<Edid>(handle, guid) {
            // SAFETY: an EDID protocol instance: `size` bytes at `edid`.
            let (size, bytes) = unsafe { ((*edid).size, (*edid).edid) };
            if size >= 128 && !bytes.is_null() {
                gop_info.monitor = true;
                // SAFETY: as above.
                gop_info.name = monitor_name(unsafe { core::slice::from_raw_parts(bytes, size as usize) });
                break;
            }
        }
    }
    Some(gop_info)
}

fn all_gops(out: &mut [Option<Gop>; MAX_GOPS]) -> usize {
    let mut count = 0;
    *out = [None; MAX_GOPS];
    for &handle in handles(BY_PROTOCOL, Some(&GRAPHICS_OUTPUT)) {
        if count < MAX_GOPS {
            if let Some(gop) = describe(handle) {
                out[count] = Some(gop);
                count += 1;
            }
        }
    }
    count
}

fn log_gop(index: usize, gop: &Gop) {
    // SAFETY: the GOP's mode structure is the firmware's and valid.
    let (width, height, modes, base) = unsafe {
        let mode = &*(*gop.gop).mode;
        let info = if mode.info.is_null() { None } else { Some(&*mode.info) };
        (info.map_or(0, |i| i.horizontal), info.map_or(0, |i| i.vertical), mode.max_mode, mode.frame_buffer_base)
    };
    let name = core::str::from_utf8(&gop.name).unwrap_or("").trim_end_matches('\0');
    say!(
        "  GOP {index}: {} {:04x}:{:04x} at {:02x}:{:02x}.{}  {}x{}  {} modes  fb {:#x}  monitor: {}{}{}\n",
        vendor_name(gop.vendor),
        gop.vendor,
        gop.device_id,
        gop.bus,
        gop.device,
        gop.function,
        width,
        height,
        modes,
        base,
        if gop.monitor { "yes" } else { "no" },
        if name.is_empty() { "" } else { ", " },
        name
    );
    if let Some(path) = protocol::<DevicePath>(gop.handle, &DEVICE_PATH) {
        log_path("      path ", path);
    }
}

fn log_path(prefix: &str, path: *mut DevicePath) {
    let mut converter: *mut c_void = null_mut();
    if is_error((boot().locate_protocol)(&DEVICE_PATH_TO_TEXT, null_mut(), &mut converter)) || converter.is_null() {
        return;
    }
    let converter = converter as *mut DevicePathToText;
    // SAFETY: a firmware protocol; the result is a pool-allocated string.
    let text = unsafe { ((*converter).path_to_text)(path, false, false) };
    if text.is_null() {
        return;
    }
    say!("{prefix}");
    let mut at = 0;
    // SAFETY: NUL-terminated UTF-16 from the firmware.
    unsafe {
        while *text.add(at) != 0 && at < 300 {
            let unit = *text.add(at);
            say!("{}", char::from_u32(unit as u32).unwrap_or('?'));
            at += 1;
        }
    }
    say!("\n");
    (boot().free_pool)(text as *mut c_void);
}

/// `connect -r`: give every driver a chance at every controller.
fn connect_all() {
    for &handle in handles(ALL_HANDLES, None) {
        (boot().connect_controller)(handle, null_mut(), null_mut(), true);
    }
}

/// Start the UEFI drivers in display controllers' option ROMs that the
/// firmware did not start itself.
fn load_rom_drivers(gops: &[Option<Gop>]) -> usize {
    let mut started = 0;
    for &handle in handles(BY_PROTOCOL, Some(&PCI_IO)) {
        let Some(pci) = protocol::<PciIo>(handle, &PCI_IO) else { continue };
        let (vendor, device_id, class) = pci_ids(pci);
        if class != 0x03 || gops.iter().flatten().any(|gop| gop.gpu == handle) {
            continue;
        }
        let (bus, device, function) = location(pci);
        // SAFETY: fields of a firmware PciIo instance.
        let (rom, size) = unsafe { ((*pci).rom_image as *const u8, (*pci).rom_size as usize) };
        say!(
            "  {} {vendor:04x}:{device_id:04x} at {bus:02x}:{device:02x}.{function} has no GOP; option ROM: {} bytes\n",
            vendor_name(vendor),
            size
        );
        if rom.is_null() || size < 512 {
            continue;
        }
        // SAFETY: the firmware's copy of the ROM, `size` bytes.
        let rom = unsafe { core::slice::from_raw_parts(rom, size) };
        let mut at = 0;
        while at + 0x1A <= rom.len() && rom[at] == 0x55 && rom[at + 1] == 0xAA {
            let pcir = at + u16::from_le_bytes([rom[at + 0x18], rom[at + 0x19]]) as usize;
            if pcir + 0x18 > rom.len() || &rom[pcir..pcir + 4] != b"PCIR" {
                break;
            }
            let length = u16::from_le_bytes([rom[pcir + 0x10], rom[pcir + 0x11]]) as usize * 512;
            let code_type = rom[pcir + 0x14];
            let last = rom[pcir + 0x15] & 0x80 != 0;
            if code_type == 3 && at + length <= rom.len() && length > 0x18 {
                let machine = u16::from_le_bytes([rom[at + 0x0A], rom[at + 0x0B]]);
                let compressed = u16::from_le_bytes([rom[at + 0x0C], rom[at + 0x0D]]) == 1;
                let offset = u16::from_le_bytes([rom[at + 0x16], rom[at + 0x17]]) as usize;
                if machine == 0x8664 && offset < length {
                    let source = &rom[at + offset..at + length];
                    if start_driver(source, compressed) {
                        started += 1;
                    }
                }
            }
            if last || length == 0 {
                break;
            }
            at += length;
        }
        (boot().connect_controller)(handle, null_mut(), null_mut(), true);
    }
    started
}

fn start_driver(source: &[u8], compressed: bool) -> bool {
    let mut buffer = source.as_ptr() as *mut c_void;
    let mut length = source.len();
    if compressed {
        let mut decompress: *mut c_void = null_mut();
        if is_error((boot().locate_protocol)(&DECOMPRESS, null_mut(), &mut decompress)) {
            say!("    compressed EFI driver, and no decompressor\n");
            return false;
        }
        let decompress = decompress as *mut Decompress;
        let (mut out_size, mut scratch_size) = (0u32, 0u32);
        // SAFETY: firmware protocol over a buffer we own.
        unsafe {
            if is_error(((*decompress).get_info)(
                decompress,
                source.as_ptr() as *const c_void,
                source.len() as u32,
                &mut out_size,
                &mut scratch_size,
            )) {
                say!("    EFI driver: bad compressed image\n");
                return false;
            }
            let (mut out, mut scratch): (*mut c_void, *mut c_void) = (null_mut(), null_mut());
            (boot().allocate_pool)(LOADER_DATA, out_size as usize, &mut out);
            (boot().allocate_pool)(LOADER_DATA, scratch_size.max(1) as usize, &mut scratch);
            if out.is_null() || scratch.is_null() {
                return false;
            }
            if is_error(((*decompress).decompress)(
                decompress,
                source.as_ptr() as *const c_void,
                source.len() as u32,
                out,
                out_size,
                scratch,
                scratch_size,
            )) {
                say!("    EFI driver: decompression failed\n");
                return false;
            }
            buffer = out;
            length = out_size as usize;
        }
    }
    let mut driver: Handle = null_mut();
    let status = (boot().load_image)(false, image(), null_mut(), buffer, length, &mut driver);
    if is_error(status) {
        say!("    EFI driver: LoadImage failed ({status:#x})\n");
        return false;
    }
    let status = (boot().start_image)(driver, null_mut(), null_mut());
    say!("    EFI driver from the option ROM started ({status:#x})\n");
    !is_error(status)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    Auto,
    External,
    Internal,
}

/// The volume this program was loaded from: where the log, the setting and
/// GRUB are.
fn root_dir() -> Option<*mut File> {
    let loaded = protocol::<LoadedImage>(image(), &LOADED_IMAGE)?;
    // SAFETY: firmware protocols.
    unsafe {
        let fs = protocol::<SimpleFileSystem>((*loaded).device_handle, &SIMPLE_FILE_SYSTEM)?;
        let mut root: *mut File = null_mut();
        if is_error(((*fs).open_volume)(fs, &mut root)) || root.is_null() {
            return None;
        }
        Some(root)
    }
}

fn read_setting() -> Choice {
    let Some(root) = root_dir() else { return Choice::Auto };
    let name: [u16; 40] = wide("\\EFI\\NODEOS\\DISPLAY.CFG");
    let mut file: *mut File = null_mut();
    // SAFETY: firmware file protocol.
    unsafe {
        if is_error(((*root).open)(root, &mut file, name.as_ptr(), FILE_READ, 0)) || file.is_null() {
            return Choice::Auto;
        }
        let mut buffer = [0u8; 64];
        let mut length = buffer.len();
        ((*file).read)(file, &mut length, buffer.as_mut_ptr() as *mut c_void);
        ((*file).close)(file);
        let text = core::str::from_utf8(&buffer[..length]).unwrap_or("");
        let word = text.split(|c: char| c.is_whitespace() || c == '#').find(|word| !word.is_empty()).unwrap_or("");
        match word {
            "external" | "hdmi" => Choice::External,
            "internal" | "laptop" => Choice::Internal,
            _ => Choice::Auto,
        }
    }
}

fn write_log() {
    let Some(root) = root_dir() else { return };
    let name: [u16; 40] = wide("\\EFI\\NODEOS\\NODEBOOT.LOG");
    let mut file: *mut File = null_mut();
    // SAFETY: firmware file protocol; the log buffer is this program's.
    unsafe {
        let mode = FILE_READ | FILE_WRITE | FILE_CREATE;
        if is_error(((*root).open)(root, &mut file, name.as_ptr(), mode, 0)) || file.is_null() {
            return;
        }
        let delete: extern "efiapi" fn(*mut File) -> Status = core::mem::transmute((*file).delete);
        delete(file);
        if is_error(((*root).open)(root, &mut file, name.as_ptr(), mode, 0)) || file.is_null() {
            return;
        }
        let mut length = LOG_USED;
        ((*file).write)(file, &mut length, core::ptr::addr_of!(LOG) as *const c_void);
        ((*file).flush)(file);
        ((*file).close)(file);
    }
}

/// Wait up to `seconds` for E, I or Enter.
fn countdown(seconds: usize) -> Option<Choice> {
    let input = system().con_in;
    if input.is_null() {
        return None;
    }
    for left in (1..=seconds).rev() {
        say!("\r  {left} ...  [E] external monitor  [I] built-in screen  [Enter] go ");
        for _ in 0..100 {
            let mut key = InputKey { scan_code: 0, unicode_char: 0 };
            // SAFETY: the firmware's console input.
            if !is_error(unsafe { ((*input).read_key_stroke)(input, &mut key) }) {
                say!("\n");
                return match key.unicode_char as u8 {
                    b'e' | b'E' => Some(Choice::External),
                    b'i' | b'I' => Some(Choice::Internal),
                    _ => None,
                };
            }
            stall_ms(10);
        }
    }
    say!("\n");
    None
}

/// Disconnect every GPU's GOP except `keep`'s.
fn isolate(keep: &Gop, gops: &[Option<Gop>]) {
    // A GOP with no GPU behind it is the firmware's console splitter, which
    // mirrors whatever real GOPs remain: it stays.
    for gop in gops.iter().flatten() {
        if gop.gpu.is_null() || gop.gpu == keep.gpu {
            continue;
        }
        let status = (boot().disconnect_controller)(gop.gpu, null_mut(), null_mut());
        say!(
            "  disconnected {} at {:02x}:{:02x}.{} ({status:#x})\n",
            vendor_name(gop.vendor),
            gop.bus,
            gop.device,
            gop.function
        );
    }
    // Whatever is still there, hide from GRUB the hard way.
    for &handle in handles(BY_PROTOCOL, Some(&GRAPHICS_OUTPUT)) {
        if let Some(gop) = describe(handle) {
            if !gop.gpu.is_null() && gop.gpu != keep.gpu {
                (boot().disconnect_controller)(handle, null_mut(), null_mut());
                let status = (boot().uninstall_protocol_interface)(handle, &GRAPHICS_OUTPUT, gop.gop as *mut c_void);
                say!("  removed a leftover GOP ({status:#x})\n");
            }
        }
    }
}

fn start_grub() -> Status {
    let Some(loaded) = protocol::<LoadedImage>(image(), &LOADED_IMAGE) else { return NOT_FOUND };
    // SAFETY: firmware protocols and pool memory this function fills in.
    unsafe {
        let device = (*loaded).device_handle;
        let Some(base) = protocol::<DevicePath>(device, &DEVICE_PATH) else { return NOT_FOUND };
        // Length of the volume's path, without its end node.
        let mut length = 0usize;
        loop {
            let node = (base as *const u8).add(length) as *const DevicePath;
            let node_length = u16::from_le_bytes((*node).length) as usize;
            if (*node).kind == 0x7F || node_length < 4 {
                break;
            }
            length += node_length;
        }
        let file: [u16; 32] = wide("\\EFI\\NODEOS\\GRUBX64.EFI");
        let chars = file.iter().position(|&unit| unit == 0).unwrap_or(0) + 1;
        let file_node = 4 + chars * 2;
        let mut path: *mut c_void = null_mut();
        (boot().allocate_pool)(LOADER_DATA, length + file_node + 4, &mut path);
        if path.is_null() {
            return NOT_FOUND;
        }
        let bytes = path as *mut u8;
        core::ptr::copy_nonoverlapping(base as *const u8, bytes, length);
        let node = bytes.add(length);
        *node = 4; // media
        *node.add(1) = 4; // file path
        *node.add(2) = file_node as u8;
        *node.add(3) = (file_node >> 8) as u8;
        core::ptr::copy_nonoverlapping(file.as_ptr() as *const u8, node.add(4), chars * 2);
        let end = node.add(file_node);
        *end = 0x7F;
        *end.add(1) = 0xFF;
        *end.add(2) = 4;
        *end.add(3) = 0;

        let mut grub: Handle = null_mut();
        let status = (boot().load_image)(false, image(), path as *mut DevicePath, null_mut(), 0, &mut grub);
        if is_error(status) {
            say!("nodeboot: cannot load \\EFI\\NODEOS\\GRUBX64.EFI ({status:#x})\n");
            return status;
        }
        (boot().start_image)(grub, null_mut(), null_mut())
    }
}

#[no_mangle]
extern "efiapi" fn efi_main(handle: Handle, table: *mut SystemTable) -> Status {
    // SAFETY: the firmware's arguments, stored once before any use.
    unsafe {
        SYSTEM = table;
        IMAGE = handle;
    }
    // The firmware reboots a loader that runs for five minutes; GRUB's menu
    // may wait longer than that.
    (boot().set_watchdog_timer)(0, 0, 0, null());

    say!("\nnodeboot: choosing a display for NodeOS\n");
    let mut gops = [None; MAX_GOPS];
    all_gops(&mut gops);
    let before = gops.iter().flatten().filter(|gop| !gop.gpu.is_null()).count();
    let mut boot_gpus = [null_mut::<c_void>(); MAX_GOPS];
    for (slot, gop) in boot_gpus.iter_mut().zip(gops.iter().flatten()) {
        *slot = gop.gpu;
    }
    say!("  {before} display output(s) before connecting every driver\n");

    connect_all();
    all_gops(&mut gops);
    // An external GPU is one whose GOP was not running when the firmware
    // handed over -- or one off the root bus, which is where discrete GPUs
    // live (the integrated one is device 2 on bus 0).
    let is_external = |gop: &Gop| !gop.gpu.is_null() && (!boot_gpus.contains(&gop.gpu) || gop.bus != 0);
    if !gops.iter().flatten().any(is_external) {
        say!("  no output on a second GPU; trying the option ROMs\n");
        if load_rom_drivers(&gops) > 0 {
            connect_all();
            all_gops(&mut gops);
        }
    }
    let count = gops.iter().flatten().filter(|gop| !gop.gpu.is_null()).count();
    say!("  {count} display output(s):\n");
    for (index, gop) in gops.iter().flatten().filter(|gop| !gop.gpu.is_null()).enumerate() {
        log_gop(index, gop);
    }

    let setting = read_setting();
    say!("  DISPLAY.CFG says: {:?}\n", setting);
    let choice = countdown(3).unwrap_or(setting);

    let external_with_monitor = gops.iter().flatten().find(|gop| is_external(gop) && gop.monitor).copied();
    let any_external = gops.iter().flatten().find(|gop| is_external(gop)).copied();
    let internal = gops.iter().flatten().find(|gop| !gop.gpu.is_null() && !is_external(gop)).copied();
    let picked = match choice {
        Choice::Internal => internal,
        Choice::External => external_with_monitor.or(any_external),
        Choice::Auto => external_with_monitor,
    };
    match picked {
        Some(gop) => {
            say!(
                "  using {} at {:02x}:{:02x}.{} ({})\n",
                vendor_name(gop.vendor),
                gop.bus,
                gop.device,
                gop.function,
                if is_external(&gop) { "external" } else { "built-in" }
            );
            write_log();
            isolate(&gop, &gops);
        }
        None => say!("  no external monitor found; leaving the displays as the firmware set them\n"),
    }
    write_log();

    let status = start_grub();
    say!("nodeboot: GRUB returned ({status:#x})\n");
    write_log();
    stall_ms(10_000);
    status
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    say!("nodeboot: panic: {}\n", info.message());
    write_log();
    loop {
        stall_ms(1000);
    }
}
