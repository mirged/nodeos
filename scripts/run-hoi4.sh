#!/usr/bin/env bash
# Boot NodeOS from the Hearts of Iron IV disk (scripts/build-hoi4-disk.sh)
# at 1280x800 and start the game from the shell, as a user would
# (docs/HOI4.md, M7). Screenshots go to build/hoi4/shot-<seconds>.ppm every
# SHOT_EVERY seconds; the run ends when the game exits or SECONDS_MAX pass.
#
#   scripts/run-hoi4.sh
#
# With a desktop session it opens a QEMU window to play in and runs until the
# window is closed; HEADLESS=1 runs without one, for SECONDS_MAX.
#
# Environment: DISK (default build/hoi4-disk.img), MEMORY (8G), SMP (CPUs,
# 8), SECONDS_MAX (900 headless), SHOT_EVERY (30), PORT, HOI4_ARGS for extra
# game options and
# HOI4_ENV for extra NAME=value exports (LX_TRACE=1 traces every syscall),
# HOI4_CMD to run something else in the game's place.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME=run-hoi4
OUT="${ROOT}/build/hoi4"
LOG="${OUT}/serial.log"
PORT="${PORT:-45531}"
DISK="${DISK:-${ROOT}/build/hoi4-disk.img}"
MEMORY="${MEMORY:-8G}"
# llvmpipe draws every frame on the CPUs: the game speeds up with each one.
SMP="${SMP:-8}"
if [[ -z "${HEADLESS:-}" && -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]]; then
    QEMU_DISPLAY="${QEMU_DISPLAY:-gtk,zoom-to-fit=off}"
    SECONDS_MAX="${SECONDS_MAX:-31536000}"
fi
SECONDS_MAX="${SECONDS_MAX:-900}"
SHOT_EVERY="${SHOT_EVERY:-30}"
EXPECT_PREFIX="lx: | "
source "${ROOT}/scripts/lib/guest.sh"

if [[ -z "${ACCEL}" && -w /dev/kvm ]]; then
    ACCEL="-accel kvm"
fi
require_files "${ROOT}/build/nodeos.iso" "${DISK}"
mkdir -p "${OUT}"
rm -f "${OUT}"/shot-*.ppm

# The disk carries the Linux programs (`linux` and its liblx) from when it
# was built: bring them up to date.
make -C "${ROOT}" lx-apps >/dev/null || exit 1
"${ROOT}/scripts/disk" put "${DISK}" "${ROOT}"/build/lx/*.nxf /system/commands/ >/dev/null || exit 1

# The ISO's files, booting its second entry (NodeOS at 1280x800) by default.
rm -rf "${OUT}/iso"
cp -r "${ROOT}/build/iso" "${OUT}/iso"
sed -i 's/^set default=0/set default=1/; s/^set timeout=5/set timeout=1/' "${OUT}/iso/boot/grub/grub.cfg"
grub-mkrescue -o "${OUT}/nodeos-hoi4.iso" "${OUT}/iso" >/dev/null 2>&1 || { echo "${NAME}: grub-mkrescue failed" >&2; exit 1; }
ISO="${OUT}/nodeos-hoi4.iso"

boot_guest
wait_for_mount 60

type_line "export HOME=/home"
type_line "export LD_LIBRARY_PATH=/games/hoi4/goldberg:/games/hoi4"
type_line "export SteamAppId=394360"
type_line "export SteamGameId=394360"
type_line "export SDL_VIDEODRIVER=wayland"
type_line "export SDL_AUDIODRIVER=dummy"
type_line "export LIBGL_ALWAYS_SOFTWARE=1"
for assignment in ${HOI4_ENV:-}; do
    type_line "export ${assignment}"
done
type_line "cd /games/hoi4"
start=$(date +%s)
type_line "${HOI4_CMD:-/games/hoi4/hoi4 -gdpr-compliant ${HOI4_ARGS:-}}"

next_shot=${SHOT_EVERY}
result=timeout
while (( $(date +%s) - start < SECONDS_MAX )); do
    sleep 1
    # The window was closed.
    if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
        result=closed
        break
    fi
    elapsed=$(( $(date +%s) - start ))
    if (( elapsed >= next_shot )); then
        monitor "screendump ${OUT}/shot-$(printf %04d "${elapsed}").ppm"
        echo "${NAME}: ${elapsed}s: $(plain_log | grep -c 'lx: ') liblx lines, last: $(plain_log | grep 'lx: ' | tail -1 | cut -c1-120)"
        next_shot=$(( next_shot + SHOT_EVERY ))
    fi
    if plain_log | grep -qE "lx: exited with|lx: killed|kernel panic|KERNEL PANIC"; then
        result=ended
        break
    fi
done
monitor "screendump ${OUT}/shot-final.ppm"
echo "${NAME}: ${result} after $(( $(date +%s) - start ))s"
plain_log | grep -E "lx: (fault|killed|exited|unimplemented|wl:)|PANIC" | sort | uniq -c | sort -rn | head -40
shutdown_guest
