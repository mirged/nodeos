//! The hypervisor syscalls, wrapped.

use libnode::abi::types::{VcpuRun, VcpuState};
use libnode::abi::Syscall;
use libnode::sys;
use libnode::{Error, Handle, HandleValue};

/// A guest physical address space.
pub struct Guest(Handle);

impl Guest {
    pub fn create() -> Result<Self, Error> {
        // SAFETY: no arguments.
        let raw = unsafe { sys::syscall0(Syscall::GuestCreate) };
        Ok(Self(Handle::from_raw(HandleValue(sys::status(raw)? as u32))))
    }

    /// Back `[gpa, gpa + len)` with `vmo` from `offset`.
    pub fn map(&self, vmo: &Handle, offset: u64, gpa: u64, len: u64) -> Result<(), Error> {
        // SAFETY: scalars only.
        sys::ok(unsafe {
            sys::syscall6(Syscall::GuestMap, self.0.raw().0 as u64, vmo.raw().0 as u64, offset, gpa, len, 0)
        })
    }
}

/// A virtual CPU.
pub struct Vcpu(Handle);

impl Vcpu {
    pub fn create(guest: &Guest) -> Result<Self, Error> {
        // SAFETY: a handle value.
        let raw = unsafe { sys::syscall1(Syscall::VcpuCreate, guest.0.raw().0 as u64) };
        Ok(Self(Handle::from_raw(HandleValue(sys::status(raw)? as u32))))
    }

    pub fn run(&self, run: &mut VcpuRun) -> Result<(), Error> {
        // SAFETY: `run` is a live, writable `VcpuRun`.
        sys::ok(unsafe { sys::syscall2(Syscall::VcpuRun, self.0.raw().0 as u64, run as *mut VcpuRun as u64) })
    }

    pub fn state(&self) -> Result<VcpuState, Error> {
        let mut state = VcpuState::default();
        // SAFETY: `state` is a live, writable `VcpuState`.
        sys::ok(unsafe {
            sys::syscall2(Syscall::VcpuGetState, self.0.raw().0 as u64, &mut state as *mut VcpuState as u64)
        })?;
        Ok(state)
    }

    pub fn set_state(&self, state: &VcpuState) -> Result<(), Error> {
        // SAFETY: `state` is a live `VcpuState`.
        sys::ok(unsafe {
            sys::syscall2(Syscall::VcpuSetState, self.0.raw().0 as u64, state as *const VcpuState as u64)
        })
    }
}

/// Sleep until the monotonic clock reaches `deadline_ns`.
pub fn sleep_until(deadline_ns: u64) {
    let word = 0u32;
    // SAFETY: `word` is a live u32 nobody wakes; the wait ends at the
    // deadline.
    unsafe { sys::syscall3(Syscall::FutexWait, &word as *const u32 as u64, 0, deadline_ns) };
}
