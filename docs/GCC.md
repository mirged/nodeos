# GCC on NodeOS

GCC 14.2 and binutils 2.43.1 run on NodeOS. At the shell:

```
/home> cd /tmp
/tmp> gcc -O2 -o sieve /home/examples/sieve.c -lm
/tmp> sieve 1000
```

`make gcc` builds them and `make test-gcc` checks them in QEMU: it compiles a
program from the disk, runs it, then compiles two files separately and links
them. Once `make gcc` has run, `make` puts the compiler on the disk as the
package `/system/packages/gcc` (docs/LAYOUT.md). The command
`/system/commands/gcc.nxf` is a small program that execs
`/system/packages/gcc/bin/gcc`. The driver has to start from inside its
package, because it finds `cc1` and the headers relative to the path it was
started as. That also makes the package relocatable: GCC is configured with
`--prefix=/gcc` and works from wherever it is installed.

Under KVM, `gcc -O2` on the test program takes about 40 seconds, most of
it spent loading `cc1`.

Only C is enabled. GCC itself is C++, so C++ would mostly be a matter of
building `cc1plus` and installing libstdc++ (the host side already builds
both). The limits are listed at the end.

## What runs when you type `gcc`

```
gcc (driver)
  ├─ cc1         hello.c   -> /tmp/ccXXXXXX.s
  ├─ as          .s        -> /tmp/ccYYYYYY.o
  └─ collect2
       └─ collect-ld                 (user/gcc/collect-ld.c)
            ├─ ld        objects  -> hello  (static ELF, user/lx/lx.ld layout)
            └─ nxfpack   hello    -> hello  (NXF, what the loader runs)
```

Every arrow is a `posix_spawn` and a `waitpid`, unchanged from Linux. Each
program is a static musl program linked with liblx, as Lua and curl are
(docs/MUSL.md).

## The pieces

**Loading large programs (kernel, `loader::load_from_vmo`).**
`process_load` used to copy the whole image into one kernel heap buffer.
Large heap blocks come straight from the buddy allocator, which stops at
4 MiB, so nothing bigger could start. The loader now reads only the header
and tables (`nxf::head_len`, `Image::parse_head`), streams the checksum,
and copies each segment from the caller's VMO through a 64 KiB buffer.
Images up to 256 MiB load this way.

**Long file names (`user/fs/src/fat.rs`).** GCC's own temporaries include
`ccXXXXXX.cdtor.c`, which is not 8.3. The filesystem now creates long names:
the LFN entries, then a unique `NAME~N.EXT` alias, all in one sector so that
`unlink` removes them together. `make test-fat-read` covers it, and
`make test-gcc` reads a long name NodeOS wrote back on the host. (The disk
is now NodeFS, docs/FILESYSTEM.md, which has no 8.3 names at all; this
applies when the disk is FAT.)

**Starting programs (liblx, `user/lx/src/spawn.rs`).** musl's `posix_spawn`
calls `__clone(child, stack, CLONE_VM|CLONE_VFORK)`. liblx answers it the way
docs/MUSL.md §4.3 planned. It saves the caller's callee-saved registers, its
descriptor table and working directory, then runs `child` on the stack it was
given. When the child calls `execve`, liblx launches the NXF with
`libnode::session::launch`, puts the parent's state back and returns the new
pid from `__clone`. A child that `_exit`s instead, because the exec failed,
becomes a child that has already exited. `wait4` waits for
`PROCESS_TERMINATED` and reads the exit code. A fault (code -11) reads as
`SIGSEGV`. `pipe2` gives an in-process pipe, which is what `posix_spawn` uses
to report an exec failure. `execve` outside a spawn runs the program as a
child and exits with its status.

**Linking (`user/gcc/collect-ld.c`, the `specs` file).** NodeOS runs NXF, not
ELF. collect2 prefers a `collect-ld` in the compiler's directory to `ld`, so
that is where packing happens. The `specs` file in the package's `lib/gcc/...` sets up
the NodeOS link: no crt files (liblx's `_start` is the entry point), the
`lx.ld` layout, and `-lc -llx -lgcc`.

**nxfpack on NodeOS.** The same `tools/nxfpack` source, built as a std Rust
program for `x86_64-unknown-linux-musl` and linked by `scripts/lx-cc`. For
that to link, liblx's own Rust runtime (libnode, core, alloc, compiler
builtins) is now private to it: `make lx` partial-links liblx into one object
and keeps only `_start`, `__lx_syscall`, `__lx_clone` and
`__lx_clone_resume` global. Any std Rust program can be built for NodeOS the
same way.

## How it is built (`scripts/build-gcc.sh`)

1. **cross**: binutils and GCC (C, C++) on the host, targeting
   `x86_64-linux-musl` against `build/sysroot`, into `build/xgcc`. This exists
   to produce a libstdc++ for musl, which `cc1` links against. Its sysroot's
   `crt1.o` carries a stub `__lx_syscall` so that configure's link tests pass.
   No NodeOS program links that `crt1.o`.
2. **native**: binutils and GCC again as a Canadian cross (build: this
   machine, host = target: `x86_64-linux-musl`). They are compiled by stage
   1 through wrappers in `build/gcc/tools` that link the NodeOS way: `lx.ld`,
   musl, liblx, libgcc, plus libstdc++ for C++.
3. **install**: `build/gcc/disk/gcc`, the tree that goes onto the disk. Every
   program is stripped and packed as NXF under its usual name. The tree also
   holds musl's headers and `libc.a`, liblx, `lx.ld`, libgcc (from stage 1),
   the `specs` file, `collect-ld` and nxfpack.

Sources are pinned by SHA-256 and cached in `build/cache`. The first build
takes about half an hour on a 16-thread machine. Building nxfpack needs
`rustup target add x86_64-unknown-linux-musl`.

## Limits

* **`.C` is C++.** GCC reads an upper-case `.C` suffix as C++, and there is
  no `cc1plus`. Files the build copies onto the disk under upper-case names
  show up as `HELLO.C`, so use `gcc -x c HELLO.C` or a lower-case name. Long names
  are created only in printable ASCII, up to 195 characters.
* **No pipes between processes.** A spawned program gets the console as
  descriptors 0 to 2, whatever the parent had there, so `gcc -pipe` and output
  redirected through a child do not work. Without `-pipe`, GCC uses temporary
  files, which is the default anyway.
* **C only, static only, no LTO, no plugins.** Each would be a configure flag
  away, plus the runtime libraries it needs.
* **Memory.** `cc1` asks for up to 1 GiB. `make test-gcc` boots QEMU with 1G.
* **Speed.** Every `FS_READ` moves 32 KiB, so loading `cc1` (about 30 MB)
  takes a thousand round trips each time the driver starts it.
