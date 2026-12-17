"""Run only on a fresh, loopback-confined GitHub desktop, with a synthetic peer."""
import asyncio
import ctypes as c
from ctypes import wintypes as w
import hmac
from importlib import import_module
import os
from pathlib import Path
import secrets
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
peer = import_module('peer')
field, fields, recv, send, sign = peer.field, peer.fields, peer.recv, peer.send, peer.sign


def visible(pid, role):
    if sys.platform != 'win32':
        raise RuntimeError('Windows desktop required')
    matches = []
    user = c.windll.user32

    @c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
    def visit(handle, _):
        hwnd = w.HWND(handle)
        owner = w.DWORD()
        user.GetWindowThreadProcessId(hwnd, c.byref(owner))
        if owner.value == pid and user.IsWindowVisible(hwnd):
            cls, title = c.create_unicode_buffer(200), c.create_unicode_buffer(1024)
            user.GetClassNameW(hwnd, cls, len(cls))
            user.GetWindowTextW(hwnd, title, len(title))
            if role == 'main':
                if cls.value == 'FLUTTER_RUNNER_WIN32_WINDOW' and title.value == 'RustDesk':
                    matches.append(handle)
            elif title.value.endswith(' - Remote Desktop - RustDesk'):
                matches.append(handle)
        return True

    assert user.EnumWindows(visit, 0) and len(matches) <= 1
    return matches[0] if matches else None


def drop_target(parent):
    if sys.platform != 'win32':
        raise RuntimeError('Windows desktop required')
    user = c.windll.user32
    found = []

    @c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
    def inspect(handle, _):
        hwnd = w.HWND(handle)
        if any(user.GetPropW(hwnd, name) for name in ('OleDropTargetInterface', 'OleDropTargetMarshalHwnd')):
            found.append(handle)
        return True

    user.EnumChildWindows(w.HWND(parent), inspect, 0)
    return bool(found)


async def test():
    assert __debug__ and sys.platform == 'win32' and os.environ['ImageOS'] == 'win22'
    assert os.environ['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk' and os.environ['GITHUB_ACTIONS'] == 'true'
    variant, count = 'fixed', 3
    assert not os.getenv('GH_TOKEN') and not os.getenv('GITHUB_TOKEN')
    temp = Path(os.environ['RUNNER_TEMP'])
    exe = (temp / 'lan-builds' / 'candidate' / 'rustdesk.exe').resolve(strict=True)
    assert os.environ['EXIT_LOCAL_ONLY'].lower() == str(exe).lower()
    revision = (exe.parent / 'recovery-build-sha.txt').read_text(encoding='utf-8-sig').strip()
    assert revision == 'fa83fe1a10b0dd92afc12cc50ff494242a339918', 'wrong candidate revision'
    print(f'Original Windows package: {revision}')
    home = Path(os.environ['APPDATA']) / 'RustDesk'
    config = home / 'config'
    config.mkdir(parents=True)
    (config / 'RustDesk.toml').write_text(f"id = '{secrets.randbelow(800000000)+100000000}'\n")
    (config / 'RustDesk2.toml').write_text("""[options]
custom-rendezvous-server = '127.0.0.1:21116'
relay-server = '127.0.0.1:21117'
api-server = 'http://127.0.0.1:21114'
ice-servers = 'stun:127.0.0.1:3478'
enable-lan-discovery = 'N'
direct-server = 'N'
enable-check-update = 'N'
enable-clipboard = 'N'
enable-audio = 'N'
""")
    (config / 'RustDesk_local.toml').write_text("[options]\nlang = 'en'\nenable-webrtc = 'N'\nenable-ipv6-punch = 'N'\nenable-udp-punch = 'N'\n")
    frame = (HERE/'display.ivf').read_bytes()[44:]
    user = c.windll.user32
    output = dict(cwd=exe.parent, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    app = subprocess.Popen([exe], **output)
    print(f'case={variant} sessions={count} mainPid={app.pid}')

    async def until(label, check, seconds=25):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            assert app.poll() is None, f'{label}: premature exit {app.returncode:#x}'
            if result := check():
                return result
            await asyncio.sleep(.1)
        raise TimeoutError(label)

    def frames():
        return sum(p.read_bytes().count(b'Received first video frame') for p in (home/'log').rglob('*.log'))

    def close(hwnd):
        assert user.IsWindowVisible(w.HWND(hwnd)) and user.PostMessageW(w.HWND(hwnd), 0x10, 0, 0)

    main = await until('main window', lambda: visible(app.pid,'main'))
    await asyncio.sleep(1.5)
    remote = None
    for n in range(count):
        auth = asyncio.get_running_loop().create_future()
        password = secrets.token_hex(16)

        async def login(r, writer):
            try:
                assert writer.get_extra_info('peername')[0] == '127.0.0.1'
                salt, challenge = (secrets.token_hex(12).encode() for _ in range(2))
                await send(writer,9,field(1,salt)+field(2,challenge))
                while True:
                    msg = await recv(r)
                    if 7 in msg:
                        request = dict(fields(msg[7]))
                        break
                assert 7 not in request and hmac.compare_digest(request.get(2,b''),sign(password,salt,challenge))
                display = field(3,640)+field(4,480)+field(5,'QA screen')+field(6,1)
                info = field(1,'QA')+field(2,'QA desktop')+field(3,'Windows')+field(4,display)+field(7,'1.5.5')
                info += field(10,field(3,1))+field(12,'{"windows_file_drop_v1":true}')
                await send(writer,8,field(2,info))
                for perm in (0,4):
                    await send(writer,19,field(6,field(1,perm)+field(2,1)))
                auth.set_result((r,writer))
            except Exception as exc:
                if not auth.done():
                    auth.set_exception(exc)
                writer.close()

        before = frames()
        async with await asyncio.start_server(login, '127.0.0.1', 0) as listener:
            port = listener.sockets[0].getsockname()[1]
            invoke = subprocess.Popen([exe,'--connect',f'127.0.0.1:{port}','--password',password], **output)
            r, writer = await asyncio.wait_for(auth, 30)
            for pts in range(0, 2000, 250):
                await send(writer,6,field(12,field(1,field(1,frame)+field(2,1)+field(3,pts))))
                await asyncio.sleep(.25)
            assert invoke.poll() is not None and visible(app.pid,'main') == main
            child = await until('remote window', lambda: visible(app.pid, 'remote'))
            await until('first frame', lambda: frames() > before)
            attached = drop_target(child)
            print(f'login={n+1} loopback-auth=ok frame=ok same-process=yes reused={remote == child} OLE-live={attached}')
            assert attached, 'missing child OLE registration'
            if n:
                assert remote == child, 'not the same child HWND'
            remote = child
            started = time.monotonic()
            close(child)
            await until('remote hide', lambda: not user.IsWindowVisible(w.HWND(child)), 12)
            try:
                await asyncio.wait_for(r.read(), 8)
            except ConnectionResetError:
                pass
            writer.close()
            await asyncio.sleep(.5)
            assert app.poll() is None and visible(app.pid,'main') == main and user.IsWindow(w.HWND(child))
            assert not drop_target(child), 'remote drop target not detached'
            print(f'remote closed in {time.monotonic()-started:.3f}s; session ended, main live, child retained hidden, OLE-detach={attached}')

    started = time.monotonic()
    close(main)
    try:
        result = app.wait(timeout=50) & 0xffffffff
    except subprocess.TimeoutExpired:
        print('FAIL main close: 50s timeout')
        raise
    elapsed = time.monotonic()-started
    print(f'main WM_CLOSE case={variant} sessions={count} status=0x{result:08x} seconds={elapsed:.3f}')
    assert result == 0 and elapsed < 10
    print('PASS', variant, count)


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 1:
        sys.exit('Expected assertions enabled and no arguments')
    asyncio.run(test())
