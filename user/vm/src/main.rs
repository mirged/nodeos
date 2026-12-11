//! `vm` -- run a Linux kernel as a guest, the WSL2 way.
//!
//! The kernel (`kernel/src/hv`) supplies VT-x: a guest physical address
//! space built from a memory object, and a virtual CPU that runs until the
//! guest does something only a monitor can answer. This program is that
//! monitor. It loads a bzImage and an initramfs into guest RAM, starts the
//! CPU in long mode at the kernel's 64-bit entry point, and plays the part
//! of the PC around it: a serial port wired to this terminal, an interrupt
//! controller, a timer, and a clock.
//!
//! ```text
//! vm [-m MiB] [-k kernel] [-i initrd|none] [-a cmdline] [-e more-cmdline]
//! ```
//!
//! Defaults: 256 MiB, `/system/vm/vmlinuz`, `/system/vm/initrd.gz`.

#![no_std]
#![no_main]

extern crate alloc;

mod boot;
mod cpu;
mod devices;
mod hv;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use libnode::abi::message::MessageFlags;
use libnode::abi::types::{vcpu_exit, MapFlags, MapWindow, VcpuRun, VCPU_INJECT_VALID};
use libnode::abi::proto;
use libnode::{println, Channel, Env, Error, Message};

use devices::{Cmos, Pic, Pit, Serial, SERIAL_IRQ};

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

const DEFAULT_KERNEL: &str = "/system/vm/vmlinuz";
const DEFAULT_INITRD: &str = "/system/vm/initrd.gz";
const DEFAULT_APPEND: &str =
    "console=ttyS0 earlyprintk=serial,ttyS0,115200 noapic nolapic acpi=off pci=off tsc=reliable no_timer_check panic=-1";

/// How often the keyboard is polled while the guest sleeps.
const INPUT_POLL_NS: u64 = 10_000_000;

struct Options {
    memory_mib: u64,
    kernel: String,
    initrd: Option<String>,
    append: String,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        memory_mib: 256,
        kernel: DEFAULT_KERNEL.into(),
        initrd: Some(DEFAULT_INITRD.into()),
        append: DEFAULT_APPEND.into(),
    };
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        let mut value = || iter.next().cloned().ok_or_else(|| alloc::format!("{arg} needs a value"));
        match arg.as_str() {
            "-m" => options.memory_mib = value()?.parse().map_err(|_| "-m takes MiB".to_string())?,
            "-k" => options.kernel = value()?,
            "-i" => {
                let path = value()?;
                options.initrd = if path == "none" { None } else { Some(path) };
            }
            "-a" => options.append = value()?,
            "-e" => {
                let extra = value()?;
                options.append.push(' ');
                options.append.push_str(&extra);
            }
            "-h" | "--help" => return Err("usage: vm [-m MiB] [-k kernel] [-i initrd|none] [-a cmdline] [-e more-cmdline]".into()),
            other => return Err(alloc::format!("unknown argument {other}")),
        }
    }
    if !(32..=65536).contains(&options.memory_mib) {
        return Err("memory must be 32 MiB to 64 GiB".into());
    }
    Ok(options)
}

fn run(mut env: Env) -> i32 {
    let Some(console) = env.take_extra(0).map(Channel::from_handle) else {
        println!("vm: no console");
        return 1;
    };
    let files = env.take_extra(0).map(Channel::from_handle);
    let term = Terminal { console };
    match start(&env, &term, files.as_ref()) {
        Ok(code) => code,
        Err(message) => {
            println!("vm: {message}");
            term.write(alloc::format!("vm: {message}\n").as_bytes());
            1
        }
    }
}

struct Terminal {
    console: Channel,
}

impl Terminal {
    fn write(&self, bytes: &[u8]) {
        for chunk in bytes.chunks(2048) {
            let _ = self.console.call(Message::new(proto::CONSOLE_WRITE_TEXT).with_payload(chunk));
        }
    }

    /// The next key press, if one is waiting, as the bytes a terminal sends.
    fn try_key(&self, out: &mut Vec<u8>) -> bool {
        let Ok(reply) = self.console.call(Message::new(proto::CONSOLE_TRY_READ_KEY)) else { return false };
        if reply.flags.contains(MessageFlags::ERROR) {
            return false;
        }
        let Some(key) = proto::decode::<proto::ConsoleKey>(&reply.payload) else { return false };
        key_bytes(key, out);
        true
    }
}

fn key_bytes(key: proto::ConsoleKey, out: &mut Vec<u8>) {
    let sequence: &[u8] = if key.extended != 0 {
        match key.scancode {
            0x48 => b"\x1b[A",
            0x50 => b"\x1b[B",
            0x4D => b"\x1b[C",
            0x4B => b"\x1b[D",
            0x47 => b"\x1b[H",
            0x4F => b"\x1b[F",
            0x53 => b"\x1b[3~",
            0x49 => b"\x1b[5~",
            0x51 => b"\x1b[6~",
            _ => b"",
        }
    } else {
        match key.scancode {
            0x1C => b"\r",
            0x0E => b"\x7f",
            0x0F => b"\t",
            0x01 => b"\x1b",
            _ if key.ascii != 0 => {
                let ctrl = key.modifiers & proto::wm_mod::CTRL != 0;
                out.push(if ctrl { key.ascii & 0x1F } else { key.ascii });
                return;
            }
            _ => b"",
        }
    };
    out.extend_from_slice(sequence);
}

fn fs_call(files: &Channel, request: Message, capacity: usize) -> Result<Message, Error> {
    let reply = files.call_with(request, capacity, 0)?;
    if reply.flags.contains(MessageFlags::ERROR) {
        return Err(proto::decode_error(&reply.payload).unwrap_or(Error::BadState));
    }
    Ok(reply)
}

/// A whole file, in a memory object of its own: kernels and initramfs
/// images are larger than the heap likes to hand out in one piece.
struct FileBuffer {
    _vmo: libnode::mem::Vmo,
    mapping: libnode::mem::Mapping,
    len: usize,
}

impl FileBuffer {
    fn bytes(&self) -> &[u8] {
        // SAFETY: only this program maps the object, and nothing writes it
        // once it is read.
        unsafe { &self.mapping.as_slice()[..self.len] }
    }
}

fn read_file(files: &Channel, path: &str) -> Result<FileBuffer, String> {
    const CHUNK: usize = 60 * 1024;
    let fail = |e: Error| alloc::format!("{path}: {e:?}");
    let reply = fs_call(files, Message::new(proto::FS_OPEN).with_payload(path.as_bytes()), 256).map_err(fail)?;
    let node = proto::decode::<proto::FsOpenReply>(&reply.payload).ok_or("bad FS_OPEN reply")?;
    let size = node.size.max(1).next_multiple_of(4096);
    let vmo = libnode::mem::Vmo::create(size, false).map_err(fail)?;
    let mut mapping = vmo.map(0, size, MapFlags::READ.or(MapFlags::WRITE), MapWindow::MappedFile).map_err(fail)?;
    let mut len = 0usize;
    let result = (|| {
        while (len as u64) < node.size {
            let request = proto::Encoded::new(proto::FsReadRequest {
                node: node.node,
                offset: len as u64,
                length: CHUNK as u32,
                _reserved: 0,
            });
            let reply = fs_call(files, Message::new(proto::FS_READ).with_payload(request.bytes()), CHUNK + 64)?;
            if reply.payload.is_empty() {
                break;
            }
            let n = reply.payload.len().min(node.size as usize - len);
            // SAFETY: the mapping is ours and writable.
            unsafe { mapping.as_mut_slice()[len..len + n].copy_from_slice(&reply.payload[..n]) };
            len += n;
        }
        Ok(())
    })();
    let close = proto::Encoded::new(proto::FsCloseRequest { node: node.node });
    let _ = fs_call(files, Message::new(proto::FS_CLOSE).with_payload(close.bytes()), 64);
    result.map_err(fail)?;
    Ok(FileBuffer { _vmo: vmo, mapping, len })
}

fn start(env: &Env, term: &Terminal, files: Option<&Channel>) -> Result<i32, String> {
    let options = parse(env.args())?;
    let files = files.ok_or("no filesystem connection")?;

    let image = read_file(files, &options.kernel)?;
    let initrd = match &options.initrd {
        Some(path) => Some(read_file(files, path)?),
        None => None,
    };

    // Guest RAM: one memory object, mapped here to load it and given to
    // the guest as its physical memory from address 0.
    let size = options.memory_mib << 20;
    let ram = libnode::mem::Vmo::create(size, false).map_err(|e| alloc::format!("guest memory: {e:?}"))?;
    let mapping = ram
        .map(0, size, MapFlags::READ.or(MapFlags::WRITE), MapWindow::Shared)
        .map_err(|e| alloc::format!("mapping guest memory: {e:?}"))?;
    let memory = boot::Memory { base: mapping.base() as *mut u8, size };

    let guest = hv::Guest::create().map_err(|e| match e {
        Error::NotSupported => "this machine has no VT-x with EPT (QEMU needs -accel kvm and nested virtualization)".to_string(),
        Error::CapabilityDenied => "not granted VIRTUALIZE".to_string(),
        e => alloc::format!("creating the guest: {e:?}"),
    })?;
    guest.map(ram.handle(), 0, 0, size).map_err(|e| alloc::format!("guest_map: {e:?}"))?;
    let vcpu = hv::Vcpu::create(&guest).map_err(|e| alloc::format!("vcpu_create: {e:?}"))?;

    let loaded = boot::load(&memory, image.bytes(), initrd.as_ref().map(|f| f.bytes()), &options.append)?;
    drop(image);
    drop(initrd);
    vcpu.set_state(&boot::initial_state()).map_err(|e| alloc::format!("vcpu_set_state: {e:?}"))?;

    let cpu = cpu::CpuModel::new();
    term.write(
        alloc::format!(
            "vm: {} MiB, kernel at {:#x}, initrd at {:#x}, TSC {} MHz\n",
            options.memory_mib,
            loaded.kernel_at,
            loaded.initrd_at,
            cpu.tsc_hz / 1_000_000
        )
        .as_bytes(),
    );

    let mut machine = Machine {
        term,
        cpu,
        pic: Pic::default(),
        pit: Pit::new(),
        serial: Serial::default(),
        cmos: Cmos::default(),
        pci_address: 0,
        pending_utf8: Vec::new(),
        mirror: Vec::new(),
        last_poll: 0,
        exits: 0,
    };
    let mut run = VcpuRun { regs: boot::initial_regs(loaded.entry), ..VcpuRun::default() };
    let code = machine.run(&vcpu, &mut run);
    machine.flush();
    Ok(code)
}

struct Machine<'a> {
    term: &'a Terminal,
    cpu: cpu::CpuModel,
    pic: Pic,
    pit: Pit,
    serial: Serial,
    cmos: Cmos,
    pci_address: u32,
    pending_utf8: Vec<u8>,
    /// The current line of guest output, for the kernel log.
    mirror: Vec<u8>,
    last_poll: u64,
    exits: u64,
}

enum Stop {
    Reset,
    PowerOff,
    Fault(String),
}

impl Machine<'_> {
    fn run(&mut self, vcpu: &hv::Vcpu, run: &mut VcpuRun) -> i32 {
        let code = self.run_inner(vcpu, run);
        println!("vm: stopped after {} exits (status {code})", self.exits);
        code
    }

    fn run_inner(&mut self, vcpu: &hv::Vcpu, run: &mut VcpuRun) -> i32 {
        let stop = loop {
            let now = libnode::clock_ns();
            self.pit.tick(now, &mut self.pic);
            if now >= self.last_poll + INPUT_POLL_NS {
                self.last_poll = now;
                self.flush();
                self.poll_input();
            }
            if self.serial.interrupt() {
                self.pic.raise(SERIAL_IRQ);
            }
            if run.inject & VCPU_INJECT_VALID == 0 {
                if let Some(vector) = self.pic.acknowledge() {
                    run.inject = VCPU_INJECT_VALID | vector as u32;
                }
            }
            let poll = self.last_poll + INPUT_POLL_NS;
            run.deadline_ns = self.pit.next_irq().map_or(poll, |t| t.min(poll));

            if let Err(error) = vcpu.run(run) {
                break Stop::Fault(alloc::format!("vcpu_run: {error:?}"));
            }
            self.exits += 1;
            match self.exit(vcpu, run) {
                Ok(()) => {}
                Err(stop) => break stop,
            }
        };
        self.flush();
        match stop {
            Stop::Reset => {
                println!("vm: the guest reset");
                self.term.write(b"\nvm: the guest reset; stopping\n");
                0
            }
            Stop::PowerOff => {
                println!("vm: the guest halted");
                self.term.write(b"\nvm: the guest halted\n");
                0
            }
            Stop::Fault(message) => {
                let r = &run.regs;
                println!(
                    "vm: fault: {message}: rip {:#x} exit {} hw {} qual {:#x} gpa {:#x}",
                    r.rip, run.exit, run.hw_reason, run.qualification, run.gpa
                );
                self.term.write(
                    alloc::format!(
                        "\nvm: {message}\n    rip {:#x} rsp {:#x} rax {:#x} rflags {:#x}; exit {} hw {} qual {:#x} gpa {:#x}\n",
                        r.rip, r.rsp, r.rax, r.rflags, run.exit, run.hw_reason, run.qualification, run.gpa
                    )
                    .as_bytes(),
                );
                2
            }
        }
    }

    fn exit(&mut self, vcpu: &hv::Vcpu, run: &mut VcpuRun) -> Result<(), Stop> {
        let step = run.instruction_len as u64;
        match run.exit {
            vcpu_exit::INTERRUPTED | vcpu_exit::DEADLINE => {}
            vcpu_exit::IO => {
                if run.write != 0 {
                    self.port_write(run.port, run.size, run.data as u32)?;
                } else {
                    let value = self.port_read(run.port, run.size) as u64;
                    let mask = if run.size >= 4 { 0xFFFF_FFFF } else { (1u64 << (run.size * 8)) - 1 };
                    run.regs.rax = if run.size >= 4 { value } else { (run.regs.rax & !mask) | (value & mask) };
                }
                run.regs.rip += step;
            }
            vcpu_exit::CPUID => {
                let leaf = run.regs.rax as u32;
                let osxsave = leaf == 1 && vcpu.state().is_ok_and(|s| s.cr4 & (1 << 18) != 0);
                self.cpu.cpuid(&mut run.regs, osxsave);
                run.regs.rip += step;
            }
            vcpu_exit::RDMSR => {
                let value = self.cpu.rdmsr(run.msr);
                run.regs.rax = value & 0xFFFF_FFFF;
                run.regs.rdx = value >> 32;
                run.regs.rip += step;
            }
            vcpu_exit::WRMSR => run.regs.rip += step,
            vcpu_exit::VMCALL => {
                run.regs.rax = (-1000i64) as u64; // KVM_ENOSYS
                run.regs.rip += step;
            }
            vcpu_exit::HLT => {
                run.regs.rip += step;
                if run.regs.rflags & (1 << 9) == 0 {
                    // Halted with interrupts off: nothing will ever wake it.
                    return Err(Stop::PowerOff);
                }
                if run.inject & VCPU_INJECT_VALID == 0 {
                    self.idle(run);
                }
            }
            vcpu_exit::SHUTDOWN => return Err(Stop::Reset),
            vcpu_exit::MMIO => return Err(Stop::Fault("access to unbacked guest memory".into())),
            vcpu_exit::FAILED => return Err(Stop::Fault("VM entry failed".into())),
            _ => return Err(Stop::Fault("unhandled exit".into())),
        }
        Ok(())
    }

    /// The guest is waiting for an interrupt: sleep until the timer or the
    /// next keyboard poll, whichever is first, unless one is ready now.
    fn idle(&mut self, _run: &VcpuRun) {
        self.flush();
        let poll = self.last_poll + INPUT_POLL_NS;
        let wake = self.pit.next_irq().map_or(poll, |t| t.min(poll));
        if self.pic_has_work() {
            return;
        }
        hv::sleep_until(wake);
    }

    fn pic_has_work(&mut self) -> bool {
        self.serial.interrupt()
    }

    fn poll_input(&mut self) {
        let mut bytes = Vec::new();
        while self.term.try_key(&mut bytes) {
            if bytes.len() > 64 {
                break;
            }
        }
        self.serial.input.extend(bytes);
    }

    fn flush(&mut self) {
        if self.serial.output.is_empty() {
            return;
        }
        let mut bytes = core::mem::take(&mut self.pending_utf8);
        bytes.append(&mut self.serial.output);
        // Mirror whole lines to the kernel log, for headless tests.
        for &byte in &bytes {
            match byte {
                b'\n' => {
                    let line = String::from_utf8_lossy(&self.mirror);
                    debug_log(&alloc::format!("vm: | {}", line.trim_end()));
                    self.mirror.clear();
                }
                b'\r' => {}
                _ if self.mirror.len() < 512 => self.mirror.push(byte),
                _ => {}
            }
        }
        // Hold back an incomplete UTF-8 sequence at the end.
        let valid = match core::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => bytes.len(),
        };
        self.pending_utf8 = bytes.split_off(valid);
        let text = String::from_utf8_lossy(&bytes);
        self.term.write(text.as_bytes());
    }

    fn port_read(&mut self, port: u16, size: u8) -> u32 {
        let now = libnode::clock_ns();
        match port {
            0x20 | 0x21 | 0xA0 | 0xA1 => self.pic.read(port) as u32,
            0x40..=0x43 | 0x61 => self.pit.read(port, now) as u32,
            0x70 | 0x71 => self.cmos.read(port, realtime_ns()) as u32,
            0x3F8..=0x3FF => self.serial.read(port - 0x3F8) as u32,
            0xCF8 if size == 4 => self.pci_address,
            0xCFC..=0xCFF => 0xFFFF_FFFF,
            _ => 0xFFFF_FFFF,
        }
    }

    fn port_write(&mut self, port: u16, size: u8, value: u32) -> Result<(), Stop> {
        let now = libnode::clock_ns();
        let byte = value as u8;
        match port {
            0x20 | 0x21 | 0xA0 | 0xA1 => self.pic.write(port, byte),
            0x40..=0x43 | 0x61 => self.pit.write(port, byte, now),
            0x70 | 0x71 => self.cmos.write(port, byte),
            0x3F8..=0x3FF => {
                self.serial.write(port - 0x3F8, byte);
                if self.serial.output.len() >= 4096 {
                    self.flush();
                }
            }
            0xCF8 if size == 4 => self.pci_address = value,
            // Keyboard controller "pulse reset", or the reset control register.
            0x64 if byte == 0xFE => return Err(Stop::Reset),
            0xCF9 if byte & 4 != 0 => return Err(Stop::Reset),
            _ => {}
        }
        Ok(())
    }
}

fn debug_log(text: &str) {
    // SAFETY: a live string slice.
    unsafe { libnode::sys::syscall2(libnode::abi::Syscall::DebugLog, text.as_ptr() as u64, text.len() as u64) };
}

fn realtime_ns() -> u64 {
    // SAFETY: no arguments.
    unsafe { libnode::sys::syscall0(libnode::abi::Syscall::ClockRealtime) as u64 }
}
