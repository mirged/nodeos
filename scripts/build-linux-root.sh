#!/bin/sh
# Build the Linux root NodeOS keeps at /system/linux (docs/HOI4.md, M2): the
# host's glibc dynamic linker and, for each program named, the shared
# libraries it needs, copied from this (Debian) host into build/linux-root
# with Debian's layout:
#
#   lib64/ld-linux-x86-64.so.2
#   usr/lib/x86_64-linux-gnu/<library>        (merged /usr: /lib is the same)
#   usr/bin/<program>
#
# In Linux mode liblx maps /lib, /lib64, /usr, /etc ... under /system/linux,
# so ld.so finds these where it looks on Linux.
#
#   scripts/build-linux-root.sh PROGRAM...
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/build/linux-root
libdir=$out/usr/lib/x86_64-linux-gnu
mkdir -p "$out/lib64" "$libdir" "$out/usr/bin"

cp -L /lib64/ld-linux-x86-64.so.2 "$out/lib64/"
for program in "$@"; do
    case $program in
        /usr/bin/*) cp -L "$program" "$out/usr/bin/" ;;
    esac
    # `ldd` prints "name => /path (address)" for each library, and the
    # interpreter as "/lib64/ld-linux-x86-64.so.2 (address)".
    ldd "$program" | awk '$2 == "=>" && $3 ~ /^\// { print $1, $3 }' | while read -r name path; do
        cp -L "$path" "$libdir/$name"
    done
done
echo "build-linux-root: $(find "$out" -type f | wc -l) files, $(du -sh "$out" | cut -f1)"
