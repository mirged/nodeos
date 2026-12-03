#!/usr/bin/env bash
# Boot NodeOS and draw with OpenGL: `eglgl`, built on the host against
# glvnd and Mesa, opens an EGL window on liblx's Wayland compositor and
# renders with llvmpipe from the Linux root at /system/linux (docs/HOI4.md,
# M5). The frames are checked by the client's own read-back and by a
# screenshot.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-gl-test
LOG="${ROOT}/build/gl-test.log"
PORT="${PORT:-45491}"
EXPECT_PREFIX="lx: | "
MEMORY="${MEMORY:-4G}"
source "${ROOT}/scripts/lib/guest.sh"

require_files "${ISO}" "${DISK}"
boot_guest
wait_for_mount 20

type_line "/home/linux/eglgl 300"
rm -f "${ROOT}/build/gl-test.ppm"
waited=0
until plain_log | grep -qE "lx: exited with|lx: killed|eglgl: .* fps"; do
    if (( waited++ > 4 * 600 )); then
        echo "${NAME}: FAIL -- eglgl did not finish" >&2
        plain_log | grep -E "lx:|panic|fault" | tail -30 >&2
        exit 1
    fi
    if [[ -z ${shot:-} ]] && plain_log | grep -q "eglgl: GL_VERSION"; then
        sleep 1
        monitor "screendump ${ROOT}/build/gl-test.ppm"
        shot=1
    fi
    sleep 0.25
done
sleep 2
expect "eglgl: EGL 1.5, Mesa Project"
expect "eglgl: GL_RENDERER llvmpipe"
expect "eglgl: GL_VERSION 4.5 (Compatibility Profile)"
expect "eglgl: middle pixel 255,0,0"
plain_log | grep -E "eglgl: .* fps" | sed "s/^.*eglgl/${NAME}: info eglgl/"
if plain_log | grep -q "lx: unimplemented Linux syscall"; then
    echo "${NAME}: note -- unimplemented syscalls:" >&2
    plain_log | grep "lx: unimplemented" | sort | uniq -c >&2
fi
if plain_log | grep -q "kernel panic\|fatal exception"; then
    echo "${NAME}: FAIL -- a panic or fatal exception appeared" >&2
    fail=1
fi
shutdown_guest
(( fail == 0 )) || { echo "${NAME}: FAIL" >&2; exit 1; }
echo "${NAME}: PASS (screen in build/gl-test.ppm)"
