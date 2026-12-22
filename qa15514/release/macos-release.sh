#!/bin/bash
# Static inspection only. The caller verifies both release digests before invoking us.
set -euo pipefail
export LC_ALL=C

die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[[ $# == 2 ]] || die 'Expected the x86_64 and aarch64 release DMGs'
[[ ${RUNNER_TEMP:-} == /* && -d $RUNNER_TEMP ]] || die 'Need an absolute RUNNER_TEMP directory'
export TMPDIR="$RUNNER_TEMP"

intel= arm=
for dmg in "$@"; do
    [[ $dmg == /* ]] || dmg="$PWD/$dmg"
    [[ -f $dmg && ! -L $dmg ]] || die "Not a regular DMG: $dmg"
    case ${dmg##*/} in
        rustdesk-1.5.5-x86_64.dmg) intel=$dmg ;;
        rustdesk-1.5.5-aarch64.dmg) arm=$dmg ;;
        *) die "Unexpected asset: $dmg" ;;
    esac
done
[[ -n $intel && -n $arm ]] || die 'Expected one DMG for each architecture'

# A failed ticket validation is not evidence about notarization elsewhere.
report_security() {
    local target=$1 details signature ticket
    printf '\nInspecting %s\n' "$target"
    if details=$(codesign --display --verbose=4 "$target" 2>&1); then
        case $details in
            *'Signature=adhoc'*) signature='ad hoc' ;;
            *'Authority=Developer ID Application:'*) signature='Developer ID Application (reported authority)' ;;
            *) signature='other or unidentified signature' ;;
        esac
    elif [[ $details == *'not signed at all'* ]]; then
        signature=unsigned
    else
        signature='inspection error'
    fi
    printf '%s\nSignature: %s\n' "$details" "$signature"
    if codesign --verify --strict --verbose=2 "$target" 2>&1; then
        printf 'Signature verification: passed\n'
    else
        printf 'Signature verification: failed (exit %s)\n' "$?"
    fi
    if ticket=$(xcrun stapler validate "$target" 2>&1); then
        printf '%s\nStapled ticket: validated\n' "$ticket"
    else
        printf '%s\nStapled ticket: not validated (exit %s)\n' "$ticket" "$?"
    fi
}

# Only detach a filesystem mounted at our private child, never the backing
# runner volume. This also covers an interrupted or partially failed attach.
cleanup() {
    local device
    if [[ -d $mountpoint && ! -L $mountpoint ]]; then
        device=$(stat -f '%d' "$mountpoint") || return 1
        if [[ $device != "$parent_device" ]]; then
            hdiutil detach "$mountpoint" || return 1
        fi
        if [[ -d $mountpoint ]]; then rmdir "$mountpoint" || return 1; fi
    fi
    rmdir "$work"
}

inspect() (
    local dmg=$1 expected=$2 work parent_device mountpoint app plist name binary kind arch
    parent_device=$(stat -L -f '%d' "$RUNNER_TEMP")
    work=$(mktemp -d "$RUNNER_TEMP/rustdesk-qa.XXXXXXXX")
    mountpoint="$work/volume"
    trap 'cleanup || exit 1' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    mkdir "$mountpoint"
    report_security "$dmg"
    hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mountpoint" "$dmg" </dev/null
    local device
    device=$(stat -f '%d' "$mountpoint")
    [[ $device != "$parent_device" ]] || die 'No volume mounted at the private mountpoint'

    app="$mountpoint/RustDesk.app"
    for dir in "$app" "$app/Contents" "$app/Contents/MacOS"; do
        [[ -d $dir && ! -L $dir ]] || die "Missing or linked directory: $dir"
    done
    plist="$app/Contents/Info.plist"
    [[ -f $plist && ! -L $plist ]] || die "Invalid plist: $plist"
    name=$(plutil -extract CFBundleExecutable raw -expect string -o - "$plist")
    [[ $name == RustDesk ]] || die "Unexpected CFBundleExecutable: $name"
    binary="$app/Contents/MacOS/$name"
    [[ -f $binary && -x $binary && ! -L $binary ]] || die "Invalid executable: $binary"
    kind=$(file -b "$binary")
    printf 'Executable: %s\nType: %s\n' "$binary" "$kind"
    [[ $kind == Mach-O*executable* ]] || die 'Expected a Mach-O executable'
    arch=$(lipo -archs "$binary")
    printf 'Mach-O architecture: %s (expected %s)\n' "$arch" "$expected"
    [[ $arch == "$expected" ]] || die 'Unexpected Mach-O architecture'
    report_security "$app"
)

inspect "$intel" x86_64
inspect "$arm" arm64
