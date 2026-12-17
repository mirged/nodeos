# NodeOS

An experimental capability-based, message-oriented microkernel for x86-64,
written in Rust from scratch. It is deliberately **not** a Unix.

```
             Applications (shell, doom, curl, kirc)
                     |
                Typed IPC
                     |
              Userspace services
   +------------+---------+---------+---------+---------+
   | display    | console |   fs    | audio   |   net   |
   +------------+---------+---------+---------+---------+
                     |
                Microkernel
                     |
                  Hardware
```

## What is actually implemented

Every item below is exercised by the in-kernel self-tests or by `init` at boot,
and the whole thing runs in QEMU today.

| Layer | Status |
| --- | --- |
| Multiboot2 boot, 32→64-bit trampoline, higher-half kernel | working |
| GDT / TSS / IST, IDT with 256 stubs, exception decoding | working |
| Local APIC, calibrated APIC timer at 1 kHz, PIC remap, PIT | working |
| Buddy frame allocator with a reference-counted frame database | working |
| 4-level paging, W^X kernel image, direct physical map, guard pages | working |
| Kernel heap (`GlobalAlloc`, size classes + buddy backend) | working |
| Typed kernel objects, per-process handle tables, generation tags | working |
| Rights that only ever narrow; transitive capability revocation | working |
| Memory objects (VMOs), demand paging, copy-on-write | working |
| Processes, threads, per-thread kernel stacks with guard pages | working |
| Modular scheduler: real-time / interactive / normal / background | working |
| Typed IPC channels, capability transfer, backpressure, call/reply | working |
| 60-syscall ABI over `SYSCALL`/`iretq`, validated user pointers | working |
| NXF executable format, loader, and host packer | working |
| Userspace runtime (`libnode`) and `init` running in ring 3 | working |
| Per-process resource namespaces (kernel object + launcher policy) | partial |
| User x87/SSE state preserved across every entry from ring 3 | working |
| `Device` capability: boot framebuffer + PS/2 keyboard + PS/2 mouse | working |
| Full-screen display/input broker; no desktop or windows; the mouse goes to full-screen programs | working |
| Text console, cursor, 512-line scrollback and command shell | working |
| Doom as an explicitly launched full-screen program (`docs/DOOM.md`) | working |
| Linux programs: musl over an in-process Linux personality (`docs/MUSL.md`) | working: Lua 5.4, pthreads |
| Rust programs using the standard library, via `scripts/lx-cargo` | working: threads, sync, fs, process |
| Futexes, page-granular `munmap`/`mprotect`, `process_kill`, RTC wall clock, kernel RNG | working |
| Signals: upcalls into userspace, preemption of user code, Ctrl+C as `SIGINT` | working |
| SMP: application processors from the ACPI MADT; per-CPU run queues, idle CPUs steal work | working |
| RAM above 4 GiB; AVX state saved with `xsave` | working |
| Unmodified Linux binaries, typed by path at the shell (glibc root at `/system/linux`) | working: static and dynamic glibc, C++, Debian `ls`/`sort`/`sha256sum` |
| Networking: e1000, ARP/IPv4/TCP/UDP, DHCP, socket service (`docs/NET.md`) | working |
| Linux sockets and name resolution through liblx | working: curl 8.11, kirc 1.2 |
| GCC 14.2 and binutils 2.43 running on NodeOS (`docs/GCC.md`) | working: C |
| Wayland for Linux programs: a compositor inside liblx, AF_UNIX sockets with descriptor passing | working: SDL2, keyboard and pointer |
| OpenGL and EGL in software (Mesa llvmpipe) | working: desktop GL 4.5 |
| Hearts of Iron IV, the unmodified Linux build (`docs/HOI4.md`) | menu and campaign playable, slowly (4-6 fps) |
| NodeFS: copy-on-write, checksummed, crash-consistent disk (`docs/FILESYSTEM.md`) | working; FAT still mounts |
| Real PCs from a USB stick: UEFI, USB keyboard and mouse, external monitor (`docs/HARDWARE.md`) | tested in QEMU (UEFI, xHCI, two GPUs); disk in RAM, no network or sound |
| Userspace services: `fs`, `net`, `display`, `console`, `audio`, `usb`, started by the kernel's launcher in dependency order | working |

## Quick start

```sh
# Prerequisites: Rust (stable), QEMU, GRUB + xorriso for the ISO.
sudo apt-get install -y qemu-system-x86 grub-pc-bin grub-efi-amd64-bin grub-common xorriso mtools  # mtools only for DISK_FORMAT=fat

make      # build everything: kernel, userspace, ISO and disk
make run  # boot the full-screen shell in QEMU
```

At the shell, `doom` plays Doom and `video` opens the video player: a list of
the `.bap` videos in `/home/videos`, full-screen playback with sound, seeking,
volume, repeat and colour themes (`H` while playing lists the keys). The disk
ships with a homebrew demo generated at build time; add your own with
`user/video/tools/encode.sh` (see `videos/README.md`). Other commands include
`sysinfo`, `tree`, `bench`, `top` (CPU use per CPU and per process) and
`httpd` (serves these docs over HTTP), `prof` (a sampling profiler; `scripts/prof-report.py` names the hot
functions from the serial log), and the disk's layout is in
[`docs/LAYOUT.md`](docs/LAYOUT.md). Every other target is a debug or CI check; `make help`
lists them all.

```sh
make test         # headless kernel self-tests
make test-fs      # filesystem I/O through the shell
make test-snapshot # NodeFS snapshot and rollback at the shell, checked on the host
make test-httpd   # listening sockets: httpd and a Linux server, fetched from the host
make test-apps    # run the console apps from the shell
make test-cc      # compile and run a C program
make test-edit    # edit and save a file
make test-lua     # build Lua 5.4 against musl and run it
make test-linux   # run unmodified Linux binaries: glibc static and dynamic, C++, Go, Wayland
make test-gl      # draw with OpenGL (Mesa llvmpipe) on Wayland and check the picture
make test-net     # DHCP, a TCP fetch and a DNS lookup through the stack
make test-curl    # build curl and fetch from the host and the internet
make test-gcc     # build GCC for NodeOS, then compile and run C programs with it
make test-kirc    # build kirc and talk to an IRC server on the host
make test-audio   # check sound using QEMU's wav backend
make test-video   # play the demo video and check the picture and the sound
make test-shell   # scripts, editing, paging, foreground apps, Doom return
make test-shell-parser # quotes, escapes and command-file syntax
make test-fat-read # fragmented files and batched disk reads
make debug        # boot and wait for GDB on :1234
```

`build/nodeos.iso` is a hybrid BIOS/UEFI boot image. To boot a physical
machine, write that ISO to a USB drive with an image writer (for example,
Rufus in DD mode or `dd`), then select the USB device from the firmware boot
menu. Writing an image erases the selected drive. On Linux, first identify the
whole USB device with `lsblk`, then run `sudo dd if=build/nodeos.iso
of=/dev/sdX bs=4M status=progress oflag=sync` with `/dev/sdX` replaced by the
correct device (not a partition such as `/dev/sdX1`).

You should see the kernel bring itself up, run 136 self-tests, launch `init`
from an NXF module, and `init` report back from ring 3.

## The shell

NodeOS boots directly to a full-screen text shell. There is no graphical
desktop, taskbar, pointer, tiling or window chrome. The display service only
brokers the screen and keyboard: starting a full-screen application temporarily
hands it the display; exiting restores the console's exact previous contents.
The shell waits for foreground programs rather than interleaving another prompt
with their output.

The console uses a smooth 16-pixel monospace font, comfortable line spacing
and inset margins. Prompts, headings and errors use restrained, high-contrast
colours. Use `font large` for larger text, `font small` for a denser view, or
`font normal` to restore the default; earlier output remains in scrollback.

The shell starts in `/home`, your directory (docs/LAYOUT.md), and the prompt
shows where you are. Commands resolve along `PATH` (`/system/commands`), then
in the working directory, so type `sysinfo`, `tree`, `bench`, `edit notes.txt`,
`cc examples/hello.c` or `doom`. `run <path> [args...]` accepts explicit paths.
Programs start in the shell's working directory.

```text
/home> help syntax
/home> write notes.txt "first line\nsecond line\n"
/home> cp notes.txt backup.txt; grep "second line" backup.txt
/home> cd /system/docs; more layout.md
/system/docs> cd -
/home> NAME=world; echo "hello $NAME" > hello.txt
/home> ls -l /system/commands > list.txt && wc list.txt || echo "no listing"
/home> export GREETING=hi; grep hello hello.txt
```

Single and double quotes preserve spaces and empty arguments. Backslash escapes
a character; double quotes additionally accept `\n` and `\t`. Newlines and
semicolons separate commands; `#` starts a comment at a word boundary. Input is
fully parsed before execution, so an unclosed quote cannot execute the commands
before it. `source` runs UTF-8 command files, capped at 64 KiB and eight nested
files.

`NAME=value` sets a shell variable and `$NAME`, `${NAME}` or `$?` (the last
exit status) use it; a value never splits into several arguments. `export`
passes variables to every program started, `NAME=value program` to one; `env`
and `set` list them, `unset` removes them. `a && b` runs `b` only if `a`
succeeded and `a || b` only if it failed, using the exit status programs
report. `>` replaces a file with a command's output, `>>` appends, and
`program < file` feeds a program its input lines. A program's output and input
are redirected by handing it a console channel the shell serves itself, not a
file descriptor. `a | b` passes `a`'s output to `b`; each stage runs to
completion and the next one reads all of its output. `program &` runs in the
background, `jobs` lists what is still running and `kill %N` ends a job.

`help` groups commands by task; `help cp` (or another command name) shows its usage.
Directory listings put folders first and show readable file sizes.

`cp` streams file data and refuses to replace an existing destination unless
`-f` is given. It refuses copying onto the same normalized, case-insensitive
path. `grep` searches literal text and includes line numbers. `more` pages text
with Space, Enter or q. The normal filesystem commands remain: `ls`, `cat`,
`write`, `append`, `touch`, `mkdir`, `rm`, `stat`, `df` and `fstest`, and
`mv`, `head`/`tail [-n N]`, `wc`, `find [dir] [text]`, `rmdir`, `rm -r` and
`ls -l` (exact sizes, one entry per line). `mv` renames atomically on NodeFS,
directories included, and refuses to replace a file without `-f`; on a FAT
disk it copies and deletes, so it moves files only. Writes use exact text;
include `\n` in a quoted argument when you want a trailing newline.
`make test-shell-features` checks all of this by reading the disk back.
FAT creation still uses 8.3 names.

| Keys | Action |
| --- | --- |
| Left/Right, Home/End, Delete | Edit the current line |
| Up/Down | Recall the last 128 distinct adjacent history entries |
| Ctrl+A / Ctrl+E | Move to the start / end |
| Ctrl+U / Ctrl+K / Ctrl+W | Erase left / right / previous word |
| Ctrl+C / Ctrl+L | Cancel the line / clear the screen |
| Ctrl+C while a program runs | Interrupt it (`SIGINT`; a program without a handler ends) |
| Tab / Tab twice | Complete commands and paths / show matching choices |
| Ctrl+Left / Right | Move by word |
| Ctrl+D | Delete the next character |
| Shift+Page Up / Page Down | Browse 512 lines of terminal history |
| Meta+Q | Ask a foreground full-screen app to close |
| Meta or Scroll Lock | Cycle full-screen sessions |

Typing or new output returns scrollback to the live terminal. See
[`docs/CONSOLE.md`](docs/CONSOLE.md) for the display and console design.

## Doom

Put a Doom IWAD at `DOOM.WAD` in the repository root before `make` (or pass
`DOOM_WAD=/path/to/doom1.wad`); `make` packages it as `/system/packages/doom/doom.wad` on the disk.
Shareware `doom1.wad` works, so does a full `doom.wad`. Then:

```sh
make run
/> doom
```

Doom is an ordinary disk program now: launched from the shell, it reads its IWAD
from the filesystem like any other client. It holds a channel to the display service,
a channel to the filesystem and, when there is a mixer, a channel to `audio` --
it cannot create a process or reach any device, including the screen it is
drawing on, because it was handed nothing that would let it. It runs full-screen and returns to the shell when it exits.

The interesting part is not that Doom runs -- it runs on everything -- but
which design choices made the port easy and which made it hard. That is
[`docs/DOOM.md`](docs/DOOM.md).

## The shell and the programs it runs

The shell is an ordinary console client, but it reads raw keys now, so it has
history (Up/Down), cursor movement, Tab completion of commands and file names,
and Ctrl+C to abandon a line. It launches programs by name along `PATH`, or with `run <path>
[args...]`, handing each child the same session -- console, filesystem,
display, audio and network channels -- and its command line.

* `sysinfo` -- a process's view of the system: its capability set, the clock,
  the console's geometry, a memory object it allocates, and filesystem
  statistics and directory listing. `make test-apps` runs it.
* `tree` -- a recursive filesystem listing. `make test-apps`.
* `bench` -- a memory fill/verify and scheduler-yield benchmark. `make test-apps`.
* `edit` -- a full-screen code editor: syntax colouring for C, Lua and shell
  scripts, line numbers, several files in tabs (`edit a.c b.lua`,
  Ctrl+O, Ctrl+N), undo and redo, Shift-selection with cut, copy and paste,
  find and replace, go to line, comment toggling, auto-indent and closing
  brackets. F1 lists the keys. `make test-edit` types into it and reads the
  saved file back on the host; `make test-editor` tests its buffer and
  highlighting on the host.
* `doom` -- see above.
* `cc` -- a small C compiler. It reads a `.c` file from the disk, compiles it to
  a stack machine, and runs it, with a standard library of builtins (`printf`,
  `strlen`, `malloc`, `rand`, and friends). `make test-cc` compiles and runs
  `user/cc/tests/hello.c` and checks the output.
* `netprobe` -- the network stack's own smoke test, without libc in the way: it
  fetches over TCP (`netprobe 10.0.2.2 80 /`) or sends one DNS query
  (`netprobe dns example.com`). `make test-net` runs it.
* `curl` -- upstream curl, built against musl and liblx by
  `scripts/build-curl.sh`. `make test-curl` fetches from the host and from the
  internet. See [Networking](#networking).
* `kirc` -- upstream kirc 1.2.2, a terminal IRC client, built the same way by
  `scripts/build-kirc.sh`. `make test-kirc` registers with an IRC server on the
  host, joins a channel, sends a message and reads the server's replies; see
  [Linux programs](#linux-programs) for what a full-screen Linux client needs
  from the console.

```
/home> edit notes.txt
/home> cc examples/hello.c
hello, world
sum 1..10 = 55
...
```

## Linux programs

Unmodified C programs written for Linux build against musl and run on
NodeOS. `make lx-apps` fetches musl 1.2.6 and Lua 5.4.7 (from
github.com/lua/lua), builds both, and the next `make` puts them on the disk:

```
/home> lua examples/hello.lua
hello from Lua 5.4 on NodeOS
fib(20) = 6765
...
nodeos> lua
Lua 5.4.7  Copyright (C) 1994-2024 Lua.org, PUC-Rio
> print(6*7)
42
```

musl is upstream except for the seven files that issue a raw `syscall`
instruction (`user/lx/musl/`). Those now call `__lx_syscall`, and liblx
(`user/lx/`) answers each Linux syscall in-process with the handles the
program was given: descriptors 0-2 are the console, `open` is the filesystem
channel, and `mmap` is memory objects. `scripts/lx-cc` is the compiler driver,
for use as `$(CC)`. [`docs/MUSL.md`](docs/MUSL.md) has the design, what works,
and what is still to do. Threads, futexes and signals work, and so do
unmodified glibc binaries (static and dynamic, from a Linux root copied from
the build host to `/system/linux`); `make test-linux` runs them.
`make curl` builds curl 8.11.1 the same way -- it is the largest Linux program
that runs here -- and sockets are what it needed (see [Networking](#networking)).
`make kirc` builds kirc 1.2.2, an IRC client that needs more than sockets: it
puts the terminal in raw mode, reads keys itself, and redraws its input line
with ANSI cursor and erase sequences. liblx answers `tcsetattr` by switching the
console from edited lines to individual keys, and the console honours the
erase-to-end-of-line and cursor-forward sequences a line editor emits. It has no
cursor addressing beyond one row, so kirc's screen is a scrolling transcript
rather than a fixed-layout client, and its socket is read between keystrokes
rather than while it waits for one. Those are the console's limits, not kirc's:
the IRC protocol path itself is complete, and `make test-kirc` exercises it.

## Networking

There is a network service and a real TCP/IP stack behind it: e1000, ARP, IPv4,
TCP, UDP and DHCP, in `user/net`, built on smoltcp. Applications reach it through
sockets, which liblx translates into messages on one channel:

```text
   curl  --send()-->  musl  --__lx_syscall-->  liblx  --NET_SOCKET_SEND-->  net
                                                                            |
                                                          smoltcp -- e1000 --+
```

The authority to use the network is a channel, like everything else here: a
program the shell started without one finds `socket()` returning
`EAFNOSUPPORT`, and there is no ambient network to escape to. Nothing about the
stack is in the kernel.

```text
/> curl -s http://example.com/
<!doctype html><html lang="en"><head><title>Example Domain</title>...
/> curl -s -o /NOTES.TXT http://10.0.2.2:8000/notes.txt
/> netprobe dns example.com
netprobe: example.com is 104.20.23.154
```

curl is upstream 8.11.1, unmodified, configured as a cross build with
`scripts/lx-cc` as the compiler and packed as an NXF (`make curl`). It speaks
HTTP; HTTPS is not available yet, because no TLS library is linked, which is the
honest state of the port rather than a hidden one. Name resolution is musl's own
resolver running over UDP sockets, with `/etc/resolv.conf` synthesized from the
address the service learned by DHCP.

[`docs/NET.md`](docs/NET.md) has the design: the smoltcp integration, the socket
protocol, how liblx turns it into Linux system calls, what is missing (listening
sockets, IPv6, TLS) and what each of those would cost.

## Hearts of Iron IV

The largest Linux program NodeOS runs is a commercial game: the unmodified
Linux build of Hearts of Iron IV, with its own glibc, SDL2 and OpenGL, on a
Wayland compositor inside liblx and Mesa's software renderer. It reaches the
main menu in about three minutes, and a campaign starts and plays, at 4-6
frames a second on 8 virtual CPUs. You need your own copy of the game:

```sh
make run-hoi4  # boots the interactive NodeOS shell with the game disk attached
```

The system boots to the shell; it does not start the game automatically. Type
`source /home/hoi4` when you want to launch it.

The HOI4 disk also includes the Linux kernel and initramfs for NodeOS's `vm`
command. The first run needs your Steam game files and a host kernel/initramfs
build environment; the guest needs nested KVM enabled on the host
([`docs/VM.md`](docs/VM.md)). `make hoi4-disk` rebuilds the disk image.

[`docs/HOI4.md`](docs/HOI4.md) is the plan and the record: each milestone,
what the game needed from the kernel and liblx, and where the time goes.

## The C compiler

The compiler is a real one -- tokenizer, recursive-descent parser, type-aware
code generator, virtual machine -- for a deliberate subset of C: one machine
word (`int`), `char`, pointers and arrays, functions with recursion, `for`,
`while`, `if`, and the usual operators. No structs, floating point, or
preprocessor. See `user/cc/src/`; the subset's boundaries are argued in the
module comments, not hidden.

## Layout

```
kernel/     the microkernel
abi/        the kernel/userspace contract: syscalls, errors, NXF, protocols
user/       libnode (the userspace runtime) and userspace programs
user/lx/    liblx, the Linux personality: syscalls, sockets, Wayland
nodefs/     the NodeFS on-disk format, shared by the fs service and tools
tools/      nxfpack (ELF -> NXF), nodefs, syscall-census, wl-headless
scripts/    builds of upstream programs, disk images and the QEMU tests
tests/      the hostile-userspace stress cases
grub/       boot loader configuration
docs/       design documents
```

## Design documents

* [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) -- why the system is shaped
  the way it is, and what each decision costs.
* [`docs/BUILD.md`](docs/BUILD.md) -- how a bare-metal kernel gets built with a
  stable Rust toolchain and no custom target.
* [`docs/NXF.md`](docs/NXF.md) -- the executable format.
* [`docs/HARDWARE.md`](docs/HARDWARE.md) -- booting a real PC from a USB stick:
  the external monitor, USB input, and what QEMU had been hiding.
* [`docs/CONSOLE.md`](docs/CONSOLE.md) -- the full-screen console, display broker
  and shell workflows.
* [`docs/DOOM.md`](docs/DOOM.md) -- what porting Doom exercised, and the one
  gap it found.
* [`docs/MUSL.md`](docs/MUSL.md) -- the plan for running ordinary Linux
  programs: musl over an in-process Linux personality, and what the kernel
  needs for it.
* [`docs/NET.md`](docs/NET.md) -- the network: smoltcp over the e1000 driver, the
  socket service, liblx's Linux sockets, and what networking cannot do yet.
* [`docs/FILESYSTEM.md`](docs/FILESYSTEM.md) -- NodeFS: copy-on-write,
  checksums, and how it survives a crash.
* [`docs/LAYOUT.md`](docs/LAYOUT.md) -- where things live on the disk.
* [`docs/GCC.md`](docs/GCC.md) -- building GCC and binutils for NodeOS, and
  running them there.
* [`docs/HOI4.md`](docs/HOI4.md) -- running Hearts of Iron IV: the milestones,
  what each one needed, and the measurements.

## Licence

NodeOS is released under the [MIT License](LICENSE). The Doom port in
`user/doom/csrc/` is GPL-2.0-or-later, and other third-party files and
the programs the build downloads or copies from the host keep their own
licenses; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
