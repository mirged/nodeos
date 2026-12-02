#!/bin/sh
# Build the unmodified Linux programs `make test-linux` runs on NodeOS
# through `linux` (user/lx/linux): plain host builds, nothing NodeOS-specific.
#
#   build/linux-tests/hello-static       glibc, static
#   build/linux-tests/hello-static-pie   glibc, static PIE
#   build/linux-tests/hello-go           Go, if `go` is installed
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/build/linux-tests
src=$root/user/lx/tests/linux
mkdir -p "$out"

gcc -O2 -static -o "$out/hello-static" "$src/hello.c" -lpthread
gcc -O2 -static-pie -o "$out/hello-static-pie" "$src/hello.c" -lpthread

if command -v go >/dev/null 2>&1; then
    (cd "$src" && GOOS=linux GOARCH=amd64 CGO_ENABLED=0 GOFLAGS=-mod=mod GO111MODULE=off \
        go build -o "$out/hello-go" hello.go)
else
    rm -f "$out/hello-go"
    echo "build-linux-tests: no Go toolchain; skipping hello-go" >&2
fi
