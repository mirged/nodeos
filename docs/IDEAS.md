# Ideas

Every suggestion made for NodeOS on 2026-12-17, in four rounds, with what
became of each. Status as of the `feat/everything` branch:

* **built** -- done and tested, with its commit;
* **existed** -- already in the tree when suggested (an out-of-date README
  hid it);
* **partly** -- some of it exists or was done;
* **open** -- not started.

Sizes are rough: *small* is days, *medium* a week or two, *large* weeks,
*huge* months.

## Round 1: first suggestions

### Fill the gaps

| # | Idea | Status |
|---|---|---|
| 1 | Pipes (`\|`) and background jobs (`&`) in the shell, as typed pipes over channels | **existed**: buffered pipelines and `&`. Added `jobs` and `kill %N` (e833585) |
| 2 | Rename in NodeFS, so `mv` and glibc's `rename()` are atomic | **existed** in NodeFS, the fs service and liblx. `mv` now uses it, directories included (e833585) |
| 3 | Fix the stale stress suite (`tests/stress/run.sh` waited for FAT, used `mcopy`) | **built** (6ae8cc9) |

### Speed (HOI4 at 4-6 fps)

| # | Idea | Status |
|---|---|---|
| 4 | Sampling profiler: sample user RIP on the timer, symbolize against loaded libraries | **built**: `prof`, `profile_control` syscall, `scripts/prof-report.py`, `LX_MAPS` (e0bb22b, 29346a3). Not yet run on HOI4's three-minute load |
| 5 | Huge pages for big anonymous mappings; zero-copy Wayland presents; llvmpipe thread count = CPUs | open, medium. Zero-copy `wl` is on the HOI4 plan |
| 6 | virtio devices: virtio-blk, virtio-net, later virtio-gpu | **partly**: virtio-blk existed. virtio-net and virtio-gpu open |

### Real hardware

| # | Idea | Status |
|---|---|---|
| 7 | NVMe driver, so the laptop's disk is not a RAM copy; then a real NIC or USB Ethernet | open, medium each |
| 8 | HDMI via USB-C DP alt mode on the Intel GPU, instead of emulating NVIDIA's legacy VBIOS | open, medium; needs nodeboot to pick a non-panel output |

### Robustness

| # | Idea | Status |
|---|---|---|
| 9 | Syscall fuzzing: random handles, rights and pointers from ring 3 | open, small to medium. The stress suite covers the known cases |
| 10 | CI: `make test` and fast `test-*` targets on every push, with KVM | open, small |

### Housekeeping

| Idea | Status |
|---|---|
| README: "Userspace services in progress", stale self-test count, "pipes rejected", "no rename" | **partly**: pipes, jobs and rename corrected (e833585); services line not yet |

## Round 2: more

### Kernel and design

| Idea | Status |
|---|---|
| Persistent capabilities stored in NodeFS (EROS/Coyotos) | open, large |
| Restartable services: a supervisor restarts `fs`/`net`/`display`, clients reconnect; a test that kills `fs` mid-write | open, medium. `init` restarts nothing today |
| Suspend to disk / process checkpointing | open, large (see round 4, orthogonal persistence) |
| Tickless idle | open, small to medium |
| IOMMU (VT-d) so user-space drivers cannot DMA anywhere | open, large |
| ACPI: shutdown, reboot, battery, lid and power button (needs AML) | **partly**: QEMU S5 poweroff exists (`arch/x86_64/qemu.rs`); real ACPI open, large |

### User space

| Idea | Status |
|---|---|
| A `top`-style system monitor | **built**: `top`, `system_snapshot` syscall (e0bb22b) |
| Package or overlay system for `/system/linux` (unpack a `.deb` into a subvolume) | open, medium |
| Clipboard service between full-screen sessions | open, small |
| Editor: syntax colour, search, undo; or port `micro`/`kakoune` | partly: `edit` highlights shell words; rest open |
| ALSA/Pulse shim so Linux programs have sound (HOI4 M6) | open, medium |
| Mouse in the console: selection, scroll wheel | open, small to medium |

### Linux compatibility

| Idea | Status |
|---|---|
| An `strace`-style tool on top of `LX_TRACE` | **built**: `LX_SUMMARY=1`, a `strace -c` table at exit (29346a3). `LX_STATS` existed |
| Run LTP or gVisor syscall tests through liblx | open, medium |
| More games as milestones: SuperTuxKart, OpenTTD, Factorio | open, per game |
| The Steam runtime (pressure-vessel; needs namespaces, `bwrap`, FUSE) | open, huge |

### Hypervisor

| Idea | Status |
|---|---|
| GUI apps in the VM guest (virtio-gpu or a framebuffer as a full-screen session, like WSLg) | open, large |
| virtio-fs: a NodeOS directory inside the Linux guest | open, medium; needs virtio-pci (docs/VM.md) |

### Developer experience

| Idea | Status |
|---|---|
| GDB stub in the kernel, over serial or USB, for real hardware | open, medium |
| Build Rust programs on NodeOS (`rustc`/`cargo`) | open, huge |
| Boot-time chart | **built**: log stamps and `scripts/boot-chart.py` (4f154f5). Found a clock bug (fixed) and that self-tests are ~60% of kernel boot |
| Record and replay of scheduler decisions for flaky SMP bugs | open, medium (see round 4 for the whole-system version) |

### Fun

| Idea | Status |
|---|---|
| Boot splash / demo mode cycling Doom, video, GL and HOI4 | open, small |
| Network-transparent channels | open (see round 4) |
| A web server serving the docs from the running OS | open, small |

## Round 3: major

| # | Idea | Status |
|---|---|---|
| 1 | Per-process resource accounting: charge pages and kernel objects to a group the launcher limits; fallible kernel allocations. Closes the last three stress cases | open, large. Needs a design decision: NXF `--max-memory` cannot describe HOI4 (runner declares 256M, game uses 4-5 GB) |
| 2 | Supervised, restartable services | open, medium |
| 3 | GPU acceleration: virtio-gpu with virgl (docs/HOI4.md: "the only route to a smooth map") | open, huge. Profile the load first |
| 4 | HOI4 to playable: ALSA shim, campaign, save and load | open, medium |
| 5 | Persistent storage on hardware: NVMe, then USB mass storage | open, medium |
| 6 | NodeFS snapshots and rollback (`snapshot`, `rollback`, boot the previous one) | open, small to medium |
| 7 | A capability-granting prompt in the shell; a file picker that grants one file | open, medium |
| 8 | Networking on hardware: USB Ethernet (CDC-NCM/ECM) first | open, medium |
| - | Quick win: `nodeos.selftest=off` boot flag | open, small |
| - | IOMMU (VT-d) | open, large |
| - | Self-hosting: build NodeOS on NodeOS | open, huge |

## Round 4: ambitious and breaking

| # | Idea | Breaks | Status |
|---|---|---|---|
| 1 | Capabilities instead of paths: directory capabilities, no global namespace (Fuchsia, WASI); builds on the kernel's `Namespace` | path protocols, shell `cd`/`PATH`, liblx path mapping | open, large |
| 2 | An IDL for protocols with generated stubs and versioning (like FIDL) | every service protocol, once | open, large |
| 3 | Shared-memory submission/completion rings for IPC (like `io_uring`) | the channel ABI, or a second one beside it | open, large |
| 4 | The Linux personality as one server owning all Linux processes | liblx's in-process design | open, huge |
| 5 | WebAssembly components as the native app format, WASI mapped to capabilities | NXF as the main format | open, large |
| 6 | Orthogonal persistence: checkpoint and resume the whole system (EROS/KeyKOS) | object lifetimes; drivers must reattach | open, huge |
| 7 | Channels across machines: send a capability over TCP | nothing at first (a proxy service) | open, medium to large |
| 8 | Native Intel Xe GPU driver: modesetting, then Mesa `iris` on real hardware | nothing | open, huge |
| 9 | Port to AArch64 or RISC-V | x86 assumptions outside `arch/` | open, huge |
| 10 | Live update of services (later kernel parts) with state transfer | nothing, given 2 and restartable services | open, large |
| 11 | Formal verification of the capability and rights core (Verus, Kani) | nothing | open, large |
| 12 | Whole-system record and replay, with reverse debugging | nothing | open, huge |

Picks from round 4: 6 as the most distinctive, 3 or 8 for the most
practical payoff, 2 as the best foundation.

## Also done on the way

Not suggested, found while building the above:

* The fallback clock (no invariant TSC) read each CPU's own tick count,
  so time went backwards between CPUs (4f154f5).
* Stress-suite fixes beyond the suggestions: non-canonical thread entry,
  `memory_protect` READ escalation, undeclared capabilities, channel
  self-cycles (6ae8cc9). Status: 13 of 16 cases pass; the three left are
  round 3, item 1.
