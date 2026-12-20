#!/usr/bin/env python3
"""Exercise x86 maintenance in disposable loopback KVM guests.

    kvm_test_maintenance.py makepad-kvm makepados.elf [makepad-jit [--ram-probe]]

Use a production kernel. The Realtek tests disable serial and run without
a resident. Pass a selftest resident to also exercise live USB reloads.
Use --ram-probe with the loader-store kernel for disposable EFI trials.
"""
import re
import secrets
import socket
import subprocess
import sys
import tempfile
from pathlib import Path


def trial(tool, kernel, work, paired, resident=None, ram_probe=False):
    disk = work / 'store.img'
    key = work / 'key'
    key.write_bytes(secrets.token_bytes(32))
    wrong = work / 'wrong'
    wrong.write_bytes(secrets.token_bytes(32))

    def store(*args):
        return subprocess.check_output([tool, 'disk', *args])

    store('create', disk, '64' if resident else '16')
    store('format', disk)
    if paired:
        store('put', disk, '/sys/ota_key', key)
    if resident:
        root = Path(__file__).resolve().parents[2]
        drivers = root / 'os/drivers'
        probe = drivers / 'usb/usb_probe'
        path = '/drivers/usb_probe/src/lib.rs'
        marker = work / 'marker'
        marker.write_text('usb_probe')
        store('pack-std', disk, root / 'libs/relax/compiler/std')
        store('put', disk, '/sys/live_drivers', marker)
        display = work / 'display'
        display.write_bytes(b'kernel')
        store('put', disk, '/boot/display', display)
        store('put', disk, '/drivers/makepados_driver_api/src/lib.rs', drivers / 'api/makepados_driver_api/src/lib.rs')
        store('put', disk, '/drivers/usb_probe/driver.toml', probe / 'driver.toml')
        store('put', disk, path, probe / 'src/lib.rs')
        source = (probe / 'src/lib.rs').read_text()
        revision, invalid, bad_abi = (work / f for f in ('second.rs', 'invalid.rs', 'bad_abi.rs'))
        revision.write_text(source.replace('1u64 << 56', '2u64 << 56').replace('report(1)', 'report(2)'))
        invalid.write_text(source.replace('report(1)', 'report(undefined_value)'))
        bad_abi.write_text(source.replace('summary: u64', 'summary: u32').replace('| summary', '| (summary as u64)'))

    def request(*args, signing=None, status='Ok'):
        command = [tool, 'ota', '--to', f'127.0.0.1:{port}', '--timeout-ms', '1000', '--retries', '6']
        if signing:
            command.extend(['--key-file', signing])
        result = subprocess.run([*command, *args], capture_output=True, text=True, timeout=25)
        print(result.stdout.strip(), flush=True)
        if result.returncode != int(status != 'Ok') or f'status={status} ' not in result.stdout:
            raise RuntimeError(f'{args[0]} expected {status}: {result.stderr}')
        return result.stdout

    def reached(pattern):
        for line in vm.stdout:
            print(line, end='', flush=True)
            if re.search(pattern, line):
                return
            if 'probe usb_probe =' in line and 'probe usb_probe =' in pattern:
                raise RuntimeError(f'wrong live revision, expected {pattern}')
        raise RuntimeError(f'KVM stopped before {pattern}')

    def reload_trial(boot):
        reached('authenticated maintenance ready')
        reached('live driver calibration subscribed')
        expected = 1 if ram_probe else boot
        reached(rf'probe usb_probe = 0x{expected}[0-9a-f]{{14}}\b')
        reached('live USB probe ready:')
        request('ping', signing=key)
        if boot == 1:
            request('patch', path, revision, status='BadSignature')
            request('patch', '/drivers/usb_probe/driver.toml', revision, signing=key, status='BadPayload')
            reached('not the selected driver source')
            for update in (revision, invalid, bad_abi):
                accepted = update == revision
                request('patch', path, update, signing=key, status='Ok' if accepted else 'BadPayload')
                reached('remove usb_probe = 0x1' if accepted else 'remove usb_probe = 0x2')
                reached('unloaded usb_probe')
                reached(r'probe usb_probe = 0x2[0-9a-f]{14}\b')
                reached('installed /drivers/usb_probe/src/lib.rs' if accepted else 'patch refused:')
        request('console', work / 'console', signing=key)
        if b'live USB probe ready:' not in (work / 'console').read_bytes():
            raise RuntimeError('missing probe record in the remote console')
        if b'kernel console retained' not in (work / 'console').read_bytes():
            raise RuntimeError('the service image took the display away from the kernel')
        request('reboot', signing=key)

    def recovery_trial():
        request('ping', status='BadSignature')
        request('reboot', status='BadSignature')
        if not paired:
            # Even without a key, the watchdog must return control to the firmware.
            return
        request('reboot', signing=wrong, status='BadSignature')
        request('console', work / 'console', signing=key)
        log = (work / 'console').read_bytes()
        if b'authenticated maintenance ready' not in log or b'[r8125]' not in log:
            raise RuntimeError('missing Realtek or paired responder startup record')
        request('kexec', kernel, '--dry-run', signing=key)
        request('kexec', kernel, signing=key)
        if 'epoch=1 ' not in request('ping', signing=key):
            raise RuntimeError('no reply from the replacement kernel')
        request('reboot', signing=key)

    for boot in ((1, 2) if resident else (1,)):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        command = [tool, '--kernel', kernel, '--cpus', '4', '--expect-reboot', '--udp-fwd', f'{port}:9000']
        if resident:
            command.extend(['--initrd', resident, '--mem-mb', '1536', '--mock-xhci', '--timeout', '150'])
            if ram_probe:
                command.extend(['--ram-store', disk, '--baremetal-sim', '--mock-r8125'])
            else:
                command.extend(['--disk', disk])
        else:
            command.extend(['--mem-mb', '512', '--baremetal-sim', '--no-serial', '--mock-r8125',
                            '--ram-store', disk, '--watchdog-secs', '15' if paired else '3', '--timeout', '35'])
        with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors='replace') as vm:
            try:
                reached(f'udp 127[.]0[.]0[.]1:{port} -> guest port 9000')
                if resident:
                    reload_trial(boot)
                else:
                    recovery_trial()
                reached('guest hardware reboot')
                vm.communicate(timeout=12)
                if vm.returncode != 0:
                    raise RuntimeError('guest did not reset')
            finally:
                if vm.poll() is None:
                    vm.terminate()
                    print(vm.communicate(timeout=5)[0], end='', flush=True)
        if resident:
            expected = (probe / 'src/lib.rs') if ram_probe else revision
            if store('get', disk, path) != expected.read_bytes():
                raise RuntimeError('unexpected driver contents on the backing store')


if __name__ == '__main__':
    ram_probe = sys.argv[-1] == '--ram-probe'
    tool, kernel, *extra = [Path(arg).resolve() for arg in sys.argv[1:-1 if ram_probe else None]]
    for paired in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            trial(tool, kernel, Path(tmp), paired)
    print('PASS maintenance with serial disabled: key refusal, watchdog, console, kexec, signed reset')
    if extra:
        with tempfile.TemporaryDirectory() as tmp:
            trial(tool, kernel, Path(tmp), True, *extra, ram_probe=ram_probe)
        print('PASS live driver replacement, rollback after compile and ABI failures,',
              'RAM reset' if ram_probe else 'warm restore')
