//! Multiprocessor support: starting the application processors, and keeping
//! their TLBs honest.
//!
//! # Starting
//!
//! The ACPI MADT lists every processor's local APIC ID. For each one other
//! than the boot CPU, [`start_secondary_cpus`] copies a small trampoline to
//! physical page 8 (`0x8000`), fills in its data -- a page table, CR0/CR4
//! and EFER as the boot CPU has them, a stack, the Rust entry point -- and
//! sends INIT, SIPI, SIPI. The processor wakes in real mode at `0x8000`, goes
//! to protected mode, then to long mode on a page table that maps the
//! trampoline at its own address as well as the kernel's upper half, and
//! jumps to [`ap_main`]. The processors are started one at a time, because
//! they share the trampoline's data.
//!
//! # TLB shootdowns
//!
//! When a mapping is removed or narrowed, another CPU running a thread of the
//! same process may still have the old translation cached. [`shootdown`]
//! asks every other CPU to flush and *waits* until they have: a page freed
//! while another CPU can still reach it would be reused under its feet. The
//! kernel runs with interrupts disabled, so a CPU that is waiting for anything
//! -- a lock, another CPU's switch, a shootdown of its own -- also answers
//! flush requests while it waits ([`service_flush`]); two CPUs waiting on each
//! other's flush cannot deadlock.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{apic, cpu, percpu, segmentation, trap};
use crate::mm::paging::PageFlags;
use crate::mm::phys;

// ---------------------------------------------------------------------------
// TLB shootdowns
// ---------------------------------------------------------------------------

/// Held by the one CPU running a shootdown.
static SHOOTING: AtomicBool = AtomicBool::new(false);

/// Flush this CPU's TLB if another CPU asked it to. Cheap when nobody has.
pub fn service_flush() {
    if !percpu::is_ready() {
        return;
    }
    if percpu::current().flush_request.swap(false, Ordering::AcqRel) {
        // SAFETY: rewriting CR3 with its own value flushes non-global
        // translations and changes nothing else.
        unsafe { cpu::write_cr3(cpu::read_cr3()) };
    }
}

/// Make every other online CPU drop cached user translations, and wait until
/// they have. Call after changing page tables in a way that removes or
/// narrows access, with no locks held.
pub fn shootdown() {
    if crate::sched::online_cpus() < 2 || !percpu::is_ready() {
        return;
    }
    while SHOOTING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        service_flush();
        cpu::pause();
    }
    let me = percpu::current().cpu_id.load(Ordering::Relaxed) as usize;
    let others = |f: &mut dyn FnMut(&percpu::PerCpu)| {
        for cpu in 0..percpu::MAX_CPUS {
            if cpu == me || !crate::sched::cpu_online(cpu) {
                continue;
            }
            if let Some(block) = percpu::by_id(cpu) {
                f(block);
            }
        }
    };
    others(&mut |block| block.flush_request.store(true, Ordering::Release));
    // SAFETY: every online CPU has the shootdown vector installed.
    unsafe { apic::broadcast_tlb_shootdown() };
    others(&mut |block| {
        while block.flush_request.load(Ordering::Acquire) {
            cpu::pause();
        }
    });
    SHOOTING.store(false, Ordering::Release);
}

// ---------------------------------------------------------------------------
// The ACPI MADT
// ---------------------------------------------------------------------------

/// Local APIC IDs of the enabled processors the MADT lists.
fn processors(rsdp: *const u8) -> ([u32; percpu::MAX_CPUS], usize) {
    let mut ids = [0u32; percpu::MAX_CPUS];
    let mut count = 0;
    let virt = |phys: u64| phys::phys_to_virt(phys) as *const u8;
    // SAFETY: the loader's RSDP copy, then ACPI tables in the direct map,
    // read with unaligned loads as the specification lays them out.
    unsafe {
        if core::slice::from_raw_parts(rsdp, 8) != b"RSD PTR " {
            return (ids, 0);
        }
        let revision = *rsdp.add(15);
        let (root, entry_size) = if revision >= 2 {
            ((rsdp.add(24) as *const u64).read_unaligned(), 8)
        } else {
            ((rsdp.add(16) as *const u32).read_unaligned() as u64, 4)
        };
        let root = virt(root);
        let root_len = (root.add(4) as *const u32).read_unaligned() as usize;
        let mut entry = 36;
        while entry + entry_size <= root_len {
            let table = if entry_size == 8 {
                (root.add(entry) as *const u64).read_unaligned()
            } else {
                (root.add(entry) as *const u32).read_unaligned() as u64
            };
            entry += entry_size;
            let table = virt(table);
            if core::slice::from_raw_parts(table, 4) != b"APIC" {
                continue;
            }
            let len = (table.add(4) as *const u32).read_unaligned() as usize;
            let mut at = 44; // header, local APIC address, flags
            while at + 2 <= len {
                let (kind, size) = (*table.add(at), *table.add(at + 1) as usize);
                if size < 2 {
                    break;
                }
                // Type 0: processor local APIC; bit 0 of its flags: enabled.
                // Type 0 is a processor local APIC (8-bit id), type 9 a
                // processor local x2APIC (32-bit id). Firmware that hands
                // over in x2APIC mode may list some or all CPUs only as
                // type 9. Flag bit 0 is "enabled".
                let entry = match kind {
                    0 if size >= 8 => Some((
                        *table.add(at + 3) as u32,
                        (table.add(at + 4) as *const u32).read_unaligned(),
                    )),
                    9 if size >= 16 => Some((
                        (table.add(at + 4) as *const u32).read_unaligned(),
                        (table.add(at + 8) as *const u32).read_unaligned(),
                    )),
                    _ => None,
                };
                if let Some((id, flags)) = entry {
                    if flags & 1 != 0 && count < ids.len() && !ids[..count].contains(&id) {
                        ids[count] = id;
                        count += 1;
                    }
                }
                at += size;
            }
        }
    }
    (ids, count)
}

// ---------------------------------------------------------------------------
// The trampoline
// ---------------------------------------------------------------------------

const TRAMPOLINE: u64 = 0x8000;

core::arch::global_asm!(
    r#"
.section .rodata.ap_trampoline, "a"
.global ap_trampoline_start, ap_trampoline_end
.global ap_data_cr3, ap_data_cr4, ap_data_cr0, ap_data_stack, ap_data_entry, ap_data_cpu
ap_trampoline_start:
.code16
    cli
    cld
    xorw    %ax, %ax
    movw    %ax, %ds
    lgdtl   0x8000 + (ap_gdt_ptr - ap_trampoline_start)
    movl    %cr0, %eax
    orl     $1, %eax
    movl    %eax, %cr0
    ljmpl   $0x08, $(0x8000 + (ap_pm32 - ap_trampoline_start))
.code32
ap_pm32:
    movw    $0x10, %ax
    movw    %ax, %ds
    movw    %ax, %es
    movw    %ax, %ss
    movl    0x8000 + (ap_data_cr4 - ap_trampoline_start), %eax
    movl    %eax, %cr4
    movl    0x8000 + (ap_data_cr3 - ap_trampoline_start), %eax
    movl    %eax, %cr3
    movl    $0xC0000080, %ecx
    rdmsr
    orl     $((1 << 8) | (1 << 11)), %eax
    wrmsr
    movl    0x8000 + (ap_data_cr0 - ap_trampoline_start), %eax
    movl    %eax, %cr0
    ljmpl   $0x18, $(0x8000 + (ap_lm64 - ap_trampoline_start))
.code64
ap_lm64:
    xorl    %eax, %eax
    movw    %ax, %ss
    movq    0x8000 + (ap_data_stack - ap_trampoline_start), %rsp
    movl    0x8000 + (ap_data_cpu - ap_trampoline_start), %edi
    movq    0x8000 + (ap_data_entry - ap_trampoline_start), %rax
    /* `call`, not `jmp`: the System V ABI wants rsp 8 off 16-byte
       alignment at a function's first instruction, as after a call. */
    callq   *%rax
    ud2
.balign 8
ap_gdt:
    .quad 0
    .quad 0x00CF9A000000FFFF
    .quad 0x00CF92000000FFFF
    .quad 0x00AF9A000000FFFF
ap_gdt_end:
ap_gdt_ptr:
    .word ap_gdt_end - ap_gdt - 1
    .long 0x8000 + (ap_gdt - ap_trampoline_start)
.balign 8
ap_data_cr3:   .quad 0
ap_data_cr4:   .quad 0
ap_data_cr0:   .quad 0
ap_data_stack: .quad 0
ap_data_entry: .quad 0
ap_data_cpu:   .quad 0
ap_trampoline_end:
.text
"#,
    options(att_syntax)
);

extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
    static ap_data_cr3: u8;
    static ap_data_cr4: u8;
    static ap_data_cr0: u8;
    static ap_data_stack: u8;
    static ap_data_entry: u8;
    static ap_data_cpu: u8;
}

/// Where a trampoline symbol lands in the copy at `TRAMPOLINE`, through the
/// direct map.
fn slot(symbol: &u8) -> *mut u64 {
    // SAFETY: both are symbols of the trampoline's section.
    let offset = symbol as *const u8 as u64 - unsafe { &ap_trampoline_start as *const u8 as u64 };
    phys::phys_to_virt(TRAMPOLINE + offset) as *mut u64
}

const AP_STACK_SIZE: usize = 64 * 1024;

#[repr(C, align(16))]
struct Stack([u8; AP_STACK_SIZE]);

/// Each AP's first stack, which becomes its idle thread's.
static mut AP_STACKS: [Stack; percpu::MAX_CPUS] = [const { Stack([0; AP_STACK_SIZE]) }; percpu::MAX_CPUS];

/// Set by an AP once it runs the scheduler.
static STARTED: AtomicU32 = AtomicU32::new(0);
/// Local APIC IDs, by CPU index, for `ap_main`.
static APIC_IDS: [AtomicU32; percpu::MAX_CPUS] = [const { AtomicU32::new(0) }; percpu::MAX_CPUS];

/// Start every processor the MADT lists. Returns how many CPUs run.
///
/// # Safety
/// Once, on the boot CPU, after the scheduler, the syscall MSRs and the
/// boot CPU's local APIC are up; with interrupts enabled or not.
pub unsafe fn start_secondary_cpus(rsdp: Option<*const u8>, enabled: bool) -> usize {
    if !enabled {
        crate::info!("smp: disabled on the command line (nodeos.nosmp); one CPU");
        return 1;
    }
    let Some(rsdp) = rsdp else {
        crate::info!("smp: no ACPI tables; one CPU");
        return 1;
    };
    let (ids, count) = processors(rsdp);
    let me = apic::id();

    // The trampoline's page table: the kernel's upper half, plus the
    // trampoline page at its own address (identity), which long mode needs
    // while it is still executing there. Kept for good: the APs' idle threads
    // run in it.
    let space = match crate::mm::space::AddressSpace::new_user() {
        Ok(space) => space,
        Err(_) => return 1,
    };
    let mapper = space.mapper();
    // SAFETY: the page is reserved low memory that nothing else maps here.
    if unsafe { mapper.map(TRAMPOLINE, TRAMPOLINE, PageFlags::PRESENT.or(PageFlags::WRITABLE), true) }.is_err() {
        return 1;
    }
    let cr3 = space.cr3();
    core::mem::forget(space);
    if cr3 >= 1 << 32 {
        crate::warn!("smp: trampoline page table above 4 GiB; one CPU");
        return 1;
    }

    // SAFETY: the trampoline section is linked into the kernel image; the
    // destination is reserved low memory in the direct map.
    unsafe {
        let start = &ap_trampoline_start as *const u8;
        let len = &ap_trampoline_end as *const u8 as usize - start as usize;
        core::ptr::copy_nonoverlapping(start, phys::phys_to_virt(TRAMPOLINE) as *mut u8, len);
        slot(&ap_data_cr3).write_volatile(cr3);
        slot(&ap_data_cr4).write_volatile(cpu::read_cr4());
        slot(&ap_data_cr0).write_volatile(cpu::read_cr0());
        slot(&ap_data_entry).write_volatile(ap_main as *const () as u64);
    }

    let mut cpus = 1;
    for &apic_id in &ids[..count] {
        if apic_id == me {
            continue;
        }
        if cpus >= percpu::MAX_CPUS {
            break;
        }
        let index = cpus;
        APIC_IDS[index].store(apic_id, Ordering::Release);
        // SAFETY: each index's stack is used by exactly one AP; the data slots
        // are rewritten only after the previous AP has signalled.
        unsafe {
            let stack = core::ptr::addr_of_mut!(AP_STACKS[index]) as u64 + AP_STACK_SIZE as u64;
            slot(&ap_data_stack).write_volatile(stack & !15);
            slot(&ap_data_cpu).write_volatile(index as u64);
        }
        let before = STARTED.load(Ordering::Acquire);
        // SAFETY: the trampoline is in place at page 8.
        unsafe { apic::start_processor(apic_id, (TRAMPOLINE >> 12) as u8) };
        let deadline = crate::time::now_ns() + 1_000_000_000;
        while STARTED.load(Ordering::Acquire) == before && crate::time::now_ns() < deadline {
            cpu::pause();
        }
        if STARTED.load(Ordering::Acquire) == before {
            crate::warn!("smp: CPU with APIC id {apic_id} did not start");
            continue;
        }
        cpus += 1;
    }
    crate::info!("smp: {} CPU(s) running", cpus);
    cpus
}

/// An application processor's first Rust code, on its own stack, in the
/// trampoline's page table, with interrupts disabled.
extern "C" fn ap_main(index: u64) -> ! {
    let index = index as usize;
    // SAFETY: each step is the AP's share of what the boot CPU did in
    // `init_boot_cpu` and `kmain`, once, with interrupts disabled.
    unsafe {
        segmentation::init(index);
        percpu::init(index as u32, APIC_IDS[index].load(Ordering::Acquire));
        trap::load_idt();
        segmentation::init_syscall(crate::syscall::entry::entry_address());
        cpu::enable_xsave_secondary();
        cpu::init_pat();
        apic::init_secondary(super::interrupt::TICK_HZ);
        crate::sched::init_secondary_cpu();
    }
    STARTED.fetch_add(1, Ordering::AcqRel);
    crate::sched::idle_loop()
}
