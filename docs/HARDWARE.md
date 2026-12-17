# NodeOS on a real machine

NodeOS was written against QEMU. This is what it takes to boot it on a real
PC from a USB stick, what works there, and what does not yet. The machine it
was prepared for is an HP Victus 15-fa1 (Intel i5-13500H with Iris Xe, an RTX
4050 Laptop GPU, HDMI wired to the RTX), but nothing here is specific to it.

## Booting it

```sh
make usb                      # build/nodeos-usb.img, about 320 MB
lsblk                         # find the stick: /dev/sdX, NOT your disk
sudo dd if=build/nodeos-usb.img of=/dev/sdX bs=4M conv=fsync status=progress
```

Then, on the machine:

1. **Turn Secure Boot off** in the firmware setup (on HP laptops: F10 at
   power-on, *Security* -> *Secure Boot Configuration*). Nothing on the stick
   is signed, and with Secure Boot on the firmware will not start it.
2. Plug in the HDMI monitor, the USB keyboard and the mouse *before* powering
   on.
3. Boot from the stick (HP: F9 at power-on for the boot menu; pick the USB
   drive, "UEFI" if it is listed twice).
4. The built-in screen shows `nodeboot` for three seconds. Then the HDMI
   monitor shows GRUB's menu, and after five seconds (or Enter) NodeOS.

Loading takes a little while: GRUB reads the whole 256 MiB disk image off
the stick before the kernel starts.

## The external monitor

On most laptops with two GPUs the built-in screen is wired to the integrated
GPU and the HDMI port to the discrete one. The firmware starts only the
integrated GPU's display driver (its *GOP*), GRUB uses the first GOP it
finds, and the kernel draws into whatever framebuffer GRUB leaves -- so the
HDMI monitor would stay dark. NodeOS has no GPU drivers; the only thing that
can light that port before the kernel runs is the discrete GPU's own UEFI
driver.

So the stick boots `nodeboot` (`tools/nodeboot`) first, as
`\EFI\BOOT\BOOTX64.EFI`. It:

1. connects every UEFI driver to every controller, which starts the discrete
   GPU's GOP if the firmware has it;
2. failing that, loads the GOP driver out of the GPU's option ROM;
3. lists every GOP, which GPU it belongs to and whether a monitor answered
   with an EDID;
4. picks the external monitor's GOP and disconnects every other GPU's, so
   GRUB can only find that one;
5. writes what it saw to `\EFI\NODEOS\NODEBOOT.LOG` on the stick, and starts
   GRUB.

The choice is `\EFI\NODEOS\DISPLAY.CFG` on the stick:

| Setting | Meaning |
| --- | --- |
| `auto` (default) | the external monitor, if one answered; otherwise leave things alone |
| `external` | the discrete GPU's output even without an EDID |
| `internal` | the built-in screen |

During the three-second countdown, **E** and **I** choose for one boot.

**If the HDMI monitor stays dark**, boot once more with **I** pressed (the
built-in screen will work), then mount the stick on another computer and
read `EFI/NODEOS/NODEBOOT.LOG`. It lists every display output the firmware
offered. If the discrete GPU is not in it, the firmware never gave it a
driver: look for a *MUX* or *discrete graphics* switch in the firmware setup
(some HP models have one), which puts both screens on the discrete GPU.

GRUB sets 1920x1080 where the display offers it, falling back through the
common sizes (`grub/grub-usb.cfg`). The framebuffer is mapped
write-combining (a PAT entry the kernel reprograms), which matters on a
discrete GPU, where every pixel crosses PCIe.

## Keyboard and mouse

`usb` (`user/usb`) is an xHCI driver: every USB 3 controller the kernel finds
is handed to it. It takes the controller over from the firmware, enumerates
what is plugged in -- directly or behind USB 2.0 hubs, including the USB 2.0
half of a USB 3 hub -- and drives keyboards and mice through the HID boot
protocol, which nearly every keyboard and mouse supports. Plugging and
unplugging while NodeOS runs works.

Reports are translated into the PS/2 byte streams the display broker already
reads (set 1 scancodes, three-byte mouse packets) and queued on the same
kernel devices the PS/2 controller feeds, so a laptop's built-in keyboard
(usually PS/2 inside) and a USB one work side by side. USB keyboards do not
repeat held keys; the driver repeats them itself, at the PS/2 rate.

Not supported: the mouse wheel and extra buttons (the boot protocol has
neither), keyboards that only speak the report protocol (rare), keyboard
LEDs, and the touchpad (on most laptops it is I2C, not PS/2 or USB).

## The disk

There is no NVMe, SATA or USB storage driver yet, so the disk image travels
on the stick as a GRUB module, and the kernel serves it from RAM as a
`RAM_DISK` device; `fs` mounts it as it would the virtio disk. Everything
works, and **every change is lost at power-off**. The laptop's own disk is
never touched.

## Real-hardware fixes in the kernel

QEMU is forgiving in ways laptops are not. What changed:

* **Above 1 GiB.** The boot page tables identity-mapped the first 1 GiB, and
  UEFI GRUB puts the Multiboot2 information and the modules near the top of
  low memory. They now map 4 GiB.
* **64-bit BARs.** PCI BARs above 4 GiB (every BAR that matters on a modern
  laptop) were read as their low half.
* **No serial port.** The kernel log is drawn on the screen
  (`kernel/src/drivers/fbcon.rs`) until the display service starts, and a
  panic is always drawn. The GRUB entry *show the boot log* keeps it on for
  the whole session.
* **x2APIC.** Firmware may hand over with the local APIC in x2APIC mode,
  where its MMIO page is no longer the APIC. The kernel follows the
  firmware's choice, and reads x2APIC entries in the MADT. `nodeos.x2apic`
  switches to it in QEMU, to test that path.
* **A gated PIT.** Intel firmware can clock-gate the 8254, and then the TSC
  calibration waited for minutes and measured nonsense. It now gives up
  after about a second and takes the TSC frequency from CPUID leaf 0x15
  (exact on Intel since Skylake) or 0x16; the local APIC timer is calibrated
  against the TSC.
* `nodeos.nosmp` boots one CPU, for a machine where starting the others
  hangs (the *safe mode* GRUB entry).
* `nodeos.selftest=off` skips the kernel's boot-time self-tests, which are
  most of its boot time. `make test` still runs them.
* `nodeos.tickless=off` keeps idle CPUs ticking (docs/ARCHITECTURE.md).

## What does not work yet

* Wi-Fi (MediaTek MT7921) and Ethernet (Realtek RTL8111): `net` has only an
  e1000 driver, so there is no network.
* Sound: `audio` drives AC'97, not Intel HD Audio.
* The built-in screen while the external monitor is in use: GOPs drive one
  GPU, and the internal panel keeps showing `nodeboot`.
* Anything needing the GPU to do more than scan out a framebuffer.

## Testing it without the laptop

```sh
make test-usb     # automated: boots the stick in QEMU and checks everything
make run-usb      # the same machine, interactively
```

Both boot the stick image under UEFI firmware (OVMF) as a USB mass-storage
device, with no PS/2 controller, a USB keyboard, a USB mouse behind a USB
hub, and two GPUs: the one the firmware starts on and a second behind a PCIe
root port, standing in for the discrete GPU. QEMU's displays report no EDID,
so these targets set `DISPLAY.CFG` to `external`. `test-usb` checks that
nodeboot picks the second GPU, the kernel draws on it, the RAM disk mounts,
the USB devices are found, and that text typed on the USB keyboard reaches
the shell.
