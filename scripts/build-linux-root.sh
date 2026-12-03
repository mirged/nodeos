#!/bin/sh
# Build the Linux root NodeOS keeps at /system/linux (docs/HOI4.md, M2): the
# host's glibc dynamic linker and, for each program named, the shared
# libraries it needs, copied from this (Debian) host into build/linux-root
# with Debian's layout:
#
#   lib64/ld-linux-x86-64.so.2
#   usr/lib/x86_64-linux-gnu/<library>        (merged /usr: /lib is the same)
#   usr/bin/<program>
#
# In Linux mode liblx maps /lib, /lib64, /usr, /etc ... under /system/linux,
# so ld.so finds these where it looks on Linux.
#
#   scripts/build-linux-root.sh [--gl] PROGRAM_OR_LIBRARY...
#
# --gl adds OpenGL and EGL in software and what a Wayland program needs:
# glvnd, Mesa (llvmpipe) and what it loads, Mesa's EGL vendor file (and only
# Mesa's), its drirc defaults, and the xkb and X11 locale data.
# LINUX_ROOT names another output directory (default build/linux-root).
#
# `ldd` runs with the caller's LD_LIBRARY_PATH, so a program with private
# libraries (a game's) can name where they are.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=${LINUX_ROOT:-$root/build/linux-root}
libdir=$out/usr/lib/x86_64-linux-gnu
mkdir -p "$out/lib64" "$libdir" "$out/usr/bin"

if [ "${1:-}" = --gl ]; then
    shift
    lib=/usr/lib/x86_64-linux-gnu
    # glvnd finds its vendor by these files, not by linking: ldd sees none
    # of Mesa, so name it all.
    set -- "$@" $lib/libEGL.so.1 $lib/libEGL_mesa.so.0 $lib/libGL.so.1 $lib/libGLX.so.0 $lib/libGLX_mesa.so.0 \
        $lib/libOpenGL.so.0 $lib/libGLdispatch.so.0 $lib/libGLU.so.1 $lib/libgbm.so.1 \
        $lib/libwayland-client.so.0 $lib/libwayland-cursor.so.0 $lib/libwayland-egl.so.1 $lib/libxkbcommon.so.0
    mkdir -p "$out/usr/share/glvnd/egl_vendor.d" "$out/usr/share/drirc.d"
    cp /usr/share/glvnd/egl_vendor.d/50_mesa.json "$out/usr/share/glvnd/egl_vendor.d/"
    cp /usr/share/drirc.d/00-mesa-defaults.conf "$out/usr/share/drirc.d/"
    # xkbcommon's keyboard descriptions (SDL will not start without them)
    # and Xlib's locale tables.
    mkdir -p "$out/usr/share/X11"
    cp -rL /usr/share/X11/xkb /usr/share/X11/locale "$out/usr/share/X11/"
fi

cp -L /lib64/ld-linux-x86-64.so.2 "$out/lib64/"
for program in "$@"; do
    case $program in
        /usr/bin/*) cp -L "$program" "$out/usr/bin/" ;;
        # A library named directly (one that is dlopen'd, so no program's
        # ldd lists it): copy it too.
        */lib/x86_64-linux-gnu/*.so*) cp -L "$program" "$libdir/$(basename "$program")" ;;
    esac
    # `ldd` prints "name => /path (address)" for each library, and the
    # interpreter as "/lib64/ld-linux-x86-64.so.2 (address)".
    # Paths may hold spaces (a game's directory), so the rest of the line is
    # the path.
    ldd "$program" | sed -n 's/^[[:space:]]*\([^ ]*\) => \(\/.*\) (0x[0-9a-f]*)$/\1 \2/p' | while read -r name path; do
        cp -L "$path" "$libdir/$name"
    done
done
# The xkb keymap liblx's compositor gives Wayland clients (user/lx/src/wl.rs).
mkdir -p "$out/usr/share/nodeos"
cc -O2 -o "$root/build/dump-keymap" "$root/tools/wl-headless/dump-keymap.c" $(pkg-config --cflags --libs xkbcommon)
"$root/build/dump-keymap" > "$out/usr/share/nodeos/keymap.xkb"

echo "build-linux-root: $(find "$out" -type f | wc -l) files, $(du -sh "$out" | cut -f1)"
