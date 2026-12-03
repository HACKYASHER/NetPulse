"""Verify installer update/repair/uninstall using a separate test namespace.
The generated installer script is used with faster test compression, scoped registry/shortcut
names, isolated lock checks and disabled service hooks. No live service changes.
"""
from pathlib import Path
import argparse,csv,hashlib,importlib.util,json,os,shutil,subprocess,time,uuid,winreg,zipfile
ROOT=Path(__file__).resolve().parents[1]
def exists(key):
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER,key):return True
    except FileNotFoundError:return False

def digest(path):
    with path.open('rb') as file:
        return hashlib.file_digest(file, 'sha256').hexdigest()

def prepare_upgrade(output, install, archive, fixture_exe):
    publication = json.loads((ROOT/'release/PUBLICATION-1.0.10.json').read_text(encoding='utf-8'))
    asset = next(asset for asset in publication['assets'] if asset['name'] == 'NetPulse-Portable.zip')
    assert archive.stat().st_size == asset['size'] and digest(archive) == asset['sha256']
    with zipfile.ZipFile(archive) as previous_release:
        previous_release.extractall(output/'previous-release')
    shutil.copytree(output/'previous-release/NetPulse', install)
    sid_csv = subprocess.check_output(['whoami.exe', '/user', '/fo', 'csv', '/nh'], text=True)
    sid = next(csv.reader(line for line in sid_csv.splitlines() if line.strip()))[1]
    assert sid.startswith('S-1-') and all(part.isdecimal() for part in sid.split('-')[1:])
    profile = install/'data'/sid
    subprocess.run([str(fixture_exe), str(profile)], cwd=ROOT/'backend', check=True, capture_output=True)

    spec = importlib.util.spec_from_file_location('ipc', ROOT/'scripts/test-ipc.py')
    ipc = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(ipc)

    def snapshot(version, *, configure=False):
        host = ipc.Host(profile, executable=install/'netpulsed.exe', cwd=output)
        try:
            deadline = time.monotonic() + 40
            while True:
                boot = host.call('bootstrap')
                if not boot['runtime_preparing']:
                    break
                assert time.monotonic() < deadline
                time.sleep(0.1)
            assert boot['app_version'] == version
            assert boot['engine_ready'] and boot['xray_ready'] and not boot['snapshot']['engine_pid']
            if configure:
                preferences = boot['preferences']
                preferences.update(route_mode='whitelist', language='ru', theme='light', autostart=False)
                host.call('save_preferences', preferences=preferences)
                subscription, = boot['subscriptions']
                host.call('save_subscription', id=subscription['id'], name=subscription['name'],
                          interval_hours=72, protected=True, lock_configuration=True, lock_url=True)
                boot = host.call('bootstrap')
            backup = output/f'backup-{version}.npbackup'
            assert host.call('export_data', kind='backup', path=str(backup)) is True and backup.stat().st_size > 0
            assert b'example.invalid/subscription' not in backup.read_bytes()
            prefs = boot['preferences']
            retained = ('selected_profile', 'favorites', 'applications', 'bypass_domains', 'route_mode', 'language', 'theme')
            subscriptions = sorted(boot['subscriptions'], key=lambda subscription: subscription['id'])
            profiles = sorted(boot['profiles'], key=lambda profile: profile['id'])
            assert len(profiles) == 6 and len(subscriptions) == 1
            assert subscriptions[0]['config_locked'] and subscriptions[0]['url_locked']
            assert subscriptions[0]['interval_hours'] == 72
            assert all(p['subscription_id'] == subscriptions[0]['id'] for p in profiles)
            return {key: prefs[key] for key in retained}, subscriptions, profiles
        finally:
            host.close()

    before = snapshot('1.0.10', configure=True)
    files = {path: digest(path) for path in (profile/'netpulse.db', profile/'routing-apps.json')}

    def verify_upgrade():
        assert all(digest(path) == old_digest for path, old_digest in files.items())
        assert snapshot('1.1.0') == before
        bundled = ('sing-box.exe', 'libcronet.dll', 'xray.exe')
        assert all(digest(profile/'engine'/name) == digest(install/'cores'/name) for name in bundled)
        return {'previous_version':'1.0.10', 'candidate_version':'1.1.0', 'previous_archive_sha256':asset['sha256'],
                'profiles':6, 'subscriptions':1, 'data_preserved':True, 'encrypted_backup_exported':True,
                'bundled_engines_activated':True}

    return verify_upgrade

def main():
    parser=argparse.ArgumentParser();parser.add_argument('--prepared-test',type=Path)
    parser.add_argument('--upgrade-archive', type=Path)
    parser.add_argument('--upgrade-fixture-exe', type=Path)
    options=parser.parse_args()
    if bool(options.upgrade_archive) != bool(options.upgrade_fixture_exe):
        parser.error('Pass both --upgrade-archive and --upgrade-fixture-exe')
    token=options.prepared_test.name if options.prepared_test else 'NetPulseInstallTest'+uuid.uuid4().hex
    assert token.startswith('NetPulseInstallTest') and len(token)==51
    output=(options.prepared_test or ROOT/'.build'/token).resolve()
    assert output.resolve().is_relative_to((ROOT/'.build').resolve())
    output.mkdir(exist_ok=bool(options.prepared_test));install=output/'Выбранная папка NetPulse';data=output/'data';data.mkdir(exist_ok=bool(options.prepared_test))
    payload=output/'payload'
    if not payload.exists():shutil.copytree(ROOT/'release/NetPulse',payload)
    source=(ROOT/'.build/installer.nsi').read_text(encoding='utf-8-sig')
    escaped_install=str(install).replace('$','$$').replace('"','$\\"')
    escaped_default=str(output/'unselected-default').replace('$','$$').replace('"','$\\"')
    source=source.replace('InstallDir "$PROGRAMFILES64\\NetPulse"','InstallDir "'+escaped_default+'"')
    # Two barriers: even a malformed /D can only select a scoped default, and
    # .onInit aborts unless /D selected the exact expected test directory.
    source=source.replace('Function .onInit\n','Function .onInit\n  StrCmp $INSTDIR "'+escaped_install+'" test_directory_ok\n  SetErrorLevel 98\n  Abort\n  test_directory_ok:\n')
    source=source.replace('NetPulseQt',token).replace('NetPulse Qt',token).replace('$DESKTOP\\NetPulse.lnk','$DESKTOP\\'+token+'.lnk').replace('$SMPROGRAMS\\NetPulse\\','$SMPROGRAMS\\'+token+'\\').replace('$SMPROGRAMS\\NetPulse"','$SMPROGRAMS\\'+token+'"')
    source=source.replace('OutFile "'+str(ROOT/'release/NetPulse-Setup.exe')+'"','OutFile "'+str(output/'Setup.exe')+'"')
    source=source.replace(str(ROOT/'release/NetPulse'),str(payload))
    source=source.replace("--installer-check'", '--installer-check --data-dir "'+str(data)+'"'+"'")
    source=source.replace('  nsExec::ExecToStack \'"$INSTDIR\\netpulsed.exe" --installer-service-remove\'','  Push ""\n  Push 0')
    # The install hook remains unreachable with /NOSERVICE; also stub it as a
    # second barrier so a test cannot launch Windows elevation accidentally.
    source=source.replace('  nsExec::ExecToStack \'"$INSTDIR\\netpulsed.exe" --installer-service-install\'','  ${GetOptions} $R0 "/STUBSERVICE=" $0\n  Push "simulated service result"\n  Push $0')
    source=source.replace('  nsExec::ExecToStack \'"$PLUGINSDIR\\netpulsed.exe" --installer-check-client\'', '  Push ""\n  Push 0')
    assert '--installer-check-client' not in source
    assert '--installer-service-' not in source
    source=source.replace('  nsExec::ExecToStack \'"$INSTDIR\\netpulsed.exe" --installer-cleanup-previous\'', '  Push ""\n  Push 0')
    assert '--installer-cleanup-previous' not in source
    source=source.replace('RequestExecutionLevel admin','RequestExecutionLevel user').replace('HKLM','HKCU')
    source=source.replace('  nsExec::ExecToStack \'"$PLUGINSDIR\\netpulsed.exe" --installer-prepare-layout "$INSTDIR"\'', '  Push ""\n  Push 0')
    assert '--installer-prepare-layout' not in source
    source=source.replace('  nsExec::ExecToStack \'"$PLUGINSDIR\\netpulsed.exe" --installer-finalize-layout "$INSTDIR"\'', '  Push ""\n  Push 0')
    assert '--installer-finalize-layout' not in source
    source=source.replace('  nsExec::ExecToStack \'"$PLUGINSDIR\\netpulsed.exe" --installer-cache "$INSTDIR" "$EXEPATH"\'', '  CopyFiles /SILENT "$EXEPATH" "$INSTDIR\\NetPulse-Maintenance.exe"\n  Push ""\n  Push 0')
    assert '--installer-cache' not in source
    source=source.replace('  nsExec::ExecToStack \'"$PLUGINSDIR\\netpulsed.exe" --installer-check-location "$INSTDIR"\'', '  Push ""\n  Push 0')
    source=source.replace('  files_protected:\n','  files_protected:\n  WriteRegStr HKCU "Software\\'+token+'" "InstallDir" "$INSTDIR"\n')
    assert '--installer-check-location' not in source
    source=source.replace('  DeleteRegKey HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\'+token+'"\n  DeleteRegKey HKCU "Software\\'+token+'"\nSectionEnd', 'SectionEnd')
    source=source.replace('SetCompressor /SOLID lzma\nSetCompressorDictSize 32','SetCompressor zlib')
    script=output/'installer.nsi'
    if options.prepared_test:
        assert script.read_text(encoding='utf-8-sig')==source and (output/'Setup.exe').is_file()
    else:
        script.write_text(source,encoding='utf-8-sig')
        subprocess.run([os.environ.get('NSIS_EXE',str(ROOT.parent/'ONE/.local/tools/nsis-3.13/makensis.exe')),'/V2',str(script)],check=True,timeout=600)
    key='Software\\'+token;uninstall='Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\'+token
    assert not exists(key) and not exists(uninstall)
    verify_upgrade = None
    if options.upgrade_archive:
        verify_upgrade = prepare_upgrade(output, install, options.upgrade_archive.resolve(), options.upgrade_fixture_exe.resolve())
    # NSIS /D must be last and unquoted, including paths with spaces:
    # https://nsis.sourceforge.io/Docs/Chapter3.html#installerusage
    def install_command(*flags):
        return subprocess.list2cmdline([str(output/'Setup.exe'),*flags])+' /D='+str(install)
    command=install_command('/S','/NOSERVICE')
    subprocess.run(command,check=True,timeout=180,creationflags=0x08000000)
    upgrade_result = verify_upgrade() if verify_upgrade else None
    if upgrade_result:
        print(json.dumps(upgrade_result), flush=True)
    for name in ['NetPulse.exe','netpulsed.exe','NetPulseService.exe','cores/sing-box.exe','cores/libcronet.dll','cores/xray.exe',
                 'THIRD-PARTY.md','licenses/NETPULSE-V2-NOTICE.md']:
        assert hashlib.sha256((install/name).read_bytes()).digest()==hashlib.sha256((payload/name).read_bytes()).digest()
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER,uninstall) as handle:
        assert winreg.QueryValueEx(handle,'DisplayName')[0]=='NetPulse'
        assert winreg.QueryValueEx(handle,'ModifyPath')[0]=='"'+str(install/'NetPulse-Maintenance.exe')+'"'
    inside=install/'data/fixture';inside.mkdir(parents=True);inside_sentinel=inside/'settings.txt';inside_sentinel.write_text('preserve personal data');sentinel=data/'settings-sentinel.txt';sentinel.write_text('keep',encoding='ascii')
    (install/'netpulsed.exe').write_bytes(b'damaged test controller')
    subprocess.run(command,check=True,timeout=180,creationflags=0x08000000)
    assert sentinel.read_text()=='keep'
    assert hashlib.sha256((install/'netpulsed.exe').read_bytes()).digest()==hashlib.sha256((payload/'netpulsed.exe').read_bytes()).digest()
    failures=[]
    for code,expected_exit in [(20,20),(21,21),(22,22),(23,23),(24,24),(30,30),(1,1),("error",29),("timeout",29)]:
        simulated=subprocess.run(install_command('/S','/STUBSERVICE='+str(code)),timeout=180,creationflags=0x08000000)
        assert simulated.returncode==expected_exit,(code,simulated.returncode)
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER,key) as handle:
            assert winreg.QueryValueEx(handle,'TunService')[0]=='not-installed'
            assert winreg.QueryValueEx(handle,'TunServiceError')[0]==str(code)
        assert sentinel.read_text()=='keep';failures.append(code)
    simulated=subprocess.run(install_command('/S','/STUBSERVICE=0'),timeout=180,creationflags=0x08000000)
    assert simulated.returncode==0
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER,key) as handle:
        assert winreg.QueryValueEx(handle,'TunService')[0]=='installed'
        try:winreg.QueryValueEx(handle,'TunServiceError');raise AssertionError('old failure was not cleared')
        except FileNotFoundError:pass
    subprocess.run([str(install/'NetPulse.exe'),'--smoke-test',str(output/'smoke')],check=True,timeout=85,creationflags=0x08000000)
    result=json.loads((output/'smoke/result.json').read_text());assert result['qml_issues']==0
    subprocess.run([str(install/'Uninstall.exe'),'/S'],check=True,timeout=180,creationflags=0x08000000)
    until=time.monotonic()+45
    while time.monotonic()<until and (exists(uninstall) or (install/'NetPulse.exe').exists()):time.sleep(.25)
    assert exists(key) and not exists(uninstall) and not (install/'NetPulse.exe').exists()
    assert sentinel.read_text()=='keep' and inside_sentinel.read_text()=='preserve personal data'
    subprocess.run(command,check=True,timeout=180,creationflags=0x08000000)
    assert (install/'NetPulse.exe').is_file() and inside_sentinel.read_text()=='preserve personal data'
    subprocess.run([str(install/'Uninstall.exe'),'/S'],check=True,timeout=180,creationflags=0x08000000)
    until=time.monotonic()+45
    while time.monotonic()<until and (exists(uninstall) or (install/'NetPulse.exe').exists()):time.sleep(.25)
    assert exists(key) and not exists(uninstall) and not (install/'NetPulse.exe').exists()
    assert inside_sentinel.read_text()=='preserve personal data'
    # Remove only this test's retained identity; production uninstall retains it.
    winreg.DeleteKey(winreg.HKEY_CURRENT_USER,key)
    report={'result':'passed','install':True,'update_repair':True,'uninstall':True,'reinstall_with_retained_data':True,'data_preserved':True,'in_root_data_preserved':True,'layout_helper_stubbed':True,'uninstall_entry_removed':True,'profile_identity_retained':True,'test_registry_cleaned':True,'installed_ui':result,'simulated_service_failure_codes':failures,'simulated_success_clears_error':True,'tun_service_installed':False,'global_network_changed':False,'verification_namespace':token}
    if upgrade_result:
        report['official_previous_release_upgrade'] = upgrade_result
    (ROOT/'.build/installer-result.json').write_text(json.dumps(report,indent=2),encoding='utf-8');print(json.dumps(report,indent=2))
if __name__=='__main__':main()
