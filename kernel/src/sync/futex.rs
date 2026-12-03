//! Futexes: sleeping on a word of user memory.
//!
//! `futex_wait(addr, expected, deadline)` blocks while the `u32` at `addr`
//! still holds `expected`; `futex_wake(addr, count)` wakes up to `count` of
//! the threads blocked on it. That is the whole primitive a C runtime builds
//! mutexes, condition variables, `pthread_join` and `Once` on, and the reason
//! it has to be in the kernel is the lost wakeup: the check and the sleep
//! must be atomic with respect to a wake.
//!
//! # Keys
//!
//! A futex is named by the memory behind the address, not the address: the
//! memory object's koid and the byte offset into it. Two processes mapping
//! the same object at different addresses then share a futex, as Zircon's do.
//! A private copy-on-write mapping shares the key with every other mapping
//! of the same object; that only ever costs a spurious wakeup, because each
//! waiter re-reads its own word.
//!
//! # Ordering
//!
//! A waiter parks itself *before* it reads the word. A waker that stores a
//! new value and then wakes either finds the waiter parked (and wakes it, or
//! records a pending wakeup if it has not blocked yet; see
//! `Thread::set_wake_pending`), or ran before the park, in which case the
//! waiter's read sees the new value and it never sleeps. No lock is held
//! across the read of user memory, which may fault a page in.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use nodeos_abi::Error;

use crate::mm::uaccess;
use crate::obj::KernelObject;
use crate::sync::IrqSpinLock;
use crate::task::thread::Thread;
use crate::{sched, time};

/// `(memory object koid, byte offset)`.
type Key = (u64, u64);

static QUEUES: IrqSpinLock<BTreeMap<Key, Vec<Weak<Thread>>>> = IrqSpinLock::new(BTreeMap::new());

/// Resolve a user address in the calling process to a futex key.
fn key_of(addr: u64) -> Result<Key, Error> {
    if addr % 4 != 0 {
        return Err(Error::InvalidArgument);
    }
    let process = sched::current_process().ok_or(Error::BadState)?;
    let region = process.space().region_at(addr).ok_or(Error::BadAddress)?;
    let offset = addr - region.base + region.vmo_offset;
    Ok((region.vmo.header().koid(), offset))
}

fn park(key: Key, thread: &Arc<Thread>) {
    QUEUES.lock().entry(key).or_default().push(Arc::downgrade(thread));
}

/// Remove `thread` from `key`'s queue. Returns whether it was still there,
/// which is to say whether nobody woke it.
fn unpark(key: Key, thread: &Arc<Thread>) -> bool {
    let mut queues = QUEUES.lock();
    let Some(queue) = queues.get_mut(&key) else { return false };
    let before = queue.len();
    queue.retain(|w| w.as_ptr() != Arc::as_ptr(thread));
    let removed = queue.len() != before;
    if queue.is_empty() {
        queues.remove(&key);
    }
    removed
}

/// `futex_wait(addr, expected, deadline_ns)`.
///
/// Returns `Ok(0)` when woken (spuriously included: callers loop),
/// `ShouldRetry` if the word no longer held `expected`, and `TimedOut` once
/// the monotonic clock passes a non-zero `deadline_ns`.
pub fn wait(addr: u64, expected: u32, deadline_ns: u64) -> Result<i64, Error> {
    let key = key_of(addr)?;
    let thread = sched::current_thread().ok_or(Error::BadState)?;

    if thread.upcall_pending() {
        return Err(Error::Interrupted);
    }
    park(key, &thread);
    let current = match uaccess::read_struct::<u32>(addr) {
        Ok(value) => value,
        Err(error) => {
            unpark(key, &thread);
            return Err(error);
        }
    };
    if current != expected {
        unpark(key, &thread);
        return Err(Error::ShouldRetry);
    }
    if deadline_ns != 0 {
        if time::now_ns() >= deadline_ns {
            unpark(key, &thread);
            return Err(Error::TimedOut);
        }
        time::sleep_until(&thread, deadline_ns);
    }
    sched::block_current();
    if deadline_ns != 0 {
        time::cancel_sleep(&thread);
    }
    let not_woken = unpark(key, &thread);
    if not_woken && thread.upcall_pending() {
        return Err(Error::Interrupted);
    }
    if not_woken && deadline_ns != 0 && time::now_ns() >= deadline_ns {
        return Err(Error::TimedOut);
    }
    Ok(0)
}

/// `futex_wake(addr, count)`. Returns the number of threads woken.
pub fn wake(addr: u64, count: u32) -> Result<i64, Error> {
    let key = key_of(addr)?;
    let woken: Vec<Arc<Thread>> = {
        let mut queues = QUEUES.lock();
        let Some(queue) = queues.get_mut(&key) else { return Ok(0) };
        let mut woken = Vec::new();
        while woken.len() < count as usize && !queue.is_empty() {
            if let Some(thread) = queue.remove(0).upgrade() {
                woken.push(thread);
            }
        }
        if queue.is_empty() {
            queues.remove(&key);
        }
        woken
    };
    // Outside the lock, as `WaitQueue::wake_all` does: `wake` takes the run
    // queue's lock. A thread that has parked but not yet blocked is counted:
    // `wake` records the wakeup and its `block_current` returns at once.
    for thread in &woken {
        sched::wake(thread);
    }
    Ok(woken.len() as i64)
}
