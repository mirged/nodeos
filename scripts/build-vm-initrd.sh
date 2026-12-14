#!/bin/sh
# The guest userland for `vm` (docs/VM.md): this host's static busybox and
# fastfetch (plus its shared libraries) in a gzipped cpio, and an /init that
# mounts the usual filesystems and starts a shell on the serial console. Also
# copies this host's kernel, which is all the guest needs: Debian's has the
# 8250 serial driver built in.
#
#   sudo apt install busybox-static fastfetch
#   scripts/build-vm-initrd.sh            # -> build/vm/{vmlinuz,initrd.gz}
#
# VMLINUZ names another kernel (a bzImage with a 64-bit entry point).
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/build/vm
busybox=${BUSYBOX:-/bin/busybox}
fastfetch=${FASTFETCH:-/usr/bin/fastfetch}
vmlinuz=${VMLINUZ:-$(ls -1v /boot/vmlinuz-* 2>/dev/null | tail -n 1)}

file "$busybox" | grep -q "statically linked" || {
    echo "build-vm-initrd: $busybox is not a static busybox (apt install busybox-static)" >&2
    exit 1
}
[ -x "$fastfetch" ] || {
    echo "build-vm-initrd: $fastfetch is not executable (apt install fastfetch or set FASTFETCH)" >&2
    exit 1
}
[ -r "$vmlinuz" ] || { echo "build-vm-initrd: no readable kernel (set VMLINUZ)" >&2; exit 1; }

staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
mkdir -p "$staging/bin" "$staging/sbin" "$staging/usr/bin" "$staging/usr/sbin" \
    "$staging/proc" "$staging/sys" "$staging/dev" "$staging/tmp" "$staging/root" \
    "$staging/etc" "$staging/lib64"
cp "$busybox" "$staging/bin/busybox"
cp -L "$fastfetch" "$staging/usr/bin/fastfetch"
cp -L /lib64/ld-linux-x86-64.so.2 "$staging/lib64/"
ldd "$fastfetch" | sed -n 's/^[[:space:]]*[^ ]* => \(\/.*\) (0x[0-9a-f]*)$/\1/p' |
    while read -r library; do
        destination=$staging$library
        mkdir -p "$(dirname "$destination")"
        cp -L "$library" "$destination"
    done

cat > "$staging/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts && mount -t devpts devpts /dev/pts
hostname nodeos-vm
export HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin TERM=linux PS1='\h:\w\$ '
echo
echo "Linux $(uname -r) is running as a guest of NodeOS."
echo "This is busybox; 'poweroff -f' stops the machine."
# A test boot: report and stop.
if grep -qw vmtest /proc/cmdline; then
    echo "vmtest: uname $(uname -sm)"
    echo "vmtest: cpus $(grep -c ^processor /proc/cpuinfo)"
    echo "vmtest: mem $(awk '/MemTotal/ {print $2}' /proc/meminfo) kB"
    echo "vmtest: sum $(echo 6 7 | awk '{print $1 * $2}')"
    if fastfetch --pipe --logo none --structure OS:Kernel:CPU; then
        echo "vmtest: fastfetch ok"
    else
        echo "vmtest: fastfetch failed"
    fi
    sleep 1
    echo "vmtest: slept"
    poweroff -f
fi
cd /root
exec setsid cttyhack sh -l
INIT
chmod +x "$staging/init"

mkdir -p "$out"
(cd "$staging" && find . | cpio -o -H newc --quiet --owner 0:0) | gzip -9 > "$out/initrd.gz"
cp "$vmlinuz" "$out/vmlinuz"
echo "build-vm-initrd: $out/vmlinuz ($(basename "$vmlinuz")), $out/initrd.gz ($(du -h "$out/initrd.gz" | cut -f1))"
