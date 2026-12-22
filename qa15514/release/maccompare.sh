#!/usr/bin/env bash
# Read-only comparison. Identical diagnostics are not a signature pass.
set -euo pipefail
export LC_ALL=C
[[ ${RUNNER_ENVIRONMENT:-} == github-hosted && ${RUNNER_OS:-} == macOS && -z ${GH_TOKEN:-} ]]
export TMPDIR="${RUNNER_TEMP:?}"
inspect() (
    src=$1
    arch=$2
    root=$(mktemp -d "$RUNNER_TEMP/rd-release.XXXXXXXX")
    volume="$root/image"
    mkdir "$volume"
    cleanup() {
        if [[ -d $volume && $(stat -f %d "$volume") != "$(stat -f %d "$root")" ]]; then
            hdiutil detach "$volume" || return 1
        fi
        if [[ -d $volume ]]; then rmdir "$volume"; fi
        rmdir "$root"
    }
    trap 'cleanup || exit 1' EXIT
    hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$volume" "$src" </dev/null
    app="$volume/RustDesk.app"
    for file in "$app/Contents/MacOS/RustDesk" "$app/Contents/MacOS/service"; do
        [[ -x $file && -f $file && ! -L $file ]]
        [[ $(lipo -archs "$file") == "$arch" ]]
        printf '%s %s %s\n' "$src" "$arch" "$(file -b "$file")"
    done
    details=$(codesign -dv --verbose=4 "$app" 2>&1)
    [[ $details == *'Signature=adhoc'* ]]
    if report=$(codesign --verify --strict --verbose=2 "$app" 2>&1); then
        echo 'Unexpected successful resource check; review baseline'
        exit 1
    fi
    report=$(printf '%s\n' "$report" | awk '!/^--(prepared|validated):/')
    printf '%s\n' "$report"
    [[ $report == "$app: a sealed resource is missing or invalid"$'\n'"file added: $app/Contents/MacOS/service" ]]
    printf 'RESOURCE_REPORT %s (%s): ad hoc bundle verification FAILED; only service added\n' "$src" "$arch"
)
for version in old rustdesk-1.5.5; do
    inspect "packages/${version}-x86_64.dmg" x86_64
    inspect "packages/${version}-aarch64.dmg" arm64
done
