$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:GITHUB_REPOSITORY -cne 'KomeijiReimu/rustdesk' -or $env:GITHUB_REF -cne 'refs/heads/qa/continuity-release-15514' -or
    $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ARCH -ne 'X64' -or $env:ImageOS -ne 'win22' -or
    ![Environment]::Is64BitProcess -or $env:GH_TOKEN -or $env:GITHUB_TOKEN) {
    throw 'Requires an isolated GitHub-hosted windows-2022 x64 job without download credentials'
}
if ($env:OLD_BUILD -notin '12', '13') { throw 'OLD_BUILD must be 12 or 13' }

# The download step has already verified the digests of all three inputs.
$previous = (Resolve-Path -LiteralPath '.\packages\previous.exe').Path
$candidate = (Resolve-Path -LiteralPath '.\packages\rustdesk-1.5.5-x86_64.exe').Path
$candidateHash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash
$rendererHash = (Get-FileHash -LiteralPath '.\packages\WindowInjection.dll' -Algorithm SHA256).Hash
$signature = Get-AuthenticodeSignature -FilePath $candidate
Write-Host "1.5.5-14 EXE SHA256: $candidateHash; Authenticode: $($signature.Status)"
if ($signature.SignerCertificate) { Write-Host "Publisher: $($signature.SignerCertificate.Subject)" }

$legacy = Join-Path $env:LOCALAPPDATA 'RustDesk'
$portable = Join-Path $env:LOCALAPPDATA 'RustDesk-Portable\rustdesk'
$baseline = if ($env:OLD_BUILD -eq '12') { $legacy } else { $portable }
$picture = Join-Path $legacy 'privacy-screen.bin'
$installed = Join-Path $env:ProgramFiles 'RustDesk'
$exe = Join-Path $installed 'rustdesk.exe'
$registration = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustDesk'
$programMenu = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs'

function Get-RustDeskService {
    Get-CimInstance Win32_Service -Filter "Name = 'RustDesk'"
}

function Get-InstallRemnants {
    if (Get-RustDeskService) { 'service' }
    if (Test-Path -LiteralPath $registration) { 'uninstall registration' }
    if (Test-Path -LiteralPath $installed) { 'installation directory' }
    if (Test-Path -LiteralPath "$programMenu\RustDesk") { 'Start menu folder' }
    if (Test-Path -LiteralPath "$programMenu\Startup\RustDesk Tray.lnk") { 'startup shortcut' }
    if (Test-Path -LiteralPath "$env:PUBLIC\Desktop\RustDesk.lnk") { 'public desktop shortcut' }
}

if ((Get-InstallRemnants) -or (Test-Path $legacy) -or (Test-Path (Split-Path $portable)) -or
    (Get-Process rustdesk -ErrorAction SilentlyContinue)) { throw 'Expected a clean runner without RustDesk' }

# Keep both packers, extracted processes and installed service blocked until the VM is discarded.
$programs = @($previous, $candidate)
foreach ($dir in $legacy, $portable, $installed) {
    $programs += "$dir\rustdesk.exe", "$dir\RuntimeBroker_rustdesk.exe"
}
Set-NetFirewallProfile -Profile Domain,Private,Public -Enabled True
foreach ($program in $programs) {
    foreach ($direction in 'Inbound', 'Outbound') {
        $rule = New-NetFirewallRule -DisplayName "QA 15514 $direction" -Direction $direction `
            -Action Block -Profile Any -Program $program -Enabled True
        $active = Get-NetFirewallRule -Name $rule.Name -PolicyStore ActiveStore
        if ($active.Enabled -ne 'True' -or $active.Action -ne 'Block' -or $active.Direction -ne $direction) {
            throw "Inactive $direction isolation rule"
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
    Write-Host "$Stage started with inbound and outbound isolation"
    $launchedAt = Get-Date
    $launcher = Start-Process -FilePath $Package -ArgumentList $Arguments -PassThru
    if (!$launcher.WaitForExit(120000) -or $launcher.ExitCode -ne 0) { throw "$Stage launcher failed or timed out" }

    # The packer spawns a child. Require the final SCM process across two observations.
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
                $location = (Get-ItemProperty -LiteralPath $registration).InstallLocation
                if (!$location -or $location.TrimEnd('\') -ne $installed) { throw "$Stage uninstall registration mismatch" }
                return $current
            }
            $stable = $current
        } else { $stable = $null }
        Start-Sleep -Seconds 3
    } while ((Get-Date) -lt $deadline)
    throw "$Stage timed out waiting for a new stable automatic service"
}

function Get-PayloadHash($File) {
    if (!(Test-Path -LiteralPath $File -PathType Leaf)) { throw "Missing payload: $(Split-Path $File -Leaf)" }
    (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash
}

function Assert-Payload($Stage, $Extracted) {
    foreach ($file in 'rustdesk.exe', 'librustdesk.dll', 'WindowInjection.dll') {
        if ((Get-PayloadHash "$installed\$file") -ne (Get-PayloadHash "$Extracted\$file")) {
            throw "$Stage installed payload mismatch: $file"
        }
    }
}

function Assert-PrivacyPicture($Stage) {
    if ((Get-PayloadHash $picture) -ne $pictureHash) { throw "$Stage changed the local privacy picture" }
    $size = (Get-Item -LiteralPath $picture).Length
    foreach ($dir in $portable, $installed) {
        if (!(Test-Path -LiteralPath $dir)) { continue }
        foreach ($file in Get-ChildItem -LiteralPath $dir -File -Recurse -Force) {
            if ($file.Name -eq 'privacy-screen.bin' -or
                ($file.Length -eq $size -and (Get-PayloadHash $file.FullName) -eq $pictureHash)) {
                throw "$Stage copied the local privacy picture into the payload"
            }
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
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $null = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(5000)) {
            $process.Kill()
            throw "$Stage local option command timed out"
        }
        if ($process.ExitCode -ne 0) { throw "$Stage local option command failed" }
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
    # Build 13 shares the release extraction path; capture its bytes before updating.
    Assert-Payload 'Baseline' $baseline
    $oldCore = Get-PayloadHash "$installed\librustdesk.dll"
    Invoke-AudioOption 'Baseline write' -Set
    Assert-AudioDisabled 'Baseline read'
    Write-Host "1.5.5-$env:OLD_BUILD service, registration, payload and local option verified"

    # Build 12 unpacks into the picture directory. Seed only after installation.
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

    $new = Invoke-Package $candidate '--update' 'Release update' $old
    Assert-Payload 'Release' $portable
    if ((Get-PayloadHash "$installed\librustdesk.dll") -eq $oldCore) { throw 'Release core unchanged' }
    if ((Get-PayloadHash "$installed\WindowInjection.dll") -ne $rendererHash) { throw 'Renderer digest mismatch' }
    Assert-AudioDisabled 'Post-update read'
    $service = Get-RustDeskService
    if ($service.ProcessId -ne $new.ProcessId -or $service.State -ne 'Running') { throw 'Updated service did not stay running' }
    Assert-PrivacyPicture 'Release update'
    Write-Host '1.5.5-14 service replacement, registration, EXE, core, renderer, option and picture bytes verified'
} finally {
    if (Test-Path -LiteralPath $exe -PathType Leaf) { Start-Process -FilePath $exe -ArgumentList '--uninstall' }
    $deadline = (Get-Date).AddSeconds(90)
    do {
        $remaining = @(Get-InstallRemnants)
        if (!$remaining.Count) { break }
        if ((Get-Date) -ge $deadline) { throw "Uninstall timed out; remaining: $($remaining -join ', ')" }
        Start-Sleep -Seconds 1
    } while ($true)
    if ($pictureHash) { Assert-PrivacyPicture 'Uninstall' }
}
if ((Get-PayloadHash $candidate) -ne $candidateHash) { throw 'Release EXE changed during upgrade' }
Write-Host 'PASS: uninstall cleanup and privacy picture preservation verified'
