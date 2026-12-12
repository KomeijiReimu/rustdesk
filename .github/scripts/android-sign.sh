#!/usr/bin/env bash
set -euo pipefail

: "${FORK_ANDROID_KEYSTORE_B64:?Missing Android release keystore}"
: "${FORK_ANDROID_STORE_PASSWORD:?Missing Android release password}"
readonly signer=c4123b597b601874238562ebec5639a04bedc7a0535c1392cb24725025ee3de1
readonly tools="$ANDROID_HOME/build-tools/36.0.0"
code=$(bash .github/scripts/android-version-code.sh "$ANDROID_RELEASE_TAG")

umask 077
keystore=$(mktemp "$RUNNER_TEMP/android.XXXXXXXX")
trap 'rm -f -- "$keystore"' EXIT
printf '%s' "$FORK_ANDROID_KEYSTORE_B64" | base64 --decode > "$keystore"
unset FORK_ANDROID_KEYSTORE_B64
mkdir signed
for arch in aarch64 armv7 x86_64 universal; do
    apk="rustdesk-$VERSION-$arch.apk"
    "$tools/apksigner" sign --ks "$keystore" --ks-type PKCS12 --ks-key-alias rustdesk \
        --ks-pass env:FORK_ANDROID_STORE_PASSWORD --key-pass env:FORK_ANDROID_STORE_PASSWORD \
        --v4-signing-enabled false --out "signed/$apk" "staging/android-stage-$arch/$apk"
done
unset FORK_ANDROID_STORE_PASSWORD
rm -f -- "$keystore"
trap - EXIT

for apk in signed/rustdesk-"$VERSION"-{aarch64,armv7,x86_64,universal}.apk; do
    echo "Checking $apk (versionCode $code)"
    certs=$("$tools/apksigner" verify --verbose --print-certs "$apk")
    grep -Fx 'Number of signers: 1' <<< "$certs"
    grep -Fx "Signer #1 certificate SHA-256 digest: $signer" <<< "$certs"
    badging=$("$tools/aapt2" dump badging "$apk")
    if [[ $badging != "package: name='com.carriez.flutter_hbb' versionCode='$code' "* || $badging == *application-debuggable* ]]; then
        echo "Unexpected package, versionCode or debuggable build: $apk" >&2
        exit 1
    fi
done
