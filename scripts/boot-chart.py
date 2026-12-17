#!/usr/bin/env python3
"""Where a NodeOS boot spends its time, from a serial log.

    scripts/boot-chart.py build/linux-test.log
    make boot-chart            (boots the test ISO headless first)

Every kernel and process log line starts with seconds since boot
(`[   1.234]`, kernel/src/log.rs). This picks the milestones of a boot out of
the log and draws how long each stage took. The clock reads zero until the
kernel has calibrated it, so the stages before that show as instant.
"""
import re
import sys

# (label, pattern): a stage ends at the first line that matches its pattern.
MILESTONES = [
    ("memory and paging", r"kernel address space online"),
    ("scheduler", r"scheduler online"),
    ("kernel self-tests", r"self-tests: \d+ passed"),
    ("syscall ABI", r"syscall ABI online"),
    ("other CPUs (SMP)", r"smp: \d+ CPU\(s\) running"),
    ("PCI devices", r"pci: \d+ function"),
    ("first service", r"launched \""),
    ("display ready", r"\[display\]"),
    ("disk mounted", r"fs: [A-Za-z0-9]+ mounted"),
    ("console ready", r"\[console\]"),
    ("shell ready", r"shell: ready"),
]

STAMP = re.compile(r"^\[\s*(\d+)\.(\d{3})\]")
COLOUR = re.compile(r"\x1b\[[0-9;]*m")


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__.strip().splitlines()[0], file=sys.stderr)
        print("usage: scripts/boot-chart.py SERIAL_LOG", file=sys.stderr)
        return 2
    with open(sys.argv[1], errors="replace") as log:
        lines = [COLOUR.sub("", line).rstrip("\r\n") for line in log]

    found = []
    at = 0
    for label, pattern in MILESTONES:
        regex = re.compile(pattern)
        for index in range(at, len(lines)):
            stamp = STAMP.match(lines[index])
            if stamp and regex.search(lines[index]):
                seconds = int(stamp.group(1)) + int(stamp.group(2)) / 1000
                found.append((label, seconds))
                at = index
                break
    if not found:
        print("boot-chart: no timestamped milestones in that log (is it from a build with log stamps?)",
              file=sys.stderr)
        return 1

    total = found[-1][1]
    width = 40
    print(f"{'stage':<20} {'ends at':>8} {'took':>8}")
    previous = 0.0
    for label, seconds in found:
        took = seconds - previous
        bar = "#" * (round(width * took / total) if total > 0 else 0)
        print(f"{label:<20} {seconds:7.3f}s {took:7.3f}s {bar}")
        previous = seconds
    missing = [label for label, _ in MILESTONES if label not in {l for l, _ in found}]
    if missing:
        print(f"(not seen: {', '.join(missing)})")
    print(f"boot to shell: {total:.3f}s")
    return 0


if __name__ == "__main__":
    sys.exit(main())
