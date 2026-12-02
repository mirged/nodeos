#!/bin/sh
# Build the Linux programs that run on NodeOS through musl and liblx, and pack
# each as an NXF in build/lx/:
#
#   hello.nxf   user/lx/tests/hello.c: stdio, malloc, floats, errno
#   spawn.nxf   user/lx/tests/spawn.c: posix_spawn, waitpid, pipes
#   threads.nxf user/lx/tests/threads.c: pthreads, futexes, mmap/mprotect
#   signals.nxf user/lx/tests/signals.c: handlers, masks, faults, kill
#   linux.nxf   user/lx/linux/linux.c: the loader for unmodified Linux ELFs
#   lua.nxf     Lua 5.4.7, cloned from github.com/lua/lua and built unmodified
#   stdtest.nxf user/lx/rust/stdtest: Rust's std (with scripts/lx-cargo), if
#               the x86_64-unknown-linux-musl Rust target is installed
#
#   scripts/build-lx-apps.sh <nxfpack>
#
# Needs the sysroot (scripts/build-musl.sh) and build/lx/liblx.a (`make lx`).
# Fetching Lua needs git and network access, once; the clone is cached.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
nxfpack=${1:?usage: build-lx-apps.sh <nxfpack>}
out=$root/build/lx
cache=$root/build/cache
lua_tag=v5.4.7
lua_src=$cache/lua-${lua_tag#v}
cc=$root/scripts/lx-cc
mkdir -p "$out" "$cache"

# Every `syscall` instruction left in a program must belong to libnode or
# liblx -- Rust code speaking the NodeOS ABI. One inside a C function would be
# musl (or the program) handing the NodeOS kernel a Linux syscall number:
# Linux 1 is `write`, NodeOS 1 is `process_create`.
check_no_raw_syscalls() {
    offenders=$(objdump -d "$1" |
        awk '/^[0-9a-f]+ <.*>:$/ { fn = $2 } /\tsyscall *$/ { print fn }' |
        sort -u | grep -vE '^<(_R|__libnode_start>|__libnode_main>|__lx_syscall>|__lx_thread_entry>|__lx_final_exit>|__lx_unmapself>|__lx_upcall>|__lx_clone_child>|__lx_enter_linux>)' || true)
    if [ -n "$offenders" ]; then
        echo "build-lx-apps: $1 issues raw syscalls outside libnode/liblx:" >&2
        echo "$offenders" >&2
        exit 1
    fi
}

pack() {
    check_no_raw_syscalls "$out/$1"
    "$nxfpack" "$out/$1" -o "$out/$1.nxf" --name "$1" \
        --cap PROCESS --cap LOAD --cap CHANNEL --cap MEMORY --cap CLOCK --cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE \
        --stack 1M --heap 2M --max-memory 256M
}

"$cc" -O2 -Wall -o "$out/hello" "$root/user/lx/tests/hello.c"
pack hello

"$cc" -O2 -Wall -o "$out/spawn" "$root/user/lx/tests/spawn.c"
pack spawn

"$cc" -O2 -Wall -o "$out/threads" "$root/user/lx/tests/threads.c"
pack threads

"$cc" -O2 -Wall -o "$out/signals" "$root/user/lx/tests/signals.c"
pack signals

# Linked at 1 GiB, so that the Linux binaries it loads can have 0x400000.
# Not higher: musl's libc.a is not position-independent, so everything
# linked with it has to sit below 2 GiB.
"$cc" -O2 -Wall -Wl,--defsym=LX_PROGRAM_BASE=0x40000000 -o "$out/linux" "$root/user/lx/linux/linux.c"
pack linux

if [ ! -f "$lua_src/onelua.c" ]; then
    rm -rf "$lua_src"
    git -c advice.detachedHead=false clone -q --depth 1 --branch "$lua_tag" \
        https://github.com/lua/lua "$lua_src"
fi
# onelua.c is Lua's own single-file build of the interpreter. LUA_USE_POSIX
# turns on the POSIX bits (isatty, mkstemp, popen) a Linux build would use.
"$cc" -O2 -std=gnu99 -DLUA_USE_POSIX -w -o "$out/lua" "$lua_src/onelua.c" -lm
pack lua

# Rust's standard library, through liblx like any C program.
if [ -d "$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-musl" ]; then
    CARGO_TARGET_DIR=$root/build/lx/rust-target "$root/scripts/lx-cargo" build --release -q \
        --manifest-path "$root/user/lx/rust/stdtest/Cargo.toml"
    cp "$root/build/lx/rust-target/x86_64-unknown-linux-musl/release/stdtest" "$out/stdtest"
    pack stdtest
else
    echo "build-lx-apps: skipping stdtest; run 'rustup target add x86_64-unknown-linux-musl' to build it" >&2
fi
