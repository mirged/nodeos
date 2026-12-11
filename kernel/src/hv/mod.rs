//! The hypervisor: guests and virtual CPUs under Intel VMX.
//!
//! This is the WSL2 arrangement: a whole Linux kernel runs as a guest, and
//! NodeOS is its hypervisor. The kernel half is deliberately the KVM shape
//! and nothing more:
//!
//! * a [`Guest`] is a guest physical address space, built (in extended page
//!   tables) out of memory objects the monitor already holds;
//! * a [`Vcpu`] is a VMCS and a register file. `vcpu_run` enters the guest
//!   on the calling thread and returns when something needs the monitor:
//!   port I/O, an access to unbacked guest memory, `cpuid`, an MSR the
//!   kernel does not own, `hlt`, or the deadline the monitor asked for.
//!
//! Everything that is a *device* -- serial ports, timers, virtio -- lives in
//! the userspace monitor (`user/linux`), so the kernel never parses anything
//! the guest wrote. What the kernel does handle is what only it can: control
//! registers, the MSRs whose values live in hardware (`EFER`, the `SYSCALL`
//! MSRs), `xsetbv`, debug registers, filling in guest memory on first touch,
//! and delivering an interrupt the moment the guest can take one.
//!
//! A guest holds no authority on the host. Its memory is memory the monitor
//! gave it; its CPU time is the monitor thread's. Creating one is still
//! gated on the `VIRTUALIZE` capability class, because the VMX surface is
//! large and hardware-specific, and a process that does not need it should
//! not be able to reach it.

mod ept;
pub mod vmx;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use nodeos_abi::types::{vcpu_exit, GuestRegs, GuestSegment, VcpuRun, VcpuState, VCPU_INJECT_VALID};
use nodeos_abi::Error;

use crate::arch::x86_64::{cpu, percpu};
use crate::mm::phys::{self, Pfn};
use crate::mm::vmo::Vmo;
use crate::obj::{KernelObject, ObjectHeader, ObjectType, Signals};
use crate::sync::IrqSpinLock;

use ept::Ept;
use vmx::{entry_ctl, field, pin, proc, proc2, reason, Caps};

const PAGE: u64 = 4096;

/// Whether this machine can run guests.
pub fn available() -> bool {
    vmx::caps().is_some()
}

// ---------------------------------------------------------------------------
// Guests
// ---------------------------------------------------------------------------

struct Region {
    gpa: u64,
    len: u64,
    vmo: Arc<Vmo>,
    offset: u64,
}

struct GuestInner {
    ept: Ept,
    regions: Vec<Region>,
}

/// A guest physical address space.
pub struct Guest {
    header: ObjectHeader,
    eptp: u64,
    inner: IrqSpinLock<GuestInner>,
}

impl Guest {
    /// An empty guest.
    pub fn new() -> Result<Arc<Self>, Error> {
        if !available() {
            return Err(Error::NotSupported);
        }
        let ept = Ept::new().ok_or(Error::NoMemory)?;
        Ok(Arc::new(Self {
            header: ObjectHeader::new(ObjectType::Guest, Signals::NONE),
            eptp: ept.pointer(),
            inner: IrqSpinLock::new(GuestInner { ept, regions: Vec::new() }),
        }))
    }

    /// Back `[gpa, gpa + len)` with `vmo` from `offset`. Pages are put in the
    /// extended page tables when the guest first touches them.
    pub fn map(&self, vmo: Arc<Vmo>, offset: u64, gpa: u64, len: u64) -> Result<(), Error> {
        let aligned = |v: u64| v % PAGE == 0;
        if len == 0 || !aligned(offset) || !aligned(gpa) || !aligned(len) {
            return Err(Error::InvalidArgument);
        }
        let end = gpa.checked_add(len).ok_or(Error::InvalidArgument)?;
        // 48-bit guest physical addresses: what a four-level walk covers.
        if end > 1 << 48 || offset.checked_add(len).is_none_or(|e| e > vmo.size()) {
            return Err(Error::InvalidArgument);
        }
        if vmo.kind() != crate::mm::vmo::VmoKind::Anonymous {
            return Err(Error::NotSupported);
        }
        let mut inner = self.inner.lock();
        if inner.regions.iter().any(|r| gpa < r.gpa + r.len && r.gpa < end) {
            return Err(Error::AlreadyExists);
        }
        inner.regions.push(Region { gpa, len, vmo, offset });
        Ok(())
    }

    /// Fill in the extended page tables around `gpa`, if a region covers it:
    /// the whole 2 MiB window it falls in, clipped to the region, so that a
    /// booting guest takes one exit per window rather than one per page.
    fn fault_in(&self, gpa: u64) -> Result<bool, Error> {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        let Some(region) = inner.regions.iter().find(|r| gpa >= r.gpa && gpa < r.gpa + r.len) else {
            return Ok(false);
        };
        let window = gpa & !0x1F_FFFF;
        let start = window.max(region.gpa);
        let end = (window + 0x20_0000).min(region.gpa + region.len);
        let mut page = start;
        while page < end {
            if !inner.ept.is_mapped(page) {
                let index = ((page - region.gpa + region.offset) / PAGE) as usize;
                let pfn = region.vmo.page(index, true).map_err(|_| Error::NoMemory)?.ok_or(Error::NoMemory)?;
                inner.ept.map(page, pfn, true).map_err(|_| Error::NoMemory)?;
            }
            page += PAGE;
        }
        Ok(true)
    }
}

impl KernelObject for Guest {
    fn header(&self) -> &ObjectHeader {
        &self.header
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

// ---------------------------------------------------------------------------
// Virtual CPUs
// ---------------------------------------------------------------------------

/// The registers the entry stub loads and saves, in x86 encoding order,
/// then CR2, which VMX does not switch.
#[repr(C)]
#[derive(Default)]
struct Gprs {
    regs: [u64; 16],
    cr2: u64,
}

const RSP: usize = 4;

struct VcpuInner {
    vmcs: Pfn,
    fpu: Pfn,
    configured: bool,
    /// Entry controls without IA-32e mode guest, which follows EFER.LMA.
    entry_base: u32,
    proc_base: u32,
    preemption_timer: bool,
    gprs: Gprs,
    state: VcpuState,
    state_dirty: bool,
    /// The guest's `SYSCALL` MSRs: STAR, LSTAR, CSTAR, SFMASK. They live in
    /// hardware while the guest runs.
    syscall_msrs: [u64; 4],
    /// Its KERNEL_GS_BASE, which the guest reads and writes directly.
    kernel_gs_base: u64,
    /// The event the monitor asked to deliver (interruption info, error).
    pending: Option<(u32, u32)>,
    /// An event whose delivery an exit interrupted: (info, error, length).
    reinject: Option<(u32, u32, u32)>,
    /// RIP at the last exit, to tell whether the monitor moved it.
    exit_rip: u64,
}

/// A virtual CPU.
pub struct Vcpu {
    header: ObjectHeader,
    guest: Arc<Guest>,
    running: AtomicBool,
    inner: UnsafeCell<VcpuInner>,
}

// SAFETY: `inner` is only touched by the thread that set `running`.
unsafe impl Sync for Vcpu {}
// SAFETY: as above; the frames it names are plain memory.
unsafe impl Send for Vcpu {}

/// The MSR bitmap every guest shares: every access exits except the three
/// segment-base MSRs, which the guest owns outright.
static MSR_BITMAP: crate::sync::Once<u64> = crate::sync::Once::new();
static MSR_BITMAP_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

fn msr_bitmap() -> Option<u64> {
    let _guard = MSR_BITMAP_LOCK.lock();
    if let Some(&phys) = MSR_BITMAP.try_get() {
        return Some(phys);
    }
    let pfn = phys::alloc_zeroed()?;
    let phys_addr = phys::pfn_to_phys(pfn);
    let bitmap = phys::phys_to_virt(phys_addr) as *mut u8;
    // SAFETY: a fresh frame of our own.
    unsafe {
        core::ptr::write_bytes(bitmap, 0xFF, PAGE as usize);
        for msr in [cpu::MSR_FS_BASE, cpu::MSR_GS_BASE, cpu::MSR_KERNEL_GS_BASE] {
            let bit = (msr - 0xC000_0000) as usize;
            for area in [0x400usize, 0xC00] {
                *bitmap.add(area + bit / 8) &= !(1 << (bit % 8));
            }
        }
    }
    Some(*MSR_BITMAP.init(phys_addr))
}

impl Vcpu {
    /// A virtual CPU in `guest`, with every register zero.
    pub fn new(guest: Arc<Guest>) -> Result<Arc<Self>, Error> {
        let caps = vmx::caps().ok_or(Error::NotSupported)?;
        msr_bitmap().ok_or(Error::NoMemory)?;
        let vmcs = phys::alloc_zeroed().ok_or(Error::NoMemory)?;
        let Some(fpu) = phys::alloc_zeroed() else {
            // SAFETY: allocated just above and not shared.
            unsafe { phys::free(vmcs) };
            return Err(Error::NoMemory);
        };
        // SAFETY: fresh frames of our own.
        unsafe {
            (phys::phys_to_virt(phys::pfn_to_phys(vmcs)) as *mut u32).write(caps.revision);
            // The reset state of the FPU: x87 control word and MXCSR.
            let area = phys::phys_to_virt(phys::pfn_to_phys(fpu)) as *mut u8;
            (area as *mut u16).write(0x37F);
            (area.add(24) as *mut u32).write(0x1F80);
        }
        Ok(Arc::new(Self {
            header: ObjectHeader::new(ObjectType::Vcpu, Signals::NONE),
            guest,
            running: AtomicBool::new(false),
            inner: UnsafeCell::new(VcpuInner {
                vmcs,
                fpu,
                configured: false,
                entry_base: 0,
                proc_base: 0,
                preemption_timer: false,
                gprs: Gprs::default(),
                state: VcpuState::default(),
                state_dirty: true,
                syscall_msrs: [0; 4],
                kernel_gs_base: 0,
                pending: None,
                reinject: None,
                exit_rip: 0,
            }),
        }))
    }

    fn claim(&self) -> Result<Claim<'_>, Error> {
        if self.running.swap(true, Ordering::Acquire) {
            return Err(Error::BadState);
        }
        Ok(Claim(self))
    }

    /// The segment and control state as of the last exit (or the last
    /// `set_state`).
    pub fn get_state(&self) -> Result<VcpuState, Error> {
        let mut claim = self.claim()?;
        Ok(claim.inner().state)
    }

    /// Replace the segment and control state.
    pub fn set_state(&self, state: &VcpuState) -> Result<(), Error> {
        let mut claim = self.claim()?;
        let inner = claim.inner();
        inner.state = *state;
        inner.state_dirty = true;
        Ok(())
    }

    /// Enter the guest until something needs the monitor.
    pub fn run(&self, run: &mut VcpuRun) -> Result<(), Error> {
        let caps = vmx::caps().ok_or(Error::NotSupported)?;
        let mut claim = self.claim()?;
        let flags = cpu::interrupts_disable_save();
        let result = claim.run(&caps, &self.guest, run);
        // SAFETY: restoring the state saved above.
        unsafe { cpu::interrupts_restore(flags) };
        result
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();
        // SAFETY: the VMCS was cleared at the end of every run, so no CPU
        // holds it; both frames are ours alone.
        unsafe {
            phys::free(inner.vmcs);
            phys::free(inner.fpu);
        }
    }
}

impl KernelObject for Vcpu {
    fn header(&self) -> &ObjectHeader {
        &self.header
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Exclusive use of a virtual CPU.
struct Claim<'a>(&'a Vcpu);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

impl Claim<'_> {
    #[allow(clippy::mut_from_ref)]
    fn inner(&mut self) -> &mut VcpuInner {
        // SAFETY: the claim is exclusive.
        unsafe { &mut *self.0.inner.get() }
    }

    fn run(&mut self, caps: &Caps, guest: &Guest, run: &mut VcpuRun) -> Result<(), Error> {
        // SAFETY: interrupts are off, so this CPU stays this CPU.
        unsafe { vmx::ensure_on(caps) }.map_err(|_| Error::NotSupported)?;
        let inner = self.inner();
        let vmcs = phys::pfn_to_phys(inner.vmcs);
        // SAFETY: the region carries the revision identifier and is current
        // nowhere else (it was cleared at the end of the last run).
        unsafe { vmx::vmptrld(vmcs) }.map_err(|_| Error::BadState)?;
        // SAFETY: the VMCS is current.
        unsafe {
            if !inner.configured {
                if let Err(error) = configure(caps, inner) {
                    let _ = vmx::vmclear(vmcs);
                    return Err(error);
                }
                inner.configured = true;
            }
            write_host_state();
            if inner.state_dirty {
                write_guest_state(caps, inner);
                inner.state_dirty = false;
            }
            vmx::invept_single(guest.eptp);
        }

        // The registers the monitor sent.
        let regs = &run.regs;
        inner.gprs.regs = [
            regs.rax, regs.rcx, regs.rdx, regs.rbx, regs.rsp, regs.rbp, regs.rsi, regs.rdi, regs.r8, regs.r9,
            regs.r10, regs.r11, regs.r12, regs.r13, regs.r14, regs.r15,
        ];
        // SAFETY: the VMCS is current.
        unsafe {
            vmx::write(field::GUEST_RSP, regs.rsp);
            vmx::write(field::GUEST_RIP, regs.rip);
            vmx::write(field::GUEST_RFLAGS, (regs.rflags & 0x3F_7FD7) | 2);
            if regs.rip != inner.exit_rip {
                // The monitor completed an instruction; any blocking by STI
                // or MOV SS ended with it.
                let blocking = vmx::read(field::GUEST_INTERRUPTIBILITY);
                vmx::write(field::GUEST_INTERRUPTIBILITY, blocking & !3);
            }
        }
        inner.pending = (run.inject & VCPU_INJECT_VALID != 0).then_some((run.inject, run.inject_error));

        // The guest's SYSCALL MSRs and KERNEL_GS_BASE go into the hardware
        // for the whole run: nothing in between enters or leaves user mode.
        const SYSCALL_MSRS: [u32; 4] = [cpu::MSR_STAR, cpu::MSR_LSTAR, vmx::MSR_CSTAR, cpu::MSR_SFMASK];
        let mut host_msrs = [0u64; 4];
        // SAFETY: architectural MSRs; restored below before anything can
        // use them.
        let host_kernel_gs = unsafe {
            for (i, &msr) in SYSCALL_MSRS.iter().enumerate() {
                host_msrs[i] = cpu::rdmsr(msr);
                cpu::wrmsr(msr, inner.syscall_msrs[i]);
            }
            let kgs = cpu::rdmsr(cpu::MSR_KERNEL_GS_BASE);
            cpu::wrmsr(cpu::MSR_KERNEL_GS_BASE, inner.kernel_gs_base);
            kgs
        };
        let (gdt, idt) = save_tables();

        let result = run_loop(caps, guest, inner, run);

        // SAFETY: putting back what was saved above.
        unsafe {
            restore_tables(&gdt, &idt);
            for (i, &msr) in SYSCALL_MSRS.iter().enumerate() {
                inner.syscall_msrs[i] = cpu::rdmsr(msr);
                cpu::wrmsr(msr, host_msrs[i]);
            }
            inner.kernel_gs_base = cpu::rdmsr(cpu::MSR_KERNEL_GS_BASE);
            cpu::wrmsr(cpu::MSR_KERNEL_GS_BASE, host_kernel_gs);
        }

        // Back to the monitor: registers, and the state for `get_state`.
        // SAFETY: the VMCS is still current.
        unsafe {
            let g = &inner.gprs.regs;
            run.regs = GuestRegs {
                rax: g[0],
                rcx: g[1],
                rdx: g[2],
                rbx: g[3],
                rsp: vmx::read(field::GUEST_RSP),
                rbp: g[5],
                rsi: g[6],
                rdi: g[7],
                r8: g[8],
                r9: g[9],
                r10: g[10],
                r11: g[11],
                r12: g[12],
                r13: g[13],
                r14: g[14],
                r15: g[15],
                rip: vmx::read(field::GUEST_RIP),
                rflags: vmx::read(field::GUEST_RFLAGS),
            };
            inner.exit_rip = run.regs.rip;
            read_guest_state(inner);
            run.inject = match inner.pending {
                Some((info, _)) => info,
                None => 0,
            };
            let _ = vmx::vmclear(vmcs);
        }
        result
    }
}

// ---------------------------------------------------------------------------
// The VMCS
// ---------------------------------------------------------------------------

const CR0_PE: u64 = 1 << 0;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const CR0_PG: u64 = 1 << 31;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

fn cr0_fixed(caps: &Caps, unrestricted: bool) -> u64 {
    if unrestricted {
        caps.cr0_fixed0 & !(CR0_PE | CR0_PG)
    } else {
        caps.cr0_fixed0
    }
}

/// Set the controls and the guest state no monitor needs to choose.
///
/// # Safety
/// The vCPU's VMCS is current.
unsafe fn configure(caps: &Caps, inner: &mut VcpuInner) -> Result<(), Error> {
    let unsupported = |_| Error::NotSupported;
    let pin_wanted = pin::EXTERNAL_INTERRUPT | pin::NMI | pin::PREEMPTION_TIMER;
    let pin = Caps::settle(caps.pin, pin_wanted, pin::EXTERNAL_INTERRUPT | pin::NMI).ok_or(()).map_err(unsupported)?;
    inner.preemption_timer = pin & pin::PREEMPTION_TIMER != 0;
    let exits = proc::HLT
        | proc::MWAIT
        | proc::RDPMC
        | proc::CR8_LOAD
        | proc::CR8_STORE
        | proc::MOV_DR
        | proc::UNCONDITIONAL_IO
        | proc::MSR_BITMAPS
        | proc::MONITOR
        | proc::SECONDARY;
    let proc = Caps::settle(caps.proc, exits, exits).ok_or(()).map_err(unsupported)?;
    let proc2 = Caps::settle(caps.proc2, proc2::EPT | proc2::UNRESTRICTED | proc2::RDTSCP, proc2::EPT)
        .ok_or(())
        .map_err(unsupported)?;
    use vmx::exit_ctl as x;
    let exit = Caps::settle(
        caps.exit,
        x::HOST_64BIT | x::SAVE_PAT | x::LOAD_PAT | x::SAVE_EFER | x::LOAD_EFER | x::SAVE_DEBUG,
        x::HOST_64BIT | x::SAVE_EFER | x::LOAD_EFER,
    )
    .ok_or(())
    .map_err(unsupported)?;
    let entry = Caps::settle(caps.entry, entry_ctl::LOAD_PAT | entry_ctl::LOAD_EFER | entry_ctl::LOAD_DEBUG, entry_ctl::LOAD_EFER)
        .ok_or(())
        .map_err(unsupported)?;
    inner.entry_base = entry & !entry_ctl::IA32E_GUEST;
    inner.proc_base = proc & !proc::INTERRUPT_WINDOW;

    let unrestricted = proc2 & proc2::UNRESTRICTED != 0;
    // SAFETY: the caller's contract.
    unsafe {
        vmx::write(field::PIN_CONTROLS, pin as u64);
        vmx::write(field::PROC_CONTROLS, inner.proc_base as u64);
        vmx::write(field::PROC_CONTROLS2, proc2 as u64);
        vmx::write(field::EXIT_CONTROLS, exit as u64);
        vmx::write(field::ENTRY_CONTROLS, inner.entry_base as u64);
        vmx::write(field::EXCEPTION_BITMAP, 0);
        vmx::write(field::CR3_TARGET_COUNT, 0);
        vmx::write(field::EXIT_MSR_STORE_COUNT, 0);
        vmx::write(field::EXIT_MSR_LOAD_COUNT, 0);
        vmx::write(field::ENTRY_MSR_LOAD_COUNT, 0);
        vmx::write(field::ENTRY_INTERRUPTION_INFO, 0);
        vmx::write(field::MSR_BITMAP, msr_bitmap().ok_or(Error::NoMemory)?);
        vmx::write(field::TSC_OFFSET, 0);
        vmx::write(field::EPT_POINTER, 0);
        vmx::write(field::CR0_MASK, cr0_fixed(caps, unrestricted) | CR0_CD | CR0_NW);
        vmx::write(field::CR4_MASK, caps.cr4_fixed0);
        vmx::write(field::VMCS_LINK_POINTER, u64::MAX);
        vmx::write(field::GUEST_DEBUGCTL, 0);
        vmx::write(field::GUEST_DR7, 0x400);
        vmx::write(field::GUEST_PAT, 0x0007_0406_0007_0406);
        vmx::write(field::GUEST_ACTIVITY, 0);
        vmx::write(field::GUEST_INTERRUPTIBILITY, 0);
        vmx::write(field::GUEST_PENDING_DEBUG, 0);
        vmx::write(field::GUEST_SYSENTER_CS, 0);
        vmx::write(field::GUEST_SYSENTER_ESP, 0);
        vmx::write(field::GUEST_SYSENTER_EIP, 0);
        vmx::write(field::HOST_SYSENTER_CS, 0);
        vmx::write(field::HOST_SYSENTER_ESP, 0);
        vmx::write(field::HOST_SYSENTER_EIP, 0);
    }
    Ok(())
}

/// Host state: what VM exit puts back. Per CPU, so on every run.
///
/// # Safety
/// A VMCS is current; interrupts are off.
unsafe fn write_host_state() {
    let (gdt, idt, tss) = vmx::host_tables();
    let tr: u16;
    // SAFETY: reading TR.
    unsafe { asm!("str {:x}", out(reg) tr, options(nostack, nomem)) };
    // SAFETY: the caller's contract.
    unsafe {
        vmx::write(field::HOST_CR0, cpu::read_cr0());
        vmx::write(field::HOST_CR3, cpu::read_cr3());
        vmx::write(field::HOST_CR4, cpu::read_cr4());
        vmx::write(field::HOST_CS_SELECTOR, crate::arch::x86_64::segmentation::KERNEL_CS as u64);
        vmx::write(field::HOST_SS_SELECTOR, crate::arch::x86_64::segmentation::KERNEL_SS as u64);
        for f in [field::HOST_DS_SELECTOR, field::HOST_ES_SELECTOR, field::HOST_FS_SELECTOR, field::HOST_GS_SELECTOR] {
            vmx::write(f, 0);
        }
        vmx::write(field::HOST_TR_SELECTOR, tr as u64);
        vmx::write(field::HOST_FS_BASE, cpu::rdmsr(cpu::MSR_FS_BASE));
        vmx::write(field::HOST_GS_BASE, cpu::rdmsr(cpu::MSR_GS_BASE));
        vmx::write(field::HOST_TR_BASE, tss);
        vmx::write(field::HOST_GDTR_BASE, gdt);
        vmx::write(field::HOST_IDTR_BASE, idt);
        vmx::write(field::HOST_EFER, cpu::rdmsr(cpu::MSR_EFER));
        vmx::write(field::HOST_PAT, cpu::rdmsr(vmx::MSR_PAT));
        vmx::write(field::HOST_RIP, vmx_exit_address());
    }
}

fn segment_fields(index: usize) -> [u32; 4] {
    use field::*;
    // selector, base, limit, access -- in VcpuState order.
    const TABLE: [[u32; 4]; 8] = [
        [GUEST_CS_SELECTOR, GUEST_CS_BASE, GUEST_CS_LIMIT, GUEST_CS_ACCESS],
        [GUEST_DS_SELECTOR, GUEST_DS_BASE, GUEST_DS_LIMIT, GUEST_DS_ACCESS],
        [GUEST_ES_SELECTOR, GUEST_ES_BASE, GUEST_ES_LIMIT, GUEST_ES_ACCESS],
        [GUEST_FS_SELECTOR, GUEST_FS_BASE, GUEST_FS_LIMIT, GUEST_FS_ACCESS],
        [GUEST_GS_SELECTOR, GUEST_GS_BASE, GUEST_GS_LIMIT, GUEST_GS_ACCESS],
        [GUEST_SS_SELECTOR, GUEST_SS_BASE, GUEST_SS_LIMIT, GUEST_SS_ACCESS],
        [GUEST_TR_SELECTOR, GUEST_TR_BASE, GUEST_TR_LIMIT, GUEST_TR_ACCESS],
        [GUEST_LDTR_SELECTOR, GUEST_LDTR_BASE, GUEST_LDTR_LIMIT, GUEST_LDTR_ACCESS],
    ];
    TABLE[index]
}

fn segments(state: &mut VcpuState) -> [&mut GuestSegment; 8] {
    [&mut state.cs, &mut state.ds, &mut state.es, &mut state.fs, &mut state.gs, &mut state.ss, &mut state.tr, &mut state.ldtr]
}

/// # Safety
/// The vCPU's VMCS is current.
unsafe fn write_guest_state(caps: &Caps, inner: &mut VcpuInner) {
    let mut state = inner.state;
    // SAFETY: the caller's contract.
    unsafe {
        for (i, segment) in segments(&mut state).into_iter().enumerate() {
            let [sel, base, limit, access] = segment_fields(i);
            vmx::write(sel, segment.selector as u64);
            vmx::write(base, segment.base);
            vmx::write(limit, segment.limit as u64);
            // An all-zero descriptor is an unusable one.
            vmx::write(access, if segment.access == 0 { 1 << 16 } else { segment.access as u64 });
        }
        vmx::write(field::GUEST_GDTR_BASE, state.gdt_base);
        vmx::write(field::GUEST_GDTR_LIMIT, state.gdt_limit as u64);
        vmx::write(field::GUEST_IDTR_BASE, state.idt_base);
        vmx::write(field::GUEST_IDTR_LIMIT, state.idt_limit as u64);
        set_cr0(caps, state.cr0);
        set_cr4(caps, state.cr4);
        vmx::write(field::GUEST_CR3, state.cr3);
        inner.gprs.cr2 = state.cr2;
        set_efer(inner, state.efer);
    }
}

/// # Safety
/// The vCPU's VMCS is current.
unsafe fn read_guest_state(inner: &mut VcpuInner) {
    let mut state = inner.state;
    // SAFETY: the caller's contract.
    unsafe {
        for (i, segment) in segments(&mut state).into_iter().enumerate() {
            let [sel, base, limit, access] = segment_fields(i);
            segment.selector = vmx::read(sel) as u16;
            segment.base = vmx::read(base);
            segment.limit = vmx::read(limit) as u32;
            let ar = vmx::read(access) as u32;
            segment.access = if ar & (1 << 16) != 0 { 0 } else { ar };
        }
        state.gdt_base = vmx::read(field::GUEST_GDTR_BASE);
        state.gdt_limit = vmx::read(field::GUEST_GDTR_LIMIT) as u32;
        state.idt_base = vmx::read(field::GUEST_IDTR_BASE);
        state.idt_limit = vmx::read(field::GUEST_IDTR_LIMIT) as u32;
        state.cr0 = vmx::read(field::CR0_SHADOW);
        state.cr4 = vmx::read(field::CR4_SHADOW);
        state.cr3 = vmx::read(field::GUEST_CR3);
        state.efer = vmx::read(field::GUEST_EFER);
    }
    state.cr2 = inner.gprs.cr2;
    inner.state = state;
}

/// Load a guest-visible CR0: the hardware gets the bits VMX insists on.
unsafe fn set_cr0(caps: &Caps, value: u64) {
    // SAFETY: the caller's contract (a current VMCS).
    unsafe {
        let unrestricted = vmx::read(field::PROC_CONTROLS2) as u32 & proc2::UNRESTRICTED != 0;
        let real = ((value | cr0_fixed(caps, unrestricted)) & caps.cr0_fixed1) & !(CR0_CD | CR0_NW);
        vmx::write(field::CR0_SHADOW, value);
        vmx::write(field::GUEST_CR0, real);
    }
}

unsafe fn set_cr4(caps: &Caps, value: u64) {
    // SAFETY: the caller's contract.
    unsafe {
        vmx::write(field::CR4_SHADOW, value);
        vmx::write(field::GUEST_CR4, (value | caps.cr4_fixed0) & caps.cr4_fixed1);
    }
}

/// Load EFER, and IA-32e mode guest with it.
unsafe fn set_efer(inner: &VcpuInner, value: u64) {
    // SAFETY: the caller's contract.
    unsafe {
        vmx::write(field::GUEST_EFER, value);
        let entry = inner.entry_base | if value & EFER_LMA != 0 { entry_ctl::IA32E_GUEST } else { 0 };
        vmx::write(field::ENTRY_CONTROLS, entry as u64);
    }
}

// ---------------------------------------------------------------------------
// Entering and leaving the guest
// ---------------------------------------------------------------------------

extern "sysv64" {
    /// Load the guest registers and FPU state, `vmlaunch` (or `vmresume`),
    /// and on exit save them back. Returns 0 after an exit, 1 if the entry
    /// instruction itself failed.
    fn vmx_enter(gprs: *mut Gprs, launched: u64, fpu: u64) -> u64;
    static vmx_exit_label: u8;
}

fn vmx_exit_address() -> u64 {
    // SAFETY: only the address is taken.
    unsafe { &vmx_exit_label as *const u8 as u64 }
}

global_asm!(
    r#"
.section .text
.globl vmx_enter
vmx_enter:
    push    rbp
    push    rbx
    push    r12
    push    r13
    push    r14
    push    r15
    push    rdi                 /* [rsp+8]: the register file */
    push    rdx                 /* [rsp]:   the guest FPU area */

    /* The guest's x87/SSE/AVX state. The thread's own was saved on entry
       to the kernel and comes back on the way out; the kernel's is dead
       across this call (every vector register is caller-saved). */
    mov     rcx, rdx
    cmp     byte ptr [rip + fpu_use_xsave], 0
    je      1f
    mov     eax, -1
    mov     edx, -1
    xrstor64 [rcx]
    jmp     2f
1:  fxrstor64 [rcx]
2:
    mov     rax, 0x6C14         /* HOST_RSP */
    vmwrite rax, rsp
    mov     rax, [rdi + 128]
    mov     cr2, rax

    test    rsi, rsi            /* flags survive the moves below */
    mov     rax, [rdi + 0]
    mov     rcx, [rdi + 8]
    mov     rdx, [rdi + 16]
    mov     rbx, [rdi + 24]
    mov     rbp, [rdi + 40]
    mov     rsi, [rdi + 48]
    mov     r8,  [rdi + 64]
    mov     r9,  [rdi + 72]
    mov     r10, [rdi + 80]
    mov     r11, [rdi + 88]
    mov     r12, [rdi + 96]
    mov     r13, [rdi + 104]
    mov     r14, [rdi + 112]
    mov     r15, [rdi + 120]
    mov     rdi, [rdi + 56]
    jnz     3f
    vmlaunch
    jmp     4f
3:  vmresume
4:
    /* The entry instruction failed: no guest ran, the stack is as it was. */
    ldmxcsr [rip + vmx_default_mxcsr]
    fninit
    pop     rdx
    pop     rdi
    pop     r15
    pop     r14
    pop     r13
    pop     r12
    pop     rbx
    pop     rbp
    mov     eax, 1
    ret

.globl vmx_exit_label
vmx_exit_label:
    /* RSP is HOST_RSP: [rsp] the FPU area, [rsp+8] the register file. */
    push    rdi
    mov     rdi, [rsp + 16]
    mov     [rdi + 0], rax
    mov     [rdi + 8], rcx
    mov     [rdi + 16], rdx
    mov     [rdi + 24], rbx
    mov     [rdi + 40], rbp
    mov     [rdi + 48], rsi
    mov     [rdi + 64], r8
    mov     [rdi + 72], r9
    mov     [rdi + 80], r10
    mov     [rdi + 88], r11
    mov     [rdi + 96], r12
    mov     [rdi + 104], r13
    mov     [rdi + 112], r14
    mov     [rdi + 120], r15
    pop     rax
    mov     [rdi + 56], rax
    mov     rax, cr2
    mov     [rdi + 128], rax

    mov     rcx, [rsp]
    cmp     byte ptr [rip + fpu_use_xsave], 0
    je      5f
    mov     eax, -1
    mov     edx, -1
    xsave64 [rcx]
    jmp     6f
5:  fxsave64 [rcx]
6:  ldmxcsr [rip + vmx_default_mxcsr]
    fninit
    pop     rdx
    pop     rdi
    pop     r15
    pop     r14
    pop     r13
    pop     r12
    pop     rbx
    pop     rbp
    xor     eax, eax
    ret

.section .rodata
.balign 4
vmx_default_mxcsr:
    .long 0x1F80
.section .text
"#
);

#[repr(C, packed)]
struct TableRegister {
    limit: u16,
    base: u64,
}

fn save_tables() -> (TableRegister, TableRegister) {
    let mut gdt = TableRegister { limit: 0, base: 0 };
    let mut idt = TableRegister { limit: 0, base: 0 };
    // SAFETY: storing descriptor-table registers has no side effects.
    unsafe {
        asm!("sgdt [{}]", in(reg) &mut gdt, options(nostack));
        asm!("sidt [{}]", in(reg) &mut idt, options(nostack));
    }
    (gdt, idt)
}

/// VM exit leaves both limits at 0xFFFF; put the real ones back.
unsafe fn restore_tables(gdt: &TableRegister, idt: &TableRegister) {
    // SAFETY: the values were read from these registers on this CPU.
    unsafe {
        asm!("lgdt [{}]", in(reg) gdt, options(nostack));
        asm!("lidt [{}]", in(reg) idt, options(nostack));
    }
}

/// Interruption-information types.
const TYPE_EXTERNAL: u32 = 0;
const TYPE_NMI: u32 = 2;
const TYPE_HW_EXCEPTION: u32 = 3;
const INFO_ERROR_CODE: u32 = 1 << 11;

fn exception(vector: u8, error: Option<u32>) -> (u32, u32) {
    let mut info = VCPU_INJECT_VALID | (TYPE_HW_EXCEPTION << 8) | vector as u32;
    if error.is_some() {
        info |= INFO_ERROR_CODE;
    }
    (info, error.unwrap_or(0))
}

/// Whether the host needs this thread back.
fn host_wants_thread() -> bool {
    percpu::current().need_resched.load(Ordering::Relaxed)
        || crate::sched::current_is_dead()
        || crate::sched::current_thread().is_some_and(|t| t.upcall_pending())
}

fn run_loop(caps: &Caps, guest: &Guest, inner: &mut VcpuInner, run: &mut VcpuRun) -> Result<(), Error> {
    let deadline = run.deadline_ns;
    let mut launched = false;
    // SAFETY (throughout): the vCPU's VMCS is current on this CPU, and
    // interrupts are off except inside the `sti; nop; cli` window.
    unsafe {
        vmx::write(field::EPT_POINTER, guest.eptp);
        loop {
            if deadline != 0 && crate::time::now_ns() >= deadline {
                run.exit = vcpu_exit::DEADLINE;
                return Ok(());
            }
            prepare_injection(inner);
            if inner.preemption_timer {
                let ticks = if deadline == 0 {
                    u32::MAX as u64
                } else {
                    let ns = deadline.saturating_sub(crate::time::now_ns()) as u128;
                    ((ns * crate::time::tsc_hz() as u128 / 1_000_000_000) >> caps.preemption_rate).min(u32::MAX as u128) as u64
                };
                vmx::write(field::PREEMPTION_TIMER, ticks);
            }

            let failed = vmx_enter(&mut inner.gprs, launched as u64, phys::phys_to_virt(phys::pfn_to_phys(inner.fpu)));
            if failed != 0 {
                run.exit = vcpu_exit::FAILED;
                run.hw_reason = u32::MAX;
                run.qualification = vmx::read(field::VM_INSTRUCTION_ERROR);
                return Ok(());
            }
            launched = true;

            let exit_reason = vmx::read(field::EXIT_REASON) as u32;
            run.hw_reason = exit_reason & 0xFFFF;
            run.qualification = vmx::read(field::EXIT_QUALIFICATION);
            run.instruction_len = vmx::read(field::EXIT_INSTRUCTION_LEN) as u32;

            // An event whose delivery this exit cut short goes again.
            let vectoring = vmx::read(field::IDT_VECTORING_INFO) as u32;
            if vectoring & VCPU_INJECT_VALID != 0 {
                let error = vmx::read(field::IDT_VECTORING_ERROR) as u32;
                inner.reinject = Some((vectoring & !(1 << 12), error, run.instruction_len));
            }

            if exit_reason & (1 << 31) != 0 {
                run.exit = vcpu_exit::FAILED;
                return Ok(());
            }
            if let Some(exit) = handle_exit(caps, guest, inner, run, exit_reason & 0xFFFF)? {
                run.exit = exit;
                return Ok(());
            }
        }
    }
}

/// Program the next entry's event injection, or ask to be told when the
/// guest can take the pending interrupt.
///
/// # Safety
/// The vCPU's VMCS is current.
unsafe fn prepare_injection(inner: &mut VcpuInner) {
    // SAFETY: the caller's contract.
    unsafe {
        let mut window = false;
        if let Some((info, error, len)) = inner.reinject.take() {
            vmx::write(field::ENTRY_INTERRUPTION_INFO, info as u64);
            vmx::write(field::ENTRY_EXCEPTION_ERROR, error as u64);
            vmx::write(field::ENTRY_INSTRUCTION_LEN, len as u64);
            window = inner.pending.is_some();
        } else if let Some((info, error)) = inner.pending {
            let kind = (info >> 8) & 7;
            let can_take = kind != TYPE_EXTERNAL || {
                let rflags = vmx::read(field::GUEST_RFLAGS);
                let blocking = vmx::read(field::GUEST_INTERRUPTIBILITY);
                rflags & (1 << 9) != 0 && blocking & 3 == 0
            };
            if can_take {
                vmx::write(field::ENTRY_INTERRUPTION_INFO, (info & 0x8000_0FFF) as u64);
                vmx::write(field::ENTRY_EXCEPTION_ERROR, error as u64);
                inner.pending = None;
            } else {
                window = true;
            }
        }
        let proc = inner.proc_base | if window { proc::INTERRUPT_WINDOW } else { 0 };
        vmx::write(field::PROC_CONTROLS, proc as u64);
    }
}

/// Step over the instruction that exited.
unsafe fn skip_instruction(len: u32) {
    // SAFETY: the caller's contract (a current VMCS).
    unsafe {
        let rip = vmx::read(field::GUEST_RIP);
        vmx::write(field::GUEST_RIP, rip.wrapping_add(len as u64));
        let blocking = vmx::read(field::GUEST_INTERRUPTIBILITY);
        vmx::write(field::GUEST_INTERRUPTIBILITY, blocking & !3);
    }
}

fn gpr(inner: &VcpuInner, index: usize) -> u64 {
    if index == RSP {
        // SAFETY: called with the VMCS current.
        unsafe { vmx::read(field::GUEST_RSP) }
    } else {
        inner.gprs.regs[index]
    }
}

fn set_gpr(inner: &mut VcpuInner, index: usize, value: u64) {
    if index == RSP {
        // SAFETY: called with the VMCS current.
        unsafe { vmx::write(field::GUEST_RSP, value) };
    } else {
        inner.gprs.regs[index] = value;
    }
}

/// Handle an exit in the kernel if it is one the kernel owns. `Some(exit)`
/// sends it to the monitor.
///
/// # Safety
/// The vCPU's VMCS is current; interrupts are off.
unsafe fn handle_exit(caps: &Caps, guest: &Guest, inner: &mut VcpuInner, run: &mut VcpuRun, exit_reason: u32) -> Result<Option<u32>, Error> {
    let qualification = run.qualification;
    let len = run.instruction_len;
    // SAFETY: the caller's contract, throughout.
    unsafe {
        match exit_reason {
            reason::EXTERNAL_INTERRUPT => {
                // The interrupt is still pending at the local APIC: let the
                // host take it, on this stack, now.
                asm!("sti", "nop", "cli", options(nomem, nostack));
                if host_wants_thread() {
                    return Ok(Some(vcpu_exit::INTERRUPTED));
                }
            }
            reason::EXCEPTION_NMI => {
                let info = vmx::read(field::EXIT_INTERRUPTION_INFO) as u32;
                if (info >> 8) & 7 == TYPE_NMI {
                    asm!("int 2", options(nomem, nostack));
                } else {
                    return Ok(Some(vcpu_exit::UNHANDLED));
                }
            }
            reason::PREEMPTION_TIMER | reason::INTERRUPT_WINDOW => {}
            reason::TRIPLE_FAULT => return Ok(Some(vcpu_exit::SHUTDOWN)),
            reason::EPT_VIOLATION => {
                let gpa = vmx::read(field::GUEST_PHYSICAL_ADDRESS);
                if !guest.fault_in(gpa)? {
                    run.gpa = gpa;
                    return Ok(Some(vcpu_exit::MMIO));
                }
            }
            reason::CPUID => return Ok(Some(vcpu_exit::CPUID)),
            reason::VMCALL => return Ok(Some(vcpu_exit::VMCALL)),
            reason::HLT => {
                // With an interrupt ready to go there is nothing to wait for.
                let ready = inner.pending.is_some_and(|(info, _)| (info >> 8) & 7 == TYPE_EXTERNAL)
                    && vmx::read(field::GUEST_RFLAGS) & (1 << 9) != 0;
                if !ready {
                    return Ok(Some(vcpu_exit::HLT));
                }
                skip_instruction(len);
            }
            reason::IO => {
                if qualification & (1 << 4) != 0 {
                    // String I/O: not something the devices on offer use.
                    return Ok(Some(vcpu_exit::UNHANDLED));
                }
                let size = (qualification & 7) as u8 + 1;
                run.size = size;
                run.write = (qualification & (1 << 3) == 0) as u8;
                run.port = (qualification >> 16) as u16;
                let mask = if size == 8 { u64::MAX } else { (1u64 << (size as u32 * 8)) - 1 };
                run.data = inner.gprs.regs[0] & mask;
                return Ok(Some(vcpu_exit::IO));
            }
            reason::RDMSR => {
                let msr = inner.gprs.regs[1] as u32;
                match read_msr(inner, msr) {
                    Some(value) => {
                        inner.gprs.regs[0] = value & 0xFFFF_FFFF;
                        inner.gprs.regs[2] = value >> 32;
                        skip_instruction(len);
                    }
                    None => {
                        run.msr = msr;
                        return Ok(Some(vcpu_exit::RDMSR));
                    }
                }
            }
            reason::WRMSR => {
                let msr = inner.gprs.regs[1] as u32;
                let value = (inner.gprs.regs[2] << 32) | (inner.gprs.regs[0] & 0xFFFF_FFFF);
                if write_msr(inner, msr, value) {
                    skip_instruction(len);
                } else {
                    run.msr = msr;
                    run.data = value;
                    return Ok(Some(vcpu_exit::WRMSR));
                }
            }
            reason::CR_ACCESS => {
                cr_access(caps, inner, qualification);
                skip_instruction(len);
            }
            reason::DR_ACCESS => {
                // Debug registers are not virtualized: reads see the reset
                // values, writes are dropped.
                if qualification & (1 << 4) != 0 {
                    let value = match qualification & 7 {
                        6 => 0xFFFF_0FF0,
                        7 => 0x400,
                        _ => 0,
                    };
                    set_gpr(inner, ((qualification >> 8) & 15) as usize, value);
                }
                skip_instruction(len);
            }
            reason::XSETBV => {
                let value = (inner.gprs.regs[2] << 32) | (inner.gprs.regs[0] & 0xFFFF_FFFF);
                let (lo, hi): (u32, u32);
                asm!("xgetbv", in("ecx") 0u32, out("eax") lo, out("edx") hi, options(nomem, nostack));
                let host = ((hi as u64) << 32) | lo as u64;
                // The hardware keeps the host's XCR0; a guest asking for a
                // subset of it saves a little more state than it needs to.
                let valid = inner.gprs.regs[1] as u32 == 0 && value & 1 != 0 && value & !host == 0 && (value & 4 == 0 || value & 2 != 0);
                if valid {
                    skip_instruction(len);
                } else {
                    inner.pending = Some(exception(13, Some(0)));
                }
            }
            reason::MWAIT | reason::MONITOR => inner.pending = Some(exception(6, None)),
            reason::RDPMC => inner.pending = Some(exception(13, Some(0))),
            reason::INVD | reason::WBINVD => skip_instruction(len),
            _ => return Ok(Some(vcpu_exit::UNHANDLED)),
        }
    }
    Ok(None)
}

const MSR_EFER: u32 = cpu::MSR_EFER;

/// The MSRs whose values live in the VMCS or in hardware.
unsafe fn read_msr(inner: &VcpuInner, msr: u32) -> Option<u64> {
    // SAFETY: the caller's contract (a current VMCS, the guest's SYSCALL
    // MSRs loaded).
    unsafe {
        Some(match msr {
            MSR_EFER => vmx::read(field::GUEST_EFER),
            cpu::MSR_STAR | cpu::MSR_LSTAR | vmx::MSR_CSTAR | cpu::MSR_SFMASK => cpu::rdmsr(msr),
            vmx::MSR_PAT => vmx::read(field::GUEST_PAT),
            vmx::MSR_SYSENTER_CS => vmx::read(field::GUEST_SYSENTER_CS),
            vmx::MSR_SYSENTER_ESP => vmx::read(field::GUEST_SYSENTER_ESP),
            vmx::MSR_SYSENTER_EIP => vmx::read(field::GUEST_SYSENTER_EIP),
            vmx::MSR_TSC => cpu::rdtsc(),
            _ => {
                let _ = inner;
                return None;
            }
        })
    }
}

unsafe fn write_msr(inner: &mut VcpuInner, msr: u32, value: u64) -> bool {
    // SAFETY: as in `read_msr`.
    unsafe {
        match msr {
            MSR_EFER => {
                let cr0 = vmx::read(field::CR0_SHADOW);
                let mut efer = value & !EFER_LMA;
                if efer & EFER_LME != 0 && cr0 & CR0_PG != 0 {
                    efer |= EFER_LMA;
                }
                set_efer(inner, efer);
            }
            cpu::MSR_STAR | cpu::MSR_LSTAR | vmx::MSR_CSTAR | cpu::MSR_SFMASK => cpu::wrmsr(msr, value),
            vmx::MSR_PAT => vmx::write(field::GUEST_PAT, value),
            vmx::MSR_SYSENTER_CS => vmx::write(field::GUEST_SYSENTER_CS, value),
            vmx::MSR_SYSENTER_ESP => vmx::write(field::GUEST_SYSENTER_ESP, value),
            vmx::MSR_SYSENTER_EIP => vmx::write(field::GUEST_SYSENTER_EIP, value),
            vmx::MSR_TSC => {}
            _ => return false,
        }
    }
    true
}

/// A `mov` to or from a control register, `clts` or `lmsw`.
unsafe fn cr_access(caps: &Caps, inner: &mut VcpuInner, qualification: u64) {
    let cr = qualification & 15;
    let kind = (qualification >> 4) & 3;
    let reg = ((qualification >> 8) & 15) as usize;
    // SAFETY: the caller's contract.
    unsafe {
        match (kind, cr) {
            (0, 0) => {
                let value = gpr(inner, reg);
                let old = vmx::read(field::CR0_SHADOW);
                set_cr0(caps, value);
                // Paging switched on or off with LME set: long mode follows.
                let efer = vmx::read(field::GUEST_EFER);
                if (old ^ value) & CR0_PG != 0 && efer & EFER_LME != 0 {
                    let efer = if value & CR0_PG != 0 { efer | EFER_LMA } else { efer & !EFER_LMA };
                    set_efer(inner, efer);
                }
            }
            (0, 3) => vmx::write(field::GUEST_CR3, gpr(inner, reg)),
            (0, 4) => set_cr4(caps, gpr(inner, reg)),
            (0, 8) => {}
            (1, 3) => set_gpr(inner, reg, vmx::read(field::GUEST_CR3)),
            (1, 8) => set_gpr(inner, reg, 0),
            (2, _) => {
                // clts
                let value = vmx::read(field::CR0_SHADOW) & !(1 << 3);
                set_cr0(caps, value);
            }
            (3, _) => {
                // lmsw: the low four bits, and PE can only be set.
                let source = (qualification >> 16) & 0xF;
                let old = vmx::read(field::CR0_SHADOW);
                let value = (old & !0xE) | (source & 0xF) | (old & CR0_PE);
                set_cr0(caps, value);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Self-test
// ---------------------------------------------------------------------------

/// Run a tiny 64-bit guest: it writes a byte to a port, asks `cpuid`, and
/// halts. `None` if this machine cannot run guests at all.
pub fn selftest() -> Option<Result<(), &'static str>> {
    if !available() {
        return None;
    }
    Some(selftest_inner())
}

fn selftest_inner() -> Result<(), &'static str> {
    let vmo = Vmo::new_anonymous(2 << 20, false).map_err(|_| "vmo")?;
    // Page tables: PML4 at 0x1000, PDPT at 0x2000, one 2 MiB page at 0.
    vmo.write(0x1000, &(0x2000u64 | 3).to_le_bytes()).map_err(|_| "write")?;
    vmo.write(0x2000, &(0x3000u64 | 3).to_le_bytes()).map_err(|_| "write")?;
    vmo.write(0x3000, &0x83u64.to_le_bytes()).map_err(|_| "write")?;
    // mov al, 'N'; out 0xE9, al; mov eax, 0x1234; cpuid; hlt; jmp $
    let code = [0xB0, b'N', 0xE6, 0xE9, 0xB8, 0x34, 0x12, 0x00, 0x00, 0x0F, 0xA2, 0xF4, 0xEB, 0xFE];
    vmo.write(0x4000, &code).map_err(|_| "write")?;

    let guest = Guest::new().map_err(|_| "guest")?;
    guest.map(vmo, 0, 0, 2 << 20).map_err(|_| "map")?;
    let vcpu = Vcpu::new(guest).map_err(|_| "vcpu")?;
    let code64 = GuestSegment { base: 0, limit: 0xFFFF_FFFF, access: 0xA09B, selector: 8, _pad: [0; 3] };
    let data = GuestSegment { base: 0, limit: 0xFFFF_FFFF, access: 0xC093, selector: 0x10, _pad: [0; 3] };
    let tss = GuestSegment { base: 0, limit: 0x67, access: 0x8B, selector: 0x18, _pad: [0; 3] };
    let state = VcpuState {
        cs: code64,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: tss,
        ldtr: GuestSegment::default(),
        gdt_limit: 0x1F,
        idt_limit: 0xFFF,
        cr0: 0x8000_0033,
        cr3: 0x1000,
        cr4: 0x20,
        efer: EFER_LME | EFER_LMA,
        ..VcpuState::default()
    };
    vcpu.set_state(&state).map_err(|_| "set_state")?;

    let mut run = VcpuRun::default();
    run.regs.rip = 0x4000;
    run.regs.rsp = 0x8000;
    run.regs.rflags = 2;
    let step = |run: &mut VcpuRun| -> Result<u32, &'static str> {
        for _ in 0..1000 {
            vcpu.run(run).map_err(|_| "run")?;
            if run.exit != vcpu_exit::INTERRUPTED {
                return Ok(run.exit);
            }
        }
        Err("never exited")
    };
    let describe = |run: &VcpuRun| {
        crate::warn!("hv selftest: exit {} hw {} qual {:#x} rip {:#x}", run.exit, run.hw_reason, run.qualification, run.regs.rip);
    };

    if step(&mut run)? != vcpu_exit::IO || run.port != 0xE9 || run.data != b'N' as u64 || run.write != 1 {
        describe(&run);
        return Err("expected out 0xe9");
    }
    run.regs.rip += run.instruction_len as u64;
    if step(&mut run)? != vcpu_exit::CPUID || run.regs.rax != 0x1234 {
        describe(&run);
        return Err("expected cpuid");
    }
    run.regs.rax = 0xBEEF;
    run.regs.rip += run.instruction_len as u64;
    if step(&mut run)? != vcpu_exit::HLT || run.regs.rax != 0xBEEF {
        describe(&run);
        return Err("expected hlt");
    }
    Ok(())
}
