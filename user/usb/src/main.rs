//! `usb`: USB keyboards and mice, on real machines.
//!
//! QEMU's machine has a PS/2 keyboard and mouse, and so did NodeOS. A laptop
//! has a PS/2 keyboard at best, and a desktop usually none: what people type
//! on is USB. This service drives every xHCI controller the kernel found
//! (`xhci`), recognises keyboards and mice -- directly on a port or behind
//! hubs -- and feeds what they report to the display broker through the same
//! keyboard and mouse devices the PS/2 controller does (`hid`).
//!
//! The launcher grants, in order: the keyboard device and the mouse device
//! (both with `WRITE`), then one device per xHCI controller.

#![no_std]
#![no_main]

extern crate alloc;

mod dma;
mod hid;
mod xhci;

use alloc::format;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use libnode::abi::Signals;
use libnode::device::Device;
use libnode::wait::wait_any;
use libnode::{println, Channel, Env};
use nodeos_abi::HandleValue;

/// Where translated input goes.
pub struct Input {
    pub keyboard: Device,
    pub mouse: Device,
}

/// How often the controllers are polled.
const POLL_MS: u64 = 1;

libnode::main! {
    fn main(env: Env) -> i32 {
        run(env)
    }
}

fn run(mut env: Env) -> i32 {
    let (Some(keyboard), Some(mouse)) = (env.take_extra(0), env.take_extra(0)) else {
        println!("usb: no keyboard and mouse devices granted; exiting");
        return 1;
    };
    let input = Input { keyboard: Device::from_handle(keyboard), mouse: Device::from_handle(mouse) };

    // A channel nobody writes to, to sleep on with a deadline.
    match Channel::create() {
        Ok((sleeper, other)) => {
            SLEEPER.store(sleeper.handle().raw().0, Ordering::Relaxed);
            core::mem::forget(sleeper);
            core::mem::forget(other);
        }
        Err(error) => {
            println!("usb: cannot create a channel ({error:?}); exiting");
            return 1;
        }
    }

    let mut controllers = Vec::new();
    while let Some(handle) = env.take_extra(0) {
        let name = format!("usb{}", controllers.len());
        match xhci::Controller::new(Device::from_handle(handle), name.clone()) {
            Ok(controller) => controllers.push(controller),
            Err(error) => println!("{name}: not started ({error:?})"),
        }
    }
    if controllers.is_empty() {
        println!("usb: no USB controller to drive");
        return 0;
    }

    loop {
        for controller in &mut controllers {
            controller.service(&input);
        }
        sleep_ms(POLL_MS);
    }
}

static SLEEPER: AtomicU32 = AtomicU32::new(0);

/// Nanoseconds since boot.
pub fn now() -> u64 {
    libnode::clock_ns()
}

/// Sleep for about `ms` milliseconds (the kernel's tick is one).
pub fn sleep_ms(ms: u64) {
    let handle = HandleValue(SLEEPER.load(Ordering::Relaxed));
    let _ = wait_any(&[(handle, Signals::READABLE)], now() + ms * 1_000_000);
}
