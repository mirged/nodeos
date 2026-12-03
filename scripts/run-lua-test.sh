#!/usr/bin/env bash
# Boot NodeOS and run the Linux programs built against musl: C test programs
# (stdio, posix_spawn, pthreads), Lua 5.4 (github.com/lua/lua) running a
# script from the disk, and -- when the Rust musl target is installed -- a
# Rust program using the standard library's threads, sync, time, fs and
# process APIs.
#
# Both are ordinary C, compiled with scripts/lx-cc against the NodeOS musl
# sysroot. liblx mirrors everything they write to stdout into the kernel log,
# prefixed `lx: |`, which is what this script greps. Getting the expected lines
# means the whole path worked: the shell launched an NXF packed from a static
# musl ELF, musl started up on liblx's Linux-style stack and auxv, TLS came up
# through the new per-thread FS base, and stdio, malloc, floating point and
# files all went through liblx to the console and filesystem services.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-lua-test
LOG="${ROOT}/build/lua-test.log"
PORT="${PORT:-45485}"
EXPECT_PREFIX="lx: | "
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}"
boot_guest
wait_for_mount 20

# Wait for the Nth "lx: exited with" line: each program reports its exit.
wait_for_exit() {
    local count="$1" seconds="$2" waited=0
    while (( waited < seconds * 4 )); do
        (( $(plain_log | grep -c "lx: exited with") >= count )) && return 0
        sleep 0.25
        waited=$(( waited + 1 ))
    done
    return 1
}

type_line "run /system/commands/hello.nxf"
if ! wait_for_exit 1 60; then
    echo "run-lua-test: FAIL -- the musl hello program did not finish" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
expect "hello from musl on NodeOS"
expect "argc=1 argv[0]=/system/commands/hello.nxf"
expect "float: 3.142 3e-05"
expect "malloc: ok"
expect "fopen missing: No such file or directory (errno 2)"

# posix_spawn and waitpid, as GCC's driver uses them: the child runs and its
# exit status comes back; one exit line for the child, one for the parent.
type_line "run /system/commands/spawn.nxf"
if ! wait_for_exit 3 60; then
    echo "run-lua-test: FAIL -- the spawn test did not finish" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
expect "child says hello from /home"
expect "child exit: 7"
expect "spawn /system/commands/nothere.nxf: No such file or directory"
expect "missing: -1"
expect "pipe: ok 0"
expect "ECHILD: 1"
expect "spawn done"

# pthreads: thread_create, futexes, a joiner woken by the exiting thread's
# cleared tid, and page-granular munmap/mprotect.
type_line "run /system/commands/threads.nxf"
if ! wait_for_exit 4 60; then
    echo "run-lua-test: FAIL -- the pthread test did not finish" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
expect "mutex: counter=80000 (expected 80000), results=6"
expect "condvar: woken"
expect "timedwait: ETIMEDOUT"
expect "detached: ran"
expect "mm: munmap middle=0 ends=ac mprotect=0 wrote=n"
expect "threads done"

# Signals: handlers, masks, faults as signals, interrupting a sleeping and a
# spinning thread, sigsuspend, and kill between processes. Two exit lines:
# a child that caught SIGTERM, and the test itself.
type_line "run /system/commands/signals.nxf"
if ! wait_for_exit 6 60; then
    echo "run-lua-test: FAIL -- the signal test did not finish" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
expect "raise: hits=1 signal=10"
expect "mask: pending=1 ran-after-unblock=1"
expect "segv: signal=11 address=0x10"
expect "fpe: signal=8"
expect "nanosleep: rc=-1 errno=Interrupted system call left>50s=1"
expect "pthread_kill: on target thread=1"
expect "busy loop: interrupted=1"
expect "sigsuspend: rc=-1 eintr=1 ran=1 blocked-again=1"
expect "child handler: exited=1 code=3"
expect "child default: signaled=1 signal=2"
expect "signals done"

type_line "run /system/commands/lua.nxf /home/examples/hello.lua"
if ! wait_for_exit 7 120; then
    echo "run-lua-test: FAIL -- lua did not finish" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
expect "hello from Lua 5.4 on NodeOS"
expect "fib(20) = 6765"
expect "pi ~ 3.141593, sqrt(2) = 1.4142, 2^0.5 = 1.41421"
expect "int division: 7 // 2 = 3, float: 3.5"
expect "sorted: brown dog fox jumps lazy over quick the the"
expect "gsub: NODE0S"
expect "coroutine: 1 4 9"
expect "pcall: false caught this"
expect "file: 5 lines, sum 15"
expect "io.open missing: nil (/no/such/file: No such file or directory)"
expect "os.clock() > 0: true"
expect "done"

# Interactive: with no script, Lua sees a terminal on stdin (isatty -> TCGETS)
# and starts its REPL. Lines come from the console's line input, typed here.
type_line "run /system/commands/lua.nxf"
sleep 3
type_line "x = 6*7"
type_line "print(\"answer\", x)"
type_line "os.exit(0)"
if ! wait_for_exit 8 60; then
    echo "run-lua-test: FAIL -- the interactive lua session did not exit" >&2
    plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -20 >&2
    exit 1
fi
if plain_log | grep -qE "lx: \| .*answer	42"; then
    echo "run-lua-test: OK   interactive: print(\"answer\", x) -> answer	42"
else
    echo "run-lua-test: FAIL -- the REPL did not evaluate typed input" >&2
    fail=1
fi

# Rust's std. It starts three children of its own (hello, and itself twice
# as a filter) and kills a fourth, so five exit lines in all.
if [[ -f "${ROOT}/build/lx/stdtest.nxf" ]]; then
    type_line "run /system/commands/stdtest.nxf"
    if ! wait_for_exit 12 120; then
        echo "run-lua-test: FAIL -- the Rust std test did not finish" >&2
        plain_log | grep -E "lx:|run:|panic|fault|exception" | tail -30 >&2
        exit 1
    fi
    expect "rust: hello from Rust std on NodeOS"
    expect "collections: the=3 distinct=9"
    expect "time: wall clock after 2024: true"
    expect "fs: read back \"written by std::fs\", 19 bytes"
    expect "threads: mutex counter=40000"
    expect "channels: received=300 sum=314850"
    expect "condvar: woken after >=30ms: true"
    expect "condvar: wait_timeout timed out: true"
    expect "scope: barrier passed by 3"
    expect "sleep: 50ms took between 50 and 500ms: true"
    expect "command: status=0 captured hello: true"
    expect "pipes: stdout=\"ONE\\nTWO\\n\" stderr=\"echoed 2\\n\""
    expect "null: status=0"
    expect "kill: signal=Some(9)"
    expect "overflow: reported=true signal=Some(6)"
    expect "rust done"

    # Ctrl+C at the keyboard ends a program that is computing: the console
    # raises its interrupt, the shell sends SIGINT, the upcall finds the
    # program mid-loop, and the default action ends it.
    type_line "run /system/commands/stdtest.nxf spin"
    for _ in $(seq 1 80); do plain_log | grep -q "spin: spinning" && break; sleep 0.25; done
    sleep 0.5
    monitor "sendkey ctrl-c"
    for _ in $(seq 1 80); do plain_log | grep -q "command complete: run (status -2)\|stdtest.nxf.*killed by signal 2" && break; sleep 0.25; done
    if plain_log | grep -q "stdtest.nxf\] lx: killed by signal 2"; then
        echo "run-lua-test: OK   Ctrl+C ended a busy program with SIGINT"
    else
        echo "run-lua-test: FAIL -- Ctrl+C did not stop the busy program" >&2
        plain_log | grep -E "shell:|lx:" | tail -10 >&2
        fail=1
    fi
else
    echo "run-lua-test: SKIP Rust std test (no build/lx/stdtest.nxf; rustup target add x86_64-unknown-linux-musl)"
fi

if (( $(plain_log | grep -c "lx: exited with 0") < 3 )); then
    echo "run-lua-test: FAIL -- a program exited with a non-zero status" >&2
    plain_log | grep "lx: exited" >&2
    fail=1
fi
# The same output on the screen, not only in the log: a screenshot for a
# human to look at. `screendump` writes PPM; nothing here parses it.
monitor "screendump ${ROOT}/build/lua-test.ppm"

if plain_log | grep -q "kernel panic\|SELFTEST FAILED\|fatal exception"; then
    echo "run-lua-test: FAIL -- a panic or fatal exception appeared" >&2
    fail=1
fi

shutdown_guest

if (( fail != 0 )); then
    echo "run-lua-test: FAIL" >&2
    plain_log | grep -E "lx:" | tail -40 >&2
    exit 1
fi
echo "run-lua-test: PASS"
