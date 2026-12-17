//! `nodefs` -- make, fill and inspect NodeFS images from the host.
//!
//! ```text
//! nodefs mkfs  IMAGE SIZE_MB [LABEL]     a new, empty filesystem
//! nodefs put   IMAGE SOURCE... DEST      copy host files or trees in
//! nodefs get   IMAGE PATH HOST_PATH      copy one file out
//! nodefs cat   IMAGE PATH                write a file to stdout
//! nodefs ls    IMAGE [PATH]              list a directory (or describe a file)
//! nodefs mkdir IMAGE PATH...             make directories, and their parents
//! nodefs rm    IMAGE PATH...             remove files (and trees, with -r)
//! nodefs fsck  IMAGE                     check everything, data included
//! nodefs snapshot IMAGE [NAME]           keep the image as it is (no NAME: list)
//! nodefs snapshot-rm IMAGE NAME          forget a snapshot
//! nodefs rollback IMAGE NAME             make a snapshot the live state again
//! ```
//!
//! `put` replaces files that exist, and copies into DEST when DEST is a
//! directory (or there is more than one source); otherwise DEST is the new
//! name. The same code the fs service runs does the work, so an image this
//! tool wrote is one NodeOS mounts.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use nodefs::{BlockDevice, Error, NodeFs, BLOCK_SIZE};

/// An image file as a block device.
struct Image {
    file: File,
    blocks: u64,
}

impl BlockDevice for Image {
    fn blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&mut self, block: u64, out: &mut [u8]) -> Result<(), Error> {
        self.file.read_exact_at(out, block * BLOCK_SIZE as u64).map_err(|_| Error::Io)
    }
    fn write(&mut self, block: u64, data: &[u8]) -> Result<(), Error> {
        self.file.write_all_at(data, block * BLOCK_SIZE as u64).map_err(|_| Error::Io)
    }
    fn flush(&mut self) -> Result<(), Error> {
        // The host tool is not what crash safety protects against; the file
        // is synced once, when the tool is done.
        Ok(())
    }
}

fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn open(path: &str) -> Result<NodeFs<Image>, String> {
    let file = OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{path}: {e}"))?;
    let blocks = file.metadata().map_err(|e| e.to_string())?.len() / BLOCK_SIZE as u64;
    let mut fs = NodeFs::mount(Image { file, blocks }).map_err(|e| format!("{path}: not a NodeFS image ({e:?})"))?;
    fs.set_time(now_ns());
    Ok(fs)
}

fn close(mut fs: NodeFs<Image>) -> Result<(), String> {
    fs.commit().map_err(|e| format!("commit: {e:?}"))?;
    fs.into_device().file.sync_all().map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("nodefs: {message}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "usage: nodefs mkfs IMAGE SIZE_MB [LABEL] | put IMAGE SOURCE... DEST | get IMAGE PATH HOST_PATH
       | cat IMAGE PATH | ls IMAGE [PATH] | mkdir IMAGE PATH... | rm [-r] IMAGE PATH... | fsck IMAGE
       | snapshot IMAGE [NAME] | snapshot-rm IMAGE NAME | rollback IMAGE NAME";

fn run(args: &[String]) -> Result<(), String> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    match (command.as_str(), rest) {
        ("mkfs", [image, size, label @ ..]) => {
            let megabytes: u64 = size.parse().map_err(|_| format!("bad size {size}"))?;
            let file = File::create(image).map_err(|e| format!("{image}: {e}"))?;
            file.set_len(megabytes * 1024 * 1024).map_err(|e| e.to_string())?;
            let blocks = megabytes * 1024 * 1024 / BLOCK_SIZE as u64;
            let label = label.first().map_or("NODEOS", String::as_str);
            let fs = NodeFs::format(Image { file, blocks }, label, now_ns()).map_err(|e| format!("mkfs: {e:?}"))?;
            close(fs)
        }
        ("put", [image, sources @ .., dest]) if !sources.is_empty() => {
            let mut fs = open(image)?;
            let into = sources.len() > 1 || dest.ends_with('/') || fs.lookup(dest).is_ok_and(|s| s.directory);
            for source in sources {
                let host = Path::new(source);
                let name = host.file_name().and_then(|n| n.to_str()).ok_or(format!("{source}: no file name"))?;
                let target = if into { join(dest, name) } else { dest.clone() };
                put(&mut fs, host, &target)?;
            }
            close(fs)
        }
        ("get", [image, path, host]) => {
            let mut fs = open(image)?;
            let data = read(&mut fs, path)?;
            std::fs::write(host, data).map_err(|e| format!("{host}: {e}"))
        }
        ("cat", [image, path]) => {
            let mut fs = open(image)?;
            let data = read(&mut fs, path)?;
            std::io::stdout().write_all(&data).map_err(|e| e.to_string())
        }
        ("ls", [image, path @ ..]) => {
            let mut fs = open(image)?;
            let path = path.first().map_or("/", String::as_str);
            let stat = fs.lookup(path).map_err(|e| format!("{path}: {e:?}"))?;
            if !stat.directory {
                println!("{:>10}  {path}", stat.size);
                return Ok(());
            }
            let mut entries = fs.list(stat.oid).map_err(|e| format!("{path}: {e:?}"))?;
            entries.sort_by_key(|entry| entry.name.to_ascii_lowercase());
            for entry in entries {
                if entry.stat.directory {
                    println!("{:>10}  {}/", "<dir>", entry.name);
                } else {
                    println!("{:>10}  {}", entry.stat.size, entry.name);
                }
            }
            Ok(())
        }
        ("mkdir", [image, paths @ ..]) if !paths.is_empty() => {
            let mut fs = open(image)?;
            for path in paths {
                mkdir_all(&mut fs, path)?;
            }
            close(fs)
        }
        ("rm", [flag, image, paths @ ..]) if flag == "-r" && !paths.is_empty() => {
            let mut fs = open(image)?;
            for path in paths {
                remove_tree(&mut fs, path)?;
            }
            close(fs)
        }
        ("rm", [image, paths @ ..]) if !paths.is_empty() => {
            let mut fs = open(image)?;
            for path in paths {
                fs.unlink(path).map_err(|e| format!("{path}: {e:?}"))?;
            }
            close(fs)
        }
        ("fsck", [image]) => {
            let mut fs = open(image)?;
            let report = fs.check(true).map_err(|e| format!("fsck: {e:?}"))?;
            let (total, free) = fs.usage();
            println!(
                "nodefs: {image}: \"{}\", generation {}, {} files, {} directories, {} of {} KiB used",
                fs.label(),
                fs.generation(),
                report.files,
                report.directories,
                (total - free) / 1024,
                total / 1024
            );
            for problem in &report.problems {
                println!("  problem: {problem}");
            }
            if report.problems.is_empty() {
                Ok(())
            } else {
                Err(format!("{image}: {} problems", report.problems.len()))
            }
        }
        ("snapshot", [image]) => {
            let fs = open(image)?;
            for snapshot in fs.snapshots() {
                println!("{}\tgeneration {}\t{}", snapshot.name, snapshot.generation, snapshot.created_ns / 1_000_000_000);
            }
            Ok(())
        }
        ("snapshot", [image, name]) => {
            let mut fs = open(image)?;
            fs.set_time(now_ns());
            fs.snapshot(name).map_err(|e| format!("snapshot {name}: {e:?}"))?;
            close(fs)
        }
        ("snapshot-rm", [image, name]) => {
            let mut fs = open(image)?;
            fs.delete_snapshot(name).map_err(|e| format!("snapshot-rm {name}: {e:?}"))?;
            close(fs)
        }
        ("rollback", [image, name]) => {
            let mut fs = open(image)?;
            fs.rollback(name).map_err(|e| format!("rollback {name}: {e:?}"))?;
            close(fs)
        }
        _ => Err(USAGE.to_string()),
    }
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

fn read(fs: &mut NodeFs<Image>, path: &str) -> Result<Vec<u8>, String> {
    let stat = fs.lookup(path).map_err(|e| format!("{path}: {e:?}"))?;
    if stat.directory {
        return Err(format!("{path}: is a directory"));
    }
    let mut data = vec![0; stat.size as usize];
    fs.read(stat.oid, 0, &mut data).map_err(|e| format!("{path}: {e:?}"))?;
    Ok(data)
}

fn mkdir_all(fs: &mut NodeFs<Image>, path: &str) -> Result<(), String> {
    let mut so_far = String::new();
    for component in path.split('/').filter(|c| !c.is_empty()) {
        so_far.push('/');
        so_far.push_str(component);
        match fs.lookup(&so_far) {
            Ok(stat) if stat.directory => {}
            Ok(_) => return Err(format!("{so_far}: not a directory")),
            Err(_) => {
                fs.create(&so_far, true).map_err(|e| format!("{so_far}: {e:?}"))?;
            }
        }
    }
    Ok(())
}

fn put(fs: &mut NodeFs<Image>, host: &Path, target: &str) -> Result<(), String> {
    let shown = host.display();
    if host.is_dir() {
        mkdir_all(fs, target)?;
        let mut children: Vec<_> = std::fs::read_dir(host).map_err(|e| format!("{shown}: {e}"))?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name().into_string().map_err(|_| format!("{shown}: a name that is not UTF-8"))?;
            put(fs, &child.path(), &join(target, &name))?;
        }
        return Ok(());
    }
    let data = std::fs::read(host).map_err(|e| format!("{shown}: {e}"))?;
    let stat = match fs.lookup(target) {
        Ok(stat) if stat.directory => return Err(format!("{target}: is a directory")),
        Ok(stat) => {
            fs.truncate(stat.oid, 0).map_err(|e| format!("{target}: {e:?}"))?;
            stat
        }
        Err(_) => fs.create(target, false).map_err(|e| format!("{target}: {e:?}"))?,
    };
    fs.write(stat.oid, 0, &data).map_err(|e| format!("{target}: {e:?}"))?;
    Ok(())
}

fn remove_tree(fs: &mut NodeFs<Image>, path: &str) -> Result<(), String> {
    let stat = fs.lookup(path).map_err(|e| format!("{path}: {e:?}"))?;
    if stat.directory {
        for entry in fs.list(stat.oid).map_err(|e| format!("{path}: {e:?}"))? {
            remove_tree(fs, &join(path, &entry.name))?;
        }
    }
    fs.unlink(path).map_err(|e| format!("{path}: {e:?}"))
}
