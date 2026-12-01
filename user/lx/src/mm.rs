//! `mmap`, `munmap` and `mprotect`, over memory objects.
//!
//! Every mapping is a fresh, demand-paged VMO mapped into the heap window.
//! The VMO handle is closed as soon as it is mapped: the mapping keeps the
//! object alive, and unmapping it is then all it takes to free the memory.
//!
//! The kernel splits regions on `memory_unmap_range` and
//! `memory_protect_range`, so Linux's page-granular semantics hold: an
//! `munmap` of the middle of a mapping leaves both ends, and `mprotect` can
//! widen a `PROT_NONE` reservation (a thread stack's guard, an allocator's
//! reserved range) up to read-write, because the handle each mapping was
//! made through carried that right. The one liblx policy on top is W^X: no
//! page is ever writable and executable at once.

use nodeos_abi::types::{MapFlags, MapWindow};
use nodeos_abi::Syscall;

use crate::errno::*;

const PAGE: u64 = 4096;

const PROT_READ: i32 = 0x1;
const PROT_WRITE: i32 = 0x2;
const PROT_EXEC: i32 = 0x4;
const MAP_FIXED: i32 = 0x10;
const MAP_ANONYMOUS: i32 = 0x20;

/// The NodeOS permissions for Linux `prot`, or `EACCES` for write+execute.
fn map_flags(prot: i32) -> Result<MapFlags, i64> {
    if prot & PROT_EXEC != 0 && prot & PROT_WRITE != 0 {
        return Err(EACCES);
    }
    let mut flags = MapFlags(0);
    // x86 cannot make a page writable or executable but not readable.
    if prot & (PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        flags = flags.or(MapFlags::READ);
    }
    if prot & PROT_WRITE != 0 {
        flags = flags.or(MapFlags::WRITE);
    }
    if prot & PROT_EXEC != 0 {
        flags = flags.or(MapFlags::EXECUTE);
    }
    Ok(flags)
}

pub unsafe fn mmap(addr: u64, len: u64, prot: i32, flags: i32, fd: i32, offset: u64) -> i64 {
    if len == 0 || offset % PAGE != 0 || (flags & MAP_FIXED != 0 && addr % PAGE != 0) {
        return -EINVAL;
    }
    let len = len.div_ceil(PAGE) * PAGE;
    let map_flags = match map_flags(prot) {
        Ok(flags) => flags,
        Err(errno) => return -errno,
    };

    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall2(Syscall::MemoryAllocate, len, 0) };
    let vmo = match libnode::sys::status(raw) {
        Ok(value) => value as u64,
        Err(error) => return -from_error(error),
    };

    // A file mapping is a private copy of the file's bytes: correct for
    // `MAP_PRIVATE`, which is what programs reading a file this way use.
    if flags & MAP_ANONYMOUS == 0 {
        if let Err(errno) = crate::fs::fill_vmo(fd, vmo, offset, len) {
            close(vmo);
            return -errno;
        }
    }

    // MAP_FIXED replaces whatever was there, as on Linux.
    let hint = if flags & MAP_FIXED != 0 {
        munmap(addr, len);
        addr
    } else {
        0
    };
    let encoded = map_flags.0 as u64 | ((MapWindow::Heap as u64) << 16);
    // SAFETY: scalar arguments; the kernel validates the range and the hint.
    let raw = unsafe { libnode::sys::syscall6(Syscall::MemoryMap, 0, vmo, 0, len, encoded, hint) };
    close(vmo);
    match libnode::sys::status(raw) {
        Ok(base) => base,
        Err(error) => -from_error(error),
    }
}

pub fn munmap(addr: u64, len: u64) -> i64 {
    if addr % PAGE != 0 || len == 0 {
        return -EINVAL;
    }
    // SAFETY: scalar arguments; pages that are not mapped are ignored.
    let raw = unsafe { libnode::sys::syscall3(Syscall::MemoryUnmapRange, 0, addr, len) };
    match libnode::sys::status(raw) {
        Ok(_) => 0,
        Err(error) => -from_error(error),
    }
}

pub fn mprotect(addr: u64, len: u64, prot: i32) -> i64 {
    if addr % PAGE != 0 {
        return -EINVAL;
    }
    if len == 0 {
        return 0;
    }
    let flags = match map_flags(prot) {
        Ok(flags) => flags,
        Err(errno) => return -errno,
    };
    // SAFETY: scalar arguments.
    let raw = unsafe { libnode::sys::syscall4(Syscall::MemoryProtectRange, 0, addr, len, flags.0 as u64) };
    match libnode::sys::status(raw) {
        Ok(_) => 0,
        // Linux: part of the range is not mapped.
        Err(nodeos_abi::Error::NotFound) => -ENOMEM,
        Err(error) => -from_error(error),
    }
}

/// Bookkeeping for a mapping that is about to be unmapped behind liblx's
/// back (a detached thread freeing its own stack). There is none: the
/// kernel's regions are the only record.
pub fn forget(_base: u64, _len: u64) {}

fn close(handle: u64) {
    // SAFETY: scalar argument.
    unsafe { libnode::sys::syscall1(Syscall::CapabilityClose, handle) };
}
