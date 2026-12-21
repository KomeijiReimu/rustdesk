$ErrorActionPreference = 'Stop'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'Visual C++ x64 tools not found' }
$dev = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$fixture = (Resolve-Path -LiteralPath '.\res\privacy_screen').Path
$source = Join-Path $PSScriptRoot 'renderer.cpp'
Push-Location -LiteralPath $env:RUNNER_TEMP
try {
    cmd.exe /d /c "call `"$dev`" && cl /nologo /EHsc /std:c++17 /DUNICODE /D_UNICODE /I`"$fixture`" /Fetest-renderer.exe /Fotest-renderer.obj `"$source`" user32.lib gdi32.lib gdiplus.lib ole32.lib windowscodecs.lib"
    if ($LASTEXITCODE -ne 0) { throw 'Failed to build test-renderer.exe' }
} finally {
    Pop-Location
}
