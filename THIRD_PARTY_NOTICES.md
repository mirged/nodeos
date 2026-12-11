# Third-party notices

NodeOS is released under the [MIT License](LICENSE). That license covers the
kernel, user programs, tools, scripts and documentation in this repository,
except for the third-party sources listed here, which stay under their own
licenses. Vendored files keep their original copyright and license notices;
do not strip them.

## Doom port

`user/doom/csrc/` is [doomgeneric](https://github.com/ozkl/doomgeneric), a
portable fork of Chocolate Doom, under the
[GNU General Public License, version 2 or later](user/doom/csrc/COPYING).
Copyright (C) 1993-1996 Id Software, Inc., (C) 2005-2014 Simon Howard and
other contributors, as stated in each file.

The NodeOS platform files in that directory (`doomgeneric_nodeos.c`,
`i_nodeossound.c`) are distributed under the same license, and so is the
`doom` program built from them. The rest of `user/doom/` (the Rust launcher in
`src/`, the freestanding libc in `include/` and `libc/`, and the tests) is
MIT-licensed with the rest of NodeOS.

The Doom IWAD (`DOOM.WAD`) is not part of this repository and is not covered by
any license here. Use a shareware `doom1.wad` or a copy of the game you own.

## musl

The files under `user/lx/musl/` replace parts of
[musl](https://musl.libc.org/) 1.2.6 and are derived from it. musl is under the
MIT license, copyright (c) 2005-2020 Rich Felker, et al. See musl's
`COPYRIGHT` file for the full notice.

## Terminal font

`user/libdraw/src/terminal-font/` contains glyph atlases derived from DejaVu
Sans Mono, under the Bitstream Vera license with DejaVu changes in the public
domain. The full text is in
[`LICENSE.txt`](user/libdraw/src/terminal-font/LICENSE.txt).

## Built from upstream sources

These programs are not vendored. Build scripts download them and the disk image
includes the result; each keeps its own license:

- [musl](https://musl.libc.org/) 1.2.6 (`scripts/build-musl.sh`), MIT
- [curl](https://curl.se/) 8.11.1 (`scripts/build-curl.sh`), the curl license
  (MIT-style)
- [kirc](https://github.com/mcpcpc/kirc) 1.2.2 (`scripts/build-kirc.sh`), MIT
- [Lua](https://www.lua.org/) 5.4.7 (`scripts/build-lx-apps.sh`), MIT
- [GCC](https://gcc.gnu.org/) 14.2.0 (`scripts/build-gcc.sh`), GPL-3.0-or-later
  with the GCC Runtime Library Exception for `libgcc` and the other runtime
  libraries
- [GNU binutils](https://www.gnu.org/software/binutils/) 2.43.1
  (`scripts/build-gcc.sh`), GPL-3.0-or-later
- [GMP](https://gmplib.org/) 6.3.0, [MPFR](https://www.mpfr.org/) 4.2.1 and
  [MPC](https://www.multiprecision.org/mpc/) 1.3.1, linked into GCC
  (`scripts/build-gcc.sh`), LGPL-3.0-or-later
- [mlcde](https://github.com/mirged/mlcde) (`scripts/build-mlcde.sh`), MIT,
  with the crates it depends on under their own licenses (MIT or Apache-2.0
  for most); its Lua 5.4 is linked in through `mlua` (MIT)

A disk that carries GCC and binutils is subject to the GPL for those programs:
whoever distributes such a disk must offer their source, which the build
script fetches from the GNU mirrors.

## Copied from the build host

Some disks carry Linux libraries and programs copied from the Debian (or
similar) machine that builds them, not from this repository. Each keeps its
upstream license, and its copyright files are in the host's
`/usr/share/doc/<package>/copyright`:

- `scripts/build-linux-root.sh` makes the Linux root at `/system/linux`: glibc
  (LGPL-2.1-or-later), libstdc++ and libgcc (GPL-3.0 with the GCC Runtime
  Library Exception), whatever libraries the named programs need, and the
  programs themselves (for example coreutils, GPL-3.0-or-later). With `--gl` it
  adds libglvnd, Mesa and LLVM (MIT and Apache-2.0 with LLVM exceptions, among
  others), libdrm, libwayland, libxkbcommon and the xkeyboard-config and X11
  locale data (MIT-style).
- `scripts/build-linux-tests.sh` builds the Linux test programs with the host's
  GCC; the static ones contain glibc (LGPL-2.1-or-later), and `hello.go` is
  built with the host's Go toolchain (BSD-3-Clause).
- `tools/wl-headless` and the Wayland tests generate code from the
  `xdg-shell` protocol description in wayland-protocols (MIT).
- `scripts/build-mlcde.sh` copies DejaVu Sans and DejaVu Sans Mono
  (`fonts-dejavu-core`) to `/system/packages/mlcde/fonts`, under the Bitstream
  Vera license with DejaVu changes in the public domain.

Distributing such a disk means meeting those licenses, including offering the
source of the LGPL and GPL components.

## Hearts of Iron IV

`scripts/build-goldberg.sh` builds [gbe_fork](https://github.com/Detanup01/gbe_fork),
a maintained fork of the Goldberg Steam emulator, under the GNU Lesser General
Public License, version 3. It is built from source and kept in `build/`; it is
not part of this repository.

The game itself is proprietary software by Paradox Interactive. Nothing of it
is in this repository: `scripts/build-hoi4-disk.sh` copies a copy you own from
your own Steam library onto a disk image that stays on your machine. Do not
distribute that disk image.

## Videos

`videos/` is ignored by git except for its README: videos you convert stay on
your machine and are not covered by any license here. The demo the build puts
on the disk is generated by `user/video/tools/gen_demo.c` and is MIT-licensed
with the rest of NodeOS.
