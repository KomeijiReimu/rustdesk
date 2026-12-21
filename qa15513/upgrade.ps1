param(
    [Parameter(Mandatory)][string]$PreviousInstaller,
    [Parameter(Mandatory)][string]$CandidateInstaller,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$RendererSha256
)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ARCH -ne 'X64' -or
    $env:ImageOS -ne 'win22' -or ![Environment]::Is64BitProcess) {
    throw 'Requires a disposable GitHub-hosted windows-2022 x64 job'
}

function Get-LocalInstaller([string]$Path) {
    $full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
    if ($full -notmatch '^[A-Z]:\\.+\.exe$' -or [IO.DriveInfo]::new($full.Substring(0, 3)).DriveType -ne 'Fixed' -or
        !(Test-Path -LiteralPath $full -PathType Leaf)) { throw 'Supply two local, verified x64 EXE files' }
    return $full
}

function Get-RustDeskService {
    Get-CimInstance Win32_Service -Filter "Name = 'RustDesk'"
}

$previous = Get-LocalInstaller $PreviousInstaller
$candidate = Get-LocalInstaller $CandidateInstaller
$legacy = Join-Path $env:LOCALAPPDATA 'RustDesk'
$portable = Join-Path $env:LOCALAPPDATA 'RustDesk-Portable\rustdesk'
$picture = Join-Path $legacy 'privacy-screen.bin'
$installed = Join-Path $env:ProgramFiles 'RustDesk'
$exe = Join-Path $installed 'rustdesk.exe'
$baseline = $legacy
# The -11 CI artifact is already unpacked; use its complete directory in place.
if ((Split-Path $previous -Leaf) -eq 'rustdesk.exe') {
    $baseline = Split-Path $previous -Parent
    if (!(Test-Path -LiteralPath "$baseline\librustdesk.dll" -PathType Leaf)) {
        throw 'For an unpacked baseline, supply rustdesk.exe beside its original DLLs'
    }
}
$registration = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustDesk'
$programMenu = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs'
function Get-InstallRemnants {
    if (Get-RustDeskService) { 'service' }
    if (Test-Path -LiteralPath $registration) { 'uninstall registration' }
    if (Test-Path -LiteralPath $installed) { 'installation directory' }
    if (Test-Path -LiteralPath "$programMenu\RustDesk") { 'Start menu folder' }
    if (Test-Path -LiteralPath "$programMenu\Startup\RustDesk Tray.lnk") { 'startup shortcut' }
    if (Test-Path -LiteralPath "$env:PUBLIC\Desktop\RustDesk.lnk") { 'public desktop shortcut' }
}
if ($previous -eq $candidate -or (Get-InstallRemnants) -or (Test-Path $legacy) -or
    (Test-Path (Split-Path $portable)) -or (Get-Process rustdesk -ErrorAction SilentlyContinue)) {
    throw 'Use distinct installers and a fresh job without RustDesk'
}

# Keep isolation through uninstall (including on failure), until the VM is discarded.
$programs = @($previous, $candidate)
if ($baseline -ne $legacy) { $programs += "$baseline\RuntimeBroker_rustdesk.exe" }
foreach ($dir in $legacy, $portable, $installed) {
    $programs += "$dir\rustdesk.exe", "$dir\RuntimeBroker_rustdesk.exe"
}
Set-NetFirewallProfile -Profile Domain,Private,Public -Enabled True
foreach ($program in $programs) {
    foreach ($direction in 'Inbound', 'Outbound') {
        $rule = New-NetFirewallRule -DisplayName "QA 15513 $direction" -Direction $direction `
            -Action Block -Profile Any -Program $program -Enabled True
        $active = Get-NetFirewallRule -Name $rule.Name -PolicyStore ActiveStore
        if ($active.Enabled -ne 'True' -or $active.Action -ne 'Block' -or $active.Direction -ne $direction) {
            throw "Inactive $direction isolation rule; check Windows Firewall policy"
        }
    }
}
$profiles = Get-NetFirewallProfile -PolicyStore ActiveStore
if ($profiles.Count -ne 3 -or ($profiles | Where-Object { $_.Enabled -ne 'True' })) {
    throw 'All three Windows Firewall profiles must be enabled'
}
foreach ($roaming in $env:APPDATA, "$env:windir\ServiceProfiles\LocalService\AppData\Roaming",
                     "$env:windir\System32\config\systemprofile\AppData\Roaming") {
    $config = Join-Path $roaming 'RustDesk\config'
    if (Test-Path $config) { throw 'Expected no pre-existing RustDesk configuration' }
    New-Item -ItemType Directory -Path $config -Force | Out-Null
    Set-Content -LiteralPath "$config\RustDesk2.toml" -Encoding ascii -Value @(
        '[options]', 'custom-rendezvous-server = "127.0.0.1"', 'direct-server = "N"', 'enable-lan-discovery = "N"'
    )
}

function Invoke-Package($Package, $Arguments, $Stage, $OldProcess) {
    Write-Host "$Stage started"
    $launchedAt = Get-Date
    $launcher = Start-Process -FilePath $Package -ArgumentList $Arguments -PassThru
    if (!$launcher.WaitForExit(120000) -or $launcher.ExitCode -ne 0) { throw "$Stage launcher failed or timed out" }

    # The packer spawns the installer. Ignore --import-config, wait for the child
    # to finish and require the same final SCM process across two observations.
    $deadline = (Get-Date).AddSeconds(120)
    $stable = $null
    do {
        $service = Get-RustDeskService
        $running = Get-CimInstance Win32_Process -Filter "Name = 'rustdesk.exe'"
        $oldAlive = $OldProcess -and ($running | Where-Object {
            $_.ProcessId -eq $OldProcess.ProcessId -and $_.CreationDate -eq $OldProcess.CreationDate
        })
        $current = $running | Where-Object { $_.ProcessId -eq $service.ProcessId -and $_.ExecutablePath -eq $exe }
        if (!$oldAlive -and $current -and $current.CreationDate -ge $launchedAt -and $service.State -eq 'Running' -and
            $service.StartMode -eq 'Auto' -and $service.PathName -eq "`"$exe`" --service" -and
            !($running | Where-Object { $_.ExecutablePath -in "$legacy\rustdesk.exe", "$portable\rustdesk.exe" })) {
            if ($stable.ProcessId -eq $current.ProcessId -and $stable.CreationDate -eq $current.CreationDate) {
                if (!(Test-Path -LiteralPath $registration)) { throw "$Stage missing uninstall registration" }
                $location = (Get-ItemProperty -LiteralPath $registration).InstallLocation
                if (!$location -or $location.TrimEnd('\') -ne $installed) { throw "$Stage has an unexpected InstallLocation" }
                return $current
            }
            $stable = $current
        } else { $stable = $null }
        Start-Sleep -Seconds 3
    } while ((Get-Date) -lt $deadline)
    if ($oldAlive) { throw 'Upgrade timed out: the original service process never exited' }
    throw "$Stage timed out: check installer exit and automatic service path, PID and state"
}

function Get-PayloadHash($File) {
    if (!(Test-Path -LiteralPath $File -PathType Leaf)) { throw "Missing payload: $(Split-Path $File -Leaf)" }
    (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash
}

function Assert-PrivacyPicture($Stage) {
    if ((Get-PayloadHash $picture) -ne $pictureHash) { throw "$Stage changed the local privacy picture" }
    foreach ($dir in $portable, $installed) {
        if ((Test-Path -LiteralPath $dir) -and
            (Get-ChildItem -LiteralPath $dir -Filter 'privacy-screen.bin' -Recurse -Force)) {
            throw "$Stage copied the local privacy picture into the payload"
        }
    }
}

function Invoke-AudioOption($Stage, [switch]$Set) {
    $info = [Diagnostics.ProcessStartInfo]::new($exe, '--option enable-audio')
    if ($Set) { $info.Arguments += ' N' }
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($info)
    try {
        # Drain both pipes concurrently, without logging either stream.
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $null = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(5000)) {
            $process.Kill()
            throw "$Stage local option command timed out"
        }
        if ($process.ExitCode -ne 0) { throw "$Stage local option command failed; check administrator privileges" }
        if (!$Set) { return ($stdout.Wait(1000) -and $stdout.Result.Trim() -ceq 'N') }
    } finally { $process.Dispose() }
}

function Assert-AudioDisabled($Stage) {
    $deadline = (Get-Date).AddSeconds(20)
    do {
        if (Invoke-AudioOption $Stage) { return }
        Start-Sleep -Seconds 1
    } while ((Get-Date) -lt $deadline)
    throw "$Stage local option readback did not match before timeout"
}

$pictureHash = $null
try {
    $old = Invoke-Package $previous '--silent-install printer=0 FIREWALLRULES=0' 'Baseline install' $null
    $oldCore = Get-PayloadHash "$installed\librustdesk.dll"
    if ($oldCore -ne (Get-PayloadHash "$baseline\librustdesk.dll") -or
        (Get-PayloadHash $exe) -ne (Get-PayloadHash "$baseline\rustdesk.exe")) {
        throw 'Installed files differ from the baseline EXE or core DLL'
    }
    Invoke-AudioOption 'Baseline write' -Set
    Assert-AudioDisabled 'Baseline read'
    Write-Host 'Baseline installed; service, registration and local option verified'

    # Seed after the old packer has finished using the legacy directory.
    if (Test-Path -LiteralPath $picture) { throw 'Unexpected existing privacy picture' }
    New-Item -ItemType Directory -Path $legacy -Force | Out-Null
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
    $pictureHash = Get-PayloadHash $picture
    Assert-PrivacyPicture 'Baseline install'

    # Both builds can report 1.5.5. Check changed bytes, not DisplayVersion.
    $new = Invoke-Package $candidate '--update' 'Candidate update' $old
    if ((Get-PayloadHash "$portable\librustdesk.dll") -eq $oldCore) { throw 'Candidate core unchanged; check input packages' }
    if ((Get-PayloadHash "$portable\WindowInjection.dll") -ne $RendererSha256) { throw 'Candidate renderer SHA256 mismatch' }
    foreach ($file in 'rustdesk.exe', 'librustdesk.dll', 'WindowInjection.dll') {
        if ((Get-PayloadHash "$installed\$file") -ne (Get-PayloadHash "$portable\$file")) {
            throw "Candidate installed payload mismatch: $file"
        }
    }
    Assert-AudioDisabled 'Post-update read'
    $service = Get-RustDeskService
    if ($service.ProcessId -ne $new.ProcessId -or $service.State -ne 'Running') { throw 'Updated service did not stay running' }
    Assert-PrivacyPicture 'Candidate update'
    Write-Host 'In-place update verified: new service process, registration, EXE, core, renderer, local option and privacy picture'
} finally {
    Write-Host 'Checking uninstall and cleanup'
    if (Test-Path -LiteralPath $exe -PathType Leaf) { Start-Process -FilePath $exe -ArgumentList '--uninstall' }
    $deadline = (Get-Date).AddSeconds(90)
    do {
        $remaining = @(Get-InstallRemnants)
        if (!$remaining.Count) { break }
        if ((Get-Date) -ge $deadline) { throw "Uninstall timed out; remaining: $($remaining -join ', ')" }
        Start-Sleep -Seconds 1
    } while ($true)
    if ($pictureHash) {
        Assert-PrivacyPicture 'Uninstall'
        Write-Host 'Verified privacy picture preservation after uninstall'
    }
}
