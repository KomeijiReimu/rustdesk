#!/usr/bin/env bash
# bash android-smoke.sh <verified arm64 Release APK> on a disposable hosted VM only.
set +x
set -euo pipefail
umask 077
die() { printf 'Android smoke: FAIL (%s)\n' "$1" >&2; exit 1; }
[[ ${GITHUB_ACTIONS:-} == true && ${QA_RUNNER_ENV:-} == github-hosted &&
   ${RUNNER_OS:-} == Linux && ${RUNNER_ARCH:-} == X64 && ${ImageOS:-} == ubuntu24 && $EUID != 0 ]] ||
    die 'requires GitHub-hosted ubuntu-24.04 x64'
[[ $# == 1 && -f $1 && -s $1 && -r $1 ]] || die 'expected one verified APK'
apk=$(realpath -- "$1")
export ANDROID_HOME=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
image='system-images;android-30;google_apis;x86_64'
emulator=$ANDROID_HOME/emulator/emulator
adb=$ANDROID_HOME/platform-tools/adb
avdmanager=$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager
[[ -x $emulator && -x $adb && -x $avdmanager && -f $ANDROID_HOME/${image//;/\/}/system.img ]] ||
    die 'missing SDK tools or API 30 google_apis x86_64 image'
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die 'KVM unavailable or inaccessible'

if [[ ! ${QA_SMOKE_HOME:-} ]]; then
    QA_SMOKE_HOME=$(mktemp -d "${RUNNER_TEMP:?}/qa15513.XXXXXXXX")
    export QA_SMOKE_HOME
    trap 'rm -rf -- "$QA_SMOKE_HOME"' EXIT
    # Only create namespaces as root. ADB, emulator and APK all stay inside;
    # exiting PID 1 also kills any surviving emulator/ADB children.
    sudo -n --preserve-env=GITHUB_ACTIONS,QA_RUNNER_ENV,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_SMOKE_HOME,JAVA_HOME \
        unshare --net --pid --fork --kill-child --mount-proc /bin/bash -ec '
            ip link set lo up
            exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups --no-new-privs /bin/bash "$@"
        ' _ "$0" "$apk"
    exit 0
fi

[[ $$ == 1 ]] || die 'missing private PID namespace'
export HOME=$QA_SMOKE_HOME ANDROID_SDK_ROOT=$ANDROID_HOME
export ANDROID_USER_HOME=$HOME/.android ANDROID_AVD_HOME=$HOME/.android/avd TMPDIR=$HOME
unset ADB_SERVER_SOCKET ANDROID_ADB_SERVER_ADDRESS ANDROID_ADB_SERVER_PORT ANDROID_SERIAL
# Never echo emulator, package manager, activity or logcat output to Actions.
exec 3>&2 2>/dev/null
stage='namespace isolation'
trap 'printf "Android smoke: FAIL (%s)\n" "$stage" >&3' ERR
isolated() {
    [[ $(ip -o link show | awk -F": " '{print $2}') == lo ]] &&
        [[ -z $(ip -4 route show default) && -z $(ip -6 route show default) ]]
}
isolated
stage='KVM acceleration unavailable'
"$emulator" -accel-check >/dev/null
stage='AVD creation'
mkdir -p "$ANDROID_AVD_HOME"
"$avdmanager" create avd -n qa15513 -k "$image" -d pixel_2 <<<no >/dev/null
device() { timeout 90 "$adb" -s emulator-5554 "$@"; }
guest() { device shell -n "$@"; }
stage='isolated ADB startup'
"$adb" --one-device emulator-5554 start-server >/dev/null
stage='emulator boot with KVM'
"$emulator" -avd qa15513 -port 5554 -accel on -gpu swiftshader_indirect -no-window \
    -no-snapshot -no-audio -no-boot-anim -no-metrics </dev/null >/dev/null &
emu_pid=$!
trap 'kill "$emu_pid" 2>/dev/null || :' EXIT
deadline=$((SECONDS + 300))
until [[ $(guest getprop sys.boot_completed) == 1 ]]; do
    kill -0 "$emu_pid"
    (( SECONDS < deadline ))
    sleep 3
done
stage='unexpected emulator'
avd=$(device emu avd name | tr -d '\r')
[[ ${avd%%$'\n'*} == qa15513 ]]
stage='arm64-v8a translation unsupported'
[[ ,$(guest getprop ro.product.cpu.abilist64), == *,arm64-v8a,* ]]
[[ $(guest getprop ro.dalvik.vm.native.bridge) == libndk_translation.so ]]
printf 'Android smoke: KVM and arm64-v8a native bridge available\n'

stage='offline verification'
guest cmd connectivity airplane-mode enable >/dev/null
guest svc wifi disable >/dev/null
guest svc data disable >/dev/null
offline() {
    local routes
    isolated && [[ $(guest settings get global airplane_mode_on) == 1 ]] &&
        routes=$(guest 'ip -4 route show table all && ip -6 route show table all') &&
        [[ -n $routes && ! $routes =~ (^|$'\n')default[[:space:]] ]]
}
for _ in {1..15}; do offline && break; sleep 1; done
offline
printf 'Android smoke: loopback-only namespace, guest offline\n'
pkg=com.carriez.flutter_hbb.qa15513
stage='offline arm64-v8a install or package mismatch'
device install --abi arm64-v8a "$apk" >/dev/null
guest dumpsys package "$pkg" | grep -F 'primaryCpuAbi=arm64-v8a' >/dev/null
stage='launcher resolution'
intent=(-a android.intent.action.MAIN -c android.intent.category.LAUNCHER)
component=$(guest cmd package resolve-activity --brief "${intent[@]}" -p "$pkg" | tail -n 1)
[[ ${component%/*} == "$pkg" && ${component#*/} =~ ^[[:alnum:]_.]+$ && $component == */* ]]
guest wm dismiss-keyguard >/dev/null
device logcat -b crash -b events -b main -c >/dev/null
stage='pre-launch offline verification'
offline
stage='launcher start'
guest am start -W "${intent[@]}" -n "$component" | grep -Fx 'Status: ok' >/dev/null
stage='process stability'
pid=$(guest pidof "$pkg")
[[ $pid =~ ^[0-9]+$ ]]
for _ in {1..15}; do
    sleep 2
    [[ $(guest pidof "$pkg") == "$pid" ]]
done
stage='launcher not resumed'
guest dumpsys activity activities | grep -F 'ResumedActivity:' | grep -F "$component" >/dev/null
stage='runtime crash or ANR'
events=$(device logcat -d -b crash -b events -v brief 'am_crash:I' 'am_anr:I' 'am_proc_died:I' 'AndroidRuntime:E' 'DEBUG:F' '*:S')
[[ $events != *"$pkg"* ]]
runtime=$(device logcat -d -b main -b crash --pid="$pid" -v brief '*:E')
[[ ! $runtime =~ FATAL\ EXCEPTION|Fatal\ signal|UnsatisfiedLinkError|Unhandled\ Exception ]]
stage='final offline verification'
offline
printf 'Android smoke: PASS (arm64-v8a launcher resumed, stable for 30s, no crash or ANR detected)\n'
