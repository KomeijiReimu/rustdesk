param([Parameter(Mandatory)][string]$Source)
$ErrorActionPreference = 'Stop'

$file = 'WindowInjection/dllmain.cpp'
$hash = git -C $Source hash-object --no-filters $file
if ($LASTEXITCODE -ne 0 -or $hash -ne '0f07aaba99974c1f0a89413b410585a193727b54') {
    throw 'Unexpected RustDeskTempTopMostWindow renderer source'
}

# Upstream stores CRLF in Git. Match the exact blob above rather than relying on
# context lines surviving two different checkouts' line ending conversions.
git -C $Source -c core.autocrlf=false -c core.whitespace=cr-at-eol apply --unidiff-zero "$PSScriptRoot/renderer.patch"
if ($LASTEXITCODE -ne 0) { throw 'Failed to patch the privacy window renderer' }
Copy-Item "$PSScriptRoot/privacy_screen.h" "$Source/WindowInjection/"
