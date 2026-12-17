//! The scheduler.
//!
//! # Interrupt discipline
//!
//! The NodeOS kernel runs with interrupts *disabled*. Userspace runs with them
//! enabled; a trap or syscall enters through a gate that clears `IF`, and the
//! kernel does not set it again until it leaves. There are exactly two
//! exceptions, both explicit: the idle loop's `sti; hlt`, and a kernel thread
//! that has opted in.
//!
//! That single decision buys a lot:
//!
//! * No nested interrupt handlers, so no re-entrancy analysis for every
//!   spin lock in the kernel.
//! * No red-zone hazard from an interrupt landing inside a compiler-generated
//!   leaf function.
//! * Context switching is not a special case: a switch can only happen where
//!   the kernel chose to allow one.
//!
//! The cost is interrupt latency bounded by the longest kernel operation, which
//! for a microkernel whose operations are "copy a message" and "map a page" is
//! a few microseconds. Real-time work is served by *preemption points*, not by
//! preemptible kernel code.

pub mod params;
pub mod runqueue;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::x86_64::percpu::{self, MAX_CPUS};
use crate::arch::x86_64::trap::TrapFrame;
use crate::arch::x86_64::{cpu, interrupt, segmentation};
use crate::obj::KernelObject;
use crate::sync::{IrqSpinLock, Once};
use crate::task::process::Process;
use crate::task::thread::{Thread, ThreadEntry, ThreadState};
use crate::time;

pub use params::{SchedClass, SchedParams};
pub use runqueue::RunQueue;

/// Per-CPU scheduler state.
struct CpuScheduler {
    queue: IrqSpinLock<RunQueue>,
    current: IrqSpinLock<Option<Arc<Thread>>>,
    idle: IrqSpinLock<Option<Arc<Thread>>>,
    /// Threads that have exited and are waiting to have their stacks reclaimed.
    /// A thread cannot free its own kernel stack while standing on it, so the
    /// next thread to run does it.
    reaper: IrqSpinLock<Vec<Arc<Thread>>>,
    /// Timestamp of the last scheduling decision, for CPU accounting.
    last_switch_ns: IrqSpinLock<u64>,
    /// The thread this CPU last switched away from, until the switch is
    /// complete and its `on_cpu` can be cleared ([`finish_switch`]).
    prev: IrqSpinLock<Option<Arc<Thread>>>,
    /// The process whose page tables this CPU has loaded in CR3.
    ///
    /// Holding it keeps those tables alive while they are loaded. A thread
    /// that exits runs on until its last `schedule`, still on its process's
    /// tables, and by then the parent may have closed its handle -- the last
    /// one but this. Freed tables under a running CPU are a triple fault the
    /// first time it misses the TLB.
    loaded: IrqSpinLock<Option<Arc<Process>>>,
    /// Whether this CPU runs the scheduler, so threads may be queued here.
    online: AtomicBool,
    /// Whether this CPU is running a thread other than its idle thread:
    /// placement counts it with the queue.
    busy: AtomicBool,
    /// Whether this CPU is halted with its timer stopped ([`idle_loop`]):
    /// work queued behind a busy CPU has to be pushed to it, since it no
    /// longer wakes up to steal.
    tickless: AtomicBool,
}

impl CpuScheduler {
    const fn new() -> Self {
        Self {
            queue: IrqSpinLock::new(RunQueue::new()),
            current: IrqSpinLock::new(None),
            loaded: IrqSpinLock::new(None),
            idle: IrqSpinLock::new(None),
            reaper: IrqSpinLock::new(Vec::new()),
            last_switch_ns: IrqSpinLock::new(0),
            prev: IrqSpinLock::new(None),
            online: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            tickless: AtomicBool::new(false),
        }
    }
}

static SCHEDULERS: [CpuScheduler; MAX_CPUS] = [const { CpuScheduler::new() }; MAX_CPUS];
static KERNEL_PROCESS: Once<Arc<Process>> = Once::new();
static ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Whether idle CPUs other than the boot CPU stop their tick (`nodeos.tickless=off` clears it).
static TICKLESS: AtomicBool = AtomicBool::new(true);

/// Keep every CPU's tick running, idle or not.
pub fn disable_tickless() {
    TICKLESS.store(false, Ordering::Relaxed);
}

/// Wake one CPU that is idle with its tick stopped, so that it steals the
/// work waiting on `cpu`'s queue.
fn kick_tickless(cpu: usize) {
    let Some(target) = (0..MAX_CPUS).find(|c| *c != cpu && scheduler(*c).tickless.load(Ordering::Acquire)) else {
        return;
    };
    // Cleared here, so that the next busy tick picks a different CPU rather
    // than sending this one a second IPI before it has woken.
    scheduler(target).tickless.store(false, Ordering::Release);
    if let Some(block) = percpu::by_id(target) {
        // SAFETY: every online CPU has the reschedule vector installed.
        unsafe { crate::arch::x86_64::apic::send_reschedule(block.lapic_id.load(Ordering::Relaxed)) };
    }
}

fn this_cpu() -> usize {
    if percpu::is_ready() {
        percpu::current().cpu_id.load(Ordering::Relaxed) as usize
    } else {
        0
    }
}

fn scheduler(cpu: usize) -> &'static CpuScheduler {
    &SCHEDULERS[cpu.min(MAX_CPUS - 1)]
}

/// The kernel's pseudo-process, owner of kernel threads.
pub fn kernel_process() -> &'static Arc<Process> {
    KERNEL_PROCESS.get()
}

/// The thread currently running on this CPU.
pub fn current_thread() -> Option<Arc<Thread>> {
    scheduler(this_cpu()).current.lock().clone()
}

/// The process the current thread belongs to.
pub fn current_process() -> Option<Arc<Process>> {
    current_thread().and_then(|t| t.process())
}

/// Whether the scheduler has been started.
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Start the scheduler on the boot CPU.
///
/// The context that calls this becomes the CPU's idle thread, which is why it
/// must be the boot path and not a helper: the current stack becomes the idle
/// thread's stack.
///
/// # Safety
/// Must run once per CPU, with interrupts disabled, after the memory manager
/// and the timer are up.
pub unsafe fn init_boot_cpu() {
    let kernel = Process::new_kernel();
    KERNEL_PROCESS.init(kernel.clone());

    // SAFETY: we are executing on the boot stack, which becomes the idle
    // thread's stack; the scheduler has not started, so nothing else can be
    // running on this CPU.
    let idle = unsafe { Thread::adopt_current(&kernel, "idle/0", SchedParams::idle()) };
    let cpu = this_cpu();
    *scheduler(cpu).idle.lock() = Some(idle.clone());
    *scheduler(cpu).current.lock() = Some(idle);
    *scheduler(cpu).last_switch_ns.lock() = time::now_ns();

    scheduler(cpu).online.store(true, Ordering::Release);

    // SAFETY: the timer vector already has a handler; this only adds the
    // scheduler's hook to it.
    unsafe { interrupt::set_tick_handler(tick) };
    ENABLED.store(true, Ordering::Release);
}

/// Start the scheduler on an application processor: the calling context
/// (its start-up stack) becomes the CPU's idle thread.
///
/// # Safety
/// Once per AP, with interrupts disabled, after its per-CPU state, IDT and
/// local APIC are up.
pub unsafe fn init_secondary_cpu() {
    let cpu = this_cpu();
    // SAFETY: the start-up stack becomes the idle thread's; nothing else runs
    // on this CPU yet.
    let idle = unsafe { Thread::adopt_current(kernel_process(), "idle", SchedParams::idle()) };
    idle.set_last_cpu(cpu as u32);
    *scheduler(cpu).idle.lock() = Some(idle.clone());
    *scheduler(cpu).current.lock() = Some(idle);
    *scheduler(cpu).last_switch_ns.lock() = time::now_ns();
    scheduler(cpu).online.store(true, Ordering::Release);
}

/// Whether `cpu` runs the scheduler.
pub fn cpu_online(cpu: usize) -> bool {
    cpu < MAX_CPUS && scheduler(cpu).online.load(Ordering::Acquire)
}

/// Nanoseconds `cpu` has spent in its idle thread, as the timer tick
/// charges it.
pub fn idle_ns(cpu: usize) -> u64 {
    if cpu >= MAX_CPUS {
        return 0;
    }
    scheduler(cpu).idle.lock().as_ref().map_or(0, |idle| idle.runtime_ns())
}

/// Number of CPUs running the scheduler.
pub fn online_cpus() -> usize {
    (0..MAX_CPUS).filter(|cpu| scheduler(*cpu).online.load(Ordering::Acquire)).count()
}

/// Called first thing by whatever runs after a context switch: the thread
/// switched away from is no longer on this CPU's stack.
pub fn finish_switch() {
    if let Some(prev) = scheduler(this_cpu()).prev.lock().take() {
        prev.set_on_cpu(false);
    }
}

/// Make sure `thread` (which must not be the caller) is not executing on any
/// CPU: ask its CPU to reschedule, and wait until it has switched away. Used
/// before a killed thread's process frees memory it might still be using.
pub fn wait_off_cpu(thread: &Arc<Thread>) {
    if current_thread().is_some_and(|current| Arc::ptr_eq(&current, thread)) {
        return;
    }
    let mut asked = false;
    while thread.on_cpu() {
        if !asked {
            let cpu = thread.last_cpu() as usize;
            if cpu != this_cpu() {
                if let Some(block) = percpu::by_id(cpu) {
                    // SAFETY: every online CPU has the reschedule vector.
                    unsafe { crate::arch::x86_64::apic::send_reschedule(block.lapic_id.load(Ordering::Relaxed)) };
                }
            }
            asked = true;
        }
        crate::arch::x86_64::smp::service_flush();
        core::hint::spin_loop();
    }
}

/// Whether the calling CPU's current thread has been killed: it must not
/// return to user mode, and leaves through the scheduler instead.
pub fn current_is_dead() -> bool {
    scheduler(this_cpu()).current.lock().as_ref().is_some_and(|t| t.state() == ThreadState::Dead)
}

/// Spawn a kernel thread.
pub fn spawn_kernel_thread(name: &str, func: fn(usize), arg: usize, params: SchedParams) -> Option<Arc<Thread>> {
    let thread = Thread::new(kernel_process(), name, ThreadEntry::Kernel { func, arg }, params)?;
    enqueue(&thread);
    Some(thread)
}

/// Make a thread runnable.
pub fn enqueue(thread: &Arc<Thread>) {
    let params = thread.params();
    thread.timeslice_ns.store(params.class.default_timeslice_ns(), Ordering::Relaxed);
    // Placement policy: keep a thread on the CPU it last ran on when affinity
    // allows, otherwise pick the shortest queue it is permitted to use.
    let preferred = thread.last_cpu();
    let usable = |c: usize| scheduler(c).online.load(Ordering::Acquire) && params.may_run_on(c as u32);
    // The CPU it last ran on, if that CPU is not busier than the idlest one
    // by more than a thread: cache warmth is worth a little waiting, not a
    // whole queue.
    // One queue lock at a time: holding two (or the same one twice, when
    // they are the same CPU's) would deadlock.
    // Load: the threads waiting, and the one running if there is one. A CPU
    // busy with an empty queue is not as free as an idle one.
    let length = |c: usize| scheduler(c).queue.lock().len() + scheduler(c).busy.load(Ordering::Acquire) as usize;
    let idlest = (0..MAX_CPUS).filter(|c| usable(*c)).min_by_key(|c| length(*c)).unwrap_or(0);
    let idlest_len = length(idlest);
    let cpu = if preferred != u32::MAX && usable(preferred as usize) && length(preferred as usize) <= idlest_len {
        preferred as usize
    } else {
        idlest
    };
    thread.set_state(ThreadState::Ready);
    scheduler(cpu).queue.lock().enqueue(thread.clone());
    // Another CPU may be halted in its idle loop: wake it to look.
    if cpu != this_cpu() && percpu::is_ready() {
        if let Some(block) = percpu::by_id(cpu) {
            // SAFETY: every online CPU has the reschedule vector installed.
            unsafe { crate::arch::x86_64::apic::send_reschedule(block.lapic_id.load(Ordering::Relaxed)) };
        }
    }
}

/// Make a blocked thread runnable. Returns `true` if it was actually woken.
///
/// A thread that is *not* blocked yet is the interesting case: it is somewhere
/// between re-checking its condition and [`block_current`], and dropping the
/// wakeup here would leave it asleep on a condition that is already true. The
/// wakeup is recorded on the thread instead, and `block_current` consumes it.
///
/// Exactly one party queues a woken thread, or two CPUs could run it on one
/// stack. A thread woken while it is still on its CPU (it marked itself
/// blocked and is on its way into [`schedule`]) is queued here, by the waker,
/// once that CPU has switched away; `schedule` sees it `Ready` and leaves it
/// alone. The one exception is this CPU's own current thread, interrupted
/// before it reached `schedule`: waiting for it would wait for ourselves, so
/// its block is cancelled instead (`Running`), and `schedule` treats it as
/// preempted.
pub fn wake(thread: &Arc<Thread>) -> bool {
    match thread.state() {
        ThreadState::Blocked => wake_blocked(thread),
        ThreadState::Dead => false,
        _ => {
            // Still running: leave the wakeup where `block_current` looks
            // for it. The thread may have blocked since the state was read,
            // after it looked -- so look again, after publishing the flag.
            // One of the two sides sees the other (both fence between their
            // store and their load); a wakeup both act on costs one spurious
            // pass through the caller's loop.
            thread.set_wake_pending();
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            thread.state() == ThreadState::Blocked && wake_blocked(thread)
        }
    }
}

/// Make a thread seen `Blocked` runnable, if it still is.
fn wake_blocked(thread: &Arc<Thread>) -> bool {
    let here = scheduler(this_cpu()).current.lock().as_ref().is_some_and(|t| Arc::ptr_eq(t, thread));
    if here {
        return thread.transition(ThreadState::Blocked, ThreadState::Running);
    }
    if thread.transition(ThreadState::Blocked, ThreadState::Ready) {
        // It may have blocked on another CPU that is still switching
        // away from it: queueing it before that finishes could let a
        // third CPU run it on the same stack.
        while thread.on_cpu() {
            crate::arch::x86_64::smp::service_flush();
            core::hint::spin_loop();
        }
        enqueue(thread);
        true
    } else {
        false
    }
}

/// Block the current thread until something wakes it.
///
/// The caller must already have parked the thread on whatever wait queue will
/// wake it, *before* calling this, or the wakeup can be lost.
///
/// Returns without blocking if a wakeup arrived while the caller was still
/// deciding to block -- see [`Thread::set_wake_pending`]. Callers are loops
/// that re-check their condition, so an early return costs one extra pass.
pub fn block_current() {
    let Some(thread) = current_thread() else { return };
    // Blocked first, then the check: see `wake`.
    thread.set_state(ThreadState::Blocked);
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    if thread.take_wake_pending() && thread.transition(ThreadState::Blocked, ThreadState::Running) {
        return;
    }
    // Either nothing woke it, or a waker has already moved it to `Ready`
    // and is waiting for this CPU to leave it before queueing it.
    schedule();
}

/// Give up the CPU voluntarily. The thread stays `Running`, which
/// `schedule` reads as "put me back in the queue".
pub fn yield_now() {
    if current_thread().is_none() {
        return;
    }
    schedule();
}

/// Terminate the current thread. Never returns.
pub fn exit_current(code: i64) -> ! {
    let thread = current_thread().expect("exit_current with no current thread");
    thread.set_exit_code(code);
    thread.set_state(ThreadState::Dead);
    thread.header().signals().update(crate::obj::Signals::THREAD_TERMINATED, crate::obj::Signals::NONE);
    if let Some(process) = thread.process() {
        process.thread_exited(&thread);
    }
    // `schedule` does not return here: nothing on this stack is dropped
    // after it, so the reference must go first. The scheduler holds its own.
    drop(thread);
    schedule();
    // `schedule` will never pick a dead thread again, so this is unreachable --
    // but if the scheduler is broken, halting is better than falling through
    // into whatever follows.
    cpu::halt_forever()
}

/// Kill `thread` from outside.
pub fn kill(thread: &Arc<Thread>) {
    thread.set_state(ThreadState::Dead);
    thread.header().signals().update(crate::obj::Signals::THREAD_TERMINATED, crate::obj::Signals::NONE);
    for cpu in 0..MAX_CPUS {
        scheduler(cpu).queue.lock().remove(thread);
    }
}

/// The scheduler tick, called from the timer interrupt.
fn tick(frame: &mut TrapFrame) {
    if !is_enabled() {
        return;
    }
    // Sleepers first: a thread whose deadline has just passed should be on the
    // run queue before this tick decides whether to preempt, or it waits an
    // extra millisecond for no reason.
    time::wake_expired();
    let cpu = this_cpu();
    let sched = scheduler(cpu);

    let now = time::now_ns();
    let delta = {
        let mut last = sched.last_switch_ns.lock();
        let delta = now.saturating_sub(*last);
        *last = now;
        delta
    };

    let Some(current) = sched.current.lock().clone() else { return };
    current.charge(delta);
    crate::prof::sample(frame, cpu, current.pid());

    // Charge virtual runtime inversely to weight: a thread with twice the
    // weight accumulates virtual time at half the rate, so the fair-share queue
    // (ordered by virtual time) gives it twice the CPU.
    let params = current.params();
    if params.class == SchedClass::Normal {
        let weight = params.effective_weight().max(1) as u64;
        let scaled = delta.saturating_mul(params::NICE0_WEIGHT as u64) / weight;
        current.vruntime.fetch_add(scaled, Ordering::Relaxed);
    }
    if params.class == SchedClass::RealTime && params.budget_ns > 0 {
        let mut updated = params;
        updated.budget_used_ns = updated.budget_used_ns.saturating_add(delta);
        current.set_params(updated);
    }

    // Timeslice expiry, or a higher class becoming runnable.
    let remaining = current.timeslice_ns.load(Ordering::Relaxed);
    let expired = if remaining <= delta {
        current.timeslice_ns.store(0, Ordering::Relaxed);
        true
    } else {
        current.timeslice_ns.store(remaining - delta, Ordering::Relaxed);
        false
    };

    let waiting = {
        let queue = sched.queue.lock();
        let preempt = expired || queue.should_preempt(&params) || params.over_budget();
        if preempt {
            percpu::current().need_resched.store(true, Ordering::Relaxed);
        }
        queue.len()
    };
    // Threads are waiting here while some CPU sleeps without a tick: wake
    // it to steal one, as its own tick would have.
    if waiting > 0 {
        kick_tickless(cpu);
    }
}

/// A thread for idle CPU `cpu` from the longest other queue: one that may
/// run here and is not still on the CPU that queued it (a preempted thread
/// is queued before its CPU has switched away from it).
fn steal(cpu: usize) -> Option<Arc<Thread>> {
    let victim = (0..MAX_CPUS)
        .filter(|c| *c != cpu && scheduler(*c).online.load(Ordering::Acquire))
        .max_by_key(|c| scheduler(*c).queue.lock().len())?;
    let mut queue = scheduler(victim).queue.lock();
    let thread = queue.dequeue()?;
    if thread.on_cpu() || !thread.params().may_run_on(cpu as u32) {
        queue.enqueue(thread);
        return None;
    }
    Some(thread)
}

/// Run the scheduler: pick the next thread and switch to it.
///
/// Safe to call from any kernel context that holds no locks.
pub fn schedule() {
    if !is_enabled() {
        return;
    }
    let flags = cpu::interrupts_disable_save();
    let cpu = this_cpu();
    let sched = scheduler(cpu);
    percpu::current().need_resched.store(false, Ordering::Relaxed);

    // Reclaim stacks of threads that exited while running on this CPU.
    let dead: Vec<Arc<Thread>> = core::mem::take(&mut *sched.reaper.lock());
    drop(dead);

    let current = sched.current.lock().clone();
    let next = {
        let mut queue = sched.queue.lock();
        // Put the outgoing thread back before choosing, so that a thread which
        // is still the best candidate simply gets picked again. Only a
        // `Running` one: a `Ready` one blocked and was woken on another CPU,
        // which queues it as soon as this switch is done (`wake`).
        if let Some(thread) = &current {
            match thread.state() {
                ThreadState::Running => {
                    let is_idle = sched
                        .idle
                        .lock()
                        .as_ref()
                        .is_some_and(|idle| Arc::ptr_eq(idle, thread));
                    if !is_idle {
                        thread.set_state(ThreadState::Ready);
                        let params = thread.params();
                        thread
                            .timeslice_ns
                            .store(params.class.default_timeslice_ns(), Ordering::Relaxed);
                        queue.enqueue(thread.clone());
                    }
                }
                _ => {}
            }
        }
        queue.dequeue()
    };
    // Nothing of our own: take work queued behind a busy CPU.
    let next = next.or_else(|| steal(cpu));

    let next = match next {
        Some(thread) => thread,
        None => {
            // Nothing runnable: fall back to the idle thread.
            let idle = sched.idle.lock().clone();
            match idle {
                Some(idle) => idle,
                None => {
                    // SAFETY: restoring the caller's interrupt state.
                    unsafe { cpu::interrupts_restore(flags) };
                    return;
                }
            }
        }
    };

    if let Some(current) = &current {
        if Arc::ptr_eq(current, &next) {
            next.set_state(ThreadState::Running);
            // SAFETY: restoring the caller's interrupt state.
            unsafe { cpu::interrupts_restore(flags) };
            return;
        }
    }

    // Commit the decision before switching stacks: once `switch_to` runs, this
    // function's locals belong to the *outgoing* thread and will not be seen
    // again until it is scheduled back in.
    next.set_state(ThreadState::Running);
    next.set_on_cpu(true);
    next.set_last_cpu(cpu as u32);
    let next_is_idle = sched.idle.lock().as_ref().is_some_and(|idle| Arc::ptr_eq(idle, &next));
    sched.busy.store(!next_is_idle, Ordering::Release);
    let params = next.params();
    next.timeslice_ns.store(params.class.default_timeslice_ns(), Ordering::Relaxed);

    // Traps from ring 3 must land on the incoming thread's kernel stack.
    let stack_top = next.kernel_stack_top();
    // SAFETY: `stack_top` is the top of a stack owned exclusively by `next`.
    unsafe { segmentation::set_kernel_stack(cpu, stack_top) };
    // SAFETY: the syscall entry stub reads this slot.
    unsafe { percpu::current().kernel_rsp.get().write(stack_top) };
    // The incoming thread's userspace thread pointer. `thread_set_fs_base`
    // only accepts canonical lower-half values, so this cannot fault.
    // SAFETY: the kernel never addresses through `FS`.
    unsafe { cpu::wrmsr(cpu::MSR_FS_BASE, next.fs_base()) };

    // Switch address space if the incoming thread lives in a different one.
    if let Some(process) = next.process() {
        let cr3 = process.space().cr3();
        if cpu::read_cr3() != cr3 {
            // SAFETY: `cr3` is a live PML4 whose kernel half is identical to the
            // outgoing one, so the code and stack we are executing on stay
            // mapped across the switch.
            unsafe { cpu::write_cr3(cr3) };
        }
        // Now that the outgoing tables are no longer loaded, they may go
        // (`loaded`). Dropping the last reference frees the process here,
        // with interrupts off; its handles went at `terminate`, so that is
        // only memory going back to the allocator.
        let unloaded = sched.loaded.lock().replace(process);
        drop(unloaded);
    }

    *sched.last_switch_ns.lock() = time::now_ns();

    let next_rsp = next.saved_rsp();
    let outgoing = current.clone();
    *sched.current.lock() = Some(next);
    // Whatever runs next on this CPU clears the outgoing thread's `on_cpu`
    // once this switch has saved its registers.
    *sched.prev.lock() = outgoing.clone();

    match outgoing {
        Some(thread) => {
            // SAFETY: `thread` is the thread executing this code; its saved-
            // stack slot is written only by the switch below.
            let saved_rsp = unsafe { thread.saved_rsp_ptr() };
            if thread.state() == ThreadState::Dead {
                // A dead thread never comes back to this frame, so references
                // held in its locals would never be dropped: the thread, its
                // kernel stack and (through them) its process would leak.
                // `prev` and the reaper keep it alive until the switch is done
                // and the next `schedule` on this CPU frees it.
                sched.reaper.lock().push(thread);
                drop(current);
            } else {
                drop(thread);
            }
            // SAFETY: `saved_rsp` is the slot of the thread executing this very
            // code (kept alive by `prev`), so it is free; `next_rsp` is a
            // kernel stack carrying a valid switch frame. No locks are held
            // across the switch.
            unsafe { crate::task::context::switch_to(saved_rsp, next_rsp) };
            // Back on this thread, possibly on a different CPU.
            finish_switch();
        }
        None => {
            // First entry into the scheduler with no outgoing thread: switch
            // onto `next` and never come back.
            let mut discard = 0u64;
            // SAFETY: `discard` is a real stack slot; nothing will ever read it
            // because there is no outgoing thread to resume.
            unsafe { crate::task::context::switch_to(&mut discard, next_rsp) };
        }
    }

    // SAFETY: we are back on our own stack; restore the caller's flags.
    unsafe { cpu::interrupts_restore(flags) };
}

/// Reschedule if an interrupt handler asked for it. Called at every preemption
/// point: on the way out of a syscall, and in the idle loop.
pub fn preempt_point() {
    if !is_enabled() || !percpu::is_ready() {
        return;
    }
    if percpu::current().need_resched.load(Ordering::Relaxed) || current_is_dead() {
        schedule();
    }
}

/// The idle loop.
///
/// `sti; hlt` is architecturally atomic, so an interrupt cannot arrive between
/// enabling interrupts and halting and thereby be lost.
///
/// **Tickless idle.** A CPU other than the boot CPU that has nothing to run
/// stops its timer before it halts. The boot CPU keeps ticking: it wakes
/// sleepers whose deadlines pass (for every CPU) and drives the fallback
/// clock. A sleeping CPU wakes for any interrupt: the reschedule IPI that
/// [`enqueue`] sends when it queues a thread there, a device, or a busy CPU
/// asking it to steal ([`kick_tickless`]). It restarts its timer first.
pub fn idle_loop() -> ! {
    loop {
        preempt_point();
        let cpu = this_cpu();
        if cpu != 0 && TICKLESS.load(Ordering::Relaxed) && is_enabled() && percpu::is_ready() {
            cpu::interrupts_disable();
            let sched = scheduler(cpu);
            // With interrupts off, nothing can be queued here unseen: a
            // thread queued after this check comes with an IPI, which stays
            // pending and ends the `hlt` at once.
            let nothing = sched.queue.lock().len() == 0 && !percpu::current().need_resched.load(Ordering::Relaxed);
            if nothing {
                sched.tickless.store(true, Ordering::Release);
                crate::arch::x86_64::apic::pause_timer();
                // SAFETY: as below.
                unsafe { cpu::enable_interrupts_and_halt() };
                cpu::interrupts_disable();
                sched.tickless.store(false, Ordering::Release);
                crate::arch::x86_64::apic::resume_timer();
                // Whatever woke us, look at the queues: ours, then others'.
                percpu::current().need_resched.store(true, Ordering::Relaxed);
                // SAFETY: the idle loop is interruptible and holds no locks.
                unsafe { cpu::interrupts_enable() };
                continue;
            }
            // SAFETY: the idle loop is interruptible and holds no locks.
            unsafe { cpu::interrupts_enable() };
            continue;
        }
        // SAFETY: the idle loop is by definition an interruptible context, and
        // holds no locks.
        unsafe { cpu::enable_interrupts_and_halt() };
    }
}

/// Per-class runnable counts on `cpu`, for diagnostics and self-tests.
pub fn queue_counts(cpu: usize) -> [usize; 4] {
    scheduler(cpu).queue.lock().counts()
}

/// Total runnable threads across all online CPUs.
pub fn runnable() -> usize {
    (0..percpu::online_cpus()).map(|c| scheduler(c).queue.lock().len()).sum()
}
