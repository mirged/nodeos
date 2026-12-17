# NodeFS

NodeOS's disk is NodeFS: a copy-on-write filesystem with checksums on every
block, built for one property above the others. **A crash at any moment
leaves the disk holding one complete, consistent filesystem.** That is
either the state before the last commit or the state after it, never a
mixture, and there is nothing to repair or replay at boot.

| Piece | Where |
| --- | --- |
| Format, tree, allocation, files and directories (`no_std`) | `nodefs/` |
| The fs service: NodeFS, or FAT for disks from elsewhere | `user/fs/src/volume.rs`, `main.rs` |
| Host tool: `mkfs`, `put`, `get`, `cat`, `ls`, `mkdir`, `rm`, `fsck` | `tools/nodefs/` |
| One front end over either format, for the build and tests | `scripts/disk` |
| Host tests, crash consistency included | `make test-nodefs` |

`make disk` builds a NodeFS image. `make disk DISK_FORMAT=fat` builds the old
FAT image, which still mounts: the fs service looks at the first two blocks
and mounts NodeFS if either holds a superblock, and FAT otherwise.

## On disk

```text
 block 0, 1   superblocks, written alternately
 block 2...   tree nodes and file data, in any order

 superblock:  magic, version, generation, root pointer (block + CRC),
              next object id, blocks in use, label, CRC-32C of itself
```

Everything else is a **B+tree** whose keys are `(object id, kind, offset)`,
so everything about one object sits together:

| Kind | Offset | Value |
| --- | --- | --- |
| `INODE` | 0 | type, size, modified/created times, parent directory |
| `DIRENT` | FNV-1a hash of the name, case folded | the entries filed under that hash: object id, type, name |
| `EXTENT` | first block index | first physical block, then one CRC-32C per block (up to 64) |

Every pointer to a tree node carries the CRC of the node it points at, and
every extent carries the CRC of each of its blocks. A read checks the CRC
before it trusts anything. A corrupted block, or a stale one left by a
crash, is reported as `Corrupt` (and as `EIO` to programs) at the moment it
is read, and is never returned as data.

## How a change becomes durable

Nothing the last commit points at is ever written over.

1. A changed tree node loses its disk location. Its old block is *retired*
   rather than freed, and the change dirties every node up to the root,
   because each parent's pointer has to change too.
2. File writes are held in memory, block by block, until the commit
   (*delayed allocation*). A file written a kilobyte at a time still lands
   as contiguous 256 KiB extents, and no data is written twice.
3. **Commit:** the file data goes to free blocks, then the changed tree
   nodes, children before parents. Then a **flush** (virtio-blk
   `VIRTIO_BLK_T_FLUSH`), then the new superblock goes into the slot the
   current one is *not* in, then another flush. Only after that are the
   retired blocks free for reuse.

A crash before the superblock write leaves the old superblock pointing at
the old tree, all of which is intact. A crash during it tears a superblock
whose CRC then fails, so the other slot (the previous commit) wins. There is
no journal because there is nothing to replay. The design in
ARCHITECTURE.md planned a metadata intent log; with every block
copy-on-write and an atomic root switch, it would never have anything to
say.

The fs service commits after 50 ms without a request, when a client
disconnects, on `fsync`/`FS_SYNC`, and whenever 2 MiB of file data is
waiting. So a crash loses at most the last 50 ms of writes, and never
corrupts.

`make test-nodefs` checks this directly. It makes a change (an overwrite,
a delete, a create and a directory rename), records every device write of
the commit, then rebuilds the disk as it would be after a crash at *each*
write, with that write torn halfway. Every one of those disks must mount,
pass `fsck` and hold exactly the old state or exactly the new one. The test
runs after a previous commit in the same session, so the crashing commit is
reusing blocks the previous one freed.

## Allocation is derived, not stored

There is no free-space map on disk. Mounting walks the tree, marks every
node and extent it reaches as in use, and treats everything else as free.
That means free-space state cannot disagree with the tree, because there is
nothing to disagree with. It also leaves no allocation structure to update
on every commit, and no leaked or doubly used blocks after a crash. The cost
is reading all metadata at mount. On the host, mounting the full disk (the
GCC tree, Doom and the videos: 400 files, 150 MB) takes 3 ms. In the guest
each tree node is one virtio request. A disk with millions of files would want
a free-space tree; this one does not yet.

## Snapshots

A snapshot is an old root kept in the superblock, which has room for 16 of
them, each with a name of up to 24 bytes. Taking one costs a superblock
write. After that, the live tree and the snapshot share every block until
the live tree changes one.

No reference counts are needed, because free space is derived rather than
stored (above). The mount walk also walks every snapshot, so their blocks
count as in use. A commit that retires a block a snapshot still reaches
leaves it where it is. Deleting a snapshot recounts. **Rollback** makes a
snapshot's root the live root, in one superblock write. The snapshot is
kept, so a rollback can be repeated. Object ids are never reused across a
rollback.

A superblock with snapshots says version 2. Code that knows only version 1
does not see the table and would free the snapshots' blocks, so it refuses
the disk instead. A superblock without snapshots stays version 1. fsck
counts in-use blocks as the union of all the trees, and checks that each
snapshot still reads back.

```text
snapshot                 list them             (shell)
snapshot NAME            take one
snapshot -d NAME         forget one
rollback NAME            make it the live disk again; later changes are lost

tools/target/release/nodefs snapshot|snapshot-rm|rollback IMAGE [NAME]   (host)
```

The fs protocol carries this as `FS_SNAPSHOT`. Any client may use it: any
client can already unlink every file, so snapshots grant nothing new.
After a rollback, files a client still has open that the snapshot does not
hold answer `NotFound`. `make test-snapshot` takes a snapshot, changes
files and rolls back at the shell, then checks the disk from the host.

## Names

Names are up to 255 bytes, any byte but `/` and NUL, stored as given and
compared **ignoring ASCII case**. That matches FAT, which NodeOS ran on
until now, and everything already on the disk and in the tests relies on it
(`/HOME/EXAMPLES/HELLO.C` and `/home/examples/hello.c` are the same file). The hash a name
is filed under is taken over the case-folded name, so a lookup reads one
tree item. `rename` is atomic, including over an existing file, and a rename
that only changes case is a rename. The fs protocol gained `FS_RENAME` and
`FS_SYNC`. liblx uses them for `rename(2)` and `fsync(2)`, and falls back
to copying when the volume is FAT.

## What is not there yet

* **Rebalancing.** Deletion removes empty nodes and collapses a one-child
  root, but never merges half-empty nodes. That costs blocks, not
  correctness.
* **Wall-clock times.** Files the host tool writes carry real times. The
  kernel has a wall clock now (`clock_realtime`, docs/MUSL.md, K8), but the
  filesystem service does not stamp it yet, so files written inside NodeOS
  record 0 ("unknown").
* **Hard links, symlinks and permissions.** There are none, by design:
  authority is the handles a process holds.
* **A separate block-device service.** The architecture puts storage
  drivers in their own processes. The virtio driver still lives in the fs
  process, behind the `BlockDevice` trait, which is where that split will
  happen.
