#!/usr/bin/env bash
set +x
set -euo pipefail
umask 077
die() { printf 'Android smoke: FAIL (%s)\n' "$1" >&2; exit 1; }
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   ${GITHUB_REPOSITORY:-} == KomeijiReimu/rustdesk && ${GITHUB_REF:-} == refs/heads/qa/continuity-install-15514 &&
   ${RUNNER_OS:-} == Linux && ${RUNNER_ARCH:-} == X64 && ${ImageOS:-} == ubuntu24 && $EUID != 0 && -z ${GH_TOKEN:-} ]] ||
    die 'requires hosted ubuntu-24.04 x64 without download credentials'
case ${QA_ANDROID_API:-} in 34|35) ;; *) die 'expected API 34 or 35' ;; esac
pkg=com.carriez.flutter_hbb.qa15514
apk=$(realpath -- packages/rustdesk-1.5.5-14-arm64-v8a-qa.apk)
image="system-images;android-$QA_ANDROID_API;google_apis;x86_64"
emulator=$ANDROID_HOME/emulator/emulator
adb=$ANDROID_HOME/platform-tools/adb
avdmanager=$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die 'KVM unavailable or inaccessible'

if [[ -z ${QA_SMOKE_HOME:-} ]]; then
    tools=$ANDROID_HOME/build-tools/36.0.0
    certs=$("$tools/apksigner" verify --verbose --print-certs "$apk")
    grep -Fxq 'Number of signers: 1' <<< "$certs" || die 'unexpected signer count'
    grep -Eq '^Signer #1 certificate DN: .*CN=Android Debug(,|$)' <<< "$certs" || die 'unexpected QA signer'
    grep -E '^Signer #1 certificate SHA-256 digest: [[:xdigit:]]{64}$' <<< "$certs"
    badging=$("$tools/aapt2" dump badging "$apk")
    [[ $badging == "package: name='$pkg' versionCode='1050514' versionName='1.5.5-14'"* &&
       $badging != *application-debuggable* ]] || die 'unexpected package, version or build mode'
    grep -Eq "^native-code: 'arm64-v8a'[[:space:]]*$" <<< "$badging" || die 'expected only arm64-v8a'
    unzip -tq "$apk" lib/arm64-v8a/librustdesk.so >/dev/null
    printf 'Verified %s 1.5.5-14 (1050514), release mode, ARM64, disposable QA signature\n' "$pkg"

    QA_SMOKE_HOME=$(mktemp -d "${RUNNER_TEMP:?}/qa15514.XXXXXXXX")
    export QA_SMOKE_HOME
    # Root creates the namespaces only. Exiting PID 1 also kills ADB and the emulator.
    sudo -n --preserve-env=GITHUB_ACTIONS,GITHUB_REPOSITORY,GITHUB_REF,RUNNER_ENVIRONMENT,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_SMOKE_HOME,JAVA_HOME,QA_ANDROID_API \
        unshare --net --pid --fork --kill-child --mount-proc /bin/bash -ec '
            ip link set lo up
            exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups --no-new-privs /bin/bash "$@"
        ' _ "$0"
    exit 0
fi

[[ $$ == 1 ]] || die 'missing private PID namespace'
export HOME=$QA_SMOKE_HOME ANDROID_SDK_ROOT=$ANDROID_HOME
export ANDROID_USER_HOME=$HOME/.android ANDROID_AVD_HOME=$HOME/.android/avd TMPDIR=$HOME
unset ADB_SERVER_SOCKET ANDROID_ADB_SERVER_ADDRESS ANDROID_ADB_SERVER_PORT ANDROID_SERIAL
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
avd=$(device emu avd name | tr -d '\r')
[[ ${avd%%$'\n'*} == qa15514 && $(guest getprop ro.build.version.sdk) == "$QA_ANDROID_API" ]]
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
stage='fresh arm64-v8a install'
device install --user 0 --abi arm64-v8a "$apk"
stage='installed package or primary ABI mismatch'
guest dumpsys package "$pkg" | grep -F 'primaryCpuAbi=arm64-v8a' >/dev/null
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
printf 'Isolated QA activity resumed after cold start; process stable for 30s\n' >&3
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
