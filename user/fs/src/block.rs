//! The disk `fs` serves: a virtio block device, or a disk image in RAM.
//!
//! QEMU gives NodeOS a virtio disk. A real machine has an NVMe or SATA
//! controller (or a USB stick) that no driver in this tree speaks yet, so the
//! boot loader brings the disk image along as a module and the kernel hands
//! it over as a `RAM_DISK` device: the same bytes, the same filesystems, kept
//! until the machine is switched off.

use libnode::device::Device;
use libnode::mem::Mapping;
use libnode::Error;
use nodeos_abi::types::MapFlags;

use crate::virtio::{VirtioBlk, MAX_TRANSFER, SECTOR_SIZE};

/// A sector-addressed disk.
pub enum BlockDev {
    /// The virtio disk QEMU attaches.
    Virtio(VirtioBlk),
    /// A disk image mapped from RAM.
    Ram(RamDisk),
}

/// A disk image in memory, mapped writable for the life of the service.
pub struct RamDisk {
    mapping: Mapping,
    sectors: u64,
    requests: u64,
}

impl RamDisk {
    /// Map the image the `RAM_DISK` device describes.
    pub fn new(device: &Device, len: u64) -> Result<Self, Error> {
        let mapping = device.map(len, MapFlags::READ.or(MapFlags::WRITE))?;
        Ok(Self { mapping, sectors: len / SECTOR_SIZE as u64, requests: 0 })
    }

    fn range(&self, sector: u64, len: usize) -> Result<*mut u8, Error> {
        if len % SECTOR_SIZE != 0 || len == 0 || len > MAX_TRANSFER {
            return Err(Error::InvalidArgument);
        }
        let end = sector.checked_add((len / SECTOR_SIZE) as u64).ok_or(Error::InvalidArgument)?;
        if end > self.sectors {
            return Err(Error::InvalidArgument);
        }
        Ok((self.mapping.base() + sector * SECTOR_SIZE as u64) as *mut u8)
    }
}

impl BlockDev {
    /// Sectors on the disk.
    pub fn capacity(&self) -> u64 {
        match self {
            BlockDev::Virtio(disk) => disk.capacity(),
            BlockDev::Ram(disk) => disk.sectors,
        }
    }

    /// Requests served so far, for the statistics line.
    pub fn requests(&self) -> u64 {
        match self {
            BlockDev::Virtio(disk) => disk.requests(),
            BlockDev::Ram(disk) => disk.requests,
        }
    }

    /// Read whole sectors starting at `sector`.
    pub fn read(&mut self, sector: u64, out: &mut [u8]) -> Result<(), Error> {
        match self {
            BlockDev::Virtio(disk) => disk.read(sector, out),
            BlockDev::Ram(disk) => {
                let source = disk.range(sector, out.len())?;
                disk.requests += 1;
                // SAFETY: `range` checked the run lies inside the mapping.
                unsafe { core::ptr::copy_nonoverlapping(source, out.as_mut_ptr(), out.len()) };
                Ok(())
            }
        }
    }

    /// Write whole sectors starting at `sector`.
    pub fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), Error> {
        match self {
            BlockDev::Virtio(disk) => disk.write(sector, data),
            BlockDev::Ram(disk) => {
                let destination = disk.range(sector, data.len())?;
                disk.requests += 1;
                // SAFETY: as `read`.
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), destination, data.len()) };
                Ok(())
            }
        }
    }

    /// Make earlier writes durable (nothing to do for RAM).
    pub fn flush(&mut self) -> Result<(), Error> {
        match self {
            BlockDev::Virtio(disk) => disk.flush(),
            BlockDev::Ram(_) => Ok(()),
        }
    }
}
