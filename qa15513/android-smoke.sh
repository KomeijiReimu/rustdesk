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
export QA_ANDROID_BASELINE=${QA_ANDROID_BASELINE-0}
case $QA_ANDROID_BASELINE in
    0) pkg=com.carriez.flutter_hbb.qa15513 ;;
    1) pkg=com.carriez.flutter_hbb ;;
    2) [[ $QA_ANDROID_API == 34 || $QA_ANDROID_API == 35 ]] || die 'release upgrade requires API 34 or 35'
       pkg=com.carriez.flutter_hbb ;;
    *) die 'QA_ANDROID_BASELINE must be 0, 1 or 2' ;;
esac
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
    sudo -n --preserve-env=GITHUB_ACTIONS,QA_RUNNER_ENV,RUNNER_OS,RUNNER_ARCH,ImageOS,ANDROID_HOME,QA_SMOKE_HOME,JAVA_HOME,QA_ANDROID_API,QA_ANDROID_BASELINE \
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

# sys.boot_completed can precede SIM initialization. Only cycle the radios
# before the APK exists, and only inside the verified loopback namespace.
sync_radios() {
    local sim attempt
    isolated pre-install
    stage='reset airplane mode before installation'
    guest cmd connectivity airplane-mode disable
    stage='wait for phone service'
    for attempt in {1..25}; do
        sim=$(guest getprop gsm.sim.state)
        if [[ $sim =~ (^|,)(READY|LOADED|ABSENT|PIN_REQUIRED|PUK_REQUIRED)(,|$) ]] &&
            guest service check phone | grep -q 'phone: found'; then break; fi
        sleep 1
    done
    # Give the phone service time to register its airplane-mode receiver.
    sleep 2
    stage='enable airplane mode'
    guest cmd connectivity airplane-mode enable
    stage='disable Wi-Fi'
    guest svc wifi disable
    stage='disable cellular data'
    guest svc data disable
}

# Read one current registry snapshot per slot. A missing SIM alone does not
# prove power-off. For stale/out-of-service records, require positive evidence
# from the modem power state or ServiceStateTracker, not absence of a network.
cellular_status() {
    local sims
    sims=$(guest getprop gsm.sim.state)
    guest 'dumpsys telephony.registry && echo __PHONE__ && dumpsys phone' | awk -v sims="$sims" '
        function off(s) {return s ~ /voiceregstate[ =:]+(3([^0-9]|$)|(state_)?power_off)/}
        BEGIN {split(sims, sim, ","); slot=0}
        {s=tolower($0)}
        /^__PHONE__$/ {phone=1; next}
        !phone && s ~ /^[[:space:]]*phone[[:space:]]*id[ =:]+[0-9]+/ {
            sub(/^[^0-9]*/, "", s); slot=s+0; next
        }
        !phone && s ~ /^[[:space:]]*mservicestate[ =:]/ && !(slot in service) {
            service[slot]=off(s); next
        }
        !phone && s ~ /^[[:space:]]*mdataconnectionstate[ =:]/ && !(slot in data) {
            data[slot]=(s ~ /state[ =:]+(0|-1|disconnected|data_disconnected)([^a-z0-9_]|$)/); next
        }
        phone && s ~ /^[[:space:]]*mss[ =:]+.*voiceregstate/ {tracker++; if (off(s)) trackerOff++}
        s ~ /^[[:space:]]*mradio(power)?state[ =:]+/ {
            isOff=(s ~ /state[ =:]+(0|radio_(power_)?off|off)([^a-z0-9_]|$)/)
            if (s ~ /state[ =:]+(1|radio_(power_)?on|on)([^a-z0-9_]|$)/) powerOn++
            if (phone) {modems++; if (isOff) modemOff++}
            else if (!(slot in power)) power[slot]=isOff
        }
        END {
            for (i in service) {
                if (!(i in data)) missing++; else if (!data[i]) connected++
                if (sim[i+1]=="ABSENT") empty++; else active++
                if (service[i] || power[i]) {powered++; if (sim[i+1]!="ABSENT") activeOff++}
            }
            for (i in data) if (!(i in service)) missing++
            slots=active+empty
            state="unconfirmed"
            if (!slots || missing) state="unknown"
            else if (connected) state="connected"
            else if (powerOn) state="on"
            else if ((active ? activeOff==active : powered==slots) ||
                     (modems==slots && modemOff==slots) || (tracker==slots && trackerOff==slots)) state="off"
            printf "%s active=%d empty=%d registry-off=%d data-not-off=%d missing=%d modem-off=%d/%d power-on=%d tracker-off=%d/%d\n", state, active, empty, powered, connected, missing, modemOff, modems, powerOn, trackerOff, tracker
        }'
}
# The guest can retain an Ethernet/default route to the emulator's virtual
# NAT. Its host process has only lo; check the actual guest radios separately.
offline() {
    local airplane wifi cellular counts attempt
    isolated "$1"
    for attempt in {1..15}; do
        stage="$1: airplane mode query"
        airplane=$(guest settings get global airplane_mode_on)
        stage="$1: Wi-Fi status query"
        wifi=$(guest dumpsys wifi | awk '
            !seen && tolower($0) ~ /^[[:space:]]*wi-?fi is / {print tolower($3); seen=1}')
        stage="$1: cellular status query"
        counts=$(cellular_status)
        cellular=${counts%% *}
        if [[ $airplane != 1 ]]; then stage="$1: airplane mode not confirmed"
        elif [[ -z $wifi ]]; then stage="$1: Wi-Fi state unavailable"
        elif [[ $wifi != disabled ]]; then stage="$1: Wi-Fi off not confirmed"
        elif [[ $cellular == unknown ]]; then stage="$1: cellular state unavailable"
        elif [[ $cellular == connected ]]; then stage="$1: cellular data not disconnected"
        elif [[ $cellular != off ]]; then stage="$1: cellular power-off not confirmed"
        else return 0; fi
        if (( attempt == 1 || attempt == 15 )); then
            printf 'Android smoke: %s; cellular %s\n' "$stage" "$counts" >&3
        fi
        sleep 1
    done
    return 1
}
sync_radios
offline pre-install
printf 'Android smoke: namespace lo only, no IPv4/IPv6 default; airplane mode on, Wi-Fi and cellular off\n' >&3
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
starts, records = set(), []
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
    if tag != 'DEBUG':
        records.append((source, msg))
if len(starts) > 1:
    evidence.add('multiple-main-process-starts')

# Bind each crash-buffer report to the exact process header, not just to a
# matching substring or reporter PID. Reset on a new report or process.
active, tombstones = {}, []
for line in read('logcat', '-d', '-b', 'crash', '-v', 'brief', 'DEBUG:F', '*:S').splitlines():
    entry = re.fullmatch(r'F/DEBUG\s*\(\s*([0-9]+)\):\s*(.*)', line)
    if not entry:
        continue
    source, msg = entry.groups()
    if msg.startswith(('*** ***', 'Cmdline:', 'pid:')):
        active.pop(source, None)
        header = re.fullmatch(r'pid:\s*([0-9]+),\s*tid:\s*[0-9]+,.*>>>\s*(\S+)\s*<<<\s*', msg)
        if header and header[2] == pkg and (not pids or header[1] in pids):
            active[source] = []
            tombstones.append(active[source])
    elif source in active:
        active[source].append(msg)

modules = {'libndk_translation.so', 'libhoudini.so', 'libnativebridge.so', 'libflutter.so',
           'libapp.so', 'librustdesk.so', 'libvulkan.so', 'libEGL.so', 'libGLESv2.so',
           'libart.so', 'libc.so', 'libc++_shared.so', 'libdl.so', 'libm.so', 'linker64'}
for report in tombstones:
    # Only debuggerd backtrace PCs are module-relative. Never print registers,
    # fault addresses, symbol names, build IDs, file paths or unknown modules.
    frames, top, tracing = [], 'unknown', False
    for msg in report:
        if msg.rstrip() == 'backtrace:':
            tracing = True
            continue
        if not tracing:
            continue
        frame = re.fullmatch(r'#([0-9]{2,3})\s+pc\s+([0-9a-fA-F]{1,16})\s+(\S+)(?:\s.*)?', msg)
        if not frame:
            break
        number, offset = int(frame[1]), int(frame[2], 16)
        module = frame[3].rsplit('/', 1)[-1].rsplit('!', 1)[-1]
        if number >= 16 or offset > 0xffffffff or module not in modules:
            continue
        if number == 0:
            top = 'yes' if module in ('libndk_translation.so', 'libhoudini.so') else 'no'
        frames.append(f'#{number:02d} {module} pc+0x{offset:x}')
    print('Android smoke: app tombstone frame-0-in-translator=' + top + '; ' +
          (', '.join(frames) or 'no allowlisted relative PCs'))
    for code in ('ILL_ILLOPC', 'ILL_ILLOPN', 'ILL_ILLADR', 'ILL_ILLTRP', 'ILL_PRVOPC', 'ILL_PRVREG', 'ILL_COPROC', 'ILL_BADSTK'):
        if any(msg.startswith('signal 4 (SIGILL)') and '(' + code + ')' in msg for msg in report):
            evidence.add('SIGILL:' + code)

if not tombstones and 'exit:native-crash' in evidence:
    evidence.add('app-tombstone-unavailable')
app_text = '\n'.join(msg for source, msg in records if source in pids)
text = app_text + ''.join('\n' + msg for report in tombstones for msg in report)
# A SIGILL alone does not identify a missing CPU feature. Only classify
# unsupported operations if an explicit diagnostic names the operation.
unsupported = {
    'instruction': r'instruction|opcode', 'syscall': r'syscall|system call',
    'CPU-feature': r'cpu (?:feature|extension)|isa extension', 'ABI': r'abi|architecture',
    'relocation': r'relocation', 'signal': r'signal', 'ioctl': r'ioctl',
}
for kind, words in unsupported.items():
    if re.search(r'\b(?:unsupported|unimplemented) (?:arm64 |aarch64 )?(?:' + words +
                 r')\b|\b(?:' + words + r')\b.{0,48}\b(?:not supported|unsupported|not implemented)\b', text, re.I):
        evidence.add('unsupported:' + kind)
if tombstones and 'SIGILL' in text and not any(label.startswith('unsupported:') for label in evidence):
    evidence.add('unsupported:undetermined')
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
for symbol in ('SIGILL', 'SIGSEGV', 'SIGABRT', 'SIGBUS', 'SIGTRAP', 'SIGFPE', 'SIGKILL', 'SIGSYS', *modules):
    if symbol in text:
        evidence.add(symbol)
for name in re.findall(r'^(?:Caused by: )?((?:java|android|androidx|kotlin|io\.flutter)\.[A-Za-z0-9_$.]{1,100}(?:Exception|Error))(?=:|$)', app_text, re.M):
    evidence.add('exception:' + name)
for name, number in re.findall(r'^at (com\.carriez\.flutter_hbb\.[A-Za-z_$][A-Za-z0-9_$]{0,75})\.[\w$<>]+\([\w$]+\.(?:kt|java):(\d{1,6})\)$', app_text, re.M):
    evidence.add('frame:' + name + ':' + number)
print('Android smoke: evidence (not a diagnosis): ' + (', '.join(sorted(evidence)) or 'no matching evidence'))
PY
}
# Keep user 0's UID, version code and installed APK path private. The package
# filter is a substring match, and Android's generated paths can contain '='.
package_identity() {
    guest cmd package list packages --user 0 -f -U --show-versioncode "$1" | awk -v pkg="$1" '
        $1 ~ /^package:\/.*\.apk=/ {
            name=$1; sub(/^.*=/, "", name)
            if (name != pkg) next
            matches++; path=$1; sub(/=[^=]+$/, "", path)
            for (i=2; i<=NF; i++) {
                if ($i ~ /^uid:[1-9][0-9]*$/) uid=$i
                if ($i ~ /^versionCode:[0-9]+$/) version=$i
            }
        }
        END {if (matches != 1 || !uid || !version) exit 1; print uid, version, path}'
}
first_install_time() {
    # Only accept one timestamp for this package (global or user 0).
    guest dumpsys package "$1" | awk -v pkg="$1" '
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
if [[ $QA_ANDROID_BASELINE == 2 || ( $QA_ANDROID_API == 35 && $QA_ANDROID_BASELINE == 0 ) ]]; then
    release_pkg=com.carriez.flutter_hbb
    release_apk=${apk%/*}/release-12.apk
    stage='missing verified release-12 APK'
    [[ -f $release_apk && -r $release_apk && -s $release_apk ]]
    stage='offline release-12 install'
    device install --user 0 --abi arm64-v8a "$release_apk"
    stage='read original release-12 identity'
    release_before=$(package_identity "$release_pkg")
    if [[ $QA_ANDROID_BASELINE == 2 ]]; then
        stage='expected release-12 version code'
        [[ $release_before == *' versionCode:1050512 '* ]]
        stage='read original first install time'
        installed_before=$(first_install_time "$pkg")
        offline pre-upgrade
    else
        offline pre-QA-install
    fi
fi
if [[ $QA_ANDROID_BASELINE == 2 ]]; then
    stage='offline arm64-v8a release upgrade'
    device install -r --abi arm64-v8a "$apk" >/dev/null
    stage='read upgraded release identity'
    release_after=$(package_identity "$pkg")
    stage='expected release-13 version code'
    [[ $release_after == *' versionCode:1050513 '* ]]
    stage='release upgrade changed UID'
    [[ ${release_before%% *} == "${release_after%% *}" ]]
    stage='read upgraded first install time'
    installed_after=$(first_install_time "$pkg")
    stage='release upgrade changed first install time'
    [[ $installed_before == "$installed_after" ]]
    printf 'Android smoke: release-12 to release-13 upgrade PASS (UID and first install time retained)\n' >&3
else
    stage='offline arm64-v8a install'
    device install --abi arm64-v8a "$apk" >/dev/null
fi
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
same_process() {
    stage='launcher process lost'
    current=$(guest pidof "$pkg")
    stage='launcher process restarted'
    [[ $current == "$pid" ]]
}
for _ in {1..15}; do
    sleep 2
    same_process
done
stage='activity state query'
activities=$(guest dumpsys activity activities)
stage='launcher not resumed'
grep -E 'ResumedActivity[:=]' <<<"$activities" | grep -F "$component"
check_logs() {
    local events starts runtime
    stage='read crash and event logs'
    events=$(device logcat -d -b crash -b events -v brief 'am_crash:I' 'am_anr:I' 'am_proc_died:I' 'AndroidRuntime:E' 'DEBUG:F' '*:S')
    stage='package crash, process death or ANR detected'
    [[ $events != *"$pkg"* ]]
    stage='read process start events'
    starts=$(device logcat -d -b events -v raw 'am_proc_start:I' '*:S')
    stage='unexpected launcher process start'
    awk -F, -v pkg="$pkg" -v pid="$pid" '$4 == pkg && ($2 != pid || ++seen > 1) {exit 1}' <<<"$starts"
    stage='read process runtime logs'
    runtime=$(device logcat -d -b main -b crash --pid="$pid" -v brief '*:E')
    stage='fatal signal, native load failure or unhandled exception detected'
    [[ ! $runtime =~ FATAL\ EXCEPTION|Fatal\ signal|UnsatisfiedLinkError|Unhandled\ Exception ]]
}
check_logs

wait_foreground() {
    local resumed attempt
    for attempt in {1..8}; do
        sleep 1
        same_process
        stage="$1: query resumed activity"
        resumed=$(guest dumpsys activity activities | awk '/^[[:space:]]*(top|m)?ResumedActivity[:=]/ {print}')
        if [[ $1 == HOME ]]; then
            # A transient null activity during a transition is not proof of HOME.
            if [[ $resumed == *" $home_pkg/"* && $resumed != *" $pkg/"* ]]; then return 0; fi
        elif [[ $resumed == *" $component "* ]]; then return 0; fi
    done
    stage="$1: foreground transition not confirmed"
    return 1
}

if [[ ( $QA_ANDROID_BASELINE == 0 || $QA_ANDROID_BASELINE == 2 ) && ( $QA_ANDROID_API == 34 || $QA_ANDROID_API == 35 ) ]]; then
    stage='resolve HOME activity'
    home=$(guest cmd package resolve-activity --brief --user 0 -a android.intent.action.MAIN -c android.intent.category.HOME | tr -d '\r' | tail -n 1)
    home_pkg=${home%/*}
    [[ $home == */* && $home_pkg =~ ^[[:alnum:]_.]+$ && $home_pkg != "$pkg" ]]
    stage='send HOME'
    guest input keyevent KEYCODE_HOME
    wait_foreground HOME
    stage='restore launcher task'
    # A warm start may just bring the existing task forward. Verify the actual
    # resumed component, not a cold-start status or warning from am start.
    guest am start --user 0 "${intent[@]}" -f 0x10200000 -n "$component"
    wait_foreground restore
    sleep 2
    same_process
    check_logs  # Keep the original buffers, including both transitions.
    printf 'Android smoke: HOME and launcher resume confirmed, same process, no crash or ANR detected\n' >&3
    if [[ $QA_ANDROID_BASELINE == 0 && $QA_ANDROID_API == 35 ]]; then
        stage='read coinstalled release-12 identity'
        release_after=$(package_identity "$release_pkg")
        stage='release-12 UID, version or installation path changed'
        [[ $release_before == "$release_after" ]]
        stage='read coinstalled QA identity'
        qa_identity=$(package_identity "$pkg")
        stage='release-12 and QA share a UID'
        [[ ${release_after%% *} != "${qa_identity%% *}" ]]
        printf 'Android smoke: coexistence PASS (distinct UIDs, release-12 identity and version unchanged)\n' >&3
    fi
fi
offline final
printf 'Android smoke: PASS (arm64-v8a launcher resumed, stable for 30s, no crash or ANR detected)\n' >&3
