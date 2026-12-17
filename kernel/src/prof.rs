//! A sampling profiler: on every timer tick, while it runs, record where
//! each CPU was -- the process and the instruction pointer, in user mode or
//! in the kernel. `prof` (user/prof) starts it, waits, and reads the
//! samples back through `profile_control`; `scripts/prof-report.py` turns
//! them into functions.
//!
//! The buffer is fixed and lock-free: a sample claims a slot with one
//! atomic add, and samples past the end are counted and dropped. At 1 kHz on
//! four CPUs it holds about 16 seconds.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use nodeos_abi::types::ProfileSample;

use crate::arch::x86_64::trap::TrapFrame;

const SLOTS: usize = 65536;

static RUNNING: AtomicBool = AtomicBool::new(false);
/// Only samples of this process, or every process when 0.
static FILTER: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// (pid << 16 | cpu << 1 | user, rip) per slot.
static META: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static RIP: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Called from the scheduler tick with the interrupted frame.
pub fn sample(frame: &TrapFrame, cpu: usize, pid: u64) {
    if !RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let filter = FILTER.load(Ordering::Relaxed);
    if filter != 0 && filter != pid {
        return;
    }
    let slot = NEXT.fetch_add(1, Ordering::Relaxed);
    if slot >= SLOTS {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let user = (frame.cs & 3 == 3) as u64;
    RIP[slot].store(frame.rip, Ordering::Relaxed);
    META[slot].store(pid << 16 | (cpu as u64 & 0x7fff) << 1 | user, Ordering::Release);
}

/// Forget earlier samples and start sampling `pid` (0: everything).
pub fn start(pid: u64) {
    RUNNING.store(false, Ordering::SeqCst);
    for meta in &META {
        meta.store(0, Ordering::Relaxed);
    }
    DROPPED.store(0, Ordering::Relaxed);
    NEXT.store(0, Ordering::SeqCst);
    FILTER.store(pid, Ordering::Relaxed);
    RUNNING.store(true, Ordering::SeqCst);
}

/// Stop sampling; the samples stay readable until the next start.
pub fn stop() {
    RUNNING.store(false, Ordering::SeqCst);
}

/// Samples taken since `start`, and how many did not fit.
pub fn counts() -> (usize, u64) {
    (NEXT.load(Ordering::Relaxed).min(SLOTS), DROPPED.load(Ordering::Relaxed))
}

/// Sample `index`, if it was written.
pub fn get(index: usize) -> Option<ProfileSample> {
    let meta = META.get(index)?.load(Ordering::Acquire);
    if meta == 0 {
        return None;
    }
    Some(ProfileSample {
        rip: RIP[index].load(Ordering::Relaxed),
        pid: meta >> 16,
        cpu: ((meta >> 1) & 0x7fff) as u32,
        user: (meta & 1) as u32,
    })
}
