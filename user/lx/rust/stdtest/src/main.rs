//! The Rust standard library on NodeOS, end to end.
//!
//!   stdtest                run the checks below
//!   stdtest echo           copy stdin to stdout upper-cased, note on stderr
//!   stdtest sleep          sleep for a minute (to be killed)
//!   stdtest overflow       overflow a thread's stack
//!   stdtest spin           compute forever (to be interrupted with Ctrl+C)
//!
//! Every check prints one line starting with its name; scripts/run-lua-test.sh
//! greps for them.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("echo") => return echo(),
        Some("sleep") => {
            thread::sleep(Duration::from_secs(60));
            return;
        }
        Some("overflow") => {
            fn recurse(depth: u64) -> u64 {
                let buffer = std::hint::black_box([depth; 64]);
                recurse(depth + 1) + buffer[0]
            }
            thread::spawn(|| recurse(0)).join().unwrap();
            return;
        }
        Some("spin") => {
            println!("spin: spinning");
            let mut x = 0u64;
            loop {
                x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
        }
        _ => {}
    }
    let me = args[0].clone();

    println!("rust: hello from Rust std on NodeOS");

    // Collections, formatting, floats.
    let mut words: HashMap<&str, usize> = HashMap::new();
    for word in "the quick brown fox jumps over the lazy dog the end".split(' ') {
        *words.entry(word).or_default() += 1;
    }
    println!("collections: the={} distinct={}", words["the"], words.len());
    println!("float: {:.4}", 2f64.sqrt() * std::f64::consts::PI);

    // Wall clock: the RTC, not 1970.
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    println!("time: wall clock after 2024: {}", since_epoch > 1_704_067_200);

    // Files.
    std::fs::write("rust-test.txt", "written by std::fs\n").unwrap();
    let back = std::fs::read_to_string("rust-test.txt").unwrap();
    let size = std::fs::metadata("rust-test.txt").unwrap().len();
    println!("fs: read back {:?}, {} bytes", back.trim_end(), size);
    std::fs::remove_file("rust-test.txt").unwrap();

    // Threads and a mutex.
    let counter = Arc::new(Mutex::new(0u64));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let counter = Arc::clone(&counter);
            thread::spawn(move || {
                for _ in 0..10_000 {
                    *counter.lock().unwrap() += 1;
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    println!("threads: mutex counter={}", *counter.lock().unwrap());

    // Channels.
    let (tx, rx) = mpsc::channel();
    for id in 0..3u64 {
        let tx = tx.clone();
        thread::spawn(move || {
            for n in 0..100u64 {
                tx.send(id * 1000 + n).unwrap();
            }
        });
    }
    drop(tx);
    let received: Vec<u64> = rx.iter().collect();
    println!("channels: received={} sum={}", received.len(), received.iter().sum::<u64>());

    // A condition variable, woken by another thread after a sleep.
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let waker = Arc::clone(&pair);
    let started = Instant::now();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        *waker.0.lock().unwrap() = true;
        waker.1.notify_one();
    });
    let (lock, cvar) = &*pair;
    let mut done = lock.lock().unwrap();
    while !*done {
        done = cvar.wait(done).unwrap();
    }
    drop(done);
    println!("condvar: woken after >=30ms: {}", started.elapsed() >= Duration::from_millis(30));
    let (guard, timeout) = cvar.wait_timeout(lock.lock().unwrap(), Duration::from_millis(20)).unwrap();
    drop(guard);
    println!("condvar: wait_timeout timed out: {}", timeout.timed_out());

    // Scoped threads and a barrier.
    let barrier = Barrier::new(3);
    let hits = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                barrier.wait();
                hits.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    println!("scope: barrier passed by {}", hits.load(Ordering::SeqCst));

    // Sleeping sleeps.
    let started = Instant::now();
    thread::sleep(Duration::from_millis(50));
    let slept = started.elapsed();
    println!("sleep: 50ms took between 50 and 500ms: {}", slept >= Duration::from_millis(50) && slept < Duration::from_millis(500));

    // A child's output, captured through pipes.
    let output = Command::new("/system/commands/hello.nxf").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!(
        "command: status={} captured hello: {}",
        output.status.code().unwrap_or(-1),
        stdout.contains("hello from musl on NodeOS")
    );

    // Both directions, with stdout and stderr kept apart.
    let mut child = Command::new(&me)
        .arg("echo")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"one\ntwo\n").unwrap();
    let output = child.wait_with_output().unwrap();
    println!(
        "pipes: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // A child with nothing to read and nowhere to write.
    let status = Command::new(&me).arg("echo").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
    println!("null: status={}", status.code().unwrap_or(-1));

    // Ending a child.
    let mut sleeper = Command::new(&me).arg("sleep").spawn().unwrap();
    thread::sleep(Duration::from_millis(100));
    sleeper.kill().unwrap();
    let status = sleeper.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    println!("kill: signal={:?}", status.signal());

    // A stack overflow is caught, reported and turned into an abort, as on
    // Linux: the guard page faults, the fault becomes SIGSEGV on the
    // thread's alternate stack, and std's handler recognises the address.
    let output = Command::new(&me).arg("overflow").output().unwrap();
    println!(
        "overflow: reported={} signal={:?}",
        String::from_utf8_lossy(&output.stderr).contains("has overflowed its stack"),
        output.status.signal()
    );

    println!("rust done");
}

fn echo() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let mut lines = 0;
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        writeln!(out, "{}", line.to_uppercase()).unwrap();
        lines += 1;
    }
    let mut rest = String::new();
    let _ = std::io::stdin().read_to_string(&mut rest);
    eprintln!("echoed {lines}");
}
