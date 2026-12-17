$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:ImageOS -ne 'win22' -or
    $env:RUNNER_ARCH -ne 'X64' -or $env:GITHUB_REPOSITORY -cne 'KomeijiReimu/rustdesk' -or
    $env:GH_TOKEN -or $env:GITHUB_TOKEN) {throw 'Expected isolated hosted desktop'}
$desktop = (Get-Process -Id $PID).SessionId
$app = Join-Path $env:APPDATA RustDesk
if (!$desktop -or !(Get-Process explorer | Where-Object SessionId -eq $desktop) -or (Test-Path -LiteralPath $app) -or
    (Get-Process -Name @('rustdesk','hbbs','hbbr') -ErrorAction SilentlyContinue)) {throw 'Not a fresh interactive desktop'}
$exe = (Resolve-Path -LiteralPath "$env:RUNNER_TEMP\lan-builds\candidate\rustdesk.exe").Path
$python = (Get-Command python.exe -CommandType Application | Select-Object -First 1).Source
$disabled = @(Get-NetFirewallProfile | Where-Object Enabled -ne 'True' | ForEach-Object Name)
if ($disabled.Count) {Set-NetFirewallProfile -Profile $disabled -Enabled True}
if (Get-NetFirewallProfile | Where-Object Enabled -ne 'True') {throw 'Firewall unavailable'}
$ipv4v6 = @('0.0.0.0-127.0.0.0','127.0.0.2-255.255.255.255','::/1','8000::/1')
$start = Get-Date
$labels = @()
try {
    foreach ($program in @($exe, $python)) {
        foreach ($direction in 'Inbound','Outbound') {
            $label = 'Exit QA ' + [Guid]::NewGuid().ToString('N')
            New-NetFirewallRule -DisplayName $label -Profile Any -Direction $direction -Action Block -Program $program -RemoteAddress $ipv4v6 | Out-Null
            $labels += $label
            $rule = Get-NetFirewallRule -PolicyStore ActiveStore -DisplayName $label
            if ($rule.Enabled -ne 'True' -or $rule.Action -ne 'Block' -or ($rule | Get-NetFirewallApplicationFilter).Program -ine $program) {throw 'Not contained'}
        }
    }
    Write-Host 'Interactive desktop and loopback-only firewall verified'
    $env:EXIT_LOCAL_ONLY = $exe
    & $python -IBu "$PSScriptRoot\close.py"
    $status = $LASTEXITCODE
} finally {
    $env:EXIT_LOCAL_ONLY = $null
    # Only after collecting the main process status: retire auxiliary tray/server processes.
    $quiet = 0
    for ($i=0; $i -lt 32 -and $quiet -lt 6; $i++) {
        Start-Sleep -Milliseconds 250
        $all = @(Get-Process rustdesk -ErrorAction SilentlyContinue)
        if ($all.Count -eq 0) { $quiet++; continue }
        $quiet = 0
        foreach ($proc in $all) {
            if (!$proc.HasExited -and $proc.Path -eq $exe) {
                if (!$proc.WaitForExit(500)) { $proc.Kill(); if (!$proc.WaitForExit(5000)) {throw 'cleanup'} }
            }
        }
    }
    if ($quiet -ne 6) { throw 'Runner did not settle after process exit' }
    if (Test-Path -LiteralPath $app) { Remove-Item -Recurse -Force -LiteralPath $app }
    foreach ($label in $labels) { Remove-NetFirewallRule -DisplayName $label }
}
$events = @()
try {
    $events = Get-WinEvent -FilterHashtable @{LogName='Application'; Id=@(1000,1001); StartTime=$start} -ErrorAction Stop
} catch {
    if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound,*') { throw }
}
foreach ($event in $events) {
    $d = @($event.Properties | ForEach-Object Value)
    if ($d -contains 'rustdesk.exe' -or $d -contains $exe) {
        if ($event.Id -eq 1000) { Write-Host "WER process=$($d[8]) module=$($d[3]) exception=$($d[6]) offset=$($d[7])" }
        throw "RustDesk application error or WER event $($event.Id)"
    }
}
if ($status -ne 0) {throw "Unverified fixed shutdown: python exit $status"}
Write-Host 'PASS fixed: three sessions, child reused, OLE attached/detached, normal WM_CLOSE under 10s, no RustDesk WER'
