param([Parameter(Mandatory)][string]$Installer)

$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'This check requires a disposable GitHub-hosted Windows runner'
}

function Get-RustDeskService {
    Get-CimInstance Win32_Service -Filter "Name = 'RustDesk'"
}

$packer = (Resolve-Path -LiteralPath $Installer).Path
$legacy = Join-Path $env:LOCALAPPDATA 'RustDesk'
$portable = Join-Path $env:LOCALAPPDATA 'RustDesk-Portable\rustdesk'
$installed = Join-Path $env:ProgramFiles 'RustDesk'
$exe = Join-Path $installed 'rustdesk.exe'
if ((Get-RustDeskService) -or (Test-Path $installed) -or (Test-Path $legacy) -or
    (Test-Path (Split-Path $portable))) {
    throw 'Expected a clean runner before installation'
}

# Block both the extracted and installed processes before either can start. Leave
# these rules in place until the VM is discarded, even if installation fails.
$programs = @($packer)
foreach ($dir in $legacy, $portable, $installed) {
    $programs += "$dir\rustdesk.exe", "$dir\RuntimeBroker_rustdesk.exe"
}
Set-NetFirewallProfile -Profile Domain,Private,Public -Enabled True
foreach ($program in $programs) {
    foreach ($direction in 'Inbound', 'Outbound') {
        $rule = New-NetFirewallRule -DisplayName "QA isolation $direction $program" -Direction $direction `
            -Action Block -Profile Any -Program $program -Enabled True
        $active = Get-NetFirewallRule -Name $rule.Name -PolicyStore ActiveStore
        if ($active.Enabled -ne 'True' -or $active.Action -ne 'Block' -or $active.Direction -ne $direction) {
            throw "Inactive $direction isolation rule; check Windows Firewall policy"
        }
    }
}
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

# Flutter stores one fit-mode byte followed by a JPEG. Use only synthetic pixels.
$picture = Join-Path $legacy 'privacy-screen.bin'
New-Item -ItemType Directory -Path $legacy | Out-Null
Add-Type -AssemblyName System.Drawing
$bitmap = [Drawing.Bitmap]::new(8, 8)
$stream = [IO.MemoryStream]::new()
try {
    $bitmap.Save($stream, [Drawing.Imaging.ImageFormat]::Jpeg)
    [IO.File]::WriteAllBytes($picture, [byte[]](@(1) + $stream.ToArray()))
} finally {
    $stream.Dispose()
    $bitmap.Dispose()
}
$pictureHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $picture).Hash

function Assert-PrivacyPicture($Stage) {
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $picture).Hash -ne $pictureHash) {
        throw "$Stage changed the local privacy picture"
    }
    foreach ($dir in $portable, $installed) {
        if ((Test-Path -LiteralPath $dir) -and
            (Get-ChildItem -LiteralPath $dir -Filter 'privacy-screen.bin' -Recurse -Force)) {
            throw "$Stage copied the local privacy picture into the payload"
        }
    }
}

try {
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
        foreach ($dir in $portable, $installed) {
            $actual = Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $dir $file)
            if ($actual.Hash -ne $expected.Hash) { throw "Payload mismatch: $file" }
        }
    }
    Assert-PrivacyPicture 'Install'
    Write-Host 'Verified EXE installation, automatic service, payload and privacy picture preservation'
} finally {
    if (Test-Path -LiteralPath $exe -PathType Leaf) { Start-Process $exe -ArgumentList '--uninstall' }
    $deadline = (Get-Date).AddSeconds(90)
    while ((Get-RustDeskService) -or (Test-Path -LiteralPath $installed)) {
        if ((Get-Date) -ge $deadline) { throw 'Service or installation directory still present after uninstall' }
        Start-Sleep -Seconds 1
    }
    Assert-PrivacyPicture 'Uninstall'
    Write-Host 'Verified privacy picture preservation after uninstall'
}
