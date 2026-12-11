#!/usr/bin/env python3
"""Boot NodeOS, start mlcde from the shell, and check that it manages windows.

    scripts/desktop-test.py [disk]

Runs on a copy of the disk (default build/disk-test.img), so the disk the
user boots is never touched. Screenshots land in build/desktop-*.ppm and the
serial log in build/desktop-serial.log.
"""
import contextlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from importlib import import_module

shell_test = import_module('shell-test')
Monitor = shell_test.Monitor
ROOT = shell_test.ROOT
BUILD = shell_test.BUILD


def background(mon, command):
    """Type `command &` and Enter (the shared Monitor has no name for &)."""
    mon.type(command + ' ')
    mon.key('shift-7')
    mon.key('ret')


def wait_for(log, text, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if log.exists() and text in log.read_text(errors='replace'):
            return True
        time.sleep(.2)
    return False


def main():
    source = Path(sys.argv[1]) if len(sys.argv) > 1 else BUILD / 'disk-test.img'
    log = BUILD / 'desktop-serial.log'
    log.unlink(missing_ok=True)
    failures = []
    with tempfile.TemporaryDirectory(prefix='nodeos-desktop-') as temp:
        temp = Path(temp)
        disk = temp / 'disk.img'
        shutil.copyfile(source, disk)
        with (BUILD / 'desktop-qemu.log').open('wb') as errors:
            proc = subprocess.Popen(
                ['qemu-system-x86_64', '-machine', 'q35', '-cpu', 'max', '-m', '2G', '-boot', 'd',
                 '-no-reboot', '-display', 'none', '-cdrom', str(BUILD / 'nodeos.iso'),
                 '-drive', f'file={disk},if=virtio,format=raw', '-audiodev', 'none,id=snd0',
                 '-device', 'AC97,audiodev=snd0', '-serial', f'file:{log}',
                 '-qmp', f'unix:{temp}/qmp.sock,server=on,wait=off'],
                stdout=errors, stderr=subprocess.STDOUT)
            try:
                with contextlib.closing(Monitor(temp / 'qmp.sock', proc)) as mon:
                    if not wait_for(log, 'shell: ready', 60):
                        raise RuntimeError('the shell did not start')
                    time.sleep(1)
                    background(mon, 'mlcde')
                    if not wait_for(log, 'shell: background', 10):
                        failures.append('mlcde did not start in the background')
                    time.sleep(8)
                    mon.hmp(f'screendump {BUILD}/desktop-start.ppm')
                    # The shell still answers: its window is the console.
                    mon.line('echo still-here')
                    time.sleep(1)
                    mon.hmp(f'screendump {BUILD}/desktop-shell.ppm')
                    # Another window: doom, tiled beside the console.
                    background(mon, 'doom')
                    time.sleep(6)
                    mon.hmp(f'screendump {BUILD}/desktop-two.ppm')
                    # mlcde's own key bindings: the run launcher (Super+p),
                    # then a program started from it.
                    mon.key('meta_l-p')
                    time.sleep(1.5)
                    mon.hmp(f'screendump {BUILD}/desktop-launcher.ppm')
                    mon.type('sysinfo')
                    mon.key('ret')
                    time.sleep(4)
                    mon.hmp(f'screendump {BUILD}/desktop-three.ppm')
                    if 'sysinfo.nxf' not in log.read_text(errors='replace'):
                        failures.append('the launcher did not start sysinfo')
                    # Super+Shift+q closes the focused window (doom); asked
                    # again, the console refuses: it is the session.
                    mon.key('meta_l-shift-q')
                    time.sleep(3)
                    if not re.search(r'doom\.nxf\) terminated with code 0', log.read_text(errors='replace')):
                        failures.append('Super+Shift+q did not close doom')
                    mon.key('meta_l-shift-q')
                    time.sleep(1.5)
                    mon.line('echo console-survived')
                    time.sleep(1)
                    if 'it does not close' not in log.read_text(errors='replace'):
                        failures.append('the console was not protected from closing')
                    mon.hmp(f'screendump {BUILD}/desktop-closed.ppm')
            finally:
                proc.terminate()
                try:
                    proc.wait(10)
                except subprocess.TimeoutExpired:
                    proc.kill()
    text = log.read_text(errors='replace') if log.exists() else ''
    if 'manages the windows' not in text:
        failures.append('mlcde did not become the window manager')
    if re.search(r'mlcde\.nxf.*exited with', text):
        failures.append('mlcde exited')
    for bad in ('panic', 'page fault', 'PANIC'):
        if bad in text:
            failures.append(f'serial log has "{bad}"')
    if failures:
        print('desktop test FAILED:\n  ' + '\n  '.join(failures))
        print(f'see {log} and {BUILD}/desktop-*.ppm')
        return 1
    print(f'desktop test passed; screenshots in {BUILD}/desktop-*.ppm')
    return 0


if __name__ == '__main__':
    sys.exit(main())
