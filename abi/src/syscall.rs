//! Syscall numbers.

/// The complete NodeOS syscall set.
///
/// Forty-seven entry points. Compare against roughly 350 on Linux: the
/// difference is not minimalism for its own sake, it is that every operation a
/// Unix kernel performs on behalf of a *policy* -- naming files, resolving
/// hostnames, deciding who may signal whom -- happens in a userspace service
/// here, and services are reached with `channel_call`, which is one syscall.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
pub enum Syscall {
    /// Reserved; always fails.
    Invalid = 0,

    // ---- Execution -------------------------------------------------------
    /// Create an empty process. Returns a process handle.
    ProcessCreate = 1,
    /// Start a created process's first thread.
    ProcessStart = 2,
    /// Load an NXF VMO into a created process.
    ProcessLoad = 31,
    /// Terminate the calling process. Does not return.
    ProcessExit = 3,
    /// Create a thread in a process. Returns a thread handle.
    ThreadCreate = 4,
    /// Terminate the calling thread. Does not return.
    ThreadExit = 5,
    /// Start a created thread.
    ThreadStart = 6,
    /// Yield the CPU.
    Yield = 7,

    // ---- Memory ----------------------------------------------------------
    /// Create a memory object. Returns a VMO handle.
    MemoryAllocate = 8,
    /// Map a memory object into an address space. Returns the base address.
    MemoryMap = 9,
    /// Remove a mapping.
    MemoryUnmap = 10,
    /// Change a mapping's permissions (narrowing only).
    MemoryProtect = 11,
    /// Read or write a memory object without mapping it.
    MemoryTransfer = 12,

    // ---- Communication ---------------------------------------------------
    /// Create a connected channel pair. Returns two handles.
    ChannelCreate = 13,
    /// Send a typed message, transferring any capabilities it carries.
    ChannelSend = 14,
    /// Receive a typed message.
    ChannelReceive = 15,
    /// Send a request and block for the matching reply.
    ChannelCall = 16,

    // ---- Authority -------------------------------------------------------
    /// Duplicate a handle with reduced rights.
    CapabilityDuplicate = 17,
    /// Revoke a grant and everything derived from it.
    CapabilityRevoke = 18,
    /// Close a handle.
    CapabilityClose = 19,
    /// Report a handle's type, rights and KOID.
    CapabilityQuery = 20,

    // ---- Observation -----------------------------------------------------
    /// Block until any of a set of objects asserts any of a set of signals.
    Wait = 21,
    /// Raise or lower user-defined signal bits on an object.
    ObjectSignal = 22,
    /// Read the monotonic clock, in nanoseconds since boot.
    Clock = 23,
    /// Write a diagnostic string to the kernel log.
    DebugLog = 24,

    // ---- Devices -----------------------------------------------------------
    /// Obtain a memory object over a device's MMIO range.
    DeviceGetVmo = 25,
    /// Read queued bytes from a device (e.g. keyboard scancodes).
    DeviceRead = 26,
    /// Report a device's kind-specific properties (e.g. framebuffer geometry).
    DeviceInfo = 27,
    /// Read a device register through one of its port windows.
    DevicePioRead = 28,
    /// Write a device register through one of its port windows.
    DevicePioWrite = 29,
    /// Allocate a physically contiguous buffer a device can be pointed at.
    DeviceDmaAlloc = 30,

    // ---- Threads, continued ------------------------------------------------
    /// Set a thread's `FS` base: the userspace thread pointer that a C
    /// runtime's TLS hangs off.
    ThreadSetFsBase = 32,

    // ---- Threads and memory, for a C runtime --------------------------------
    /// Block while the `u32` at an address still holds an expected value.
    FutexWait = 33,
    /// Wake threads blocked in `futex_wait` on an address.
    FutexWake = 34,
    /// Remove the mappings of a page range, splitting regions at its edges.
    MemoryUnmapRange = 35,
    /// Change the permissions of a page range, up to what the handle that
    /// created each mapping allowed.
    MemoryProtectRange = 36,
    /// Terminate another process.
    ProcessKill = 37,
    /// Read the wall clock, in nanoseconds since the Unix epoch.
    ClockRealtime = 38,
    /// Fill a buffer with random bytes.
    Entropy = 39,

    // ---- Interrupts: asynchronous upcalls into userspace -------------------
    /// Set the calling process's upcall entry point (0 removes it).
    UpcallRegister = 40,
    /// Resume the context an upcall interrupted, from its [`UpcallFrame`].
    ///
    /// [`UpcallFrame`]: crate::types::UpcallFrame
    UpcallReturn = 41,
    /// Raise interrupt bits on a thread.
    ThreadInterrupt = 42,
    /// Raise interrupt bits on a process (one of its threads).
    ProcessInterrupt = 43,
    /// Set the calling thread's alternate stack for upcalls.
    ThreadSetAltStack = 44,

    // ---- Foreign binaries ----------------------------------------------------
    /// Make every `syscall` instruction outside a range of the calling
    /// process's code an upcall ([`crate::types::UPCALL_SYSCALL`]) instead
    /// of a NodeOS syscall: how a Linux binary's own `syscall` instructions
    /// reach liblx.
    ProcessSetNativeRange = 45,
    /// Read the calling thread's `FS` base.
    ThreadGetFsBase = 46,
    /// How many CPUs run the scheduler.
    CpuCount = 47,
    /// The permissions of the mapping covering an address, as `MapFlags`
    /// bits, or `NotFound` if nothing is mapped there (Linux's `mincore`).
    MemoryQuery = 48,
    /// Machine memory, in bytes: `which` 0 is all usable RAM, 1 what is
    /// free (Linux's `sysinfo` and `/proc/meminfo`).
    MemoryStats = 49,
    /// `memory_discard(space, address, len)`: the pages of a private range
    /// are thrown away and read back as zeros (Linux `MADV_DONTNEED`).
    MemoryDiscard = 50,
    /// `process_clone_into(child) -> status`: make a fresh child (created,
    /// not yet started, empty) a copy of the caller: its private memory
    /// copied, its shared and device memory shared, its handles duplicated
    /// at the same values, its upcall entry and native range the same. The
    /// caller then starts a thread in it. This is what a userspace `fork`
    /// is built on; it grants nothing the caller does not already hold.
    ProcessCloneInto = 51,

    // ---- Hardware virtualization ---------------------------------------------
    /// `guest_create() -> handle`: an empty guest physical address space.
    /// Needs the `VIRTUALIZE` capability class.
    GuestCreate = 52,
    /// `guest_map(guest, vmo, vmo_offset, gpa, len) -> status`: back a range
    /// of guest physical memory with a memory object the caller holds with
    /// read and write rights.
    GuestMap = 53,
    /// `vcpu_create(guest) -> handle`: a virtual CPU in a guest.
    VcpuCreate = 54,
    /// `vcpu_run(vcpu, run_ptr) -> status`: enter the guest until something
    /// needs the caller, described in the [`crate::types::VcpuRun`] at
    /// `run_ptr`.
    VcpuRun = 55,
    /// `vcpu_get_state(vcpu, state_ptr)`: read the segment and control state.
    VcpuGetState = 56,
    /// `vcpu_set_state(vcpu, state_ptr)`: replace it.
    VcpuSetState = 57,
    /// `device_write(device, ptr, len)`: queue input bytes on a keyboard or
    /// mouse device, as a userspace driver (USB HID) that translates its
    /// reports into the PS/2 streams the display broker reads. Needs `WRITE`.
    DeviceWrite = 58,
    /// `system_snapshot(buf, len) -> bytes`: a [`SystemHeader`] followed by
    /// one [`ProcessRecord`] per live process, as many as fit. Needs the
    /// `DEBUG` class: a list of everything running is authority over
    /// nothing, but it is knowledge a confined program should not have.
    ///
    /// [`SystemHeader`]: crate::types::SystemHeader
    /// [`ProcessRecord`]: crate::types::ProcessRecord
    SystemSnapshot = 59,
    /// `profile_control(op, arg, buf, len)`: the sampling profiler. `op` 0
    /// starts it (forgetting earlier samples) for process `arg`, or every
    /// process when `arg` is 0; 1 stops it; 2 copies samples from index
    /// `arg` into `buf` as [`ProfileSample`]s and returns how many; 3
    /// returns the number taken, with the number dropped in the upper 32
    /// bits. Needs the `DEBUG` class.
    ///
    /// [`ProfileSample`]: crate::types::ProfileSample
    ProfileControl = 60,
    /// `process_kill_pid(pid, code)`: terminate the process with that id.
    /// Needs the `DEBUG` class: it reaches any process, with no handle to
    /// it, which is what testing a service's restart needs and nothing else
    /// should. The kernel's own and the caller's are refused.
    ProcessKillPid = 61,
}

impl Syscall {
    /// Highest implemented syscall number.
    pub const MAX: u64 = Self::ProcessKillPid as u64;

    /// Decode a raw syscall number.
    pub const fn from_u64(value: u64) -> Option<Self> {
        if value == 0 || value > Self::MAX {
            return None;
        }
        // SAFETY-free: the range check above guarantees a valid discriminant,
        // and the enum is `repr(u64)` with contiguous values 1..=MAX.
        Some(match value {
            1 => Self::ProcessCreate,
            2 => Self::ProcessStart,
            31 => Self::ProcessLoad,
            3 => Self::ProcessExit,
            4 => Self::ThreadCreate,
            5 => Self::ThreadExit,
            6 => Self::ThreadStart,
            7 => Self::Yield,
            8 => Self::MemoryAllocate,
            9 => Self::MemoryMap,
            10 => Self::MemoryUnmap,
            11 => Self::MemoryProtect,
            12 => Self::MemoryTransfer,
            13 => Self::ChannelCreate,
            14 => Self::ChannelSend,
            15 => Self::ChannelReceive,
            16 => Self::ChannelCall,
            17 => Self::CapabilityDuplicate,
            18 => Self::CapabilityRevoke,
            19 => Self::CapabilityClose,
            20 => Self::CapabilityQuery,
            21 => Self::Wait,
            22 => Self::ObjectSignal,
            23 => Self::Clock,
            24 => Self::DebugLog,
            25 => Self::DeviceGetVmo,
            26 => Self::DeviceRead,
            27 => Self::DeviceInfo,
            28 => Self::DevicePioRead,
            29 => Self::DevicePioWrite,
            30 => Self::DeviceDmaAlloc,
            32 => Self::ThreadSetFsBase,
            33 => Self::FutexWait,
            34 => Self::FutexWake,
            35 => Self::MemoryUnmapRange,
            36 => Self::MemoryProtectRange,
            37 => Self::ProcessKill,
            38 => Self::ClockRealtime,
            39 => Self::Entropy,
            40 => Self::UpcallRegister,
            41 => Self::UpcallReturn,
            42 => Self::ThreadInterrupt,
            43 => Self::ProcessInterrupt,
            44 => Self::ThreadSetAltStack,
            45 => Self::ProcessSetNativeRange,
            46 => Self::ThreadGetFsBase,
            47 => Self::CpuCount,
            48 => Self::MemoryQuery,
            49 => Self::MemoryStats,
            50 => Self::MemoryDiscard,
            51 => Self::ProcessCloneInto,
            52 => Self::GuestCreate,
            53 => Self::GuestMap,
            54 => Self::VcpuCreate,
            55 => Self::VcpuRun,
            56 => Self::VcpuGetState,
            57 => Self::VcpuSetState,
            58 => Self::DeviceWrite,
            59 => Self::SystemSnapshot,
            60 => Self::ProfileControl,
            _ => Self::ProcessKillPid,
        })
    }

    /// Name, for tracing.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::ProcessCreate => "process_create",
            Self::ProcessStart => "process_start",
            Self::ProcessLoad => "process_load",
            Self::ProcessExit => "process_exit",
            Self::ThreadCreate => "thread_create",
            Self::ThreadExit => "thread_exit",
            Self::ThreadStart => "thread_start",
            Self::Yield => "yield",
            Self::MemoryAllocate => "memory_allocate",
            Self::MemoryMap => "memory_map",
            Self::MemoryUnmap => "memory_unmap",
            Self::MemoryProtect => "memory_protect",
            Self::MemoryTransfer => "memory_transfer",
            Self::ChannelCreate => "channel_create",
            Self::ChannelSend => "channel_send",
            Self::ChannelReceive => "channel_receive",
            Self::ChannelCall => "channel_call",
            Self::CapabilityDuplicate => "capability_duplicate",
            Self::CapabilityRevoke => "capability_revoke",
            Self::CapabilityClose => "capability_close",
            Self::CapabilityQuery => "capability_query",
            Self::Wait => "wait",
            Self::ObjectSignal => "object_signal",
            Self::Clock => "clock",
            Self::DebugLog => "debug_log",
            Self::DeviceGetVmo => "device_get_vmo",
            Self::DeviceRead => "device_read",
            Self::DeviceInfo => "device_info",
            Self::DevicePioRead => "device_pio_read",
            Self::DevicePioWrite => "device_pio_write",
            Self::DeviceDmaAlloc => "device_dma_alloc",
            Self::DeviceWrite => "device_write",
            Self::SystemSnapshot => "system_snapshot",
            Self::ProfileControl => "profile_control",
            Self::ProcessKillPid => "process_kill_pid",
            Self::ThreadSetFsBase => "thread_set_fs_base",
            Self::FutexWait => "futex_wait",
            Self::FutexWake => "futex_wake",
            Self::MemoryUnmapRange => "memory_unmap_range",
            Self::MemoryProtectRange => "memory_protect_range",
            Self::ProcessKill => "process_kill",
            Self::ClockRealtime => "clock_realtime",
            Self::Entropy => "entropy",
            Self::UpcallRegister => "upcall_register",
            Self::UpcallReturn => "upcall_return",
            Self::ThreadInterrupt => "thread_interrupt",
            Self::ProcessInterrupt => "process_interrupt",
            Self::ThreadSetAltStack => "thread_set_altstack",
            Self::ProcessSetNativeRange => "process_set_native_range",
            Self::ThreadGetFsBase => "thread_get_fs_base",
            Self::CpuCount => "cpu_count",
            Self::MemoryQuery => "memory_query",
            Self::MemoryStats => "memory_stats",
            Self::MemoryDiscard => "memory_discard",
            Self::ProcessCloneInto => "process_clone_into",
            Self::GuestCreate => "guest_create",
            Self::GuestMap => "guest_map",
            Self::VcpuCreate => "vcpu_create",
            Self::VcpuRun => "vcpu_run",
            Self::VcpuGetState => "vcpu_get_state",
            Self::VcpuSetState => "vcpu_set_state",
        }
    }
}

/// Pseudo-vector recorded in the trap frame for a `SYSCALL` entry, so that one
/// frame layout serves both interrupts and syscalls.
pub const SYSCALL_VECTOR: u64 = 0x100;
