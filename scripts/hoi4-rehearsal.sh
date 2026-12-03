#!/usr/bin/env bash
# Milestone 0 of docs/HOI4.md: run Hearts of Iron IV on the *host*, headless,
# configured the way NodeOS will run it -- software OpenGL (Mesa llvmpipe),
# SDL's Wayland backend on a minimal compositor (tools/wl-headless), SDL's
# disk audio driver, Goldberg's libsteam_api (scripts/build-goldberg.sh) --
# and report whether it reaches the main menu, how long it took, and what it
# used.
#
#   scripts/hoi4-rehearsal.sh [options]
#     --game DIR     the installed game (default: Steam's library folder)
#     --x11          Xvfb instead of Wayland
#     --cpus LIST    pin to these CPUs (taskset syntax, e.g. 0-3)
#     --offline      no network
#     --no-whoami    make `whoami` fail (the game runs `sh -c whoami`)
#     --census       count syscalls with strace -f -c
#     --seconds N    give up after N seconds (default 300)
#     --settings F   start with F as the game's settings.txt
#
# REHEARSAL_ENV adds NAME=value words to the game's environment (for example
# GALLIUM_HUD=stdout,fps, to compare frame rates with NodeOS).
#
# Nothing of yours is touched. The game finds its data folder through the
# password database, not $HOME, so the run happens in private user and mount
# namespaces in which a scratch directory is mounted over ~/.local/share (the
# game's own directory is mounted back in). Output: build/hoi4-rehearsal/.
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
game="$HOME/.local/share/Steam/steamapps/common/Hearts of Iron IV"
mode=wayland cpus="" offline="" no_whoami="" census="" seconds=300 settings=""
while (( $# )); do
    case $1 in
        --game) game=$2; shift ;;
        --x11) mode=x11 ;;
        --cpus) cpus=$2; shift ;;
        --offline) offline=1 ;;
        --no-whoami) no_whoami=1 ;;
        --census) census=1 ;;
        --seconds) seconds=$2; shift ;;
        --settings) settings=$2; shift ;;
        *) echo "hoi4-rehearsal: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

out=$root/build/hoi4-rehearsal
gbe=$root/build/goldberg
wl=$root/build/wl-headless/wl-headless
[[ -x $game/hoi4 ]] || { echo "hoi4-rehearsal: no game at $game" >&2; exit 1; }
[[ -f $gbe/libsteam_api.so ]] || { echo "hoi4-rehearsal: run scripts/build-goldberg.sh first" >&2; exit 1; }
[[ $mode = x11 || -x $wl ]] || make -C "$root/tools/wl-headless" >/dev/null || exit 1

rm -rf "$out"
mkdir -p "$out"/{home,share,shots,run,real-share}
chmod 700 "$out/run"
if [[ -n $settings ]]; then
    mkdir -p "$out/share/Paradox Interactive/Hearts of Iron IV"
    cp "$settings" "$out/share/Paradox Interactive/Hearts of Iron IV/settings.txt"
fi

if [[ $mode = wayland ]]; then
    XDG_RUNTIME_DIR=$out/run "$wl" -o "$out/shots" -i 15000 > "$out/compositor.log" 2>&1 &
else
    Xvfb :99 -screen 0 1920x1080x24 -nolisten tcp > "$out/compositor.log" 2>&1 &
fi
server=$!
# The game this script started: the hoi4 whose HOME is the rehearsal's.
# Never any other -- the user may be playing the real one on this machine.
ours() {
    local p
    for p in $(pgrep -x hoi4); do
        tr '\0' '\n' < "/proc/$p/environ" 2>/dev/null | grep -qx "HOME=$out/home" && echo "$p"
    done
}
trap 'kill $(ours) 2>/dev/null; kill $server 2>/dev/null' EXIT
sleep 1

cmd=(./hoi4 -gdpr-compliant)
[[ -n $cpus ]] && cmd=(taskset -c "$cpus" "${cmd[@]}")
[[ -n $census ]] && cmd=(strace -f -c -o "$out/census.txt" "${cmd[@]}")
ns=(--user --map-root-user --mount)
[[ -n $offline ]] && ns+=(--net)

env_vars=(
    HOME="$out/home" XDG_DATA_HOME="$out/home/.local/share" XDG_CONFIG_HOME="$out/home/.config"
    LD_LIBRARY_PATH="$gbe:$game" LIBGL_ALWAYS_SOFTWARE=1
    SDL_AUDIODRIVER=disk SDL_DISKAUDIOFILE="$out/audio.raw" SteamAppId=394360 SteamGameId=394360
)
# shellcheck disable=SC2206 # words, on purpose
env_vars+=(${REHEARSAL_ENV:-})
if [[ $mode = wayland ]]; then
    env_vars+=(XDG_RUNTIME_DIR="$out/run" WAYLAND_DISPLAY=wayland-headless SDL_VIDEODRIVER=wayland)
else
    env_vars+=(DISPLAY=:99)
fi

share="$HOME/.local/share"
start=$(date +%s)
(
    cd "$game" || exit 1
    # Root in an outer namespace to mount; a nested one maps back to our own
    # uid so the game still sees the real user.
    env -i PATH="$PATH" "${env_vars[@]}" unshare "${ns[@]}" bash -c '
        set -e
        share=$1 scratch=$2 game=$3 no_whoami=$4 real=$5; shift 5
        # Keep a way to the real folder (visible only in this namespace),
        # cover it with the scratch one, and put the game directory back.
        mount --bind "$share" "$real"
        mount --bind "$scratch" "$share"
        case $game in
            "$share"/*) mkdir -p "$game"; mount --bind "$real/${game#"$share"/}" "$game" ;;
        esac
        [ -n "$no_whoami" ] && mount --bind /dev/null /usr/bin/whoami
        exec unshare --user --map-user='"$(id -u)"' --map-group='"$(id -g)"' "$@"' \
        rehearsal "$share" "$out/share" "$game" "$no_whoami" "$out/real-share" "${cmd[@]}"
) > "$out/stdout.txt" 2>&1 &
runner=$!

log="$out/share/Paradox Interactive/Hearts of Iron IV/logs/game.log"
result=timeout
while (( $(date +%s) - start < seconds )); do
    sleep 1
    if grep -q "to  1936.1.1.12" "$log" 2>/dev/null; then
        result="main menu after $(( $(date +%s) - start ))s"
        break
    fi
    kill -0 $runner 2>/dev/null || { result="exited after $(( $(date +%s) - start ))s"; break; }
done
pid=$(ours | tail -1) && [[ -n $pid ]] && grep -E "VmHWM|Threads" /proc/$pid/status | tr -s '\t ' ' ' > "$out/usage.txt"
[[ $mode = wayland ]] && sleep 16 # one more screenshot interval, of the menu
[[ $mode = wayland ]] && kill -USR1 $server
[[ $mode = x11 ]] && xwd -root -display :99 -silent > "$out/shots/menu.xwd"
sleep 1
echo "hoi4-rehearsal: $mode${cpus:+, cpus $cpus}${offline:+, offline}${no_whoami:+, no whoami}: $result"
[[ -f $out/usage.txt ]] && echo "hoi4-rehearsal: $(cat "$out/usage.txt")"
[[ $result == main* ]]
