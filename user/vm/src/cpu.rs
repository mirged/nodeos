//! What the guest sees of the CPU: `cpuid`, filtered down to a machine
//! with no local APIC (interrupts come from the 8259), no VMX of its own,
//! no performance counters, and a TSC whose frequency it is told rather
//! than has to measure; and the MSRs the kernel leaves to the monitor.

use core::arch::x86_64::{__cpuid_count, _rdtsc};

use libnode::abi::types::GuestRegs;

const BRAND_PADDING: u32 = u32::from_le_bytes(*b"    ");

pub struct CpuModel {
    pub tsc_hz: u64,
    xcr0: u64,
    max_leaf: u32,
}

fn xgetbv0() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: NodeOS turns on OSXSAVE wherever XSAVE exists, and this is
    // only called when CPUID says it does.
    unsafe { core::arch::asm!("xgetbv", in("ecx") 0u32, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    ((hi as u64) << 32) | lo as u64
}

/// Measure the TSC against the monotonic clock over about 50 ms.
fn measure_tsc() -> u64 {
    let start_ns = libnode::clock_ns();
    // SAFETY: rdtsc is unprivileged.
    let start = unsafe { _rdtsc() };
    crate::hv::sleep_until(start_ns + 50_000_000);
    let end_ns = libnode::clock_ns();
    // SAFETY: as above.
    let end = unsafe { _rdtsc() };
    ((end - start) as u128 * 1_000_000_000 / (end_ns - start_ns).max(1) as u128) as u64
}

impl CpuModel {
    pub fn new() -> Self {
        let leaf1 = __cpuid_count(1, 0);
        let xcr0 = if leaf1.ecx & (1 << 27) != 0 { xgetbv0() } else { 3 };
        let max_leaf = __cpuid_count(0, 0).eax;
        // Round to a kHz: what Linux would compute from it anyway.
        let tsc_hz = measure_tsc() / 1000 * 1000;
        Self { tsc_hz, xcr0, max_leaf }
    }

    /// Answer a `cpuid` exit: leaf in `rax`, subleaf in `rcx`. `osxsave` is
    /// the guest's CR4.OSXSAVE.
    pub fn cpuid(&self, regs: &mut GuestRegs, osxsave: bool) {
        let leaf = regs.rax as u32;
        let subleaf = regs.rcx as u32;
        let max_leaf = self.max_leaf.max(0x15);
        let host = if (leaf <= self.max_leaf) || (0x8000_0000..=0x8000_0008).contains(&leaf) {
            __cpuid_count(leaf, subleaf)
        } else {
            core::arch::x86_64::CpuidResult { eax: 0, ebx: 0, ecx: 0, edx: 0 }
        };
        let (mut a, mut b, mut c, mut d) = (host.eax, host.ebx, host.ecx, host.edx);
        match leaf {
            0 => a = max_leaf,
            1 => {
                // APIC ID 0, one logical processor.
                b &= 0x0000_FFFF;
                b |= 1 << 16;
                // Off: MONITOR, VMX, SMX, EST, TM2, PDCM, PCID, DCA, x2APIC,
                // TSC deadline. On: hypervisor.
                c &= !((1 << 3) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 15) | (1 << 17) | (1 << 18) | (1 << 21) | (1 << 24));
                c &= !(1 << 27);
                if osxsave {
                    c |= 1 << 27;
                }
                c |= 1 << 31;
                // Off: APIC, DS, ACPI, HTT, TM, PBE.
                d &= !((1 << 9) | (1 << 21) | (1 << 22) | (1 << 28) | (1 << 29) | (1 << 31));
            }
            2 | 4 | 0x16 => {}
            7 if subleaf == 0 => {
                // Off: TSC_ADJUST, SGX, HLE, INVPCID, RTM, MPX, PT.
                b &= !((1 << 1) | (1 << 2) | (1 << 4) | (1 << 10) | (1 << 11) | (1 << 14) | (1 << 25));
                // Off: PKU, OSPKE, WAITPKG, LA57, SGX_LC.
                c &= !((1 << 3) | (1 << 4) | (1 << 5) | (1 << 16) | (1 << 30));
                // Keep: FSRM, MD_CLEAR, SERIALIZE.
                d &= (1 << 4) | (1 << 10) | (1 << 14);
            }
            0xD => match subleaf {
                0 => {
                    a &= self.xcr0 as u32;
                    d &= (self.xcr0 >> 32) as u32;
                    c = b;
                }
                1 => {
                    // XSAVEOPT, XSAVEC, XGETBV1; not XSAVES or XFD. EBX,
                    // the compacted size for XCR0 | XSS, is the host's:
                    // NodeOS sets no supervisor state.
                    a &= 0b111;
                    (c, d) = (0, 0);
                }
                n if n < 64 && self.xcr0 & (1 << n) != 0 => {}
                _ => (a, b, c, d) = (0, 0, 0, 0),
            },
            0x15 => {
                // The TSC as a 1:1 multiple of a "crystal" at its own rate.
                (a, b, c, d) = (1, 1, self.tsc_hz as u32, 0);
            }
            0x4000_0000 => {
                a = 0x4000_0001;
                b = u32::from_le_bytes(*b"Node");
                c = u32::from_le_bytes(*b"OSVM");
                d = u32::from_le_bytes(*b"    ");
            }
            0x8000_0000 => a = a.min(0x8000_0008),
            0x8000_0001 => {
                // LAHF, ABM, PREFETCHW only.
                c &= (1 << 0) | (1 << 5) | (1 << 8);
            }
            0x8000_0002 => {
                (a, b, c, d) = (
                    u32::from_le_bytes(*b"Node"),
                    u32::from_le_bytes(*b"OS V"),
                    u32::from_le_bytes(*b"irtu"),
                    u32::from_le_bytes(*b"al C"),
                );
            }
            0x8000_0003 => {
                (a, b, c, d) = (
                    u32::from_le_bytes(*b"ore "),
                    BRAND_PADDING,
                    BRAND_PADDING,
                    BRAND_PADDING,
                );
            }
            0x8000_0004 => {
                (a, b, c, d) = (BRAND_PADDING, BRAND_PADDING, BRAND_PADDING, BRAND_PADDING)
            }
            0x8000_0005..=0x8000_0006 | 0x8000_0008 => {}
            0x8000_0007 => {
                // Invariant TSC only.
                (a, b, c) = (0, 0, 0);
                d &= 1 << 8;
            }
            _ => (a, b, c, d) = (0, 0, 0, 0),
        }
        regs.rax = a as u64;
        regs.rbx = b as u64;
        regs.rcx = c as u64;
        regs.rdx = d as u64;
    }

    /// An MSR the kernel did not answer itself.
    pub fn rdmsr(&self, msr: u32) -> u64 {
        match msr {
            0x1A0 => 1,             // MISC_ENABLE: fast strings
            0x3A => 1,              // FEATURE_CONTROL: locked, VMX off
            _ => 0,
        }
    }
}
