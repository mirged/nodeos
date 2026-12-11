#!/bin/sh
# Build a bootable USB stick image for real machines (docs/HARDWARE.md).
#
#   build-usb-image.sh OUTPUT KERNEL DISK NODEBOOT GRUB_CFG MODULE...
#
# The image is GPT with one FAT32 EFI system partition:
#
#   /EFI/BOOT/BOOTX64.EFI      nodeboot: picks the display, then starts GRUB
#   /EFI/NODEOS/GRUBX64.EFI    GRUB, with everything it needs built in
#   /EFI/NODEOS/DISPLAY.CFG    auto | external | internal
#   /EFI/NODEOS/NODEBOOT.LOG   written by nodeboot at every boot
#   /boot/grub/grub.cfg        grub/grub-usb.cfg
#   /boot/nodeos-kernel, /boot/*.nxf, /boot/disk.img
#
# Write it with: sudo dd if=OUTPUT of=/dev/sdX bs=4M conv=fsync status=progress
set -eu

out=$1
kernel=$2
disk=$3
nodeboot=$4
cfg=$5
shift 5

work=$(mktemp -d "${TMPDIR:-/tmp}/nodeos-usb.XXXXXX")
trap 'rm -rf "$work"' EXIT

grub-mkimage -O x86_64-efi -o "$work/grubx64.efi" -p /boot/grub \
    part_gpt part_msdos fat normal configfile multiboot2 efi_gop efi_uga \
    gfxterm font echo test search search_fs_file ls reboot halt sleep \
    efifwsetup
# Deliberately no all_video: GRUB's native drivers (bochs, cirrus) would take
# a display over directly instead of through the GOP nodeboot left behind.

font=/usr/share/grub/unicode.pf2
size_kb=$(du -ckL --apparent-size "$kernel" "$disk" "$nodeboot" "$work/grubx64.efi" "$font" "$@" | tail -n 1 | cut -f 1)
esp_mb=$((size_kb / 1024 + 48))
[ "$esp_mb" -lt 64 ] && esp_mb=64

esp="$work/esp.img"
dd if=/dev/zero of="$esp" bs=1M count="$esp_mb" status=none
mformat -i "$esp" -F -v NODEOS ::
mmd -i "$esp" ::/EFI ::/EFI/BOOT ::/EFI/NODEOS ::/boot ::/boot/grub ::/boot/grub/fonts
mcopy -i "$esp" "$nodeboot" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$esp" "$work/grubx64.efi" ::/EFI/NODEOS/GRUBX64.EFI
printf '%s\n' "${NODEOS_DISPLAY:-auto}" \
    '# auto: the external monitor if one is connected, else the built-in screen.' \
    '# external: the external GPU even if no monitor answered. internal: the built-in screen.' \
    > "$work/display.cfg"
mcopy -i "$esp" "$work/display.cfg" ::/EFI/NODEOS/DISPLAY.CFG
mcopy -i "$esp" "$cfg" ::/boot/grub/grub.cfg
mcopy -i "$esp" "$font" ::/boot/grub/fonts/unicode.pf2
mcopy -i "$esp" "$kernel" ::/boot/nodeos-kernel
mcopy -i "$esp" "$disk" ::/boot/disk.img
for module in "$@"; do
    mcopy -i "$esp" "$module" "::/boot/$(basename "$module")"
done

python3 "$(dirname "$0")/mkgpt.py" "$esp" "$out"
echo "usb: $out ready ($(du -h "$out" | cut -f 1)); write it with:"
echo "  sudo dd if=$out of=/dev/sdX bs=4M conv=fsync status=progress"
