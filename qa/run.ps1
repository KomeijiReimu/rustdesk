# Disposable Windows runner only. Stage qa/{run.ps1,smoke.cpp} next to res/privacy_screen/.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$work = Join-Path $env:RUNNER_TEMP ('privacy-smoke-' + [guid]::NewGuid())
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'No MSVC x64 build tools' }
git clone --no-checkout https://github.com/rustdesk-org/RustDeskTempTopMostWindow.git $work
if ($LASTEXITCODE) { throw 'Upstream clone failed' }
git -C $work checkout --detach ecd8d6a139eee76845ea66423fb739af450fda90
if ($LASTEXITCODE) { throw 'Pinned checkout failed' }
& "$root/res/privacy_screen/apply.ps1" $work
Copy-Item "$PSScriptRoot/smoke.cpp" $work
Push-Location $work
try {
    # VerifyVersionInfo in upstream depends on the host executable's compatibility manifest.
    @'
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
  </compatibility>
</assembly>
'@ | Set-Content -Encoding ascii smoke.manifest
    $build = 'cl /nologo /EHsc /std:c++14 /MD /DUNICODE /D_UNICODE /IWindowInjection smoke.cpp WindowInjection\bitmap_loader.cpp WindowInjection\img.cpp /Fesmoke.exe /link user32.lib shell32.lib ole32.lib oleaut32.lib uuid.lib /MANIFEST:EMBED /MANIFESTINPUT:smoke.manifest'
    cmd.exe /d /c "call `"$vs\VC\Auxiliary\Build\vcvars64.bat`" && $build"
    if ($LASTEXITCODE) { throw 'MSVC smoke build failed' }
    $dir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) RustDesk
    $file = Join-Path $dir privacy-screen.bin
    if (Test-Path -LiteralPath $file) { throw 'Refusing to touch existing user default' }
    [void][IO.Directory]::CreateDirectory($dir)
    try {
        & .\smoke.exe $file
        if ($LASTEXITCODE) { throw "Smoke failed ($LASTEXITCODE)" }
    } finally {
        if (Test-Path -LiteralPath $file) { Remove-Item -LiteralPath $file }
    }
} finally {
    Pop-Location
}
