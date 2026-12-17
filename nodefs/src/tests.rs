//! Host tests: NodeFS against an in-memory disk, and against a disk that
//! "crashes" at every point of a commit.

use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;
use std::string::{String, ToString};
use std::format;

use crate::{BlockDevice, Error, NodeFs, BLOCK_SIZE as BLOCK};

/// A disk in memory that remembers every write, in order.
#[derive(Clone)]
struct Memory {
    bytes: Vec<u8>,
    log: Vec<(u64, Vec<u8>)>,
}

impl Memory {
    fn new(blocks: u64) -> Self {
        Self { bytes: vec![0; blocks as usize * BLOCK], log: Vec::new() }
    }
}

impl BlockDevice for Memory {
    fn blocks(&self) -> u64 {
        (self.bytes.len() / BLOCK) as u64
    }
    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<(), Error> {
        let at = block as usize * BLOCK;
        out.copy_from_slice(self.bytes.get(at..at + out.len()).ok_or(Error::Io)?);
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8]) -> Result<(), Error> {
        assert_eq!(data.len() % BLOCK, 0);
        let at = block as usize * BLOCK;
        self.bytes.get_mut(at..at + data.len()).ok_or(Error::Io)?.copy_from_slice(data);
        self.log.push((block, data.to_vec()));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

fn fresh(blocks: u64) -> NodeFs<Memory> {
    NodeFs::format(Memory::new(blocks), "test", 1).unwrap()
}

fn remount(fs: NodeFs<Memory>) -> NodeFs<Memory> {
    let mut device = fs.into_device();
    device.log.clear();
    NodeFs::mount(device).unwrap()
}

#[track_caller]
fn assert_sound(fs: &mut NodeFs<Memory>) {
    let report = fs.check(true).unwrap();
    assert!(report.problems.is_empty(), "{:#?}", report.problems);
}

fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn read_all(fs: &mut NodeFs<Memory>, path: &str) -> Vec<u8> {
    let stat = fs.lookup(path).unwrap();
    let mut out = vec![0; stat.size as usize];
    assert_eq!(fs.read(stat.oid, 0, &mut out).unwrap(), out.len());
    out
}

#[test]
fn empty_filesystem_mounts_and_checks() {
    let fs = fresh(256);
    let mut fs = remount(fs);
    assert_eq!(fs.label(), "test");
    assert!(fs.lookup("/").unwrap().directory);
    assert!(fs.list(1).unwrap().is_empty());
    assert_sound(&mut fs);
}

#[test]
fn files_survive_a_remount_byte_for_byte() {
    let mut fs = fresh(4096);
    fs.create("/docs", true).unwrap();
    let sizes = [0usize, 1, 4095, 4096, 4097, 100_000, 1 << 20];
    for (i, size) in sizes.iter().enumerate() {
        let file = fs.create(&format!("/docs/f{i}"), false).unwrap();
        fs.write(file.oid, 0, &pattern(i as u64, *size)).unwrap();
    }
    fs.commit().unwrap();
    let mut fs = remount(fs);
    for (i, size) in sizes.iter().enumerate() {
        assert_eq!(read_all(&mut fs, &format!("/docs/f{i}")), pattern(i as u64, *size), "file {i}");
    }
    assert_sound(&mut fs);
}

#[test]
fn small_writes_become_contiguous_extents() {
    let mut fs = fresh(4096);
    let file = fs.create("/log", false).unwrap();
    let data = pattern(7, 300_000);
    // As stdio writes: a kilobyte at a time.
    for (i, chunk) in data.chunks(1024).enumerate() {
        fs.write(file.oid, (i * 1024) as u64, chunk).unwrap();
    }
    fs.commit().unwrap();
    let mut fs = remount(fs);
    assert_eq!(read_all(&mut fs, "/log"), data);
    // 74 blocks: two extents (64 + 10), not one per write.
    let mut extents = 0;
    fs.tree
        .walk(&mut fs.device, &mut |visit| {
            if let crate::tree::Visit::Item(key, _) = visit {
                if key.kind == crate::format::kind::EXTENT {
                    extents += 1;
                }
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(extents, 2);
}

#[test]
fn overwrites_truncates_and_holes() {
    let mut fs = fresh(2048);
    let file = fs.create("/f", false).unwrap();
    let mut model = pattern(1, 50_000);
    fs.write(file.oid, 0, &model).unwrap();
    fs.commit().unwrap();
    // Overwrite across a block boundary, after the data is on disk.
    let patch = pattern(2, 5000);
    fs.write(file.oid, 3000, &patch).unwrap();
    model[3000..8000].copy_from_slice(&patch);
    assert_eq!(read_all(&mut fs, "/f"), model);
    // Shrink mid-block, then grow: the gap reads as zeros.
    fs.truncate(file.oid, 10_001).unwrap();
    model.truncate(10_001);
    fs.truncate(file.oid, 30_000).unwrap();
    model.resize(30_000, 0);
    // A write far past the end leaves a hole.
    fs.write(file.oid, 100_000, b"end").unwrap();
    model.resize(100_000, 0);
    model.extend_from_slice(b"end");
    assert_eq!(read_all(&mut fs, "/f"), model);
    fs.commit().unwrap();
    let mut fs = remount(fs);
    assert_eq!(read_all(&mut fs, "/f"), model);
    assert_sound(&mut fs);
}

#[test]
fn names_ignore_case_and_keep_it() {
    let mut fs = fresh(256);
    fs.create("/Hello.C", false).unwrap();
    assert_eq!(fs.lookup("/hello.c").unwrap(), fs.lookup("/HELLO.C").unwrap());
    assert_eq!(fs.create("/HELLO.c", false).unwrap_err(), Error::AlreadyExists);
    assert_eq!(fs.list(1).unwrap()[0].name, "Hello.C");
    // A rename that only changes case is a rename.
    fs.rename("/hello.c", "/hello.c").unwrap();
    assert_eq!(fs.list(1).unwrap()[0].name, "hello.c");
    assert_eq!(fs.create("/a/b", false).unwrap_err(), Error::NotFound);
    for bad in ["/", "/.", "/..", "/x/..", &format!("/{}", "n".repeat(256))] {
        assert!(fs.create(bad, false).is_err(), "{bad}");
    }
}

#[test]
fn rename_and_unlink() {
    let mut fs = fresh(1024);
    fs.create("/a", true).unwrap();
    fs.create("/a/b", true).unwrap();
    let f = fs.create("/a/b/file", false).unwrap();
    fs.write(f.oid, 0, b"first").unwrap();
    let g = fs.create("/other", false).unwrap();
    fs.write(g.oid, 0, b"second").unwrap();
    // A file over a file replaces it, and the replaced one's blocks go.
    fs.rename("/other", "/a/b/file").unwrap();
    assert_eq!(read_all(&mut fs, "/a/b/file"), b"second");
    assert_eq!(fs.lookup("/other").unwrap_err(), Error::NotFound);
    // Directories move, and `..` follows them.
    fs.rename("/a/b", "/b").unwrap();
    assert_eq!(fs.lookup("/b/../a").unwrap(), fs.lookup("/a").unwrap());
    assert_eq!(fs.rename("/b", "/b/inside").unwrap_err(), Error::InvalidArgument);
    assert_eq!(fs.unlink("/b").unwrap_err(), Error::NotEmpty);
    assert_eq!(fs.rename("/b/file", "/a").unwrap_err(), Error::IsDirectory);
    fs.unlink("/b/file").unwrap();
    fs.unlink("/b").unwrap();
    fs.commit().unwrap();
    let mut fs = remount(fs);
    let names: Vec<String> = fs.list(1).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["a"]);
    assert_sound(&mut fs);
}

#[test]
fn thousands_of_entries_grow_and_shrink_the_tree() {
    let mut fs = fresh(8192);
    let (_, empty_free) = fs.usage();
    fs.create("/many", true).unwrap();
    for i in 0..3000 {
        let file = fs.create(&format!("/many/a-rather-long-file-name-{i:05}.txt"), false).unwrap();
        fs.write(file.oid, 0, format!("{i}").as_bytes()).unwrap();
        if i % 500 == 0 {
            fs.commit().unwrap();
        }
    }
    fs.commit().unwrap();
    let mut fs = remount(fs);
    let many = fs.lookup("/many").unwrap();
    assert_eq!(fs.list(many.oid).unwrap().len(), 3000);
    assert_eq!(read_all(&mut fs, "/MANY/A-RATHER-LONG-FILE-NAME-01234.TXT"), b"1234");
    assert_sound(&mut fs);
    for i in 0..3000 {
        fs.unlink(&format!("/many/a-rather-long-file-name-{i:05}.txt")).unwrap();
    }
    fs.unlink("/many").unwrap();
    fs.commit().unwrap();
    let mut fs = remount(fs);
    assert_sound(&mut fs);
    // Everything came back: the tree is a few nodes again.
    let (_, free) = fs.usage();
    assert!(free + 4 * BLOCK as u64 >= empty_free, "{free} vs {empty_free}");
}

#[test]
fn filling_the_disk_reports_no_space_and_stays_sound() {
    let mut fs = fresh(128);
    let file = fs.create("/big", false).unwrap();
    let mut written = 0u64;
    let error = loop {
        match fs.write(file.oid, written, &pattern(written, 64 * 1024)).and_then(|n| fs.commit().map(|()| n)) {
            Ok(n) => written += n as u64,
            Err(error) => break error,
        }
    };
    assert_eq!(error, Error::NoSpace);
    // The last commit that worked is what a remount finds.
    let mut fs = remount(fs);
    assert_sound(&mut fs);
    let size = fs.lookup("/big").unwrap().size;
    assert!(size > 0 && size <= written);
}

#[test]
fn random_operations_match_a_model() {
    let mut fs = fresh(16384);
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut rng = 0x1234_5678u64;
    let mut next = |limit: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % limit
    };
    for step in 0..4000u64 {
        let name = format!("/f{}", next(40));
        match next(10) {
            0..=3 => {
                let stat = match fs.lookup(&name) {
                    Ok(stat) => stat,
                    Err(_) => fs.create(&name, false).unwrap(),
                };
                let content = model.entry(name.clone()).or_default();
                let offset = next(content.len() as u64 + 9000) as usize;
                let data = pattern(step, next(20_000) as usize);
                fs.write(stat.oid, offset as u64, &data).unwrap();
                if content.len() < offset + data.len() {
                    content.resize(offset + data.len(), 0);
                }
                content[offset..offset + data.len()].copy_from_slice(&data);
            }
            4 => {
                if let Ok(stat) = fs.lookup(&name) {
                    let size = next(40_000);
                    fs.truncate(stat.oid, size).unwrap();
                    model.get_mut(&name).unwrap().resize(size as usize, 0);
                }
            }
            5 => {
                let _ = fs.unlink(&name);
                model.remove(&name);
            }
            6 => {
                let to = format!("/f{}", next(40));
                if fs.rename(&name, &to).is_ok() {
                    let content = model.remove(&name).unwrap();
                    model.insert(to, content);
                }
            }
            7 => fs.commit().unwrap(),
            8 if step % 7 == 0 => {
                fs.commit().unwrap();
                fs = remount(fs);
            }
            _ => {
                if let Some(content) = model.get(&name) {
                    assert_eq!(&read_all(&mut fs, &name), content, "step {step}: {name}");
                }
            }
        }
    }
    for (name, content) in &model {
        assert_eq!(&read_all(&mut fs, name), content, "{name}");
    }
    assert_eq!(fs.list(1).unwrap().len(), model.len());
    assert_sound(&mut fs);
}

/// Crash at every write of a commit: the disk must mount, check clean, and
/// hold exactly the state before the commit or exactly the state after.
#[test]
fn a_crash_at_any_point_of_a_commit_leaves_old_or_new() {
    let mut fs = fresh(1024);
    fs.create("/keep", true).unwrap();
    let a = fs.create("/keep/a", false).unwrap();
    fs.write(a.oid, 0, &pattern(1, 40_000)).unwrap();
    let b = fs.create("/b", false).unwrap();
    fs.write(b.oid, 0, &pattern(2, 9000)).unwrap();
    fs.commit().unwrap();
    let fs = remount(fs);
    let mut device = fs.into_device();

    // One commit in the same session first, so that the commit that crashes
    // reuses blocks this one freed: the riskiest case for copy-on-write.
    let mut fs = NodeFs::mount(device.clone()).unwrap();
    let a = fs.lookup("/keep/a").unwrap();
    fs.write(a.oid, 0, &pattern(5, 4096)).unwrap();
    fs.commit().unwrap();
    let before = fs.device.bytes.clone();
    fs.device.log.clear();
    device.log.clear();

    // The change: overwrite part of a, delete b, add c, rename keep.
    fs.write(a.oid, 5000, &pattern(3, 20_000)).unwrap();
    fs.unlink("/b").unwrap();
    let c = fs.create("/c", false).unwrap();
    fs.write(c.oid, 0, &pattern(4, 70_000)).unwrap();
    fs.rename("/keep", "/kept").unwrap();
    fs.commit().unwrap();
    let writes = fs.into_device().log;
    assert!(writes.len() >= 3, "{} writes", writes.len());

    let mut old_a = pattern(1, 40_000);
    old_a[..4096].copy_from_slice(&pattern(5, 4096));
    let state_old: Vec<(&str, Vec<u8>)> = vec![("/keep/a", old_a.clone()), ("/b", pattern(2, 9000))];
    old_a[5000..25_000].copy_from_slice(&pattern(3, 20_000));
    let state_new: Vec<(&str, Vec<u8>)> = vec![("/kept/a", old_a), ("/c", pattern(4, 70_000))];

    for cut in 0..=writes.len() {
        let mut bytes = before.clone();
        for (block, data) in &writes[..cut] {
            let at = *block as usize * BLOCK;
            bytes[at..at + data.len()].copy_from_slice(data);
        }
        // A torn last write: some of its blocks landed, and half of the
        // next one.
        if cut < writes.len() {
            let (block, data) = &writes[cut];
            let whole = (cut * 7) % (data.len() / BLOCK);
            let at = *block as usize * BLOCK;
            let landed = whole * BLOCK + BLOCK / 2;
            bytes[at..at + landed].copy_from_slice(&data[..landed]);
        }
        let mut fs = NodeFs::mount(Memory { bytes, log: Vec::new() }).unwrap_or_else(|e| panic!("cut {cut}: {e:?}"));
        assert_sound(&mut fs);
        let expected = if fs.lookup("/kept").is_ok() { &state_new } else { &state_old };
        for (path, content) in expected {
            assert_eq!(&read_all(&mut fs, path), content, "cut {cut}: {path}");
        }
        let names: Vec<String> = fs.list(1).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), 2, "cut {cut}: {names:?}");
        let _ = ToString::to_string(&cut);
    }
}

#[test]
fn corruption_is_detected_not_returned() {
    let mut fs = fresh(512);
    let file = fs.create("/data", false).unwrap();
    fs.write(file.oid, 0, &pattern(9, 3 * BLOCK)).unwrap();
    fs.commit().unwrap();
    let mut device = fs.into_device();
    // Flip a byte in the last data block written.
    let (block, _) = device.log.iter().find(|(_, data)| data.len() == 3 * BLOCK).unwrap().clone();
    device.bytes[(block as usize + 1) * BLOCK + 10] ^= 0xFF;
    let mut fs = NodeFs::mount(device).unwrap();
    let stat = fs.lookup("/data").unwrap();
    let mut out = vec![0; 3 * BLOCK];
    assert_eq!(fs.read(stat.oid, 0, &mut out).unwrap_err(), Error::Corrupt);
    assert!(!fs.check(true).unwrap().problems.is_empty());
}

#[test]
fn snapshots_keep_old_contents_and_roll_back() {
    let mut fs = fresh(4096);
    fs.create("/a", false).unwrap();
    let a = fs.lookup("/a").unwrap().oid;
    let old = pattern(1, 300_000);
    fs.write(a, 0, &old).unwrap();
    fs.create("/dir", true).unwrap();
    fs.snapshot("before").unwrap();
    assert_eq!(fs.snapshot("before"), Err(Error::AlreadyExists));
    assert_sound(&mut fs);

    // Change everything the snapshot holds.
    let new = pattern(2, 200_000);
    fs.truncate(a, 0).unwrap();
    fs.write(a, 0, &new).unwrap();
    fs.unlink("/dir").unwrap();
    fs.create("/b", false).unwrap();
    fs.commit().unwrap();
    assert_sound(&mut fs);
    // The snapshot's blocks were not reused by the new writes: churn some
    // more, then roll back and read the old bytes.
    for round in 0..5 {
        let more = pattern(10 + round, 400_000);
        fs.write(a, 0, &more).unwrap();
        fs.commit().unwrap();
    }
    assert_sound(&mut fs);

    let mut fs = remount(fs);
    assert_eq!(fs.snapshots().iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["before"]);
    fs.rollback("before").unwrap();
    assert_eq!(read_all(&mut fs, "/a"), old);
    assert!(fs.lookup("/dir").is_ok());
    assert_eq!(fs.lookup("/b").map(|_| ()), Err(Error::NotFound));
    assert_sound(&mut fs);

    // Roll back, change, roll back again: the snapshot is kept.
    fs.write(a, 0, &pattern(3, 1000)).unwrap();
    fs.rollback("before").unwrap();
    assert_eq!(read_all(&mut fs, "/a"), old);
    let mut fs = remount(fs);
    assert_eq!(read_all(&mut fs, "/a"), old);
    assert_sound(&mut fs);
}

#[test]
fn deleting_a_snapshot_frees_what_only_it_held() {
    let mut fs = fresh(2048);
    fs.create("/f", false).unwrap();
    let f = fs.lookup("/f").unwrap().oid;
    fs.write(f, 0, &pattern(4, 1_000_000)).unwrap();
    fs.commit().unwrap();
    let (_, free_before) = fs.usage();
    fs.snapshot("s").unwrap();
    fs.unlink("/f").unwrap();
    fs.commit().unwrap();
    // The file's blocks are still held by the snapshot.
    let (_, free_held) = fs.usage();
    assert!(free_held <= free_before, "{free_held} > {free_before}");
    assert_sound(&mut fs);
    fs.delete_snapshot("s").unwrap();
    let (_, free_after) = fs.usage();
    assert!(free_after > free_held + 900_000, "{free_after} vs {free_held}");
    assert_eq!(fs.delete_snapshot("s"), Err(Error::NotFound));
    let mut fs = remount(fs);
    assert!(fs.snapshots().is_empty());
    assert_sound(&mut fs);
}

#[test]
fn a_superblock_without_snapshots_stays_version_one() {
    let mut fs = fresh(256);
    fs.commit().unwrap();
    let mut device = fs.into_device();
    let mut block = vec![0u8; BLOCK];
    for slot in 0..2 {
        device.read(slot, &mut block).unwrap();
        assert_eq!(u32::from_le_bytes(block[8..12].try_into().unwrap()), 1);
    }
    let mut fs = NodeFs::mount(device).unwrap();
    fs.snapshot("x").unwrap();
    fs.snapshot("y").unwrap();
    let mut device = fs.into_device();
    let mut versions = Vec::new();
    for slot in 0..2 {
        device.read(slot, &mut block).unwrap();
        versions.push(u32::from_le_bytes(block[8..12].try_into().unwrap()));
    }
    assert_eq!(versions, [2, 2]);
}

#[test]
fn many_snapshots_and_random_changes_stay_sound() {
    let mut fs = fresh(8192);
    let mut models: Vec<(String, BTreeMap<String, Vec<u8>>)> = Vec::new();
    let mut live: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seed = 99u64;
    for step in 0..120u64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let name = format!("/f{}", (seed >> 33) % 12);
        match (seed >> 20) % 7 {
            0 | 1 | 2 => {
                let data = pattern(seed, ((seed >> 40) % 70_000) as usize);
                if fs.lookup(&name).is_err() {
                    fs.create(&name, false).unwrap();
                }
                let oid = fs.lookup(&name).unwrap().oid;
                fs.truncate(oid, 0).unwrap();
                fs.write(oid, 0, &data).unwrap();
                live.insert(name, data);
            }
            3 => {
                if live.remove(&name).is_some() {
                    fs.unlink(&name).unwrap();
                }
            }
            4 if models.len() < 6 => {
                let snap = format!("s{step}");
                fs.snapshot(&snap).unwrap();
                models.push((snap, live.clone()));
            }
            5 if !models.is_empty() => {
                let (snap, _) = models.remove(((seed >> 45) % models.len() as u64) as usize);
                fs.delete_snapshot(&snap).unwrap();
            }
            6 if !models.is_empty() => {
                let (snap, model) = models[((seed >> 45) % models.len() as u64) as usize].clone();
                fs.rollback(&snap).unwrap();
                live = model;
            }
            _ => {}
        }
        if step % 10 == 0 {
            fs.commit().unwrap();
            assert_sound(&mut fs);
        }
    }
    for (name, data) in &live {
        assert_eq!(&read_all(&mut fs, name), data, "{name}");
    }
    let mut fs = remount(fs);
    assert_sound(&mut fs);
    for (snap, model) in models.clone() {
        fs.rollback(&snap).unwrap();
        for (name, data) in &model {
            assert_eq!(&read_all(&mut fs, name), data, "{snap} {name}");
        }
        assert_sound(&mut fs);
    }
}
