[CmdletBinding(DefaultParameterSetName = 'Preflight')]
param(
    [Parameter(Mandatory, ParameterSetName = 'List')]
    [switch]$List,

    [Parameter(Mandatory, ParameterSetName = 'Run')]
    [switch]$RunInDisposableWindows,

    [Parameter(ParameterSetName = 'Preflight')]
    [Parameter(ParameterSetName = 'Run')]
    [switch]$WfpOnly
)

$ErrorActionPreference = 'Stop'
$manifest = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'manifest.json') -Raw | ConvertFrom-Json
if ($manifest.schema -ne 1 -or $manifest.version -notmatch '^\d+\.\d+\.\d+$' -or -not $manifest.cases.Count) {
    throw 'Invalid NetPulse lab manifest.'
}

$assets = @{}
foreach ($file in $manifest.files.PSObject.Properties) {
    if ($file.Name -notmatch '^[A-Za-z0-9._/@+-]+$' -or $file.Name.StartsWith('/') -or ($file.Name -split '/') -contains '..') {
        throw "Unsafe kit file name: $($file.Name)"
    }
    $item = Get-Item -LiteralPath (Join-Path $PSScriptRoot $file.Name)
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash -ne $file.Value) {
        throw "Kit file does not match the manifest: $($file.Name)"
    }
    $assets[$file.Name] = $item.FullName
}

foreach ($case in $manifest.cases) {
    if ($case.name -notmatch '^[A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)*$' -or
        $case.binary -notmatch '^bin/[A-Za-z0-9_]+\.exe$' -or -not $assets.ContainsKey($case.binary) -or
        $case.group -notin @('wfp', 'tun')) {
        throw 'Invalid test case in the kit manifest.'
    }
}

function Invoke-LabBinary($Binary, $Arguments, [switch]$Execute) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $assets[$Binary]
    $info.Arguments = $Arguments
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = $PSScriptRoot
    $info.EnvironmentVariables['PATH'] = (Join-Path $PSScriptRoot 'bin') + ';' + $env:PATH
    $info.EnvironmentVariables.Remove('NETPULSE_DISPOSABLE_WFP_LAB')
    if ($Execute) { $info.EnvironmentVariables['NETPULSE_DISPOSABLE_WFP_LAB'] = '1' }

    $process = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(240000)) {
            $process.Kill()
            throw 'Test timed out. Restore the disposable Windows snapshot before trying again.'
        }
        [pscustomobject]@{
            ExitCode = $process.ExitCode
            Stdout = $stdout.GetAwaiter().GetResult()
            Stderr = $stderr.GetAwaiter().GetResult()
        }
    } finally {
        $process.Dispose()
    }
}

function Get-TestAdapter {
    Get-NetAdapter -IncludeHidden | Where-Object { $_.Name -eq 'NetPulse' -and $_.Status -eq 'Up' }
}

function Assert-CleanTun($ServiceDirectory) {
    if (Get-TestAdapter) { throw 'A NetPulse TUN adapter is already up.' }
    if ($ServiceDirectory) {
        foreach ($name in @('wfp-recovery.json', 'owned-tun.json')) {
            if (Test-Path -LiteralPath (Join-Path $ServiceDirectory $name)) {
                throw "A previous NetPulse session left $name. Restore the disposable snapshot."
            }
        }
    }
}

function Test-LocalTcp([Net.IPAddress]$Address) {
    $listener = [Net.Sockets.TcpListener]::new($Address, 0)
    $client = [Net.Sockets.TcpClient]::new($Address.AddressFamily)
    $wait = $null
    try {
        $listener.Start()
        $pending = $client.BeginConnect($Address, $listener.LocalEndpoint.Port, $null, $null)
        $wait = $pending.AsyncWaitHandle
        if (-not $wait.WaitOne(2000)) { throw "Loopback TCP timed out at $Address." }
        $client.EndConnect($pending)
    } finally {
        $client.Dispose()
        $listener.Stop()
        if ($wait) { $wait.Dispose() }
    }
}

function Get-LabPreflight {
    $issues = [Collections.Generic.List[string]]::new()
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        $issues.Add('The lab tests require an elevated PowerShell session.')
    }
    if (Get-Process -Name 'NetPulse' -ErrorAction SilentlyContinue) {
        $issues.Add('Close the NetPulse desktop client in the disposable Windows installation.')
    }
    $serviceDirectory = $null
    try {
        $registryPath = 'HKLM:\SYSTEM\CurrentControlSet\Services\NetPulseCoreQt'
        if (Test-Path -LiteralPath $registryPath) {
            $image = (Get-ItemProperty -LiteralPath $registryPath -Name ImagePath).ImagePath.Trim().Trim('"')
            $service = Get-Item -LiteralPath $image
            $serviceDirectory = $service.DirectoryName
            if (-not $WfpOnly) {
                if ($service.Name -ne 'NetPulseService.exe' -or
                    (Get-FileHash -LiteralPath $service.FullName -Algorithm SHA256).Hash -ne $manifest.installed_service_sha256) {
                    $issues.Add('The installed TUN service does not match this kit installer.')
                }
                $owner = (Get-ItemProperty -LiteralPath (Join-Path $registryPath 'Parameters') -Name OwnerSid).OwnerSid
                if ($owner -ne $identity.User.Value) {
                    $issues.Add('Run as the Windows user who installed the TUN service.')
                }
                foreach ($core in $manifest.installed_core_sha256.PSObject.Properties) {
                    if ((Get-FileHash -LiteralPath (Join-Path $serviceDirectory $core.Name) -Algorithm SHA256).Hash -ne $core.Value) {
                        $issues.Add("The installed TUN component does not match: $($core.Name)")
                    }
                }
            }
        } elseif (-not $WfpOnly) {
            $issues.Add('Install the included NetPulse setup with the TUN service enabled.')
        }
    } catch { $issues.Add($_.Exception.Message) }

    try { Assert-CleanTun $serviceDirectory } catch { $issues.Add($_.Exception.Message) }
    foreach ($address in @([Net.IPAddress]::Loopback, [Net.IPAddress]::IPv6Loopback)) {
        try { Test-LocalTcp $address } catch { $issues.Add("TCP loopback $address failed. $($_.Exception.Message)") }
    }
    [pscustomobject]@{ Ready = $issues.Count -eq 0; Issues = $issues; ServiceDirectory = $serviceDirectory }
}

if ($List) {
    foreach ($group in ($manifest.cases | Group-Object binary)) {
        $listed = Invoke-LabBinary $group.Name '--ignored --list --format terse'
        if ($listed.ExitCode -ne 0) { throw "Could not enumerate $($group.Name). $($listed.Stderr)" }
        $lines = $listed.Stdout -split '\r?\n'
        foreach ($case in $group.Group) {
            if ($lines -cnotcontains "$($case.name): test") { throw "Test is missing: $($case.name)" }
        }
    }
    $manifest.cases | Select-Object group, name | Format-Table -AutoSize
    exit 0
}

$report = [ordered]@{
    Version = $manifest.version
    Scope = if ($WfpOnly) { 'wfp' } else { 'wfp_and_tun' }
    StartedAtUtc = [DateTime]::UtcNow.ToString('o')
    Status = 'preflight'
    Issues = @()
    Cases = [Collections.Generic.List[object]]::new()
}
$lock = $null
try {
    if ($RunInDisposableWindows) {
        $lockPath = Join-Path ([IO.Path]::GetTempPath()) 'NetPulse-TUN-Lab.lock'
        $lock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    }
    $preflight = Get-LabPreflight
    $report.Issues = $preflight.Issues.ToArray()
    if (-not $preflight.Ready) {
        $report.Status = 'blocked'
    } elseif ($RunInDisposableWindows) {
        $report.Status = 'passed'
        foreach ($case in $manifest.cases) {
            if ($WfpOnly -and $case.group -ne 'wfp') { continue }
            Assert-CleanTun $preflight.ServiceDirectory
            Write-Host "Running $($case.name)"
            $result = Invoke-LabBinary $case.binary "--ignored --exact $($case.name) --nocapture" -Execute
            $passed = $result.ExitCode -eq 0 -and $result.Stdout -match 'test result: ok\. 1 passed;'
            $report.Cases.Add([pscustomobject]@{
                Name = $case.name
                Passed = $passed
                ExitCode = $result.ExitCode
                Stdout = $result.Stdout
                Stderr = $result.Stderr
            })
            Assert-CleanTun $preflight.ServiceDirectory
            if (-not $passed) {
                $report.Status = 'failed'
                break
            }
        }
    }
} catch {
    $report.Status = 'failed'
    $report.Issues += $_.Exception.Message
} finally {
    if ($lock) { $lock.Dispose() }
}
$report.FinishedAtUtc = [DateTime]::UtcNow.ToString('o')
$json = $report | ConvertTo-Json -Depth 6
if ($RunInDisposableWindows) {
    $reportPath = Join-Path $PSScriptRoot ("lab-result-{0}.json" -f [Guid]::NewGuid().ToString('N'))
    $json | Set-Content -LiteralPath $reportPath -Encoding UTF8
    Write-Host "Report: $reportPath"
}
Write-Output $json
if ($report.Status -eq 'blocked') { exit 2 }
if ($report.Status -eq 'failed') { exit 1 }
