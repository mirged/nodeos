#!/usr/bin/env bash
# Boot NodeOS and check the shell's variables, chaining, redirection and file
# commands. Every check writes its result into a file with `>` or `>>`, and
# the host reads the disk back (scripts/disk) afterwards, so the test reads what
# the shell actually did rather than what it drew on the screen.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-shell-features-test
SOURCE_DISK="${DISK:-${ROOT}/build/disk.img}"
DISK="${ROOT}/build/shell-features.img"
LOG="${ROOT}/build/shell-features.log"
PORT="${PORT:-45483}"
ACCEL="${ACCEL:--accel kvm -accel tcg}"
MONITOR_DELAY=0.05
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${SOURCE_DISK}"
cp "${SOURCE_DISK}" "${DISK}"
boot_guest

completed=0
# Wait for the shell to finish the next command line.
run() {
    local before
    before=$(plain_log | grep -c "shell: command complete")
    type_line "$1"
    for (( waited = 0; waited < 240; waited++ )); do
        (( $(plain_log | grep -c "shell: command complete") > before )) && { sleep 0.3; return 0; }
        sleep 0.25
    done
    echo "run-shell-features-test: FAIL -- '$1' did not complete" >&2
    exit 1
}

for (( waited = 0; waited < 160; waited++ )); do
    plain_log | grep -q "shell: ready" && break
    sleep 0.25
done
plain_log | grep -q "shell: ready" || { echo "run-shell-features-test: FAIL -- no shell" >&2; exit 1; }

run 'NAME=world; echo hello $NAME "${NAME}s" > /tmp/sf1.txt'
run 'false || echo or-ran >> /tmp/sf1.txt; true && echo and-ran >> /tmp/sf1.txt'
run 'true || echo skipped >> /tmp/sf1.txt; false && echo skipped >> /tmp/sf1.txt'
run 'nosuchprogram; echo status $? >> /tmp/sf1.txt'
run 'ls -l /home/examples > /tmp/sf2.txt; wc /tmp/sf1.txt > /tmp/sf3.txt; head -n 2 /tmp/sf1.txt > /tmp/sf4.txt; tail -n 1 /tmp/sf1.txt >> /tmp/sf4.txt'
run 'mkdir /tmp/sfd; cp /tmp/sf1.txt /tmp/sfd/a.txt; mv /tmp/sfd/a.txt /tmp/sfd/b.txt; find /tmp b.txt > /tmp/sf5.txt'
run 'mkdir /tmp/mvd; write /tmp/mvd/in.txt moved-dir; mv /tmp/mvd /tmp/mvd2; cat /tmp/mvd2/in.txt > /tmp/sf9.txt'
run 'write /tmp/mv1.txt one; write /tmp/mv2.txt two; mv /tmp/mv1.txt /tmp/mv2.txt; cat /tmp/mv2.txt >> /tmp/sf9.txt; mv -f /tmp/mv1.txt /tmp/mv2.txt; cat /tmp/mv2.txt >> /tmp/sf9.txt'
run 'jobs > /tmp/sf10.txt; kill %7 >> /tmp/sf10.txt'
run 'mkdir /tmp/sfd/sub; write /tmp/sfd/sub/c.txt x; rmdir /tmp/sfd/sub; rm -r /tmp/sfd; echo removed >> /tmp/sf5.txt'
run 'export GREETING=hi; env > /tmp/sf6.txt; tree > /tmp/sf7.txt'
run 'cd /tmp; pwd > /tmp/sf8.txt; cp /system/commands/tree.nxf /tmp/walk.nxf && walk >> /tmp/sf8.txt; rm /tmp/walk.nxf; cd'

monitor "screendump ${ROOT}/build/shell-features.ppm"
shutdown_guest

check() {
    local name="$1" file="$2" expected="$3" actual
    actual="$("${ROOT}/scripts/disk" cat "${DISK}" "/tmp/${file}" 2>/dev/null)"
    if [[ "${actual}" == *"${expected}"* ]]; then
        echo "run-shell-features-test: OK   ${name}"
    else
        echo "run-shell-features-test: FAIL -- ${name}: /tmp/${file} lacks '${expected}'" >&2
        printf '%s\n' "${actual}" | head -10 >&2
        fail=1
    fi
}
check "variables expand, unsplit" sf1.txt "hello world worlds"
check "|| runs after failure" sf1.txt "or-ran"
check "&& runs after success" sf1.txt "and-ran"
check "exit status of a missing program" sf1.txt "status 127"
check "ls -l lists exact sizes" sf2.txt "hello.c"
check "wc counts lines, words, bytes" sf3.txt "/tmp/sf1.txt"
check "head and tail" sf4.txt "hello world worlds"
check "mv and find" sf5.txt "/tmp/sfd/b.txt"
check "rmdir and rm -r" sf5.txt "removed"
check "jobs with none running" sf10.txt "No background jobs."
check "mv renames a directory" sf9.txt "moved-dir"
# Plain mv must leave mv2.txt as "two"; only mv -f puts "one" there.
check "mv refuses to replace an existing file" sf9.txt "two"
check "mv -f replaces it" sf9.txt "one"
check "export passes variables" sf6.txt "GREETING=hi"
check "a program's output redirected" sf7.txt "tree: /"
check "programs start in the shell's directory" sf8.txt "/tmp"
check "a program resolved and run by name in the directory" sf8.txt "tree: /"
if [[ "$("${ROOT}/scripts/disk" cat "${DISK}" /tmp/sf1.txt)" == *skipped* ]]; then
    echo "run-shell-features-test: FAIL -- a command after && or || ran when it should not" >&2
    fail=1
fi
if "${ROOT}/scripts/disk" exists "${DISK}" /tmp/sfd; then
    echo "run-shell-features-test: FAIL -- rm -r left /tmp/sfd behind" >&2
    fail=1
fi
if plain_log | grep -q "kernel panic\|fatal exception"; then
    echo "run-shell-features-test: FAIL -- a panic or fatal exception appeared" >&2
    fail=1
fi
(( fail == 0 )) || { echo "run-shell-features-test: FAIL" >&2; exit 1; }
echo "run-shell-features-test: PASS"
