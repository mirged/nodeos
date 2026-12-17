//! Monotonic and wall-clock time.
//!
//! The kernel's clock is a monotonic nanosecond counter since boot, readable
//! through the `clock` syscall. The only wall-clock fact it keeps is one
//! number: what the battery-backed RTC said at boot, as nanoseconds since the
//! Unix epoch, which `clock_realtime` adds to the monotonic clock. Time zones,
//! calendars and setting the clock are a userspace service's problem -- the
//! kernel has no business knowing what a leap second is.
//!
//! The counter is the TSC, calibrated against the PIT at boot. On every CPU
//! NodeOS targets the TSC is invariant (constant rate, unaffected by power
//! states); when CPUID says otherwise the timer-tick counter is used instead,
//! at millisecond resolution.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::arch::x86_64::{cpu, interrupt, percpu, pit};
use crate::sync::IrqSpinLock;
use crate::task::thread::Thread;

/// Nanoseconds in a second.
pub const NANOS_PER_SEC: u64 = 1_000_000_000;
/// Nanoseconds in a millisecond.
pub const NANOS_PER_MILLI: u64 = 1_000_000;
/// Nanoseconds in a microsecond.
pub const NANOS_PER_MICRO: u64 = 1_000;

static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_AT_BOOT: AtomicU64 = AtomicU64::new(0);
static TSC_INVARIANT: AtomicBool = AtomicBool::new(false);
/// Unix time in nanoseconds at the instant the monotonic clock read zero.
static REALTIME_AT_BOOT_NS: AtomicU64 = AtomicU64::new(0);

/// Whether the CPU advertises an invariant TSC.
pub fn tsc_is_invariant() -> bool {
    if cpu::cpuid_max_extended_leaf() < 0x8000_0007 {
        return false;
    }
    let (_, _, _, edx) = cpu::cpuid(0x8000_0007, 0);
    edx & (1 << 8) != 0
}

/// Calibrate the TSC against the PIT.
///
/// # Safety
/// Must run with interrupts disabled, on the boot CPU, while the kernel still
/// owns the PIT.
pub unsafe fn init() {
    let invariant = tsc_is_invariant();
    TSC_INVARIANT.store(invariant, Ordering::Relaxed);

    // Measure over 10 ms of PIT input clock.
    let window = (pit::PIT_FREQUENCY / 100) as u16;
    // SAFETY: interrupts are disabled and the PIT is unowned (forwarded).
    let (start, end, timed_out) = unsafe {
        let start = cpu::rdtsc();
        pit::calibrate_window(window, || {});
        (start, cpu::rdtsc(), pit::last_window_timed_out())
    };
    let measured = (end - start) * 100;
    // The PIT is the reference QEMU gives every guest, but real firmware may
    // clock-gate it (Intel's "8254 clock gating", on by default on recent
    // laptops), and then its output never rises. A measurement that timed
    // out, or one no x86-64 CPU could produce, gives way to what the CPU
    // says about itself.
    let plausible = (100_000_000..=10_000_000_000).contains(&measured);
    let hz = if !timed_out && plausible {
        measured
    } else if let Some(hz) = tsc_hz_from_cpuid() {
        crate::warn!("clock: the PIT did not count (gated?); TSC frequency from CPUID");
        hz
    } else {
        crate::warn!("clock: no PIT and no CPUID frequency; assuming a 2 GHz TSC");
        2_000_000_000
    };
    TSC_HZ.store(hz, Ordering::Release);
    TSC_AT_BOOT.store(end, Ordering::Release);

    // SAFETY: the caller guarantees exclusive use of the legacy I/O ports,
    // and nothing else in the kernel touches the CMOS.
    if let Some(unix_seconds) = unsafe { read_rtc() } {
        REALTIME_AT_BOOT_NS.store(unix_seconds.saturating_mul(NANOS_PER_SEC), Ordering::Release);
        crate::info!("clock: RTC reads {} seconds since the epoch", unix_seconds);
    } else {
        crate::warn!("clock: no usable RTC; the wall clock starts at the epoch");
    }

    crate::info!(
        "clock: TSC {}.{:03} GHz{}",
        hz / 1_000_000_000,
        (hz % 1_000_000_000) / 1_000_000,
        if invariant { " (invariant)" } else { " (variable -- falling back to timer ticks)" }
    );
}

/// The TSC frequency the CPU reports, if it reports one.
///
/// Leaf 0x15 gives the TSC as a ratio of the core crystal clock; when the
/// crystal's frequency is left out (ECX = 0), leaf 0x16's base frequency is
/// the TSC frequency to within a percent on every Intel part that has both.
fn tsc_hz_from_cpuid() -> Option<u64> {
    let max = cpu::cpuid_max_leaf();
    if max >= 0x15 {
        let (denominator, numerator, crystal, _) = cpu::cpuid(0x15, 0);
        if denominator != 0 && numerator != 0 && crystal != 0 {
            return Some(crystal as u64 * numerator as u64 / denominator as u64);
        }
    }
    if max >= 0x16 {
        let (base_mhz, _, _, _) = cpu::cpuid(0x16, 0);
        if base_mhz != 0 {
            return Some((base_mhz & 0xFFFF) as u64 * 1_000_000);
        }
    }
    None
}

/// Busy-wait 10 ms, for calibrating another clock against this one.
///
/// Measured on the TSC once [`init`] has calibrated it, so the local APIC
/// timer does not depend on the PIT either.
///
/// # Safety
/// Interrupts disabled; before [`init`] the PIT must be unowned (forwarded to
/// `pit::calibrate_window`).
pub unsafe fn calibration_delay_10ms(pit_window: u16) {
    let hz = TSC_HZ.load(Ordering::Acquire);
    if hz == 0 {
        // SAFETY: forwarded contract.
        unsafe { pit::calibrate_window(pit_window, || {}) };
        return;
    }
    let deadline = cpu::rdtsc() + hz / 100;
    while cpu::rdtsc() < deadline {
        core::hint::spin_loop();
    }
}

/// Nanoseconds since [`init`].
pub fn now_ns() -> u64 {
    let hz = TSC_HZ.load(Ordering::Acquire);
    if hz == 0 {
        return 0;
    }
    if !TSC_INVARIANT.load(Ordering::Relaxed) {
        // Fall back to the scheduler tick, which is driven by the APIC timer.
        if percpu::is_ready() {
            return interrupt::global_ticks() * (NANOS_PER_SEC / interrupt::TICK_HZ as u64);
        }
        return 0;
    }
    let now = cpu::rdtsc();
    let base = TSC_AT_BOOT.load(Ordering::Acquire);
    let elapsed = now.saturating_sub(base);
    // Split the multiply to avoid overflowing at ~5 seconds on a 4 GHz part.
    let seconds = elapsed / hz;
    let remainder = elapsed % hz;
    seconds * NANOS_PER_SEC + (remainder * NANOS_PER_SEC) / hz
}

/// Nanoseconds since the Unix epoch: the RTC's reading at boot plus the
/// monotonic clock since. Never goes backwards, because nothing sets it.
pub fn realtime_ns() -> u64 {
    REALTIME_AT_BOOT_NS.load(Ordering::Acquire).saturating_add(now_ns())
}

/// Read the MC146818-compatible CMOS clock as seconds since the Unix epoch.
///
/// Waits out an update in progress, then reads twice until two reads agree,
/// which is the documented way to avoid a torn read across a seconds
/// rollover. Handles BCD and binary encodings and the 12-hour mode. The RTC
/// is assumed to hold UTC, which is what QEMU and most hypervisors provide.
///
/// # Safety
/// Must run with exclusive use of ports 0x70/0x71.
unsafe fn read_rtc() -> Option<u64> {
    use crate::arch::x86_64::port::{inb, outb};

    unsafe fn register(index: u8) -> u8 {
        // SAFETY: the caller owns the CMOS ports. Bit 7 of the index port is
        // the NMI mask; leave NMIs enabled.
        unsafe {
            outb(0x70, index & 0x7F);
            inb(0x71)
        }
    }
    unsafe fn snapshot() -> [u8; 7] {
        // SAFETY: forwarded.
        unsafe {
            let mut spins = 0;
            while register(0x0A) & 0x80 != 0 && spins < 1_000_000 {
                spins += 1;
            }
            [register(0x00), register(0x02), register(0x04), register(0x07), register(0x08), register(0x09), register(0x32)]
        }
    }

    // SAFETY: forwarded.
    let raw = unsafe {
        let mut last = snapshot();
        let mut tries = 0;
        loop {
            let next = snapshot();
            if next == last || tries > 8 {
                break next;
            }
            last = next;
            tries += 1;
        }
    };
    // SAFETY: forwarded.
    let status_b = unsafe { register(0x0B) };
    let binary = status_b & 0x04 != 0;
    let hour_24 = status_b & 0x02 != 0;
    let decode = |value: u8| if binary { value as u64 } else { ((value >> 4) * 10 + (value & 0x0F)) as u64 };

    let second = decode(raw[0]);
    let minute = decode(raw[1]);
    let pm = raw[2] & 0x80 != 0;
    let mut hour = decode(raw[2] & 0x7F);
    if !hour_24 {
        hour %= 12;
        if pm {
            hour += 12;
        }
    }
    let day = decode(raw[3]);
    let month = decode(raw[4]);
    let century = if raw[6] != 0 && raw[6] != 0xFF { decode(raw[6]) } else { 20 };
    let year = century * 100 + decode(raw[5]);

    if !(1..=31).contains(&day) || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 60 || year < 1970 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Days from 1970-01-01 to the given proleptic Gregorian date (Howard
/// Hinnant's `days_from_civil`, restricted to dates after the epoch).
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Microseconds since [`init`].
pub fn now_us() -> u64 {
    now_ns() / NANOS_PER_MICRO
}

/// Milliseconds since [`init`].
pub fn now_ms() -> u64 {
    now_ns() / NANOS_PER_MILLI
}

/// Measured TSC frequency in hertz, or zero before calibration.
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

/// Busy-wait for `ns` nanoseconds. Only for bring-up paths that cannot block.
pub fn spin_ns(ns: u64) {
    let deadline = now_ns() + ns;
    while now_ns() < deadline {
        cpu::pause();
    }
}

// ---------------------------------------------------------------------------
// Sleeping until a deadline
// ---------------------------------------------------------------------------

/// One thread waiting for the clock to reach `deadline_ns`.
///
/// The reference is weak for the same reason a wait queue's is: a thread that
/// is destroyed while sleeping must not be kept alive by the fact that it was.
struct Sleeper {
    deadline_ns: u64,
    thread: Weak<Thread>,
}

/// Everyone waiting on the clock.
///
/// A vector scanned once per tick rather than a heap or a timer wheel. At a
/// thousand ticks a second and a handful of sleepers -- which is what a NodeOS
/// boot has, one per service that polls -- the scan is a few comparisons, and
/// the alternative is a data structure whose correctness under an interrupt
/// would need arguing.
static SLEEPERS: IrqSpinLock<Vec<Sleeper>> = IrqSpinLock::new(Vec::new());

/// Register `thread` to be woken once the clock passes `deadline_ns`.
///
/// The caller blocks itself afterwards, exactly as it would after parking on a
/// wait queue -- and it may park on both, which is what a wait with a timeout
/// is: two things that can end it, whichever comes first.
pub fn sleep_until(thread: &Arc<Thread>, deadline_ns: u64) {
    let mut sleepers = SLEEPERS.lock();
    if let Some(existing) = sleepers.iter_mut().find(|s| s.thread.as_ptr() == Arc::as_ptr(thread)) {
        existing.deadline_ns = deadline_ns;
        return;
    }
    sleepers.push(Sleeper { deadline_ns, thread: Arc::downgrade(thread) });
}

/// Cancel `thread`'s registration, whether or not it has expired.
pub fn cancel_sleep(thread: &Arc<Thread>) {
    SLEEPERS.lock().retain(|s| s.thread.as_ptr() != Arc::as_ptr(thread));
}

/// Wake every thread whose deadline has passed. Called from the timer tick.
///
/// This is what makes a timed wait a *sleep*. Before it existed, a wait with a
/// deadline spun at scheduler granularity -- yield, re-check, yield -- and a
/// service polling a device on a five-millisecond period would take the whole
/// machine with it: the spinning thread was runnable at every scheduling
/// decision, so nothing else with work to do ever got picked. A sound card
/// being fed on time is not a reason for the rest of userspace to stop.
pub fn wake_expired() {
    let now = now_ns();
    let expired: Vec<Arc<Thread>> = {
        let mut sleepers = SLEEPERS.lock();
        let mut expired = Vec::new();
        sleepers.retain(|sleeper| {
            if sleeper.deadline_ns > now {
                return true;
            }
            if let Some(thread) = sleeper.thread.upgrade() {
                expired.push(thread);
            }
            false
        });
        expired
    };
    // Woken outside the lock: `wake` takes the run queue's, and holding both
    // in one order here and the other order anywhere else is how a kernel
    // deadlocks under interrupt.
    for thread in expired {
        crate::sched::wake(&thread);
    }
}
