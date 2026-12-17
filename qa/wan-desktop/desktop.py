"""One isolated compatibility run: controller-host, classic TCP relay only."""
import base64
from contextlib import closing
import os
from pathlib import Path
import re
import socket
import sqlite3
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
RELAY = b'used to establish Relay connection'
MODES = ('new-new-stock',)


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
    (cfg/'RustDesk2.toml').write_text(f'''[options]
custom-rendezvous-server = '{SERVER}'
relay-server = '11.43.0.1:21117'
api-server = 'http://127.0.0.1:21114'
key = '{key}'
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
lang = 'en'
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


def evidence(controller, host, relay):
    # relay=false is the recovery driver's initial preference, not the actual transport.
    matches = [s for s in controller if PHASE.search(s)]
    if (len(matches) != 1 or relay.count(b'got paired') != 1
            or sum(s.count(PEER) for s in host) != 1
            or sum(s.count(FRAME) for s in controller) != 1
            or sum(s.count(b'used to establish ') for s in controller) != 1):
        return False
    text, = matches
    events = list(PHASE.finditer(text))
    return ([e.groups() for e in events] == [(b'1', phase, b'0', b'false')
            for phase in (b'connecting', b'image', b'ready')]
            and events[0].end() < text.find(RELAY) < events[1].start()
            < text.find(FRAME) < events[2].start())


def registrations(work, pins, homes):
    expected = {device: base64.b64decode(key) for device, key in (pin.split(':') for pin in pins)}
    server = content(work/'hbbs')
    if not all(b'update_pk ' + i.encode() + b' ' in server and b'key_confirmed = true' in
               content(home/'.config/rustdesk/RustDesk.toml') for i, home in zip(expected, homes)):
        return False
    # Stock hbbs has no SIGNAL_DEVICES. Check the exact registered keys on both servers.
    with closing(sqlite3.connect(f'file:{work}/db_v2.sqlite3?mode=ro', uri=True)) as db:
        return dict(db.execute('SELECT id, pk FROM peer')) == expected


def security(texts):
    data = b'\n'.join(texts)
    requested = len(re.findall(rb'create_relay requested from [^\r\n]+secure: true', data))
    failures = sum(data.count(s) for s in (b'Handshake failed:', b'fall back to non-secure',
                   b'Force to update pk', b'Unverified peer identity', b'Unverified direct handshake',
                   b'Failed to receive public key', b'Insecure Connection'))
    return requested, data.count(b'punch secure_connection ok'), failures


def association(lab, relay, host, controller):
    # Correlate only inside the disposable lab. IDs, addresses and ports never leave this process.
    from net import PUBLIC
    uid = rb'([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})'
    record = re.compile(rb'(New relay request|Relayrequest) '+uid+
                        rb' from (?:\[::ffff:)?([0-9.]+)\]?:([0-9]{1,5})( got paired)?')
    requests = re.compile(rb'create_relay requested from [^\r\n]+?, uuid: '+uid+rb', secure: (true|false)')
    errors = re.compile(rb'Failed to create relay connection for [^\r\n]+? with uuid '+uid+rb':')
    all_host = b'\n'.join(host)
    tokens = requests.findall(all_host)
    streams = lab.relay_flows()
    sessions = {}
    unmatched = 0
    for kind, ident, address, raw_port, paired in record.findall(relay):
        side = PUBLIC.get(address.decode('ascii'))
        if not side or (kind == b'Relayrequest') != bool(paired):
            unmatched += 1
            continue
        seq = lab.relay_seq(side, int(raw_port))
        if not seq:
            unmatched += 1
        sessions.setdefault(ident, []).append((side, seq, 'paired' if paired else 'pending'))
    # The relay-response path logs no controller UUID. Map by the controller NAT
    # flow only when each round established exactly one transport, in order.
    parts = [t for t in controller if PHASE.search(t)]
    turns = {}
    if len(parts) == 1:
        text, = parts
        starts = [m for m in PHASE.finditer(text) if m[2] == b'connecting']
        for i, m in enumerate(starts):
            chunk = text[m.start():starts[i+1].start() if i+1 < len(starts) else None]
            turns[i+1] = (int(m[1]), chunk)
    mapped = (len(turns) == len([s for s in streams if s['side'] == 'controller']) and
              all(chunk.count(RELAY) == 1 for _, chunk in turns.values()))
    categories = (b'Handshake failed:', b'fall back to non-secure', b'Force to update pk',
                  b'Unverified peer identity', b'Unverified direct handshake',
                  b'Failed to receive public key', b'Insecure Connection')
    for side, texts in [('host', host), ('controller', controller)]:
        counts = [sum(s.count(k) for s in texts) for k in categories]
        print('audit: security', side, *counts)
    for rnd, chunk in turns.values():
        print('audit: controller round', rnd, 'relay', chunk.count(RELAY), 'frame', chunk.count(FRAME),
              'ready', chunk.count(b' phase=ready '), 'errors', *[chunk.count(k) for k in categories])
    for ident, _ in tokens:
        sessions.setdefault(ident, [])
    valid = (len(sessions) == len(tokens) == len(turns) == 1 and not unmatched and mapped and
             len(streams) == 2 and relay.count(b'New relay request ') == relay.count(b'got paired') == 1)
    for index, (ident, legs) in enumerate(sessions.items(), 1):
        by_side = {side:(seq, state) for side,seq,state in legs}
        ctl_seq, ctl_state = by_side.get('controller', (0, 'absent'))
        host_seq, host_state = by_side.get('host', (0, 'absent'))
        rnd = turns.get(ctl_seq, (0,))[0] if mapped else 0
        requested = tokens.count((ident, b'true'))
        failed = [line for line in all_host.splitlines() if (m := errors.search(line)) and m[1] == ident]
        print('audit: group', index, 'round', rnd, 'host', host_seq, host_state, 'controller', ctl_seq, ctl_state,
              'sides', len(by_side), 'entries', len(legs), 'secure', requested, 'failed', len(failed),
              'errors', *[sum(line.count(k) for line in failed) for k in categories])
        valid = (valid and len(legs) == 2 and host_seq == ctl_seq == rnd == requested == 1 and
                 {host_state,ctl_state} == {'pending','paired'} and not failed)
    print('audit: totals groups', len(sessions), 'unmatched', unmatched, 'strict', int(valid))
    return valid


def run():
    if not __debug__ or len(sys.argv) != 2 or sys.argv[1] not in MODES:
        raise SystemExit(64)
    mode = sys.argv[1]
    ctl, host, *stock = mode.split('-')
    builds = {'controller': ctl, 'host': host}
    servers = ROOT/'stock' if stock else ROOT
    assert os.geteuid() == 0 and os.getpid() == 1 and Path.cwd() == ROOT
    assert os.getenv('RUNNER_ENVIRONMENT') == 'github-hosted' and os.getenv('GITHUB_ACTIONS') == 'true'
    outer = {}
    for ns in ('mnt', 'net', 'pid'):
        current = os.readlink('/proc/self/ns/' + ns)
        assert os.environ['ORIGINAL_' + ns.upper()] != current
        outer['QA_OUTER_' + ns.upper()] = current
    assert socket.if_nameindex() == [(1, 'lo')] and Path('/etc/resolv.conf').samefile('/dev/null')
    trees = [Path('/usr')/tree/'rustdesk' for tree in ('share', 'lib')]
    original_trees = [p.stat() for p in trees]
    if 'old' in builds.values():
        for path in trees:
            assert not path.samefile(ROOT/'legacy'/path.relative_to('/'))
    print('compat', mode, 'classic relay; controller', ctl, 'host', host, 'server', 'stock' if stock else 'new')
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

    with net.Lab() as lab:
        try:
            # With all local direct switches off, both builds retain a TCP punch backstop.
            # Server policy forces a relay response before a punch can start.
            signal = {} if stock else dict(SECURE_SIGNAL='Y', SIGNAL_BUILDS='1.5.5-8', SIGNAL_DEVICES=','.join(pins))
            launch('hbbs', [str(servers/'hbbs')], ALWAYS_USE_RELAY='Y', **signal)
            launch('hbbr', [str(servers/'hbbr'), '-k', key])
            until('server startup', 18, lambda: all(b'] Start' in content(work/p) for p in ('hbbs','hbbr')))
            assert b'ALWAYS_USE_RELAY=Y' in content(work/'hbbs')
            for name in ACCOUNTS:
                launch(name, lab.prefix(name) + ['unshare', '-mpf', '--mount-proc', '--propagation', 'private',
                      '--kill-child', 'bash', str(ROOT/'side.sh'), name, builds[name]], **outer)
            until('two signing identities', 50, lambda: registrations(work, pins, (HOST, CTL)))
            for name, build in builds.items():
                assert f'side-build: {build}'.encode() in content(work/name).splitlines()
            assert all(os.path.samestat(p.stat(), st) for p, st in zip(trees, original_trees))
            print('PASS both IDs and Ed25519 keys registered; side mounts verified; outer mounts unchanged')
            before = lab.baseline()
            start = time.monotonic()
            (CTL/'connect').touch(exist_ok=False)
            until('relay authentication, first frame and pixels', 65, lambda: content(CTL/'pixels-1') and
                  evidence(logs(CTL), logs(HOST), content(work/'hbbr')))
            xid = content(CTL/'pixels-1').strip()
            assert xid.isdigit() and int(xid) > 0 and not (CTL/'pixels-2').exists()
            first = lab.confirm_relay(before)
            print(f'PASS relay post-auth, first frame, ready and first X11 pattern at {time.monotonic()-start:.2f}s')
            until('local connection status', 45, lambda: content(CTL/'encrypted-relay') or content(CTL/'relay-ui-failure'))
            assert evidence(logs(CTL), logs(HOST), content(work/'hbbr'))
            if content(CTL/'encrypted-relay').strip() == xid and not content(CTL/'relay-ui-failure'):
                print('PASS local controller reports encrypted TCP relay on the first-round X11 window')
            (HOST/'switch').touch(exist_ok=False)
            until('second pattern and return payload', 30, lambda: content(CTL/'pixels-2') and lab.has_return_traffic(first))
            assert content(CTL/'pixels-2').strip() == xid
            lab.confirm_relay(first)
            assert evidence(logs(CTL), logs(HOST), content(work/'hbbr'))
            assert registrations(work, pins, (HOST, CTL))
            requests, _, errors = security(logs(HOST))
            assert requests and not errors and not security(logs(CTL))[2], 'missing secure request or downgrade'
            for home in (HOST, CTL):
                options = tomllib.loads((home/'.config/rustdesk/RustDesk2.toml').read_text())['options']
                assert not options.get('secure-signal-approvals') and options['custom-rendezvous-server'] == SERVER
                local = tomllib.loads((home/'.config/rustdesk/RustDesk_local.toml').read_text())['options']
                assert all(local.get('enable-' + k) == 'N' for k in ('tcp-punch','udp-punch','ipv6-punch','webrtc'))
                for file in (home/'.config/rustdesk').rglob('*.toml'):
                    assert not re.search(rb'force-always-relay\s*=\s*[\x22\x27]Y', file.read_bytes())
        finally:
            for side, home in zip(ACCOUNTS, (HOST, CTL)):
                texts = logs(home)
                requests, punch, downgrades = security(texts)
                print(side, 'security: secure_requests', requests, 'punch_ok', punch, 'downgrades', downgrades)
                phases = [m[0].decode() for s in texts for m in PHASE.finditer(s)]
                print(side, 'phases', phases[-20:], 'frames', sum(s.count(FRAME) for s in texts),
                      'post-auth', sum(s.count(PEER) for s in texts), 'X11 proofs', [(home/f'pixels-{i}').is_file() for i in (1,2)])
                probe = content(home/'side.log') + content(work/side) + b'\n'.join(texts)
                print(side, 'startup checks', [s.decode() for s in probe.splitlines() if re.fullmatch(
                    rb'side-guard: (namespace|image|role|mount|route|account|uid|init|build|overlay)|side-build: (new|old)|visible tmpfs over stacked mount: /(run|home|root|tmp)', s)])
                markers = [b'No displays', b'cannot open display', b'Unable to open X display', b'Failed to start ipc',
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
            first = content(CTL/'pixels-1').strip()
            status = content(CTL/'encrypted-relay').strip()
            failure = content(CTL/'relay-ui-failure').strip()
            if failure:
                stages = (b'window', b'tab', b'hover', b'tooltip', b'ocr-error', b'ocr-mismatch', b'marker')
                print('audit: UI failed', failure.decode('ascii') if failure in stages else 'unknown')
            matched = bool(first and first == status and not failure)
            print('audit: encrypted relay UI matched', int(matched))
            linked = association(lab, content(work/'hbbr'), logs(HOST), logs(CTL))
            for proc in processes.values():
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=4)
    assert linked and matched, 'missing first round evidence'
    print('PASS', mode, 'two X11 patterns; one window, one authenticated session, one bidirectional TCP relay pair')


if __name__ == '__main__':
    run()
