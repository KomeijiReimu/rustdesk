"""One fresh hosted Windows desktop per scenario. Emit only fixed evidence labels."""
import base64
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat


COMMIT = b'Authenticated LAN/WebRTC committed'
FRAME = b'Received first video frame'
LOCAL = b'is_local: true'
TCP = b'used to establish TCP connection with '
RELAY = b'used to establish Relay connection with '
REQUEST = b'request relay attempt, id: '
SECURE = b'punch secure_connection ok'


def local_options(mode):
    # On private hbbs, unset WebRTC keeps the legacy offer off but allows a
    # post-login upgrade. UDP enabled prevents the all-disabled TCP backstop.
    if mode == 'old':
        return '[options]\n'
    return "[options]\nenable-tcp-punch = 'N'\nenable-udp-punch = 'Y'\n"


def delegation(root, delegated):
    body = delegated.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
    body += (int(time.time()) + 600).to_bytes(8, 'big')
    return b'RDLP0001' + body + root.sign(b'RustDesk/LAN/cert/v1\0' + body)


def answer(client, cert, delegated, mode):
    assert mode in ('allow', 'deny')
    client.settimeout(1)
    client.sendall(cert)
    data = b''
    while len(data) < 32:
        part = client.recv(33 - len(data))
        assert part
        data += part
    assert len(data) == 32
    if mode == 'deny':
        return 'denied'  # Same as policy.py: close without sending a signature.
    message = b'RustDesk/LAN/allow/v1\0' + data
    signature = delegated.sign(message)
    delegated.public_key().verify(signature, message)
    client.sendall(signature)
    return 'granted'


def evidence(mode, events, server, controller, relay):
    flags = {
        'intranet': b'Handle intranet from ' in server and LOCAL in controller,
        'tcp_selected': TCP in controller,
        'relay_attempt': REQUEST in controller,
        'secure_request': bool(re.search(rb'create_relay requested from [^\r\n]+secure: true', server)),
        'paired': b' got paired' in relay,
        'relay_selected': RELAY in controller,
        'handshake': SECURE in controller,
        'released': bool(re.search(rb'Relay of [^\r\n]+ closed', relay)),
        'granted': 'granted' in events,
        'denied': 'denied' in events,
        'host_commit': COMMIT in server,
        'controller_commit': COMMIT in controller,
        'first_frame': FRAME in controller,
        'handshake_error': any(m in server + controller for m in
                               (b'Handshake failed:', b'fall back to non-secure', b'Force to update pk')),
    }
    expected = {'intranet', 'handshake', 'first_frame'}
    if mode == 'old':
        expected.add('tcp_selected')
        sequence = [LOCAL, TCP, SECURE, FRAME]
    else:
        expected.update(('relay_attempt', 'secure_request', 'paired', 'relay_selected'))
        sequence = [LOCAL, REQUEST, RELAY, SECURE]
        if mode == 'allow':
            expected.update(('granted', 'released', 'host_commit', 'controller_commit'))
            sequence.append(COMMIT)
        else:
            expected.add('denied')
        sequence.append(FRAME)
    ok = {k for k, value in flags.items() if value} == expected
    if ok:
        positions = [controller.index(marker) for marker in sequence]
        ok = positions == sorted(positions)
    return ok, ' '.join(f'{k}={int(v)}' for k, v in flags.items())


def run():
    assert sys.platform == 'win32' and os.environ['GITHUB_ACTIONS'] == 'true'
    assert os.environ['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk'
    assert 'GH_TOKEN' not in os.environ and 'GITHUB_TOKEN' not in os.environ
    mode = os.environ['LAN_SCENARIO']
    assert mode in ('allow', 'deny', 'old')
    stage = Path(os.environ['RUNNER_TEMP']) / 'lan-builds'
    private = stage.parent / 'lan-private'
    app = Path(os.environ['APPDATA']) / 'RustDesk'
    config = app / 'config'
    config.mkdir()
    assert not (app / 'log').exists() and not list(private.iterdir())
    processes = []

    def launch(name, exe, args, cwd):
        env = os.environ.copy()
        env['RUST_LOG'] = 'debug' if exe.name == 'rustdesk.exe' else 'info'
        for key in ('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY', 'ALWAYS_USE_RELAY'):
            env.pop(key, None)
        if exe.name != 'rustdesk.exe':
            for key in ('PORT', 'KEY', 'MASK', 'CONFIG'):
                env.pop(key, None)
        with (private / (name + '.out')).open('xb') as output:
            proc = subprocess.Popen([exe, *args], cwd=cwd, stdin=subprocess.DEVNULL,
                                    stdout=output, stderr=subprocess.STDOUT, env=env)
        processes.append(proc)

    # Generate the exact seed || public representation read by stock hbbs and hbbr.
    seed = os.urandom(32)
    root = Ed25519PrivateKey.from_private_bytes(seed)
    pub = root.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
    key = base64.b64encode(pub).decode('ascii')
    (private / 'id_ed25519').write_bytes(base64.b64encode(seed + pub))
    (private / 'id_ed25519.pub').write_text(key)
    peer = str(100000000 + int.from_bytes(os.urandom(4), 'big') % 900000000)
    password = os.urandom(16).hex()
    conf = config / 'RustDesk.toml'
    conf.write_text(f"id = '{peer}'\npassword = '{password}'\n")
    # Stock hbbr reserves loopback TCP connections for its admin protocol.
    relay_endpoint = os.environ.pop('LAN_QA_RELAY_IP') + ':21117'
    (config / 'RustDesk2.toml').write_text(f"""[options]
custom-rendezvous-server = '127.0.0.1:21116'
relay-server = '{relay_endpoint}'
api-server = 'http://127.0.0.1:21114'
ice-servers = 'stun:127.0.0.1:3478'
key = '{key}'
direct-server = 'N'
enable-lan-discovery = 'N'
enable-check-update = 'N'
enable-clipboard = 'N'
enable-audio = 'N'
enable-file-transfer = 'N'
enable-keyboard = 'N'
verification-method = 'use-permanent-password'
approve-mode = 'password'
""")
    (config / 'RustDesk_local.toml').write_text(local_options(mode))
    with socket.socket() as listener:
        delegated = Ed25519PrivateKey.generate()
        cert = delegation(root, delegated)
        root.public_key().verify(cert[48:], b'RustDesk/LAN/cert/v1\0' + cert[8:48])
        if mode != 'old':
            listener.bind(('127.0.0.1', 21121))
            listener.listen()
            listener.settimeout(0.2)
            launch('hbbr', stage / 'hbbr.exe', ['-k', '_'], private)
        launch('hbbs', stage / 'hbbs.exe', ['-r', relay_endpoint, '-k', '_'], private)
        deadline = time.monotonic() + 25
        while not (b'Listening on tcp/udp :21116' in (private / 'hbbs.out').read_bytes() and
                   (mode == 'old' or b'Listening on tcp :21117' in (private / 'hbbr.out').read_bytes())):
            assert all(p.poll() is None for p in processes) and time.monotonic() < deadline
            time.sleep(0.2)
        print('OSS rendezvous only; relay and policy offline' if mode == 'old' else
              'OSS rendezvous, relay and local delegation responder ready')
        host = stage / 'candidate'
        controller = stage / ('old' if mode == 'old' else 'candidate')
        launch('server', host / 'rustdesk.exe', ['--server'], host)
        events = []
        connected = False
        deadline = time.monotonic() + 45
        previous = ''
        while time.monotonic() < deadline:
            assert all(p.poll() is None for p in processes)
            if not connected:
                registered = b'update_pk ' + peer.encode() + b' ' in (private / 'hbbs.out').read_bytes()
                if registered and b'key_confirmed = true' in conf.read_bytes():
                    print('Disposable ID registered and key confirmed before connection')
                    launch('controller', controller / 'rustdesk.exe', ['--connect', peer, '--password', password], controller)
                    connected = True
                    deadline = time.monotonic() + 75
                else:
                    time.sleep(0.2)
                continue
            if mode == 'old':
                time.sleep(0.2)
            else:
                try:
                    client, _ = listener.accept()
                except TimeoutError:
                    pass
                else:
                    with client:
                        events.append(answer(client, cert, delegated, mode))
            host_log = ui_log = b''
            for path in (app / 'log').rglob('*.log'):
                if path.parent.name.lower() == 'server':
                    host_log += path.read_bytes()
                else:
                    ui_log += path.read_bytes()
            relay = b'' if mode == 'old' else (private / 'hbbr.out').read_bytes()
            ok, report = evidence(mode, events, host_log, ui_log, relay)
            if report != previous:
                print(report)
                previous = report
            if ok:
                print('PASS: ' + {'allow': 'two authenticated LAN commits before first frame; relay released',
                                  'deny': 'authorization declined; first frame on original relay',
                                  'old': 'previous controller received first frame over LAN TCP without relay'}[mode])
                return
        print('FAILED: ' + ('missing session evidence' if connected else 'registration or key confirmation'))
        sys.exit(1)


if __name__ == '__main__':
    try:
        run()
    except Exception:
        print('FAILED: private fixture or child process')
        sys.exit(1)
