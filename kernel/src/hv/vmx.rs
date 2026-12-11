//! Intel VMX: the instructions, the VMCS field encodings, and turning VMX
//! operation on for a CPU.
//!
//! VMX is switched on lazily, the first time a virtual CPU runs on a given
//! physical CPU, and stays on: being in VMX root operation costs nothing
//! while no guest runs (it blocks INIT, which this kernel sends only while
//! bringing the APs up, long before any guest exists).

#![allow(missing_docs)]

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::cpu;
use crate::arch::x86_64::percpu::{self, MAX_CPUS};
use crate::mm::phys;

// ---- MSRs -------------------------------------------------------------------

pub const MSR_FEATURE_CONTROL: u32 = 0x3A;
pub const MSR_VMX_BASIC: u32 = 0x480;
pub const MSR_VMX_PINBASED: u32 = 0x481;
pub const MSR_VMX_PROCBASED: u32 = 0x482;
pub const MSR_VMX_EXIT: u32 = 0x483;
pub const MSR_VMX_ENTRY: u32 = 0x484;
pub const MSR_VMX_MISC: u32 = 0x485;
pub const MSR_VMX_CR0_FIXED0: u32 = 0x486;
pub const MSR_VMX_CR0_FIXED1: u32 = 0x487;
pub const MSR_VMX_CR4_FIXED0: u32 = 0x488;
pub const MSR_VMX_CR4_FIXED1: u32 = 0x489;
pub const MSR_VMX_PROCBASED2: u32 = 0x48B;
pub const MSR_VMX_EPT_VPID_CAP: u32 = 0x48C;
pub const MSR_VMX_TRUE_PINBASED: u32 = 0x48D;
pub const MSR_VMX_TRUE_PROCBASED: u32 = 0x48E;
pub const MSR_VMX_TRUE_EXIT: u32 = 0x48F;
pub const MSR_VMX_TRUE_ENTRY: u32 = 0x490;
pub const MSR_PAT: u32 = 0x277;
pub const MSR_SYSENTER_CS: u32 = 0x174;
pub const MSR_SYSENTER_ESP: u32 = 0x175;
pub const MSR_SYSENTER_EIP: u32 = 0x176;
pub const MSR_CSTAR: u32 = 0xC000_0083;
pub const MSR_TSC: u32 = 0x10;

// ---- VMCS fields ------------------------------------------------------------

pub mod field {
    // 16-bit guest state
    pub const GUEST_ES_SELECTOR: u32 = 0x800;
    pub const GUEST_CS_SELECTOR: u32 = 0x802;
    pub const GUEST_SS_SELECTOR: u32 = 0x804;
    pub const GUEST_DS_SELECTOR: u32 = 0x806;
    pub const GUEST_FS_SELECTOR: u32 = 0x808;
    pub const GUEST_GS_SELECTOR: u32 = 0x80A;
    pub const GUEST_LDTR_SELECTOR: u32 = 0x80C;
    pub const GUEST_TR_SELECTOR: u32 = 0x80E;
    // 16-bit host state
    pub const HOST_ES_SELECTOR: u32 = 0xC00;
    pub const HOST_CS_SELECTOR: u32 = 0xC02;
    pub const HOST_SS_SELECTOR: u32 = 0xC04;
    pub const HOST_DS_SELECTOR: u32 = 0xC06;
    pub const HOST_FS_SELECTOR: u32 = 0xC08;
    pub const HOST_GS_SELECTOR: u32 = 0xC0A;
    pub const HOST_TR_SELECTOR: u32 = 0xC0C;
    // 64-bit control
    pub const MSR_BITMAP: u32 = 0x2004;
    pub const TSC_OFFSET: u32 = 0x2010;
    pub const EPT_POINTER: u32 = 0x201A;
    pub const GUEST_PHYSICAL_ADDRESS: u32 = 0x2400;
    // 64-bit guest state
    pub const VMCS_LINK_POINTER: u32 = 0x2800;
    pub const GUEST_DEBUGCTL: u32 = 0x2802;
    pub const GUEST_PAT: u32 = 0x2804;
    pub const GUEST_EFER: u32 = 0x2806;
    // 64-bit host state
    pub const HOST_PAT: u32 = 0x2C00;
    pub const HOST_EFER: u32 = 0x2C02;
    // 32-bit control
    pub const PIN_CONTROLS: u32 = 0x4000;
    pub const PROC_CONTROLS: u32 = 0x4002;
    pub const EXCEPTION_BITMAP: u32 = 0x4004;
    pub const CR3_TARGET_COUNT: u32 = 0x400A;
    pub const EXIT_CONTROLS: u32 = 0x400C;
    pub const EXIT_MSR_STORE_COUNT: u32 = 0x400E;
    pub const EXIT_MSR_LOAD_COUNT: u32 = 0x4010;
    pub const ENTRY_CONTROLS: u32 = 0x4012;
    pub const ENTRY_MSR_LOAD_COUNT: u32 = 0x4014;
    pub const ENTRY_INTERRUPTION_INFO: u32 = 0x4016;
    pub const ENTRY_EXCEPTION_ERROR: u32 = 0x4018;
    pub const ENTRY_INSTRUCTION_LEN: u32 = 0x401A;
    pub const PROC_CONTROLS2: u32 = 0x401E;
    // 32-bit read-only
    pub const VM_INSTRUCTION_ERROR: u32 = 0x4400;
    pub const EXIT_REASON: u32 = 0x4402;
    pub const EXIT_INTERRUPTION_INFO: u32 = 0x4404;
    pub const IDT_VECTORING_INFO: u32 = 0x4408;
    pub const IDT_VECTORING_ERROR: u32 = 0x440A;
    pub const EXIT_INSTRUCTION_LEN: u32 = 0x440C;
    // 32-bit guest state
    pub const GUEST_ES_LIMIT: u32 = 0x4800;
    pub const GUEST_CS_LIMIT: u32 = 0x4802;
    pub const GUEST_SS_LIMIT: u32 = 0x4804;
    pub const GUEST_DS_LIMIT: u32 = 0x4806;
    pub const GUEST_FS_LIMIT: u32 = 0x4808;
    pub const GUEST_GS_LIMIT: u32 = 0x480A;
    pub const GUEST_LDTR_LIMIT: u32 = 0x480C;
    pub const GUEST_TR_LIMIT: u32 = 0x480E;
    pub const GUEST_GDTR_LIMIT: u32 = 0x4810;
    pub const GUEST_IDTR_LIMIT: u32 = 0x4812;
    pub const GUEST_ES_ACCESS: u32 = 0x4814;
    pub const GUEST_CS_ACCESS: u32 = 0x4816;
    pub const GUEST_SS_ACCESS: u32 = 0x4818;
    pub const GUEST_DS_ACCESS: u32 = 0x481A;
    pub const GUEST_FS_ACCESS: u32 = 0x481C;
    pub const GUEST_GS_ACCESS: u32 = 0x481E;
    pub const GUEST_LDTR_ACCESS: u32 = 0x4820;
    pub const GUEST_TR_ACCESS: u32 = 0x4822;
    pub const GUEST_INTERRUPTIBILITY: u32 = 0x4824;
    pub const GUEST_ACTIVITY: u32 = 0x4826;
    pub const GUEST_SYSENTER_CS: u32 = 0x482A;
    pub const PREEMPTION_TIMER: u32 = 0x482E;
    // 32-bit host state
    pub const HOST_SYSENTER_CS: u32 = 0x4C00;
    // natural-width control
    pub const CR0_MASK: u32 = 0x6000;
    pub const CR4_MASK: u32 = 0x6002;
    pub const CR0_SHADOW: u32 = 0x6004;
    pub const CR4_SHADOW: u32 = 0x6006;
    // natural-width read-only
    pub const EXIT_QUALIFICATION: u32 = 0x6400;
    // natural-width guest state
    pub const GUEST_CR0: u32 = 0x6800;
    pub const GUEST_CR3: u32 = 0x6802;
    pub const GUEST_CR4: u32 = 0x6804;
    pub const GUEST_ES_BASE: u32 = 0x6806;
    pub const GUEST_CS_BASE: u32 = 0x6808;
    pub const GUEST_SS_BASE: u32 = 0x680A;
    pub const GUEST_DS_BASE: u32 = 0x680C;
    pub const GUEST_FS_BASE: u32 = 0x680E;
    pub const GUEST_GS_BASE: u32 = 0x6810;
    pub const GUEST_LDTR_BASE: u32 = 0x6812;
    pub const GUEST_TR_BASE: u32 = 0x6814;
    pub const GUEST_GDTR_BASE: u32 = 0x6816;
    pub const GUEST_IDTR_BASE: u32 = 0x6818;
    pub const GUEST_DR7: u32 = 0x681A;
    pub const GUEST_RSP: u32 = 0x681C;
    pub const GUEST_RIP: u32 = 0x681E;
    pub const GUEST_RFLAGS: u32 = 0x6820;
    pub const GUEST_PENDING_DEBUG: u32 = 0x6822;
    pub const GUEST_SYSENTER_ESP: u32 = 0x6824;
    pub const GUEST_SYSENTER_EIP: u32 = 0x6826;
    // natural-width host state
    pub const HOST_CR0: u32 = 0x6C00;
    pub const HOST_CR3: u32 = 0x6C02;
    pub const HOST_CR4: u32 = 0x6C04;
    pub const HOST_FS_BASE: u32 = 0x6C06;
    pub const HOST_GS_BASE: u32 = 0x6C08;
    pub const HOST_TR_BASE: u32 = 0x6C0A;
    pub const HOST_GDTR_BASE: u32 = 0x6C0C;
    pub const HOST_IDTR_BASE: u32 = 0x6C0E;
    pub const HOST_SYSENTER_ESP: u32 = 0x6C10;
    pub const HOST_SYSENTER_EIP: u32 = 0x6C12;
    pub const HOST_RSP: u32 = 0x6C14;
    pub const HOST_RIP: u32 = 0x6C16;
}

// ---- Control bits -------------------------------------------------------------

pub mod pin {
    pub const EXTERNAL_INTERRUPT: u32 = 1 << 0;
    pub const NMI: u32 = 1 << 3;
    pub const PREEMPTION_TIMER: u32 = 1 << 6;
}

pub mod proc {
    pub const INTERRUPT_WINDOW: u32 = 1 << 2;
    pub const HLT: u32 = 1 << 7;
    pub const MWAIT: u32 = 1 << 10;
    pub const RDPMC: u32 = 1 << 11;
    pub const CR3_LOAD: u32 = 1 << 15;
    pub const CR3_STORE: u32 = 1 << 16;
    pub const CR8_LOAD: u32 = 1 << 19;
    pub const CR8_STORE: u32 = 1 << 20;
    pub const MOV_DR: u32 = 1 << 23;
    pub const UNCONDITIONAL_IO: u32 = 1 << 24;
    pub const MSR_BITMAPS: u32 = 1 << 28;
    pub const MONITOR: u32 = 1 << 29;
    pub const SECONDARY: u32 = 1 << 31;
}

pub mod proc2 {
    pub const EPT: u32 = 1 << 1;
    pub const RDTSCP: u32 = 1 << 3;
    pub const UNRESTRICTED: u32 = 1 << 7;
    pub const INVPCID: u32 = 1 << 12;
    pub const XSAVES: u32 = 1 << 20;
}

pub mod exit_ctl {
    pub const SAVE_DEBUG: u32 = 1 << 2;
    pub const HOST_64BIT: u32 = 1 << 9;
    pub const SAVE_PAT: u32 = 1 << 18;
    pub const LOAD_PAT: u32 = 1 << 19;
    pub const SAVE_EFER: u32 = 1 << 20;
    pub const LOAD_EFER: u32 = 1 << 21;
}

pub mod entry_ctl {
    pub const LOAD_DEBUG: u32 = 1 << 2;
    pub const IA32E_GUEST: u32 = 1 << 9;
    pub const LOAD_PAT: u32 = 1 << 14;
    pub const LOAD_EFER: u32 = 1 << 15;
}

/// Exit reasons the hypervisor tells apart.
pub mod reason {
    pub const EXCEPTION_NMI: u32 = 0;
    pub const EXTERNAL_INTERRUPT: u32 = 1;
    pub const TRIPLE_FAULT: u32 = 2;
    pub const INTERRUPT_WINDOW: u32 = 7;
    pub const CPUID: u32 = 10;
    pub const HLT: u32 = 12;
    pub const INVD: u32 = 13;
    pub const RDPMC: u32 = 15;
    pub const VMCALL: u32 = 18;
    pub const CR_ACCESS: u32 = 28;
    pub const DR_ACCESS: u32 = 29;
    pub const IO: u32 = 30;
    pub const RDMSR: u32 = 31;
    pub const WRMSR: u32 = 32;
    pub const ENTRY_INVALID_GUEST: u32 = 33;
    pub const ENTRY_MSR_LOAD: u32 = 34;
    pub const MWAIT: u32 = 36;
    pub const MONITOR: u32 = 39;
    pub const PAUSE: u32 = 40;
    pub const ENTRY_MACHINE_CHECK: u32 = 41;
    pub const EPT_VIOLATION: u32 = 48;
    pub const EPT_MISCONFIG: u32 = 49;
    pub const PREEMPTION_TIMER: u32 = 52;
    pub const WBINVD: u32 = 54;
    pub const XSETBV: u32 = 55;
}

// ---- Instructions ------------------------------------------------------------

/// A VMX instruction reported failure (CF or ZF set).
#[derive(Clone, Copy, Debug)]
pub struct VmFail;

#[inline]
fn check(flags: u64) -> Result<(), VmFail> {
    // CF (bit 0): VMfailInvalid; ZF (bit 6): VMfailValid.
    if flags & 0x41 != 0 {
        Err(VmFail)
    } else {
        Ok(())
    }
}

/// `vmread`.
///
/// # Safety
/// A VMCS must be current on this CPU.
#[inline]
pub unsafe fn read(field: u32) -> u64 {
    let value: u64;
    // SAFETY: the caller's contract. A bad field number fails without effect.
    unsafe { asm!("vmread {}, {}", out(reg) value, in(reg) field as u64, options(nostack)) };
    value
}

/// `vmwrite`.
///
/// # Safety
/// A VMCS must be current on this CPU.
#[inline]
pub unsafe fn write(field: u32, value: u64) {
    let flags: u64;
    // SAFETY: the caller's contract.
    unsafe {
        asm!("vmwrite {}, {}", "pushfq", "pop {}", in(reg) field as u64, in(reg) value, out(reg) flags)
    };
    if check(flags).is_err() {
        crate::warn!("vmx: vmwrite {:#x} <- {:#x} failed (error {})", field, value, unsafe { read(field::VM_INSTRUCTION_ERROR) });
    }
}

/// `vmptrld`: make the VMCS at `phys` current.
///
/// # Safety
/// `phys` is a VMCS region initialized with the revision identifier.
pub unsafe fn vmptrld(phys: u64) -> Result<(), VmFail> {
    let flags: u64;
    // SAFETY: the caller's contract.
    unsafe { asm!("vmptrld [{}]", "pushfq", "pop {}", in(reg) &phys, out(reg) flags) };
    check(flags)
}

/// `vmclear`: flush the VMCS at `phys` to memory and mark it clear.
///
/// # Safety
/// `phys` is a VMCS region.
pub unsafe fn vmclear(phys: u64) -> Result<(), VmFail> {
    let flags: u64;
    // SAFETY: the caller's contract.
    unsafe { asm!("vmclear [{}]", "pushfq", "pop {}", in(reg) &phys, out(reg) flags) };
    check(flags)
}

/// `invept` single-context for `eptp`: forget cached translations derived
/// from it, so that a guest whose EPT root reuses a freed frame never sees
/// its predecessor's mappings.
///
/// # Safety
/// VMX root operation on this CPU.
pub unsafe fn invept_single(eptp: u64) {
    let descriptor: [u64; 2] = [eptp, 0];
    // SAFETY: the caller's contract; the descriptor is 16 bytes.
    unsafe { asm!("invept {}, [{}]", in(reg) 1u64, in(reg) &descriptor, options(nostack)) };
}

// ---- Capabilities --------------------------------------------------------------

/// What this CPU's VMX implementation allows, read once.
#[derive(Clone, Copy)]
pub struct Caps {
    pub revision: u32,
    pub true_controls: bool,
    pub pin: (u32, u32),
    pub proc: (u32, u32),
    pub proc2: (u32, u32),
    pub exit: (u32, u32),
    pub entry: (u32, u32),
    pub cr0_fixed0: u64,
    pub cr0_fixed1: u64,
    pub cr4_fixed0: u64,
    pub cr4_fixed1: u64,
    /// The VMX-preemption timer counts down once every `2^rate` TSC ticks.
    pub preemption_rate: u32,
}

impl Caps {
    /// Bits that must be 1 and bits that may be 1 of a control MSR.
    fn split(msr: u64) -> (u32, u32) {
        (msr as u32, (msr >> 32) as u32)
    }

    /// Settle a control word: `wanted` restricted to what is allowed, with
    /// what is required forced on. `None` if a `needed` bit is not allowed.
    pub fn settle(allowed: (u32, u32), wanted: u32, needed: u32) -> Option<u32> {
        if needed & !allowed.1 != 0 {
            return None;
        }
        Some((wanted & allowed.1) | allowed.0)
    }
}

static CAPS: spin_once::Once<Option<Caps>> = spin_once::Once::new();

mod spin_once {
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicU8, Ordering};

    /// A minimal one-time initializer.
    pub struct Once<T> {
        state: AtomicU8,
        value: UnsafeCell<Option<T>>,
    }

    // SAFETY: the value is written once, before `state` is published as 2,
    // and only read after observing 2.
    unsafe impl<T: Send + Sync> Sync for Once<T> {}

    impl<T> Once<T> {
        pub const fn new() -> Self {
            Self { state: AtomicU8::new(0), value: UnsafeCell::new(None) }
        }

        pub fn get_or_init(&self, init: impl FnOnce() -> T) -> &T {
            if self.state.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                // SAFETY: we won the race; nobody reads until state is 2.
                unsafe { *self.value.get() = Some(init()) };
                self.state.store(2, Ordering::Release);
            }
            while self.state.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
            // SAFETY: published above.
            unsafe { (*self.value.get()).as_ref().unwrap() }
        }
    }
}

/// This machine's VMX capabilities, or `None` if it has no usable VMX with
/// EPT.
pub fn caps() -> Option<Caps> {
    *CAPS.get_or_init(probe)
}

fn probe() -> Option<Caps> {
    let (_, _, ecx, _) = cpu::cpuid(1, 0);
    if ecx & (1 << 5) == 0 {
        return None;
    }
    // SAFETY: CPUID reports VMX, so the VMX capability MSRs exist.
    unsafe {
        let control = cpu::rdmsr(MSR_FEATURE_CONTROL);
        if control & 1 != 0 && control & (1 << 2) == 0 {
            crate::warn!("vmx: disabled by firmware (IA32_FEATURE_CONTROL locked)");
            return None;
        }
        let basic = cpu::rdmsr(MSR_VMX_BASIC);
        let true_controls = basic & (1 << 55) != 0;
        let (pin, proc, exit, entry) = if true_controls {
            (MSR_VMX_TRUE_PINBASED, MSR_VMX_TRUE_PROCBASED, MSR_VMX_TRUE_EXIT, MSR_VMX_TRUE_ENTRY)
        } else {
            (MSR_VMX_PINBASED, MSR_VMX_PROCBASED, MSR_VMX_EXIT, MSR_VMX_ENTRY)
        };
        let proc = Caps::split(cpu::rdmsr(proc));
        if proc.1 & proc::SECONDARY == 0 {
            return None;
        }
        let proc2 = Caps::split(cpu::rdmsr(MSR_VMX_PROCBASED2));
        if proc2.1 & proc2::EPT == 0 {
            crate::warn!("vmx: no EPT");
            return None;
        }
        let ept_caps = cpu::rdmsr(MSR_VMX_EPT_VPID_CAP);
        // Four-level walks, write-back EPT structures, INVEPT single-context.
        if ept_caps & (1 << 6) == 0 || ept_caps & (1 << 14) == 0 || ept_caps & (1 << 25) == 0 {
            crate::warn!("vmx: EPT lacks 4-level walks, WB, or single-context INVEPT ({ept_caps:#x})");
            return None;
        }
        Some(Caps {
            revision: basic as u32 & 0x7FFF_FFFF,
            true_controls,
            pin: Caps::split(cpu::rdmsr(pin)),
            proc,
            proc2,
            exit: Caps::split(cpu::rdmsr(exit)),
            entry: Caps::split(cpu::rdmsr(entry)),
            cr0_fixed0: cpu::rdmsr(MSR_VMX_CR0_FIXED0),
            cr0_fixed1: cpu::rdmsr(MSR_VMX_CR0_FIXED1),
            cr4_fixed0: cpu::rdmsr(MSR_VMX_CR4_FIXED0),
            cr4_fixed1: cpu::rdmsr(MSR_VMX_CR4_FIXED1),
            preemption_rate: (cpu::rdmsr(MSR_VMX_MISC) & 0x1F) as u32,
        })
    }
}

// ---- VMX operation per CPU ---------------------------------------------------------

/// Physical address of each CPU's VMXON region; 0 while VMX is off there.
static VMXON: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Enter VMX root operation on this CPU if it is not there already.
///
/// # Safety
/// Interrupts disabled (the CPU must not change under us).
pub unsafe fn ensure_on(caps: &Caps) -> Result<(), VmFail> {
    let cpu_id = percpu::current().cpu_id.load(Ordering::Relaxed) as usize;
    if VMXON[cpu_id].load(Ordering::Relaxed) != 0 {
        return Ok(());
    }
    // SAFETY: the VMX MSRs exist (caps were probed), and the register
    // adjustments below are what the SDM requires before VMXON.
    unsafe {
        let control = cpu::rdmsr(MSR_FEATURE_CONTROL);
        if control & 1 == 0 {
            // Unlocked: enable VMX outside SMX and lock.
            cpu::wrmsr(MSR_FEATURE_CONTROL, control | 1 | (1 << 2));
        }
        let cr0 = (cpu::read_cr0() | caps.cr0_fixed0) & caps.cr0_fixed1;
        cpu::write_cr0(cr0);
        let cr4 = (cpu::read_cr4() | caps.cr4_fixed0 | (1 << 13)) & caps.cr4_fixed1;
        cpu::write_cr4(cr4);

        let pfn = phys::alloc_zeroed().ok_or(VmFail)?;
        let region = phys::pfn_to_phys(pfn);
        (phys::phys_to_virt(region) as *mut u32).write_volatile(caps.revision);
        let flags: u64;
        asm!("vmxon [{}]", "pushfq", "pop {}", in(reg) &region, out(reg) flags);
        if check(flags).is_err() {
            phys::free(pfn);
            crate::error!("vmx: vmxon failed on cpu {cpu_id}");
            return Err(VmFail);
        }
        VMXON[cpu_id].store(region, Ordering::Relaxed);
    }
    crate::info!("vmx: cpu {cpu_id} in VMX root operation");
    Ok(())
}

// ---- Host descriptor tables -----------------------------------------------------------

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

/// GDTR and IDTR bases, and the TR base read out of the GDT.
pub fn host_tables() -> (u64, u64, u64) {
    let mut gdt = TablePointer { limit: 0, base: 0 };
    let mut idt = TablePointer { limit: 0, base: 0 };
    let tr: u16;
    // SAFETY: storing descriptor-table registers has no side effects.
    unsafe {
        asm!("sgdt [{}]", in(reg) &mut gdt, options(nostack));
        asm!("sidt [{}]", in(reg) &mut idt, options(nostack));
        asm!("str {:x}", out(reg) tr, options(nostack, nomem));
    }
    let gdt_base = gdt.base;
    let index = (tr & !7) as u64;
    // SAFETY: TR names a 16-byte TSS descriptor inside the live GDT.
    let (low, high) = unsafe {
        let entry = (gdt_base + index) as *const u64;
        (entry.read(), entry.add(1).read())
    };
    let tss_base = ((low >> 16) & 0xFF_FFFF) | (((low >> 56) & 0xFF) << 24) | ((high & 0xFFFF_FFFF) << 32);
    (gdt_base, idt.base, tss_base)
}
