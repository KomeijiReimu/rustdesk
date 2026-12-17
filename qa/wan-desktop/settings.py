"""Single-user, offline, Xvfb-only Settings witness. Never persist screen data."""

import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys
import time
import tomllib


APP = '/usr/bin/rustdesk'
TESSERACT = '/usr/bin/tesseract'
HOME = Path('/home/rdprofile')
CONFIG = HOME / '.config/rustdesk/RustDesk2.toml'
ENDPOINT = '127.0.0.1:21116'
STAGE = 'isolation'


def mark(stage):
    global STAGE
    STAGE = stage
    print('UI:', stage, flush=True)


def require(condition):
    if not condition:
        raise RuntimeError


def until(seconds, check):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = check()
        if value:
            return value
        time.sleep(.15)
    raise TimeoutError


def approvals():
    options = tomllib.loads(CONFIG.read_text(encoding='utf-8'))['options']
    require(options['custom-rendezvous-server'].strip() in ('127.0.0.1', ENDPOINT))
    grants = json.loads(options['secure-signal-approvals'])
    for grant in grants.values():
        require(type(grant['methods']) is int and bool(grant['pin']))
        require(type(grant.setdefault('public_stun_v1', False)) is bool)
    return options.get('key', ''), grants.pop(ENDPOINT, None), grants


def persisted(baseline, expected):
    key, original, other = baseline

    def check():
        try:
            now, grant, remaining = approvals()
        except (FileNotFoundError, tomllib.TOMLDecodeError, json.JSONDecodeError, KeyError):
            return False  # A concurrent save may be between truncate and write.
        require(now == key and remaining == other)
        if expected == 'unchanged':
            require(grant == original)
            return True
        if expected == 'absent':
            return grant is None
        if grant is None:
            return False
        require(grant['pin'] == key and grant['public_stun_v1'] is False)
        return grant['methods'] == expected

    until(6, check)


def ink(image, cutoff=184):
    return image.convert('L').point(lambda v: 255 if v < cutoff else 0)


def ocr(image, block=False, reverse=False):
    # Only pass bounded control/label crops. Neither the raster nor arbitrary
    # recognition output may reach a file, a diagnostic, or the parent's log.
    gray = image.convert('L')
    if reverse:
        gray = ImageOps.invert(gray)
    gray = ImageOps.autocontrast(gray)
    bounds = ink(gray).getbbox()
    if not bounds:
        return ''
    gray = gray.crop(bounds)
    scale = 3 if block else 4
    gray = gray.resize((gray.width * scale, gray.height * scale), Image.Resampling.LANCZOS)
    gray = ImageOps.expand(gray, border=18, fill=255)
    pgm = f'P5\n{gray.width} {gray.height}\n255\n'.encode() + gray.tobytes()
    result = subprocess.run([TESSERACT, 'stdin', 'stdout', '-l', 'eng',
                             '--dpi', '300', '--psm', '6' if block else '7',
                             '-c', 'debug_file=/dev/null'],
                            input=pgm, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            env=dict(os.environ, OMP_THREAD_LIMIT='1'), timeout=4, check=True)
    return re.sub('[^a-z0-9.:]', '', result.stdout.decode('ascii', 'ignore').lower())


def blue(pixel):
    r, g, b = pixel
    return b >= 200 and b - r >= 100 and b - g >= 48


def boxes(image, rect):
    # The two states have different *positive* witnesses. Never classify a
    # missing control (or unreadable patch) as unchecked.
    strip = image.crop(rect)
    mask = ink(strip)
    start = None
    for y in range(mask.height + 1):
        if y < mask.height and mask.crop((0, y, mask.width, y + 1)).getbbox():
            if start is None:
                start = y
            continue
        if start is None:
            continue
        top, start = start, None
        if not 16 <= y - top <= 20:
            continue
        left, _, right, _ = mask.crop((0, top, mask.width, y)).getbbox()
        if not 16 <= right - left <= 20:
            continue
        box = strip.crop((left, top, right, y))
        w, h = box.size
        center = box.crop((4, 4, w - 4, h - 4))
        fill = sum(map(blue, box.getdata()))
        if fill > w * h * .55 and sum(p > 207 for p in center.convert('L').getdata()) >= 7:
            checked = True
        elif fill < 4 and not ink(center, 195).getbbox() and all(
                ink(box.crop(edge)).histogram()[255] >= 9 for edge in
                ((0, 0, w, 3), (0, h - 3, w, h), (0, 0, 3, h), (w - 3, 0, w, h))):
            checked = False
        else:
            continue
        yield rect[0] + (left + right) // 2, rect[1] + (top + y) // 2, checked


def general(image):
    # General is the first, selected tab: a four-pixel blue bar and blue label.
    bar = image.crop((0, 91, 14, 166))
    ys = [i // bar.width for i, p in enumerate(bar.getdata()) if blue(p)]
    if len(ys) >= 68 and 25 <= max(ys) - min(ys) <= 33:
        return 91 + (max(ys) + min(ys)) // 2


def controls(image):
    if not general(image) or panel(image):
        return None
    found = {}
    # The fixed 200px sidebar and 540px card put the checkbox column at x≈250.
    for x, y, checked in boxes(image, (230, 44, 266, image.height - 12)):
        caption = image.crop((x + 16, y - 16, x + 420, y + 16))
        bbox = ink(caption).getbbox()
        if not bbox or not 125 <= bbox[2] - bbox[0] <= 315:
            continue
        text = ocr(caption).strip(':.')
        for key, phrase in (('tcp', 'enabletcpholepunching'),
                            ('auth', 'authenticateddirectconnections'),
                            ('udp', 'enableudpholepunching')):
            if text == phrase:
                require(key not in found)
                found[key] = (x, y, checked)
    if 'tcp' not in found or 'udp' not in found:
        mark('TCP or UDP label not verified')
        return None
    # An OCR miss cannot prove absence: TCP and UDP must be adjacent, or
    # separated by precisely the identified enrollment checkbox.
    order = [found[k] for k in ('tcp', 'auth', 'udp') if k in found]
    for a, b in zip(order, order[1:]):
        if abs(a[0] - b[0]) > 2 or not 35 <= b[1] - a[1] <= 55:
            return None
    return found


def tooltip(image, x, y):
    # The trailing Settings ActionIcon is immediately left of the three window
    # buttons. Require its actual hover tooltip before sending a button event.
    crop = image.crop((x - 71, y + 15, x + 71, y + 99))
    area = ink(crop, 158).getbbox()
    if area:
        a, b, c, d = area
        if 43 <= c - a <= 131 and 18 <= d - b <= 48:
            return ocr(crop.crop((a + 3, b + 2, c - 3, d - 2)), reverse=True) == 'settings'
    return False


def panel(image):
    # CustomAlertDialog has a white face, dimmed surroundings and 500px max
    # content width plus padding. Never mistake a bare settings page for it.
    cx = image.width // 2
    region = image.crop((cx - 340, 0, cx + 340, image.height))
    rect = region.convert('L').point(lambda v: 255 if v >= 248 else 0).getbbox()
    if rect:
        l, t, r, b = rect
        l, r = l + cx - 340, r + cx - 340
        if (400 <= r - l <= 566 and 155 <= b - t <= 765 and
                abs(l + r - image.width) < 25 and abs(t + b - image.height) < 25):
            return l, t, r, b


def actions(image, enrolling):
    bounds = panel(image)
    if bounds is None:
        raise RuntimeError
    l, t, r, b = bounds
    mark('verify dialog title')
    require(ocr(image.crop((l + 16, t + 12, r - 16, t + 61))) == 'authenticateddirectconnections')
    mark('verify requested operation and loopback endpoint')
    body = ocr(image.crop((l + 18, t + 62, r - 18, b - 71)), block=True)
    verb = 'enable' if enrolling else 'turnoff'
    require(verb + 'authenticateddirectconnectionsfor' in body and
            re.search(r'(?<!\d)127\.0\.0\.1:21116(?!\d)', body))
    opts = list(boxes(image, (l + 20, t + 65, l + 63, b - 70)))
    if enrolling:
        mark('verify empty STUN checkbox and disclosure')
        require(len(opts) == 1 and opts[0][2] is False)
        y = opts[0][1]
        disclosure = ocr(image.crop((l + 71, max(t + 70, y - 87), r - 18, b - 67)), block=True)
        require(all(s in disclosure for s in ('cloudflare', 'google', 'publicip')))
    else:
        require(not opts)

    # Locate both actions by their rendered labels and the primary button fill.
    mark('verify dialog buttons')
    x0, y0 = r - 136, b - 76
    crop = image.crop((x0, y0, r - 8, b - 6))
    dots = [(i % crop.width, i // crop.width) for i, p in enumerate(crop.getdata()) if blue(p)]
    require(len(dots) > 1200)
    left, right = x0 + min(x for x, y in dots), x0 + max(x for x, y in dots)
    top, bottom = y0 + min(y for x, y in dots), y0 + max(y for x, y in dots)
    require(52 <= right - left <= 108 and 23 <= bottom - top <= 48)
    ok = image.crop((left + 6, top + 3, right - 5, bottom - 2))
    require(ocr(ok, reverse=True) in ('ok', '0k'))
    crop = image.crop((left - 151, top, left - 5, bottom))
    area = ink(crop, 112).getbbox()
    require(area is not None)
    a, c, z, d = area
    require(32 <= z - a <= 98 and 9 <= d - c <= 26)
    # Keep the anti-aliased glyph edges outside the dark-ink bounding box.
    label = crop.crop((max(0, a - 6), max(0, c - 6), min(crop.width, z + 6), min(crop.height, d + 6)))
    require(ocr(label) == 'cancel')
    return {'Cancel': (left - 151 + (a + z) // 2, top + (c + d) // 2),
            'OK': ((left + right) // 2, (top + bottom) // 2)}


class Desktop:
    def __init__(self):
        from Xlib import X, Xatom, display, protocol
        from Xlib.ext import xtest
        self.X, self.atom, self.xtest = X, Xatom, xtest
        self.d = display.Display()
        screen = self.d.screen()
        require((screen.width_in_pixels, screen.height_in_pixels, screen.root_depth) == (1440, 1024, 24))
        require(self.d.has_extension('XTEST'))
        self.root = screen.root
        atom = self.d.intern_atom
        self.active = atom('_NET_ACTIVE_WINDOW')
        self.stacking = atom('_NET_CLIENT_LIST_STACKING')
        self.pid = atom('_NET_WM_PID')
        require(self.root.get_full_property(atom('_NET_SUPPORTING_WM_CHECK'), Xatom.WINDOW))
        mark('launch normal desktop')
        self.app = subprocess.Popen([APP], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL, close_fds=True)
        self.win = until(30, self.candidate)
        for kind, args in ((atom('_NET_WM_STATE'), [1, atom('_NET_WM_STATE_MAXIMIZED_HORZ'),
                              atom('_NET_WM_STATE_MAXIMIZED_VERT'), 2, 0]),
                           (self.active, [2, X.CurrentTime, 0, 0, 0])):
            event = protocol.event.ClientMessage(window=self.win, client_type=kind, data=(32, args))
            self.root.send_event(event, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        self.d.sync()
        self.geometry = until(10, self.foreground)
        self.win.change_attributes(event_mask=X.StructureNotifyMask)
        self.d.sync()
        mark('foreground GUI ownership and geometry verified')

    def candidate(self):
        require(self.app.poll() is None)
        prop = self.root.get_full_property(self.stacking, self.atom.WINDOW)
        for xid in reversed(prop.value if prop else []):
            win = self.d.create_resource_object('window', xid)
            pid = win.get_full_property(self.pid, self.atom.CARDINAL)
            if pid and pid.value[0] == self.app.pid and win.get_attributes().map_state == self.X.IsViewable:
                size = win.get_geometry()
                # GTK maps "rustdesk" before Flutter unmaximizes the window.
                # runMainApp sets the final title only after restoring its bounds.
                if size.width >= 660 and size.height >= 400 and win.get_wm_name() == 'RustDesk':
                    return win

    def foreground(self):
        require(self.app.poll() is None)
        while self.d.pending_events():
            event = self.d.next_event()
            require(event.type != self.X.DestroyNotify or event.window.id != self.win.id)
        owner = self.win.get_full_property(self.pid, self.atom.CARDINAL)
        proc = Path('/proc') / str(self.app.pid)
        require(owner and owner.value[0] == self.app.pid and proc.stat().st_uid == 61042
                and (proc / 'exe').samefile(APP))
        focus = self.root.get_full_property(self.active, self.atom.WINDOW)
        stack = self.root.get_full_property(self.stacking, self.atom.WINDOW)
        if not (focus and focus.value[0] == self.win.id and stack and stack.value
                and stack.value[-1] == self.win.id and self.win.get_attributes().map_state == self.X.IsViewable):
            return None
        pos = self.root.translate_coords(self.win, 0, 0)
        size = self.win.get_geometry()
        if (size.width >= 1380 and size.height >= 935 and pos.x >= 0 and pos.y >= 0
                and pos.x + size.width <= 1440 and pos.y + size.height <= 1024):
            return pos.x, pos.y, size.width, size.height

    def capture(self):
        require(self.foreground() == self.geometry)
        raw = self.root.get_image(*self.geometry, self.X.ZPixmap, 0xffffffff)
        return Image.frombytes('RGB', self.geometry[2:], raw.data, 'raw', 'BGRX', 0, 1)

    def move(self, x, y):
        require(self.foreground() == self.geometry)
        left, top, width, height = self.geometry
        require(0 <= x < width and 0 <= y < height)
        self.xtest.fake_input(self.d, self.X.MotionNotify, x=left + x, y=top + y)
        self.d.sync()
        pointer = self.win.query_pointer()
        require((pointer.win_x, pointer.win_y) == (x, y))

    def press(self, button):
        require(self.foreground() == self.geometry)
        self.xtest.fake_input(self.d, self.X.ButtonPress, button)
        self.xtest.fake_input(self.d, self.X.ButtonRelease, button)
        self.d.sync()

    def click(self, image, point):
        x, y = point
        region = (x - 14, y - 9, x + 14, y + 9)
        require(self.capture().crop(region).tobytes() == image.crop(region).tobytes())
        self.move(x, y)
        self.press(1)
        time.sleep(.24)
        self.move(1010, 440)

    def settings(self):
        mark('identify Settings by hover tooltip')
        # 28px tab bar; four 27px ActionIcons on the right. Hover is not a click.
        x, y = self.geometry[2] - 95, 14
        self.move(1010, 440)
        def menu_ready():
            icon = ink(self.capture().crop((x - 11, 3, x + 12, 26)), 200).getbbox()
            return icon and 5 <= icon[2] - icon[0] <= 18 and 4 <= icon[3] - icon[1] <= 19

        until(16, menu_ready)
        time.sleep(.35)
        self.move(x, y)
        time.sleep(1.35)
        image = until(5, lambda: frame if tooltip((frame := self.capture()), x, y) else None)
        self.click(image, (x, y))
        mark('verify Settings / General')
        y = until(8, lambda: general(self.capture()))
        time.sleep(.45)
        require(ocr(self.capture().crop((44, y - 17, 187, y + 17))) == 'general')

    def rows(self, auth, udp=None):
        mark('verify General / Other with TCP and UDP anchors')
        until(7, lambda: general(frame := self.capture()) and not panel(frame))
        self.move(1010, 440)
        # Scroll only over the empty right side of the confirmed General list.
        for _ in range(5):
            before = self.capture()
            require(general(before) and not panel(before))
            region = (216, 75, 722, before.height - 20)
            for _ in range(12):
                self.press(5)
                time.sleep(.035)
            time.sleep(.32)
            if self.capture().crop(region).tobytes() == before.crop(region).tobytes():
                break
        image = self.capture()
        rows = controls(image)
        if rows is None:
            raise RuntimeError
        require((rows['auth'][2] if 'auth' in rows else None) is auth)
        if udp is not None:
            require(rows['udp'][2] is udp)
        return image, rows

    def dialog(self, page, enrolling, action):
        image, rows = page
        self.click(image, rows['auth'][:2])
        mark('verify enrollment and unchecked public STUN' if enrolling else 'verify revoke prompt')
        until(7, lambda: panel(self.capture()))
        time.sleep(.25)
        image = self.capture()
        buttons = actions(image, enrolling)
        mark('click verified ' + action)
        self.click(image, buttons[action])


def run(phase):
    baseline = approvals()
    key, original, other = baseline
    require(len(other) == 1 and (original is not None) == (phase == 'revoke'))
    require(bool(key) == (phase == 'enroll'))
    ui = Desktop()
    ui.settings()
    if phase == 'restart':
        ui.rows(None)
        mark('restart: adjacent TCP and UDP, enrollment hidden')
        persisted(baseline, 'unchanged')
    elif phase == 'revoke':
        ui.dialog(ui.rows(True), False, 'Cancel')
        page = ui.rows(True)
        mark('cancel: verify original grant on disk before confirming')
        persisted(baseline, 'unchanged')
        mark('cancel: checked, both grants unchanged')
        ui.dialog(page, False, 'OK')
        ui.rows(None)
        mark('revoke: adjacent TCP and UDP, verify removal on disk')
        persisted(baseline, 'absent')
    else:
        ui.dialog(ui.rows(False), True, 'OK')
        for step, methods in enumerate((0, 2, 0)):
            mark(f'enroll: verify disk methods={methods} STUN off')
            persisted(baseline, methods)
            image, rows = ui.rows(True, methods == 2)
            mark(f'enroll: confirmed UI and disk methods={methods} STUN off')
            if step < 2:
                ui.click(image, rows['udp'][:2])
    require(ui.foreground() == ui.geometry)
    print('PASS settings:', phase, flush=True)


def main():
    global Image, ImageOps
    require(len(sys.argv) == 2 and sys.argv[1] in ('revoke', 'restart', 'enroll'))
    require(os.geteuid() == os.getuid() == 61042 and os.environ.get('RD_QA_ISOLATED_SETTINGS') == '1')
    require(Path('/proc/1/exe').samefile('/usr/bin/timeout'))
    require({name for _, name in socket.if_nameindex()} == {'lo'})
    require(Path.home() == HOME and os.environ.get('XDG_CONFIG_HOME') == str(HOME / '.config'))
    require(os.environ.get('XDG_RUNTIME_DIR') == '/run/settings-' + sys.argv[1])
    require(re.fullmatch(r':[0-9]+(?:\.0)?', os.environ.get('DISPLAY', '')))
    signal.signal(signal.SIGALRM, lambda *_: require(False))
    signal.alarm(120)
    mark('load offline desktop tools')
    from PIL import Image, ImageOps
    mark('check preconditions')
    run(sys.argv[1])


ERROR_TYPES = {'TimeoutError', 'TimeoutExpired', 'AssertionError', 'RuntimeError', 'KeyError',
               'TypeError', 'ValueError', 'ImportError', 'ModuleNotFoundError', 'FileNotFoundError',
               'PermissionError', 'CalledProcessError', 'SystemExit', 'Exception'}


def report_failure(exc):
    kind = type(exc).__name__
    if kind not in ERROR_TYPES:
        kind = 'Exception'
    tb = exc.__traceback__
    while tb:
        for name in ('ui-run', 'settings', 'profile/probe'):
            if tb.tb_frame.f_code.co_filename == f'/opt/rd-qa/{name}.py':
                print(f'UI: failure {kind} [{name}.py:{tb.tb_lineno}]', flush=True)
        tb = tb.tb_next


if __name__ == '__main__':
    try:
        main()
    except Exception as exc:
        print('UI: FAILED at ' + STAGE, flush=True)
        report_failure(exc)
        sys.exit(1)
