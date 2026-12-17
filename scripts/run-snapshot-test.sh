#!/usr/bin/env bash
# NodeFS snapshots end to end: at the shell, write a file, snapshot the disk,
# change things, roll back. Then read the disk on the host: the file must hold
# what it held at the snapshot, what came later must be gone, the snapshot
# must still be listed, and fsck must find nothing wrong.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-snapshot-test
LOG="${ROOT}/build/snapshot-test.log"
PORT="${PORT:-45481}"
source "${ROOT}/scripts/lib/guest.sh"
NODEFS="${ROOT}/tools/target/release/nodefs"

require_files "${ISO}" "${DISK}" "${NODEFS}"
if [[ "$("${ROOT}/scripts/disk" format "${DISK}")" != nodefs ]]; then
    echo "${NAME}: ${DISK} is not NodeFS; snapshots need it" >&2
    exit 1
fi

# Leftovers from an earlier run would let the checks pass on their own.
"${ROOT}/scripts/disk" rm "${DISK}" /tmp/snap.txt /tmp/later.txt
"${NODEFS}" snapshot-rm "${DISK}" base 2>/dev/null

boot_guest
wait_for_mount 15

step() {
    type_line "$1"
    wait_for_log "$2" 15 || {
        echo "${NAME}: FAIL -- no '$2' after '$1'" >&2
        plain_log | grep -E "shell:|fs:" | tail -15 >&2
        exit 1
    }
}

type_line "write /tmp/snap.txt before"
sleep 2
step "snapshot base" "shell: snapshot base: done"
type_line "write /tmp/snap.txt after"
type_line "write /tmp/later.txt later"
sleep 2
step "rollback base" "shell: rollback base: done"
type_line "cat /tmp/snap.txt"
sleep 1

shutdown_guest
sleep 0.5

fail() { echo "${NAME}: FAIL -- $1" >&2; exit 1; }
CONTENTS="$("${ROOT}/scripts/disk" cat "${DISK}" /tmp/snap.txt 2>/dev/null)"
[[ "${CONTENTS}" == before* ]] || fail "/tmp/snap.txt holds '${CONTENTS}', not what it held at the snapshot"
echo "${NAME}: rollback restored /tmp/snap.txt"
if "${ROOT}/scripts/disk" exists "${DISK}" /tmp/later.txt; then
    fail "/tmp/later.txt, written after the snapshot, survived the rollback"
fi
echo "${NAME}: a file written after the snapshot is gone"
"${NODEFS}" snapshot "${DISK}" | grep -q "^base" || fail "the snapshot is not listed after the rollback"
"${NODEFS}" fsck "${DISK}" >/dev/null || { "${NODEFS}" fsck "${DISK}"; fail "fsck found problems"; }
echo "${NAME}: fsck is clean with the snapshot in place"
"${NODEFS}" snapshot-rm "${DISK}" base
"${NODEFS}" fsck "${DISK}" >/dev/null || fail "fsck found problems after deleting the snapshot"
echo "${NAME}: PASS"
