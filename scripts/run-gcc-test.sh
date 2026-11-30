#!/usr/bin/env bash
# Boot NodeOS and use GCC on it: compile a C program from the disk, run it,
# then compile two files separately and link them.
#
# Everything happens inside the guest: the driver (/system/commands/gcc.nxf) starts cc1,
# as and collect2 with posix_spawn, collect2 starts collect-ld, and that runs
# ld and then nxfpack, so the program GCC writes is an NXF the shell can run.
# The programs print through liblx, which mirrors stdout into the serial log
# as `lx: | ...`; that is what this script checks.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-gcc-test
LOG="${ROOT}/build/gcc-test.log"
PORT="${PORT:-45491}"
MEMORY="${MEMORY:-1G}"
EXPECT_PREFIX="lx: | "
# cc1 is a large program; under TCG each step takes a while.
STEP_SECONDS="${STEP_SECONDS:-900}"
if [[ -z "${ACCEL:-}" && -w /dev/kvm ]]; then
    ACCEL="-accel kvm"
fi
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}"
boot_guest
wait_for_mount 20

# The shell logs `shell: completed <path>` when a foreground program ends.
completions() { plain_log | grep -c "shell: completed $1\$"; }
run_and_wait() { # command, path the shell will report, what it is
    local before
    before=$(completions "$2")
    type_line "$1"
    local waited=0
    while (( waited < STEP_SECONDS * 4 )); do
        (( $(completions "$2") > before )) && return 0
        sleep 0.25
        waited=$(( waited + 1 ))
    done
    echo "${NAME}: FAIL -- $3 did not finish: $1" >&2
    plain_log | grep -E "lx:|panic|fault|exception|terminated" | tail -30 >&2
    exit 1
}

# Build in /tmp, from the examples in /home/examples (docs/LAYOUT.md).
type_line "cd /tmp"
started=$(date +%s)
run_and_wait "gcc -O2 -o sieve /home/examples/sieve.c -lm" /system/commands/gcc.nxf "gcc (sieve.c)"
echo "${NAME}: compiled sieve.c in $(( $(date +%s) - started ))s"
run_and_wait "run sieve 1000" /tmp/sieve "the compiled program"
expect "gcc-test: 168 primes up to 1000, the last is 997"
expect "gcc-test: fib(25) = 75025"
expect "gcc-test: sorted: near mid far"
expect "gcc-test: sqrt(2) = 1.414214, sin(1) = 0.8415"
expect "gcc-test: reversed: soedon"

run_and_wait "gcc -c /home/examples/main.c" /system/commands/gcc.nxf "gcc -c main.c"
run_and_wait "gcc -c /home/examples/util.c" /system/commands/gcc.nxf "gcc -c util.c"
run_and_wait "gcc -o two-objects main.o util.o" /system/commands/gcc.nxf "the link"
run_and_wait "run two-objects" /tmp/two-objects "the linked program"
expect "gcc-test: linked from two objects, triangle(100) = 5050"
if plain_log | grep -q "process [0-9]* (/tmp/two-objects) terminated with code 3"; then
    echo "${NAME}: OK   exit status 3"
else
    echo "${NAME}: FAIL -- /tmp/two-objects did not exit with 3" >&2
    fail=1
fi

shutdown_guest
# On the host: what GCC wrote is an NXF image, and the objects are ELF.
check_magic() { # disk path, expected magic, what
    local got
    got=$("${ROOT}/scripts/disk" cat "${DISK}" "$1" 2>/dev/null | head -c 4 | od -An -c | tr -d ' ')
    if [[ "${got}" == "$2" ]]; then
        echo "${NAME}: OK   $1 is $3"
    else
        echo "${NAME}: FAIL -- $1 is not $3 (starts with '${got}')" >&2
        fail=1
    fi
}
check_magic /tmp/sieve 'NXF\0' "an NXF image"
check_magic /tmp/main.o '177ELF' "an ELF object"
# A long name, written by NodeOS's filesystem and read back on the host.
check_magic /tmp/two-objects 'NXF\0' "an NXF image with a long name"
exit "${fail}"
