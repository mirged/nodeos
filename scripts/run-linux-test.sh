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
type_line "LX_SUMMARY=1 run /system/commands/linux.nxf /system/linux/usr/bin/sha256sum /home/linux/words.txt"
wait_for_exit 6 120 || { echo "run-linux-test: FAIL -- sha256sum did not finish" >&2; exit 1; }
expect "${expected_sum}  /home/linux/words.txt"
# LX_SUMMARY: the strace -c table at exit names the syscalls it counted.
for row in "% time" " openat" " read" " exit_group"; do
    if plain_log | grep -qF "lx: summary: " && plain_log | grep "lx: summary: " | grep -qF -- "${row}"; then
        echo "run-linux-test: OK   LX_SUMMARY row:${row}"
    else
        echo "run-linux-test: FAIL -- LX_SUMMARY table lacks${row}" >&2
        fail=1
    fi
done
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
expect "bigmem: MADV_DONTNEED left 0 stale bytes, rewrite ok"
# AVX registers survive preemption (xsave, not fxsave).
type_line "/home/linux/avx"
wait_for_exit 10 300 || { echo "run-linux-test: FAIL -- avx did not finish" >&2; exit 1; }
expect "avx: 8 threads, YMM state intact"
# A Wayland client (libwayland-client, wl_shm in a memfd, xdg_toplevel)
# drawing full-screen through liblx's in-process compositor. The screenshot
# is for a human; the frame counts are the check.
type_line "/home/linux/wlshm 600"
sleep 4
monitor "screendump ${ROOT}/build/linux-test-wayland.ppm"
wait_for_exit 11 300 || { echo "run-linux-test: FAIL -- wlshm did not finish" >&2; exit 1; }
expect "wlshm: 600 frames at"
if plain_log | grep -q "lx: wl: client gone after 600 frames"; then
    echo "run-linux-test: OK   the compositor put 600 frames on the screen"
else
    echo "run-linux-test: FAIL -- the compositor did not show every frame" >&2
    plain_log | grep "lx: wl:" >&2
    fail=1
fi
# Input: QEMU's keyboard and PS/2 mouse, through the display broker, become
# wl_keyboard and wl_pointer events; the client's cursor is drawn over its
# frames (the second screenshot shows it).
type_line "/home/linux/wlshm 100000 input"
waited=0
until plain_log | grep -q "wlshm: pointer enter"; do
    (( waited++ < 240 )) || { echo "run-linux-test: FAIL -- wlshm never got the pointer" >&2; plain_log | grep -E "wlshm|lx: wl" >&2; exit 1; }
    sleep 0.25
done
monitor "sendkey a"
monitor "mouse_move 40 30"
monitor "mouse_button 1"
monitor "mouse_button 0"
sleep 1
monitor "screendump ${ROOT}/build/linux-test-cursor.ppm"
monitor "sendkey esc"
wait_for_exit 12 120 || { echo "run-linux-test: FAIL -- wlshm did not stop on Escape" >&2; plain_log | grep -E "wlshm|lx: wl" >&2; exit 1; }
expect "wlshm: keyboard enter"
expect "wlshm: key 30 pressed"
expect "wlshm: key 30 released"
expect "wlshm: button 0x110 pressed at"
expect "wlshm: button 0x110 released at"
expect "wlshm: key 1 released"
# wlshm's cursor is a 16x16 arrow with its hotspot at the tip: black down its
# left edge, white inside. The gradient under it is never either.
read -r x y < <(plain_log | sed -n 's/.*wlshm: button 0x110 pressed at \([0-9]*\),\([0-9]*\).*/\1 \2/p' | head -1)
if python3 - "${ROOT}/build/linux-test-cursor.ppm" "${x:-0}" "${y:-0}" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
fields = data.split(maxsplit=4)
width, body = int(fields[1]), fields[4]
x, y = int(sys.argv[2]), int(sys.argv[3])
def at(px, py):
    i = (py * width + px) * 3
    return tuple(body[i:i + 3])
sys.exit(0 if at(x, y + 8) == (0, 0, 0) and at(x + 3, y + 10) == (255, 255, 255) else 1)
PY
then
    echo "run-linux-test: OK   the client's cursor is on the screen at ${x},${y}"
else
    echo "run-linux-test: FAIL -- no cursor at ${x},${y} in build/linux-test-cursor.ppm" >&2
    fail=1
fi
exits=12

if [[ -f "${ROOT}/build/linux-tests/hello-go" ]]; then
    type_line "run /system/commands/linux.nxf /home/linux/hello-go"
    if ! wait_for_exit 13 120; then
        echo "run-linux-test: FAIL -- hello-go did not finish" >&2
        plain_log | grep -E "lx:|run:|panic|fault|foreign" | tail -20 >&2
        exit 1
    fi
    expect "go: goroutines total=28000"
    expect "go: slept >=20ms: true"
    expect "go: file: written by go"
    expect "go: done"
    exits=13
else
    echo "run-linux-test: SKIP Go (no Go toolchain on the host)"
fi

# Debian's bash: fork (a copy of the process, docs/MUSL.md phase 4), pipes
# between processes, and wait. Each forked child exits on its own, so this
# waits for the script's last line rather than counting exits.
type_line "run /system/commands/linux.nxf /system/linux/usr/bin/bash /home/linux/fork.sh"
wait_for_log "fork-test: done" 120 || { echo "run-linux-test: FAIL -- bash did not finish fork.sh" >&2; plain_log | grep -E "lx:|panic" | tail -20 >&2; exit 1; }
expect "fork-test: subst=inner"
expect "fork-test: pipe=a,b,"
expect "fork-test: subshell status=3"
expect "fork-test: wait status=0"
# `ls` into a pipe writes one name per line: it knows the pipe is not a
# terminal (CONSOLE_STREAMS).
expect "fork-test: lines=$(ls -1 "${ROOT}/build/linux-tests" | wc -l)"
expect "fork-test: function=ABAB"
exits=$(( exits + 1 ))

# Unix sockets and ptys between processes, what tmux needs: a socketpair
# across fork, a named socket passing a pipe in SCM_RIGHTS, openpty's line
# discipline and hangup, and bash exec'd on a forkpty.
type_line "run /system/commands/linux.nxf /home/linux/ipc"
wait_for_log "ipc-test: done" 60 || { echo "run-linux-test: FAIL -- ipc did not finish" >&2; plain_log | grep -E "lx:|panic" | tail -20 >&2; exit 1; }
expect "ipc-test: pair=pingpong eof=0"
expect "ipc-test: socket file=1"
expect "ipc-test: named=ack passed=through-passed-pipe unlinked=1"
expect "ipc-test: pty size=1 echo=1 line=1 hangup=1"
expect "ipc-test: forkpty got=1 status=0"
exits=$(( exits + 1 ))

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
