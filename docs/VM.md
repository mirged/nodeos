# Linux as a guest: the hypervisor and `vm`

NodeOS can run a whole, unmodified Linux kernel as a hardware-virtualized
guest, the way WSL2 runs one under Hyper-V. This is the other route to Linux
software. liblx (docs/MUSL.md) *translates* Linux system calls, like WSL1.
Here Linux answers its own system calls, and NodeOS only virtualizes the
machine underneath it.

```
make run-vm          # then, at the NodeOS shell:  vm
make test-vm         # headless: boot, run a script, type at the guest's shell
```

Both need KVM on the host with nested virtualization
(`/sys/module/kvm_intel/parameters/nested` = `Y`), because NodeOS itself runs
in QEMU and the guest is a VM inside it. Under TCG, or on a host without
nesting, the kernel finds no VMX: its self-test says so and skips, and `vm`
says so and exits.

## The two halves

**The kernel (`kernel/src/hv/`)** adds two object types and six syscalls:

| syscall | what it does |
|---|---|
| `guest_create()` | an empty guest physical address space (an EPT hierarchy) |
| `guest_map(guest, vmo, off, gpa, len)` | back guest memory with a memory object the caller holds read+write |
| `vcpu_create(guest)` | a virtual CPU: a VMCS and a register file |
| `vcpu_run(vcpu, &run)` | enter the guest on this thread until something needs the monitor |
| `vcpu_get_state` / `vcpu_set_state` | segments, descriptor tables, CR0/3/4, EFER |

This is the KVM shape. `vcpu_run` returns for port I/O, an access to
unbacked guest memory, `cpuid`, MSRs the kernel does not own, `hlt`, and the
caller's deadline. It also returns when the host wants the thread back (a
reschedule or an upcall); the monitor then simply runs it again. The kernel
handles only what only it can: control registers, `EFER` and the `SYSCALL`
MSRs (they live in hardware while the guest runs), `xsetbv`, debug
registers, filling guest memory in on first touch (2 MiB at a time), and
injecting the interrupt the monitor queued as soon as the guest's `IF`
allows. Guest pages are held by frame reference while mapped, so a page the
guest can reach is never handed to anyone else.

Creating a guest needs the `VIRTUALIZE` capability class. The shell holds
it, so programs it runs can ask for it. A guest has no authority on the host:
its memory is memory the monitor gave it, and its CPU time is the monitor
thread's.

**The monitor (`user/vm/`)** is an ordinary NodeOS program:

- `boot.rs` follows the x86 64-bit boot protocol. The bzImage's
  protected-mode part goes at its preferred address, then come the zero page
  (setup header, e820 map, command line, initramfs), a GDT with `__BOOT_CS`
  0x10 and `__BOOT_DS` 0x18, and identity-mapped page tables. The CPU starts
  in long mode at `startup_64` with RSI pointing at the zero page.
- `devices.rs` models a PC with no APIC: two 8259s, an 8254 (periodic and
  one-shot channel 0, channel 2 gated through port 0x61), a 16550A on
  0x3F8/IRQ 4, and the CMOS clock.
- `cpu.rs` filters `cpuid`. It hides the APIC, x2APIC, VMX, MONITOR, PCID,
  PKU, XSAVES and perfmon, reports the brand as `NodeOS Virtual Core`, and sets
  the hypervisor bit. It also states the TSC frequency in leaf 0x15, measured
  against the NodeOS clock, so Linux never calibrates against a timer.

The guest's serial port is the NodeOS console: output is written to it, and
key presses are polled every 10 ms and fed to the UART. Every guest line is
also mirrored to the kernel log as `vm: | …`, which is what the headless
test reads.

```
vm [-m MiB] [-k kernel] [-i initrd|none] [-a cmdline] [-e more-cmdline]
```

Defaults: 256 MiB, `/system/vm/vmlinuz`, `/system/vm/initrd.gz`, and
`console=ttyS0 noapic nolapic acpi=off pci=off tsc=reliable …`.

## The guest

`scripts/build-vm-initrd.sh` copies this host's newest `/boot/vmlinuz-*`
and packs this host's static busybox and fastfetch, with fastfetch's shared
libraries and a small `/init`, into `build/vm/initrd.gz`. Install them with
`apt install busybox-static fastfetch`. Debian's stock kernel needs nothing
special: the 8250 driver is built in. Both files are built on demand and put
in `/system/vm` by `make run-vm` / `make test-vm`. They are host software,
packaged like the hollywood bundle, and are not part of this tree.

## What is not here yet

- **One vCPU.** There is no APIC, so there are no IPIs and no SMP guest.
  The next step is an in-kernel local APIC (or x2APIC MSR emulation) with
  the TSC-deadline timer, which also removes the PIT round trips.
- **No virtio.** `pci=off`, no MMIO decoding. A virtio-pci transport (its
  legacy I/O BAR needs no instruction decoding) would bring virtio-console,
  virtio-fs (built into Debian's kernel) to share NodeOS's filesystem, and
  virtio-vsock for a WSL-style "run this Linux command from NodeOS".
- **No root filesystem but the initramfs**, and so no persistence.
- **No power-off device.** With ACPI off, `poweroff` halts, and the monitor
  treats a halt with interrupts disabled as the end.
- **No graphics.** WSLg's route (Wayland over virtio, or vsock) would fit
  the display service's protocol, but nothing connects them today.
