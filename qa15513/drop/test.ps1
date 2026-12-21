$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or !$env:RUNNER_TEMP) {
    throw 'This fixture requires a Windows GitHub Actions runner.'
}
$runner = (Resolve-Path -LiteralPath 'flutter/windows/runner').Path
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs -or $LASTEXITCODE) { throw 'MSVC x64 tools not found' }
Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64'

function Invoke-Bounded([string]$Program, [string[]]$Arguments, [int]$Seconds) {
    $info = [Diagnostics.ProcessStartInfo]::new($Program)
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $work
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($info)
    try {
        if (!$process.WaitForExit(1000 * $Seconds)) {
            $process.Kill($true)
            [void]$process.WaitForExit(5000)
            throw "Component check timed out after $Seconds seconds"
        }
        if ($process.ExitCode -ne 0) { throw "Component process exited with $($process.ExitCode)" }
    } finally { $process.Dispose() }
}

$root = [IO.Path]::GetPathRoot($env:RUNNER_TEMP)
if ($root -notmatch '^[A-Za-z]:\\$' -or [IO.DriveInfo]::new($root).DriveType -ne 'Fixed') {
    throw 'A local temporary directory is required'
}
$work = (New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP "cm-drop-$([guid]::NewGuid())")).FullName
try {
    $include = (New-Item -ItemType Directory -Path "$work\flutter").FullName
    foreach ($header in 'method_channel', 'method_result_functions', 'plugin_registrar_windows', 'standard_method_codec') {
        [IO.File]::WriteAllText("$include\$header.h", '#include <flutter_windows.h>')
    }
    $file = Join-Path $work 'fixture 文件.txt'
    $previous = Join-Path $work 'left-before-drop.txt'
    [IO.File]::WriteAllText($file, 'local test data')
    [IO.File]::WriteAllText($previous, 'not selected')
    $flags = @(
        '/nologo', '/std:c++17', '/EHsc', '/W4', '/WX', '/wd4100', '/utf-8',
        '/DUNICODE', '/D_UNICODE', '/DNOMINMAX', '/D_WIN32_WINNT=0x0A00',
        "/I$PSScriptRoot", "/I$work", "/I$runner", '/Fe:drop.exe',
        "$PSScriptRoot\test.cpp", "$runner\cm_drop_bar.cpp", "$runner\file_drop_target.cpp",
        '/link', 'user32.lib', 'gdi32.lib', 'ole32.lib', 'shell32.lib', 'shcore.lib', 'uuid.lib'
    )
    Invoke-Bounded (Get-Command cl.exe).Source $flags 120
    Invoke-Bounded "$work\drop.exe" @($file, $previous) 30
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
