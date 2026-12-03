"""Verify the generated portable ZIP with no changes to Windows networking."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import time
import uuid
import zipfile


ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('ipc', ROOT / 'scripts/test-ipc.py')
ipc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ipc)


def main():
    fixture = ROOT / '.build' / f'portable-test-{uuid.uuid4().hex}'
    unpacked = fixture / 'Распакованный клиент'
    unpacked.mkdir(parents=True)
    with zipfile.ZipFile(ROOT / 'release/NetPulse-Portable.zip') as archive:
        names = set(archive.namelist())
        assert {'NetPulse/portable.flag', 'NetPulse/qt6.conf', 'NetPulse/platforms/qwindows.dll'} <= names
        assert 'NetPulse/installation-files.txt' not in names
        assert not any(name.startswith('NetPulse/data/') for name in names)
        for notice in ('THIRD-PARTY.md', 'licenses/NETPULSE-V2-NOTICE.md'):
            assert archive.read('NetPulse/' + notice) == (ROOT / notice).read_bytes()
        archive.extractall(unpacked)
    app = unpacked / 'NetPulse'

    local = fixture / 'LocalAppData'
    legacy = local / 'NetPulseQt' / 'netpulse.db'
    legacy.parent.mkdir(parents=True)
    legacy.write_bytes(b'Old profile must stay untouched')
    old_program = local / 'Programs' / 'NetPulse' / 'netpulsed.exe'
    old_program.parent.mkdir(parents=True)
    old_program.write_bytes(b'Old program must stay untouched')

    env = dict(os.environ)
    env['PATH'] = os.pathsep.join([str(Path(env['WINDIR']) / 'System32'), env['WINDIR']])
    env['LOCALAPPDATA'] = str(local)
    env.pop('QTDIR', None)
    for key in ('QT_PLUGIN_PATH', 'QT_QPA_PLATFORM_PLUGIN_PATH', 'QML_IMPORT_PATH', 'QML2_IMPORT_PATH'):
        env[key] = str(fixture / 'Missing Qt SDK')

    def run(exe, *args, timeout=60):
        result = subprocess.run([str(app / exe), *map(str, args)], cwd=fixture, env=env,
                                capture_output=True, timeout=timeout, creationflags=0x08000000)
        assert result.returncode == 0, (exe, args, result.returncode, result.stdout, result.stderr)
        return result.stdout

    def profile_directory():
        assert json.loads(run('netpulsed.exe', '--profile-paths'))['sources'] == []
        profile = Path(json.loads(run('netpulsed.exe', '--resolve-data'))['directory'])
        assert profile.parent.resolve() == (app / 'data').resolve()
        return profile

    def open_profile(profile):
        host = ipc.Host(profile, executable=app / 'netpulsed.exe', cwd=fixture, env=env)
        try:
            deadline = time.monotonic() + 40
            while True:
                boot = host.call('bootstrap')
                if not boot['runtime_preparing']:
                    break
                assert time.monotonic() < deadline, 'Portable cores did not finish preparing'
                time.sleep(0.1)
            assert boot['portable'] and boot['engine_ready'] and boot['xray_ready']
            assert not boot['service']['installed'] and not boot['snapshot']['engine_pid']
            for name in ('sing-box.exe', 'libcronet.dll', 'xray.exe'):
                with (profile / 'engine' / name).open('rb') as active, (app / 'cores' / name).open('rb') as bundled:
                    assert hashlib.file_digest(active, 'sha256').digest() == hashlib.file_digest(bundled, 'sha256').digest()
            return host, boot
        except BaseException:
            host.close()
            raise

    profile = profile_directory()
    run('NetPulse.exe', '--startup-check')
    host, boot = open_profile(profile)
    try:
        assert not boot['profiles']
        imported = host.call('import_text', text='socks5://127.0.0.1:1080#Portable-fixture')
        assert imported['imported'] == 1
    finally:
        host.close()

    moved = fixture / 'Перенесённый клиент'
    assert app.resolve().is_relative_to(fixture.resolve())
    assert moved.resolve().parent == fixture.resolve()
    app.rename(moved)
    app = moved
    profile = profile_directory()
    run('NetPulse.exe', '--startup-check')
    host, boot = open_profile(profile)
    try:
        assert [p['name'] for p in boot['profiles']] == ['Portable-fixture']
    finally:
        host.close()

    output = fixture / 'ui'
    run('NetPulse.exe', '--smoke-test', output, timeout=100)
    report = json.loads((output / 'result.json').read_text(encoding='utf-8'))
    assert report['result'] == 'passed' and report['pages'] == 9 and report['qml_issues'] == 0
    assert legacy.read_bytes() == b'Old profile must stay untouched'
    assert old_program.read_bytes() == b'Old program must stay untouched'
    print('Portable ZIP: local profile, bundled engines and Qt UI verified before and after the move.')


if __name__ == '__main__':
    main()
