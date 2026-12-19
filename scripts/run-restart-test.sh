#!/usr/bin/env bash
# Restartable services: kill the filesystem and network services from the
# shell and see the kernel's supervisor start them again on the same
# channels. The shell's own connections must keep working (a file written
# after the restart reaches the disk, a network program resolves a name),
# and a service that keeps dying must be left stopped after five tries.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-restart-test
LOG="${ROOT}/build/restart-test.log"
PORT="${PORT:-45495}"
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}"
"${ROOT}/scripts/disk" rm "${DISK}" /tmp/restart.txt

fail() {
    echo "${NAME}: FAIL -- $1" >&2
    plain_log | grep -E "supervisor|shell:|fs:|net:|panic|fatal" | tail -20 >&2
    shutdown_guest
    exit 1
}

# The newest pid the kernel gave a service: "launched "fs" as pid N", or
# "supervisor: "fs" restarted as pid N".
service_pid() {
    plain_log | grep -aoE "(launched \"$1\" as pid|supervisor: \"$1\" restarted as pid) [0-9]+" | tail -1 | grep -oE '[0-9]+$'
}

boot_guest
wait_for_mount 15
wait_for_log "net: DHCP" 15 || fail "the network did not come up"

# The filesystem service.
FS_PID="$(service_pid fs)"
[[ -n "${FS_PID}" ]] || fail "no pid for fs in the boot log"
type_line "kill ${FS_PID}"
wait_for_log "supervisor: \"fs\" restarted as pid" 10 || fail "fs was not restarted"
sleep 2
type_line "write /tmp/restart.txt survived"
sleep 1
type_line "cat /tmp/restart.txt"
wait_for_log "shell: command complete: cat (status 0)" 10 || fail "the shell could not use the filesystem after the restart"
echo "${NAME}: OK   fs restarted; the shell's connection still works"

# The network service.
NET_PID="$(service_pid net)"
type_line "kill ${NET_PID}"
wait_for_log "supervisor: \"net\" restarted as pid" 10 || fail "net was not restarted"
sleep 4
type_line "run /system/commands/netprobe.nxf"
wait_for_log "netprobe: example.com is" 30 || fail "netprobe could not resolve a name after the restart"
echo "${NAME}: OK   net restarted; a new program reaches it"

# A service that keeps dying is given up on.
for attempt in 1 2 3 4 5; do
    pid="$(service_pid audio)"
    type_line "kill ${pid}"
    for _ in $(seq 1 40); do
        [[ "$(service_pid audio)" != "${pid}" ]] && break
        sleep 0.25
    done
done
pid="$(service_pid audio)"
type_line "kill ${pid}"
wait_for_log "supervisor: \"audio\" exited 5 times in a minute; leaving it stopped" 10 || fail "the supervisor did not give up on audio"
echo "${NAME}: OK   a service killed six times in a minute is left stopped"

type_line "ls /system"
sleep 1
grep -aqE "panic|fatal exception in kernel" "${LOG}" && fail "the kernel reported a fault"
shutdown_guest
sleep 0.5
[[ "$("${ROOT}/scripts/disk" cat "${DISK}" /tmp/restart.txt 2>/dev/null)" == survived* ]] || fail "the file written after the restart is not on the disk"
echo "${NAME}: OK   the file written through the new fs instance is on the disk"
echo "${NAME}: PASS"
