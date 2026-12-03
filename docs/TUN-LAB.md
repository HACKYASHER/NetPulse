# NetPulse Windows TUN lab

[Читать по-русски](ru/TUN-LAB.md)

Use an isolated Windows x64 guest with a restorable snapshot. The kit contains the matching NetPulse installer, native test executables and a PowerShell runner. The guest can run the tests directly from the extracted kit.

1. Extract the entire ZIP in the guest. Use `powershell -NoProfile -File .\Run-NetPulseTunLab.ps1 -List` to check the package and list the native tests without executing them.
2. Install NetPulse using the included setup, enable the TUN service during installation, then close the desktop client.
3. Open an elevated PowerShell session as the same Windows account that installed NetPulse. Run `powershell -NoProfile -File .\Run-NetPulseTunLab.ps1`. Preflight checks the service and engine hashes, the service owner, both loopback families and the absence of an active TUN or a recovery journal.
4. Run `powershell -NoProfile -File .\Run-NetPulseTunLab.ps1 -RunInDisposableWindows`. The cases run sequentially and the runner writes `lab-result-*.json` next to the script. Add `-WfpOnly` to preflight and execution to run the six standalone WFP cases without installing the TUN service.

The WFP cases cover IPv4 and IPv6 matching by executable name, including Cyrillic names, similar names and the same name in different directories. They compare the include and exclude modes, verify the priority of DNS and FakeIP blocks on dedicated local test ports, and check inbound UDP and persistent blocks that outlive temporary permits. The two service cases compare ordinary IPv4-only and dual-stack TUN and verify protected server replacement, rollback and explicit recovery. A failed case stops the run. Restore the disposable snapshot after a failed or interrupted run before repeating it.

The kit exercises owned loopback endpoints. Release acceptance still requires capturing actual traffic on a separate interface during disconnects, network changes and core or service crashes.
