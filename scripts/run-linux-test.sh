#!/usr/bin/env bash
# Boot NodeOS and run unmodified Linux binaries -- built on the host by
# scripts/build-linux-tests.sh, never relinked -- through `linux`, the loader
# that maps them and hands their `syscall` instructions to liblx
# (docs/HOI4.md, M1). liblx mirrors their stdout into the kernel log as
# `lx: | <line>`, which this script greps.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-linux-test
LOG="${ROOT}/build/linux-test.log"
PORT="${PORT:-45491}"
EXPECT_PREFIX="lx: | "
# Enough for bigmem to need memory above 4 GiB.
MEMORY="${MEMORY:-8G}"
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}"
boot_guest
wait_for_mount 20

wait_for_exit() {
    local count="$1" seconds="$2" waited=0
    while (( waited < seconds * 4 )); do
        (( $(plain_log | grep -c "lx: exited with") >= count )) && return 0
        sleep 0.25
        waited=$(( waited + 1 ))
    done
    return 1
}

run_glibc() {
    local program="$1" count="$2"
    type_line "run /system/commands/linux.nxf /home/linux/${program} one"
    if ! wait_for_exit "$count" 120; then
        echo "run-linux-test: FAIL -- ${program} did not finish" >&2
        plain_log | grep -E "lx:|run:|panic|fault|foreign" | tail -20 >&2
        exit 1
    fi
    expect "glibc: argc=2 argv[1]=one"
    expect "glibc: malloc 64 MiB: ok"
    expect "glibc: threads counter=40000 results=6"
    expect "glibc: slept >=20ms: 1, wall clock after 2024: 1"
    expect "glibc: file: written by glibc"
    expect "glibc: /proc/self/exe=/home/linux/${program}"
    expect "glibc: signal caught=10"
    expect "glibc: done"
}

run_glibc hello-static 1
run_glibc hello-static-pie 2
run_glibc hello-dynamic 3

# Dynamic linking at full size: libstdc++, libgcc_s's unwinder, threads.
type_line "run /system/commands/linux.nxf /home/linux/cpp"
wait_for_exit 4 120 || { echo "run-linux-test: FAIL -- cpp did not finish" >&2; exit 1; }
expect "c++: threads total=15000 squares=6"
expect "c++: caught: from the bottom"
expect "c++: string: tanks planes ships"
expect "c++: done"

# Debian's own programs, straight from the host's /usr/bin.
type_line "run /system/commands/linux.nxf /system/linux/usr/bin/sort /home/linux/words.txt"
wait_for_exit 5 120 || { echo "run-linux-test: FAIL -- sort did not finish" >&2; exit 1; }
expect "infantry"
expect "tanks"
expected_sum=$(sha256sum "${ROOT}/build/linux-tests/words.txt" | cut -d' ' -f1)
type_line "run /system/commands/linux.nxf /system/linux/usr/bin/sha256sum /home/linux/words.txt"
wait_for_exit 6 120 || { echo "run-linux-test: FAIL -- sha256sum did not finish" >&2; exit 1; }
expect "${expected_sum}  /home/linux/words.txt"
type_line "run /system/commands/linux.nxf /system/linux/usr/bin/ls -1 /home/linux"
wait_for_exit 7 120 || { echo "run-linux-test: FAIL -- ls did not finish" >&2; exit 1; }
expect "hello-dynamic"
expect "words.txt"
# No `linux` in front: the shell sees an ELF and hands it to the loader.
type_line "/system/linux/usr/bin/sort -r /home/linux/words.txt"
wait_for_exit 8 120 || { echo "run-linux-test: FAIL -- a directly typed Linux program did not run" >&2; exit 1; }
if plain_log | grep -q "shell: command complete: /system/linux/usr/bin/sort (status 0)"; then
    echo "run-linux-test: OK   the shell runs a Linux ELF by its path"
else
    echo "run-linux-test: FAIL -- the shell did not run the Linux ELF" >&2
    fail=1
fi
exits=8

# More memory than fits below 4 GiB, from four threads on four CPUs.
type_line "/home/linux/bigmem"
wait_for_exit 9 600 || { echo "run-linux-test: FAIL -- bigmem did not finish" >&2; exit 1; }
expect "bigmem: 5120 MiB touched by 4 threads, 0 bad pages"
# AVX registers survive preemption (xsave, not fxsave).
type_line "/home/linux/avx"
wait_for_exit 10 300 || { echo "run-linux-test: FAIL -- avx did not finish" >&2; exit 1; }
expect "avx: 8 threads, YMM state intact"
exits=10

if [[ -f "${ROOT}/build/linux-tests/hello-go" ]]; then
    type_line "run /system/commands/linux.nxf /home/linux/hello-go"
    if ! wait_for_exit 11 120; then
        echo "run-linux-test: FAIL -- hello-go did not finish" >&2
        plain_log | grep -E "lx:|run:|panic|fault|foreign" | tail -20 >&2
        exit 1
    fi
    expect "go: goroutines total=28000"
    expect "go: slept >=20ms: true"
    expect "go: file: written by go"
    expect "go: done"
    exits=11
else
    echo "run-linux-test: SKIP Go (no Go toolchain on the host)"
fi

if (( $(plain_log | grep -c "lx: exited with 0") < exits )); then
    echo "run-linux-test: FAIL -- a program exited with a non-zero status" >&2
    plain_log | grep "lx: exited\|lx: killed" >&2
    fail=1
fi
if plain_log | grep -q "lx: unimplemented Linux syscall"; then
    echo "run-linux-test: FAIL -- a program made a system call liblx does not answer" >&2
    plain_log | grep "lx: unimplemented" >&2
    fail=1
fi
if plain_log | grep -q "kernel panic\|fatal exception"; then
    echo "run-linux-test: FAIL -- a panic or fatal exception appeared" >&2
    fail=1
fi

shutdown_guest
if (( fail != 0 )); then
    echo "run-linux-test: FAIL" >&2
    exit 1
fi
echo "run-linux-test: PASS"
