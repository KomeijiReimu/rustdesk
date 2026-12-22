#!/usr/bin/env bash
# The workflow verifies the two release APKs before this offline upgrade.
set +x
set -euo pipefail
umask 077
die() { printf 'Android smoke: FAIL (%s)\n' "$1" >&2; exit 1; }
[[ $# == 0 ]] || die 'unexpected arguments'
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   ${GITHUB_REPOSITORY:-} == KomeijiReimu/rustdesk && ${GITHUB_REF:-} == refs/heads/qa/continuity-release-15514 &&
   ${RUNNER_OS:-} == Linux && ${RUNNER_ARCH:-} == X64 && ${ImageOS:-} == ubuntu24 && $EUID != 0 && -z ${GH_TOKEN:-} ]] ||
    die 'requires hosted ubuntu-24.04 x64 without download credentials'
case ${QA_ANDROID_API:-} in 34|35) ;; *) die 'expected API 34 or 35' ;; esac
case ${OLD_BUILD:-} in 12|13) ;; *) die 'expected previous build 12 or 13' ;; esac
pkg=com.carriez.flutter_hbb
previous=$(realpath -e -- packages/previous.apk)
apk=$(realpath -e -- packages/rustdesk-1.5.5-aarch64.apk)
[[ -f $previous && -r $previous && -s $previous && -f $apk && -r $apk && -s $apk ]] || die 'missing verified APK'
image="system-images;android-$QA_ANDROID_API;google_apis;x86_64"
emulator=$ANDROID_HOME/emulator/emulator
adb=$ANDROID_HOME/platform-tools/adb
avdmanager=$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die 'KVM unavailable or inaccessible'

if [[ -z ${QA_SMOKE_HOME:-} ]]; then
    runner_temp=$(realpath -e -- "${RUNNER_TEMP:?}")
    [[ $runner_temp != /tmp && $runner_temp != /tmp/* ]] || die 'requires runner workspace storage'
    QA_SMOKE_HOME=$(mktemp -d "$runner_temp/qa15514-smoke.XXXXXXXX")
    export QA_SMOKE_HOME
    trap 'rm -rf -- "$QA_SMOKE_HOME"' EXIT
    # Only namespace setup runs as host root. PID 1 exit tears down all children.
    sudo -n --preserve-env=GITHUB_ACTIONS,GITHUB_REPOSITORY,GITHUB_REF,RUNNER_ENVIRONMENT,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_SMOKE_HOME,JAVA_HOME,QA_ANDROID_API,OLD_BUILD \
        unshare --net --mount --pid --fork --kill-child --mount-proc /bin/bash -ec '
            ip link set lo up
            if [[ -d /dev/bus/usb ]]; then mount -t tmpfs -o size=1m,mode=000 tmpfs /dev/bus/usb; fi
            exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups --no-new-privs /bin/bash "$@"
        ' _ "$(realpath -e -- "$0")"
    exit 0
fi

[[ $$ == 1 ]] || die 'missing private PID namespace'
export HOME=$QA_SMOKE_HOME TMPDIR=$QA_SMOKE_HOME ANDROID_SDK_ROOT=$ANDROID_HOME
export ANDROID_USER_HOME=$HOME/.android ANDROID_EMULATOR_HOME=$HOME/.android ANDROID_AVD_HOME=$HOME/.android/avd
export JAVA_TOOL_OPTIONS="-Djava.io.tmpdir=$TMPDIR -Duser.home=$HOME"
unset ADB_SERVER_SOCKET ANDROID_ADB_SERVER_ADDRESS ANDROID_ADB_SERVER_PORT ANDROID_SERIAL ADB_VENDOR_KEYS
cd "$HOME"
# Only fixed progress labels leave the guest check, never activity output or logs.
exec 3>&1 >/dev/null 2>&1
stage='initialization'
finish() {
    local rc=$?
    if (( rc != 0 )); then printf 'Android smoke: FAIL (%s; exit=%d)\n' "$stage" "$rc" >&3; fi
    if [[ -n ${emu_pid:-} ]]; then kill "$emu_pid" || :; fi
}
trap finish EXIT
isolated() {
    local links defaults family
    stage='namespace isolation'
    links=$(ip -o link show | awk -F': ' '{print $2}')
    [[ $links == lo ]]
    for family in 4 6; do
        defaults=$(ip -"$family" route show table all exact default)
        [[ -z $defaults ]]
    done
}
isolated
stage='AVD creation and KVM check'
"$emulator" -accel-check
mkdir -p "$ANDROID_AVD_HOME"
"$avdmanager" create avd -n qa15514 -k "$image" -d pixel_2 <<<no
device() { timeout 90 "$adb" -s emulator-5554 "$@"; }
guest() { device shell -n "$@"; }
stage='isolated ADB startup'
"$adb" --one-device emulator-5554 start-server
stage='emulator boot with KVM'
"$emulator" -avd qa15514 -port 5554 -accel on -gpu swiftshader_indirect -no-window \
    -no-snapshot -no-audio -no-boot-anim -no-metrics </dev/null &
emu_pid=$!
deadline=$((SECONDS + 300))
until [[ $(guest getprop sys.boot_completed) == 1 ]]; do
    kill -0 "$emu_pid"
    (( SECONDS < deadline ))
    sleep 3
done
stage='unexpected emulator or API'
devices=$(timeout 30 "$adb" devices | awk 'NR>1 && NF {print $1, $2}')
[[ $devices == 'emulator-5554 device' ]]
avd=$(device emu avd name | tr -d '\r')
[[ ${avd%%$'\n'*} == qa15514 && $(guest getprop ro.build.version.sdk) == "$QA_ANDROID_API" ]]
[[ $(guest getprop ro.boot.qemu) == 1 || $(guest getprop ro.kernel.qemu) == 1 ]]
[[ $(guest getprop ro.product.cpu.abi) == x86_64 ]]
stage='arm64-v8a translation unavailable'
[[ ,$(guest getprop ro.product.cpu.abilist64), == *,arm64-v8a,* ]]
[[ $(guest getprop ro.dalvik.vm.native.bridge) == libndk_translation.so ]]

offline() {
    isolated
    stage='airplane mode or Wi-Fi state unconfirmed'
    for _ in {1..15}; do
        if [[ $(guest settings get global airplane_mode_on) == 1 ]] &&
            guest dumpsys wifi | grep -Ei '^[[:space:]]*wi-?fi is disabled' >/dev/null; then return 0; fi
        sleep 1
    done
    return 1
}
stage='disable guest connectivity'
guest cmd connectivity airplane-mode enable
guest svc wifi disable
guest svc data disable
offline
printf 'API %s: KVM, ARM64 translation, loopback-only namespace, airplane mode and Wi-Fi off verified\n' "$QA_ANDROID_API" >&3

# The package filter is a substring match. Require exactly one matching user-0 record.
package_uid() {
    guest cmd package list packages --user 0 -U --show-versioncode "$pkg" | awk -v pkg="$pkg" -v code="$1" '
        $1 == "package:" pkg {
            matches++
            for (i=2; i<=NF; i++) {
                if ($i ~ /^uid:[1-9][0-9]*$/) uid=$i
                if ($i == "versionCode:" code) version=1
            }
        }
        END {if (matches != 1 || !uid || !version) exit 1; print uid}'
}
first_install_time() {
    guest dumpsys package "$pkg" | awk -v pkg="$pkg" '
        $1 == "Package" && $2 ~ /^\[/ {selected=($2 == "[" pkg "]"); owner=1}
        selected && $1 == "User" {owner=($2 == "0:")}
        selected && owner && $1 ~ /^firstInstallTime=/ {
            sub(/^[[:space:]]*firstInstallTime=/, ""); stamp=$0; count++
        }
        END {
            if (count != 1 || stamp !~ /^[0-9]+-[0-9]+-[0-9]+ [0-9]+:[0-9]+:[0-9]+/) exit 1
            print stamp
        }'
}
stage='previous arm64-v8a install'
device install --user 0 --abi arm64-v8a "$previous"
stage='previous UID, versionCode or firstInstallTime'
uid_before=$(package_uid "10505$OLD_BUILD")
installed_before=$(first_install_time)
offline
stage='in-place arm64-v8a release upgrade'
device install -r --user 0 --abi arm64-v8a "$apk"
stage='upgraded UID, versionCode or firstInstallTime'
uid_after=$(package_uid 1050514)
installed_after=$(first_install_time)
[[ $uid_after == "$uid_before" && $installed_after == "$installed_before" ]]
stage='installed package or primary ABI mismatch'
guest dumpsys package "$pkg" | grep -F 'primaryCpuAbi=arm64-v8a' >/dev/null
printf 'PASS: release 10505%s to 1050514, UID and firstInstallTime retained\n' "$OLD_BUILD" >&3
stage='resolve launcher and HOME'
intent=(-a android.intent.action.MAIN -c android.intent.category.LAUNCHER)
component=$(guest cmd package resolve-activity --brief --user 0 "${intent[@]}" -p "$pkg" | tr -d '\r' | tail -n 1)
[[ $component == */* && ${component%/*} == "$pkg" && ${component#*/} =~ ^[[:alnum:]_.]+$ ]]
home=$(guest cmd package resolve-activity --brief --user 0 -a android.intent.action.MAIN -c android.intent.category.HOME | tr -d '\r' | tail -n 1)
home_pkg=${home%/*}
[[ $home == */* && $home_pkg =~ ^[[:alnum:]_.]+$ && $home_pkg != "$pkg" ]]
guest wm dismiss-keyguard
device logcat -b crash -b events -b main -b system -c
offline
stage='launcher did not start'
launch=$(guest am start -W --user 0 "${intent[@]}" -n "$component")
grep -Eq '^Status:[[:space:]]+ok[[:space:]]*$' <<< "$launch"
stage='launcher process missing or ambiguous'
pid=$(guest pidof "$pkg")
[[ $pid =~ ^[0-9]+$ ]]
same_process() {
    stage='launcher process died or restarted'
    [[ $(guest pidof "$pkg") == "$pid" ]]
}
wait_foreground() {
    local resumed
    for _ in {1..8}; do
        sleep 1
        same_process
        stage="$1: foreground transition not confirmed"
        resumed=$(guest dumpsys activity activities | awk '/^[[:space:]]*(top|m)?ResumedActivity[:=]/ {print}')
        if [[ $1 == HOME ]]; then
            if [[ $resumed == *" $home_pkg/"* && $resumed != *" $pkg/"* ]]; then return 0; fi
        elif [[ $resumed == *" $component "* ]]; then return 0; fi
    done
    return 1
}
check_logs() {
    local events starts runtime
    stage='package crash, process death or ANR'
    events=$(device logcat -d -b crash -b events -v brief 'am_crash:I' 'am_anr:I' 'am_proc_died:I' 'AndroidRuntime:E' 'DEBUG:F' '*:S')
    [[ $events != *"$pkg"* ]]
    stage='unexpected launcher process start'
    starts=$(device logcat -d -b events -v raw 'am_proc_start:I' '*:S')
    awk -F, -v pkg="$pkg" -v pid="$pid" '$4 == pkg && ($2 != pid || ++seen > 1) {exit 1}' <<< "$starts"
    stage='fatal signal, native load failure or unhandled exception'
    runtime=$(device logcat -d -b main -b crash --pid="$pid" -v brief '*:E')
    [[ ! $runtime =~ FATAL\ EXCEPTION|Fatal\ signal|UnsatisfiedLinkError|Unhandled\ Exception ]]
}
for _ in {1..15}; do sleep 2; same_process; done
wait_foreground launch
check_logs
printf 'Upgraded release activity resumed after cold start; process stable for 30s\n' >&3
stage='send HOME'
guest input keyevent KEYCODE_HOME
wait_foreground HOME
stage='restore launcher task'
guest am start --user 0 "${intent[@]}" -f 0x10200000 -n "$component"
wait_foreground resume
sleep 2
same_process
check_logs
offline
printf 'PASS: HOME and launcher resume, same process, no crash or ANR detected\n' >&3
