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
export QA_ANDROID_API=${QA_ANDROID_API:-30}
case $QA_ANDROID_API in 30|34|35) ;; *) die 'expected API 30, 34 or 35' ;; esac
image="system-images;android-$QA_ANDROID_API;google_apis;x86_64"
emulator=$ANDROID_HOME/emulator/emulator
adb=$ANDROID_HOME/platform-tools/adb
avdmanager=$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager
[[ -x $emulator && -x $adb && -x $avdmanager && -f $ANDROID_HOME/${image//;/\/}/system.img ]] ||
    die 'missing SDK tools or selected google_apis x86_64 image'
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || die 'KVM unavailable or inaccessible'

if [[ ! ${QA_SMOKE_HOME:-} ]]; then
    QA_SMOKE_HOME=$(mktemp -d "${RUNNER_TEMP:?}/qa15513.XXXXXXXX")
    export QA_SMOKE_HOME
    trap 'rm -rf -- "$QA_SMOKE_HOME"' EXIT
    # Only create namespaces as root. ADB, emulator and APK all stay inside;
    # exiting PID 1 also kills any surviving emulator/ADB children.
    sudo -n --preserve-env=GITHUB_ACTIONS,QA_RUNNER_ENV,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_SMOKE_HOME,JAVA_HOME,QA_ANDROID_API \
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
        if [[ ${launch_attempted:-} == yes ]]; then
            # Let crash_dump finish; never relaunch or replace the failure code.
            sleep 2 || :
            diagnose || printf 'Android smoke: diagnostic collector unavailable\n' >&3
        fi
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
printf 'Android smoke: API %s KVM and arm64-v8a native bridge available\n' "$QA_ANDROID_API" >&3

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
# Only allow fixed evidence labels, known symbols and validated app stack frames
# out of this collector. In particular, never copy exception messages or IDs.
diagnose() {
    python3 -I - "$adb" "$pkg" "${pid:-}" >&3 <<'PY'
import re, subprocess, sys

adb, pkg, observed = sys.argv[1:]
evidence = set()
def read(*args):
    try:
        return subprocess.check_output([adb, '-s', 'emulator-5554', *args],
            stderr=subprocess.DEVNULL, timeout=12).decode(errors='replace')
    except (OSError, subprocess.SubprocessError):
        evidence.add('incomplete-diagnostics')
        return ''

def belongs(name):
    return name == pkg or name.startswith(pkg + ':')

pids = {observed} if observed.isdecimal() else set()
reporters, starts, records = set(), set(), []
for line in read('shell', 'ps', '-A', '-o', 'PID,NAME').splitlines():
    fields = line.split()
    if len(fields) == 2 and belongs(fields[1]):
        pids.add(fields[0])
        evidence.add('main-process-present' if fields[1] == pkg else 'secondary-process-present')

# ApplicationExitInfo is package-scoped on API 30+. No other APK runs were
# made in this fresh AVD. Reasons remain useful even after log rotation.
reasons = {1:'self-exit', 2:'signal', 3:'low-memory', 4:'app-crash', 5:'native-crash',
           6:'ANR', 7:'init-failure', 9:'excessive-resources', 12:'dependency-died'}
for line in read('shell', 'dumpsys', 'activity', 'exit-info', pkg).splitlines():
    reason = re.search(r'\breason=(\d+)\b', line)
    if reason:
        evidence.add('exit:' + reasons.get(int(reason[1]), 'other'))
        status = re.search(r'\bstatus=(\d+)\b', line)
        if reason[1] in ('2', '5') and status:
            evidence.add({4:'SIGILL', 5:'SIGTRAP', 6:'SIGABRT', 7:'SIGBUS', 8:'SIGFPE',
                          9:'SIGKILL', 11:'SIGSEGV', 31:'SIGSYS'}.get(int(status[1]), 'other-native-status'))
    process = re.search(r'\bpid=(\d+)\b.*?\bprocess=([^\s,]+)', line)
    if process:
        pids.add(process[1])
        if process[2] != pkg:
            evidence.add('exit-process-name-differs')

logs = read('logcat', '-d', '-b', 'events', '-b', 'crash', '-b', 'main', '-b', 'system', '-v', 'brief', '*:V')
for line in logs.splitlines():
    entry = re.match(r'^[VDIWEFA]/([^ (]+)\s*\(\s*(\d+)\):\s*(.*)', line)
    if not entry:
        continue
    tag, source, msg = entry.groups()
    if tag in ('am_proc_start', 'am_proc_died', 'am_crash', 'am_anr', 'am_kill'):
        fields = msg.strip('[]').split(',')
        if len(fields) < 4:
            continue
        name = fields[3 if tag == 'am_proc_start' else 2].strip()
        if not belongs(name) and not (tag == 'am_proc_start' and pkg + '/' in msg):
            continue
        pids.add(fields[1].strip())
        evidence.add(tag)
        if tag == 'am_proc_start':
            if name == pkg:
                starts.add(fields[1].strip())
            else:
                evidence.add('launched-process-name-differs')
    if tag == 'AndroidRuntime' and msg.startswith('Process: ' + pkg + ','):
        pids.add(source)
    if tag == 'DEBUG' and ('>>> ' + pkg + ' <<<' in msg or msg == 'Cmdline: ' + pkg):
        reporters.add(source)
    records.append((source, tag, msg))
if len(starts) > 1:
    evidence.add('multiple-main-process-starts')

# A fatal tombstone is emitted by a different process. Include only a reporter
# whose header identified this app, not a system-wide search for errors.
text = '\n'.join(msg for source, tag, msg in records if source in pids or
                 (tag == 'DEBUG' and source in reporters))
patterns = {
    'bridge-rejection': r'(ndk.translation|native.?bridge|arm64|aarch64).{0,100}(unsupported|not supported|failed|cannot|incompatible)|unsupported (abi|instruction)',
    'bridge-stack-frame': r'#\d+\s+pc\s+.*libndk_translation\.so',
    'ELF-ABI-mismatch': r'wrong ELF class|unexpected e_machine|instead of EM_|bad ELF|incompatible ELF',
    'native-load-failure': r'dlopen failed|UnsatisfiedLinkError|could not load native',
    'missing-native-symbol': r'cannot locate symbol|undefined symbol',
    'JNI-failure': r'JNI DETECTED ERROR|JNI_ERR|No implementation found for|JNI_OnLoad|RegisterNatives failed',
    'Java-fatal': r'FATAL EXCEPTION', 'Dart-unhandled': r'Unhandled Exception|Dart Error',
    'Flutter-engine': r'flutter/runtime|flutter/shell|flutter engine|Dart VM|dart isolate',
    'Impeller': r'impeller', 'Vulkan': r'vulkan|VK_ERROR_|vkCreate', 'EGL-GLES': r'\bEGL|OpenGL|GLES',
    'graphics-failure': r'VK_ERROR_|EGL_BAD_|EGL_NOT_INITIALIZED|EGL_CONTEXT_LOST|(?:failed|unable to|could not).{0,80}(?:vulkan|EGL|impeller|GLES)',
    'Flutter-init-failure': r'(?:failed|could not|unable to).{0,80}(?:flutter|dart VM|isolate|kernel blob)|FlutterJNI.loadLibrary failed',
    'resource-pressure': r'OutOfMemoryError|out of memory|cannot allocate memory|ENOMEM|pthread_create failed|No space left|too many open files',
}
for label, pattern in patterns.items():
    if re.search(pattern, text, re.I):
        evidence.add(label)
for symbol in ('SIGILL', 'SIGSEGV', 'SIGABRT', 'SIGBUS', 'SIGTRAP', 'SIGFPE', 'SIGKILL', 'SIGSYS',
               'libndk_translation.so', 'libnativebridge.so', 'libflutter.so', 'libapp.so', 'librustdesk.so',
               'libvulkan.so', 'libEGL.so', 'libGLESv2.so', 'libart.so', 'libc.so', 'libc++_shared.so'):
    if symbol in text:
        evidence.add(symbol)
for name in re.findall(r'^(?:Caused by: )?((?:java|android|androidx|kotlin|io\.flutter)\.[A-Za-z0-9_$.]{1,100}(?:Exception|Error))(?=:|$)', text, re.M):
    evidence.add('exception:' + name)
for name, number in re.findall(r'^at (com\.carriez\.flutter_hbb\.[A-Za-z_$][A-Za-z0-9_$]{0,75})\.[\w$<>]+\([\w$]+\.(?:kt|java):(\d{1,6})\)$', text, re.M):
    evidence.add('frame:' + name + ':' + number)
print('Android smoke: evidence (not a diagnosis): ' + (', '.join(sorted(evidence)) or 'no matching evidence'))
PY
}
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
device logcat -b crash -b events -b main -b system -c >/dev/null
offline pre-launch
stage='am start command'
launch_attempted=yes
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
# Allow first visibility to lag am start, but never retry a lost PID or restart
# the app. The event checks below cover crashes/restarts before the first PID.
stage='initial launcher process query'
for _ in {1..12}; do
    pid_rc=0
    pid=$(guest pidof "$pkg") || pid_rc=$?
    if (( pid_rc == 0 )) && [[ -n $pid ]]; then break; fi
    if (( pid_rc > 1 )); then exit "$pid_rc"; fi
    sleep 1
done
stage='launcher process missing'
[[ -n $pid && $pid_rc == 0 ]]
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
grep -E 'ResumedActivity[:=]' <<<"$activities" | grep -F "$component"
stage='read crash and event logs'
events=$(device logcat -d -b crash -b events -v brief 'am_crash:I' 'am_anr:I' 'am_proc_died:I' 'AndroidRuntime:E' 'DEBUG:F' '*:S')
stage='package crash, process death or ANR detected'
[[ $events != *"$pkg"* ]]
stage='read process start events'
starts=$(device logcat -d -b events -v raw 'am_proc_start:I' '*:S')
stage='launcher restarted before initial process observation'
awk -F, -v pkg="$pkg" -v pid="$pid" '$4 == pkg && ($2 != pid || ++seen > 1) {exit 1}' <<<"$starts"
stage='read process runtime logs'
runtime=$(device logcat -d -b main -b crash --pid="$pid" -v brief '*:E')
stage='fatal signal, native load failure or unhandled exception detected'
[[ ! $runtime =~ FATAL\ EXCEPTION|Fatal\ signal|UnsatisfiedLinkError|Unhandled\ Exception ]]
offline final
printf 'Android smoke: PASS (arm64-v8a launcher resumed, stable for 30s, no crash or ANR detected)\n' >&3
