#!/bin/sh
# Build mlcde, the Lua-scriptable desktop, as NodeOS's window manager, and
# pack it as build/lx/mlcde.nxf with the fonts it draws with in
# build/fonts, which `make` puts in /system/packages/mlcde/fonts
# (docs/MLCDE.md).
#
#   scripts/build-mlcde.sh [nxfpack]
#
# mlcde is an X11 window manager written in Rust. Its `nodeos` feature puts
# the NodeOS display broker where the X server was (mlcde's nodeos/x11rb
# answers the X requests it makes), so the program is the same one that
# runs on Linux. It is built with scripts/lx-cargo, like any Rust program
# that uses the standard library; its Lua 5.4 is compiled with scripts/lx-cc.
#
# The source is github.com/mirged/mlcde at $MLCDE_REV, cloned once into
# build/cache. MLCDE_SRC=/path/to/mlcde builds a local checkout instead.
#
# Needs the sysroot (scripts/build-musl.sh), build/lx/liblx.a (`make lx`) and
# `rustup target add x86_64-unknown-linux-musl`.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
nxfpack=${1:-$root/tools/target/release/nxfpack}
case $nxfpack in
    /*) ;;
    *) nxfpack=$(pwd)/$nxfpack ;;
esac
out=$root/build/lx
cache=$root/build/cache
rev=${MLCDE_REV:-nodeos}

[ -f "$root/build/sysroot/lib/libc.a" ] || {
    echo "build-mlcde: no sysroot at build/sysroot; run scripts/build-musl.sh" >&2
    exit 1
}
[ -f "$out/liblx.a" ] || { echo "build-mlcde: no liblx; run 'make lx'" >&2; exit 1; }

if [ -n "${MLCDE_SRC:-}" ]; then
    src=$(cd "$MLCDE_SRC" && pwd)
else
    src=$cache/mlcde
    if [ ! -d "$src/.git" ]; then
        git clone -q https://github.com/mirged/mlcde "$src"
    fi
    git -C "$src" fetch -q origin
    git -C "$src" checkout -q --detach "origin/$rev" 2>/dev/null || git -C "$src" checkout -q --detach "$rev"
fi
echo "build-mlcde: building $src ($(git -C "$src" rev-parse --short HEAD 2>/dev/null || echo local))"

# Lua's C sources go through the NodeOS compiler driver, like every C
# program here; cc-rs picks these up for the musl target.
export CC_x86_64_unknown_linux_musl="$root/scripts/lx-cc"
export AR_x86_64_unknown_linux_musl=ar
export CARGO_TARGET_DIR="$root/build/mlcde-target"
# Unstripped, so the syscall check below can name functions; no unwinder.
export CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_PANIC=abort
"$root/scripts/lx-cargo" build --release -q --no-default-features --features nodeos \
    --manifest-path "$src/Cargo.toml"
mkdir -p "$out"
cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/mlcde" "$out/mlcde"

# As in build-lx-apps.sh: a raw `syscall` outside libnode/liblx would be a
# Linux system call number handed to the NodeOS kernel.
offenders=$(objdump -d "$out/mlcde" |
    awk '/^[0-9a-f]+ <.*>:$/ { fn = $2 } /\tsyscall *$/ { print fn }' |
    sort -u | grep -vE '^<(_R|__libnode_start>|__libnode_main>|__lx_|__nodeos_)' || true)
if [ -n "$offenders" ]; then
    echo "build-mlcde: mlcde issues raw syscalls outside libnode/liblx:" >&2
    echo "$offenders" >&2
    exit 1
fi

"$nxfpack" "$out/mlcde" -o "$out/mlcde.nxf" --name mlcde \
    --cap PROCESS --cap LOAD --cap CHANNEL --cap MEMORY --cap CLOCK --cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE \
    --stack 8M --heap 16M --max-memory 512M

# The fonts mlcde draws its bar and menus with (`sans`, `monospace`).
fonts=$root/build/fonts
mkdir -p "$fonts"
for font in DejaVuSans DejaVuSansMono; do
    for dir in /usr/share/fonts/truetype/dejavu /usr/share/fonts/TTF /usr/share/fonts/dejavu; do
        if [ -f "$dir/$font.ttf" ]; then
            cp "$dir/$font.ttf" "$fonts/$font.ttf"
            break
        fi
    done
    [ -f "$fonts/$font.ttf" ] || echo "build-mlcde: note: no $font.ttf on this host (apt install fonts-dejavu-core)" >&2
done
echo "build-mlcde: $out/mlcde.nxf ($(du -h "$out/mlcde.nxf" | cut -f1))"
