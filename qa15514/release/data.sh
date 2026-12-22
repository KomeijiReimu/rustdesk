#!/usr/bin/env bash
# The workflow verifies the three release APKs before this offline upgrade.
set +x
set -euo pipefail
umask 077
die() { printf 'Android data: FAIL (%s)\n' "$1" >&2; exit 1; }
[[ $# == 0 ]] || die 'unexpected arguments'
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   ${GITHUB_REPOSITORY:-} == KomeijiReimu/rustdesk && ${GITHUB_REF:-} == refs/heads/qa/continuity-release-15514 &&
   ${RUNNER_OS:-} == Linux && ${RUNNER_ARCH:-} == X64 && ${ImageOS:-} == ubuntu24 && $EUID != 0 && -z ${GH_TOKEN:-} ]] ||
    die 'requires hosted ubuntu-24.04 x64 without download credentials'
[[ ${QA_ANDROID_API:-} == 33 ]] || die 'expected API 33'
case ${OLD_BUILD:-} in 12|13) ;; *) die 'expected previous build 12 or 13' ;; esac
apks=()
for apk in packages/previous.apk packages/rustdesk-1.5.5-universal.apk packages/rustdesk-1.5.5-x86_64.apk; do
    [[ -f $apk && -r $apk && -s $apk ]] || die 'missing verified APK'
    apks+=("$(realpath -e -- "$apk")")
done
image='system-images;android-33;default;x86_64'
emulator=$ANDROID_HOME/emulator/emulator
adb=$ANDROID_HOME/platform-tools/adb
avdmanager=$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager
[[ -x $emulator && -x $adb && -x $avdmanager && -s $ANDROID_HOME/${image//;/\/}/system.img ]] ||
    die 'missing SDK tools or API 33 default x86_64 image'
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die 'KVM unavailable or inaccessible'

if [[ -z ${QA_DATA_HOME:-} ]]; then
    runner_temp=$(realpath -e -- "${RUNNER_TEMP:?}")
    [[ $runner_temp != /tmp && $runner_temp != /tmp/* ]] || die 'requires runner workspace storage'
    QA_DATA_HOME=$(mktemp -d "$runner_temp/qa15514-data.XXXXXXXX")
    export QA_DATA_HOME
    trap 'rm -rf -- "$QA_DATA_HOME"' EXIT
    # Only namespace setup runs as host root. PID 1 exit tears down all children.
    sudo -n --preserve-env=GITHUB_ACTIONS,GITHUB_REPOSITORY,GITHUB_REF,RUNNER_ENVIRONMENT,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_DATA_HOME,JAVA_HOME,QA_ANDROID_API,OLD_BUILD \
        unshare --net --mount --pid --fork --kill-child --mount-proc /bin/bash -ec '
            ip link set lo up
            if [[ -d /dev/bus/usb ]]; then mount -t tmpfs -o size=1m,mode=000 tmpfs /dev/bus/usb; fi
            exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups --no-new-privs /bin/bash "$@"
        ' _ "$(realpath -e -- "$0")"
    exit 0
fi

[[ $$ == 1 ]] || die 'missing private PID namespace'
export HOME=$QA_DATA_HOME TMPDIR=$QA_DATA_HOME ANDROID_SDK_ROOT=$ANDROID_HOME
export ANDROID_USER_HOME=$HOME/.android ANDROID_EMULATOR_HOME=$HOME/.android ANDROID_AVD_HOME=$HOME/.android/avd
export JAVA_TOOL_OPTIONS="-Djava.io.tmpdir=$TMPDIR -Duser.home=$HOME"
unset ADB_SERVER_SOCKET ANDROID_ADB_SERVER_ADDRESS ANDROID_ADB_SERVER_PORT ANDROID_SERIAL ADB_VENDOR_KEYS
cd "$HOME"
# Only report fixed stage labels, not package dumps, device output or marker contents.
exec 3>&1 >/dev/null 2>&1
stage='network isolation'
finish() {
    local rc=$?
    if (( rc != 0 )); then printf 'Android data: FAIL (%s; exit=%d)\n' "$stage" "$rc" >&3; fi
    if [[ -n ${emu_pid:-} ]]; then kill "$emu_pid" || :; fi
}
trap finish EXIT
isolated() {
    local links routes family
    links=$(ip -o link show | awk -F': ' '{print $2}')
    [[ $links == lo ]]
    for family in 4 6; do
        routes=$(ip -"$family" route show table all exact default)
        [[ -z $routes ]]
    done
}
isolated
stage='KVM and fresh AOSP AVD'
"$emulator" -accel-check
mkdir -p "$ANDROID_AVD_HOME"
"$avdmanager" create avd -n qa15514data -k "$image" -d pixel -p "$ANDROID_AVD_HOME/qa15514data.avd" <<<no
[[ -s $ANDROID_AVD_HOME/qa15514data.avd/config.ini ]]
stage='isolated ADB and emulator boot'
serial=emulator-5554
device() { timeout 120 "$adb" -s "$serial" "$@"; }
guest() { device shell -n "$@"; }
timeout 30 "$adb" --one-device "$serial" start-server
"$emulator" -avd qa15514data -port 5554 -accel on -gpu swiftshader_indirect -wipe-data \
    -no-window -no-snapshot -no-audio -no-boot-anim -no-metrics </dev/null &
emu_pid=$!
deadline=$((SECONDS + 300))
until [[ $(guest getprop sys.boot_completed) == 1 ]]; do
    kill -0 "$emu_pid"
    (( SECONDS < deadline ))
    sleep 3
done
verify_guest() {
    local devices avd
    isolated
    kill -0 "$emu_pid"
    devices=$(timeout 30 "$adb" devices | awk 'NR>1 && NF {print $1, $2}')
    [[ $devices == "$serial device" ]]
    avd=$(device emu avd name | tr -d '\r')
    [[ ${avd%%$'\n'*} == qa15514data ]]
    [[ $(guest getprop ro.boot.qemu) == 1 || $(guest getprop ro.kernel.qemu) == 1 ]]
    [[ $(guest getprop ro.build.version.sdk) == 33 && $(guest getprop ro.product.cpu.abi) == x86_64 ]]
}
stage='verify sole disposable emulator before guest root'
verify_guest
stage='AOSP guest root'
device root
device wait-for-device
verify_guest
[[ $(guest id -u) == 0 ]]
pkg=com.carriez.flutter_hbb
stage='verify clean image'
existing=$(guest pm list packages -u "$pkg")
[[ -z $existing ]]
printf 'Android data: isolated KVM API 33 default x86_64, fresh guest, no app launch\n' >&3

labels=("1.5.5-$OLD_BUILD x86_64" '1.5.5-14 universal' '1.5.5-14 x86_64')
codes=("10505$OLD_BUILD" 1050514 1050514)
file=/data/user/0/$pkg/.qa15514-upgrade-check
marker="qa15514-$(date +%s%N)"
for i in "${!apks[@]}"; do
    label=${labels[i]}
    stage="$label: isolated target"
    verify_guest
    stage="$label: install"
    if (( i == 0 )); then
        device install "${apks[i]}"
    else
        device install -r "${apks[i]}"
    fi
    # The final two builds share a versionCode. Check actual installed bytes too.
    stage="$label: installed base APK digest"
    base=$(guest pm path "$pkg")
    [[ $base =~ ^package:/data/app/[a-zA-Z0-9_./=~+-]+/base\.apk$ ]]
    installed=$(guest sha256sum "${base#package:}")
    expected=$(sha256sum < "${apks[i]}")
    [[ ${installed%% *} == "${expected%% *}" ]]
    stage="$label: versionCode and unlaunched package"
    dump=$(guest dumpsys package "$pkg")
    code=$(awk '/^[[:space:]]*versionCode=/ {split($1, field, "="); print field[2]}' <<<"$dump")
    [[ $code == "${codes[i]}" ]]
    grep -Eq '^[[:space:]]*User 0: .*installed=true .*stopped=true .*notLaunched=true' <<<"$dump"
    stage="$label: firstInstallTime"
    first=$(awk -F= '/^[[:space:]]*firstInstallTime=/ {print $2}' <<<"$dump")
    [[ $first =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}\ [0-9]{2}:[0-9]{2}:[0-9]{2}$ ]]
    if (( i == 0 )); then
        baseline=$first
        stage="$label: seed private marker"
        guest "umask 077; test ! -e '$file' && echo '$marker' > '$file'"
        result='baseline recorded'
    else
        [[ $first == "$baseline" ]]
        result='preserved'
    fi
    stage="$label: private marker"
    actual=$(guest cat "$file")
    [[ $actual == "$marker" ]]
    printf 'Android data: PASS %s versionCode=%s installed digest matched; firstInstallTime and private marker %s\n' \
        "$label" "$code" "$result" >&3
done
