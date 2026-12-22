#!/usr/bin/env bash
set -euo pipefail
[[ $RUNNER_ENVIRONMENT == github-hosted && $RUNNER_OS == Linux && -z ${GH_TOKEN:-} ]]
tools=$ANDROID_HOME/build-tools/36.0.0
for apk in packages/*.apk; do
  code=1050514
  case $apk in
    */previous.apk) code="10505${OLD_BUILD}"; if [[ $TASK == data ]]; then abi=x86_64; else abi=arm64-v8a; fi ;;
    *-aarch64.apk) abi=arm64-v8a ;;
    *-armv7.apk) abi=armeabi-v7a ;;
    *-x86_64.apk) abi=x86_64 ;;
    *-universal.apk) abi='arm64-v8a armeabi-v7a x86_64' ;;
    *) exit 1 ;;
  esac
  certs=$("$tools/apksigner" verify --verbose --print-certs "$apk")
  grep -Fx 'Number of signers: 1' <<<"$certs"
  grep -Fx 'Signer #1 certificate SHA-256 digest: c4123b597b601874238562ebec5639a04bedc7a0535c1392cb24725025ee3de1' <<<"$certs"
  badging=$("$tools/aapt2" dump badging "$apk")
  [[ $badging == "package: name='com.carriez.flutter_hbb' versionCode='$code' "* && $badging != *application-debuggable* ]]
  arch=$(unzip -Z1 "$apk" | awk -F/ '$1=="lib" && $3=="librustdesk.so" {print $2}' | LC_ALL=C sort | paste -sd' ')
  [[ $arch == "$abi" ]]
  echo "APK_OK $apk $code $arch"
done
