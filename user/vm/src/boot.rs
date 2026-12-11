//! Loading a Linux kernel the way the x86 64-bit boot protocol says to
//! (Documentation/arch/x86/boot.rst): the protected-mode kernel copied to
//! its preferred address, a "zero page" of boot parameters, a GDT with
//! `__BOOT_CS` at 0x10 and `__BOOT_DS` at 0x18, identity-mapped page tables,
//! and the CPU already in long mode at `startup_64`, with RSI pointing at
//! the zero page.

use alloc::string::String;

use libnode::abi::types::{GuestRegs, GuestSegment, VcpuState};

/// Where things go in guest physical memory.
pub const GDT: u64 = 0x500;
pub const ZERO_PAGE: u64 = 0x7000;
pub const PML4: u64 = 0x9000;
pub const PDPT: u64 = 0xA000;
/// Four page directories, mapping the first 4 GiB with 2 MiB pages.
pub const PD: u64 = 0xB000;
pub const CMDLINE: u64 = 0x2_0000;
const CMDLINE_MAX: usize = 4096;

/// Guest memory as the monitor sees it.
pub struct Memory {
    pub base: *mut u8,
    pub size: u64,
}

impl Memory {
    pub fn write(&self, gpa: u64, bytes: &[u8]) {
        assert!(gpa + bytes.len() as u64 <= self.size, "guest write beyond RAM");
        // SAFETY: the range is inside the mapping of guest RAM.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.base.add(gpa as usize), bytes.len()) };
    }

    pub fn write_u64(&self, gpa: u64, value: u64) {
        self.write(gpa, &value.to_le_bytes());
    }
}

fn u16_at(image: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([image[offset], image[offset + 1]])
}

fn u32_at(image: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap())
}

fn u64_at(image: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(image[offset..offset + 8].try_into().unwrap())
}

/// What `load` decided.
pub struct Loaded {
    pub entry: u64,
    pub kernel_at: u64,
    pub initrd_at: u64,
}

/// Lay a bzImage, an optional initramfs and a command line out in guest
/// memory, and write the zero page.
pub fn load(memory: &Memory, image: &[u8], initrd: Option<&[u8]>, cmdline: &str) -> Result<Loaded, String> {
    if image.len() < 0x300 || &image[0x202..0x206] != b"HdrS" {
        return Err("not a bzImage (no HdrS header)".into());
    }
    let version = u16_at(image, 0x206);
    if version < 0x20C {
        return Err(alloc::format!("boot protocol {version:#x} is too old for a 64-bit entry"));
    }
    if u16_at(image, 0x236) & 1 == 0 {
        return Err("kernel has no 64-bit entry point (XLF_KERNEL_64)".into());
    }
    let setup_sects = match image[0x1F1] {
        0 => 4,
        n => n as usize,
    };
    let kernel = &image[(setup_sects + 1) * 512..];
    let pref = u64_at(image, 0x258);
    let kernel_at = if pref >= 0x10_0000 { pref } else { 0x100_0000 };
    let init_size = u32_at(image, 0x260) as u64;
    if kernel_at + init_size.max(kernel.len() as u64) > memory.size {
        return Err(alloc::format!("{} MiB of guest memory is too little for this kernel", memory.size >> 20));
    }
    memory.write(kernel_at, kernel);

    // The zero page: the setup header copied from the image, then ours.
    let header_end = 0x202 + image[0x201] as usize;
    let mut zero = [0u8; 4096];
    zero[0x1F1..header_end].copy_from_slice(&image[0x1F1..header_end]);
    zero[0x1FA..0x1FC].copy_from_slice(&0xFFFFu16.to_le_bytes()); // vid_mode: normal
    zero[0x210] = 0xFF; // type_of_loader: undefined
    zero[0x211] |= 0x01 | 0x80; // LOADED_HIGH, CAN_USE_HEAP
    zero[0x224..0x226].copy_from_slice(&0xFE00u16.to_le_bytes()); // heap_end_ptr

    if cmdline.len() >= CMDLINE_MAX {
        return Err("command line too long".into());
    }
    let mut line = alloc::vec::Vec::from(cmdline.as_bytes());
    line.push(0);
    memory.write(CMDLINE, &line);
    zero[0x228..0x22C].copy_from_slice(&(CMDLINE as u32).to_le_bytes());

    let mut initrd_at = 0;
    if let Some(initrd) = initrd {
        let max = (u32_at(image, 0x22C) as u64).min(memory.size - 1);
        let top = (max + 1).min(memory.size);
        initrd_at = (top - initrd.len() as u64) & !0xF_FFFF;
        if initrd_at < kernel_at + init_size {
            return Err("guest memory too small for the kernel and the initramfs together".into());
        }
        memory.write(initrd_at, initrd);
        zero[0x218..0x21C].copy_from_slice(&(initrd_at as u32).to_le_bytes());
        zero[0x21C..0x220].copy_from_slice(&(initrd.len() as u32).to_le_bytes());
    }

    // The memory map: low RAM, the legacy hole, everything else.
    let e820: [(u64, u64, u32); 3] =
        [(0, 0x9_FC00, 1), (0x9_FC00, 0x10_0000 - 0x9_FC00, 2), (0x10_0000, memory.size - 0x10_0000, 1)];
    zero[0x1E8] = e820.len() as u8;
    for (i, (addr, size, kind)) in e820.iter().enumerate() {
        let at = 0x2D0 + i * 20;
        zero[at..at + 8].copy_from_slice(&addr.to_le_bytes());
        zero[at + 8..at + 16].copy_from_slice(&size.to_le_bytes());
        zero[at + 16..at + 20].copy_from_slice(&kind.to_le_bytes());
    }
    memory.write(ZERO_PAGE, &zero);

    // GDT: null, null, __BOOT_CS, __BOOT_DS.
    for (i, entry) in [0u64, 0, 0x00AF_9A00_0000_FFFF, 0x00CF_9200_0000_FFFF].iter().enumerate() {
        memory.write_u64(GDT + i as u64 * 8, *entry);
    }
    // Identity map of the first 4 GiB.
    memory.write_u64(PML4, PDPT | 3);
    for i in 0..4u64 {
        memory.write_u64(PDPT + i * 8, (PD + i * 0x1000) | 3);
        for j in 0..512u64 {
            let address = (i << 30) | (j << 21);
            memory.write_u64(PD + i * 0x1000 + j * 8, address | 0x83);
        }
    }
    Ok(Loaded { entry: kernel_at + 0x200, kernel_at, initrd_at })
}

/// Long mode, flat segments, paging on with the tables above.
pub fn initial_state() -> VcpuState {
    let code = GuestSegment { base: 0, limit: 0xFFFF_FFFF, access: 0xA09B, selector: 0x10, _pad: [0; 3] };
    let data = GuestSegment { base: 0, limit: 0xFFFF_FFFF, access: 0xC093, selector: 0x18, _pad: [0; 3] };
    let tss = GuestSegment { base: 0, limit: 0xFFFF, access: 0x8B, selector: 0, _pad: [0; 3] };
    VcpuState {
        cs: code,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: tss,
        ldtr: GuestSegment::default(),
        gdt_base: GDT,
        gdt_limit: 31,
        idt_base: 0,
        idt_limit: 0,
        cr0: 0x8000_0031, // PG, NE, ET, PE
        cr2: 0,
        cr3: PML4,
        cr4: 0x20, // PAE
        efer: 0x500, // LME, LMA
    }
}

pub fn initial_regs(entry: u64) -> GuestRegs {
    GuestRegs { rip: entry, rsi: ZERO_PAGE, rflags: 2, rsp: 0x8000, ..GuestRegs::default() }
}
