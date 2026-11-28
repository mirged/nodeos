//! The copy-on-write B+tree every piece of metadata lives in.
//!
//! Nodes are read lazily into an arena. A node that has been changed since
//! it was read has no disk location: the block it came from is *retired*
//! (to be freed once the next commit is durable) and the node gets a new
//! block when [`Tree::write`] runs. Because changing a node changes the
//! pointer to it, every change dirties the whole path to the root -- which is
//! what copy-on-write means, and why a crash between commits can never leave
//! the committed tree half-updated: nothing it points at is ever written.
//!
//! Deletion does not rebalance. A node that empties is removed from its
//! parent and a root with one child is replaced by it, but nodes are never
//! merged; an underfull node costs a block, not correctness.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::format::{self, Body, Key, Pointer, BLOCK};
use crate::{BlockDevice, Error};

#[derive(Clone, Copy, Debug)]
enum Child {
    Disk(Pointer),
    Mem(usize),
}

struct Node {
    level: u8,
    items: Vec<(Key, Vec<u8>)>,
    children: Vec<(Key, Child)>,
    /// Where this node is on disk while it is unchanged; `None` once dirty.
    disk: Option<Pointer>,
}

impl Node {
    fn empty(level: u8) -> Self {
        Self { level, items: Vec::new(), children: Vec::new(), disk: None }
    }

    fn is_empty(&self) -> bool {
        if self.level == 0 {
            self.items.is_empty()
        } else {
            self.children.is_empty()
        }
    }

    /// The child a key belongs to: the last whose separator is at or below
    /// it, or the first.
    fn slot_for(&self, key: Key) -> usize {
        self.children.partition_point(|(separator, _)| *separator <= key).saturating_sub(1)
    }
}

/// Nodes kept in memory before the cache is dropped after a commit.
const CACHE_NODES: usize = 4096;

/// What [`Tree::walk`] reports.
pub enum Visit<'a> {
    /// A node, at this block.
    Node(u64),
    /// A leaf item.
    Item(Key, &'a [u8]),
}

/// The tree.
pub struct Tree {
    nodes: Vec<Node>,
    root: Child,
    /// Blocks of nodes replaced since the last commit.
    retired: Vec<u64>,
    /// Stamped into nodes as they are written.
    pub generation: u64,
}

impl Tree {
    /// A new, empty tree, entirely in memory.
    pub fn new() -> Self {
        Self { nodes: vec![Node::empty(0)], root: Child::Mem(0), retired: Vec::new(), generation: 0 }
    }

    /// The tree whose root is at `root`.
    pub fn open(root: Pointer, generation: u64) -> Self {
        Self { nodes: Vec::new(), root: Child::Disk(root), retired: Vec::new(), generation }
    }

    /// Whether anything has changed since the last [`Tree::write`].
    pub fn is_dirty(&self) -> bool {
        match self.root {
            Child::Disk(_) => false,
            Child::Mem(index) => self.nodes[index].disk.is_none(),
        }
    }

    /// Blocks retired since the last call, now the caller's to free once the
    /// commit that replaced them is durable.
    pub fn take_retired(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.retired)
    }

    fn read_node(&mut self, device: &mut dyn BlockDevice, pointer: Pointer) -> Result<usize, Error> {
        let mut block = vec![0u8; BLOCK];
        device.read(pointer.block, &mut block)?;
        if crc32c(&block) != pointer.crc {
            return Err(Error::Corrupt);
        }
        let (level, body) = format::decode_node(&block).ok_or(Error::Corrupt)?;
        let mut node = Node::empty(level);
        node.disk = Some(pointer);
        match body {
            Body::Leaf(items) => node.items = items,
            Body::Internal(children) => {
                node.children = children.into_iter().map(|(key, pointer)| (key, Child::Disk(pointer))).collect();
            }
        }
        self.nodes.push(node);
        Ok(self.nodes.len() - 1)
    }

    fn root_index(&mut self, device: &mut dyn BlockDevice) -> Result<usize, Error> {
        match self.root {
            Child::Mem(index) => Ok(index),
            Child::Disk(pointer) => {
                let index = self.read_node(device, pointer)?;
                self.root = Child::Mem(index);
                Ok(index)
            }
        }
    }

    fn child(&mut self, device: &mut dyn BlockDevice, parent: usize, slot: usize) -> Result<usize, Error> {
        match self.nodes[parent].children[slot].1 {
            Child::Mem(index) => Ok(index),
            Child::Disk(pointer) => {
                let index = self.read_node(device, pointer)?;
                self.nodes[parent].children[slot].1 = Child::Mem(index);
                Ok(index)
            }
        }
    }

    /// Mark a node changed, retiring the block it was read from.
    fn touch(&mut self, index: usize) {
        if let Some(pointer) = self.nodes[index].disk.take() {
            self.retired.push(pointer.block);
        }
    }

    /// The value at `key`.
    pub fn get(&mut self, device: &mut dyn BlockDevice, key: Key) -> Result<Option<Vec<u8>>, Error> {
        let mut index = self.root_index(device)?;
        while self.nodes[index].level > 0 {
            let slot = self.nodes[index].slot_for(key);
            index = self.child(device, index, slot)?;
        }
        let items = &self.nodes[index].items;
        Ok(items.binary_search_by(|(k, _)| k.cmp(&key)).ok().map(|at| items[at].1.clone()))
    }

    /// The first item at or after `key`.
    pub fn find_ge(&mut self, device: &mut dyn BlockDevice, key: Key) -> Result<Option<(Key, Vec<u8>)>, Error> {
        let root = self.root_index(device)?;
        self.ge(device, root, key)
    }

    fn ge(&mut self, device: &mut dyn BlockDevice, index: usize, key: Key) -> Result<Option<(Key, Vec<u8>)>, Error> {
        if self.nodes[index].level == 0 {
            let items = &self.nodes[index].items;
            let at = items.partition_point(|(k, _)| *k < key);
            return Ok(items.get(at).cloned());
        }
        let start = self.nodes[index].slot_for(key);
        for slot in start..self.nodes[index].children.len() {
            let child = self.child(device, index, slot)?;
            if let Some(found) = self.ge(device, child, key)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The last item at or before `key`.
    pub fn find_le(&mut self, device: &mut dyn BlockDevice, key: Key) -> Result<Option<(Key, Vec<u8>)>, Error> {
        let root = self.root_index(device)?;
        self.le(device, root, key)
    }

    fn le(&mut self, device: &mut dyn BlockDevice, index: usize, key: Key) -> Result<Option<(Key, Vec<u8>)>, Error> {
        if self.nodes[index].level == 0 {
            let items = &self.nodes[index].items;
            let at = items.partition_point(|(k, _)| *k <= key);
            return Ok(at.checked_sub(1).map(|at| items[at].clone()));
        }
        let start = self.nodes[index].slot_for(key);
        for slot in (0..=start).rev() {
            let child = self.child(device, index, slot)?;
            if let Some(found) = self.le(device, child, key)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Set `key` to `value`, replacing any value it had.
    pub fn insert(&mut self, device: &mut dyn BlockDevice, key: Key, value: Vec<u8>) -> Result<(), Error> {
        if value.len() > format::MAX_VALUE {
            return Err(Error::InvalidArgument);
        }
        let root = self.root_index(device)?;
        if let Some((separator, right)) = self.insert_at(device, root, key, value)? {
            let mut top = Node::empty(self.nodes[root].level + 1);
            top.children = vec![(Key::new(0, 0, 0), Child::Mem(root)), (separator, Child::Mem(right))];
            self.nodes.push(top);
            self.root = Child::Mem(self.nodes.len() - 1);
        }
        Ok(())
    }

    /// Insert below `index`; returns a new right sibling if `index` split.
    fn insert_at(
        &mut self,
        device: &mut dyn BlockDevice,
        index: usize,
        key: Key,
        value: Vec<u8>,
    ) -> Result<Option<(Key, usize)>, Error> {
        self.touch(index);
        if self.nodes[index].level == 0 {
            let items = &mut self.nodes[index].items;
            match items.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(at) => items[at].1 = value,
                Err(at) => items.insert(at, (key, value)),
            }
            if format::leaf_size(items) <= BLOCK {
                return Ok(None);
            }
            // Split by bytes, not by count: values range from 12 bytes to a
            // kilobyte, and halving the count could leave one half too big.
            let total = format::leaf_size(items);
            let mut size = 0;
            let mut at = 0;
            while at < items.len() - 1 && size < total / 2 {
                size += Key::SIZE + 2 + items[at].1.len();
                at += 1;
            }
            let at = at.max(1);
            let right = items.split_off(at);
            let separator = right[0].0;
            let mut node = Node::empty(0);
            node.items = right;
            self.nodes.push(node);
            return Ok(Some((separator, self.nodes.len() - 1)));
        }
        let slot = self.nodes[index].slot_for(key);
        let child = self.child(device, index, slot)?;
        let Some((separator, right)) = self.insert_at(device, child, key, value)? else {
            return Ok(None);
        };
        let level = self.nodes[index].level;
        let children = &mut self.nodes[index].children;
        children.insert(slot + 1, (separator, Child::Mem(right)));
        if format::internal_size(children.len()) <= BLOCK {
            return Ok(None);
        }
        let right = children.split_off(children.len() / 2);
        let separator = right[0].0;
        let mut node = Node::empty(level);
        node.children = right;
        self.nodes.push(node);
        Ok(Some((separator, self.nodes.len() - 1)))
    }

    /// Remove `key`; returns whether it was there.
    pub fn remove(&mut self, device: &mut dyn BlockDevice, key: Key) -> Result<bool, Error> {
        // Look before touching anything, so that removing what is not there
        // does not dirty a path for nothing.
        if self.get(device, key)?.is_none() {
            return Ok(false);
        }
        let root = self.root_index(device)?;
        self.remove_at(device, root, key)?;
        // A root with one child is replaced by it; an empty internal root
        // becomes an empty leaf.
        loop {
            let Child::Mem(index) = self.root else { break };
            let node = &self.nodes[index];
            if node.level == 0 {
                break;
            }
            match node.children.len() {
                0 => {
                    self.nodes.push(Node::empty(0));
                    self.root = Child::Mem(self.nodes.len() - 1);
                }
                1 => {
                    let only = self.child(device, index, 0)?;
                    self.touch(only);
                    self.root = Child::Mem(only);
                }
                _ => break,
            }
        }
        Ok(true)
    }

    fn remove_at(&mut self, device: &mut dyn BlockDevice, index: usize, key: Key) -> Result<(), Error> {
        self.touch(index);
        if self.nodes[index].level == 0 {
            let items = &mut self.nodes[index].items;
            if let Ok(at) = items.binary_search_by(|(k, _)| k.cmp(&key)) {
                items.remove(at);
            }
            return Ok(());
        }
        let slot = self.nodes[index].slot_for(key);
        let child = self.child(device, index, slot)?;
        self.remove_at(device, child, key)?;
        if self.nodes[child].is_empty() {
            self.nodes[index].children.remove(slot);
        }
        Ok(())
    }

    /// Write every changed node, children before parents, to blocks from
    /// `allocate`, and return the new root. Nothing already on disk is
    /// written over: changed nodes always get fresh blocks.
    pub fn write(
        &mut self,
        device: &mut dyn BlockDevice,
        allocate: &mut dyn FnMut() -> Result<u64, Error>,
    ) -> Result<Pointer, Error> {
        match self.root {
            Child::Disk(pointer) => Ok(pointer),
            Child::Mem(index) => self.write_node(device, index, allocate),
        }
    }

    fn write_node(
        &mut self,
        device: &mut dyn BlockDevice,
        index: usize,
        allocate: &mut dyn FnMut() -> Result<u64, Error>,
    ) -> Result<Pointer, Error> {
        if let Some(pointer) = self.nodes[index].disk {
            return Ok(pointer);
        }
        let body = if self.nodes[index].level == 0 {
            Body::Leaf(self.nodes[index].items.clone())
        } else {
            let mut children = Vec::with_capacity(self.nodes[index].children.len());
            for slot in 0..self.nodes[index].children.len() {
                let (separator, child) = self.nodes[index].children[slot];
                let pointer = match child {
                    Child::Disk(pointer) => pointer,
                    Child::Mem(child) => self.write_node(device, child, allocate)?,
                };
                children.push((separator, pointer));
            }
            Body::Internal(children)
        };
        let bytes = format::encode_node(self.nodes[index].level, self.generation, &body);
        let pointer = Pointer { block: allocate()?, crc: crc32c(&bytes) };
        device.write(pointer.block, &bytes)?;
        self.nodes[index].disk = Some(pointer);
        Ok(pointer)
    }

    /// After a commit, forget cached nodes if there are many: they are all
    /// on disk, and are read again when next needed.
    pub fn shrink(&mut self) {
        if self.nodes.len() <= CACHE_NODES || self.is_dirty() {
            return;
        }
        if let Child::Mem(index) = self.root {
            if let Some(pointer) = self.nodes[index].disk {
                self.nodes.clear();
                self.root = Child::Disk(pointer);
            }
        }
    }

    /// Visit every node and item, checking as it goes that the tree is well
    /// formed: every node's checksum (when it is read), keys in order, and
    /// every key inside the range its parent's separators give it.
    pub fn walk(&mut self, device: &mut dyn BlockDevice, visit: &mut dyn FnMut(Visit<'_>) -> Result<(), Error>) -> Result<(), Error> {
        let root = self.root_index(device)?;
        self.walk_node(device, root, None, None, visit)
    }

    fn walk_node(
        &mut self,
        device: &mut dyn BlockDevice,
        index: usize,
        low: Option<Key>,
        high: Option<Key>,
        visit: &mut dyn FnMut(Visit<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(pointer) = self.nodes[index].disk {
            visit(Visit::Node(pointer.block))?;
        }
        let inside = |key: Key| low.is_none_or(|low| key >= low) && high.is_none_or(|high| key < high);
        if self.nodes[index].level == 0 {
            for (key, value) in &self.nodes[index].items {
                if !inside(*key) {
                    return Err(Error::Corrupt);
                }
                visit(Visit::Item(*key, value))?;
            }
            return Ok(());
        }
        let count = self.nodes[index].children.len();
        for slot in 0..count {
            let child_low = if slot == 0 { low } else { Some(self.nodes[index].children[slot].0) };
            let child_high = if slot + 1 < count { Some(self.nodes[index].children[slot + 1].0) } else { high };
            if slot > 0 && !inside(self.nodes[index].children[slot].0) {
                return Err(Error::Corrupt);
            }
            let child = self.child(device, index, slot)?;
            if self.nodes[child].level + 1 != self.nodes[index].level {
                return Err(Error::Corrupt);
            }
            self.walk_node(device, child, child_low, child_high, visit)?;
        }
        Ok(())
    }
}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}
