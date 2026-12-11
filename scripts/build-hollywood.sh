#!/bin/sh
# Bundle Debian's hollywood (tmux split into panes of busy-looking terminal
# programs) and what it runs, from this host, as a Linux root for
# /system/linux (docs/MUSL.md):
#
#   sudo apt install hollywood apg atop bmon ccze cmatrix errno jp2a tree
#   scripts/build-hollywood.sh
#   scripts/disk mkdir build/disk.img /system/linux
#   scripts/disk put build/disk.img build/linux-root-hollywood/* /system/linux/
#
# and in NodeOS:
#
#   run /system/commands/linux.nxf /system/linux/usr/bin/env LANG=C.UTF-8 /usr/bin/bash /usr/bin/hollywood
#
# NodeFS has no symbolic links, so /bin/sh is a copy of dash and /bin/bash
# one of bash. Widgets whose programs are not here (speedometer, a Python
# script; man; mplayer; locate) print an error in their pane, as they would
# on Linux without them.
#
# LINUX_ROOT names another output directory (default
# build/linux-root-hollywood).
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=${LINUX_ROOT:-$root/build/linux-root-hollywood}
export LINUX_ROOT=$out

programs="bash dash tmux env stty tput ls cat sort shuf head tail wc cut tr sed grep find stat mkdir mktemp rm sleep
    basename dirname id uname nice true false ps pkill hexdump tree cmatrix htop atop bmon ccze jp2a errno"
paths=
for program in $programs; do
    [ -x "/usr/bin/$program" ] || { echo "build-hollywood: /usr/bin/$program is not installed" >&2; exit 1; }
    paths="$paths /usr/bin/$program"
done
# apg is a script around its real program; ccze loads plugins, which
# build-linux-root.sh puts with the libraries and are moved below.
"$root/scripts/build-linux-root.sh" $paths /usr/lib/apg/apg /usr/lib/x86_64-linux-gnu/ccze/*.so

mkdir -p "$out/bin" "$out/usr/lib/apg" "$out/usr/lib/x86_64-linux-gnu/ccze" "$out/etc" "$out/var/log" \
    "$out/usr/lib/locale" "$out/usr/share/terminfo/n"
cp /usr/lib/apg/apg "$out/usr/lib/apg/"
for plugin in /usr/lib/x86_64-linux-gnu/ccze/*.so; do
    mv "$out/usr/lib/x86_64-linux-gnu/$(basename "$plugin")" "$out/usr/lib/x86_64-linux-gnu/ccze/"
done
cp /etc/cczerc "$out/etc/"
cp /usr/bin/apg /usr/bin/hollywood "$out/usr/bin/"
cp -r /usr/lib/hollywood "$out/usr/lib/"
cp -r /usr/share/hollywood "$out/usr/share/"
cp "$out/usr/bin/bash" "$out/bin/bash"
cp "$out/usr/bin/dash" "$out/bin/sh"
cp "$out/usr/bin/dash" "$out/usr/bin/sh"
# tmux will not start without a UTF-8 locale.
cp -r /usr/lib/locale/C.utf8 "$out/usr/lib/locale/"
# The console's own entry (the shell sets TERM=nodeos), and the ones tmux
# and its panes use.
tic -o "$out/usr/share/terminfo" "$root/tools/terminfo/nodeos.ti"
for entry in t/tmux t/tmux-256color s/screen s/screen-256color x/xterm x/xterm-256color v/vt100 l/linux; do
    mkdir -p "$out/usr/share/terminfo/$(dirname $entry)"
    cp -L "/usr/share/terminfo/$entry" "$out/usr/share/terminfo/$entry" 2>/dev/null ||
        cp -L "/lib/terminfo/$entry" "$out/usr/share/terminfo/$entry"
done
# Something for the "logs" widget to colour.
cat > "$out/var/log/nodeos.log" <<'EOF'
Dec 10 14:00:01 nodeos kernel: smp: started 4 processors
Dec 10 14:00:01 nodeos kernel: virtio-blk: 256 MiB disk
Dec 10 14:00:02 nodeos init[1]: userspace is alive
Dec 10 14:00:02 nodeos fs[3]: mounted nodefs on /
Dec 10 14:00:02 nodeos net[4]: e1000: link up, 10.0.2.15/24 via 10.0.2.2
Dec 10 14:00:03 nodeos display[5]: 1280x800 framebuffer, active console
Dec 10 14:00:03 nodeos shell[7]: TERM=nodeos
Dec 10 14:00:09 nodeos lx[12]: tmux: server started
EOF

echo "build-hollywood: $(find "$out" -type f | wc -l) files, $(du -sh "$out" | cut -f1)"
