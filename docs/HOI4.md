# Hearts of Iron IV on NodeOS

The goal: the unmodified Linux build of Hearts of Iron IV, as Steam installs
it, starting on NodeOS, reaching the main menu, and running a game. It is the
most demanding Linux program anyone is likely to point at NodeOS, which is the
point: everything it needs -- glibc, dynamic linking, C++, dozens of threads,
OpenGL, a window system, sound, gigabytes of memory and data -- is something
the rest of the system will want too.

**Status:** the game reaches its main menu and plays a campaign, slowly
(4-6 frames a second on 8 virtual CPUs, in Mesa's software renderer). M0-M3,
M5 and M7 are done; M4 (Wayland) lacks the scroll wheel and key repeat; M6
(sound) is not started; M8 (playable) is in progress. To run it, see
`scripts/run-hoi4.sh` and §5, M7.

This plan extends the phases of [MUSL.md](MUSL.md) §7. Each milestone ends in
a `make test-*` target, like the rest of the tree.

## 1. What the game is

Measured from the installed copy (`~/.local/share/Steam/steamapps/common/Hearts
of Iron IV`, version 1.20.1):

| Fact | Consequence |
| --- | --- |
| `hoi4`: 72 MB x86-64 PIE, interpreter `/lib64/ld-linux-x86-64.so.2` | needs **glibc** and its dynamic linker, unmodified; the musl/Alpine route of MUSL.md phase 6 does not apply |
| `NEEDED`: `libsteam_api`, `libPDXSDK`, `libX11`, `libOpenGL`, `libGLX`, `libGLU`, `libatomic`, `libstdc++`, `libm`, `libgcc_s`, `libc` | every one must load, even the ones never used (`libX11`, `libGLX`) |
| SDL 2.0.20 is linked in statically, with `x11` and `wayland` video backends and `pulseaudio`, `alsa` and `disk` audio | a NodeOS SDL backend cannot be dropped in; NodeOS must speak X11 or Wayland, and ALSA or Pulse, or use `disk` |
| SDL loads at runtime: `libwayland-client/-egl/-cursor`, `libxkbcommon`, `libEGL`, `libasound`, `libpulse-simple`, the `libX*` family | the library set to ship; Wayland needs fewer of them than X11 |
| `libPDXSDK.so` (13 MB): `libz`, `libstdc++` | Paradox accounts and telemetry; must tolerate being offline |
| `libsteam_api.so`: talks to a running Steam client | replaced by the **Goldberg emulator**'s `libsteam_api.so`, built from source (the copy is owned; DLC unlockers in the directory are not used) |
| `libcef.so` (113 MB, GTK/X11/NSS) | Paradox's launcher and in-game browser only; `run_hoi4` does not need it |
| `run_hoi4`: `LD_LIBRARY_PATH=$GAME_DIR exec ./hoi4 -gdpr-compliant` | how to start it; the Paradox launcher is skipped |
| 11 GB, 60,869 files | the data needs a disk of its own |
| `gameDataPath`: `$LINUX_DATA_HOME/Paradox Interactive/Hearts of Iron IV` | a writable home for settings and saves |

What it does at run time is in [hoi4-census.md](hoi4-census.md), milestone 0's
results: it runs on llvmpipe (OpenGL 4.5 compatibility), on SDL's Wayland
backend with no X server, with no network and without `whoami`; it holds
4.3-5.2 GB and 68 threads at the main menu, makes 84 distinct system calls
(`futex` at 37,000 a second), loads 57 system libraries (206 MiB), and on one
CPU never finishes loading.

## 2. How it will run

```text
 hoi4, ld-linux, glibc, libstdc++, Mesa, ...      unmodified Linux ELF, in a NodeOS process
        |  syscall (Linux numbers)
        v
 kernel: not from liblx's range -> upcall         K9 on top of K7's upcall machinery
        |
        v
 liblx (in the same process, the process's first image)
   files      -> fs service (game disk, /home)
   sockets    -> net service; AF_UNIX -> in-process
   wayland    -> wl: an in-process compositor    -> display broker (full-screen)
   ALSA (shim libasound.so.2)                     -> audio service (AUDIO_QUEUE)
   threads, futex, mmap, signals                  -> kernel
```

Three design choices carry the plan:

**The process starts as liblx, then becomes Linux.** Nothing injects liblx
into a binary it was not linked with. A NodeOS program, `linux` (liblx plus an
ELF loader, linked like any lx program), maps `ld-linux-x86-64.so.2` and the
program from the disk, builds the Linux stack and auxiliary vector, registers
its own text as the only range that may make NodeOS syscalls, and jumps to the
interpreter. From then on glibc's raw `syscall` instructions arrive as
upcalls, and liblx answers them exactly as it answers musl's calls today. The
shell runs an ELF by handing it to `linux`, the way Linux runs a script by its
`#!` line.

**Wayland, in process.** SDL has a Wayland backend, Mesa can render in
software (llvmpipe) to Wayland shared-memory buffers, and a Wayland compositor
that serves one full-screen client is a protocol encoder, a few objects and a
copy to the framebuffer. NodeOS already gives a full-screen program the
display. So the compositor is a liblx component (`wl`) that the program
connects to through an `AF_UNIX` socket that never leaves the process, and
`wl_shm` buffers and keymaps are `memfd`s, which are memory objects already. An
X server is the fallback if the game turns out to need GLX directly; it is far
more work.

**ALSA by a shim.** SDL `dlopen`s `libasound.so.2` and uses about thirty
functions of the PCM API. A small `libasound.so.2`, built against glibc, that
implements those over the audio service's `AUDIO_QUEUE` is much less than
emulating ALSA's kernel interface. `SDL_AUDIODRIVER=disk` keeps the game quiet
until then.

## 3. What NodeOS has and lacks

| Area | Today | Needed | Size |
| --- | --- | --- | --- |
| Linux syscalls | ~85 through musl's `__lx_syscall`; threads, futex, signals, mmap | raw `syscall` from any code (K9); glibc's extra calls (§4) | M |
| Loading | NXF only; static musl ELFs converted by `nxfpack` | ELF loader for an interpreter + PIE; `/proc/self/exe`; file mappings | M |
| File mappings | `mmap` of a file copies it | shared read-only mappings straight from the fs service's pages (`FS_GET_VMO`): 72 MB game, ~100 MB LLVM, 13 MB SDK | M |
| Threads | musl `clone(CLONE_THREAD)` | glibc's raw `clone`: start a thread from a copy of the parent's frame | S |
| CPUs | one; per-CPU scheduler machinery exists, APs not started | SMP: start APs, TLB shootdowns, per-CPU timers -- required, the game never loads on one CPU | L |
| Memory | usable RAM capped at 4 GiB (boot direct map) | > 4 GiB direct map; per-process limits for ELF programs; 8-12 GiB guests | M |
| FPU | `fxsave` (SSE) per thread | `xsave`/`xrstor`, `XCR0` with AVX: llvmpipe and glibc's string functions are several times faster with AVX2, and `qemu64` must become `-cpu host` | S |
| Data disk | one NodeFS disk, 256 MiB default | a second, read-only disk for the 11 GB of game data, built once with `tools/nodefs`; the fs service mounting more than one | M |
| Window system | full-screen display broker; PS/2 keyboard and mouse | Wayland compositor (`wl_compositor`, `wl_shm`, `xdg_shell`, `wl_seat`, `wl_output`, frame callbacks) | L |
| OpenGL | none | Mesa (llvmpipe) + glvnd from Debian, EGL on Wayland | M (mostly porting) |
| Sound | AC97 driver, `AUDIO_QUEUE` | `libasound.so.2` shim | S |
| Sockets | TCP/UDP through the net service | `AF_UNIX` with `SCM_RIGHTS` (Wayland passes file descriptors) | M |
| Event APIs | `poll` | `epoll`, `eventfd`, `timerfd`, `memfd_create`, `inotify` (stub) | M |
| Steam | none | Goldberg `libsteam_api.so`, built from source | S |

## 4. The glibc system interface

Beyond what liblx answers for musl, glibc and the libraries above call, at
start-up or in normal use:

* **Process start-up:** `arch_prctl`, `set_tid_address`, `set_robust_list`,
  `rseq` (`ENOSYS` is fine), `prlimit64`, `getrandom`, `mprotect` on RELRO,
  `readlink("/proc/self/exe")` for `$ORIGIN`, `/etc/ld.so.cache` (absent is
  fine with `LD_LIBRARY_PATH`), `brk` (refused; malloc falls back).
* **Threads:** `clone(CLONE_VM|CLONE_THREAD|CLONE_SETTLS|...)` (and `clone3`
  answered `ENOSYS`), `futex` including `FUTEX_WAIT_BITSET` with absolute
  timeouts and `FUTEX_CMP_REQUEUE` (already), `sched_getaffinity`, `/sys/
  devices/system/cpu/online`, `/proc/self/maps` (main-thread stack bounds).
* **Files:** `openat`, `newfstatat`, `statx` (glibc uses it first), `pread64`,
  `getdents64`, `fadvise64`, `readlinkat`, `ftruncate`, `fsync`, `fcntl` locks
  (succeed), `/proc/cpuinfo`, `/proc/meminfo`.
* **Memory:** `mmap` of files (`MAP_PRIVATE` and `MAP_SHARED`), `mremap`
  (glibc's `realloc` of large blocks), `madvise`, `memfd_create`, `mprotect`
  RW to RX for LLVM's JIT (allowed: W^X forbids only both at once).
* **Events:** `epoll_create1`, `epoll_ctl`, `epoll_wait` (Wayland's event
  loop), `eventfd2`, `timerfd_*`, `pipe2`, `ppoll`.
* **Sockets:** `socket(AF_UNIX)`, `connect`, `sendmsg`/`recvmsg` with
  `SCM_RIGHTS`.
* **Time:** `clock_gettime` (glibc looks for a vDSO first; without one it
  makes the syscall, which costs two kernel entries per call under K9 -- a
  vDSO page is a later speed-up).

Milestone 0's census replaces this list with the real one.

## 5. Milestones

Each one is small enough to finish, and proves itself.

### M0. Rehearsal on the host -- done

Results in [hoi4-census.md](hoi4-census.md); `scripts/build-goldberg.sh` and
`scripts/hoi4-rehearsal.sh` reproduce them, and `tools/wl-headless` is the
compositor they use. Every question below came back "yes, it works that
way", so the rest of the plan stands, with SMP now a requirement. The
original brief:

On the development machine, under plain Linux, without NodeOS:

1. Build Goldberg's `libsteam_api.so` from source; run `hoi4` with it,
   without the Steam client.
2. Run it under a minimal Wayland compositor (`cage` or headless `weston`)
   with `SDL_VIDEODRIVER=wayland`, `LIBGL_ALWAYS_SOFTWARE=1` (llvmpipe) and
   `SDL_AUDIODRIVER=disk`. This is NodeOS's configuration, on Linux.
3. Record: `strace -f -c` (the syscall census), every file opened, peak
   memory, thread count, the GL version and extensions it asks for, start-up
   time with 1, 2 and 4 CPUs (`taskset`).

Proof: `docs/hoi4-census.md` with those numbers, and the main menu on
screen. **If the game will not run under Wayland with llvmpipe here, the
plan changes before any NodeOS work** (to an X server, or GLX through
`libGLX` with Mesa's Xlib software path).

### M1. Raw syscalls (MUSL.md phase 7, K9) -- done for glibc

`make test-linux` runs unmodified static glibc programs (a static
executable and a static PIE, built on the host) through `linux`: stdio,
`malloc`, threads through raw `clone`, futexes, `nanosleep`, the wall
clock, files, `/proc/self/exe` and signals. The Go half is written
(`user/lx/tests/linux/hello.go`) and runs whenever a Go toolchain is
installed on the host. Two findings on the way: the kernel never let a
process make its own memory executable (it now does for processes holding
the `LOAD` capability class), and liblx's `TCGETS` wrote musl's 60-byte
`termios` where the kernel's is 36 bytes, which smashed glibc's stack.

* Kernel: a per-process *native range*. A `syscall` instruction whose `rip`
  is outside it is not a NodeOS syscall: the kernel diverts the thread through
  the K7 upcall with `kind = UPCALL_SYSCALL` and the registers in the frame.
* liblx: answer it with `__lx_syscall(rax, rdi, rsi, rdx, r10, r8, r9)`, put
  the result in the frame's `rax`, `upcall_return`.
* `clone` from a frame: the new thread starts with a copy of the parent's
  registers, `rax = 0`, the new stack and FS base, and resumes after the
  `syscall` -- `upcall_return` on a frame on its own stack does exactly that.
* `linux`: the loader program, for static ELFs first.

Proof (`make test-linux`): an unmodified static glibc "hello" and a static Go
"hello" (goroutines, so threads too), both built on the host.

### M2. Dynamic glibc programs (MUSL.md phase 6, retargeted) -- done

`make test-linux` runs a dynamically linked glibc program, a C++ program
(libstdc++, threads, an exception unwinding through `libgcc_s`), and
Debian's own `ls`, `sort` and `sha256sum`, unmodified, with a Linux root
copied from the host (`scripts/build-linux-root.sh`) at `/system/linux`.
The shell runs an ELF typed by its path (`libnode::session::launch` hands
it to `linux`). Not done yet: shared file mappings (libraries are private
copies, which costs memory, not correctness), `/proc/self/maps`, and the
calls the game's census lists for later milestones (`memfd_create`,
`epoll`, `inotify`, `socketpair`).

* `linux` loads `PT_INTERP` and the program, `AT_PHDR`, `AT_ENTRY`,
  `AT_BASE`, `AT_RANDOM`, `AT_EXECFN`, `AT_HWCAP`; no vDSO yet.
* A glibc root on the disk: `/system/linux/lib64/ld-linux-x86-64.so.2` and
  `/system/linux/lib/x86_64-linux-gnu/*` copied from Debian packages (the
  host is Debian 13: glibc 2.41, newer than the game's Ubuntu 22.04 build,
  which is what glibc's compatibility requires).
* Shared read-only file mappings from the fs service.
* Synthetic `/proc/self/{exe,maps}`, `/proc/cpuinfo`, `/proc/meminfo`,
  `/sys/devices/system/cpu/online`, `/dev/null`, `/dev/urandom`.
* The shell: run an ELF through `linux`.

Proof (`make test-glibc`): unmodified Debian `ls`, `sha256sum`, `sort`, and a
C++ program using `std::thread` and exceptions (libstdc++ and `libgcc_s`
unwinding).

### M3. A machine big enough -- done

The kernel starts every processor the ACPI MADT lists (`arch/x86_64/
smp.rs`: a 16-bit trampoline at `0x8000`, per-CPU descriptor tables,
`SYSCALL` MSRs, local APIC timer and idle thread), and QEMU boots four; the
whole test suite runs on four CPUs. A woken thread is not queued while
another CPU is still switching away from it (`Thread::on_cpu`), a killed
thread is off every CPU before its memory is released, TLB shootdowns
wait for every CPU to flush, and liblx reports the real CPU count
(`cpu_count`, syscall 47). RAM above 4 GiB joins the frame allocator once
the direct map covers it (DMA buffers stay below 4 GiB), and `make
test-linux` touches 5 GiB from four threads in an 8 GiB guest. User FPU
state is saved with `xsave`, AVX included (832 bytes), on CPUs that have
it; QEMU now runs `-cpu max`, and eight threads sharing four CPUs keep their
YMM registers intact. Left for later: work stealing between run queues,
and `epoll`, `eventfd`, `timerfd`, `memfd_create` and `mremap`, which move
to M4, where Wayland needs them.

* `xsave` with AVX state; `-cpu host` under KVM.
* SMP: start the application processors; the scheduler's per-CPU queues
  already exist. **Required**: on one CPU the game never finishes loading
  (hoi4-census.md); four is the target.
* More than 4 GiB of RAM; the launcher's memory limit for ELF programs.
* `epoll`, `eventfd`, `timerfd`, `memfd_create`, `mremap`.

Proof: the kernel self-tests on 4 CPUs; a test that runs 64 threads across
them; a program that maps and touches 6 GiB.

### M4. Wayland -- in progress

Done so far: in-process `AF_UNIX` sockets with descriptor passing
(`unix.rs`), `memfd_create`, `epoll`, `eventfd`, and the compositor
(`wl.rs`) with every interface below. Input runs end to end: the kernel
grants the PS/2 mouse to the display broker, which decodes its packets into
`POINTER_MOTION`/`POINTER_BUTTON` events for the surface in front (and puts
the pointer position in `FOCUS_IN`); `wl` turns key events into
`wl_keyboard.key` with Linux key codes and xkb modifier masks, pointer
events into `wl_pointer` motion and buttons, sends `enter`/`leave` with
focus, and draws the cursor surface the client sets over its frames,
saving the pixels under it so it moves without a new frame. `make
test-linux` runs `wlshm` (a `libwayland-client` program built on the host)
for 600 frames, then again with QEMU typing keys and moving and clicking the
mouse, and checks the events the client printed and the cursor in a
screenshot. Left: a scroll wheel (IntelliMouse packets) for the game's map
zoom, key repeat, Caps Lock in the modifier state, and the proof below with
Debian's programs.

M4 also found and fixed an SMP race in the scheduler: a thread woken on
one CPU while it was still switching away on another was queued twice --
by `schedule`, which saw it `Ready`, and by the waker -- so two CPUs could
run it on one kernel stack (a double fault in roughly one `make test-gcc`
in fifteen). Now only the waker queues it, and a thread woken by an
interrupt on its own CPU before it reached `schedule` simply keeps running.

* `AF_UNIX` stream sockets with `SCM_RIGHTS`, inside one process.
* `wl`: the in-process compositor -- `wl_display`, `wl_registry`,
  `wl_compositor`, `wl_surface`, `wl_shm`/`wl_shm_pool`/`wl_buffer`,
  `xdg_wm_base`/`xdg_surface`/`xdg_toplevel` (one maximised toplevel, sized
  to the screen), `wl_seat` with `wl_pointer` and `wl_keyboard` (an xkb
  keymap in a `memfd`), `wl_output`, `wl_callback` frames paced by the
  display. It takes the display like `doom` does and copies the attached
  buffer on commit.
* `libwayland-client`, `libxkbcommon`, `libffi` from Debian.

Proof (`make test-wayland`): Debian's `weston-simple-shm` and an SDL2
program in software rendering, checked by screenshot as `test-video` checks
its picture.

### M5. OpenGL -- done

`make test-gl` runs `eglgl` (built on the host): EGL on Wayland, a desktop
OpenGL 4.5 context from glvnd and Mesa's llvmpipe, a rotating triangle
swapped through `wl_shm` at about 33 frames a second at 1024x768, and the
middle pixel checked. What it took: a real `mincore` (Mesa probes pointers
with it; a new `memory_query` syscall says whether a page is mapped), and
the glvnd/Mesa libraries, `50_mesa.json`, `drirc` and the xkb data in the
Linux root (`build-linux-root.sh --gl`). The plan below is what was
written before; the screenshot test stands in for `eglgears_wayland`.


* Mesa (llvmpipe), `libglvnd` (`libOpenGL`, `libGLX`, `libEGL`), `libGLU`,
  `libLLVM` and their dependencies, from Debian.
* EGL on Wayland in software: `wl_shm` buffers.
* `libX11` and the X extension libraries present (the game links them) but
  never connected to.

Proof (`make test-gl`): `eglgears_wayland` and SDL2's `testgl2`, by
screenshot, plus a frame rate printed to the log.

### M6. Sound

* `libasound.so.2` shim: `snd_pcm_open`, `hw_params` and `sw_params`,
  `writei`, `avail`, `delay`, `drain`, `close` and the rest SDL looks up,
  over `AUDIO_QUEUE`.

Proof (`make test-sdl-audio`): SDL2's `loopwave`, checked with QEMU's wav
backend as `test-audio` does.

### M7. The game starts -- done

The game reaches its main menu, and the menu answers the mouse.
`scripts/build-hoi4-disk.sh` builds `build/hoi4-disk.img`, one 12 GB NodeFS
disk with the system, the Linux root and the game at `/games/hoi4`. It
takes 44 seconds. `make run-hoi4` boots NodeOS interactively at 1280x800 with
the game disk attached; `source /home/hoi4` starts the game on demand.
`scripts/run-hoi4.sh` remains the automated launcher used for screenshots and
testing. The game reaches the menu in about three minutes. What the game
needed, in the order it found them:

* `/dev/urandom` and `/dev/random`. The game polled for `/dev/urandom` and
  went no further.
* `access` and `stat` on `/proc`, `/proc/self` and the other synthetic
  paths. PhysFS checks `/proc` before it trusts `/proc/self/exe`.
* A full `/proc/cpuinfo` (cores, siblings, flags from `cpuid`), and
  `sysinfo` and `/proc/meminfo` with the machine's real memory (a new
  `memory_stats` syscall).
* inotify, as descriptors that never fire.
* `MADV_DONTNEED` that really drops pages (a new `memory_discard`
  syscall). glibc's arenas count on getting zeros back.
* A lost wakeup in the scheduler: a wakeup that found its thread still
  running set a flag the thread had already checked. Now the sleeper
  publishes `Blocked` before it checks, and the waker publishes the flag
  before it looks again.
* Directory listings in pages. One `FS_LIST` reply for a 3000-file
  directory was larger than a message can be. The reply was dropped and
  the caller waited forever. The file service now answers in 60 KiB pages
  (`path\0start`), and answers with an error when a reply cannot be sent.
  Native clients still read only the first page.
* An allocator that reuses large blocks. libnode's heap never reclaimed
  anything over 64 KiB, so the file service ran out of memory part way
  through loading. Then every read failed, which looked like heap
  corruption and `CFileException`s in the game. The size classes now go
  up to 16 MiB.

Debugging aids that stay: `HOI4_ENV="LX_TRACE=1"` traces every syscall,
with thread ids and paths. A fault or a `SIGABRT` prints the library and
offset of the faulting instruction, and of the return addresses on the
stack. `HOI4_CMD` runs something else in the game's place.

The original plan:


* The data disk: `build/hoi4.img`, built by `tools/nodefs` from the Steam
  directory (minus `libcef.so`, `browser/`, the launcher and the DLC
  unlockers), attached read-only as a second virtio disk and mounted at
  `/games/hoi4`.
* Goldberg's `libsteam_api.so` in place of Steam's, with the app id.
* `/home/.local/share/Paradox Interactive/Hearts of Iron IV` writable.
* `run /games/hoi4/hoi4 -gdpr-compliant` with `LD_LIBRARY_PATH`,
  `SDL_VIDEODRIVER=wayland`, `SDL_AUDIODRIVER=alsa`.

Proof (`make test-hoi4`, needs the game installed on the host): the main
menu, by screenshot, within a time limit.

### M8. Playable -- in progress

A campaign starts and time passes. It was played as far as France and the
United States in 1936, with the map, the units and the tooltips, driven
with the mouse. Measured so far:

* Rendering is the limit. On the campaign map llvmpipe draws about 4-6
  frames a second at 1280x800 on 8 virtual CPUs, and at speed 1 the clock
  moves about 11 game hours a minute. At speed 5 the simulation keeps up
  (about 3 days a minute), so it is not the bottleneck.
* The game's own settings matter most for software rendering: no MSAA, no
  anisotropic filtering, the map below full resolution, and no bloom,
  shadows, reflections, weather, trees or city sprawl. Together they made
  it about 3.7 times faster. They are in the game's `settings.txt`.
* Threads were not spread over the CPUs. Placement counted only queue
  length, so a busy CPU with an empty queue looked idle, and every new
  thread landed on CPU 0. With the running thread counted, and idle CPUs
  stealing from the longest queue, 8 compute threads speed up 6.4 times
  instead of 3.0.
* A Linux syscall costs 1.1-1.5 µs. In play the game makes about 8,000 a
  second (futex and `clock_gettime`), about 1% of one CPU, so a vDSO can
  wait.
* `LX_STATS=1` prints frames and the busiest syscalls every ten seconds.
  `run-hoi4.sh` opens a QEMU window to play in when there is a desktop
  session, and runs headless with `HEADLESS=1`.
* `LX_SUMMARY=1` prints an `strace -c`-style table when the program exits:
  calls, total and per-call time, and errors per syscall, by name, with
  the syscalls liblx answered `ENOSYS` listed last, which is the to-do list
  for the next port.
* `prof 20` in the shell samples every CPU at 1 kHz for 20 seconds and
  shows which processes and addresses used the time. Start the game with
  `HOI4_ENV="LX_MAPS=1"` so liblx logs its code mappings, then run
  `scripts/prof-report.py <serial log> --root build/linux-root-hoi4
  --map /games/hoi4=<game dir>` on the host to get function names. This is
  the tool for the unexplained three-minute load.
* Loading takes about 3 minutes, against 20-30 seconds for the same game on
  the host. That is not explained yet.

The plan:

* Starting a campaign; time passing; saving and loading.
* Speed: a vDSO for `clock_gettime`; fewer copies in `wl` (map the client's
  buffer into the display instead of copying); then, if llvmpipe is too slow,
  **virtio-gpu with virgl** -- a virtio-gpu driver and enough of the DRM
  interface for Mesa's virgl driver, so the host's GPU renders. That is its
  own project, and the only route to a smooth map.

## 6. Risks

* ~~The engine may call GLX itself~~: it does not; M0 ran it on Wayland
  with no X server.
* ~~Paradox's SDK may insist on the network~~: it does not; M0 ran it
  offline.
* **Speed.** Software OpenGL in a VM will be slow on the map. AVX, SMP and
  KVM help; virgl (M8) is the real answer.
* **Memory.** Several GB for the game, plus private copies of every mapped
  library until shared file mappings land (M2).
* **Surface area.** glibc, Mesa and SDL probe many interfaces. The answer is
  the census: implement what is called, log the rest once (`lx:
  unimplemented Linux syscall N`), and let the log be the to-do list, as it
  was for Lua, curl and GCC.

## 7. Order and what it buys

| Milestone | Also gives NodeOS |
| --- | --- |
| M1 | static Linux binaries and Go programs |
| M2 | most Debian command-line programs, unmodified |
| M3 | multicore, big memory, faster everything |
| M4 | a window system any Wayland program can use |
| M5 | OpenGL |
| M6 | sound for SDL programs |
| M7-M8 | the game |

M0 first, because it is cheap and can change the rest. Then M1 through M3 in
order. M4 and M6 can proceed in parallel with M3.
