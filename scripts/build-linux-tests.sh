#!/bin/sh
# Build the unmodified Linux programs `make test-linux` runs on NodeOS
# through `linux` (user/lx/linux): plain host builds, nothing NodeOS-specific.
#
#   build/linux-tests/hello-static       glibc, static
#   build/linux-tests/hello-static-pie   glibc, static PIE
#   build/linux-tests/hello-dynamic      glibc, dynamically linked
#   build/linux-tests/cpp                C++: libstdc++, threads, exceptions
#   build/linux-tests/bigmem             5 GiB touched from 4 threads
#   build/linux-tests/avx                YMM state across context switches
#   build/linux-tests/ipc                Unix sockets and ptys across fork
#   build/linux-tests/wlshm              a Wayland wl_shm client
#   build/linux-tests/eglgl              OpenGL through EGL on Wayland (make test-gl)
#   build/linux-tests/hello-go           Go, if `go` is installed
#
# and the Linux root their libraries come from (scripts/build-linux-root.sh),
# with Debian's own ls, sort and sha256sum.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/build/linux-tests
src=$root/user/lx/tests/linux
mkdir -p "$out"

gcc -O2 -static -o "$out/hello-static" "$src/hello.c" -lpthread
gcc -O2 -static-pie -o "$out/hello-static-pie" "$src/hello.c" -lpthread
gcc -O2 -o "$out/hello-dynamic" "$src/hello.c" -lpthread
g++ -O2 -o "$out/cpp" "$src/cpp.cc" -pthread
gcc -O2 -o "$out/bigmem" "$src/bigmem.c" -lpthread
gcc -O2 -o "$out/avx" "$src/avx.c" -lpthread
gcc -O2 -o "$out/ipc" "$src/ipc.c" -lutil
xdg_shell=$(pkg-config --variable=pkgdatadir wayland-protocols)/stable/xdg-shell/xdg-shell.xml
mkdir -p "$out/gen"
wayland-scanner client-header "$xdg_shell" "$out/gen/xdg-shell-client-protocol.h"
wayland-scanner private-code "$xdg_shell" "$out/gen/xdg-shell-protocol.c"
gcc -O2 -I"$out/gen" -o "$out/wlshm" "$src/wlshm.c" "$out/gen/xdg-shell-protocol.c" $(pkg-config --cflags --libs wayland-client)
gcc -O2 -I"$out/gen" -o "$out/eglgl" "$src/eglgl.c" "$out/gen/xdg-shell-protocol.c" \
    $(pkg-config --cflags --libs wayland-client wayland-egl egl gl) -lm
"$root/scripts/build-linux-root.sh" "$out/hello-dynamic" "$out/ipc" "$out/cpp" "$out/bigmem" "$out/wlshm" /usr/bin/ls /usr/bin/sort /usr/bin/sha256sum \
    /usr/bin/bash /usr/bin/tr /usr/bin/wc /usr/bin/sleep
cp "$src/fork.sh" "$out/fork.sh"
printf 'tanks\nplanes\nships\ninfantry\n' > "$out/words.txt"

if command -v go >/dev/null 2>&1; then
    (cd "$src" && GOOS=linux GOARCH=amd64 CGO_ENABLED=0 GOFLAGS=-mod=mod GO111MODULE=off \
        go build -o "$out/hello-go" hello.go)
else
    rm -f "$out/hello-go"
    echo "build-linux-tests: no Go toolchain; skipping hello-go" >&2
fi
