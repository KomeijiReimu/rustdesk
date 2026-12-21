param([Parameter(Mandatory)][string]$Installer)

$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'This check requires a disposable GitHub-hosted Windows runner'
}

function Get-RustDeskService {
    Get-CimInstance Win32_Service -Filter "Name = 'RustDesk'"
}

$packer = (Resolve-Path -LiteralPath $Installer).Path
$portable = Join-Path $env:LOCALAPPDATA 'RustDesk\rustdesk.exe'
$installed = Join-Path $env:ProgramFiles 'RustDesk'
$exe = Join-Path $installed 'rustdesk.exe'
if ((Get-RustDeskService) -or (Test-Path $installed) -or (Test-Path (Split-Path $portable))) {
    throw 'Expected a clean runner before installation'
}

# Block both the extracted and installed processes before either can start. Leave
# these rules in place until the VM is discarded, even if installation fails.
foreach ($program in $packer, $portable, $exe) {
    foreach ($direction in 'Inbound', 'Outbound') {
        New-NetFirewallRule -DisplayName "QA isolation $direction $program" -Direction $direction `
            -Action Block -Profile Any -Program $program | Out-Null
    }
}
Set-NetFirewallProfile -Profile Domain,Private,Public -Enabled True
$profiles = Get-NetFirewallProfile -PolicyStore ActiveStore
if (!$profiles -or ($profiles | Where-Object { $_.Enabled -ne 'True' })) {
    throw 'Windows Firewall must be active before starting the installer'
}
foreach ($roaming in $env:APPDATA, "$env:windir\ServiceProfiles\LocalService\AppData\Roaming",
                     "$env:windir\System32\config\systemprofile\AppData\Roaming") {
    $config = Join-Path $roaming 'RustDesk\config'
    New-Item -ItemType Directory -Force -Path $config | Out-Null
    Set-Content -Path "$config\RustDesk2.toml" -Encoding ascii -Value @(
        '[options]', 'custom-rendezvous-server = "127.0.0.1"', 'direct-server = "N"'
    )
}

# The packer spawns the installer, which in turn starts long-lived processes.
# Wait for the packer itself, then for the final service (not --import-config).
$process = Start-Process $packer -ArgumentList '--silent-install printer=0 FIREWALLRULES=0' -PassThru
if (!$process.WaitForExit(60000) -or $process.ExitCode -ne 0) { throw 'EXE extraction failed' }
$deadline = (Get-Date).AddSeconds(120)
do {
    $service = Get-RustDeskService
    if ($service.State -eq 'Running' -and $service.PathName -eq "`"$exe`" --service") { break }
    Start-Sleep -Seconds 1
} while ((Get-Date) -lt $deadline)

Start-Sleep -Seconds 3
$service = Get-RustDeskService
if ($service.State -ne 'Running' -or $service.StartMode -ne 'Auto' -or
    $service.PathName -ne "`"$exe`" --service") {
    throw 'Expected a running automatic RustDesk service using the installed executable'
}
foreach ($file in 'rustdesk.exe', 'librustdesk.dll', 'WindowInjection.dll') {
    $expected = Get-FileHash -Algorithm SHA256 -LiteralPath "./rustdesk/$file"
    $actual = Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $installed $file)
    if ($actual.Hash -ne $expected.Hash) { throw "Installed payload mismatch: $file" }
}
Write-Host 'Verified EXE installation, automatic service and installed DLLs'
Start-Process $exe -ArgumentList '--uninstall'
$deadline = (Get-Date).AddSeconds(60)
while ((Get-RustDeskService) -and (Get-Date) -lt $deadline) { Start-Sleep -Seconds 1 }
if (Get-RustDeskService) { throw 'Service still present after uninstall' }
