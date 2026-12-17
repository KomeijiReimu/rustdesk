"""Two disposable desktops, one foreground connection, no outside route or artifact upload."""
import base64
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
import tomllib

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

ROOT = Path('/opt/rd-qa')
SERVER = '11.43.0.1:21116'
ACCOUNTS = {'host': (61043, 'rdhost'), 'controller': (61044, 'rdctl')}
HOST, CTL = [Path('/home') / name for _, name in ACCOUNTS.values()]
FRAME = b'Received first video frame'
PEER = b'peer info supported_encoding:'
PHASE = re.compile(rb'session recovery: round=(\d+) phase=([a-z_]+) attempt=(\d+) relay=(true|false)')


def identity():
    seed = os.urandom(32)
    pk = Ed25519PrivateKey.from_private_bytes(seed).public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
    return seed + pk, pk, base64.b64encode(pk).decode('ascii')


def seed_home(home, uid, device, password, key):
    sk, pk, text = identity()
    cfg = home / '.config/rustdesk'
    for d in [home, cfg.parent, cfg]:
        d.mkdir(mode=0o700)
    (cfg/'RustDesk.toml').write_text(f'id = "{device}"\npassword = "{password}"\nkey_pair = [{list(sk)}, {list(pk)}]\n')
    scope = {SERVER: {'pin': key, 'methods': 1}}
    (cfg/'RustDesk2.toml').write_text(f'''[options]
custom-rendezvous-server = '{SERVER}'
relay-server = '11.43.0.1:21117'
api-server = 'http://127.0.0.1:21114'
ice-servers = 'stun:11.43.0.1:3478'
key = '{key}'
secure-signal-approvals = '{json.dumps(scope)}'
direct-server = 'N'
enable-lan-discovery = 'N'
enable-check-update = 'N'
enable-clipboard = 'N'
enable-keyboard = 'N'
enable-audio = 'N'
enable-file-transfer = 'N'
verification-method = 'use-permanent-password'
approve-mode = 'password'
allow-always-software-render = 'Y'
''')
    (cfg/'RustDesk_local.toml').write_text('''[options]
enable-tcp-punch = 'N'
enable-udp-punch = 'N'
enable-ipv6-punch = 'N'
enable-webrtc = 'N'
''')
    assert tomllib.loads((cfg/'RustDesk.toml').read_text())['key_pair'] == [list(sk), list(pk)]
    for p in (*home.rglob('*'), home):
        os.chown(p, uid, uid)
    return device + ':' + text


def content(path):
    return path.read_bytes() if path.is_file() else b''


def logs(home):
    return [p.read_bytes() for p in (home/'.local/share/logs').rglob('*.log') if p.is_file()]


LOCAL_OPEN = b'Local data channel bootstrap open.'
REMOTE_OPEN = b'Remote data channel bootstrap ready'
LAN = b'Authenticated LAN/WebRTC committed; previous transport released'
PAIRED = re.compile(rb'Relayrequest ([a-f0-9-]{36}) from \S+ got paired')
LEGACY = b'used to establish WebRTC connection'


def evidence(controller, host, recovered):
    # A racing relay may say 'established' before ever carrying application data.
    # Require the render acknowledgment and host's post-auth response on each leg.
    matches = [s for s in controller if PHASE.search(s)]
    if len(matches) != 1:
        return False
    text, = matches
    events = list(PHASE.finditer(text))
    ready = [e for e in events if e[2] == b'ready']
    if not ready or ready[0].groups() != (b'1', b'ready', b'0', b'false'):
        return False
    if not (events[0].groups() == (b'1', b'connecting', b'0', b'false')
            and events[0].start() < text.find(FRAME) < ready[0].start()):
        return False
    # WAN offerer = controller; LAN offerer = host. On the host, PEER
    # is logged when preparing the response, BEFORE upgrade and actual send.
    if b'phase=failed' in text or any(LEGACY in s for s in controller + host):
        return False
    if not all(sum(s.count(LAN) for s in side) == 1 for side in (controller, host)):
        return False
    if not (events[0].start() < text.find(LOCAL_OPEN) < text.find(REMOTE_OPEN)
            < text.find(LAN) < text.find(FRAME)):
        return False
    if not any(0 <= s.find(REMOTE_OPEN) < s.find(PEER) < s.find(LOCAL_OPEN) < s.find(LAN)
               for s in host):
        return False
    responses = sum(s.count(PEER) for s in host)
    if not recovered:
        return len(ready) == responses == text.count(FRAME) == 1 and events[-1] is ready[0]
    if len(ready) != 2 or responses != 2 or text.count(FRAME) != 2:
        return False
    last = ready[1]
    reconnects = [e for e in events if e[2] == b'connecting' and e[1] == last[1]]
    if not (int(last[1]) > 1 and int(last[3]) > 0 and last[4] == b'true' and reconnects):
        return False
    start = reconnects[-1]
    relay = text.find(b'used to establish Relay connection', start.end())
    return (events[-1] is last and start[4] == b'true' and ready[0].start() < start.start()
            < relay < text.rfind(FRAME) < last.start() and b'phase=failed' not in text)


def events(side, texts):
    labels = {
        b'session recovery: round=1 phase=connecting': 'start',
        b'used to establish Relay connection': 'relay',
        LOCAL_OPEN: 'local', REMOTE_OPEN: 'remote', PEER: 'response',
        b'LAN policy unavailable or denied; keeping current route': 'denied',
        b'LAN probe declined or unreachable; keeping current route': 'declined',
        b'WebRTC session peer connection state: connected': 'connected',
        b'WebRTC session peer connection state: disconnected': 'disconnected',
        b'WebRTC session peer connection state: failed': 'failed',
        b'WebRTC session stream closed': 'closed',
        b'WebRTC data channel ended (reset or empty message)': 'ended',
        b'Peer stopped answering, reconnecting': 'offline',
        LAN: 'commit', FRAME: 'frame', b' phase=ready attempt=': 'ready',
    }
    pattern = re.compile(b'|'.join(map(re.escape, labels)))
    print(side, 'log files', len(texts))
    for index, text in enumerate(texts):
        marks = [labels[m[0]] for m in pattern.finditer(text)]
        print(side, 'timeline', index, 'events', len(marks), ' '.join(marks[:48]) or 'none')
    data = b'\n'.join(texts)
    requests = len(re.findall(rb'create_relay requested from [^\r\n]+secure: true', data))
    failures = sum(data.count(word) for word in (b'Handshake failed:', b'fall back to non-secure',
                   b'Force to update pk', b'Unverified peer identity', b'Unverified direct handshake',
                   b'Failed to receive public key', b'Insecure Connection'))
    print(side, 'security: secure_requests', requests, 'punch_ok', data.count(b'punch secure_connection ok'),
          'downgrades', failures)


def run():
    assert __debug__ and os.geteuid() == 0 and os.getpid() == 1 and Path.cwd() == ROOT
    assert os.getenv('RUNNER_ENVIRONMENT') == 'github-hosted' and os.getenv('GITHUB_ACTIONS') == 'true'
    for ns in ('mnt', 'net', 'pid'):
        assert os.environ['ORIGINAL_' + ns.upper()] != os.readlink('/proc/self/ns/' + ns)
    assert socket.if_nameindex() == [(1, 'lo')] and Path('/etc/resolv.conf').samefile('/dev/null')
    sys.path.insert(0, str(ROOT))
    import net
    os.umask(0o077)
    for db in ('passwd', 'group'):
        original = Path('/etc') / db
        data = original.read_text().rstrip('\n') + '\n'
        for uid, user in ACCOUNTS.values():
            assert not any(line.split(':')[0] == user or line.split(':')[2] == str(uid) for line in data.splitlines())
            suffix = f'{uid}::/home/{user}:/bin/bash' if db == 'passwd' else ''
            data += f'{user}:x:{uid}:{suffix}\n'
        copy = Path('/run') / ('qa-' + db)
        copy.write_text(data)
        copy.chmod(0o644)
        subprocess.run(['mount', '--bind', copy, original], check=True)
    sk, _, key = identity()
    work = Path('/root/test')
    work.mkdir()
    (work/'id_ed25519').write_bytes(base64.b64encode(sk))
    (work/'id_ed25519.pub').write_text(key)
    ids = [str(b + int.from_bytes(os.urandom(4), 'big') % 100000000) for b in (300000000, 500000000)]
    password = 'Qa' + os.urandom(16).hex()
    pins = [seed_home(HOST, 61043, ids[0], password, key), seed_home(CTL, 61044, ids[1], 'Qa' + os.urandom(16).hex(), key)]
    (CTL/'args').write_text(ids[0] + '\n' + password + '\n')
    os.chown(CTL/'args', 61044, 61044)
    processes = {}

    def launch(name, argv, **env):
        with (work/name).open('xb') as output:
            processes[name] = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=output,
                stderr=subprocess.STDOUT, env=dict(os.environ, **env), cwd=ROOT if name in ACCOUNTS else work)

    def until(label, seconds, check):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            for name, process in processes.items():
                if process.poll() is not None:
                    raise RuntimeError(f'{label}: {name} exited with {process.returncode}')
            if check():
                return
            time.sleep(.2)
        raise TimeoutError(label)

    def registered():
        server = content(work/'hbbs')
        return all(b'update_pk ' + i.encode() + b' ' in server and b'key_confirmed = true' in
                   content(home/'.config/rustdesk/RustDesk.toml') for i, home in zip(ids, (HOST, CTL)))

    with net.Lab(Ed25519PrivateKey.from_private_bytes(sk[:32])) as lab:
        try:
            launch('hbbs', [str(ROOT/'hbbs')], SECURE_SIGNAL='Y', SIGNAL_BUILDS='1.5.5-8', SIGNAL_DEVICES=','.join(pins))
            launch('hbbr', [str(ROOT/'hbbr'), '-k', key])
            until('server startup', 18, lambda: all(b'] Start' in content(work/p) for p in ('hbbs','hbbr')))
            for name in ACCOUNTS:
                launch(name, lab.prefix(name) + ['unshare', '-mpf', '--mount-proc', '--propagation', 'private',
                      '--kill-child', 'bash', str(ROOT/'side.sh'), name])
            until('two pinned registrations', 50, registered)
            print('PASS both enrolled signing identities registered on isolated v2 hbbs')
            start = time.monotonic()
            (CTL/'connect').touch(exist_ok=False)
            until('two LAN commits, first frame and pixels', 65, lambda: content(CTL/'pixels-1') and evidence(logs(CTL), logs(HOST), False))
            xid = content(CTL/'pixels-1').strip()
            assert xid.isdigit() and int(xid) > 0 and not (CTL/'pixels-2').exists()
            lab.confirm_direct()
            print(f'PASS dedicated WAN WebRTC: HELLO/WAKE, mapped ICE and bidirectional DTLS DATA; one delegated grant, both LAN commits, private ICE and bidirectional DTLS DATA, frame, ready and first X11 pattern at {time.monotonic()-start:.2f}s')
            lab.cut_direct()
            paired = set(PAIRED.findall(content(work/'hbbr')))
            cut = time.monotonic()
            assert not (CTL/'pixels-2').exists()
            (HOST/'switch').touch(exist_ok=False)
            until('new relay and post-cut pixels', 90, lambda: content(CTL/'pixels-2') and evidence(logs(CTL), logs(HOST), True))
            assert content(CTL/'pixels-2').strip() == xid
            assert set(PAIRED.findall(content(work/'hbbr'))) > paired, 'no fresh hbbr pairing'
            lab.confirm_relay()
            for home in (HOST, CTL):
                options = tomllib.loads((home/'.config/rustdesk/RustDesk2.toml').read_text())['options']
                assert json.loads(options['secure-signal-approvals']) == {SERVER: {'pin': key, 'methods': 1}}
                assert options['ice-servers'] == 'stun:11.43.0.1:3478'
                assert options['custom-rendezvous-server'] == SERVER and options['key'] == key
                local = tomllib.loads((home/'.config/rustdesk/RustDesk_local.toml').read_text())['options']
                assert all(local[k] == 'N' for k in ('enable-tcp-punch', 'enable-udp-punch',
                                                     'enable-ipv6-punch', 'enable-webrtc'))
                for file in (home/'.config/rustdesk').rglob('*.toml'):
                    assert not re.search(rb'force-always-relay\s*=\s*[\x22\x27]Y', file.read_bytes())
            print(f'PASS WAN + LAN UDP blocked: fresh hbbr pairing, frame, ready and second X11 pattern in same window after {time.monotonic()-cut:.2f}s; WebRTC-only approval and legacy switches unchanged; no persistent relay')
        finally:
            for side, home in zip(ACCOUNTS, (HOST, CTL)):
                texts = logs(home)
                events(side, texts)
                phases = [m[0].decode() for s in texts for m in PHASE.finditer(s)]
                print(side, 'LAN commits', sum(s.count(LAN) for s in texts), 'phases', phases[-20:], 'frames', sum(s.count(FRAME) for s in texts),
                      'post-auth', sum(s.count(PEER) for s in texts), 'X11 proofs', [(home/f'pixels-{i}').is_file() for i in (1,2)])
                probe = content(home/'side.log') + content(work/side) + b'\n'.join(texts)
                print(side, 'startup checks', [s.decode() for s in probe.splitlines() if re.fullmatch(
                    rb'side-guard: (namespace|image|role|mount|route|account|uid|init)|visible tmpfs over stacked mount: /(run|home|root|tmp)', s)])
                markers = [LOCAL_OPEN, REMOTE_OPEN, LAN, LEGACY, b'WebRTC session peer connection state: connected',
                           b'WebRTC session peer connection state: disconnected', b'Peer stopped answering, reconnecting',
                           b'used to establish Relay connection', b'No displays', b'cannot open display', b'Unable to open X display', b'Failed to start ipc',
                           b'error while loading shared libraries', b'command not found', b'Invalid server', b'Wrong Password',
                            b'Unverified peer identity', b'Failed to connect', b'Permission denied', b'GLX error', b'panic', b'X Error',
                            b'Traceback', b'RuntimeError', b'TimeoutError', b'BadWindow', b'No such file', b'No such process',
                            b'Invalid public key', b'Authenticated server key mismatch', b'Direct authorization withdrawn',
                            b'connection refused', b'connection reset', b'connection closed', b'timed out', b'Failed to establish',
                            b'failed to create', b'BadAccess', b'GLib-ERROR', b'Gtk-WARNING', b'display server not supported']
                print(side, 'diagnostic keywords', [k.decode() for k in markers if k.lower() in probe.lower()])
                if sys.exc_info()[0] is not None:
                    locations = re.findall(rb'\b([a-zA-Z_0-9/-]{1,72}\.rs):([0-9]{1,5})\b', b'\n'.join(
                        line[:220] for line in probe.splitlines() if b'ERROR' in line or b'WARN' in line))
                    print(side, 'recent warning/error locations', [(Path(f.decode()).name, int(n)) for f,n in locations[-10:]])
            print('server registrations', content(work/'hbbs').count(b'update_pk '), 'relay pairings', content(work/'hbbr').count(b'got paired'))
            for proc in processes.values():
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=4)


if __name__ == '__main__':
    run()
