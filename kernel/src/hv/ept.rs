//! Extended page tables: a guest's physical address space.
//!
//! Four levels, like the host's own tables, but the entries say read, write
//! and execute instead of present and writable, and a leaf names a memory
//! type. Every leaf here is a 4 KiB page of some memory object, held by a
//! frame reference for as long as the mapping exists, so that a page the
//! guest can reach is never handed to anyone else.

use alloc::vec::Vec;

use crate::mm::phys::{self, Pfn};

const READ: u64 = 1 << 0;
const WRITE: u64 = 1 << 1;
const EXECUTE: u64 = 1 << 2;
/// Leaf memory type: write-back.
const MEMTYPE_WB: u64 = 6 << 3;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

/// A guest's EPT hierarchy.
pub struct Ept {
    root: Pfn,
    /// Every table frame below the root, freed with the hierarchy.
    tables: Vec<Pfn>,
    /// Every mapped page, released (one reference each) with the hierarchy.
    pages: Vec<Pfn>,
}

impl Ept {
    /// An empty hierarchy.
    pub fn new() -> Option<Self> {
        Some(Self { root: phys::alloc_zeroed()?, tables: Vec::new(), pages: Vec::new() })
    }

    /// The EPT pointer: write-back structures, a four-level walk.
    pub fn pointer(&self) -> u64 {
        phys::pfn_to_phys(self.root) | 6 | (3 << 3)
    }

    fn table(pfn: Pfn) -> *mut u64 {
        phys::phys_to_virt(phys::pfn_to_phys(pfn)) as *mut u64
    }

    /// The leaf entry slot for `gpa`, creating tables on the way if `create`.
    fn slot(&mut self, gpa: u64, create: bool) -> Option<*mut u64> {
        let mut table = self.root;
        for level in (1..4).rev() {
            let index = ((gpa >> (12 + 9 * level)) & 0x1FF) as usize;
            // SAFETY: `table` is a frame this hierarchy owns, mapped by the
            // direct map, and `index` is within its 512 entries.
            let entry = unsafe { Self::table(table).add(index) };
            // SAFETY: as above.
            let value = unsafe { entry.read_volatile() };
            table = if value & (READ | WRITE | EXECUTE) != 0 {
                phys::phys_to_pfn(value & ADDRESS)
            } else {
                if !create {
                    return None;
                }
                let next = phys::alloc_zeroed()?;
                self.tables.push(next);
                // SAFETY: as above; a non-leaf entry grants everything and
                // leaves the decision to the leaf.
                unsafe { entry.write_volatile(phys::pfn_to_phys(next) | READ | WRITE | EXECUTE) };
                next
            };
        }
        let index = ((gpa >> 12) & 0x1FF) as usize;
        // SAFETY: as above.
        Some(unsafe { Self::table(table).add(index) })
    }

    /// Whether `gpa` is mapped.
    pub fn is_mapped(&mut self, gpa: u64) -> bool {
        // SAFETY: `slot` returns a live entry pointer.
        self.slot(gpa, false).is_some_and(|slot| unsafe { slot.read_volatile() } != 0)
    }

    /// Map the page at `gpa` to `pfn`, taking a reference to the frame.
    /// A page already mapped is left as it is.
    pub fn map(&mut self, gpa: u64, pfn: Pfn, writable: bool) -> Result<(), ()> {
        let slot = self.slot(gpa, true).ok_or(())?;
        // SAFETY: `slot` returns a live entry pointer.
        if unsafe { slot.read_volatile() } != 0 {
            return Ok(());
        }
        self.pages.try_reserve(1).map_err(|_| ())?;
        phys::incref(pfn);
        self.pages.push(pfn);
        let rights = READ | EXECUTE | if writable { WRITE } else { 0 };
        // A not-present entry is never cached, so making one present needs
        // no invalidation.
        // SAFETY: as above.
        unsafe { slot.write_volatile(phys::pfn_to_phys(pfn) | rights | MEMTYPE_WB) };
        Ok(())
    }
}

impl Drop for Ept {
    fn drop(&mut self) {
        for &pfn in &self.pages {
            phys::decref(pfn);
        }
        for &pfn in self.tables.iter().chain(core::iter::once(&self.root)) {
            // SAFETY: table frames are owned by this hierarchy alone.
            unsafe { phys::free(pfn) };
        }
    }
}
