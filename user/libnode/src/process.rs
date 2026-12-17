//! Creating and starting processes.

use nodeos_abi::types::LoadedImageInfo;
use nodeos_abi::{Error, HandleValue, Syscall};

use crate::{sys, Handle};

/// A process this program created.
pub struct Process {
    handle: Handle,
}

impl Process {
    /// Create an empty process, requesting `caps` for it.
    ///
    /// The kernel intersects `caps` with what the *caller* holds, so a process
    /// can never manufacture authority it does not have for a child.
    pub fn create(name: &str, caps: u32) -> Result<Self, Error> {
        // SAFETY: `name` is a valid readable slice of the declared length.
        let raw = unsafe {
            sys::syscall3(Syscall::ProcessCreate, name.as_ptr() as u64, name.len() as u64, caps as u64)
        };
        let value = sys::status(raw)?;
        Ok(Self { handle: Handle::from_raw(HandleValue(value as u32)) })
    }

    /// Adopt a process handle this program already holds (one it made with
    /// `process_create` itself, as a `fork` does).
    pub const fn from_handle(handle: Handle) -> Self {
        Self { handle }
    }

    /// The process capability.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Raise interrupt bits on the process (`process_interrupt`). A program
    /// with no upcall entry is ended, as if killed by the lowest bit's
    /// signal; liblx programs run their signal handlers.
    pub fn interrupt(&self, bits: u64) -> Result<(), Error> {
        // SAFETY: scalar arguments.
        crate::sys::ok(unsafe {
            crate::sys::syscall2(nodeos_abi::Syscall::ProcessInterrupt, self.handle.raw().0 as u64, bits)
        })
    }

    /// End the process now (`process_kill`), with `exit_code` as its status.
    /// It runs no handlers; its handles close and its memory is freed.
    pub fn kill(&self, exit_code: i64) -> Result<(), Error> {
        // SAFETY: scalar arguments.
        crate::sys::ok(unsafe {
            crate::sys::syscall2(Syscall::ProcessKill, self.handle.raw().0 as u64, exit_code as u64)
        })
    }

    /// Load an NXF image from a VMO into this not-yet-started process.
    pub fn load(&self, image: &crate::mem::Vmo, image_len: u64) -> Result<LoadedImageInfo, Error> {
        let mut info = LoadedImageInfo::default();
        // SAFETY: the handles and output pointer are valid for this call.
        let raw = unsafe {
            sys::syscall4(
                Syscall::ProcessLoad,
                self.handle.raw().0 as u64,
                image.handle().raw().0 as u64,
                image_len,
                &mut info as *mut _ as u64,
            )
        };
        sys::ok(raw)?;
        Ok(info)
    }

    /// Start the process's first thread, moving `bootstrap` into it.
    pub fn start(&self, entry: u64, stack: u64, bootstrap: Handle) -> Result<(), Error> {
        let value = bootstrap.into_raw();
        // SAFETY: all four arguments are scalars.
        let raw = unsafe {
            sys::syscall4(
                Syscall::ProcessStart,
                self.handle.raw().0 as u64,
                entry,
                stack,
                value.0 as u64,
            )
        };
        sys::ok(raw)
    }
}
