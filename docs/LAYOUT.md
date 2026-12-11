# How the disk is laid out

```text
/
├── system/                 the installed system. The build writes it; programs only read it.
│   ├── boot/               the boot set: init, fs, console, display, audio, net, shell
│   ├── commands/           one .nxf per command the shell runs by name ($PATH)
│   ├── packages/<name>/    software made of more than one file: gcc/, doom/, mlcde/
│   ├── linux/              a Linux root for unmodified Linux binaries (only on disks that need one)
│   └── docs/               this documentation
├── home/                   your files. $HOME, and where the shell starts.
│   ├── examples/           sample sources: hello.c, hello.lua, sieve.c, ...
│   └── videos/             what `video` plays
├── state/<program>/        what programs keep between runs
└── tmp/                    scratch: compiler temporaries, test leftovers
```

Four directories, and nothing else at the root. Every name is lower case,
including file names; executables end in `.nxf`. `make disk` builds exactly
this (the `disk` rule in the Makefile is the definitive list), and
`scripts/disk ls build/disk.img /` shows it.

## Why it looks like this

The Unix hierarchy sorts files by **type**: programs in `bin`, libraries in
`lib`, settings in `etc`, data in `share`, all split again across `/`,
`/usr` and `/usr/local`, with `/var` for anything that changes. That made
sense for a multi-user machine where the question was "which disk is
mounted read-only, and which partition do the users get". NodeOS has neither
users nor ambient authority, so this layout answers different questions.

**1. Directories are sorted by who writes them.** There are four writers,
and each gets one directory:

| | Written by | Read by | Survives a reboot |
| --- | --- | --- | --- |
| `/system` | the build, never a running program | everything | yes |
| `/home` | the person, through the programs they run | the person's programs | yes |
| `/state` | each program, in its own subdirectory | that program | yes |
| `/tmp` | anything | anything | not promised |

So "can I delete this?" has an answer from the path alone. Anything under
`/system` comes back with `make`. `/home` is yours. `/state/<program>` is
that program's memory. `/tmp` is nobody's.

**2. A directory is a unit of authority.** An NXF image asks for files by
path prefix (`FILE_READ:/system/packages/doom`, docs/NXF.md), and the
launcher grants or withholds each request. The layout is arranged so that
the grants a program naturally needs are single prefixes: read its own
package, write its own state, read or write the person's files if that is
its job. No program has to be given "read `/usr/lib` and `/usr/share/doom`
and `/etc/doom.conf`". The launcher grants whole sessions today, but the
layout is built for when it narrows them.

**3. One place answers each question.**

| Question | Answer |
| --- | --- |
| What can I run? | `/system/commands` (it *is* `$PATH`) |
| What does the machine boot? | `/system/boot` |
| Where is GCC, and everything it needs? | `/system/packages/gcc`, all of it |
| Where are my files? | `/home` |
| Where do I put scratch? | `/tmp` |

**4. Commands are entry points; packages hold everything else.** A command
is one file the shell can find by name. Software with more than one file
lives in its package, and a command fronts it. `/system/commands/gcc.nxf`
starts `/system/packages/gcc/bin/gcc`, and Doom reads its IWAD from
`/system/packages/doom/doom.wad`. A package is self-contained: removing its
directory and its command removes the software, with nothing left elsewhere.
GCC's package is relocatable (its driver finds its parts relative to
itself), so it would work anywhere, but this is where it lives.

**5. Services are not commands.** The boot set (init, fs, console, display,
audio, net, shell) are the processes NodeOS is made of. Their images are in
`/system/boot`, off `$PATH`, so typing `fs` at the shell does nothing and
completion never offers it. `run /system/boot/init.nxf` still starts one,
by path, on purpose.

**6. The disk does not reuse the kernel's names.** A process's namespace
(`kernel/src/task/namespace.rs`) binds names like `/svc/fs`, `/dev/block0`
and `/proc/self` to *capabilities*. The disk has no `/svc`, `/dev` or
`/proc`, so a path never means a file in one context and a live service in
another.

**7. Lower case, whole words.** No `usr`, `etc`, `var`, `opt` or `sbin`:
each was an abbreviation for a distinction NodeOS does not make. Names on
the disk are lower case because NodeFS compares them ignoring case
(docs/FILESYSTEM.md) and keeps what it was given, so lower case is what
`ls` should show. It also spares GCC from reading `HELLO.C` as C++.

## What follows from it

* **The shell** starts in `/home` with `HOME=/home`, `PATH=/system/commands`
  and `SHELL=/system/boot/shell.nxf`. A command is looked up along `PATH`
  (colon-separated, so `PATH=/system/commands:/home/bin` works), then in the
  working directory, so a program just compiled runs by name. `cd` with no
  argument goes home.
* **Linux programs** (musl and liblx) start with the same `PATH` and `HOME`.
  The few Linux paths they expect, `/etc/resolv.conf` and `/etc/hosts`, are
  answered inside liblx from the network service and never touch the disk,
  so there is no `/etc`.
* **Unmodified Linux binaries** (glibc's) need a Linux file system: the
  dynamic linker at `/lib64`, libraries under `/usr/lib`, data under
  `/usr/share`. They get one without the root having it: liblx maps `/lib`,
  `/lib64`, `/usr` and `/etc` to `/system/linux`, inside the program only.
  The disks for `make test-linux` and `make test-gl` carry such a root,
  copied from the build host by `scripts/build-linux-root.sh`; the ordinary
  disk does not.
* **Hearts of Iron IV** gets its own disk (`scripts/build-hoi4-disk.sh`),
  with a fifth directory at the root, `/games/hoi4`, holding the game. That
  disk is for running the game, not a model for the system's layout.
* **GCC** writes its temporaries to `/tmp`, and `make test-gcc` builds in
  `/tmp` from sources in `/home/examples`.
* **The tests** write only under `/tmp`. The shell's `fstest` drives
  `/tmp/fstest.txt`.

## Adding something

| You have | It goes in |
| --- | --- |
| a single-file program | `/system/commands/<name>.nxf` |
| a program with data, libraries or helpers | `/system/packages/<name>/`, plus a command that starts it |
| a boot service | `/system/boot/<name>.nxf`, and grub/grub.cfg |
| a sample or fixture people should see | `/home/examples/` |
| something a program must remember | `/state/<program>/` |
| documentation | `/system/docs/<name>.md` (the build copies `docs/*.md`) |
