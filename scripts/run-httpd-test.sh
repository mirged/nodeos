#!/usr/bin/env bash
# Listening sockets end to end: start `httpd` at the shell, then fetch from the
# host through a QEMU port forward. Checks an index, a rendered Markdown page,
# the raw text, a 404, a refused `..`, and that the server is still up after
# all of that.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-httpd-test
LOG="${ROOT}/build/httpd-test.log"
PORT="${PORT:-45491}"
HTTP_PORT="${HTTP_PORT:-45492}"
HOSTFWD="tcp:127.0.0.1:${HTTP_PORT}-:80"
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}" "${ROOT}/build/lx/linux.nxf"
"${ROOT}/scripts/disk" put "${DISK}" "${ROOT}/build/lx/linux.nxf" /system/commands/linux.nxf
# A Linux server too: the same sockets through liblx.
TCPSERVE="${ROOT}/build/linux-tests/tcpserve"
mkdir -p "$(dirname "${TCPSERVE}")"
gcc -O2 -static -o "${TCPSERVE}" "${ROOT}/user/lx/tests/linux/tcpserve.c" || exit 1
"${ROOT}/scripts/disk" mkdir "${DISK}" /home/linux
"${ROOT}/scripts/disk" put "${DISK}" "${TCPSERVE}" /home/linux/tcpserve
ECHO_PORT="${ECHO_PORT:-45493}"
HOSTFWD="${HOSTFWD},hostfwd=tcp:127.0.0.1:${ECHO_PORT}-:7000"
command -v curl >/dev/null || { echo "${NAME}: needs curl on the host" >&2; exit 1; }

boot_guest
wait_for_mount 15
type_line "httpd"
wait_for_log "httpd: serving" 15 || {
    echo "${NAME}: FAIL -- httpd did not start" >&2
    plain_log | grep -E "httpd|net:" | tail >&2
    exit 1
}
URL="http://127.0.0.1:${HTTP_PORT}"
fail() { echo "${NAME}: FAIL -- $1" >&2; plain_log | grep httpd | tail >&2; exit 1; }
fetch() { curl -s --max-time 10 -o "$2" -w '%{http_code}' "${URL}$1"; }
OUT="${ROOT}/build/httpd-test"
mkdir -p "${OUT}"

[[ "$(fetch / "${OUT}/index.html")" == 200 ]] || fail "GET / did not answer 200"
grep -q 'href="/FILESYSTEM.md"' "${OUT}/index.html" || grep -qi 'filesystem.md' "${OUT}/index.html" || fail "the index does not list FILESYSTEM.md"
echo "${NAME}: OK   the index lists the docs"

[[ "$(fetch /FILESYSTEM.md "${OUT}/fs.html")" == 200 ]] || fail "GET /FILESYSTEM.md did not answer 200"
grep -q "<h2>Snapshots</h2>" "${OUT}/fs.html" || fail "FILESYSTEM.md was not rendered (no <h2>Snapshots</h2>)"
grep -q "<table>" "${OUT}/fs.html" || fail "FILESYSTEM.md's tables were not rendered"
echo "${NAME}: OK   a Markdown page is rendered to HTML"

[[ "$(fetch '/FILESYSTEM.md?raw' "${OUT}/fs.md")" == 200 ]] || fail "GET ?raw did not answer 200"
cmp -s "${OUT}/fs.md" "${ROOT}/docs/FILESYSTEM.md" || fail "?raw is not the file byte for byte"
echo "${NAME}: OK   ?raw serves the file byte for byte ($(wc -c < "${OUT}/fs.md") bytes)"

[[ "$(fetch /no-such-page "${OUT}/404")" == 404 ]] || fail "a missing page did not answer 404"
[[ "$(curl -s --max-time 10 --path-as-is -o /dev/null -w '%{http_code}' "${URL}/../system/boot/init.nxf")" == 400 ]] \
    || fail "a path with .. was not refused"
echo "${NAME}: OK   404 for a missing page, 400 for .."

# Several at once: the backlog takes them, and each is answered.
PIDS=()
for i in 1 2 3 4 5 6; do fetch /NET.md "${OUT}/parallel-$i" >"${OUT}/code-$i" & PIDS+=($!); done
# Only the fetches: a bare `wait` would wait for QEMU too.
wait "${PIDS[@]}"
for i in 1 2 3 4 5 6; do [[ "$(cat "${OUT}/code-$i")" == 200 ]] || fail "parallel fetch $i got $(cat "${OUT}/code-$i")"; done
echo "${NAME}: OK   six requests at once all answered"

# httpd runs in the foreground; Ctrl+C ends it and gives the shell back.
monitor "sendkey ctrl-c"
sleep 1
type_line "run /system/commands/linux.nxf /home/linux/tcpserve 7000 2"
wait_for_log "tcpserve: listening on 7000" 20 || fail "the Linux server did not start listening"
for word in first second; do
    reply="$(printf '%s\n' "${word}" | timeout 10 python3 -c '
import socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=8)
s.sendall(sys.stdin.buffer.read())
data = b""
while True:
    chunk = s.recv(256)
    if not chunk: break
    data += chunk
print(data.decode().strip())' "${ECHO_PORT}")"
    [[ "${reply}" == "echo: ${word}" ]] || fail "the Linux server answered '${reply}' to '${word}'"
done
wait_for_log "tcpserve: done" 10 || fail "the Linux server did not finish"
echo "${NAME}: OK   a Linux server: bind, listen, poll, accept, echo"

shutdown_guest
echo "${NAME}: PASS"
