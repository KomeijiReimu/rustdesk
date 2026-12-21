#!/usr/bin/env bash
# Sources and digests are pinned in the QA commit before any runner receives them.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "$RUNNER_ENVIRONMENT" = github-hosted
test "$GITHUB_REPOSITORY" = KomeijiReimu/rustdesk
trap 'printf "Package check failed at line %d in %s\n" "$LINENO" "${FUNCNAME[0]:-main}" >&2' ERR
set -E
root=https://github.com/KomeijiReimu/rustdesk/releases/download
verify_file() {
    local expected=$1 path=$2 got
    if [[ $RUNNER_OS == macOS ]]; then
        got=$(shasum -a 256 "$path")
    else
        got=$(sha256sum "$path")
    fi
    if [[ ! $expected =~ ^[a-f0-9]{64}$ || ${got%% *} != "$expected" ]]; then
        echo "Digest mismatch for $path" >&2
        return 1
    fi
}
download() {
    local path=$1 sha=$2 size=$3 name=${1##*/}
    [[ $path =~ ^1\.5\.5-(7|12|13)/rustdesk[-a-zA-Z0-9_.]+$ && $size =~ ^[1-9][0-9]*$ ]]
    mkdir -p "${path%/*}"
    curl -qfsSL --retry 4 --max-time 240 --proto '=https' --proto-redir '=https' "$root/$path" -o "$path"
    test "$(wc -c < "$path" | tr -d '[:space:]')" = "$size"
    verify_file "$sha" "$path"
    printf 'ASSET_VERIFIED %s %s %s\n' "$sha" "$size" "$path"
    if [[ $name == *.apk ]]; then
        local code=1050513 tools="$ANDROID_HOME/build-tools/36.0.0" certs badge arch abi
        case $path in 1.5.5-12/*) code=1050512;; 1.5.5-7/*) code=1050507;; esac
        certs=$("$tools/apksigner" verify --verbose --print-certs "$path")
        grep -Fx 'Number of signers: 1' <<< "$certs"
        grep -Fx 'Signer #1 certificate SHA-256 digest: c4123b597b601874238562ebec5639a04bedc7a0535c1392cb24725025ee3de1' <<< "$certs"
        badge=$("$tools/aapt2" dump badging "$path")
        [[ $badge == "package: name='com.carriez.flutter_hbb' versionCode='$code' "* && $badge != *application-debuggable* ]]
        case $name in
            *-aarch64.apk) arch=arm64-v8a;;
            *-armv7.apk) arch=armeabi-v7a;;
            *-x86_64.apk) arch=x86_64;;
            *-universal.apk) arch='arm64-v8a armeabi-v7a x86_64';;
            *) exit 1;;
        esac
        abi=$(unzip -Z1 "$path" | awk -F/ '$1=="lib" && $3=="librustdesk.so" {print $2}' | LC_ALL=C sort | paste -sd ' ' -)
        test "$abi" = "$arch"
        unzip -tq "$path" >/dev/null
        printf 'APK_VERIFIED %s code=%s ABI=%s\n' "$path" "$code" "$abi"
        grep -E '^(package:|native-code:)' <<< "$badge"
    fi
}
asset() {
    local name=$1 hash size
    hash=$(awk -v n="$name" '$3==n {print $1}' qa15513/manifest.txt)
    size=$(awk -v n="$name" '$3==n {print $2}' qa15513/manifest.txt)
    download "1.5.5-13/$name" "$hash" "$size"
}
extract_zip() {
    if [[ $RUNNER_OS == Windows ]]; then
        ZIP_SOURCE="$1" ZIP_DEST="$2" pwsh -NoProfile -NonInteractive -Command \
            '$ErrorActionPreference="Stop"; [IO.Compression.ZipFile]::ExtractToDirectory($env:ZIP_SOURCE, $env:ZIP_DEST)'
    else
        unzip -q "$1" -d "$2"
    fi
}
archive() {
    local name=$1 dest=$2 id sha
    id=$(awk -v n="$name" '$3==n {print $1}' qa15513/artifacts.txt)
    sha=$(awk -v n="$name" '$3==n {print $2}' qa15513/artifacts.txt)
    [[ $id =~ ^[0-9]+$ ]]
    gh api "repos/KomeijiReimu/rustdesk/actions/artifacts/$id/zip" > "$dest.zip"
    verify_file "$sha" "$dest.zip"
    extract_zip "$dest.zip" "$dest"
    printf 'ARTIFACT_VERIFIED %s %s\n' "$id" "$name"
}
old_exe() {
    case $1 in
        7) download 1.5.5-7/rustdesk-1.5.5-x86_64.exe 1d47999b077efd686c4e634b136e8e9ad789e0794fa5366900fcda6dcb72dcf8 26457088;;
        11) gh api repos/KomeijiReimu/rustdesk/actions/artifacts/17289154425/zip > previous.zip
            verify_file 051e011a3b8078085bef165b17173c4955fc8a4a13864a49fe329853d4838f42 previous.zip
            extract_zip previous.zip 1.5.5-11;;
        12) download 1.5.5-12/rustdesk-1.5.5-x86_64.exe 2ad6e3e5d0c23c2cdece1ac67c17aa1162300f61ee9173a501ca822339d25125 26763264;;
        *) exit 1;;
    esac
}
android_old() {
    download 1.5.5-12/rustdesk-1.5.5-aarch64.apk f1730778823ee0387cc21e7260fb89081f5ee4406fc06d0f840813bc511742f7 29937917
    cp 1.5.5-12/rustdesk-1.5.5-aarch64.apk "$1/release-12.apk"
}
case $1 in
  files)
    test "$(wc -l < qa15513/manifest.txt)" -eq 28
    while read -r sha size name; do download "1.5.5-13/$name" "$sha" "$size" </dev/null; done < qa15513/manifest.txt
    jq -e '.bomFormat=="CycloneDX" and (.components|length)>0' 1.5.5-13/rustdesk.sbom.json
    tar -tzf 1.5.5-13/rustdesk-1.5.5-unsigned.tar.gz > archive.list
    for arch in x86_64 aarch64; do grep -iFx "windows-$arch/WindowInjection.dll" archive.list; done
    if grep -iE '(^|/)privacy-screen\.bin$' archive.list; then exit 1; fi
    curl -qfsSL --retry 4 --max-time 90 --proto '=https' --proto-redir '=https' "$root/fdroid-version/rustdesk-version.txt" -o fdroid-version.txt
    printf 'versionName=1.5.5-13\nversionCode=1050513\n' | cmp - fdroid-version.txt
    echo 'PASS 28 public downloads, four APK signatures, SBOM, archive and F-Droid version file'
    ;;
  signed-apks)
    archive android-verified signing-output
    for arch in aarch64 armv7 x86_64 universal; do
        file="rustdesk-1.5.5-$arch.apk"
        cmp "signing-output/$file" "1.5.5-13/$file"
        printf 'SIGNED_APK_IDENTICAL %s\n' "$file"
    done
    ;;
  mac) for a in x86_64 aarch64; do asset "rustdesk-1.5.5-$a.dmg"; done;;
  win)
    for a in x86_64 aarch64; do for ext in exe msi; do asset "rustdesk-1.5.5-$a.$ext"; done; done
    asset rustdesk-1.5.5-x86-sciter.exe
    archive rustdesk-unsigned-windows-x86_64 rustdesk
    archive topmostwindow-artifacts-x64 renderer
    renderer_sha=$(sha256sum renderer/WindowInjection.dll)
    verify_file "${renderer_sha%% *}" rustdesk/WindowInjection.dll
    ;;
  upgrade|candidate-exe)
    old_exe "$2"
    archive topmostwindow-artifacts-x64 renderer
    if [[ $1 == upgrade ]]; then
        asset rustdesk-1.5.5-x86_64.exe
        mv 1.5.5-13/rustdesk-1.5.5-x86_64.exe new-install.exe
    else
        archive candidate-1.5.5-13-windows-x64 candidate
        test "$(tr -d '\r\n' < candidate/COMMIT.txt)" = "$(tr -d '\r\n' < qa15513/revision.txt)"
        exe=rustdesk-1.5.5-13-x86_64-install.exe
        manifest=$(tr -d '\r' < candidate/SHA256SUMS)
        expected=${manifest%% *}
        test "$manifest" = "$expected  $exe"
        verify_file "$expected" "candidate/$exe"
        printf 'CANDIDATE_VERIFIED %s %s\n' "$expected" "$exe"
        mv "candidate/$exe" new-install.exe
    fi
    ;;
  candidate-apk)
    archive candidate-1.5.5-13-android-arm64-qa candidate
    test "$(cat candidate/COMMIT.txt)" = "$(cat qa15513/revision.txt)"
    apk=rustdesk-1.5.5-13-arm64-v8a-qa.apk
    (cd candidate && sha256sum "$apk" | tee actual && cmp actual SHA256SUMS)
    tools="$ANDROID_HOME/build-tools/36.0.0"
    "$tools/apksigner" verify --print-certs "candidate/$apk" | grep -E '^Signer #1 certificate SHA-256 digest: [[:xdigit:]]{64}$'
    "$tools/aapt2" dump badging "candidate/$apk" | grep -F "package: name='com.carriez.flutter_hbb.qa15513' versionCode='1050513' versionName='1.5.5-13'"
    if [[ $QA_ANDROID_API == 35 ]]; then android_old candidate; fi
    echo "SMOKE_APK=candidate/$apk" >> "$GITHUB_ENV"
    ;;
  android)
    asset rustdesk-1.5.5-aarch64.apk
    android_old 1.5.5-13
    echo 'SMOKE_APK=1.5.5-13/rustdesk-1.5.5-aarch64.apk' >> "$GITHUB_ENV"
    ;;
  data)
    download 1.5.5-7/rustdesk-1.5.5-x86_64.apk 3bbb873b59ee849921eae4cc762afc51963f1ec95304fa1c703756135952977e 29151473
    download 1.5.5-12/rustdesk-1.5.5-x86_64.apk 81b96232541ae727b9b459250b360eb9f246dec89e3de3d617aa0f860c32c178 29475057
    asset rustdesk-1.5.5-universal.apk
    asset rustdesk-1.5.5-x86_64.apk
    ;;
  *) exit 1;;
esac
