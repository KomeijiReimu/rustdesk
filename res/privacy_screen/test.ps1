$ErrorActionPreference = 'Stop'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'Visual C++ x64 tools not found' }
$dev = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$out = Join-Path $env:RUNNER_TEMP 'privacy-render-test'
New-Item -Path $out -ItemType Directory -Force | Out-Null
Push-Location $out
try {
    cmd /c "call `"$dev`" && cl /nologo /EHsc /std:c++17 /DUNICODE /D_UNICODE `"$PSScriptRoot\renderer_test.cpp`" user32.lib gdi32.lib gdiplus.lib ole32.lib windowscodecs.lib"
    if ($LASTEXITCODE -ne 0) { throw 'Failed to compile the privacy renderer test' }
    & .\renderer_test.exe
    if ($LASTEXITCODE -ne 0) { throw 'Privacy renderer test failed' }
} finally {
    Pop-Location
}
