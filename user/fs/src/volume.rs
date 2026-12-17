//! The mounted volume: NodeFS, or FAT for a disk that came from elsewhere.
//!
//! The request handlers in `main.rs` speak to a [`Volume`] and do not know
//! which it is. NodeFS is what `make disk` builds and what NodeOS is meant to
//! run on (docs/FILESYSTEM.md); FAT is still mounted when the disk holds it,
//! so that a disk image written by mtools -- or by anything else -- can be
//! read and written as before.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use libnode::Error;
use nodefs::NodeFs;

use crate::fat::{self, Fat, Flavour, ATTR_DIRECTORY};
use crate::block::BlockDev;
use crate::virtio::{MAX_TRANSFER, SECTOR_SIZE};

const BLOCK: usize = nodefs::BLOCK_SIZE;
const SECTORS_PER_BLOCK: u64 = (BLOCK / SECTOR_SIZE) as u64;

/// The virtio disk, in NodeFS's 4 KiB blocks.
pub struct Disk(BlockDev);

impl nodefs::BlockDevice for Disk {
    fn blocks(&self) -> u64 {
        self.0.capacity() / SECTORS_PER_BLOCK
    }
    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<(), nodefs::Error> {
        for (index, chunk) in out.chunks_mut(MAX_TRANSFER).enumerate() {
            let sector = (block + (index * MAX_TRANSFER / BLOCK) as u64) * SECTORS_PER_BLOCK;
            self.0.read(sector, chunk).map_err(|_| nodefs::Error::Io)?;
        }
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8]) -> Result<(), nodefs::Error> {
        for (index, chunk) in data.chunks(MAX_TRANSFER).enumerate() {
            let sector = (block + (index * MAX_TRANSFER / BLOCK) as u64) * SECTORS_PER_BLOCK;
            self.0.write(sector, chunk).map_err(|_| nodefs::Error::Io)?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), nodefs::Error> {
        self.0.flush().map_err(|_| nodefs::Error::Io)
    }
}

/// What an open node refers to.
#[derive(Clone)]
pub enum Node {
    /// A FAT directory entry, which carries the size and first cluster.
    Fat(fat::Entry),
    /// A NodeFS object id.
    Native(u64),
}

/// A node as a request handler needs it.
pub struct Info {
    /// What to keep in the open table.
    pub node: Node,
    /// Its identity, as `stat` reports it (`st_ino`).
    pub id: u64,
    /// Size in bytes.
    pub size: u64,
    /// Whether it is a directory.
    pub directory: bool,
    /// Entries, for a directory (FS_STAT reports it).
    pub entries: u32,
    /// Times, ns since the Unix epoch, or 0 if unknown.
    pub created_ns: u64,
    /// Likewise.
    pub modified_ns: u64,
}

/// One directory entry.
pub struct Listed {
    /// Its name.
    pub name: String,
    /// Whether it is a directory.
    pub directory: bool,
    /// Size in bytes.
    pub size: u64,
}

/// The mounted filesystem.
pub enum Volume {
    /// NodeFS.
    Native(NodeFs<Disk>),
    /// FAT16 or FAT32.
    Fat(Fat),
}

fn from_nodefs(error: nodefs::Error) -> Error {
    match error {
        nodefs::Error::NotFound => Error::NotFound,
        nodefs::Error::AlreadyExists => Error::AlreadyExists,
        nodefs::Error::NoSpace => Error::NoSpace,
        nodefs::Error::NotEmpty => Error::BadState,
        nodefs::Error::NotDirectory | nodefs::Error::IsDirectory | nodefs::Error::InvalidName | nodefs::Error::InvalidArgument => {
            Error::InvalidArgument
        }
        nodefs::Error::Corrupt | nodefs::Error::Io => Error::BadState,
    }
}

impl Volume {
    /// Mount whatever is on `disk`: NodeFS if either superblock slot holds
    /// one, otherwise FAT.
    pub fn mount(mut disk: BlockDev) -> Result<Self, Error> {
        let mut first = vec![0u8; 2 * BLOCK];
        disk.read(0, &mut first)?;
        if first.chunks_exact(BLOCK).any(NodeFs::<Disk>::probe) {
            let mut fs = NodeFs::mount(Disk(disk)).map_err(from_nodefs)?;
            // The service's heap is a few megabytes; writes waiting for a
            // commit must leave room for everything else.
            fs.set_dirty_limit(2 * 1024 * 1024);
            return Ok(Volume::Native(fs));
        }
        Fat::mount(disk).map(Volume::Fat)
    }

    /// What it is, for the log and for FS_STATFS.
    pub fn name(&self) -> &'static str {
        match self {
            Volume::Native(_) => "NodeFS",
            Volume::Fat(fat) => match fat.flavour() {
                Flavour::Fat16 => "FAT16",
                Flavour::Fat32 => "FAT32",
            },
        }
    }

    /// Allocation unit, in bytes.
    pub fn block_size(&self) -> u64 {
        match self {
            Volume::Native(_) => BLOCK as u64,
            Volume::Fat(fat) => fat.cluster_bytes() as u64,
        }
    }

    /// `(total, free, device requests)`.
    pub fn usage(&mut self) -> (u64, u64, u64) {
        match self {
            Volume::Native(fs) => {
                let (total, free) = fs.usage();
                (total, free, fs.device().0.requests())
            }
            Volume::Fat(fat) => fat.usage().unwrap_or((0, 0, 0)),
        }
    }

    fn native_info(fs: &mut NodeFs<Disk>, stat: nodefs::Stat) -> Result<Info, Error> {
        let entries = if stat.directory { fs.list(stat.oid).map_err(from_nodefs)?.len() as u32 } else { 0 };
        Ok(Info {
            node: Node::Native(stat.oid),
            id: stat.oid,
            size: stat.size,
            directory: stat.directory,
            entries,
            created_ns: stat.created_ns,
            modified_ns: stat.modified_ns,
        })
    }

    fn fat_info(fat: &mut Fat, entry: fat::Entry, count_entries: bool) -> Info {
        let entries = if entry.is_dir() && count_entries {
            fat.list(entry.as_dir(fat.flavour())).map(|list| list.len() as u32).unwrap_or(0)
        } else {
            0
        };
        Info {
            id: entry.cluster as u64,
            size: entry.size as u64,
            directory: entry.is_dir(),
            entries,
            // FAT records wall-clock times, and NodeOS has no wall clock to
            // read them against; they stay zero rather than wrong.
            created_ns: 0,
            modified_ns: 0,
            node: Node::Fat(entry),
        }
    }

    /// What `path` names. `count_entries` asks for a directory's entry
    /// count, which costs a listing.
    pub fn lookup(&mut self, path: &str, count_entries: bool) -> Result<Info, Error> {
        match self {
            Volume::Native(fs) => {
                let stat = fs.lookup(path).map_err(from_nodefs)?;
                if count_entries {
                    Self::native_info(fs, stat)
                } else {
                    Ok(Info {
                        node: Node::Native(stat.oid),
                        id: stat.oid,
                        size: stat.size,
                        directory: stat.directory,
                        entries: 0,
                        created_ns: stat.created_ns,
                        modified_ns: stat.modified_ns,
                    })
                }
            }
            Volume::Fat(fat) => {
                let entry = fat.lookup(path)?;
                Ok(Self::fat_info(fat, entry, count_entries))
            }
        }
    }

    /// Create a file or directory; creating a file over an existing file
    /// empties it.
    pub fn create(&mut self, path: &str, directory: bool) -> Result<Info, Error> {
        match self {
            Volume::Native(fs) => {
                let stat = match fs.lookup(path) {
                    Ok(stat) if !directory && !stat.directory => {
                        fs.truncate(stat.oid, 0).map_err(from_nodefs)?;
                        fs.stat(stat.oid).map_err(from_nodefs)?
                    }
                    Ok(_) => return Err(Error::AlreadyExists),
                    Err(_) => fs.create(path, directory).map_err(from_nodefs)?,
                };
                Self::native_info(fs, stat)
            }
            Volume::Fat(fat) => {
                let entry = match fat.lookup(path) {
                    Ok(mut existing) if !directory && !existing.is_dir() => {
                        fat.truncate(&mut existing, 0)?;
                        existing
                    }
                    Ok(_) => return Err(Error::AlreadyExists),
                    Err(_) => fat.create(path, directory)?,
                };
                Ok(Self::fat_info(fat, entry, false))
            }
        }
    }

    /// Up to `length` bytes at `offset`.
    pub fn read(&mut self, node: &Node, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        match (self, node) {
            (Volume::Native(fs), Node::Native(oid)) => {
                let mut out = vec![0u8; length];
                let got = fs.read(*oid, offset, &mut out).map_err(from_nodefs)?;
                out.truncate(got);
                Ok(out)
            }
            (Volume::Fat(fat), Node::Fat(entry)) => fat.read(entry, offset, length),
            _ => Err(Error::BadHandle),
        }
    }

    /// Write `data` at `offset`; the node is updated if the volume keeps
    /// state in it.
    pub fn write(&mut self, node: &mut Node, offset: u64, data: &[u8]) -> Result<usize, Error> {
        match (self, node) {
            (Volume::Native(fs), Node::Native(oid)) => fs.write(*oid, offset, data).map_err(from_nodefs),
            (Volume::Fat(fat), Node::Fat(entry)) => fat.write(entry, offset, data),
            _ => Err(Error::BadHandle),
        }
    }

    /// Set a file's length.
    pub fn truncate(&mut self, node: &mut Node, length: u64) -> Result<(), Error> {
        match (self, node) {
            (Volume::Native(fs), Node::Native(oid)) => fs.truncate(*oid, length).map_err(from_nodefs),
            (Volume::Fat(fat), Node::Fat(entry)) => fat.truncate(entry, length),
            _ => Err(Error::BadHandle),
        }
    }

    /// The entries of the directory at `path`.
    pub fn list(&mut self, path: &str) -> Result<Vec<Listed>, Error> {
        match self {
            Volume::Native(fs) => {
                let stat = fs.lookup(path).map_err(from_nodefs)?;
                let entries = fs.list(stat.oid).map_err(from_nodefs)?;
                Ok(entries
                    .into_iter()
                    .map(|entry| Listed { name: entry.name, directory: entry.stat.directory, size: entry.stat.size })
                    .collect())
            }
            Volume::Fat(fat) => {
                let entry = fat.lookup(path)?;
                if !entry.is_dir() {
                    return Err(Error::InvalidArgument);
                }
                let listing = fat.list(entry.as_dir(fat.flavour()))?;
                Ok(listing
                    .into_iter()
                    .filter(|item| item.name != "." && item.name != "..")
                    .map(|item| Listed {
                        directory: item.attr & ATTR_DIRECTORY != 0,
                        size: item.size as u64,
                        name: item.name,
                    })
                    .collect())
            }
        }
    }

    /// Remove a file or an empty directory.
    pub fn unlink(&mut self, path: &str) -> Result<(), Error> {
        match self {
            Volume::Native(fs) => fs.unlink(path).map_err(from_nodefs),
            Volume::Fat(fat) => fat.unlink(path),
        }
    }

    /// Move `from` to `to`. FAT cannot, and says so; the client copies.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), Error> {
        match self {
            Volume::Native(fs) => fs.rename(from, to).map_err(from_nodefs),
            Volume::Fat(_) => Err(Error::NotSupported),
        }
    }

    /// `FS_SNAPSHOT`: one operation, and for `LIST` the listing.
    pub fn snapshot(&mut self, op: u8, name: &str, now_ns: u64) -> Result<String, Error> {
        use nodeos_abi::proto::fs_snapshot;
        let Volume::Native(fs) = self else { return Err(Error::NotSupported) };
        match op {
            fs_snapshot::LIST => {
                let mut out = String::new();
                for snapshot in fs.snapshots() {
                    out.push_str(&alloc::format!(
                        "{} {} {}\n",
                        snapshot.name,
                        snapshot.generation,
                        snapshot.created_ns / 1_000_000_000
                    ));
                }
                Ok(out)
            }
            fs_snapshot::CREATE => {
                fs.set_time(now_ns);
                let result = fs.snapshot(name).map_err(from_nodefs);
                fs.set_time(0);
                result.map(|()| String::new())
            }
            fs_snapshot::DELETE => fs.delete_snapshot(name).map(|()| String::new()).map_err(from_nodefs),
            fs_snapshot::ROLLBACK => fs.rollback(name).map(|()| String::new()).map_err(from_nodefs),
            _ => Err(Error::InvalidArgument),
        }
    }

    /// Whether there are changes not yet durable.
    pub fn is_dirty(&self) -> bool {
        match self {
            Volume::Native(fs) => fs.is_dirty(),
            // FAT writes through: every change is on the disk when the
            // request that made it is answered.
            Volume::Fat(_) => false,
        }
    }

    /// Make every change durable.
    pub fn sync(&mut self) -> Result<(), Error> {
        match self {
            Volume::Native(fs) => fs.commit().map_err(from_nodefs),
            Volume::Fat(_) => Ok(()),
        }
    }
}
