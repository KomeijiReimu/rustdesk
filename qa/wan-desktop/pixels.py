"""Private X11 witness for side.sh. Never store screenshots or window titles."""

import os
from pathlib import Path
import random
import subprocess
import sys
import time


# Xvfb on x86_64, depth 24: BGRX, four bytes per pixel. Corners and edge
# midpoints have opposite colors. The central texture changes in both phases.
PALETTES = {1: ((75, 25, 215), (30, 240, 95)),
            2: ((25, 213, 252), (235, 65, 38))}
APP = '/usr/bin/rustdesk'
TESSERACT = '/usr/bin/tesseract'


def frame(phase):
    corner, edge = (bytes((*bgr, 0)) for bgr in PALETTES[phase])
    border = (corner * 192 + edge * 640 + corner * 192) * 144
    data = bytearray(border)
    rng = random.Random(phase)
    # Independent 2x2 blocks give the real video encoder substantial work,
    # without depending on single-pixel chroma surviving subsampling.
    for _ in range(240):
        row = bytearray(edge * 192)
        for _ in range(320):
            v = rng.randrange(16, 224)
            row.extend(bytes((v, v + rng.randrange(32), v + rng.randrange(32), 0)) * 2)
        data.extend((row + edge * 192) * 2)
    return bytes(data + border)


def matches(phase, data, width, height):
    if len(data) != width * height * 4:
        raise ValueError('unexpected X11 pixel format')
    colors = PALETTES[phase]

    def sample(x, y):
        start = (y * width + x) * 4
        b, g, r = data[start:start + 3]
        for i, (blue, green, red) in enumerate(colors):
            if abs(b - blue) <= 45 and abs(g - green) <= 45 and abs(r - red) <= 45:
                return i
        return None

    # Locate the received image inside the actual window, ignoring sparse
    # toolbar pixels and allowing arbitrary letterboxing and resize ratios.
    cols, rows = [0] * width, [0] * height
    for y in range(0, height, 8):
        for x in range(0, width, 8):
            if sample(x, y) is not None:
                cols[x] += 1
                rows[y] += 1
    xs = [x for x, count in enumerate(cols) if count >= 8]
    ys = [y for y, count in enumerate(rows) if count >= 8]
    if len(xs) < 32 or len(ys) < 24:
        return False
    good = 0
    for iy, cy in enumerate((9, 50, 91)):
        for ix, cx in enumerate((9, 50, 91)):
            if ix == iy == 1:
                continue
            hits = 0
            for dy in (-4, 0, 4):
                for dx in (-4, 0, 4):
                    x = xs[0] + (xs[-1] - xs[0]) * (cx + dx) // 100
                    y = ys[0] + (ys[-1] - ys[0]) * (cy + dy) // 100
                    hits += sample(x, y) == (ix + iy) % 2
            good += hits >= 6
    return good >= 7  # allow one partially obscured tile


def publish(home, first, client, data, width, height):
    if first is not None and first != client:
        raise RuntimeError('client window changed')
    phase = 1 if first is None else 2
    if not matches(phase, data, width, height):
        return False
    pending = home / '.pixels-pending'
    pending.write_text(f'{client[1]}\n')
    pending.replace(home / f'pixels-{phase}')
    return True


def relay_tab(bar):
    # At 1x the selected remote tab starts after the 31px logo area. Its
    # blue underline and desktop icon must both precede a green shield.
    def blue(x, y):
        r, g, b = bar.getpixel((x, y))
        return r < 55 and 80 < g < 160 and b > 205

    for inset in range(bar.height - 27):  # Linux resize margin and frame: 0–6px.
        left, bottom = 31 + inset, 27 + inset
        if blue(left - 1, bottom) or not all(blue(x, bottom) for x in range(left, 86)):
            continue
        x, y = left + 10 + 18 + 5 + 9, bottom - 13
        if sum(blue(i, j) for i in range(x - 32, x - 14) for j in range(y - 9, y + 9)) < 24:
            continue
        shield = bar.crop((x - 9, y - 9, x + 9, y + 9))
        if sum(abs(r - 63) + abs(g - 125) + abs(b - 70) < 36
               for r, g, b in shield.getdata()) >= 70:
            return x, y


def relay_tooltip(before, after):
    from PIL import Image, ImageOps

    # Only the first line of the newly appeared, dark Flutter tooltip. Its
    # next lines contain private data and are entirely outside this strip.
    def background_width(image):
        for x, pixel in enumerate(image.crop((0, 1, image.width, 2)).getdata()):
            if min(pixel) < 80 or max(pixel) > 122:
                return x
        return image.width

    width = background_width(after)
    if width < 195 or background_width(before) >= 195:
        return 'tooltip'
    gray = ImageOps.autocontrast(ImageOps.invert(after.crop((0, 3, width - 3, 18)).convert('L')))
    bounds = gray.point([255] * 184 + [0] * 72).getbbox()
    if not bounds or not 170 <= bounds[2] - bounds[0] <= 302:
        return 'tooltip'
    gray = gray.crop(bounds)
    gray = gray.resize((gray.width * 4, gray.height * 4), Image.Resampling.LANCZOS)
    gray = ImageOps.expand(gray, border=18, fill=255)
    pgm = f'P5\n{gray.width} {gray.height}\n255\n'.encode() + gray.tobytes()
    result = subprocess.run([TESSERACT, 'stdin', 'stdout', '-l', 'eng', '--dpi', '300',
                             '--psm', '7', '-c', 'debug_file=/dev/null'],
                            input=pgm, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                            env=dict(os.environ, OMP_THREAD_LIMIT='1'), timeout=4, check=True)
    if b''.join(result.stdout.lower().split()) != b'relayedandencryptedconnection(tcp)':
        return 'ocr-mismatch'
    return None


def relay_witness(home, client, strip, move):
    stage = 'tab'
    try:
        point = relay_tab(strip(0, 0, 87, 34, original=True))
        if not point:
            return 'tab'

        def confirm_tab():
            if relay_tab(strip(0, 0, 87, point[1] + 14)) != point:
                raise RuntimeError('tab')

        # 10px screen margin, 8px left text padding, 24px vertical offset.
        line = (15, point[1] + 24, 310, 18)
        before = strip(*line, original=True)
        stage = 'window'
        confirm_tab()
        stage = 'hover'
        move(point)
        try:
            time.sleep(1.95)  # 1.5s tooltip delay, then the fade-in.
            stage = 'window'
            after = strip(*line)
        finally:
            confirm_tab()
            move((420, point[1]))  # Empty local tab strip, never the remote canvas.
            time.sleep(.45)
        stage = 'ocr-error'
        failure = relay_tooltip(before, after)
        if failure:
            return failure
        stage = 'window'
        confirm_tab()
        stage = 'marker'
        xid = f'{client[1]}\n'.encode('ascii')
        if (home / 'pixels-1').read_bytes() != xid:
            return 'marker'
        pending = home / '.relay-pending'
        pending.write_bytes(xid)
        pending.replace(home / 'encrypted-relay')
    except Exception:
        # Keep the two-frame witness alive without logging exception or OCR data.
        return stage


def main():
    side = os.environ.get('RD_QA_ISOLATED_SIDE')
    if (side, os.getuid()) not in (('host', 61043), ('controller', 61044)):
        print('side-guard: uid', file=sys.stderr)
        raise SystemExit(64)
    if not os.path.samefile('/proc/1/exe', '/usr/bin/timeout'):
        print('side-guard: init', file=sys.stderr)
        raise SystemExit(64)
    from Xlib import X, Xatom, display, error, protocol

    home = Path.home()
    if side == 'controller' and (home != Path('/home/rdctl') or os.geteuid() != 61044
                                 or os.environ.get('DISPLAY') not in (':92', ':92.0')):
        raise SystemExit(64)
    d = display.Display()
    root = d.screen().root
    wm = subprocess.Popen(['openbox', '--sm-disable'])
    deadline = time.monotonic() + 10
    while not root.get_full_property(d.intern_atom('_NET_SUPPORTING_WM_CHECK'), Xatom.WINDOW):
        if wm.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError('window manager unavailable')
        time.sleep(.1)
    server = subprocess.Popen([APP, '--server'])

    def check_side():
        if wm.poll() is not None or server.poll() is not None:
            raise RuntimeError('desktop or server exited')

    if side == 'host':
        window = root.create_window(0, 0, 1024, 768, 0, 24, X.InputOutput,
                                    X.CopyFromParent, override_redirect=1)
        background = window.create_pixmap(1024, 768, 24)
        gc = background.create_gc()
        phase = 0
        while True:
            check_side()
            requested = 2 if (home / 'switch').exists() else 1
            if requested != phase:
                pixels = frame(requested)
                for y in range(0, 768, 32):
                    background.put_image(gc, 0, y, 1024, 32, X.ZPixmap, 24, 0,
                                         pixels[y * 4096:(y + 32) * 4096])
                window.change_attributes(background_pixmap=background)
                window.clear_area(0, 0, 1024, 768)
                window.map()
                phase = requested
            window.configure(stack_mode=X.Above)
            d.sync()
            time.sleep(.25)

    deadline = time.monotonic() + 180
    while not (home / 'connect').exists():
        check_side()
        if time.monotonic() >= deadline:
            raise TimeoutError('connect signal missing')
        time.sleep(.2)
    target, password = (home / 'args').read_text().splitlines()
    if not target or target.startswith('-') or not password.isascii() or not password.isalnum():
        raise ValueError('invalid connection arguments')
    # A successful D-Bus handoff may let this process exit. Identify the
    # actual Flutter window by its owner and the displayed frame, not its title.
    connection = subprocess.Popen([APP, '--connect', target, '--password', password])
    stacking = d.intern_atom('_NET_CLIENT_LIST_STACKING')
    active = d.intern_atom('_NET_ACTIVE_WINDOW')
    owner = d.intern_atom('_NET_WM_PID')
    state = d.intern_atom('_NET_WM_STATE')
    maximize = [1, d.intern_atom('_NET_WM_STATE_MAXIMIZED_HORZ'),
                d.intern_atom('_NET_WM_STATE_MAXIMIZED_VERT'), 2, 0]

    def foreground():
        screen = d.screen()
        pid = window.get_full_property(owner, Xatom.CARDINAL)
        focus = root.get_full_property(active, Xatom.WINDOW)
        order = root.get_full_property(stacking, Xatom.WINDOW)
        pos = root.translate_coords(window, 0, 0)
        size = window.get_geometry()
        if ((screen.width_in_pixels, screen.height_in_pixels, screen.root_depth) != (1440, 1024, 24)
                or first is None or not pid or (pid.value[0], window.id) != first
                or not os.path.samefile(f'/proc/{first[0]}/exe', APP)
                or not focus or focus.value[0] != first[1] or not order or order.value[-1] != first[1]
                or window.get_attributes().map_state != X.IsViewable
                or (pos.x, pos.y, size.width, size.height) != (x, y, w, h) or w < 1380 or h < 935):
            raise RuntimeError('window')

    def strip(left, top, width, height, original=False):
        from PIL import Image
        if original:
            # Reuse the already matched frame, never re-capture the canvas as a baseline.
            start = (w * top + left) * 4
            data = image.data[start:start + height * w * 4]
            return Image.frombytes('RGB', (width, height), data, 'raw', 'BGRX', w * 4, 1)
        foreground()
        raw = root.get_image(x + left, y + top, width, height, X.ZPixmap, 0xffffffff)
        return Image.frombytes('RGB', (width, height), raw.data, 'raw', 'BGRX', 0, 1)

    def move(point):
        window.warp_pointer(*point)
        d.sync()
        pointer = window.query_pointer()
        if (pointer.win_x, pointer.win_y) != point:
            raise RuntimeError('hover')

    first = None
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        check_side()
        if connection.poll() not in (None, 0):
            raise RuntimeError('connect command failed')
        while d.pending_events():
            event = d.next_event()
            if first and event.type == X.DestroyNotify and event.window.id == first[1]:
                raise RuntimeError('original client window destroyed')
        stack = root.get_full_property(stacking, Xatom.WINDOW)
        for xid in reversed(stack.value if stack else []):
            if first and xid != first[1]:
                continue
            window = d.create_resource_object('window', xid)
            try:
                pid = window.get_full_property(owner, Xatom.CARDINAL)
                if not pid or not os.path.samefile(f'/proc/{pid.value[0]}/exe', APP):
                    continue
                client = (pid.value[0], xid)
                window.change_attributes(event_mask=X.StructureNotifyMask)
                # Fit even an unscaled desktop and raise it over the main UI.
                for atom, args in ((state, maximize), (active, [2, X.CurrentTime, 0, 0, 0])):
                    message = protocol.event.ClientMessage(window=window, client_type=atom, data=(32, args))
                    root.send_event(message, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
                d.flush()
                time.sleep(.2)
                focus = root.get_full_property(active, Xatom.WINDOW)
                order = root.get_full_property(stacking, Xatom.WINDOW)
                if (not focus or focus.value[0] != xid or not order or not order.value
                        or order.value[-1] != xid or window.get_attributes().map_state != X.IsViewable):
                    continue
                pos = root.translate_coords(window, 0, 0)
                size = window.get_geometry()
                x, y = max(0, pos.x), max(0, pos.y)
                w = min(d.screen().width_in_pixels, pos.x + size.width) - x
                h = min(d.screen().height_in_pixels, pos.y + size.height) - y
                if w < 256 or h < 192:
                    continue
                image = root.get_image(x, y, w, h, X.ZPixmap, 0xffffffff)
            except (error.BadWindow, FileNotFoundError):
                if first:
                    raise RuntimeError('original client window lost')
                continue
            if publish(home, first, client, image.data, w, h):
                if first:
                    while True:
                        check_side()
                        time.sleep(1)
                first = client
                failure = relay_witness(home, first, strip, move)
                if failure:
                    (home / 'relay-ui-failure').write_text(failure + '\n', encoding='ascii')
                deadline = time.monotonic() + 240
                break
        time.sleep(.3)
    raise TimeoutError('expected client pixels missing')


if __name__ == '__main__':
    main()
