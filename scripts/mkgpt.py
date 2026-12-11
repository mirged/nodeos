#!/usr/bin/env python3
"""Wrap a FAT image in a GPT disk image with one EFI system partition.

    mkgpt.py ESP_IMAGE OUTPUT

What `make usb` writes to a USB stick. The partition starts at 1 MiB; the
protective MBR, both GPT headers and both partition tables are written,
CRCs included, so firmware that checks them (all of it should) is happy.
"""
import struct
import sys
import uuid
import zlib

SECTOR = 512
ESP_TYPE = uuid.UUID("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
FIRST = 2048  # 1 MiB
ENTRIES = 128
ENTRY_SIZE = 128


def header(current, backup, first_usable, last_usable, disk_guid, entries_lba, entries_crc):
    fields = struct.pack(
        "<8sIIIIQQQQ16sQIII",
        b"EFI PART", 0x00010000, 92, 0, 0,
        current, backup, first_usable, last_usable,
        disk_guid.bytes_le, entries_lba, ENTRIES, ENTRY_SIZE, entries_crc,
    )
    crc = zlib.crc32(fields) & 0xFFFFFFFF
    fields = fields[:16] + struct.pack("<I", crc) + fields[20:]
    return fields + b"\0" * (SECTOR - len(fields))


def main():
    esp_path, out_path = sys.argv[1], sys.argv[2]
    esp = open(esp_path, "rb").read()
    esp_sectors = (len(esp) + SECTOR - 1) // SECTOR
    table_sectors = ENTRIES * ENTRY_SIZE // SECTOR
    total = FIRST + esp_sectors + 2048  # room for the backup table at the end
    last = FIRST + esp_sectors - 1

    entry = struct.pack(
        "<16s16sQQQ72s",
        ESP_TYPE.bytes_le, uuid.uuid4().bytes_le, FIRST, last, 0,
        "NodeOS".encode("utf-16-le"),
    )
    entries = entry + b"\0" * (ENTRIES * ENTRY_SIZE - len(entry))
    entries_crc = zlib.crc32(entries) & 0xFFFFFFFF
    disk_guid = uuid.uuid4()
    first_usable = 2 + table_sectors
    last_usable = total - 2 - table_sectors

    # Protective MBR: one partition of type 0xEE covering the disk.
    mbr = bytearray(SECTOR)
    size = min(total - 1, 0xFFFFFFFF)
    mbr[446:462] = struct.pack("<B3sB3sII", 0, b"\x00\x02\x00", 0xEE, b"\xff\xff\xff", 1, size)
    mbr[510:512] = b"\x55\xaa"

    with open(out_path, "wb") as out:
        out.truncate(total * SECTOR)
        out.seek(0)
        out.write(mbr)
        out.write(header(1, total - 1, first_usable, last_usable, disk_guid, 2, entries_crc))
        out.write(entries)
        out.seek(FIRST * SECTOR)
        out.write(esp)
        out.seek((total - 1 - table_sectors) * SECTOR)
        out.write(entries)
        out.write(header(total - 1, 1, first_usable, last_usable, disk_guid, total - 1 - table_sectors, entries_crc))


if __name__ == "__main__":
    main()
