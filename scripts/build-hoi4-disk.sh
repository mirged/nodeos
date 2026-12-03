#!/usr/bin/env bash
# Build a NodeOS disk image with Hearts of Iron IV on it (docs/HOI4.md, M7):
# the ordinary system disk, made large, plus
#
#   /system/linux        a Linux root: the game's libraries, Mesa (llvmpipe),
#                        glvnd, Wayland and xkbcommon, from this host
#   /games/hoi4          the game, from its Steam directory, without what it
#                        does not need here (below)
#   /games/hoi4/goldberg Goldberg's libsteam_api.so (scripts/build-goldberg.sh),
#                        reporting the base game and no DLC
#
#   scripts/build-hoi4-disk.sh [--game DIR] [--size MB] [--out IMAGE]
#
# Left out of the game directory: dlc/ (Goldberg reports none owned),
# Paradox's launcher and CEF browser (the game runs without them), the crash
# reporter, the original libsteam_api.so, and the DLC-unlocking files some
# installs carry (cream*, *Creamlinux*).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
game="$HOME/.local/share/Steam/steamapps/common/Hearts of Iron IV"
size=12288
image=$root/build/hoi4-disk.img
while (( $# )); do
    case $1 in
        --game) game=$2; shift ;;
        --size) size=$2; shift ;;
        --out) image=$2; shift ;;
        *) echo "build-hoi4-disk: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done
[[ -x $game/hoi4 ]] || { echo "build-hoi4-disk: no game at $game" >&2; exit 1; }
[[ -f $root/build/goldberg/libsteam_api.so ]] || "$root/scripts/build-goldberg.sh"

# The Linux root: what the game links, and what SDL, glvnd and Mesa load
# at run time (docs/hoi4-census.md lists them).
LD_LIBRARY_PATH="$root/build/goldberg:$game" LINUX_ROOT="$root/build/linux-root-hoi4" \
    "$root/scripts/build-linux-root.sh" --gl "$game/hoi4"
linux_root=$root/build/linux-root-hoi4
# The game's own libraries live with it; the root must not shadow them.
rm -f "$linux_root/usr/lib/x86_64-linux-gnu/libsteam_api.so" "$linux_root/usr/lib/x86_64-linux-gnu/libPDXSDK.so"

# The system disk, large, with everything `make` puts on it.
make -C "$root" DISK="$image" DISK_SIZE_MB="$size" "$image" >/dev/null
disk() { "$root/scripts/disk" "$@" >/dev/null; }
disk put "$image" "$root"/build/lx/*.nxf /system/commands/
disk mkdir "$image" /system/linux /games/hoi4/goldberg
disk put "$image" "$linux_root/lib64" "$linux_root/usr" /system/linux/

# The game, entry by entry, skipping what it does not need.
skip='^(dlc|browser|cef|crash_reporter|launcher-installer-linux.*|libsteam_api\.so|libcef\.so|cream.*|.*[Cc]reamlinux.*)$'
entries=()
while IFS= read -r name; do
    [[ $name =~ $skip ]] && continue
    entries+=("$game/$name")
done < <(ls -A "$game")
echo "build-hoi4-disk: copying ${#entries[@]} entries of the game (this takes a while)"
"$root/tools/target/release/nodefs" put "$image" "${entries[@]}" /games/hoi4/
disk put "$image" "$root/build/goldberg/libsteam_api.so" "$root/build/goldberg/steam_appid.txt" "$root/build/goldberg/steam_settings" /games/hoi4/goldberg/
"$root/tools/target/release/nodefs" fsck "$image"
echo "build-hoi4-disk: $image ready"
