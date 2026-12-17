#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$(id -u)" -ne 0 && test -w /dev/kvm && test -r /dev/kvm || exit 1
test "$(realpath .)" = "$(realpath "$TMPDIR")"
test -s client.apk && test -s message_pb2.py && test -s playback.py || exit 1
isolated() {
    test "$(ip -o link show | awk '{print $2}')" = 'lo:'
    test -z "$(ip -4 route list table all default)"
    test -z "$(ip -6 route list table all default)"
}
isolated
echo 'CLIENT_ISOLATION_OK network=loopback ipv4_default=0 ipv6_default=0'
export ANDROID_SERIAL=emulator-5554
pkg='com.carriez.flutter_hbb'
adb start-server
emulator -avd clientqa -port 5554 -no-window -no-snapshot -no-boot-anim -no-audio \
    -gpu swiftshader_indirect -accel on -memory 2560 >client-emulator.log 2>&1 &
emu=$!
cleanup() {
    local code=$?
    trap - EXIT
    if [[ ${installed:-0} == 1 ]]; then
        timeout 10 adb shell am force-stop "$pkg" >/dev/null || code=1
        timeout 25 adb uninstall "$pkg" | grep -Fx 'Success' || code=1
    fi
    kill "$emu" 2>/dev/null || true
    wait "$emu" 2>/dev/null || true
    adb kill-server || code=1
    rm -f -- client.apk client-emulator.log
    exit "$code"
}
trap cleanup EXIT
for _ in {1..120}; do
    kill -0 "$emu" || { echo 'CLIENT_EMULATOR_EXITED'; exit 1; }
    if [[ $(timeout 5 adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r') == 1 ]]; then break; fi
    sleep 2
done
test "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1
test "$(adb shell getprop ro.build.version.sdk | tr -d '\r')" = 33
test "$(adb shell getprop ro.product.cpu.abi | tr -d '\r')" = x86_64
test "$(adb devices | awk 'NR>1 && NF {print $1,$2}')" = "$ANDROID_SERIAL device"
test -z "$(adb shell pm list packages "$pkg" | tr -d '\r')"
echo 'CLIENT_EMULATOR_OK sdk=33 abi=x86_64 fresh=1'
adb shell input keyevent KEYCODE_WAKEUP
adb shell wm dismiss-keyguard
adb shell wm size 720x1280
adb shell wm density 280
adb shell settings put system screen_off_timeout 600000
adb install client.apk | grep -Fx 'Success'
installed=1
base=$(adb shell pm path "$pkg" | tr -d '\r')
[[ $base =~ ^package:/data/app/[A-Za-z0-9/_.=~-]+/base\.apk$ ]]
expected=$(sha256sum client.apk | cut -d' ' -f1)
actual=$(adb shell sha256sum "${base#package:}" | cut -d' ' -f1)
test "$actual" = "$expected"
echo "CLIENT_INSTALLED_OK digest=$actual"
adb logcat -b main -b system -b events -b crash -c
isolated
timeout 570 /usr/bin/python3 -IBu playback.py
isolated
echo 'CLIENT_FINAL_OK isolated=1'
