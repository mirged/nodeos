#!/usr/bin/env python3
"""Name the hot spots a `prof` run left in a NodeOS serial log.

    scripts/prof-report.py build/hoi4/serial.log
    scripts/prof-report.py LOG --root build/linux-root-hoi4 --map /home/hoi4=~/hoi4-install

`prof` (user/prof) writes one `prof: sample PID MODE RIP COUNT` line per
distinct address. This groups them by function:

* kernel samples, with addr2line on the kernel ELF;
* NodeOS programs, with addr2line on their ELF in target/user/;
* Linux programs, through the `lx: map` lines liblx logs under LX_MAPS=1,
  which say which file and offset each code mapping holds. `/system/linux`
  is looked up under --root, other paths through --map PREFIX=DIR.
"""
import argparse
import collections
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
COLOUR = re.compile(r"\x1b\[[0-9;]*m")
PREFIX = re.compile(r"^(?:\[\s*\d+\.\d+\]\s*)?\[([^\]]+)\]\s*(.*)$")


def addr2line(binary, addresses):
    """Function name per address, 'binary+0x..' when unknown."""
    if not addresses:
        return {}
    if not os.path.exists(binary):
        return {a: f"{os.path.basename(binary)}+{a:#x}" for a in addresses}
    try:
        out = subprocess.run(
            ["addr2line", "-f", "-C", "-e", binary] + [f"{a:#x}" for a in addresses],
            capture_output=True, text=True, check=False,
        ).stdout.splitlines()
    except FileNotFoundError:
        return {a: f"{os.path.basename(binary)}+{a:#x}" for a in addresses}
    names = {}
    for i, address in enumerate(addresses):
        name = out[2 * i] if 2 * i < len(out) else "??"
        if name == "??":
            name = f"{os.path.basename(binary)}+{address:#x}"
        names[address] = name
    return names


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("log")
    parser.add_argument("--root", default=os.path.join(ROOT, "build/linux-root"),
                        help="host directory holding /system/linux's files")
    parser.add_argument("--map", action="append", default=[], metavar="PREFIX=DIR",
                        help="where other NodeOS paths are on the host")
    parser.add_argument("--profile", default="release")
    parser.add_argument("--top", type=int, default=30)
    args = parser.parse_args()

    remaps = [("/system/linux", args.root)]
    for item in args.map:
        prefix, _, directory = item.partition("=")
        remaps.append((prefix.rstrip("/"), os.path.expanduser(directory)))

    names = {}
    samples = []          # (pid, mode, rip, count)
    maps = collections.defaultdict(list)  # process name -> [(base, len, offset, path)]
    with open(args.log, errors="replace") as log:
        for raw in log:
            line = COLOUR.sub("", raw).rstrip("\r\n")
            match = PREFIX.match(line)
            who, text = (match.group(1), match.group(2)) if match else ("", line)
            if text.startswith("prof: process "):
                _, _, pid, *name = text.split()
                names[int(pid)] = " ".join(name)
            elif text.startswith("prof: sample "):
                _, _, pid, mode, rip, count = text.split()
                samples.append((int(pid), mode, int(rip, 16), int(count)))
            elif text.startswith("lx: map "):
                _, _, base, length, offset, path = text.split(maxsplit=5)
                maps[who].append((int(base, 16), int(length, 16), int(offset, 16), path))
    if not samples:
        print("prof-report: no 'prof: sample' lines in that log; run prof in the guest first", file=sys.stderr)
        return 1

    def host_path(path):
        for prefix, directory in remaps:
            if path == prefix or path.startswith(prefix + "/"):
                return directory + path[len(prefix):]
        return path

    # Resolve every sample to (binary, address in it).
    kernel_elf = os.path.join(ROOT, "target/kernel", args.profile, "nodeos-kernel")
    user_dir = os.path.join(ROOT, "target/user/x86_64-unknown-linux-gnu", args.profile)
    wanted = collections.defaultdict(set)
    located = []
    for pid, mode, rip, count in samples:
        name = names.get(pid, f"pid {pid}")
        if mode == "kern":
            binary, address = kernel_elf, rip
        else:
            binary, address = None, rip
            for base, length, offset, path in reversed(maps.get(name, [])):
                if base <= rip < base + length:
                    binary, address = host_path(path), rip - base + offset
                    break
            if binary is None:
                program = os.path.basename(name).removesuffix(".nxf")
                binary = os.path.join(user_dir, program)
        wanted[binary].add(address)
        located.append((pid, mode, binary, address, count))

    symbols = {}
    for binary, addresses in wanted.items():
        for address, symbol in addr2line(binary, sorted(addresses)).items():
            symbols[(binary, address)] = symbol

    total = sum(count for *_, count in located)
    by_function = collections.Counter()
    by_process = collections.Counter()
    for pid, mode, binary, address, count in located:
        process = names.get(pid, f"pid {pid}")
        by_process[(process, mode)] += count
        library = os.path.basename(binary)
        by_function[(process, mode, library, symbols[(binary, address)])] += count

    print(f"{total} samples\n")
    print(f"{'%':>6}  {'mode':4}  process")
    for (process, mode), count in by_process.most_common(15):
        print(f"{count * 100 / total:6.1f}  {mode:4}  {process}")
    print(f"\n{'%':>6}  {'mode':4}  {'process':<28} function (library)")
    for (process, mode, library, symbol), count in by_function.most_common(args.top):
        print(f"{count * 100 / total:6.1f}  {mode:4}  {process[-28:]:<28} {symbol} ({library})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
