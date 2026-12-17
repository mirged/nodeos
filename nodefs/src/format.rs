//! The on-disk format: every byte NodeFS writes, and nothing else.
//!
//! ```text
//!   block 0, 1   superblocks, written alternately; the valid one with the
//!                higher generation is the filesystem
//!   block 2...   tree nodes and file data, in any order
//! ```
//!
//! Everything is little-endian and every structure has a fixed layout, set
//! down here once. A block is 4 KiB.

use alloc::vec::Vec;

use crate::crc::crc32c;

/// Bytes in a block: the unit of allocation, of checksumming and of I/O.
pub const BLOCK: usize = 4096;

/// The first eight bytes of a superblock.
pub const SUPER_MAGIC: [u8; 8] = *b"NODEFS\0\x01";
/// The first four bytes of a tree node.
pub const NODE_MAGIC: [u8; 4] = *b"NDTN";
/// Format version this code writes when there are no snapshots.
pub const VERSION: u32 = 1;
/// Format version written when the superblock holds snapshots. Code that
/// knows only version 1 would not see them, and would free their blocks, so
/// it must refuse such a disk; it does, because it checks the version.
pub const VERSION_SNAPSHOTS: u32 = 2;

/// Snapshots a superblock can hold.
pub const MAX_SNAPSHOTS: usize = 16;
/// Longest snapshot name, in bytes.
pub const MAX_SNAPSHOT_NAME: usize = 24;
/// Where the snapshot table starts in the superblock, and the size of an entry.
const SNAPSHOT_TABLE: usize = 128;
const SNAPSHOT_ENTRY: usize = 64;

/// Superblock slots: blocks 0 and 1.
pub const SUPER_SLOTS: u64 = 2;
/// The root directory's object id. Ids below it are never handed out.
pub const ROOT_OID: u64 = 1;

/// Largest extent, in blocks. An extent carries one checksum per block, so
/// this bounds the size of its value in a tree leaf (12 + 4 * 64 bytes).
pub const MAX_EXTENT: u32 = 64;
/// Largest value a leaf item may carry; big enough for a full extent or a
/// directory entry with a 255-byte name, small enough that splitting a leaf
/// always produces two that fit.
pub const MAX_VALUE: usize = 1024;
/// Longest name, in bytes.
pub const MAX_NAME: usize = 255;

/// What an item in the tree describes.
pub mod kind {
    /// An object: its type, size and times. Key offset is 0.
    pub const INODE: u8 = 1;
    /// Directory entries whose names hash to the key offset.
    pub const DIRENT: u8 = 2;
    /// File data: blocks starting at the key offset (a block index).
    pub const EXTENT: u8 = 3;
}

/// Object types, as an inode and a directory entry record them.
pub mod object {
    /// A regular file.
    pub const FILE: u8 = 1;
    /// A directory.
    pub const DIRECTORY: u8 = 2;
}

/// A tree key. Items sort by object, then kind, then offset, so everything
/// about one object -- its inode, its entries or its extents -- is adjacent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// The object the item belongs to.
    pub oid: u64,
    /// One of [`kind`].
    pub kind: u8,
    /// Kind-specific: 0, a name hash, or a block index.
    pub offset: u64,
}

impl Key {
    /// Encoded size.
    pub const SIZE: usize = 17;

    /// A key.
    pub const fn new(oid: u64, kind: u8, offset: u64) -> Self {
        Self { oid, kind, offset }
    }

    /// The smallest key after this one.
    pub fn successor(self) -> Option<Self> {
        if let Some(offset) = self.offset.checked_add(1) {
            return Some(Self { offset, ..self });
        }
        if let Some(kind) = self.kind.checked_add(1) {
            return Some(Self { oid: self.oid, kind, offset: 0 });
        }
        self.oid.checked_add(1).map(|oid| Self { oid, kind: 0, offset: 0 })
    }

    fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.oid.to_le_bytes());
        out.push(self.kind);
        out.extend_from_slice(&self.offset.to_le_bytes());
    }

    fn get(bytes: &[u8]) -> Self {
        Self { oid: u64_at(bytes, 0), kind: bytes[8], offset: u64_at(bytes, 9) }
    }
}

/// The superblock: where the tree is and what has been allocated from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Super {
    /// Blocks on the device this filesystem may use.
    pub total_blocks: u64,
    /// Incremented by every commit; the higher of the two slots wins.
    pub generation: u64,
    /// The root node's block.
    pub root_block: u64,
    /// The root node's checksum.
    pub root_crc: u32,
    /// The next object id to hand out.
    pub next_oid: u64,
    /// Blocks in use when this superblock was written, for `statfs` and fsck.
    pub used_blocks: u64,
    /// When the filesystem was made, in nanoseconds since the Unix epoch, or 0.
    pub created_ns: u64,
    /// A name, NUL-padded.
    pub label: [u8; 32],
    /// Kept roots: earlier states of the whole tree, whose blocks stay in use.
    pub snapshots: [Snapshot; MAX_SNAPSHOTS],
}

/// An entry in the superblock's snapshot table. `root_block` 0 is an empty
/// slot (block 0 is a superblock, never a node).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The root node of the tree as it was.
    pub root_block: u64,
    /// That node's checksum.
    pub root_crc: u32,
    /// The commit generation it was taken at.
    pub generation: u64,
    /// When it was taken, in ns since the Unix epoch, or 0.
    pub created_ns: u64,
    /// The next object id at the time.
    pub next_oid: u64,
    /// A name, NUL-padded.
    pub name: [u8; MAX_SNAPSHOT_NAME],
}

impl Snapshot {
    /// Whether this slot holds a snapshot.
    pub fn is_used(&self) -> bool {
        self.root_block != 0
    }

    /// The name, without padding.
    pub fn name(&self) -> &[u8] {
        let end = self.name.iter().position(|b| *b == 0).unwrap_or(MAX_SNAPSHOT_NAME);
        &self.name[..end]
    }

    fn encode(&self, out: &mut [u8]) {
        out[0..8].copy_from_slice(&self.root_block.to_le_bytes());
        out[8..12].copy_from_slice(&self.root_crc.to_le_bytes());
        out[16..24].copy_from_slice(&self.generation.to_le_bytes());
        out[24..32].copy_from_slice(&self.created_ns.to_le_bytes());
        out[32..40].copy_from_slice(&self.next_oid.to_le_bytes());
        out[40..64].copy_from_slice(&self.name);
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut name = [0; MAX_SNAPSHOT_NAME];
        name.copy_from_slice(&bytes[40..64]);
        Self {
            root_block: u64_at(bytes, 0),
            root_crc: u32_at(bytes, 8),
            generation: u64_at(bytes, 16),
            created_ns: u64_at(bytes, 24),
            next_oid: u64_at(bytes, 32),
            name,
        }
    }
}

impl Super {
    /// Encode into a whole block, checksum last.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BLOCK);
        out.extend_from_slice(&SUPER_MAGIC);
        let version = if self.snapshots.iter().any(Snapshot::is_used) { VERSION_SNAPSHOTS } else { VERSION };
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        for value in [self.total_blocks, self.generation, self.root_block] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.root_crc.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        for value in [self.next_oid, self.used_blocks, self.created_ns] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.label);
        out.resize(BLOCK - 4, 0);
        for (index, snapshot) in self.snapshots.iter().enumerate() {
            let at = SNAPSHOT_TABLE + index * SNAPSHOT_ENTRY;
            snapshot.encode(&mut out[at..at + SNAPSHOT_ENTRY]);
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode a block, or `None` if it is not a valid superblock: wrong
    /// magic, an unknown version, or a checksum that does not match (a
    /// superblock torn by a crash mid-write reads as absent, and the other
    /// slot is used).
    pub fn decode(block: &[u8]) -> Option<Self> {
        if block.len() != BLOCK || block[..8] != SUPER_MAGIC {
            return None;
        }
        let version = u32_at(block, 8);
        if !(version == VERSION || version == VERSION_SNAPSHOTS) || u32_at(block, 12) as usize != BLOCK {
            return None;
        }
        if crc32c(&block[..BLOCK - 4]) != u32_at(block, BLOCK - 4) {
            return None;
        }
        let mut label = [0; 32];
        label.copy_from_slice(&block[72..104]);
        Some(Self {
            total_blocks: u64_at(block, 16),
            generation: u64_at(block, 24),
            root_block: u64_at(block, 32),
            root_crc: u32_at(block, 40),
            next_oid: u64_at(block, 48),
            used_blocks: u64_at(block, 56),
            created_ns: u64_at(block, 64),
            label,
            snapshots: core::array::from_fn(|index| {
                let at = SNAPSHOT_TABLE + index * SNAPSHOT_ENTRY;
                Snapshot::decode(&block[at..at + SNAPSHOT_ENTRY])
            }),
        })
    }
}

/// A pointer from an internal node to a child: the block, and the checksum
/// the child must have. Checking it on every read catches a child that was
/// corrupted, and one that was never written -- a stale block from before a
/// crash has the wrong checksum -- at the point of use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    /// The child's block.
    pub block: u64,
    /// CRC-32C of the child's block.
    pub crc: u32,
}

/// A decoded tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Level 0: items.
    Leaf(Vec<(Key, Vec<u8>)>),
    /// Level 1 and up: children, each with the smallest key it may hold.
    /// The first key is not consulted (everything below the second key
    /// belongs to the first child).
    Internal(Vec<(Key, Pointer)>),
}

/// Node header: magic, level, pad, count, generation.
const NODE_HEADER: usize = 16;
/// Bytes one internal entry takes.
const INTERNAL_ENTRY: usize = Key::SIZE + 8 + 4;
/// Bytes one leaf item takes besides its value.
const LEAF_ENTRY: usize = Key::SIZE + 2;

/// Encoded size of a leaf with these items.
pub fn leaf_size(items: &[(Key, Vec<u8>)]) -> usize {
    NODE_HEADER + items.iter().map(|(_, value)| LEAF_ENTRY + value.len()).sum::<usize>()
}

/// Encoded size of an internal node with `count` children.
pub fn internal_size(count: usize) -> usize {
    NODE_HEADER + count * INTERNAL_ENTRY
}

/// Encode a node into a block. The caller has kept it within [`BLOCK`].
pub fn encode_node(level: u8, generation: u64, body: &Body) -> Vec<u8> {
    let mut out = Vec::with_capacity(BLOCK);
    out.extend_from_slice(&NODE_MAGIC);
    out.push(level);
    out.push(0);
    let count = match body {
        Body::Leaf(items) => items.len(),
        Body::Internal(children) => children.len(),
    };
    out.extend_from_slice(&(count as u16).to_le_bytes());
    out.extend_from_slice(&generation.to_le_bytes());
    match body {
        Body::Leaf(items) => {
            for (key, value) in items {
                key.put(&mut out);
                out.extend_from_slice(&(value.len() as u16).to_le_bytes());
                out.extend_from_slice(value);
            }
        }
        Body::Internal(children) => {
            for (key, pointer) in children {
                key.put(&mut out);
                out.extend_from_slice(&pointer.block.to_le_bytes());
                out.extend_from_slice(&pointer.crc.to_le_bytes());
            }
        }
    }
    assert!(out.len() <= BLOCK, "node overflow: {} bytes", out.len());
    out.resize(BLOCK, 0);
    out
}

/// Decode a node block, checking that it is structurally sound: the magic,
/// that every entry lies inside the block, and that keys strictly ascend.
pub fn decode_node(block: &[u8]) -> Option<(u8, Body)> {
    if block.len() != BLOCK || block[..4] != NODE_MAGIC {
        return None;
    }
    let level = block[4];
    let count = u16_at(block, 6) as usize;
    let mut at = NODE_HEADER;
    let body = if level == 0 {
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            if at + LEAF_ENTRY > BLOCK {
                return None;
            }
            let key = Key::get(&block[at..]);
            let len = u16_at(block, at + Key::SIZE) as usize;
            at += LEAF_ENTRY;
            if at + len > BLOCK || len > MAX_VALUE {
                return None;
            }
            items.push((key, block[at..at + len].to_vec()));
            at += len;
        }
        if items.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return None;
        }
        Body::Leaf(items)
    } else {
        if count == 0 || internal_size(count) > BLOCK {
            return None;
        }
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            let key = Key::get(&block[at..]);
            let pointer = Pointer { block: u64_at(block, at + Key::SIZE), crc: u32_at(block, at + Key::SIZE + 8) };
            children.push((key, pointer));
            at += INTERNAL_ENTRY;
        }
        if children.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return None;
        }
        Body::Internal(children)
    };
    Some((level, body))
}

/// An inode: what an object is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    /// One of [`object`].
    pub kind: u8,
    /// Size in bytes (files); entry count is not kept for directories.
    pub size: u64,
    /// Last modification, nanoseconds since the Unix epoch, or 0 if unknown.
    pub modified_ns: u64,
    /// Creation, likewise.
    pub created_ns: u64,
    /// The directory this one is in (directories only; the root names itself).
    pub parent: u64,
}

impl Inode {
    /// Encoded size.
    pub const SIZE: usize = 40;

    /// Encode as an item value.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.push(self.kind);
        out.extend_from_slice(&[0; 7]);
        for value in [self.size, self.modified_ns, self.created_ns, self.parent] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    /// Decode an item value.
    pub fn decode(value: &[u8]) -> Option<Self> {
        if value.len() != Self::SIZE || !matches!(value[0], object::FILE | object::DIRECTORY) {
            return None;
        }
        Some(Self {
            kind: value[0],
            size: u64_at(value, 8),
            modified_ns: u64_at(value, 16),
            created_ns: u64_at(value, 24),
            parent: u64_at(value, 32),
        })
    }
}

/// One name in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirent {
    /// The object it names.
    pub oid: u64,
    /// One of [`object`], so a listing need not read every inode.
    pub kind: u8,
    /// The name as it was created (lookups ignore ASCII case).
    pub name: Vec<u8>,
}

/// Encode the entries that share one name hash.
pub fn encode_dirents(entries: &[Dirent]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(&entry.oid.to_le_bytes());
        out.push(entry.kind);
        out.push(entry.name.len() as u8);
        out.extend_from_slice(&entry.name);
    }
    out
}

/// Decode a [`kind::DIRENT`] value.
pub fn decode_dirents(value: &[u8]) -> Option<Vec<Dirent>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < value.len() {
        if at + 10 > value.len() {
            return None;
        }
        let oid = u64_at(value, at);
        let kind = value[at + 8];
        let len = value[at + 9] as usize;
        at += 10;
        if len == 0 || at + len > value.len() {
            return None;
        }
        out.push(Dirent { oid, kind, name: value[at..at + len].to_vec() });
        at += len;
    }
    Some(out)
}

/// A run of file blocks: where they are and what each must checksum to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extent {
    /// First physical block.
    pub block: u64,
    /// CRC-32C of each block, in order; the length is the extent's length.
    pub crcs: Vec<u32>,
}

impl Extent {
    /// Blocks covered.
    pub fn len(&self) -> u64 {
        self.crcs.len() as u64
    }

    /// Whether it covers nothing (never stored).
    pub fn is_empty(&self) -> bool {
        self.crcs.is_empty()
    }

    /// Encode as an item value.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + 4 * self.crcs.len());
        out.extend_from_slice(&self.block.to_le_bytes());
        out.extend_from_slice(&(self.crcs.len() as u32).to_le_bytes());
        for crc in &self.crcs {
            out.extend_from_slice(&crc.to_le_bytes());
        }
        out
    }

    /// Decode an item value.
    pub fn decode(value: &[u8]) -> Option<Self> {
        if value.len() < 12 {
            return None;
        }
        let count = u32_at(value, 8) as usize;
        if count == 0 || count > MAX_EXTENT as usize || value.len() != 12 + 4 * count {
            return None;
        }
        Some(Self { block: u64_at(value, 0), crcs: (0..count).map(|i| u32_at(value, 12 + 4 * i)).collect() })
    }
}

/// The hash a directory entry is filed under: FNV-1a over the name with
/// ASCII letters folded to lower case, so that lookups ignore case.
pub fn name_hash(name: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name {
        hash ^= byte.to_ascii_lowercase() as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Whether two names are the same name: equal ignoring ASCII case.
pub fn same_name(left: &[u8], right: &[u8]) -> bool {
    left.eq_ignore_ascii_case(right)
}

pub(crate) fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub(crate) fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
