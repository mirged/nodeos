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

use alloc::string::String;
use alloc::vec::Vec;
use libnode::sync::SpinLock;

use crate::errno::*;

/// Which file each file mapping came from: `(base, length, file offset,
/// path)`. Only for reports -- a fault names the library and the offset in
/// it, which is what `addr2line` wants.
static FILE_MAPS: SpinLock<Vec<(u64, u64, u64, String)>> = SpinLock::new(Vec::new());

/// `path+offset` for an address inside a file mapping.
pub fn describe(addr: u64) -> Option<(String, u64)> {
    let maps = FILE_MAPS.lock();
    // The newest mapping wins: a range may have been mapped over.
    maps.iter()
        .rev()
        .find(|(base, len, _, _)| addr >= *base && addr < base + len)
        .map(|(base, _, offset, path)| (path.clone(), addr - base + offset))
}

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

    // A memfd is mapped shared, from its own memory object.
    if flags & MAP_ANONYMOUS == 0 {
        if let Some(result) = crate::fs::mmap_memfd(fd, len, offset, prot & PROT_WRITE != 0) {
            return result;
        }
    }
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
    let map = |at: u64| {
        let encoded = map_flags.0 as u64 | ((window_for(at) as u64) << 16);
        // SAFETY: scalar arguments; the kernel validates the range and the hint.
        libnode::sys::status(unsafe { libnode::sys::syscall6(Syscall::MemoryMap, 0, vmo, 0, len, encoded, at) })
    };
    let mut result = map(hint);
    // A hint without MAP_FIXED is honoured when that range is free (Go
    // places its heap this way), and otherwise ignored, as on Linux.
    if hint == 0 && addr != 0 && addr % PAGE == 0 && addr < USER_TOP {
        result = map(addr).or_else(|_| map(0));
    }
    close(vmo);
    match result {
        Ok(base) => {
            if flags & MAP_ANONYMOUS == 0 {
                if let Some(path) = crate::fs::file_path(fd) {
                    // LX_MAPS: code mappings, for scripts/prof-report.py.
                    if prot & PROT_EXEC != 0 && crate::MAPS.load(core::sync::atomic::Ordering::Relaxed) {
                        libnode::println!("lx: map {base:#x} {len:#x} {offset:#x} {path}");
                    }
                    FILE_MAPS.lock().push((base as u64, len, offset, path));
                }
            }
            base
        }
        Err(error) => -from_error(error),
    }
}

/// The top of the user address space NodeOS maps into.
const USER_TOP: u64 = 0x0000_7fff_ffff_f000;

/// The NodeOS address window a Linux address falls in: windows are the
/// sixteen-terabyte slices of the user half (kernel `mm/layout.rs`), and a
/// fixed mapping has to name the one it lands in. No address means the
/// heap window, where liblx's own mappings go.
fn window_for(addr: u64) -> MapWindow {
    match addr >> 44 {
        _ if addr == 0 => MapWindow::Heap,
        0 => MapWindow::Program,
        1 => MapWindow::Heap,
        2 => MapWindow::Stack,
        3 => MapWindow::Shared,
        4 => MapWindow::Ipc,
        5 => MapWindow::MappedFile,
        6 => MapWindow::Device,
        _ => MapWindow::Runtime,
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

/// `madvise`: the advice that changes what memory holds is
/// `MADV_DONTNEED` (and `MADV_REMOVE`), after which private pages read as
/// zeros -- glibc's malloc counts on it when an arena shrinks and grows back.
/// The rest is a hint, taken as one. File mappings keep their bytes: liblx's
/// are private copies it cannot re-read.
pub fn madvise(addr: u64, len: u64, advice: i32) -> i64 {
    const MADV_DONTNEED: i32 = 4;
    const MADV_REMOVE: i32 = 9;
    if addr % PAGE != 0 {
        return -EINVAL;
    }
    if (advice != MADV_DONTNEED && advice != MADV_REMOVE) || len == 0 {
        return 0;
    }
    let len = len.div_ceil(PAGE) * PAGE;
    let end = addr + len;
    // The parts of the range outside file mappings.
    let mut files: alloc::vec::Vec<(u64, u64)> = FILE_MAPS
        .lock()
        .iter()
        .filter(|(base, size, _, _)| *base < end && base + size > addr)
        .map(|(base, size, _, _)| (*base, base + size))
        .collect();
    files.sort_unstable();
    let mut cursor = addr;
    for (from, to) in files.into_iter().chain(core::iter::once((end, end))) {
        if from > cursor {
            let stop = from.min(end);
            // SAFETY: scalar arguments; the kernel checks the range.
            let raw = unsafe { libnode::sys::syscall3(Syscall::MemoryDiscard, 0, cursor, stop - cursor) };
            if let Err(error) = libnode::sys::status(raw) {
                return -from_error(error);
            }
        }
        cursor = cursor.max(to);
    }
    0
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
