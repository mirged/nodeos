//! Random bytes for userspace.
//!
//! A ChaCha20 generator, keyed once at boot from whatever the machine offers
//! -- `RDSEED`, `RDRAND`, the RTC, and the jitter between TSC reads across
//! timer calibration and boot -- and stirred with the TSC on every request.
//! Each request also rekeys the generator from its own output, so a later
//! compromise of the state does not reveal bytes already handed out.
//!
//! On a CPU with `RDRAND` the result is as good as the hardware's. Without it
//! (QEMU's default `qemu64` model has none) the seed is timing jitter, which
//! is unpredictable to another process but is not a claim of cryptographic
//! strength; `entropy_quality` says which one the machine got.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::cpu;
use crate::sync::IrqSpinLock;

struct State {
    key: [u32; 8],
    counter: u64,
}

static STATE: IrqSpinLock<State> = IrqSpinLock::new(State { key: [0; 8], counter: 0 });
static HARDWARE: AtomicBool = AtomicBool::new(false);

fn has_rdrand() -> bool {
    cpu::cpuid(1, 0).2 & (1 << 30) != 0
}

fn has_rdseed() -> bool {
    cpu::cpuid_max_leaf() >= 7 && cpu::cpuid(7, 0).1 & (1 << 18) != 0
}

fn rdrand() -> Option<u64> {
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: only called after CPUID reported RDRAND.
        unsafe { core::arch::asm!("rdrand {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) };
        if ok != 0 {
            return Some(value);
        }
    }
    None
}

fn rdseed() -> Option<u64> {
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: only called after CPUID reported RDSEED.
        unsafe { core::arch::asm!("rdseed {}", "setc {}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) };
        if ok != 0 {
            return Some(value);
        }
        cpu::pause();
    }
    None
}

/// Sixty-four bits of timing jitter: the low bits of TSC deltas across short
/// spins whose length depends on cache and pipeline state.
fn jitter() -> u64 {
    let mut acc = 0u64;
    for round in 0..64 {
        let start = cpu::rdtsc();
        let mut spin = 0u64;
        for i in 0..(16 + (start & 0x1F)) {
            spin = spin.wrapping_mul(6364136223846793005).wrapping_add(i);
        }
        core::hint::black_box(spin);
        let delta = cpu::rdtsc().wrapping_sub(start);
        acc = acc.rotate_left(5) ^ delta ^ (round << 56);
    }
    acc
}

/// Key the generator. Call once, after the clock is calibrated.
pub fn init() {
    let rdseed_ok = has_rdseed();
    let rdrand_ok = has_rdrand();
    let mut seed = [0u64; 4];
    let mut hardware = false;
    for word in &mut seed {
        let hw = if rdseed_ok { rdseed() } else { None }.or_else(|| if rdrand_ok { rdrand() } else { None });
        hardware |= hw.is_some();
        *word = hw.unwrap_or(0) ^ jitter() ^ crate::time::realtime_ns().rotate_left(17) ^ cpu::rdtsc();
    }
    HARDWARE.store(hardware, Ordering::Relaxed);
    let mut state = STATE.lock();
    for (index, word) in seed.iter().enumerate() {
        state.key[index * 2] = *word as u32;
        state.key[index * 2 + 1] = (*word >> 32) as u32;
    }
    drop(state);
    crate::info!("entropy: seeded from {}", if hardware { "RDSEED/RDRAND and timing jitter" } else { "timing jitter (no RDRAND)" });
}

/// Whether the seed came from a hardware generator.
pub fn is_hardware_seeded() -> bool {
    HARDWARE.load(Ordering::Relaxed)
}

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// One ChaCha20 block.
fn block(key: &[u32; 8], counter: u64, nonce: u64) -> [u8; 64] {
    let input: [u32; 16] = [
        0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574,
        key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
        counter as u32, (counter >> 32) as u32, nonce as u32, (nonce >> 32) as u32,
    ];
    let mut s = input;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&s[i].wrapping_add(input[i]).to_le_bytes());
    }
    out
}

/// Fill `out` with random bytes.
pub fn fill(out: &mut [u8]) {
    let mut state = STATE.lock();
    let nonce = cpu::rdtsc();
    for chunk in out.chunks_mut(64) {
        state.counter = state.counter.wrapping_add(1);
        let bytes = block(&state.key, state.counter, nonce);
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    // Rekey from a block nobody sees: fast key erasure.
    state.counter = state.counter.wrapping_add(1);
    let next = block(&state.key, state.counter, nonce ^ 0xA5A5_A5A5_A5A5_A5A5);
    for i in 0..8 {
        state.key[i] = u32::from_le_bytes([next[i * 4], next[i * 4 + 1], next[i * 4 + 2], next[i * 4 + 3]]);
    }
}
