//! Pages a USB controller can be pointed at.
//!
//! xHCI wants many small, page-aligned structures -- a context per device,
//! a ring per endpoint, a buffer per transfer -- and the kernel hands out DMA
//! memory in physically contiguous blocks. This carves those blocks into
//! pages, and takes pages back when a device is unplugged.

use alloc::vec::Vec;

use libnode::device::{Device, Dma};
use libnode::Error;

pub const PAGE: u64 = 4096;
/// Pages per block asked of the kernel.
const BLOCK_PAGES: u64 = 16;

/// One zeroed page: where this process sees it, and where the device does.
#[derive(Clone, Copy)]
pub struct Page {
    pub virt: u64,
    pub phys: u64,
}

impl Page {
    pub fn read32(&self, offset: usize) -> u32 {
        // SAFETY: inside a mapped page of DMA memory this process owns.
        unsafe { core::ptr::read_volatile((self.virt as *const u8).add(offset) as *const u32) }
    }

    pub fn write32(&self, offset: usize, value: u32) {
        // SAFETY: as `read32`.
        unsafe { core::ptr::write_volatile((self.virt as *mut u8).add(offset) as *mut u32, value) }
    }

    pub fn write64(&self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }

    pub fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        // SAFETY: as `read32`; callers stay within the page.
        unsafe { core::slice::from_raw_parts((self.virt as *const u8).add(offset), len) }
    }

    pub fn zero(&self) {
        // SAFETY: the whole page is this process's DMA memory.
        unsafe { core::ptr::write_bytes(self.virt as *mut u8, 0, PAGE as usize) };
    }
}

pub struct Pool {
    blocks: Vec<Dma>,
    free: Vec<Page>,
}

impl Pool {
    pub fn new() -> Self {
        Self { blocks: Vec::new(), free: Vec::new() }
    }

    /// A zeroed page.
    pub fn alloc(&mut self, device: &Device) -> Result<Page, Error> {
        if self.free.is_empty() {
            let mut block = device.dma_alloc(BLOCK_PAGES * PAGE)?;
            let virt = block.bytes().as_mut_ptr() as u64;
            let phys = block.phys();
            for index in (0..block.len() / PAGE).rev() {
                self.free.push(Page { virt: virt + index * PAGE, phys: phys + index * PAGE });
            }
            self.blocks.push(block);
        }
        let page = self.free.pop().ok_or(Error::NoMemory)?;
        page.zero();
        Ok(page)
    }

    /// Give a page back. The device must no longer be pointed at it.
    pub fn free(&mut self, page: Page) {
        self.free.push(page);
    }
}
