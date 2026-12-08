param([Parameter(Mandatory)][string]$Installer)

$ErrorActionPreference = 'Stop'
$msi = (Resolve-Path -LiteralPath $Installer).Path
function Get-RustDeskService {
    Get-CimInstance Win32_Service -Filter "Name = 'RustDesk'"
}
function Invoke-Installer($operation, $log) {
    $log = Join-Path $env:RUNNER_TEMP $log
    $argsList = "$operation `"$msi`" /qn /norestart /L*v `"$log`""
    $code = (Start-Process msiexec.exe -ArgumentList $argsList -Wait -PassThru).ExitCode
    Write-Host "msiexec $operation exit code: $code"
    if ($code -notin 0, 3010) {
        if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log -Tail 100 }
        throw "msiexec $operation failed with $code"
    }
}

if (Get-RustDeskService) { throw 'RustDesk service already present before install' }
Invoke-Installer /i rustdesk-install.log
try {
    $exe = Join-Path $env:ProgramFiles 'RustDesk\rustdesk.exe'
    $deadline = (Get-Date).AddSeconds(30)
    do {
        $service = Get-RustDeskService
        if ($service.State -eq 'Running') { break }
        Start-Sleep -Seconds 1
    } while ((Get-Date) -lt $deadline)
    $service | Format-List Name, State, StartMode, PathName | Out-Host
    if ($service.State -ne 'Running' -or $service.StartMode -ne 'Auto' -or
        $service.PathName -ne "`"$exe`" --service" -or !(Test-Path -LiteralPath $exe -PathType Leaf)) {
        throw 'Expected a running automatic RustDesk service using the installed executable'
    }
} finally {
    Invoke-Installer /x rustdesk-uninstall.log
    if (Get-RustDeskService) { throw 'RustDesk service still present after uninstall' }
    Write-Host 'Verified RustDesk service removal'
}
