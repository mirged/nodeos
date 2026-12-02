# Hearts of Iron IV: what it uses (milestone 0)

The results of [HOI4.md](HOI4.md)'s milestone 0: the game run on the Linux
host, headless, configured as NodeOS will run it. Reproduce with:

```sh
scripts/build-goldberg.sh            # Goldberg's libsteam_api.so, base game only
scripts/hoi4-rehearsal.sh            # Wayland, software GL; prints time to the main menu
scripts/hoi4-rehearsal.sh --census   # plus strace -f -c, in build/hoi4-rehearsal/census.txt
```

`hoi4-rehearsal.sh` runs the game in private namespaces with a scratch
directory over `~/.local/share`: the game finds its data folder through the
password database, not `$HOME`, and writes settings, logs and a career
profile there on every start.

Measured on 2026-12-02: game 1.20.1 ("Operation Postern"), Debian 13 host
(glibc 2.41, Mesa 25.0.7), i5-13500H, 16 GB.

## Results

| Question | Answer |
| --- | --- |
| Runs without the Steam client, with Goldberg? | **yes** (`scripts/build-goldberg.sh`, no DLC reported) |
| Runs on Mesa llvmpipe (software)? | **yes**: OpenGL 4.5 compatibility profile |
| Runs on SDL's Wayland backend, with no X server? | **yes**, on `tools/wl-headless`, which implements only NodeOS's planned subset (`wl_compositor`, `wl_shm`, `xdg_wm_base`, `wl_seat`, `wl_output`). The engine does not need GLX. |
| Runs with no network? | **yes**: Paradox's SDK goes online (DNS, HTTPS) when it can, but does not need to. NodeOS does not need TLS for this. |
| Runs if `sh -c whoami` fails? | **yes**: it runs `whoami` twice (`popen`), and carries on without it. |
| Memory | 4.3-5.2 GB resident at the main menu |
| Threads | 68 |
| Time to the main menu (8 CPUs) | 16-18 s |

### CPUs

Time to the main menu, pinned with `taskset` (X11, llvmpipe):

| CPUs | Time |
| --- | --- |
| 1 | **did not finish in 10 minutes** |
| 2 | 40 s |
| 4 | 18 s |
| 8 | 16 s |

On one CPU the game does not get there at all: SMP is a requirement, not an
optimisation. Four CPUs is the target for the NodeOS guest.

## Shared libraries

With the Wayland backend, 57 system libraries, **206 MiB**, are loaded
(excluding NVIDIA's EGL vendor library, which glvnd probes only because the
host has the driver; NodeOS ships Mesa's vendor file alone):

* **glibc:** `libc`, `libm`, `libdl`, `libpthread`, `librt`
* **C++:** `libstdc++`, `libgcc_s`, `libatomic`
* **GL:** glvnd (`libEGL`, `libGLX`, `libOpenGL`, `libGL`, `libGLdispatch`),
  `libGLU`, Mesa (`libEGL_mesa`, `libgallium` 41 MiB, `libgbm`), `libLLVM`
  (124 MiB), and their dependencies (`libz3` 27 MiB, `libdrm*`, `libelf`,
  `libedit`, `libxml2`, `libtinfo`, `libsensors`, `libexpat`, `libz`,
  `libzstd`, `liblzma`, `libpciaccess`)
* **Wayland:** `libwayland-client`, `-egl`, `-cursor`, `-server` (Mesa's),
  `libffi`, `libxkbcommon`
* **X11, loaded but not connected to:** `libX11`, `libX11-xcb`, `libxcb*`,
  `libXau`, `libXdmcp`, `libxshmfence`
* **Incidental:** `libdbus-1`, `libsystemd`, `libcap`, `libbsd`, `libmd`,
  `libnss_*` (name service), all of which must load and may then fail
  harmlessly

Plus the game's own `libPDXSDK.so` (13 MiB) and Goldberg's `libsteam_api.so`
(9 MiB).

## Files outside the game directory

Locale data (`/usr/lib/locale/en_US.utf8/*`, `/usr/share/locale/
locale.alias`, `gconv-modules.cache`), X11 locale files (`/usr/share/X11/
locale/*`), icon themes (`index.theme`), Mesa's `drirc.d`, and:
`/proc/self/exe`, `/proc/self/status`, `/proc/cpuinfo`,
`/sys/devices/system/cpu/{online,possible}`,
`/sys/devices/system/cpu/cpu0/cpu_capacity`.

## System calls

84 distinct calls in 150 seconds under Wayland (7.0 million in all), by
count:

```text
futex 5566651, read 465230, newfstatat 331015, poll 212009, access 197152,
sched_yield 37035, openat 31147, clock_nanosleep 24771, close 23832,
fstat 22416, ioctl 18682, brk 14494, lseek 13794, recvfrom 9696,
accept 9329, getpid 9284, recvmsg 9019, write 8718, sendmsg 7706,
mprotect 5950, getdents64 4550, sendto 1480, mmap 892, flock 800,
rt_sigprocmask 575, fcntl 499, munmap 409, rt_sigaction 280, readlink 227,
set_robust_list 110, rseq 110, clone3 107, madvise 104, prctl 72,
connect 51, ftruncate 46, getsockname 35, socket 31, fsync 28, unlink 24,
geteuid 21, getuid 18, getgid 15, getegid 15, setsockopt 13, pread64 10,
mkdir 10, getrandom 10, prlimit64 9, getpeername 9, stat 8, uname 7,
memfd_create 7, wait4 6, mincore 6, sysinfo 5, socketpair 5,
set_tid_address 5, execve 5, bind 5, arch_prctl 5, setpriority 3,
sendmmsg 3, rt_sigreturn 3, gettid 3, getsockopt 3, vfork 2,
sched_setscheduler 2, sched_setaffinity 2, sched_get_priority_min 2,
sched_get_priority_max 2, sched_getaffinity 2, pipe2 2, inotify_init1 2,
inotify_add_watch 2, getppid 2, dup2 2, sched_getscheduler 1,
sched_getparam 1, readlinkat 1, listen 1, inotify_init 1, getresuid 1,
getresgid 1
```

What this means for liblx:

* **`futex` is the hot path**: 37,000 calls a second. Under K9 each one is an
  upcall round trip; the K9 path has to be cheap, and `futex` is the first
  thing to measure on NodeOS.
* **Already answered by liblx** (for musl): the file, memory, socket, signal,
  clock and identity calls; `poll`; `futex`; `pipe2`; `wait4`.
* **To add:** `clone3` (`ENOSYS` makes glibc fall back to `clone`), `rseq`
  and `set_robust_list` (`ENOSYS` is fine), `flock` (succeed), `prctl`
  (`PR_SET_NAME` and friends), `mincore`, the `sched_*` scheduling calls and
  `setpriority` (accept and report one policy), `getresuid`/`getresgid`,
  `memfd_create` (a memory object), `inotify_*` (descriptors that never
  fire), `socketpair` and `sendmmsg`, `accept` on a listening socket
  (Goldberg's local networking polls it), `readlink`/`readlinkat` of
  `/proc/self/exe`.
* **Not needed:** the X11 shared-memory calls (`shmget` and friends) appear
  only with the X11 backend; `mremap` only with X11 too.
* **`execve` and `vfork`** are the two `whoami` runs; failing them is fine.

## What changed in the plan

* The GLX risk is gone: Wayland plus Mesa EGL is enough (HOI4.md §6).
* No TLS, no `fork`, no shell: the game copes without each.
* SMP moves from "speed" to "required".
* Goldberg's own Linux build needs one fix to load at all
  (`PA_ALSA_DYNAMIC=ON`; `scripts/build-goldberg.sh`).
