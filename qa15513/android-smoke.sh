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
exec 3>&1 >/dev/null 2>&1
# ERR is not inherited inside functions by default. EXIT also covers errexit
# there, without exposing the failing command, its arguments or its output.
finish() {
    local rc=$?
    if (( rc != 0 )); then
        printf 'Android smoke: FAIL (%s; exit=%d)\n' "$stage" "$rc" >&3
    fi
    if [[ -n ${emu_pid:-} ]]; then kill "$emu_pid" || :; fi
}
trap finish EXIT
isolated() {
    local links defaults family
    stage="$1: namespace link query"
    links=$(ip -o link show | awk -F': ' '{print $2}')
    stage="$1: namespace not loopback-only"
    [[ $links == lo ]]
    for family in 4 6; do
        stage="$1: namespace IPv$family route query"
        defaults=$(ip -"$family" route show table all exact default)
        stage="$1: namespace IPv$family default route present"
        [[ -z $defaults ]]
    done
}
isolated startup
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
printf 'Android smoke: KVM and arm64-v8a native bridge available\n' >&3

stage='enable airplane mode'
guest cmd connectivity airplane-mode enable >/dev/null
stage='disable Wi-Fi'
guest svc wifi disable >/dev/null
stage='disable cellular data'
guest svc data disable >/dev/null
# The guest can retain an Ethernet/default route to the emulator's virtual
# NAT. Its host process has only lo; check the actual guest radios separately.
offline() {
    local airplane wifi cellular attempt
    isolated "$1"
    for attempt in {1..15}; do
        stage="$1: airplane mode query"
        airplane=$(guest settings get global airplane_mode_on)
        stage="$1: Wi-Fi status query"
        wifi=$(guest dumpsys wifi | awk '
            !seen && tolower($0) ~ /^[[:space:]]*wi-?fi is / {print tolower($3); seen=1}')
        stage="$1: cellular status query"
        # API 30 TelephonyRegistry current state, not its historical log.
        # STATE_POWER_OFF=3, DATA_DISCONNECTED=0 (or UNKNOWN=-1 when off).
        cellular=$(guest dumpsys telephony.registry | awk '
            /^[[:space:]]*mServiceState=/ {radio++; if ($0 !~ /mVoiceRegState=3([^0-9]|$)/) on=1}
            /^[[:space:]]*mDataConnectionState=/ {data++; if ($0 !~ /=(0|-1)([^0-9]|$)/) connected=1}
            END {if (!radio || !data) print "unknown"; else if (on) print "on";
                 else if (connected) print "connected"; else print "off"}')
        if [[ $airplane != 1 ]]; then stage="$1: airplane mode not confirmed"
        elif [[ -z $wifi ]]; then stage="$1: Wi-Fi state unavailable"
        elif [[ $wifi != disabled ]]; then stage="$1: Wi-Fi off not confirmed"
        elif [[ $cellular == unknown ]]; then stage="$1: cellular state unavailable"
        elif [[ $cellular == on ]]; then stage="$1: cellular radio not powered off"
        elif [[ $cellular != off ]]; then stage="$1: cellular data not disconnected"
        else return 0; fi
        sleep 1
    done
    return 1
}
offline pre-install
printf 'Android smoke: namespace lo only, no IPv4/IPv6 default; airplane mode on, Wi-Fi and cellular off\n' >&3
pkg=com.carriez.flutter_hbb.qa15513
stage='offline arm64-v8a install'
device install --abi arm64-v8a "$apk" >/dev/null
stage='installed package or primary ABI mismatch'
guest dumpsys package "$pkg" | grep -F 'primaryCpuAbi=arm64-v8a' >/dev/null
stage='launcher resolution command'
intent=(-a android.intent.action.MAIN -c android.intent.category.LAUNCHER)
component=$(guest cmd package resolve-activity --brief --user 0 "${intent[@]}" -p "$pkg" | tr -d '\r' | tail -n 1)
stage='missing or unexpected launcher component'
[[ ${component%/*} == "$pkg" && ${component#*/} =~ ^[[:alnum:]_.]+$ && $component == */* ]]
stage='dismiss keyguard'
guest wm dismiss-keyguard >/dev/null
stage='clear smoke log buffers'
device logcat -b crash -b events -b main -c >/dev/null
offline pre-launch
stage='am start command'
launch_rc=0
launch=$(guest am start -W --user 0 "${intent[@]}" -n "$component" 2>&1) || launch_rc=$?
case "$launch" in
    *'Status: timeout'*) stage='am start activity timeout'; exit 1 ;;
    *SecurityException*|*'Permission Denial'*) stage='am start permission denied'; exit 1 ;;
    *'Error type 3'*|*'unable to resolve Intent'*) stage='am start activity not found'; exit 1 ;;
esac
if (( launch_rc != 0 )); then exit "$launch_rc"; fi
stage='am start did not report success'
grep -Eq '^Status:[[:space:]]+ok[[:space:]]*$' <<<"$launch"
printf 'Android smoke: installed arm64-v8a package and launched resolved activity\n' >&3
stage='launcher process missing'
pid=$(guest pidof "$pkg")
stage='unexpected launcher process count'
[[ $pid =~ ^[0-9]+$ ]]
for _ in {1..15}; do
    sleep 2
    stage='launcher process lost'
    current=$(guest pidof "$pkg")
    stage='launcher process restarted'
    [[ $current == "$pid" ]]
done
stage='activity state query'
activities=$(guest dumpsys activity activities)
stage='launcher not resumed'
grep -F 'ResumedActivity:' <<<"$activities" | grep -F "$component"
stage='read crash and event logs'
events=$(device logcat -d -b crash -b events -v brief 'am_crash:I' 'am_anr:I' 'am_proc_died:I' 'AndroidRuntime:E' 'DEBUG:F' '*:S')
stage='package crash, process death or ANR detected'
[[ $events != *"$pkg"* ]]
stage='read process runtime logs'
runtime=$(device logcat -d -b main -b crash --pid="$pid" -v brief '*:E')
stage='fatal signal, native load failure or unhandled exception detected'
[[ ! $runtime =~ FATAL\ EXCEPTION|Fatal\ signal|UnsatisfiedLinkError|Unhandled\ Exception ]]
offline final
printf 'Android smoke: PASS (arm64-v8a launcher resumed, stable for 30s, no crash or ANR detected)\n' >&3
