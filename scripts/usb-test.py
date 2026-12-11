#!/usr/bin/env python3
"""Boot the USB stick image the way a laptop would, and check it works.

    usb-test.py "QEMU COMMAND..."      (make test-usb supplies it)

The machine (Makefile, USB_QEMU_FLAGS) has UEFI firmware, no PS/2 controller,
the stick as a USB mass-storage device, a USB keyboard, a USB mouse behind a
USB hub, and two
GPUs: the one the firmware starts on and a second behind a PCIe root port,
standing in for the discrete GPU an HDMI port is wired to. The test checks:

  * nodeboot found both GPUs and picked the second;
  * the kernel came up on the second GPU's framebuffer, served the disk
    image from RAM, and the USB driver found the keyboard and the mouse;
  * keys typed on the USB keyboard reach the shell (a `write` makes the
    filesystem service commit, which it logs);
  * the shell is drawn on the second GPU's screen.
"""
import json
import shlex
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / "build"
LOG = BUILD / "usb-serial.log"


class Monitor:
    def __init__(self, path, proc):
        deadline = time.monotonic() + 20
        while True:
            self.sock = socket.socket(socket.AF_UNIX)
            try:
                self.sock.connect(str(path))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                self.sock.close()
                if proc.poll() is not None:
                    raise RuntimeError("QEMU exited; see build/usb-qemu.log")
                if time.monotonic() > deadline:
                    raise TimeoutError("QMP socket")
                time.sleep(0.1)
        self.stream = self.sock.makefile("rwb", buffering=0)
        self.stream.readline()
        self.call("qmp_capabilities")

    def call(self, command, **arguments):
        self.stream.write((json.dumps({"execute": command, "arguments": arguments}) + "\n").encode())
        while True:
            value = json.loads(self.stream.readline())
            if "error" in value:
                raise RuntimeError(value)
            if "return" in value:
                return value["return"]

    def hmp(self, text):
        return self.call("human-monitor-command", **{"command-line": text})

    def type(self, text):
        names = {" ": "spc", "/": "slash", ".": "dot", '"': "shift-apostrophe", "-": "minus"}
        for char in text:
            self.hmp("sendkey " + names.get(char, char) + " 40")
            time.sleep(0.08)
        self.hmp("sendkey ret 40")


def serial():
    try:
        return LOG.read_text(errors="replace")
    except FileNotFoundError:
        return ""


def wait(marker, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if marker in serial():
            return True
        time.sleep(0.25)
    return False


def lit_pixels(path):
    """Pixels brighter than the display broker's background, in a PPM."""
    data = path.read_bytes()
    parts = data.split(b"\n", 3)
    pixels = parts[3]
    return sum(1 for i in range(0, len(pixels) - 2, 3) if pixels[i] + pixels[i + 1] + pixels[i + 2] > 3 * 0x40)


def main():
    command = shlex.split(sys.argv[1])
    failures = []
    with tempfile.TemporaryDirectory(prefix="nodeos-usb-") as temp:
        qmp = Path(temp) / "qmp.sock"
        with (BUILD / "usb-qemu.log").open("wb") as errors:
            proc = subprocess.Popen(
                command + ["-display", "none", "-serial", f"file:{LOG}", "-qmp", f"unix:{qmp},server=on,wait=off"],
                stdout=errors,
                stderr=subprocess.STDOUT,
            )
            try:
                monitor = Monitor(qmp, proc)
                checks = [
                    ("nodeboot saw both GPUs", "2 display output(s):", 60),
                    ("nodeboot picked the second GPU", "(external)", 10),
                    ("the kernel started", "NodeOS", 60),
                    ("the disk image is served from RAM", "fs: disk image in RAM", 60),
                    ("the USB keyboard was found", "keyboard attached", 30),
                    ("the USB hub was found", "hub with", 30),
                    ("the USB mouse behind the hub was found", "mouse attached", 30),
                    ("the filesystem mounted", "mounted", 30),
                ]
                for name, marker, timeout in checks:
                    ok = wait(marker, timeout)
                    print(f"{'ok  ' if ok else 'FAIL'} {name}")
                    if not ok:
                        failures.append(name)
                        break
                if not failures:
                    time.sleep(3)
                    before = serial().count("fs: committed")
                    monitor.type('write /tmp/usb.txt "typed on a usb keyboard"')
                    deadline = time.monotonic() + 15
                    while serial().count("fs: committed") == before and time.monotonic() < deadline:
                        time.sleep(0.25)
                    ok = serial().count("fs: committed") > before
                    print(f"{'ok  ' if ok else 'FAIL'} keys typed on the USB keyboard reached the shell")
                    if not ok:
                        failures.append("typing")
                    monitor.hmp("mouse_move 40 30")
                    time.sleep(1)
                    monitor.call("screendump", filename=str(BUILD / "usb-external.ppm"), device="external")
                    monitor.call("screendump", filename=str(BUILD / "usb-internal.ppm"), device="internal")
                    time.sleep(0.5)
                    lit = lit_pixels(BUILD / "usb-external.ppm")
                    ok = lit > 2000
                    print(f"{'ok  ' if ok else 'FAIL'} the shell is on the second GPU's screen ({lit} lit pixels)")
                    if not ok:
                        failures.append("screen")
            finally:
                proc.kill()
                proc.wait()
    print(f"serial log: {LOG}; screens: build/usb-external.ppm, build/usb-internal.ppm")
    if failures:
        print("test-usb: FAIL")
        sys.exit(1)
    print("test-usb: PASS")


if __name__ == "__main__":
    main()
