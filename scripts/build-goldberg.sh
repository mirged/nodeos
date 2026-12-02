#!/usr/bin/env bash
# Build the Goldberg Steam emulator's libsteam_api.so from source, for running
# a Steam game you own without the Steam client (docs/HOI4.md). Output:
#
#   build/goldberg/libsteam_api.so
#   build/goldberg/steam_settings/   app id, and no DLC reported as owned
#
#   scripts/build-goldberg.sh [app-id]      (default 394360, Hearts of Iron IV)
#
# The source is the maintained fork, pinned by commit; the clone is cached in
# build/cache/goldberg. Two departures from its own build:
#
#  - The experimental in-game overlay is not built (it needs xcb-xinput
#    headers, and nothing here uses it); only the regular libsteam_api.
#  - PortAudio (voice chat) loads ALSA at run time (PA_ALSA_DYNAMIC=ON)
#    instead of expecting libasound to be linked: upstream's link leaves
#    ninety-odd snd_* symbols unresolved, and a game should not need ALSA
#    just to load.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
app_id=${1:-394360}
cache=$root/build/cache/goldberg
src=$cache/src
out=$root/build/goldberg
commit=bd4d990ec5e569372c6f58a80638689537f0dafc

if [[ ! -d $src/.git ]]; then
    mkdir -p "$cache"
    git clone -q https://github.com/Detanup01/gbe_fork "$src"
fi
git -C "$src" fetch -q --depth 1 origin "$commit" 2>/dev/null || true
git -C "$src" checkout -q "$commit"
git -C "$src" submodule update --init --depth 1 \
    third-party/common/linux third-party/deps/common third-party/deps/linux third-party/build/linux

cd "$src"
sed -i 's/"PA_ALSA_DYNAMIC=OFF",/"PA_ALSA_DYNAMIC=ON",/' premake5-deps.lua
premake=./third-party/common/linux/premake/premake5
chmod +x "$premake"
jobs=$(( $(nproc) * 3 / 4 )); (( jobs < 2 )) && jobs=2
export CMAKE_GENERATOR="Unix Makefiles"
"$premake" --file=premake5-deps.lua --64-build --j=$jobs --os=linux gmake2 \
    --ext-curl --ext-mbedtls --ext-opus --ext-portaudio --ext-protobuf --ext-sdl --ext-ssq --ext-zlib \
    --build-curl --build-mbedtls --build-opus --build-portaudio --build-protobuf --build-sdl --build-ssq --build-zlib \
    > "$cache/deps.log" 2>&1 || { tail -20 "$cache/deps.log" >&2; exit 1; }
"$premake" --genproto --os=linux gmake2 > "$cache/gen.log" 2>&1
lib=build/linux/gmake/release/regular/x64/libsteam_api.so
rm -f "$lib"
make -C build/project/gmake/linux -j$jobs config=release_x64 api_regular > "$cache/build.log" 2>&1 \
    || { tail -20 "$cache/build.log" >&2; exit 1; }

if nm -D --undefined-only "$lib" | grep -q ' snd_'; then
    echo "build-goldberg: libsteam_api.so still needs ALSA symbols" >&2
    exit 1
fi

mkdir -p "$out/steam_settings"
cp "$lib" "$out/libsteam_api.so"
echo "$app_id" > "$out/steam_appid.txt"
echo "$app_id" > "$out/steam_settings/steam_appid.txt"
cat > "$out/steam_settings/configs.app.ini" <<'INI'
[app::dlcs]
# The base game only: no DLC is reported as owned.
unlock_all=0
INI
echo "build-goldberg: $out/libsteam_api.so (app $app_id, no DLC)"
