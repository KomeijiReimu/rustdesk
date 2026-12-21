$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or !$env:RUNNER_TEMP -or
    ($env:RUNNER_ENVIRONMENT -and $env:RUNNER_ENVIRONMENT -ne 'github-hosted') -or
    (!$env:RUNNER_ENVIRONMENT -and $env:ImageOS -ne 'win22')) {
    throw 'The OLE chain requires a hosted Windows Actions runner.'
}
$root = [IO.Path]::GetPathRoot($env:RUNNER_TEMP)
if ($root -notmatch '^[A-Za-z]:\\$' -or [IO.DriveInfo]::new($root).DriveType -ne 'Fixed') {
    throw 'A fixed local drive is required.'
}
$runner = (Resolve-Path -LiteralPath 'flutter/windows/runner').Path
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs -or $LASTEXITCODE) { throw 'MSVC x64 tools not found' }
Import-Module "$vs\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64'

$work = (New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP "ole-build-$([guid]::NewGuid())")).FullName
try {
    $include = (New-Item -ItemType Directory -Path "$work\flutter").FullName
    foreach ($header in 'method_channel', 'method_result_functions', 'plugin_registrar_windows', 'standard_method_codec') {
        [IO.File]::WriteAllText("$include\$header.h", '#include <flutter_windows.h>')
    }
    $flags = @(
        '/nologo', '/std:c++17', '/EHsc', '/W4', '/WX', '/wd4100', '/utf-8',
        '/DUNICODE', '/D_UNICODE', '/DNOMINMAX', '/D_WIN32_WINNT=0x0A00',
        "/I$PSScriptRoot", "/I$work", "/I$runner", '/Fe:ole-chain.exe',
        "$PSScriptRoot\chain.cpp", "$runner\cm_drop_bar.cpp", "$runner\file_drop_target.cpp",
        '/link', 'user32.lib', 'gdi32.lib', 'ole32.lib', 'shell32.lib', 'shcore.lib', 'uuid.lib'
    )
    Push-Location -LiteralPath $work
    try {
        & cl.exe @flags
        if ($LASTEXITCODE) { throw "OLE chain compilation failed: $LASTEXITCODE" }
    } finally { Pop-Location }
    Move-Item -LiteralPath "$work\ole-chain.exe" -Destination "$env:RUNNER_TEMP\ole-chain.exe"
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
