//! `prof` -- where the CPUs spend their time.
//!
//!     prof                 sample every process for 5 seconds
//!     prof 10              for 10 seconds
//!     prof -p 42 10        only process 42
//!
//! The kernel records, on every timer tick (1 kHz per CPU), which process
//! was running and at which instruction (kernel/src/prof.rs). `prof` shows
//! the split per process and between user and kernel time, and the hottest
//! addresses. It also writes every distinct address and its count to the
//! kernel log as `prof: sample` lines, which `scripts/prof-report.py`
//! turns into function names on the host. Needs the DEBUG class.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use libnode::abi::proto;
use libnode::abi::types::{ProcessRecord, ProfileSample, SystemHeader};
use libnode::abi::{Signals, Syscall};
use libnode::{println, Channel, Env, Error, Message};

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

fn control(op: u64, arg: u64, buf: u64, len: u64) -> Result<u64, Error> {
    // SAFETY: `buf`/`len` describe a writable buffer, or are zero.
    let raw = unsafe { libnode::sys::syscall4(Syscall::ProfileControl, op, arg, buf, len) };
    libnode::sys::status(raw).map(|v| v as u64)
}

/// pid -> name, from `system_snapshot`.
fn names() -> BTreeMap<u64, String> {
    let header_len = core::mem::size_of::<SystemHeader>();
    let record_len = core::mem::size_of::<ProcessRecord>();
    let mut buffer = vec![0u64; (header_len + 512 * record_len).div_ceil(8)];
    let mut map = BTreeMap::new();
    map.insert(0, String::from("kernel/idle"));
    // SAFETY: the buffer is writable for the length passed.
    let raw = unsafe {
        libnode::sys::syscall2(Syscall::SystemSnapshot, buffer.as_mut_ptr() as u64, (buffer.len() * 8) as u64)
    };
    if libnode::sys::status(raw).is_err() {
        return map;
    }
    let bytes = buffer.as_ptr() as *const u8;
    // SAFETY: the kernel wrote a header and that many records.
    let header = unsafe { (bytes as *const SystemHeader).read_unaligned() };
    for i in 0..header.processes as usize {
        // SAFETY: as above.
        let record = unsafe { (bytes.add(header_len + i * record_len) as *const ProcessRecord).read_unaligned() };
        let end = record.name.iter().position(|&b| b == 0).unwrap_or(record.name.len());
        map.insert(record.pid, String::from(core::str::from_utf8(&record.name[..end]).unwrap_or("?")));
    }
    map
}

fn run(mut env: Env) -> i32 {
    let Some(console) = env.take_extra(0).map(Channel::from_handle) else {
        println!("prof: no console connection granted; exiting");
        return 1;
    };
    let write = |text: &str| {
        let _ = console.call(Message::new(proto::CONSOLE_WRITE_TEXT).with_payload(text.as_bytes()));
    };

    let args: Vec<String> = env.args().iter().skip(1).cloned().collect();
    let (mut pid, mut seconds) = (0u64, 5u64);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => match args.get(i + 1).and_then(|v| v.parse().ok()) {
                Some(v) => {
                    pid = v;
                    i += 1;
                }
                None => {
                    write("usage: prof [-p PID] [SECONDS]\n");
                    return 2;
                }
            },
            text => match text.parse::<u64>() {
                Ok(v) if v > 0 && v <= 60 => seconds = v,
                _ => {
                    write("usage: prof [-p PID] [SECONDS]   (1 to 60 seconds)\n");
                    return 2;
                }
            },
        }
        i += 1;
    }

    match control(0, pid, 0, 0) {
        Ok(_) => {}
        Err(Error::AccessDenied) => {
            write("prof: profiling needs the DEBUG capability class\n");
            return 1;
        }
        Err(error) => {
            write(&alloc::format!("prof: profile_control failed: {error:?}\n"));
            return 1;
        }
    }
    write(&alloc::format!("prof: sampling for {seconds} s...\n"));
    let deadline = libnode::clock_ns() + seconds * 1_000_000_000;
    let _ = console.handle().wait(Signals::PEER_CLOSED, deadline);
    let _ = control(1, 0, 0, 0);
    let names = names();

    let counts = control(3, 0, 0, 0).unwrap_or(0);
    let (taken, dropped) = (counts & 0xffff_ffff, counts >> 32);
    let size = core::mem::size_of::<ProfileSample>();
    let mut samples: Vec<ProfileSample> = vec![ProfileSample::default(); taken as usize];
    let mut have = 0usize;
    while have < samples.len() {
        let chunk = &mut samples[have..];
        let got = control(2, have as u64, chunk.as_mut_ptr() as u64, (chunk.len() * size) as u64).unwrap_or(0);
        if got == 0 {
            break;
        }
        have += got as usize;
    }
    samples.truncate(have);
    if samples.is_empty() {
        write("prof: no samples\n");
        return 1;
    }

    let total = samples.len() as f64;
    let mut out = String::new();
    let _ = writeln!(out, "\x1b[1m{} samples over {seconds} s ({dropped} dropped)\x1b[0m", samples.len());
    // Per process, split user/kernel.
    let mut per: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    let mut hot: BTreeMap<(u64, u32, u64), u64> = BTreeMap::new();
    for s in &samples {
        let entry = per.entry(s.pid).or_default();
        if s.user == 1 {
            entry.0 += 1;
        } else {
            entry.1 += 1;
        }
        *hot.entry((s.pid, s.user, s.rip)).or_default() += 1;
    }
    let mut rows: Vec<_> = per.into_iter().collect();
    rows.sort_by_key(|(_, (u, k))| core::cmp::Reverse(u + k));
    let _ = writeln!(out, "\x1b[36m{:>5} {:>7} {:>7} {:>7}  {}\x1b[0m", "PID", "TOTAL%", "USER%", "KERN%", "NAME");
    for (pid, (user, kernel)) in rows.iter().take(15) {
        let name = names.get(pid).map(String::as_str).unwrap_or("(exited)");
        let _ = writeln!(
            out,
            "{pid:>5} {:>7.1} {:>7.1} {:>7.1}  {name}",
            (user + kernel) as f64 * 100.0 / total,
            *user as f64 * 100.0 / total,
            *kernel as f64 * 100.0 / total
        );
    }
    let mut spots: Vec<_> = hot.into_iter().collect();
    spots.sort_by_key(|(_, count)| core::cmp::Reverse(*count));
    let _ = writeln!(out, "\n\x1b[36m{:>6}  {:>5} {:4} {:>18}  {}\x1b[0m", "%", "PID", "MODE", "ADDRESS", "NAME");
    for ((pid, user, rip), count) in spots.iter().take(15) {
        let name = names.get(pid).map(String::as_str).unwrap_or("(exited)");
        let mode = if *user == 1 { "user" } else { "kern" };
        let _ = writeln!(out, "{:>6.1}  {pid:>5} {mode:4} {rip:#18x}  {name}", *count as f64 * 100.0 / total);
    }
    let _ = writeln!(out, "\nprof: every address is in the kernel log; symbolize with scripts/prof-report.py");
    write(&out);

    // Everything, for the host. One line per distinct address.
    for (pid, name) in &names {
        println!("prof: process {pid} {name}");
    }
    for ((pid, user, rip), count) in &spots {
        println!("prof: sample {pid} {} {rip:#x} {count}", if *user == 1 { "user" } else { "kern" });
    }
    println!("prof: done {} samples", samples.len());
    0
}
