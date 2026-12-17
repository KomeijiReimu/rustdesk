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
                deadline = time.monotonic() + 240
                break
        time.sleep(.3)
    raise TimeoutError('expected client pixels missing')


if __name__ == '__main__':
    main()
