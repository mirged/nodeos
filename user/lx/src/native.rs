//! NodeOS itself, for a Linux program that knows it is running on NodeOS.
//!
//! liblx answers Linux system calls, and most programs need nothing else. A
//! program written for NodeOS as well -- a window manager that talks to the
//! display broker, say -- needs the handles and channels underneath. These
//! functions are that door, kept narrow: the display connection the program
//! was started with, a descriptor `poll` can wait on for any handle, and
//! messages and memory objects on handles the program already holds.
//! Nothing here grants authority a program did not have.
//!
//! Every function returns a negative errno on failure, like a system call.
//! The C declarations:
//!
//! ```c
//! struct nodeos_message { uint32_t kind, flags, payload_len, handle_count; };
//! uint32_t nodeos_display(void);
//! int      nodeos_handle_fd(uint32_t handle);
//! long     nodeos_send(uint32_t channel, uint32_t kind, const void *payload, size_t len,
//!                      const uint32_t *handles, size_t handle_count);
//! long     nodeos_call(uint32_t channel, uint32_t kind, const void *payload, size_t len,
//!                      const uint32_t *handles, size_t handle_count,
//!                      void *reply, size_t reply_cap, uint32_t *reply_handles,
//!                      size_t reply_handle_cap, struct nodeos_message *info);
//! long     nodeos_receive(uint32_t channel, void *out, size_t cap, uint32_t *handles,
//!                         size_t handle_cap, struct nodeos_message *info);
//! long     nodeos_map(uint32_t vmo, uint64_t size);       /* address */
//! long     nodeos_unmap(uint64_t address, uint64_t size);
//! long     nodeos_close(uint32_t handle);
//! ```
//!
//! (The symbols carry a `__` prefix, like liblx's other entry points.)

use alloc::vec::Vec;
use core::mem::ManuallyDrop;

use libnode::abi::message::MessageFlags;
use libnode::abi::types::{MapFlags, MapWindow};
use libnode::abi::HandleValue;
use libnode::mem::Vmo;
use libnode::{Channel, Error, Handle, Message};

use crate::errno::{from_error, EAGAIN, EINVAL};

/// What a received message was, beside its bytes and handles.
#[repr(C)]
pub struct NodeMessage {
    pub kind: u32,
    pub flags: u32,
    pub payload_len: u32,
    pub handle_count: u32,
}

fn channel(raw: u32) -> ManuallyDrop<Channel> {
    ManuallyDrop::new(Channel::from_handle(Handle::from_raw(HandleValue(raw))))
}

/// Build a message from C arguments. The handles are transferred.
///
/// # Safety
/// `payload` must hold `len` bytes and `handles` `count` values.
unsafe fn message(kind: u32, payload: *const u8, len: usize, handles: *const u32, count: usize) -> Option<Message> {
    if len > libnode::abi::message::MAX_PAYLOAD || count > libnode::abi::message::MAX_HANDLES {
        return None;
    }
    let mut m = Message::new(kind);
    if len > 0 {
        // SAFETY: the caller's contract.
        m = m.with_payload(unsafe { core::slice::from_raw_parts(payload, len) });
    }
    for i in 0..count {
        // SAFETY: the caller's contract.
        let raw = unsafe { *handles.add(i) };
        m = m.with_handle(Handle::from_raw(HandleValue(raw)));
    }
    Some(m)
}

/// Copy a received message out to C buffers. The handles become the
/// caller's.
///
/// # Safety
/// `out` must hold `cap` bytes, `handles` `handle_cap` values, and `info`
/// one [`NodeMessage`].
unsafe fn deliver(m: Message, out: *mut u8, cap: usize, handles: *mut u32, handle_cap: usize, info: *mut NodeMessage) -> i64 {
    let n = m.payload.len().min(cap);
    // SAFETY: the caller's contract.
    unsafe {
        core::ptr::copy_nonoverlapping(m.payload.as_ptr(), out, n);
        *info = NodeMessage { kind: m.kind, flags: m.flags.0, payload_len: n as u32, handle_count: 0 };
    }
    let mut count = 0;
    for handle in m.handles {
        if count < handle_cap {
            // SAFETY: the caller's contract.
            unsafe { *handles.add(count) = handle.into_raw().0 };
            count += 1;
        }
        // Handles beyond the buffer are closed when `handle` drops.
    }
    // SAFETY: the caller's contract.
    unsafe { (*info).handle_count = count as u32 };
    n as i64
}

/// The display connection this program was started with, or 0. Taking it
/// turns off liblx's own Wayland compositor, which would otherwise read the
/// same channel.
#[no_mangle]
pub extern "C" fn __nodeos_display() -> u32 {
    crate::wl::take_display()
}

/// A descriptor for a handle: `poll` reports it readable when the handle is
/// (a channel with a message waiting, or whose peer closed). Reading and
/// writing it fail; closing it leaves the handle open.
#[no_mangle]
pub extern "C" fn __nodeos_handle_fd(handle: u32) -> i32 {
    crate::fs::handle_fd(handle) as i32
}

/// Send a message without waiting.
///
/// # Safety
/// As for [`message`].
#[no_mangle]
pub unsafe extern "C" fn __nodeos_send(raw: u32, kind: u32, payload: *const u8, len: usize, handles: *const u32, count: usize) -> i64 {
    // SAFETY: forwarded contract.
    let Some(m) = (unsafe { message(kind, payload, len, handles, count) }) else { return -EINVAL };
    match channel(raw).send(m) {
        Ok(()) => 0,
        Err(error) => -from_error(error),
    }
}

/// Send a request and wait for its reply. Returns the reply's payload length.
/// An error reply's status comes back as a negative errno.
///
/// # Safety
/// As for [`message`] and [`deliver`].
#[no_mangle]
pub unsafe extern "C" fn __nodeos_call(
    raw: u32,
    kind: u32,
    payload: *const u8,
    len: usize,
    handles: *const u32,
    count: usize,
    out: *mut u8,
    cap: usize,
    out_handles: *mut u32,
    handle_cap: usize,
    info: *mut NodeMessage,
) -> i64 {
    // SAFETY: forwarded contract.
    let Some(m) = (unsafe { message(kind, payload, len, handles, count) }) else { return -EINVAL };
    match channel(raw).call_with(m, cap.max(64), handle_cap) {
        Ok(reply) if reply.flags.contains(MessageFlags::ERROR) => {
            let error = libnode::abi::proto::decode_error(&reply.payload).unwrap_or(Error::BadState);
            -from_error(error)
        }
        // SAFETY: forwarded contract.
        Ok(reply) => unsafe { deliver(reply, out, cap, out_handles, handle_cap, info) },
        Err(error) => -from_error(error),
    }
}

/// Take the next message, without waiting: `-EAGAIN` when there is none.
///
/// # Safety
/// As for [`deliver`].
#[no_mangle]
pub unsafe extern "C" fn __nodeos_receive(raw: u32, out: *mut u8, cap: usize, handles: *mut u32, handle_cap: usize, info: *mut NodeMessage) -> i64 {
    match channel(raw).receive_with(cap, handle_cap, true) {
        // SAFETY: forwarded contract.
        Ok(m) => unsafe { deliver(m, out, cap, handles, handle_cap, info) },
        Err(Error::ShouldWait) => -EAGAIN,
        Err(error) => -from_error(error),
    }
}

/// Map `size` bytes of a memory object, shared and writable, and return the
/// address. The handle stays open; [`__nodeos_unmap`] and [`__nodeos_close`]
/// undo the two.
#[no_mangle]
pub extern "C" fn __nodeos_map(raw: u32, size: u64) -> i64 {
    let vmo = ManuallyDrop::new(Vmo::from_handle(Handle::from_raw(HandleValue(raw)), size));
    let flags = MapFlags::READ.or(MapFlags::WRITE).or(MapFlags::SHARED).or(MapFlags::POPULATE);
    match vmo.map(0, size, flags, MapWindow::Shared) {
        Ok(mapping) => {
            let base = mapping.base();
            core::mem::forget(mapping);
            base as i64
        }
        Err(error) => -from_error(error),
    }
}

#[no_mangle]
pub extern "C" fn __nodeos_unmap(address: u64, size: u64) -> i64 {
    crate::mm::munmap(address, size.div_ceil(4096) * 4096)
}

#[no_mangle]
pub extern "C" fn __nodeos_close(raw: u32) -> i64 {
    drop(Handle::from_raw(HandleValue(raw)));
    0
}

/// Handles that `poll` waits on beside the relay channels: the ones behind
/// [`__nodeos_handle_fd`] descriptors that were not yet ready.
pub(crate) type Waits = Vec<(HandleValue, libnode::abi::Signals)>;
