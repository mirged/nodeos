//! # NodeFS -- the NodeOS filesystem
//!
//! A copy-on-write filesystem: a B+tree of inodes, directory entries and
//! extents ([`tree`]), file data in checksummed extents, and two superblocks
//! written alternately. Nothing that the last commit points at is ever
//! overwritten, so the disk always holds one complete, consistent
//! filesystem -- the old one until a commit's superblock is durable, the new
//! one after. There is no journal because there is nothing to replay.
//!
//! ```text
//!   superblock (gen n)          superblock (gen n+1)
//!         |                            |
//!       root  -----  shared  -----   root'
//!       /   \       subtrees        /    \
//!     ...   leaf                  ...    leaf'     <- only the changed path
//!            |                             |          is new
//!          extent -> data blocks         extent' -> new data blocks
//! ```
//!
//! Three choices worth knowing about, each argued in docs/FILESYSTEM.md:
//!
//! * **Allocation state is derived, not stored.** Mounting walks the tree
//!   and marks every block it reaches; everything else is free. There is no
//!   free-space map to get out of step with the tree, at the cost of reading
//!   all metadata at mount.
//! * **Writes are buffered and allocated at commit.** A file written in small
//!   pieces still gets contiguous extents, and data is never written twice.
//! * **Names ignore ASCII case and keep it**, as on FAT, which NodeOS used
//!   before and which everything on the disk was written against.

#![cfg_attr(not(test), no_std)]
#![deny(unsafe_code)]

extern crate alloc;

pub mod crc;
pub mod format;
pub mod tree;

#[cfg(test)]
mod tests;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crc::crc32c;
use format::{kind, object, Dirent, Extent, Inode, Key, Pointer, Super, BLOCK, MAX_EXTENT, ROOT_OID};
use tree::{Tree, Visit};

pub use format::BLOCK as BLOCK_SIZE;

/// Why an operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No such file or directory.
    NotFound,
    /// The name is taken.
    AlreadyExists,
    /// A path component, or the target, is not a directory.
    NotDirectory,
    /// The target is a directory and the operation needs a file.
    IsDirectory,
    /// The directory still has entries.
    NotEmpty,
    /// A name that cannot be stored: empty, too long, `.`/`..`, or with `/` or NUL.
    InvalidName,
    /// An argument is out of range, or the operation makes no sense.
    InvalidArgument,
    /// No free blocks.
    NoSpace,
    /// A checksum did not match, or a structure is malformed.
    Corrupt,
    /// The device failed.
    Io,
}

/// The disk underneath: whole blocks, read and written by number.
pub trait BlockDevice {
    /// Blocks on the device.
    fn blocks(&self) -> u64;
    /// Read `out.len() / BLOCK` blocks starting at `block`.
    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<(), Error>;
    /// Write `data.len() / BLOCK` blocks starting at `block`.
    fn write(&mut self, block: u64, data: &[u8]) -> Result<(), Error>;
    /// Make every completed write durable before returning.
    fn flush(&mut self) -> Result<(), Error>;
}

/// What an object is, as [`NodeFs::stat`] and [`NodeFs::lookup`] report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Its object id: stable for its lifetime, never reused while mounted.
    pub oid: u64,
    /// Whether it is a directory.
    pub directory: bool,
    /// Size in bytes; 0 for a directory.
    pub size: u64,
    /// Last modified, ns since the Unix epoch (0 if unknown).
    pub modified_ns: u64,
    /// Created, likewise.
    pub created_ns: u64,
}

/// One entry of a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The name, as created.
    pub name: String,
    /// What it is.
    pub stat: Stat,
}

/// What [`NodeFs::check`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Files reached from the root.
    pub files: u64,
    /// Directories reached, the root included.
    pub directories: u64,
    /// Blocks in use: tree nodes, data and the superblocks.
    pub used_blocks: u64,
    /// Every inconsistency, in words. Empty means the filesystem is sound.
    pub problems: Vec<String>,
}

/// Dirty data held before commit, past which a write commits on its own,
/// unless [`NodeFs::set_dirty_limit`] says otherwise.
const DIRTY_LIMIT: usize = 8 * 1024 * 1024;

/// Most blocks moved in one device request when writing data. 64 KiB keeps
/// the buffer inside the allocation sizes a small runtime heap recycles.
const WRITE_CHUNK: usize = 16;

/// A snapshot, as [`NodeFs::snapshots`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// Its name.
    pub name: String,
    /// The commit generation it was taken at.
    pub generation: u64,
    /// When it was taken, in ns since the Unix epoch, or 0.
    pub created_ns: u64,
}

/// A mounted filesystem.
pub struct NodeFs<D: BlockDevice> {
    device: D,
    tree: Tree,
    superblock: Super,
    /// Which blocks are in use.
    space: Space,
    /// Which blocks a snapshot reaches: never freed while it exists, so a
    /// change to the live tree that retires one leaves it where it is.
    pinned: Space,
    /// Blocks the pending commit no longer needs but the committed state
    /// still does: freed once the commit's superblock is durable.
    retired: Vec<u64>,
    /// File blocks written since the last commit, by (object, block index).
    dirty: BTreeMap<(u64, u64), Vec<u8>>,
    /// Inodes, objects or names changed since the last commit.
    changed: bool,
    /// Timestamp for things created or modified now; see [`NodeFs::set_time`].
    now_ns: u64,
    /// See [`NodeFs::set_dirty_limit`].
    dirty_limit: usize,
}

impl<D: BlockDevice> NodeFs<D> {
    // -----------------------------------------------------------------------
    // Making and mounting
    // -----------------------------------------------------------------------

    /// Make a new filesystem on `device`, with an empty root directory.
    pub fn format(device: D, label: &str, now_ns: u64) -> Result<Self, Error> {
        let total = device.blocks();
        if total < 16 {
            return Err(Error::NoSpace);
        }
        let mut name = [0u8; 32];
        let bytes = label.as_bytes();
        name[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        let superblock = Super {
            total_blocks: total,
            generation: 0,
            root_block: 0,
            root_crc: 0,
            next_oid: ROOT_OID + 1,
            used_blocks: 0,
            created_ns: now_ns,
            label: name,
            snapshots: Default::default(),
        };
        let mut fs = Self::with(device, Tree::new(), superblock, now_ns);
        let root = Inode { kind: object::DIRECTORY, size: 0, modified_ns: now_ns, created_ns: now_ns, parent: ROOT_OID };
        fs.tree.insert(&mut fs.device, Key::new(ROOT_OID, kind::INODE, 0), root.encode())?;
        fs.changed = true;
        // Both slots are written, so that a stale superblock left on the
        // device by whatever was there before can never be mistaken for ours.
        fs.commit()?;
        fs.changed = true;
        fs.commit()?;
        Ok(fs)
    }

    /// Mount the filesystem on `device`: the valid superblock with the
    /// higher generation, then a walk of the tree to learn what is in use.
    pub fn mount(mut device: D) -> Result<Self, Error> {
        let mut best: Option<Super> = None;
        let mut block = vec![0u8; BLOCK];
        for slot in 0..format::SUPER_SLOTS {
            device.read(slot, &mut block)?;
            if let Some(candidate) = Super::decode(&block) {
                if best.is_none_or(|best| candidate.generation > best.generation) {
                    best = Some(candidate);
                }
            }
        }
        let superblock = best.ok_or(Error::Corrupt)?;
        if superblock.total_blocks > device.blocks() {
            return Err(Error::Corrupt);
        }
        let root = Pointer { block: superblock.root_block, crc: superblock.root_crc };
        let tree = Tree::open(root, superblock.generation);
        let mut fs = Self::with(device, tree, superblock, 0);
        fs.rebuild_allocation()?;
        Ok(fs)
    }

    /// Whether `block` (the first block of a device) holds a NodeFS superblock.
    pub fn probe(first_block: &[u8]) -> bool {
        Super::decode(first_block).is_some()
    }

    fn with(device: D, tree: Tree, superblock: Super, now_ns: u64) -> Self {
        let mut fs = Self {
            device,
            tree,
            superblock,
            space: Space::new(superblock.total_blocks),
            pinned: Space::new(superblock.total_blocks),
            retired: Vec::new(),
            dirty: BTreeMap::new(),
            changed: false,
            now_ns,
            dirty_limit: DIRTY_LIMIT,
        };
        fs.space.mark(0, format::SUPER_SLOTS);
        fs
    }

    /// Mark every block the committed tree and every snapshot reach as in
    /// use, from scratch. Only with nothing waiting to be committed.
    fn rebuild_allocation(&mut self) -> Result<(), Error> {
        let total = self.superblock.total_blocks;
        let mut space = Space::new(total);
        let mut pinned = Space::new(total);
        space.mark(0, format::SUPER_SLOTS);
        for (start, count) in tree_blocks(&mut self.device, &mut self.tree, total)? {
            space.mark(start, count);
        }
        for snapshot in self.superblock.snapshots.iter().filter(|snapshot| snapshot.is_used()) {
            let mut tree = Tree::open(Pointer { block: snapshot.root_block, crc: snapshot.root_crc }, snapshot.generation);
            for (start, count) in tree_blocks(&mut self.device, &mut tree, total)? {
                space.mark(start, count);
                pinned.mark(start, count);
            }
        }
        space.cursor = self.space.cursor;
        self.space = space;
        self.pinned = pinned;
        self.tree.shrink();
        Ok(())
    }

    /// The device.
    pub fn device(&self) -> &D {
        &self.device
    }

    /// Give back the device.
    pub fn into_device(self) -> D {
        self.device
    }

    /// Set the time recorded for creations and modifications from now on,
    /// in ns since the Unix epoch. NodeOS has no wall clock yet, so the fs
    /// service leaves it at 0 ("unknown"); the host tool sets the real time.
    pub fn set_time(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    /// Commit on its own once this many bytes of file data are waiting
    /// (8 MiB unless set), which bounds the memory writes can hold.
    pub fn set_dirty_limit(&mut self, bytes: usize) {
        self.dirty_limit = bytes.max(BLOCK);
    }

    /// The label given to [`NodeFs::format`].
    pub fn label(&self) -> String {
        let end = self.superblock.label.iter().position(|b| *b == 0).unwrap_or(32);
        String::from_utf8_lossy(&self.superblock.label[..end]).into_owned()
    }

    /// `(total, free)` in bytes.
    pub fn usage(&self) -> (u64, u64) {
        let total = self.superblock.total_blocks;
        (total * BLOCK as u64, total.saturating_sub(self.space.used()) * BLOCK as u64)
    }

    /// The commit generation.
    pub fn generation(&self) -> u64 {
        self.superblock.generation
    }

    // -----------------------------------------------------------------------
    // Snapshots
    // -----------------------------------------------------------------------

    /// The snapshots, oldest first.
    pub fn snapshots(&self) -> Vec<SnapshotInfo> {
        let mut list: Vec<SnapshotInfo> = self
            .superblock
            .snapshots
            .iter()
            .filter(|snapshot| snapshot.is_used())
            .map(|snapshot| SnapshotInfo {
                name: String::from_utf8_lossy(snapshot.name()).into_owned(),
                generation: snapshot.generation,
                created_ns: snapshot.created_ns,
            })
            .collect();
        list.sort_by_key(|snapshot| snapshot.generation);
        list
    }

    fn snapshot_slot(&self, name: &str) -> Option<usize> {
        self.superblock.snapshots.iter().position(|snapshot| snapshot.is_used() && snapshot.name() == name.as_bytes())
    }

    /// Keep the filesystem as it is now under `name`: commit, then record
    /// the root in the superblock. It costs one superblock write; blocks
    /// are shared until the live tree changes them.
    pub fn snapshot(&mut self, name: &str) -> Result<(), Error> {
        if name.is_empty() || name.len() > format::MAX_SNAPSHOT_NAME || name.bytes().any(|b| b == 0 || b == b'/') {
            return Err(Error::InvalidName);
        }
        if self.snapshot_slot(name).is_some() {
            return Err(Error::AlreadyExists);
        }
        let slot = self.superblock.snapshots.iter().position(|snapshot| !snapshot.is_used()).ok_or(Error::NoSpace)?;
        self.commit()?;
        let mut stored = [0u8; format::MAX_SNAPSHOT_NAME];
        stored[..name.len()].copy_from_slice(name.as_bytes());
        let snapshot = format::Snapshot {
            root_block: self.superblock.root_block,
            root_crc: self.superblock.root_crc,
            generation: self.superblock.generation,
            created_ns: self.now_ns,
            next_oid: self.superblock.next_oid,
            name: stored,
        };
        self.superblock.snapshots[slot] = snapshot;
        let result = self.commit_superblock();
        if result.is_err() {
            self.superblock.snapshots[slot] = format::Snapshot::default();
            return result;
        }
        // Everything the live tree uses now, the snapshot uses too.
        self.rebuild_allocation()
    }

    /// Forget a snapshot. Blocks only it reached are free afterwards.
    pub fn delete_snapshot(&mut self, name: &str) -> Result<(), Error> {
        let slot = self.snapshot_slot(name).ok_or(Error::NotFound)?;
        self.commit()?;
        let kept = self.superblock.snapshots[slot];
        self.superblock.snapshots[slot] = format::Snapshot::default();
        // Recounted before the superblock is written, so that it records the
        // right number of blocks in use. Nothing allocates before the commit
        // is durable, so no freed block can be written over too early.
        self.rebuild_allocation()?;
        if let Err(error) = self.commit_superblock() {
            self.superblock.snapshots[slot] = kept;
            self.rebuild_allocation()?;
            return Err(error);
        }
        Ok(())
    }

    /// Make a snapshot the live filesystem again. Changes since it was taken
    /// are gone, unless another snapshot holds them; the snapshot itself is
    /// kept, so rolling back is repeatable. Atomic: one superblock write.
    pub fn rollback(&mut self, name: &str) -> Result<(), Error> {
        let slot = self.snapshot_slot(name).ok_or(Error::NotFound)?;
        self.commit()?;
        let snapshot = self.superblock.snapshots[slot];
        let previous = (core::mem::replace(
            &mut self.tree,
            Tree::open(Pointer { block: snapshot.root_block, crc: snapshot.root_crc }, self.superblock.generation),
        ), self.superblock);
        // Object ids are never reused, even ones only the abandoned state had.
        self.superblock.next_oid = self.superblock.next_oid.max(snapshot.next_oid);
        // As in `delete_snapshot`: recount first, then commit.
        self.rebuild_allocation()?;
        if let Err(error) = self.commit_superblock() {
            self.tree = previous.0;
            self.superblock = previous.1;
            self.rebuild_allocation()?;
            return Err(error);
        }
        Ok(())
    }

    /// Commit with nothing changed but the superblock's own fields.
    fn commit_superblock(&mut self) -> Result<(), Error> {
        self.changed = true;
        self.commit()
    }

    // -----------------------------------------------------------------------
    // Commit
    // -----------------------------------------------------------------------

    /// Whether there is anything to commit.
    pub fn is_dirty(&self) -> bool {
        self.changed || !self.dirty.is_empty() || self.tree.is_dirty()
    }

    /// Bytes of file data waiting for a commit.
    pub fn dirty_bytes(&self) -> usize {
        self.dirty.len() * BLOCK
    }

    /// Make everything written so far durable, atomically: write the data
    /// and the changed tree nodes to free blocks, flush, then write the
    /// superblock that points at them to the slot the current one is not in,
    /// and flush again. A crash before the second flush leaves the previous
    /// commit in place; after it, this one.
    pub fn commit(&mut self) -> Result<(), Error> {
        if !self.is_dirty() {
            return Ok(());
        }
        self.write_dirty_data()?;

        let generation = self.superblock.generation + 1;
        self.tree.generation = generation;
        let space = &mut self.space;
        let mut allocate = || space.allocate(1).map(|(block, _)| block);
        let root = self.tree.write(&mut self.device, &mut allocate)?;
        let retired = self.tree.take_retired();
        self.retired.extend(retired);

        self.device.flush()?;
        // Retired blocks a snapshot still reaches stay in use.
        let pinned = &self.pinned;
        self.retired.retain(|block| !pinned.is_used(*block));
        let used = self.space.used();
        let mut next = self.superblock;
        next.generation = generation;
        next.root_block = root.block;
        next.root_crc = root.crc;
        next.used_blocks = used - self.retired.len() as u64;
        self.device.write(generation % format::SUPER_SLOTS, &next.encode())?;
        self.device.flush()?;
        self.superblock = next;

        // Durable: what only the old state used is free now.
        for block in core::mem::take(&mut self.retired) {
            self.space.release(block, 1);
        }
        self.changed = false;
        self.tree.shrink();
        Ok(())
    }

    /// Give every dirty file block a home: runs of consecutive blocks of one
    /// file become contiguous extents where the free space allows.
    fn write_dirty_data(&mut self) -> Result<(), Error> {
        let dirty = core::mem::take(&mut self.dirty);
        let mut run: Vec<(u64, u64, Vec<u8>)> = Vec::new();
        for ((oid, index), data) in dirty {
            if let Some(&(last_oid, last_index, _)) = run.last() {
                let joins = last_oid == oid && last_index + 1 == index && (run.len() as u32) < MAX_EXTENT;
                if !joins {
                    self.write_run(core::mem::take(&mut run))?;
                }
            }
            run.push((oid, index, data));
        }
        self.write_run(run)
    }

    fn write_run(&mut self, run: Vec<(u64, u64, Vec<u8>)>) -> Result<(), Error> {
        let mut at = 0;
        while at < run.len() {
            let (start, count) = self.space.allocate((run.len() - at) as u64)?;
            let piece = &run[at..at + count as usize];
            let mut crcs = Vec::with_capacity(piece.len());
            for (chunk_index, chunk) in piece.chunks(WRITE_CHUNK).enumerate() {
                let mut bytes = Vec::with_capacity(chunk.len() * BLOCK);
                for (_, _, data) in chunk {
                    crcs.push(crc32c(data));
                    bytes.extend_from_slice(data);
                }
                self.device.write(start + (chunk_index * WRITE_CHUNK) as u64, &bytes)?;
            }
            let (oid, first, _) = piece[0];
            self.replace_extents(oid, first, Extent { block: start, crcs })?;
            at += count as usize;
        }
        Ok(())
    }

    /// Make blocks `[first, first + extent.len())` of `oid` be `extent`,
    /// trimming or removing whatever extents covered any of them before.
    fn replace_extents(&mut self, oid: u64, first: u64, extent: Extent) -> Result<(), Error> {
        let end = first + extent.len();
        self.punch(oid, first, end)?;
        self.tree.insert(&mut self.device, Key::new(oid, kind::EXTENT, first), extent.encode())
    }

    /// Remove blocks `[first, end)` of `oid` from its extents, retiring the
    /// physical blocks that only they used.
    fn punch(&mut self, oid: u64, first: u64, end: u64) -> Result<(), Error> {
        let mut overlapping: Vec<(u64, Extent)> = Vec::new();
        if let Some((key, value)) = self.tree.find_le(&mut self.device, Key::new(oid, kind::EXTENT, first))? {
            if key.oid == oid && key.kind == kind::EXTENT {
                let extent = Extent::decode(&value).ok_or(Error::Corrupt)?;
                if key.offset + extent.len() > first {
                    overlapping.push((key.offset, extent));
                }
            }
        }
        let mut cursor = Key::new(oid, kind::EXTENT, first);
        while let Some((key, value)) = self.tree.find_ge(&mut self.device, cursor)? {
            if key.oid != oid || key.kind != kind::EXTENT || key.offset >= end {
                break;
            }
            if overlapping.first().is_none_or(|(start, _)| *start != key.offset) {
                overlapping.push((key.offset, Extent::decode(&value).ok_or(Error::Corrupt)?));
            }
            let Some(next) = key.successor() else { break };
            cursor = next;
        }
        for (start, extent) in overlapping {
            self.tree.remove(&mut self.device, Key::new(oid, kind::EXTENT, start))?;
            let stop = start + extent.len();
            // What survives on either side keeps its blocks and checksums.
            if start < first {
                let keep = (first - start) as usize;
                let left = Extent { block: extent.block, crcs: extent.crcs[..keep].to_vec() };
                self.tree.insert(&mut self.device, Key::new(oid, kind::EXTENT, start), left.encode())?;
            }
            if stop > end {
                let skip = (end - start) as usize;
                let right = Extent { block: extent.block + skip as u64, crcs: extent.crcs[skip..].to_vec() };
                self.tree.insert(&mut self.device, Key::new(oid, kind::EXTENT, end), right.encode())?;
            }
            let gone_from = first.max(start);
            let gone_to = end.min(stop);
            for index in gone_from..gone_to {
                self.retired.push(extent.block + (index - start));
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Objects
    // -----------------------------------------------------------------------

    fn inode(&mut self, oid: u64) -> Result<Inode, Error> {
        let value = self.tree.get(&mut self.device, Key::new(oid, kind::INODE, 0))?.ok_or(Error::NotFound)?;
        Inode::decode(&value).ok_or(Error::Corrupt)
    }

    fn put_inode(&mut self, oid: u64, inode: &Inode) -> Result<(), Error> {
        self.changed = true;
        self.tree.insert(&mut self.device, Key::new(oid, kind::INODE, 0), inode.encode())
    }

    fn stat_of(oid: u64, inode: &Inode) -> Stat {
        Stat {
            oid,
            directory: inode.kind == object::DIRECTORY,
            size: if inode.kind == object::DIRECTORY { 0 } else { inode.size },
            modified_ns: inode.modified_ns,
            created_ns: inode.created_ns,
        }
    }

    /// What object `oid` is.
    pub fn stat(&mut self, oid: u64) -> Result<Stat, Error> {
        let inode = self.inode(oid)?;
        Ok(Self::stat_of(oid, &inode))
    }

    /// The entries filed under one name hash in `dir`.
    fn bucket(&mut self, dir: u64, hash: u64) -> Result<Vec<Dirent>, Error> {
        match self.tree.get(&mut self.device, Key::new(dir, kind::DIRENT, hash))? {
            Some(value) => format::decode_dirents(&value).ok_or(Error::Corrupt),
            None => Ok(Vec::new()),
        }
    }

    fn put_bucket(&mut self, dir: u64, hash: u64, entries: &[Dirent]) -> Result<(), Error> {
        self.changed = true;
        let key = Key::new(dir, kind::DIRENT, hash);
        if entries.is_empty() {
            self.tree.remove(&mut self.device, key).map(|_| ())
        } else {
            self.tree.insert(&mut self.device, key, format::encode_dirents(entries))
        }
    }

    /// The object `name` names in directory `dir`.
    fn find(&mut self, dir: u64, name: &[u8]) -> Result<Option<Dirent>, Error> {
        let entries = self.bucket(dir, format::name_hash(name))?;
        Ok(entries.into_iter().find(|entry| format::same_name(&entry.name, name)))
    }

    /// Resolve `path` (absolute; `.` and `..` allowed) to an object id.
    fn resolve(&mut self, path: &str) -> Result<u64, Error> {
        let mut oid = ROOT_OID;
        for component in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            let inode = self.inode(oid)?;
            if inode.kind != object::DIRECTORY {
                return Err(Error::NotDirectory);
            }
            if component == ".." {
                oid = inode.parent;
                continue;
            }
            oid = self.find(oid, component.as_bytes())?.ok_or(Error::NotFound)?.oid;
        }
        Ok(oid)
    }

    /// Split `path` into its parent directory's id and its last component.
    fn parent_of<'p>(&mut self, path: &'p str) -> Result<(u64, &'p str), Error> {
        let trimmed = path.trim_end_matches('/');
        let (parent, name) = match trimmed.rfind('/') {
            Some(at) => (&trimmed[..at], &trimmed[at + 1..]),
            None => ("", trimmed),
        };
        valid_name(name)?;
        let dir = self.resolve(parent)?;
        if self.inode(dir)?.kind != object::DIRECTORY {
            return Err(Error::NotDirectory);
        }
        Ok((dir, name))
    }

    /// What `path` names.
    pub fn lookup(&mut self, path: &str) -> Result<Stat, Error> {
        let oid = self.resolve(path)?;
        self.stat(oid)
    }

    /// Create an empty file or directory at `path`.
    pub fn create(&mut self, path: &str, directory: bool) -> Result<Stat, Error> {
        let (dir, name) = self.parent_of(path)?;
        let hash = format::name_hash(name.as_bytes());
        let mut entries = self.bucket(dir, hash)?;
        if entries.iter().any(|entry| format::same_name(&entry.name, name.as_bytes())) {
            return Err(Error::AlreadyExists);
        }
        let oid = self.superblock.next_oid;
        self.superblock.next_oid += 1;
        let kind = if directory { object::DIRECTORY } else { object::FILE };
        let inode = Inode { kind, size: 0, modified_ns: self.now_ns, created_ns: self.now_ns, parent: dir };
        self.put_inode(oid, &inode)?;
        entries.push(Dirent { oid, kind, name: name.as_bytes().to_vec() });
        self.put_bucket(dir, hash, &entries)?;
        self.touch_dir(dir)?;
        Ok(Self::stat_of(oid, &inode))
    }

    fn touch_dir(&mut self, dir: u64) -> Result<(), Error> {
        let mut inode = self.inode(dir)?;
        inode.modified_ns = self.now_ns;
        self.put_inode(dir, &inode)
    }

    /// The entries of the directory `oid`, in hash order.
    pub fn list(&mut self, oid: u64) -> Result<Vec<Entry>, Error> {
        if self.inode(oid)?.kind != object::DIRECTORY {
            return Err(Error::NotDirectory);
        }
        let mut out = Vec::new();
        let mut cursor = Key::new(oid, kind::DIRENT, 0);
        while let Some((key, value)) = self.tree.find_ge(&mut self.device, cursor)? {
            if key.oid != oid || key.kind != kind::DIRENT {
                break;
            }
            for entry in format::decode_dirents(&value).ok_or(Error::Corrupt)? {
                let stat = self.stat(entry.oid)?;
                out.push(Entry { name: String::from_utf8_lossy(&entry.name).into_owned(), stat });
            }
            let Some(next) = key.successor() else { break };
            cursor = next;
        }
        Ok(out)
    }

    fn is_empty_dir(&mut self, oid: u64) -> Result<bool, Error> {
        let found = self.tree.find_ge(&mut self.device, Key::new(oid, kind::DIRENT, 0))?;
        Ok(!found.is_some_and(|(key, _)| key.oid == oid && key.kind == kind::DIRENT))
    }

    /// Take `name` out of `dir` without touching the object it names.
    fn detach(&mut self, dir: u64, name: &[u8]) -> Result<Dirent, Error> {
        let hash = format::name_hash(name);
        let mut entries = self.bucket(dir, hash)?;
        let at = entries.iter().position(|entry| format::same_name(&entry.name, name)).ok_or(Error::NotFound)?;
        let entry = entries.remove(at);
        self.put_bucket(dir, hash, &entries)?;
        self.touch_dir(dir)?;
        Ok(entry)
    }

    /// Free an object that no directory names any more: its inode, its
    /// extents and any data not yet committed.
    fn destroy(&mut self, oid: u64) -> Result<(), Error> {
        self.dirty.retain(|(owner, _), _| *owner != oid);
        self.punch(oid, 0, u64::MAX)?;
        self.changed = true;
        self.tree.remove(&mut self.device, Key::new(oid, kind::INODE, 0))?;
        Ok(())
    }

    /// Remove a file, or an empty directory.
    pub fn unlink(&mut self, path: &str) -> Result<(), Error> {
        let (dir, name) = self.parent_of(path)?;
        let target = self.find(dir, name.as_bytes())?.ok_or(Error::NotFound)?;
        if target.kind == object::DIRECTORY && !self.is_empty_dir(target.oid)? {
            return Err(Error::NotEmpty);
        }
        self.detach(dir, name.as_bytes())?;
        self.destroy(target.oid)
    }

    /// Move `from` to `to`, replacing a file (or an empty directory) already
    /// at `to`. Atomic: a commit sees either the old name or the new one.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), Error> {
        let (from_dir, from_name) = self.parent_of(from)?;
        let (to_dir, to_name) = self.parent_of(to)?;
        let moving = self.find(from_dir, from_name.as_bytes())?.ok_or(Error::NotFound)?;
        if moving.kind == object::DIRECTORY {
            // A directory cannot move inside itself.
            let mut ancestor = to_dir;
            loop {
                if ancestor == moving.oid {
                    return Err(Error::InvalidArgument);
                }
                if ancestor == ROOT_OID {
                    break;
                }
                ancestor = self.inode(ancestor)?.parent;
            }
        }
        if let Some(existing) = self.find(to_dir, to_name.as_bytes())? {
            if existing.oid == moving.oid {
                // The same object: at most a change of case in its name.
                self.detach(from_dir, from_name.as_bytes())?;
                return self.attach(to_dir, to_name, &moving);
            }
            match (moving.kind == object::DIRECTORY, existing.kind == object::DIRECTORY) {
                (false, true) => return Err(Error::IsDirectory),
                (true, false) => return Err(Error::NotDirectory),
                (true, true) if !self.is_empty_dir(existing.oid)? => return Err(Error::NotEmpty),
                _ => {}
            }
            self.detach(to_dir, to_name.as_bytes())?;
            self.destroy(existing.oid)?;
        }
        self.detach(from_dir, from_name.as_bytes())?;
        self.attach(to_dir, to_name, &moving)?;
        if moving.kind == object::DIRECTORY && from_dir != to_dir {
            let mut inode = self.inode(moving.oid)?;
            inode.parent = to_dir;
            self.put_inode(moving.oid, &inode)?;
        }
        Ok(())
    }

    fn attach(&mut self, dir: u64, name: &str, entry: &Dirent) -> Result<(), Error> {
        let hash = format::name_hash(name.as_bytes());
        let mut entries = self.bucket(dir, hash)?;
        entries.push(Dirent { oid: entry.oid, kind: entry.kind, name: name.as_bytes().to_vec() });
        self.put_bucket(dir, hash, &entries)?;
        self.touch_dir(dir)
    }

    // -----------------------------------------------------------------------
    // File data
    // -----------------------------------------------------------------------

    fn file(&mut self, oid: u64) -> Result<Inode, Error> {
        let inode = self.inode(oid)?;
        if inode.kind != object::FILE {
            return Err(Error::IsDirectory);
        }
        Ok(inode)
    }

    /// The extent holding block `index` of `oid`, if any.
    fn extent_at(&mut self, oid: u64, index: u64) -> Result<Option<(u64, Extent)>, Error> {
        let Some((key, value)) = self.tree.find_le(&mut self.device, Key::new(oid, kind::EXTENT, index))? else {
            return Ok(None);
        };
        if key.oid != oid || key.kind != kind::EXTENT {
            return Ok(None);
        }
        let extent = Extent::decode(&value).ok_or(Error::Corrupt)?;
        Ok((index < key.offset + extent.len()).then_some((key.offset, extent)))
    }

    /// Block `index` of `oid`, as it stands now: written but uncommitted
    /// data first, then the disk, then zeros (a hole, or past the end).
    fn block(&mut self, oid: u64, index: u64) -> Result<Vec<u8>, Error> {
        if let Some(data) = self.dirty.get(&(oid, index)) {
            return Ok(data.clone());
        }
        let mut data = vec![0u8; BLOCK];
        if let Some((start, extent)) = self.extent_at(oid, index)? {
            let offset = (index - start) as usize;
            self.device.read(extent.block + offset as u64, &mut data)?;
            if crc32c(&data) != extent.crcs[offset] {
                return Err(Error::Corrupt);
            }
        }
        Ok(data)
    }

    /// Read from `offset` into `out`; returns how many bytes there were.
    pub fn read(&mut self, oid: u64, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let size = self.file(oid)?.size;
        if offset >= size {
            return Ok(0);
        }
        let length = out.len().min((size - offset) as usize);
        let mut done = 0;
        while done < length {
            let at = offset + done as u64;
            let index = at / BLOCK as u64;
            let within = (at % BLOCK as u64) as usize;
            // The fast path: a run of committed blocks in one extent, read
            // with one device request and checked block by block.
            if within == 0 && !self.dirty.contains_key(&(oid, index)) {
                let blocks_left = (length - done) / BLOCK;
                if blocks_left > 1 {
                    if let Some((start, extent)) = self.extent_at(oid, index)? {
                        let first = (index - start) as usize;
                        let mut count = (extent.len() as usize - first).min(blocks_left).min(16);
                        // Stop before any block with uncommitted data.
                        if let Some(dirty) = (1..count).find(|i| self.dirty.contains_key(&(oid, index + *i as u64))) {
                            count = dirty;
                        }
                        let region = &mut out[done..done + count * BLOCK];
                        self.device.read(extent.block + first as u64, region)?;
                        for (i, chunk) in region.chunks_exact(BLOCK).enumerate() {
                            if crc32c(chunk) != extent.crcs[first + i] {
                                return Err(Error::Corrupt);
                            }
                        }
                        done += count * BLOCK;
                        continue;
                    }
                }
            }
            let data = self.block(oid, index)?;
            let take = (BLOCK - within).min(length - done);
            out[done..done + take].copy_from_slice(&data[within..within + take]);
            done += take;
        }
        Ok(length)
    }

    /// Write `data` at `offset`, growing the file if it ends past the end.
    /// The data is held until the next commit, which happens on its own once
    /// enough has accumulated.
    pub fn write(&mut self, oid: u64, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let mut inode = self.file(oid)?;
        let end = offset.checked_add(data.len() as u64).ok_or(Error::InvalidArgument)?;
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let index = at / BLOCK as u64;
            let within = (at % BLOCK as u64) as usize;
            let take = (BLOCK - within).min(data.len() - done);
            let mut block = if take == BLOCK && !self.dirty.contains_key(&(oid, index)) {
                vec![0u8; BLOCK]
            } else {
                self.block(oid, index)?
            };
            block[within..within + take].copy_from_slice(&data[done..done + take]);
            self.dirty.insert((oid, index), block);
            done += take;
        }
        if end > inode.size {
            inode.size = end;
        }
        inode.modified_ns = self.now_ns;
        self.put_inode(oid, &inode)?;
        if self.dirty_bytes() >= self.dirty_limit {
            self.commit()?;
        }
        Ok(data.len())
    }

    /// Set the file's size, dropping what lies past a smaller one (and
    /// zeroing the rest of its last block, so a later extension reads
    /// zeros) or reading as zeros up to a larger one.
    pub fn truncate(&mut self, oid: u64, size: u64) -> Result<(), Error> {
        let mut inode = self.file(oid)?;
        if size < inode.size {
            let keep = size.div_ceil(BLOCK as u64);
            self.dirty.retain(|(owner, index), _| *owner != oid || *index < keep);
            self.punch(oid, keep, u64::MAX)?;
            let within = (size % BLOCK as u64) as usize;
            if within != 0 {
                let index = size / BLOCK as u64;
                let mut block = self.block(oid, index)?;
                block[within..].fill(0);
                self.dirty.insert((oid, index), block);
            }
        }
        inode.size = size;
        inode.modified_ns = self.now_ns;
        self.put_inode(oid, &inode)
    }

    // -----------------------------------------------------------------------
    // Checking
    // -----------------------------------------------------------------------

    /// Check the whole filesystem: every node's and (with `data`) every data
    /// block's checksum, the tree's order, that every directory entry names
    /// an object of the right kind, that every object is named exactly once,
    /// that no block is used twice, and that extents stay inside their file.
    /// Commits first, so it checks what is on the disk.
    pub fn check(&mut self, data: bool) -> Result<Report, Error> {
        self.commit()?;
        let mut report = Report::default();
        let mut inodes: BTreeMap<u64, Inode> = BTreeMap::new();
        let mut names: BTreeMap<u64, Vec<(u64, u8)>> = BTreeMap::new(); // child -> (dir, kind)
        let mut extents: Vec<(u64, u64, Extent)> = Vec::new();
        let mut blocks: Vec<(u64, u64)> = vec![(0, format::SUPER_SLOTS)];
        let mut problems: Vec<String> = Vec::new();
        let walked = self.tree.walk(&mut self.device, &mut |visit| {
            match visit {
                Visit::Node(block) => blocks.push((block, 1)),
                Visit::Item(key, value) => match key.kind {
                    kind::INODE => match Inode::decode(value) {
                        Some(inode) => {
                            inodes.insert(key.oid, inode);
                        }
                        None => problems.push(alloc::format!("object {}: malformed inode", key.oid)),
                    },
                    kind::DIRENT => match format::decode_dirents(value) {
                        Some(entries) => {
                            for entry in entries {
                                if format::name_hash(&entry.name) != key.offset {
                                    problems.push(alloc::format!("directory {}: entry filed under the wrong hash", key.oid));
                                }
                                names.entry(entry.oid).or_default().push((key.oid, entry.kind));
                            }
                        }
                        None => problems.push(alloc::format!("directory {}: malformed entries", key.oid)),
                    },
                    kind::EXTENT => match Extent::decode(value) {
                        Some(extent) => {
                            blocks.push((extent.block, extent.len()));
                            extents.push((key.oid, key.offset, extent));
                        }
                        None => problems.push(alloc::format!("object {}: malformed extent", key.oid)),
                    },
                    other => problems.push(alloc::format!("object {}: unknown item kind {other}", key.oid)),
                },
            }
            Ok(())
        });
        if let Err(error) = walked {
            report.problems.push(alloc::format!("the tree is unreadable: {error:?}"));
            return Ok(report);
        }
        report.problems.append(&mut problems);

        // Blocks: inside the device, and never claimed twice.
        blocks.sort_unstable();
        let total = self.superblock.total_blocks;
        let mut last_end = 0;
        for (start, count) in &blocks {
            if start.checked_add(*count).is_none_or(|end| end > total) {
                report.problems.push(alloc::format!("blocks {start}+{count} are past the end of the device"));
            }
            if *start < last_end {
                report.problems.push(alloc::format!("block {start} is used twice"));
            }
            last_end = last_end.max(start + count);
        }
        // Snapshots share blocks with the live tree and with each other; what
        // is in use is the union. Each snapshot's tree must still read back.
        let mut union = Space::new(total);
        for (start, count) in &blocks {
            if start.checked_add(*count).is_some_and(|end| end <= total) {
                union.mark(*start, *count);
            }
        }
        for snapshot in self.superblock.snapshots.iter().filter(|snapshot| snapshot.is_used()) {
            let mut tree = Tree::open(Pointer { block: snapshot.root_block, crc: snapshot.root_crc }, snapshot.generation);
            match tree_blocks(&mut self.device, &mut tree, total) {
                Ok(list) => {
                    for (start, count) in list {
                        union.mark(start, count);
                    }
                }
                Err(error) => report.problems.push(alloc::format!(
                    "snapshot {} is unreadable: {error:?}",
                    String::from_utf8_lossy(snapshot.name())
                )),
            }
        }
        report.used_blocks = union.used();

        // Names and objects.
        for (oid, inode) in &inodes {
            let named = names.get(oid).map_or(0, |list| list.len());
            match (*oid == ROOT_OID, named) {
                (true, 0) | (false, 1) => {}
                (true, _) => report.problems.push(String::from("the root directory is named by an entry")),
                (false, 0) => report.problems.push(alloc::format!("object {oid} is not in any directory")),
                (false, _) => report.problems.push(alloc::format!("object {oid} is in {named} directories")),
            }
            if let Some(list) = names.get(oid) {
                for (dir, kind) in list {
                    if *kind != inode.kind {
                        report.problems.push(alloc::format!("object {oid}: entry in {dir} has the wrong type"));
                    }
                    if inode.kind == object::DIRECTORY && inode.parent != *dir {
                        report.problems.push(alloc::format!("directory {oid}: parent is {}, but it is in {dir}", inode.parent));
                    }
                }
            }
            if inode.kind == object::DIRECTORY {
                report.directories += 1;
            } else {
                report.files += 1;
            }
            if *oid >= self.superblock.next_oid {
                report.problems.push(alloc::format!("object {oid} is past the next id {}", self.superblock.next_oid));
            }
        }
        for (child, list) in &names {
            for (dir, _) in list {
                if !inodes.contains_key(child) {
                    report.problems.push(alloc::format!("directory {dir} names missing object {child}"));
                }
                if inodes.get(dir).is_none_or(|inode| inode.kind != object::DIRECTORY) {
                    report.problems.push(alloc::format!("object {child} is named by {dir}, which is not a directory"));
                }
            }
        }
        if !inodes.get(&ROOT_OID).is_some_and(|inode| inode.kind == object::DIRECTORY) {
            report.problems.push(String::from("there is no root directory"));
        }

        // Extents: owned by a file, inside its size, not overlapping.
        extents.sort_by_key(|(oid, start, _)| (*oid, *start));
        let mut previous: Option<(u64, u64)> = None;
        for (oid, start, extent) in &extents {
            match inodes.get(oid) {
                Some(inode) if inode.kind == object::FILE => {
                    if start + extent.len() > inode.size.div_ceil(BLOCK as u64) {
                        report.problems.push(alloc::format!("object {oid}: extent at block {start} runs past the end"));
                    }
                }
                _ => report.problems.push(alloc::format!("extent at block {start} belongs to {oid}, which is not a file")),
            }
            if let Some((last_oid, last_end)) = previous {
                if last_oid == *oid && *start < last_end {
                    report.problems.push(alloc::format!("object {oid}: extents overlap at block {start}"));
                }
            }
            previous = Some((*oid, start + extent.len()));
            if data {
                let mut bytes = vec![0u8; BLOCK];
                for (i, crc) in extent.crcs.iter().enumerate() {
                    self.device.read(extent.block + i as u64, &mut bytes)?;
                    if crc32c(&bytes) != *crc {
                        report.problems.push(alloc::format!("object {oid}: block {} fails its checksum", start + i as u64));
                    }
                }
            }
        }
        if report.used_blocks != self.superblock.used_blocks {
            report.problems.push(alloc::format!(
                "the superblock counts {} blocks in use, the tree {}",
                self.superblock.used_blocks, report.used_blocks
            ));
        }
        self.tree.shrink();
        Ok(report)
    }
}

/// Which blocks are in use: one bit per block, set for the committed state
/// and for anything the pending commit has allocated.
struct Space {
    used: Vec<u64>,
    total: u64,
    /// Where the next search starts, so that consecutive allocations land
    /// next to each other.
    cursor: u64,
}

impl Space {
    fn new(total: u64) -> Self {
        Self { used: vec![0; total.div_ceil(64) as usize], total, cursor: format::SUPER_SLOTS }
    }

    fn is_used(&self, block: u64) -> bool {
        self.used[(block / 64) as usize] & (1 << (block % 64)) != 0
    }

    fn mark(&mut self, start: u64, count: u64) {
        for block in start..start + count {
            self.used[(block / 64) as usize] |= 1 << (block % 64);
        }
    }

    fn release(&mut self, start: u64, count: u64) {
        for block in start..start + count {
            self.used[(block / 64) as usize] &= !(1 << (block % 64));
        }
    }

    fn used(&self) -> u64 {
        self.used.iter().map(|word| word.count_ones() as u64).sum()
    }

    /// Up to `want` contiguous free blocks: the first free run at or after
    /// the cursor, wrapping once. Returns `(start, count)`, `count >= 1`.
    fn allocate(&mut self, want: u64) -> Result<(u64, u64), Error> {
        let span = self.total - format::SUPER_SLOTS;
        for step in 0..span {
            let block = format::SUPER_SLOTS + (self.cursor - format::SUPER_SLOTS + step) % span;
            if self.is_used(block) {
                continue;
            }
            let mut count = 1;
            while count < want && block + count < self.total && !self.is_used(block + count) {
                count += 1;
            }
            self.mark(block, count);
            self.cursor = if block + count >= self.total { format::SUPER_SLOTS } else { block + count };
            return Ok((block, count));
        }
        Err(Error::NoSpace)
    }
}

/// Every block a tree reaches: its nodes and its file extents, each checked
/// to lie inside the device.
fn tree_blocks(device: &mut dyn BlockDevice, tree: &mut Tree, total: u64) -> Result<Vec<(u64, u64)>, Error> {
    let mut blocks: Vec<(u64, u64)> = Vec::new();
    tree.walk(device, &mut |visit| {
        match visit {
            Visit::Node(block) => blocks.push((block, 1)),
            Visit::Item(key, value) if key.kind == kind::EXTENT => {
                let extent = Extent::decode(value).ok_or(Error::Corrupt)?;
                blocks.push((extent.block, extent.len()));
            }
            Visit::Item(..) => {}
        }
        Ok(())
    })?;
    for (start, count) in &blocks {
        if *start < format::SUPER_SLOTS || start.checked_add(*count).is_none_or(|end| end > total) {
            return Err(Error::Corrupt);
        }
    }
    Ok(blocks)
}

/// Whether `name` can be stored as one path component.
fn valid_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name == "." || name == ".." || name.len() > format::MAX_NAME || name.bytes().any(|b| b == 0 || b == b'/') {
        return Err(Error::InvalidName);
    }
    Ok(())
}
