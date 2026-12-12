$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:ImageOS -ne 'win22' -or $env:RUNNER_ARCH -ne 'X64') {
    throw 'Expected a disposable hosted windows-2022 x64 runner'
}
$session = (Get-Process -Id $PID).SessionId
if (!$session -or !(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object SessionId -eq $session)) {
    throw 'Interactive Explorer desktop required'
}
$product = (Resolve-Path -LiteralPath '.\rustdesk').Path
$exe = (Resolve-Path -LiteralPath (Join-Path $product 'rustdesk.exe')).Path
foreach ($dll in 'librustdesk.dll','WindowInjection.dll') {
    if (!(Test-Path -LiteralPath (Join-Path $product $dll) -PathType Leaf)) { throw 'Incomplete Release directory' }
}
$conf = Join-Path $env:APPDATA 'RustDesk\config'
if ((Test-Path $conf) -or (Get-Process rustdesk -ErrorAction SilentlyContinue) -or
    (Get-NetTCPConnection -LocalPort 21118 -State Listen -ErrorAction SilentlyContinue)) {
    throw 'Expected a fresh runner with no RustDesk config, processes or direct listener'
}

# Direct-server listens on all interfaces. Restrict both directions before launch.
$disabled = @(Get-NetFirewallProfile | Where-Object { $_.Enabled -ne 'True' } | ForEach-Object Name)
if ($disabled.Count) { Set-NetFirewallProfile -Profile $disabled -Enabled True }
if (Get-NetFirewallProfile | Where-Object { $_.Enabled -ne 'True' }) { throw 'Firewall unavailable' }
$nonLocal = @('0.0.0.0-126.255.255.255','128.0.0.0-255.255.255.255','::','::2-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff')
foreach ($dir in 'Inbound','Outbound') {
    New-NetFirewallRule -DisplayName "RustDesk QA $dir loopback only" -Direction $dir -Action Block -Program $exe -Profile Any -RemoteAddress $nonLocal | Out-Null
}

New-Item -ItemType Directory -Path $conf | Out-Null
$secret = Join-Path $conf 'RustDesk.toml'
try {
    $pw = [Guid]::NewGuid().ToString('N')
    [IO.File]::WriteAllText($secret, "password = '$pw'`n")
    [IO.File]::WriteAllText((Join-Path $conf 'RustDesk2.toml'), @'
[options]
direct-server = 'Y'
custom-rendezvous-server = '127.0.0.1'
direct-access-port = '21118'
whitelist = '127.0.0.1'
enable-lan-discovery = 'N'
enable-check-update = 'N'
enable-clipboard = 'N'
enable-audio = 'N'
enable-file-transfer = 'Y'
enable-keyboard = 'Y'
enable-privacy-mode = 'Y'
verification-method = 'use-permanent-password'
approve-mode = 'password'
'@)
    # Drain application output without printing it or creating diagnostic files.
    $start = [Diagnostics.ProcessStartInfo]::new($exe, '--server')
    $start.WorkingDirectory = $product
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $server = [Diagnostics.Process]::Start($start)
    $server.BeginOutputReadLine()
    $server.BeginErrorReadLine()
    $until = [DateTime]::UtcNow.AddSeconds(35)
    while (!(Get-NetTCPConnection -OwningProcess $server.Id -LocalPort 21118 -State Listen -ErrorAction SilentlyContinue)) {
        if ($server.HasExited -or [DateTime]::UtcNow -gt $until) { throw 'Direct server did not start' }
        Start-Sleep -Milliseconds 350
    }
    $pw | & python -I -B -u (Join-Path $PSScriptRoot 'peer.py')
    if ($LASTEXITCODE -ne 0) { throw 'Privacy loopback check failed' }
} finally {
    $pw = $null
    Get-Process rustdesk -ErrorAction SilentlyContinue | Where-Object { $_.Path -ieq $exe } | ForEach-Object {
        $_.Kill()
        if (!$_.WaitForExit(5000)) { throw 'Test process did not stop' }
    }
    if (Test-Path -LiteralPath $secret) { Remove-Item -LiteralPath $secret }
}
