//! Shared value types.

/// A process-local capability name.
///
/// Zero is always invalid, so a zeroed structure never accidentally names an
/// object.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(transparent)]
pub struct HandleValue(pub u32);

impl HandleValue {
    /// The invalid handle.
    pub const INVALID: Self = Self(0);

    /// Whether this handle is the invalid one.
    pub const fn is_invalid(self) -> bool {
        self.0 == 0
    }
}

/// Per-handle rights. See the kernel's `obj::rights` for the authoritative
/// discussion; these constants are the wire values.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(transparent)]
pub struct Rights(pub u32);

impl Rights {
    /// No authority.
    pub const NONE: Self = Self(0);
    /// May be duplicated.
    pub const DUPLICATE: Self = Self(1 << 0);
    /// May be sent over a channel.
    pub const TRANSFER: Self = Self(1 << 1);
    /// May be read.
    pub const READ: Self = Self(1 << 2);
    /// May be written.
    pub const WRITE: Self = Self(1 << 3);
    /// May be mapped executable.
    pub const EXECUTE: Self = Self(1 << 4);
    /// May be mapped.
    pub const MAP: Self = Self(1 << 5);
    /// May read properties.
    pub const GET_PROPERTY: Self = Self(1 << 6);
    /// May set properties.
    pub const SET_PROPERTY: Self = Self(1 << 7);
    /// May raise user signals.
    pub const SIGNAL: Self = Self(1 << 8);
    /// May be waited on.
    pub const WAIT: Self = Self(1 << 9);
    /// May be destroyed.
    pub const DESTROY: Self = Self(1 << 10);
    /// May manage a process.
    pub const MANAGE_PROCESS: Self = Self(1 << 11);
    /// May manage a thread.
    pub const MANAGE_THREAD: Self = Self(1 << 12);
    /// May perform device I/O.
    pub const DEVICE_IO: Self = Self(1 << 13);
    /// May bind an interrupt.
    pub const IRQ_BIND: Self = Self(1 << 14);
    /// May resize.
    pub const RESIZE: Self = Self(1 << 15);
    /// May derive child objects.
    pub const DERIVE: Self = Self(1 << 16);
    /// May revoke derived grants.
    pub const REVOKE: Self = Self(1 << 17);

    /// Everything a freshly created object's handle carries.
    pub const DEFAULT: Self = Self(0x3FFFF);

    /// Union.
    pub const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Observable object state bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(transparent)]
pub struct Signals(pub u32);

impl Signals {
    /// No signals.
    pub const NONE: Self = Self(0);
    /// A channel has a message queued.
    pub const READABLE: Self = Self(1 << 0);
    /// A channel has queue space.
    pub const WRITABLE: Self = Self(1 << 1);
    /// The far end of a channel is gone.
    pub const PEER_CLOSED: Self = Self(1 << 2);
    /// A process exited.
    pub const PROCESS_TERMINATED: Self = Self(1 << 3);
    /// A thread exited.
    pub const THREAD_TERMINATED: Self = Self(1 << 4);
    /// A timer fired.
    pub const TIMER_EXPIRED: Self = Self(1 << 5);
    /// An interrupt is pending.
    pub const IRQ_PENDING: Self = Self(1 << 6);
    /// A memory object was resized.
    pub const VMO_RESIZED: Self = Self(1 << 7);
    /// A thread faulted and is waiting for a supervisor.
    pub const EXCEPTION: Self = Self(1 << 8);
    /// The object was destroyed.
    pub const DESTROYED: Self = Self(1 << 9);

    /// Union.
    pub const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Whether every bit of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// One entry in a [`crate::Syscall::Wait`] array.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WaitItem {
    /// Object to watch.
    pub handle: HandleValue,
    /// Signals of interest.
    pub wanted: u32,
    /// Filled in by the kernel with the signals that were actually asserted.
    pub observed: u32,
    /// Padding to keep the structure 16 bytes.
    pub _reserved: u32,
}

/// Scheduling class, as passed to `thread_create`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum SchedClass {
    /// Deadline driven.
    RealTime = 0,
    /// Low latency, fixed priority.
    Interactive = 1,
    /// Weighted fair share.
    Normal = 2,
    /// Idle-time only.
    Background = 3,
}

/// Scheduling parameters, as passed to `thread_create`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ThreadParams {
    /// Scheduling class discriminant.
    pub class: u32,
    /// Priority within the class, 0..=31.
    pub priority: u32,
    /// Period in nanoseconds, for the real-time class.
    pub period_ns: u64,
    /// CPU budget per period in nanoseconds, for the real-time class.
    pub budget_ns: u64,
    /// CPU affinity mask; zero means any CPU.
    pub affinity: u64,
}

/// Result written by `process_load`: the entry point and initial stack for the
/// loaded image, both in the child process's address space.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadedImageInfo {
    /// Absolute entry address.
    pub entry: u64,
    /// Initial stack pointer.
    pub stack: u64,
}

impl Default for ThreadParams {
    fn default() -> Self {
        Self { class: SchedClass::Normal as u32, priority: 16, period_ns: 0, budget_ns: 0, affinity: 0 }
    }
}

/// Mapping permissions, as passed to `memory_map`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(transparent)]
pub struct MapFlags(pub u32);

impl MapFlags {
    /// Readable.
    pub const READ: Self = Self(1 << 0);
    /// Writable.
    pub const WRITE: Self = Self(1 << 1);
    /// Executable.
    pub const EXECUTE: Self = Self(1 << 2);
    /// Writes create a private copy.
    pub const COW: Self = Self(1 << 3);
    /// Writes are visible to other mappings of the object.
    pub const SHARED: Self = Self(1 << 4);
    /// Commit and map eagerly.
    pub const POPULATE: Self = Self(1 << 5);
    /// Uncached device memory.
    pub const DEVICE: Self = Self(1 << 6);
    /// Write-combining, for a framebuffer: writes are buffered and burst to
    /// the device, reads are uncached. Implies [`Self::DEVICE`]'s purpose
    /// without its cost, which on a graphics card behind PCIe is the
    /// difference between a usable desktop and a slideshow.
    pub const WRITE_COMBINE: Self = Self(1 << 7);

    /// Union.
    pub const fn or(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Which layout window a mapping should be placed in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum MapWindow {
    /// Program image.
    Program = 0,
    /// Process heap.
    Heap = 1,
    /// Thread stacks.
    Stack = 2,
    /// Shared-memory grants.
    Shared = 3,
    /// IPC-transferred mappings.
    Ipc = 4,
    /// Memory-mapped files.
    MappedFile = 5,
    /// Device MMIO.
    Device = 6,
    /// Runtime and TLS.
    Runtime = 7,
}

/// Capability classes an NXF image can declare.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum CapClass {
    /// Read filesystem objects.
    FileRead = 1,
    /// Write filesystem objects.
    FileWrite = 2,
    /// Create filesystem objects.
    FileCreate = 3,
    /// Use the network.
    Network = 4,
    /// Bind privileged ports.
    NetworkBind = 5,
    /// Use the GPU.
    Gpu = 6,
    /// Use audio.
    Audio = 7,
    /// Allocate beyond the declared working set.
    Memory = 8,
    /// Create processes.
    Process = 9,
    /// Create channels.
    Channel = 10,
    /// Claim a device.
    Device = 11,
    /// Read the high-resolution clock.
    Clock = 12,
    /// Debug other processes.
    Debug = 13,
    /// Load further executables.
    Load = 14,
    /// Receive input.
    Input = 15,
    /// Present to a display.
    Display = 16,
    /// Run guests under hardware virtualization.
    Virtualize = 17,
}

/// Information returned by `capability_query`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HandleInfo {
    /// Kernel object identifier.
    pub koid: u64,
    /// Object type discriminant.
    pub object_type: u32,
    /// Rights this handle carries.
    pub rights: u32,
    /// Currently asserted signals.
    pub signals: u32,
    /// Depth of the grant chain behind this handle.
    pub grant_depth: u32,
    /// Size in bytes, for objects that have one (a memory object); `0`
    /// otherwise. Without this a process handed a memory object it did not
    /// create -- the usual case, since capabilities arrive by message -- has
    /// no way to learn how much of it to map.
    pub size: u64,
    /// For a process that has terminated, the code it exited with; `0`
    /// otherwise. A parent holding the handle is the one party entitled to
    /// ask, and waiting for `PROCESS_TERMINATED` then querying is how it does.
    pub exit_code: i64,
}

/// Device kinds reported by `device_info`.
pub mod device_kind {
    /// A framebuffer MMIO device.
    pub const FRAMEBUFFER: u32 = 1;
    /// The PS/2 keyboard.
    pub const PS2_KEYBOARD: u32 = 2;
    /// An Intel AC'97 audio controller, as two port windows: the mixer
    /// (window 0) and the bus-master engine (window 1).
    pub const AC97: u32 = 3;
    /// A virtio block device on its legacy port-I/O interface (window 0).
    pub const VIRTIO_BLK: u32 = 4;
    /// The PS/2 mouse, on the 8042's auxiliary port.
    pub const PS2_MOUSE: u32 = 5;
    /// An Intel 82540EM-compatible Ethernet controller.
    pub const E1000: u32 = 6;
    /// A disk image in RAM, loaded by the boot loader; map it with
    /// `device_get_vmo`, `mmio_len` bytes long.
    pub const RAM_DISK: u32 = 7;
    /// A USB xHCI host controller; its registers are the MMIO window,
    /// `mmio_len` bytes long.
    pub const XHCI: u32 = 8;
}

/// Information returned by `device_info`. Fields not meaningful for a given
/// [`device_kind`] are zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceInfo {
    /// See [`device_kind`].
    pub kind: u32,
    /// Framebuffer width, in pixels.
    pub width: u32,
    /// Framebuffer height, in pixels.
    pub height: u32,
    /// Framebuffer bytes per scanline.
    pub pitch: u32,
    /// Framebuffer bits per pixel.
    pub bpp: u32,
    /// PCI vendor identifier, for a PCI-backed device.
    pub vendor: u32,
    /// PCI device identifier, for a PCI-backed device.
    pub device: u32,
    /// Base port of each window the device decodes; `0` where there is none.
    ///
    /// A driver never uses these to issue a port instruction -- it cannot, it
    /// is in ring 3 -- but knowing the window is non-empty is how it tells a
    /// device it can drive from one it cannot.
    pub port_base: [u32; 2],
    /// Length in ports of each window; `0` where there is none.
    pub port_len: [u32; 2],
    /// Interrupt line the firmware routed the device to, or `0`.
    pub irq: u32,
    /// 1 when the device answered at bring-up, 0 when it did not.
    ///
    /// Only a device the kernel probes can be absent while its capability
    /// still exists: the PS/2 mouse is a capability whether or not a mouse is
    /// plugged into the machine, and a driver that skipped this check would
    /// wait forever on a byte stream nothing will ever fill.
    pub present: u32,
    /// Padding.
    pub _reserved: u32,
    /// Length in bytes of the memory `device_get_vmo` maps: the MMIO BAR of a
    /// PCI device, or the image of a RAM disk. Zero when there is none.
    pub mmio_len: u64,
}

/// Result of `device_dma_alloc`: a memory object plus the physical address the
/// device must be pointed at.
///
/// The physical address is the entire reason this syscall exists. It is
/// meaningless to a process -- it cannot be dereferenced, and the object still
/// has to be mapped to be touched -- and it is exactly what goes into a
/// descriptor ring, because the device has no page tables to consult.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DmaInfo {
    /// Handle to the memory object.
    pub handle: u32,
    /// Padding.
    pub _reserved: u32,
    /// Physical base address of the buffer.
    pub phys: u64,
    /// Length in bytes, rounded up to the allocator's block size.
    pub len: u64,
}

/// [`UpcallFrame::kind`]: interrupt bits raised by `thread_interrupt` or
/// `process_interrupt`, in [`UpcallFrame::bits`].
pub const UPCALL_INTERRUPT: u64 = 0;
/// [`UpcallFrame::kind`]: the thread faulted; see [`UpcallFrame::vector`].
pub const UPCALL_FAULT: u64 = 1;
/// [`UpcallFrame::kind`]: the thread executed `syscall` outside its
/// process's native range. `rax` and the argument registers are as the
/// instruction left them; the runtime answers in `rax` and resumes with
/// `upcall_return`.
pub const UPCALL_SYSCALL: u64 = 2;

/// What the kernel writes on a thread's stack when it diverts the thread to
/// its process's upcall entry: why, and every general-purpose register of the
/// context it interrupted. The entry is called with a pointer to this in
/// `rdi`; `upcall_return` with that pointer resumes the context, with any
/// changes the runtime made to it (a handler that skips a faulting
/// instruction moves `rip`). x87/SSE state is not included: the runtime saves
/// it itself if the code it runs may use it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)] // the registers are named for themselves
pub struct UpcallFrame {
    /// [`UPCALL_INTERRUPT`] or [`UPCALL_FAULT`].
    pub kind: u64,
    /// The interrupt bits delivered (all that were pending).
    pub bits: u64,
    /// For a fault: the CPU exception vector (14 page fault, 13 general
    /// protection, 0 divide error, 6 invalid opcode, ...).
    pub vector: u64,
    /// For a fault: the exception's error code.
    pub error_code: u64,
    /// For a page fault: the faulting address.
    pub address: u64,
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
    pub rsp: u64,
    /// Keeps the frame a multiple of 16 bytes.
    pub _reserved: u64,
}

// ---------------------------------------------------------------------------
// Hardware virtualization
// ---------------------------------------------------------------------------

/// A guest's general-purpose registers, instruction pointer and flags: what
/// travels in a [`VcpuRun`] on every entry and exit.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct GuestRegs {
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

impl GuestRegs {
    /// A register by its x86 encoding (0 = rax, 1 = rcx, ... 15 = r15).
    pub fn gpr(&self, index: usize) -> u64 {
        match index & 15 {
            0 => self.rax,
            1 => self.rcx,
            2 => self.rdx,
            3 => self.rbx,
            4 => self.rsp,
            5 => self.rbp,
            6 => self.rsi,
            7 => self.rdi,
            8 => self.r8,
            9 => self.r9,
            10 => self.r10,
            11 => self.r11,
            12 => self.r12,
            13 => self.r13,
            14 => self.r14,
            _ => self.r15,
        }
    }

    /// Set a register by its x86 encoding.
    pub fn set_gpr(&mut self, index: usize, value: u64) {
        let slot = match index & 15 {
            0 => &mut self.rax,
            1 => &mut self.rcx,
            2 => &mut self.rdx,
            3 => &mut self.rbx,
            4 => &mut self.rsp,
            5 => &mut self.rbp,
            6 => &mut self.rsi,
            7 => &mut self.rdi,
            8 => &mut self.r8,
            9 => &mut self.r9,
            10 => &mut self.r10,
            11 => &mut self.r11,
            12 => &mut self.r12,
            13 => &mut self.r13,
            14 => &mut self.r14,
            _ => &mut self.r15,
        };
        *slot = value;
    }
}

/// One segment register of a guest, in the VMX access-rights format
/// (type 3:0, S 4, DPL 6:5, P 7, AVL 12, L 13, D/B 14, G 15, unusable 16).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct GuestSegment {
    pub base: u64,
    pub limit: u32,
    pub access: u32,
    pub selector: u16,
    pub _pad: [u16; 3],
}

/// A guest's segment, descriptor-table and control state: everything but
/// the registers in [`GuestRegs`]. Control registers are the values the
/// guest sees; the hypervisor forces the bits the hardware insists on.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct VcpuState {
    pub cs: GuestSegment,
    pub ds: GuestSegment,
    pub es: GuestSegment,
    pub fs: GuestSegment,
    pub gs: GuestSegment,
    pub ss: GuestSegment,
    pub tr: GuestSegment,
    pub ldtr: GuestSegment,
    pub gdt_base: u64,
    pub idt_base: u64,
    pub gdt_limit: u32,
    pub idt_limit: u32,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
}

/// Why `vcpu_run` returned.
pub mod vcpu_exit {
    /// The host needs the thread back (a reschedule, a signal); run again.
    pub const INTERRUPTED: u32 = 1;
    /// The deadline passed.
    pub const DEADLINE: u32 = 2;
    /// `in`/`out`: `port`, `size`, `write`, and `data` for a write. For a
    /// read, put the value in `rax` (its low `size` bytes).
    pub const IO: u32 = 3;
    /// A guest physical address no memory object backs: `gpa`, and
    /// `qualification` bit 1 set for a write.
    pub const MMIO: u32 = 4;
    /// `cpuid`, leaf in `rax` and subleaf in `rcx`; answer in rax..rdx.
    pub const CPUID: u32 = 5;
    /// `rdmsr` of `msr`; answer in `edx:eax`.
    pub const RDMSR: u32 = 6;
    /// `wrmsr` of `data` to `msr`.
    pub const WRMSR: u32 = 7;
    /// `hlt`: the guest waits for an interrupt.
    pub const HLT: u32 = 8;
    /// A triple fault: the guest is dead or resetting.
    pub const SHUTDOWN: u32 = 9;
    /// VM entry failed: `hw_reason` and `qualification` say why.
    pub const FAILED: u32 = 10;
    /// An exit the hypervisor does not interpret: `hw_reason`.
    pub const UNHANDLED: u32 = 11;
    /// `vmcall`: a hypercall, number in `rax`.
    pub const VMCALL: u32 = 12;
}

/// `inject` bit: the event is valid.
pub const VCPU_INJECT_VALID: u32 = 1 << 31;
/// `inject` bits 8..10: 0 an external interrupt, 3 a hardware exception.
pub const VCPU_INJECT_EXCEPTION: u32 = 3 << 8;
/// `inject` bit: the exception carries `inject_error`.
pub const VCPU_INJECT_ERROR_CODE: u32 = 1 << 11;

/// The in/out block of `vcpu_run`. Registers go in on every entry and come
/// back on every exit; to complete an exit the caller edits them (sets
/// `rax`, advances `rip` by `instruction_len`) and runs again.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
#[allow(missing_docs)]
pub struct VcpuRun {
    /// In: monotonic nanoseconds at which to return `DEADLINE`; 0 for none.
    pub deadline_ns: u64,
    /// In: an event to deliver as soon as the guest can take it
    /// (`VCPU_INJECT_*` | vector). Out: still set if it was not delivered.
    pub inject: u32,
    /// In: the error code for an exception that has one.
    pub inject_error: u32,
    /// In and out.
    pub regs: GuestRegs,
    /// Out: a `vcpu_exit` constant.
    pub exit: u32,
    /// Out: the exit's instruction length, where it has one.
    pub instruction_len: u32,
    /// Out: the hardware exit reason.
    pub hw_reason: u32,
    /// Out: the MSR, for `RDMSR`/`WRMSR`.
    pub msr: u32,
    /// Out: the port, for `IO`.
    pub port: u16,
    /// Out: the access size in bytes, for `IO`.
    pub size: u8,
    /// Out: 1 for a write (`out`), 0 for a read.
    pub write: u8,
    pub _pad: u32,
    /// Out: the value written, for `IO` and `WRMSR`.
    pub data: u64,
    /// Out: the guest physical address, for `MMIO`.
    pub gpa: u64,
    /// Out: the hardware exit qualification.
    pub qualification: u64,
}

/// Most CPUs a [`SystemHeader`] reports.
pub const SNAPSHOT_CPUS: usize = 64;

/// The start of a `system_snapshot` reply.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SystemHeader {
    /// Nanoseconds since boot when the snapshot was taken.
    pub uptime_ns: u64,
    /// CPUs running the scheduler.
    pub cpus: u32,
    /// Process records that follow.
    pub processes: u32,
    /// Live processes, including those that did not fit.
    pub total_processes: u32,
    /// Zero.
    pub _reserved: u32,
    /// Bytes of RAM the kernel manages.
    pub memory_total: u64,
    /// Bytes of RAM free.
    pub memory_free: u64,
    /// Per CPU, nanoseconds spent idle since boot.
    pub idle_ns: [u64; SNAPSHOT_CPUS],
}

impl Default for SystemHeader {
    fn default() -> Self {
        Self {
            uptime_ns: 0,
            cpus: 0,
            processes: 0,
            total_processes: 0,
            _reserved: 0,
            memory_total: 0,
            memory_free: 0,
            idle_ns: [0; SNAPSHOT_CPUS],
        }
    }
}

/// One process in a `system_snapshot` reply.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessRecord {
    /// Process id.
    pub pid: u64,
    /// 0 for none (started by the kernel, or the parent is gone).
    pub parent: u64,
    /// CPU time of all its threads, the exited ones included.
    pub cpu_ns: u64,
    /// Bytes of address space mapped.
    pub mapped_bytes: u64,
    /// Threads that have not exited.
    pub threads: u32,
    /// 0 building, 1 running, 2 terminated (but still referenced).
    pub state: u32,
    /// Name, NUL-padded.
    pub name: [u8; 32],
}

/// One `profile_control` sample: where a CPU was at a timer tick.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProfileSample {
    /// The interrupted instruction.
    pub rip: u64,
    /// The process whose thread was running (0: a kernel thread or idle).
    pub pid: u64,
    /// Which CPU.
    pub cpu: u32,
    /// 1 if the CPU was in user mode, 0 in the kernel.
    pub user: u32,
}
