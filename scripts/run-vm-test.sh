#!/usr/bin/env bash
# Boot NodeOS under KVM, run `vm` at its shell, and check that a Linux kernel
# came up as a guest and ran its init: busybox reporting on the machine it
# finds itself in, then powering off (scripts/build-vm-initrd.sh, `vmtest` on
# the kernel command line). The monitor mirrors every line the guest prints
# on its serial port into the kernel log as `vm: | `.
#
# Needs /dev/kvm and nested virtualization (kvm_intel nested=1).
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-vm-test
LOG="${ROOT}/build/vm-test.log"
PORT="${PORT:-45491}"
MEMORY="${MEMORY:-2G}"
ACCEL="-accel kvm"
EXPECT_PREFIX="vm: | "
source "${ROOT}/scripts/lib/guest.sh"

if [[ ! -w /dev/kvm ]]; then
    echo "${NAME}: SKIP -- /dev/kvm is not available" >&2
    exit 0
fi
require_files "${ISO}" "${DISK}"
boot_guest
wait_for_mount 20

# A guest line containing `text` anywhere (kernel lines start with a
# timestamp).
expect_in() {
    # No -q: an early exit would SIGPIPE the first grep and trip pipefail.
    if plain_log | grep -F "${EXPECT_PREFIX}" | grep -F "$1" >/dev/null; then
        echo "${NAME}: OK   $1"
    else
        echo "${NAME}: FAIL -- no guest line contains: $1" >&2
        fail=1
    fi
}

type_line "vm -e vmtest"
if ! wait_for_log "command complete: vm" 120; then
    echo "${NAME}: FAIL -- the guest did not finish" >&2
    plain_log | grep -E "vm:|panic|fault" | tail -40 >&2
    exit 1
fi
expect_in "] Linux version"
expect_in "is running as a guest of NodeOS."
expect "vmtest: uname Linux x86_64"
expect "vmtest: cpus 1"
expect "vmtest: sum 42"
expect "Kernel:"
expect "CPU: NodeOS Virtual Core"
expect "vmtest: fastfetch ok"
expect "vmtest: slept"
if plain_log | grep -F "${EXPECT_PREFIX}" | grep -E "WARNING:|BUG:|Call Trace" >/dev/null; then
    echo "${NAME}: FAIL -- the guest kernel warned:" >&2
    plain_log | grep -F "${EXPECT_PREFIX}" | grep -E -A3 "WARNING:|BUG:" | head -20 >&2
    fail=1
fi

# Interactive: the NodeOS console's keys reach the guest's serial port,
# and busybox's shell answers.
wait_for_count() {
    local pattern="$1" count="$2" seconds="$3" waited=0
    while (( waited < seconds * 4 )); do
        (( $(plain_log | grep -c "${pattern}") >= count )) && return 0
        sleep 0.25
        waited=$(( waited + 1 ))
    done
    return 1
}
type_line "vm"
# The prompt has no newline, so it never reaches the log: wait for init's
# banner, then give the shell a moment.
if ! wait_for_count "is running as a guest of NodeOS" 2 90; then
    echo "${NAME}: FAIL -- the second guest did not reach its shell" >&2
    fail=1
fi
sleep 2
type_line "echo inter\$((40+2))"
if wait_for_log "${EXPECT_PREFIX}inter42" 30; then
    echo "${NAME}: OK   typed command ran in the guest"
else
    echo "${NAME}: FAIL -- the typed command did not run in the guest" >&2
    fail=1
fi
type_line "poweroff -f"
if wait_for_count "command complete: vm (status 0)" 2 30; then
    echo "${NAME}: OK   poweroff stopped the guest"
else
    echo "${NAME}: FAIL -- poweroff did not stop the guest" >&2
    fail=1
fi

if (( fail )); then
    plain_log | grep -E "vm:" | tail -60 >&2
    exit 1
fi
echo "${NAME}: PASS"
