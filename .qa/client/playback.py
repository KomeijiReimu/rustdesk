"""Finite VP9 color-vector playback test. No desktop, input handler, or real account."""
from hashlib import sha256
from importlib import import_module
from io import BytesIO
from itertools import permutations
from pathlib import Path
from select import select
from time import monotonic, sleep
import os
import re
import socket
import struct
import subprocess as sp
import sys
from xml.etree import ElementTree

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parent))
# Compiled from the checked-out protocol into the isolated job directory.
pb = import_module('message_pb2')


PKG = 'com.carriez.flutter_hbb'
DEVICE = 'emulator-5554'
PORT = 43761
PEER = f'127.0.0.1:{PORT}'
COMPONENT = PKG + '/.MainActivity'
PALETTE = ((222, 48, 44), (34, 202, 76), (42, 86, 225), (230, 198, 37))
LAYOUTS = tuple(permutations(range(4)))
SIZES = ((288, 512), (360, 640), (324, 576), (252, 448))
START = monotonic()


class Failure(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Failure(reason)


def log(line):
    print('CLIENT +%.3f %s' % (monotonic() - START, line), flush=True)


def vector(index, size):
    w, h = size
    frame = Image.new('RGB', size)
    for corner, color in enumerate(LAYOUTS[index]):
        x, y = (corner % 2) * (w // 2), (corner // 2) * (h // 2)
        frame.paste(PALETTE[color], (x, y, x+w//2, y+h//2))
    return frame


def geometry(index):
    return SIZES[(index // 3) % len(SIZES)]


def encode():
    data = {}
    for size in SIZES:
        indices = [i for i in range(len(LAYOUTS)) if geometry(i) == size]
        pixels = b''.join(vector(i, size).tobytes() for i in indices)
        args = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'rawvideo',
                '-pix_fmt', 'rgb24', '-s', '%dx%d' % size, '-r', '15', '-i', 'pipe:0',
                '-an', '-c:v', 'libvpx-vp9', '-g', '1', '-lag-in-frames', '0',
                '-threads', '2', '-cpu-used', '5', '-deadline', 'realtime',
                '-pix_fmt', 'yuv420p', '-f', 'ivf', 'pipe:1']
        ivf = sp.run(args, input=pixels, capture_output=True, check=True, timeout=20).stdout
        require(ivf[:4] == b'DKIF' and ivf[8:12] == b'VP90' and
                struct.unpack_from('<HH', ivf, 12) == size, 'IVF_HEADER')
        pos = 32
        for i in indices:
            length, pts = struct.unpack_from('<IQ', ivf, pos)
            require(pts == indices.index(i) and 1 < length < 131072, 'IVF_FRAME')
            pos += 12
            data[i] = ivf[pos:pos+length]
            pos += length
        require(pos == len(ivf), 'IVF_LENGTH')
    log('VP9 vectors=%d digest=%s' % (len(data), sha256(b''.join(data[i] for i in range(24))).hexdigest()))
    return data


def identify(screen):
    # Classify colors from the actual rendered viewport, independent of the
    # expected frame number. Ignore letterboxing, cursor and toolbar pixels.
    small = screen.convert('RGB').resize((64, 96), Image.Resampling.NEAREST)
    sums = [[0, 0, 0] for _ in PALETTE]
    for y in range(96):
        for x in range(64):
            r, g, b = small.getpixel((x, y))
            for i, (a, c, d) in enumerate(PALETTE):
                if abs(r-a) <= 30 and abs(g-c) <= 30 and abs(b-d) <= 30:
                    sums[i][0] += 1
                    sums[i][1] += x
                    sums[i][2] += y
                    break
    counts = tuple(row[0] for row in sums)
    if min(counts) < 125:
        return -1, counts
    centers = sorted((y/n, x/n, i) for i, (n, x, y) in enumerate(sums))
    top, bottom = (sorted(row, key=lambda p: p[1]) for row in (centers[:2], centers[2:]))
    if (centers[2][0] - centers[1][0] < 12 or
            min(top[1][1], bottom[1][1]) - max(top[0][1], bottom[0][1]) < 8):
        return -1, counts
    return LAYOUTS.index(tuple(c[2] for c in top + bottom)), counts


def adb(*args, timeout=12):
    return sp.run(['adb', '-s', DEVICE, *args], capture_output=True, check=True,
                  timeout=timeout).stdout


def shell(*args):
    return adb('shell', *args).decode('utf-8', 'replace').strip()


def app_identity():
    pid = shell('pidof', PKG)
    require(pid.isdecimal() and int(pid) > 1, 'APP_PID')
    processes = shell('dumpsys', 'activity', 'processes', PKG)
    record = re.search(r'ProcessRecord\{([a-fA-F0-9]+)\s+' + pid + ':' + re.escape(PKG) + r'/', processes)
    if record is None:
        raise Failure('APP_RECORD')
    activity = shell('dumpsys', 'activity', 'activities')
    front = [line for line in activity.splitlines() if 'ResumedActivity' in line and PKG + '/' in line
             and '.MainActivity' in line]
    require(bool(front), 'NOT_FOREGROUND')
    task = re.search(r'\bt(\d+)\b', front[0])
    if task is None:
        raise Failure('APP_TASK')
    services = shell('dumpsys', 'activity', 'services', PKG)
    require(not any(name in services for name in ('.MainService', '.InputService',
                                                  '.HardwareKeyboardService')), 'HOST_SERVICE')
    return pid, record[1], task[1]


def check_health(pid):
    logdata = adb('logcat', '-b', 'all', '--pid=' + pid, '-d', '-v', 'brief')
    events = adb('logcat', '-b', 'events', '-d', '-v', 'brief')
    names = (b'FATAL EXCEPTION', b'Fatal signal ', b'Unhandled Exception', b'Dart Error:',
             b'MainService onCreate', b'JNI DETECTED ERROR', b'UnsatisfiedLinkError', b'panicked at')
    crashes = tuple(logdata.count(name) for name in names)
    bad = sum(1 for line in events.splitlines() if PKG.encode() in line and
              any(key in line for key in (b'am_crash', b'am_anr', b'am_proc_died')))
    starts = sum(1 for line in events.splitlines() if b'am_proc_start' in line and
                 (',' + PKG + ',').encode() in line)
    log('health fatal_native_flutter_service_jni=%s crash_anr_death=%d app_starts=%d' %
        (','.join(map(str, crashes)), bad, starts))
    require(not any(crashes) and not bad and starts <= 1, 'CRASH_OR_RESTART')


def start(action, category, uri=None):
    args = ('am', 'start', '-W', '-n', COMPONENT, '-a', 'android.intent.action.' + action,
            '-c', 'android.intent.category.' + category)
    result = shell(*args, *(('-d', uri) if uri else ()))
    require('Status: ok' in result and 'Error:' not in result, 'ACTIVITY_START')


def connection_page():
    # getInitialLink can finish before ConnectionPage subscribes to warm links.
    path = '/sdcard/clientqa-window.xml'
    until = monotonic() + 40
    while monotonic() < until:
        try:
            shell('rm', '-f', path)
            adb('shell', 'uiautomator', 'dump', path, timeout=16)
            dom = ElementTree.fromstring(adb('exec-out', 'cat', path))
            fields = [node for node in dom.iter('node') if node.get('package') == PKG
                      and node.get('class') == 'android.widget.EditText' and node.get('enabled') == 'true']
            if len(fields) == 1:
                log('connection_page=1 address_field=1')
                return
        except (sp.CalledProcessError, sp.TimeoutExpired, ElementTree.ParseError):
            pass
        finally:
            shell('rm', '-f', path)
        sleep(.4)
    raise Failure('CONNECTION_PAGE_NOT_READY')


def send(conn, message):
    payload = message.SerializeToString()
    n = len(payload)
    size = next(k for k in (1, 2, 3, 4) if n < 1 << (8*k-2))
    conn.sendall(((n << 2) | (size-1)).to_bytes(size, 'little') + payload)


def receive(conn):
    def exact(n):
        buf = bytearray()
        while len(buf) < n:
            part = conn.recv(n - len(buf))
            if not part:
                raise EOFError
            buf.extend(part)
        return bytes(buf)

    first = exact(1)
    length = int.from_bytes(first + exact(first[0] & 3), 'little') >> 2
    require(length <= 1024 * 1024, 'MESSAGE_LIMIT')
    return pb.Message.FromString(exact(length))


def approve(conn, turn, previous):
    # An approval-only, blank test profile: never request, retain or accept a real secret.
    conn.settimeout(6)
    send(conn, pb.Message(hash=pb.Hash(salt='qa-vector', challenge='frame-%d' % turn)))
    for _ in range(16):
        msg = receive(conn)
        if msg.HasField('login_request'):
            break
    else:
        raise Failure('NO_LOGIN')
    login = msg.login_request
    require(login.username == PEER and login.my_platform == 'Android' and
            login.WhichOneof('union') is None and not login.password and
            not login.trusted_device_v2_token and not login.HasField('os_login'), 'PROFILE')
    require(login.session_id and (previous is None or login.session_id == previous), 'SESSION_CHANGED')
    require(login.session_control_supported and not login.lan_video_receipts and
            not login.session_drop_supported, 'FEATURE_PROFILE')
    for permission in pb.PermissionInfo.Permission.values():
        deny = pb.PermissionInfo(permission=permission, enabled=False)
        send(conn, pb.Message(misc=pb.Misc(permission_info=deny)))
    w, h = geometry(turn * 6)
    display = pb.DisplayInfo(width=w, height=h, online=True, name='VP9 vectors',
                             cursor_embedded=True, scale=1.0)
    pi = pb.PeerInfo(username='fixture', hostname='vector', platform='Linux', version='1.5.5',
                     displays=[display], platform_additions='{}')
    send(conn, pb.Message(login_response=pb.LoginResponse(peer_info=pi)))
    log(f'round={turn+1} approval_only=1 same_session=1 display={w}x{h}')
    return login.session_id


def render(conn, vectors, turn, observe):
    count = 0
    conn.settimeout(3)
    for i in range(turn*6, turn*6+6):
        w, h = geometry(i)
        if i % 6 == 3:
            resize = pb.SwitchDisplay(display=0, width=w, height=h, cursor_embedded=True)
            send(conn, pb.Message(misc=pb.Misc(switch_display=resize)))
        seen = 0
        start_at = monotonic()
        next_read = start_at + .25
        previous = None
        matched = False
        for j in range(180):
            if monotonic() > start_at + 12:
                break
            # Canned input is immutable. Drain client notifications but never handle input.
            for _ in range(16):
                if not select([conn], [], [], 0)[0]:
                    break
                msg = receive(conn)
                require(not msg.HasField('login_request') and not msg.misc.HasField('close_reason'),
                        'UNEXPECTED_CLOSE_OR_LOGIN')
            chunk = pb.EncodedVideoFrame(data=vectors[i], key=True, pts=(count+1)*67)
            vf = pb.VideoFrame(vp9s=pb.EncodedVideoFrames(frames=[chunk]), display=0)
            send(conn, pb.Message(video_frame=vf))
            count += 1
            if monotonic() >= next_read:
                found, pixels = identify(observe())
                if found != previous:
                    log(f'expected={i} observed={found} color_counts={pixels} size={w}x{h}')
                    previous = found
                seen = seen + 1 if found == i else 0
                next_read = monotonic() + .21
                if seen >= 2 and j >= 14:
                    log(f'visible={i} consecutive={seen} vp9_sent={j+1}')
                    matched = True
                    break
            sleep(.066)
        require(matched, 'VISIBLE_PATTERN')
    return count


def screenshot():
    raw = adb('exec-out', 'screencap', '-p')
    image = Image.open(BytesIO(raw))
    require(image.format == 'PNG' and 480 <= image.width < image.height <= 3840, 'EMULATOR_VIEWPORT')
    return image


def playback():
    require(__debug__ and os.geteuid() != 0 and os.environ.get('ANDROID_SERIAL') == DEVICE
            and [n for _, n in socket.if_nameindex()] == ['lo'], 'ISOLATION')
    require(shell('getprop', 'ro.build.version.sdk') == '33' and
            shell('getprop', 'ro.product.cpu.abi') == 'x86_64', 'EMULATOR')
    vectors = encode()
    with socket.socket(socket.AF_INET) as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(25)
        adb('reverse', '--no-rebind', 'tcp:%d' % PORT, 'tcp:%d' % listener.getsockname()[1])
        start('MAIN', 'LAUNCHER')
        connection_page()
        identity = app_identity()
        check_health(identity[0])
        initial = screenshot()
        require(identify(initial)[0] == -1, 'PREFLIGHT_PIXELS')
        log(f'active=1 app_service=0 viewport={initial.width}x{initial.height}')
        uri = f'rustdesk://connect/{PEER}?request-approval=true'
        start('VIEW', 'BROWSABLE', uri)
        sid, total = None, 0
        for turn in range(4):
            conn, addr = listener.accept()
            with conn:
                require(addr[0] == '127.0.0.1', 'ORIGIN')
                sid = approve(conn, turn, sid)
                if turn == 0:
                    logs = adb('logcat', '-d', '-v', 'raw', '--pid=' + identity[0], '-s', 'flutter:I')
                    log('warm_launch_authenticated_by_empty_request=1 link_marker=%d' %
                        logs.count(('A uri was received: ' + uri).encode()))
                total += render(conn, vectors, turn, screenshot)
                require(app_identity() == identity, 'APP_REPLACED')
                check_health(identity[0])
                require(not select([listener], [], [], 0)[0], 'DUPLICATE_CONNECTION')
                if turn < 3:
                    log(f'interruption={turn+1} transport_eof=1')
                else:
                    send(conn, pb.Message(misc=pb.Misc(close_reason='Closed manually by the peer')))
                    conn.settimeout(10)
                    try:
                        for _ in range(64):
                            receive(conn)
                    except (EOFError, ConnectionResetError):
                        log('explicit_close=1 app_released_stream=1')
                    else:
                        raise Failure('TEARDOWN')
        require(not select([listener], [], [], 4)[0], 'RETRY_AFTER_CLOSE')
        require(app_identity() == identity and total >= 360, 'FINAL_STATE')
        check_health(identity[0])
        adb('reverse', '--remove', 'tcp:%d' % PORT)
        log(f'CLIENT_PLAYBACK_OK rounds=4 auto_reconnections=3 resize=4 visible=24 sent={total} '
            'same_process_record=1 same_task=1 same_session=1 crashes=0')


if __name__ == '__main__':
    try:
        playback()
    except Exception as error:
        code = str(error) if isinstance(error, Failure) else type(error).__name__
        lines = []
        tb = error.__traceback__
        while tb is not None:
            if tb.tb_frame.f_code.co_filename == __file__:
                lines.append(str(tb.tb_lineno))
            tb = tb.tb_next
        log('CLIENT_PLAYBACK_FAIL code=' + code + ' lines=' + ','.join(lines))
        try:
            if os.environ.get('ANDROID_SERIAL') == DEVICE and [n for _, n in socket.if_nameindex()] == ['lo']:
                report = adb('logcat', '-b', 'all', '-d', '-v', 'brief')
                for name in (b'FATAL EXCEPTION', b'Fatal signal ', b'Unhandled Exception',
                             b'UnsatisfiedLinkError', b'initialLink:', b'A uri was received:',
                             b'Connection Error', b'MainService onCreate', b'SecurityException',
                             b'JNI DETECTED ERROR', b'panicked at', b'Waiting for image'):
                    log('marker=%s count=%d' % (name.decode(), report.count(name)))
        except Exception:
            log('diagnostic_unavailable=1')
        raise SystemExit(1)
