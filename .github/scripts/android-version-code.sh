#!/usr/bin/env bash
set -euo pipefail

# Match fdroid.yml; each component after major occupies two decimal places.
if [[ ! ${1:-} =~ ^v?([0-9]{1,4})\.([0-9]{1,2})\.([0-9]{1,2})(-([0-9]{1,2}))?$ ]]; then
    echo 'Expected an Android release tag X.Y.Z[-A] with Y, Z and A <= 99' >&2
    exit 1
fi
code=$((10#${BASH_REMATCH[1]} * 1000000 + 10#${BASH_REMATCH[2]} * 10000 + 10#${BASH_REMATCH[3]} * 100 + 10#${BASH_REMATCH[5]:-0}))

# Flutter 3.24.5 adds ABI_VERSION * 1000 to --build-number for --split-per-abi.
case ${2:-universal} in
    universal) offset=0 ;;
    armv7) offset=1000 ;;
    aarch64) offset=2000 ;;
    x86_64) offset=4000 ;;
    *) echo 'Unknown APK architecture' >&2; exit 1 ;;
esac
if (( code <= offset || code > 2100000000 )); then
    echo "Android versionCode out of range: $code (split offset $offset)" >&2
    exit 1
fi
echo "$((code - offset))"
