//! `top` -- what the machine is doing: CPU use per CPU and per process.
//!
//!     top              one report, measured over one second
//!     top -d 3         measured over three seconds
//!     top -n 5         five reports in a row (Ctrl+C stops it)
//!
//! It reads the kernel's `system_snapshot` twice and reports the difference:
//! how busy each CPU was, and which processes used that time. Listing every
//! process needs the DEBUG capability class, which the shell holds and hands
//! on to `top` because `top` declares it.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use libnode::abi::proto;
use libnode::abi::types::{ProcessRecord, SystemHeader, SNAPSHOT_CPUS};
use libnode::abi::{Signals, Syscall};
use libnode::{println, Channel, Env, Error, Message};

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

/// Room for this many processes in one snapshot.
const MAX_PROCESSES: usize = 512;

struct Snapshot {
    header: SystemHeader,
    processes: Vec<ProcessRecord>,
}

fn snapshot() -> Result<Snapshot, Error> {
    let header_len = core::mem::size_of::<SystemHeader>();
    let record_len = core::mem::size_of::<ProcessRecord>();
    // u64 storage keeps every record 8-byte aligned.
    let mut buffer = vec![0u64; (header_len + MAX_PROCESSES * record_len).div_ceil(8)];
    // SAFETY: the buffer is writable for the length passed.
    let raw = unsafe {
        libnode::sys::syscall2(Syscall::SystemSnapshot, buffer.as_mut_ptr() as u64, (buffer.len() * 8) as u64)
    };
    libnode::sys::status(raw)?;
    let bytes = buffer.as_ptr() as *const u8;
    // SAFETY: the kernel wrote a header and `processes` records, and both
    // types are plain old data.
    let header = unsafe { (bytes as *const SystemHeader).read_unaligned() };
    let processes = (0..header.processes as usize)
        .map(|i| unsafe { (bytes.add(header_len + i * record_len) as *const ProcessRecord).read_unaligned() })
        .collect();
    Ok(Snapshot { header, processes })
}

fn name(record: &ProcessRecord) -> &str {
    let end = record.name.iter().position(|&b| b == 0).unwrap_or(record.name.len());
    core::str::from_utf8(&record.name[..end]).unwrap_or("?")
}

/// Human-readable bytes.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        alloc::format!("{bytes}B")
    } else {
        alloc::format!("{value:.1}{}", UNITS[unit])
    }
}

fn report(before: &Snapshot, after: &Snapshot) -> String {
    let mut out = String::new();
    let elapsed = after.header.uptime_ns.saturating_sub(before.header.uptime_ns).max(1);
    let cpus = (after.header.cpus as usize).min(SNAPSHOT_CPUS);
    let uptime = after.header.uptime_ns / 1_000_000_000;
    let used = after.header.memory_total.saturating_sub(after.header.memory_free);
    let _ = writeln!(
        out,
        "\x1b[1mup {}:{:02}:{:02}, {} processes, memory {} of {} used\x1b[0m",
        uptime / 3600,
        uptime / 60 % 60,
        uptime % 60,
        after.header.total_processes,
        size(used),
        size(after.header.memory_total)
    );
    let mut total_busy = 0.0;
    for cpu in 0..cpus {
        let idle = after.header.idle_ns[cpu].saturating_sub(before.header.idle_ns[cpu]);
        let busy = (1.0 - idle as f64 / elapsed as f64).clamp(0.0, 1.0);
        total_busy += busy;
        let bar = (busy * 20.0 + 0.5) as usize;
        let _ = writeln!(out, "cpu{cpu:<2} [{:<20}] {:5.1}%", "|".repeat(bar), busy * 100.0);
    }
    let _ = writeln!(out, "all   {:5.1}% of {cpus} CPU(s)\n", total_busy * 100.0 / cpus.max(1) as f64);

    // CPU used over the interval, per process still alive at the end.
    let mut rows: Vec<(f64, &ProcessRecord)> = after
        .processes
        .iter()
        .filter(|p| p.state != 2)
        .map(|p| {
            let earlier = before.processes.iter().find(|q| q.pid == p.pid).map_or(0, |q| q.cpu_ns);
            (p.cpu_ns.saturating_sub(earlier) as f64 * 100.0 / elapsed as f64, p)
        })
        .collect();
    rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(core::cmp::Ordering::Equal).then(a.1.pid.cmp(&b.1.pid)));
    let _ = writeln!(out, "\x1b[36m{:>5} {:>5} {:>6} {:>9} {:>8}  {}\x1b[0m", "PID", "PPID", "CPU%", "TIME", "MAPPED", "THR  NAME");
    for (percent, p) in rows {
        let seconds = p.cpu_ns / 1_000_000;
        let _ = writeln!(
            out,
            "{:>5} {:>5} {:>6.1} {:>5}.{:03} {:>8}  {:>3}  {}",
            p.pid,
            p.parent,
            percent,
            seconds / 1000,
            seconds % 1000,
            size(p.mapped_bytes),
            p.threads,
            name(p)
        );
    }
    out
}

fn run(mut env: Env) -> i32 {
    let Some(console) = env.take_extra(0).map(Channel::from_handle) else {
        println!("top: no console connection granted; exiting");
        return 1;
    };
    let write = |text: &str| {
        let _ = console.call(Message::new(proto::CONSOLE_WRITE_TEXT).with_payload(text.as_bytes()));
    };

    let args: Vec<String> = env.args().iter().skip(1).cloned().collect();
    let mut interval_s = 1u64;
    let mut count = 1u64;
    let mut i = 0;
    while i < args.len() {
        let value = args.get(i + 1).and_then(|v| v.parse::<u64>().ok());
        match (args[i].as_str(), value) {
            ("-d", Some(v)) if v > 0 => interval_s = v,
            ("-n", Some(v)) if v > 0 => count = v,
            _ => {
                write("usage: top [-d SECONDS] [-n COUNT]\n");
                return 2;
            }
        }
        i += 2;
    }

    let mut before = match snapshot() {
        Ok(s) => s,
        Err(Error::AccessDenied) => {
            write("top: listing processes needs the DEBUG capability class\n");
            return 1;
        }
        Err(error) => {
            write(&alloc::format!("top: system_snapshot failed: {error:?}\n"));
            return 1;
        }
    };
    for round in 0..count {
        // Sleep by waiting, with a deadline, for the console to go away.
        let deadline = libnode::clock_ns() + interval_s * 1_000_000_000;
        let _ = console.handle().wait(Signals::PEER_CLOSED, deadline);
        let after = match snapshot() {
            Ok(s) => s,
            Err(error) => {
                write(&alloc::format!("top: system_snapshot failed: {error:?}\n"));
                return 1;
            }
        };
        let mut text = report(&before, &after);
        if round + 1 < count {
            text.push('\n');
        }
        write(&text);
        before = after;
    }
    println!("top: done");
    0
}
