//! The kernel's minimal in-kernel device support.
//!
//! NodeOS keeps two output drivers in the kernel -- the debug UART, and the
//! boot framebuffer as a log console for machines without one -- because the
//! panic path must not depend on userspace being alive. Everything else
//! (block, network, input, GPU, timers beyond the scheduler tick) is a
//! userspace service holding an `Irq` and `Device` capability.

pub mod fbcon;
pub mod serial;
