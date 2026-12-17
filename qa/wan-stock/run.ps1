$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$phase = 'runner preflight'
$failed = $false
$duplicate = $false
$created = @()
$programs = @()
try {
    if ($env:GITHUB_ACTIONS -ne 'true' -or $env:ImageOS -ne 'win22' -or $env:RUNNER_ARCH -ne 'X64' -or
        $env:GITHUB_REPOSITORY -cne 'KomeijiReimu/rustdesk' -or $env:GH_TOKEN -or $env:GITHUB_TOKEN) { throw 'runner' }
    $desktop = (Get-Process -Id $PID).SessionId
    if (!$desktop -or !(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object SessionId -eq $desktop)) { throw 'desktop' }
    $app = Join-Path $env:APPDATA 'RustDesk'
    $private = Join-Path $env:RUNNER_TEMP 'lan-private'
    $stage = Join-Path $env:RUNNER_TEMP 'lan-builds'
    if ((Test-Path -LiteralPath $app) -or (Test-Path -LiteralPath $private) -or
        (Get-Process -Name @('rustdesk','hbbs','hbbr') -ErrorAction SilentlyContinue) -or
        (Get-NetTCPConnection -State Listen | Where-Object LocalPort -in (21115..21121)) -or
        (Get-NetUDPEndpoint | Where-Object LocalPort -eq 21116)) { throw 'not fresh' }
    $phase = 'private workspace'
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    foreach ($dir in @($private, $app)) {
        New-Item -ItemType Directory -Path $dir | Out-Null
        $created += $dir
        & icacls.exe $dir '/inheritance:r' '/grant:r' "*${sid}:(OI)(CI)F" *> $null
        if ($LASTEXITCODE -ne 0 -or !(Get-Acl -LiteralPath $dir).AreAccessRulesProtected) { throw 'acl' }
    }

    $phase = 'private IPv4 selection'
    $uplinks = @(Get-NetRoute -DestinationPrefix '0.0.0.0/0' | ForEach-Object InterfaceIndex)
    $addresses = @(Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred | Where-Object {
        $_.InterfaceIndex -in $uplinks -and !$_.SkipAsSource -and
        $_.IPAddress -match '^(10\.|172\.(1[6-9]|2[0-9]|3[01])\.|192\.168\.)' -and
        $_.IPAddress -notmatch '\.(0|255)$'
    } | ForEach-Object IPAddress | Sort-Object -Unique)
    if ($addresses.Count -ne 1) { throw 'need a single RFC1918 uplink' }
    $ip = $addresses[0]
    $prefix, $last = $ip -split '\.(?=[0-9]+$)'
    $lower = "$prefix.$([int]$last - 1)"
    $upper = "$prefix.$([int]$last + 1)"
    $block = @('::/1','8000::/1')
    if ($ip.StartsWith('10.')) {
        $block += @("0.0.0.0-$lower", "$upper-127.0.0.0", '127.0.0.2-255.255.255.255')
    } else {
        $block += @('0.0.0.0-127.0.0.0', "127.0.0.2-$lower", "$upper-255.255.255.255")
    }
    $phase = 'firewall containment'
    $disabled = @(Get-NetFirewallProfile | Where-Object Enabled -ne 'True' | ForEach-Object Name)
    if ($disabled.Count) { Set-NetFirewallProfile -Profile $disabled -Enabled True }
    if (Get-NetFirewallProfile | Where-Object Enabled -ne 'True') { throw 'firewall' }
    $paths = @('candidate\rustdesk.exe','hbbs.exe','hbbr.exe')
    if ($env:LAN_SCENARIO -eq 'old') { $paths += 'old\rustdesk.exe' }
    foreach ($path in $paths) { $programs += (Resolve-Path -LiteralPath (Join-Path $stage $path)).Path }
    $python = (Get-Command python.exe -CommandType Application | Select-Object -First 1).Source
    foreach ($exe in ($programs + $python)) {
        foreach ($direction in 'Inbound','Outbound') {
            $label = 'LAN QA ' + [Guid]::NewGuid().ToString('N')
            New-NetFirewallRule -DisplayName $label -Profile Any -Direction $direction -Action Block -Program $exe -RemoteAddress $block | Out-Null
            $rule = Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $label
            if ($rule.Enabled -ne 'True' -or $rule.Action -ne 'Block' -or ($rule | Get-NetFirewallApplicationFilter).Program -ine $exe) { throw 'containment' }
            New-NetFirewallRule -DisplayName "$label local" -Profile Any -Direction $direction -Action Allow -Program $exe -RemoteAddress @('127.0.0.1',$ip) | Out-Null
        }
    }
    Write-Output 'Interactive desktop, private workspace and local-only firewall verified'
    $phase = 'localhost session'
    $env:LAN_QA_RELAY_IP = $ip
    & $python -I -B -u (Join-Path $PSScriptRoot 'session.py') 2>$null
    $duplicate = $LASTEXITCODE -eq 42
    if ($LASTEXITCODE -ne 0 -and !$duplicate) { throw 'session' }
} catch {
    Write-Output "FAILED: $phase"
    $failed = $true
} finally {
    try {
        Get-Process -Name @('rustdesk','hbbs','hbbr') -ErrorAction SilentlyContinue | Where-Object { $_.Path -in $programs } | ForEach-Object {
            $_.Kill()
            if (!$_.WaitForExit(5000)) { throw 'process' }
        }
        foreach ($dir in $created) {
            for ($i = 0; $i -lt 5 -and (Test-Path -LiteralPath $dir); $i++) {
                try { Remove-Item -Recurse -Force -LiteralPath $dir }
                catch { if ($i -eq 4) { throw }; Start-Sleep -Milliseconds 250 }
            }
            if (Test-Path -LiteralPath $dir) { throw 'cleanup' }
        }
        if (Get-Process -Name @('rustdesk','hbbs','hbbr') -ErrorAction SilentlyContinue) { throw 'process' }
        Write-Output 'Disposable processes and private directories removed'
        if ($duplicate) { Write-Output 'OBSERVED: initial pairing failed; no frame or recovery credit for this sample' }
    } catch {
        Write-Output 'FAILED: disposable process or secret cleanup'
        $failed = $true
    }
}
if ($failed) { exit 1 }
exit 0
