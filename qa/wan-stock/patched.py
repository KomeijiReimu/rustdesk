"""One desktop, one --connect, three independent hbbr processes. No raw fixture output."""
import base64
import ctypes
from ctypes import wintypes
from importlib import import_module
from ipaddress import IPv4Address, IPv4Network
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
policy = import_module('policy')  # Staged by prepare.py from the green LAN probe.


EVENT = re.compile(rb'session recovery: round=(\d+) phase=([a-z]+) attempt=(\d+) relay=(true|false)\b')
RELAY = policy.RELAY
phase = 'preflight'


def pairing(host, ui, relay, endpoint, prior):
    # Only counts and comparisons leave the runner. Never print the ID, UUID or socket.
    requests = re.findall(rb'request relay attempt, id: [^\r\n]+?, uuid: ([a-f0-9-]{36}), relay_server: ([^,\r\n]+), secure: true', ui)
    received = re.findall(rb'create_relay requested from [^\r\n]+?, relay_server: ([^,\r\n]+), uuid: ([a-f0-9-]{36}), secure: true', host)
    waiting = re.findall(rb'New relay request ([a-f0-9-]{36}) from (\S+)', relay)
    paired = re.findall(rb'Relayrequest ([a-f0-9-]{36}) from (\S+) got paired', relay)
    # The fixed relay drops the lock before logging. Either arrival can log first.
    twins = {uid for uid, _ in waiting if len({addr for u, addr in waiting if u == uid}) >= 2}
    match = (ui.count(policy.REQUEST) == len(requests) == 1 and requests[0][1] == endpoint.encode()
             and requests[0][0] not in prior and received.count(requests[0][::-1]) == 1)
    same = [addr for uid, addr in waiting if match and uid == requests[0][0]]
    pairs = [addr for uid, addr in paired if match and uid == requests[0][0]]
    return dict(requests=len(requests), host_total=len(received), same_uuid_and_endpoint=int(match),
                new_for_uuid=len(same), distinct_sources_for_uuid=len(set(same)), paired_for_uuid=len(pairs),
                selected=int(RELAY in ui), secure=int(policy.SECURE in ui), frame=int(policy.FRAME in ui),
                peer_initiated=int(b'relay requested from peer' in ui),
                generation_unpaired_twins=len(twins - {uid for uid, _ in paired}),
                bad_key=relay.count(b'Relay authentication failed'),
                host_failures=host.count(b'Failed to create relay connection'),
                ignored=host.count(b'Ignored relay request'), duplicate_pending=int(len(set(same)) >= 2),
                generation_twins=len(twins), generation_pairs=len(paired),
                distinct_pair_sources=len(set(same + pairs)))


def events(log):
    return [(int(r), p.decode(), int(n), flag == b'true') for r, p, n, flag in EVENT.findall(log)]


def displayed(stage, host, ui, relay, previous, endpoint, report, baseline=b'', at_listen=b''):
    """Report and decide from the same snapshot. Missing cross-process evidence may arrive later."""
    assert ui.startswith(baseline) and ui.startswith(at_listen)
    log = ui[len(baseline):]
    trace = events(log)
    assert not any(p in ('failed', 'legacy', 'paused') for _, p, _, _ in trace)
    starts = [m for m in EVENT.finditer(log) if m[2] == b'connecting']
    manual = stage == 'manual'
    for i, start in enumerate(starts):
        final = i + 1 == len(starts)
        segment = log[start.start():starts[i+1].start() if not final else None]
        r, _, n, flag = events(start.group())[0]
        transitions = events(segment)
        _, state, attempt, temporary = transitions[-1]
        assert state in ('connecting', 'auth', 'image', 'ready', 'waiting')
        ready = next((m for m in EVENT.finditer(segment) if m[2] == b'ready'), None)
        body = segment[:ready.start()] if ready else segment
        sample = pairing(host, body, relay, endpoint, ui[:len(baseline)+start.start()])
        report(stage, r, state, sample)
        assert not (sample['generation_twins'] or sample['bad_key'] or sample['ignored'])
        assert r == previous + i + 1 and flag == manual and all(t[0] == r for t in transitions)
        assert n >= 1 if previous else n == 0
        if not final:
            # Only a round already in flight when the new listener appeared may fail normally.
            boundary = len(at_listen) - len(baseline) - start.start()
            assert stage == 'auto' and boundary >= len(start.group())
            assert body[:boundary].count(policy.REQUEST) == body.count(policy.REQUEST)
            assert not ready and not sample['paired_for_uuid'] and not sample['secure'] and not sample['frame']
            continue
        if not ready:
            return None
        assert state == 'ready' and sum(e[1] == 'ready' for e in trace) == 1
        assert temporary == manual and attempt == n and (not manual or n == 1)
        assert not any(t[1] == 'waiting' for t in transitions)
        if (sample['same_uuid_and_endpoint'] and not sample['peer_initiated'] and sample['new_for_uuid'] == 1
                and sample['paired_for_uuid'] == sample['generation_pairs'] == 1 and sample['distinct_pair_sources'] == 2
                and 0 <= body.find(policy.REQUEST) < body.find(RELAY) < body.find(policy.SECURE) < body.find(policy.FRAME)):
            return r


def safe_route(host, ui):
    assert not any(s in host + ui for s in (policy.COMMIT, policy.TCP, b'used to establish WebRTC connection',
                   b'Handshake failed:', b'fall back to non-secure', b'Force to update pk'))


def budget(log, previous, seconds):
    transitions = events(log)
    assert policy.FRAME not in log and not any(p in ('ready', 'legacy', 'paused') for _, p, _, _ in transitions)
    if transitions and transitions[-1][1] == 'failed':
        assert 28.5 <= seconds <= 34
        r, _, n, _ = transitions[-1]
        assert r > previous and n > 0 and any(e[:2] == (r, 'connecting') for e in transitions)
        return r


def preferences(config, peer, endpoint):
    for name in ('RustDesk2.toml', 'RustDesk_local.toml', 'peers/' + peer + '.toml'):
        document = tomllib.loads((config / name).read_text(encoding='utf-8-sig'))
        if name.startswith('peers/'):
            # PeerConfig skips serializing its empty options map; require the actual saved peer.
            assert document['info']['platform'].lower() == 'windows'
            options = document.get('options', {})
        else:
            options = document['options']
        assert 'force-always-relay' not in options
        if name == 'RustDesk2.toml':
            assert options['relay-server'] == endpoint and options['custom-rendezvous-server'] == '127.0.0.1:21116'


def window(pid, peer):
    if sys.platform != 'win32':
        raise RuntimeError('Hosted Windows desktop required')
    user = ctypes.windll.user32
    matches = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(handle, _):
        hwnd = wintypes.HWND(handle)
        owner = wintypes.DWORD()
        user.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and user.IsWindowVisible(hwnd):
            title = ctypes.create_unicode_buffer(1024)
            user.GetWindowTextW(hwnd, title, len(title))
            if title.value.endswith(' - Remote Desktop - RustDesk') and ''.join(title.value.split()).startswith(peer):
                matches.append(handle)
        return True

    assert user.EnumWindows(visit, 0) and len(matches) <= 1
    return matches[0] if matches else None


def run():
    global phase
    assert sys.platform == 'win32' and os.environ['GITHUB_ACTIONS'] == 'true'
    assert os.environ['LAN_SCENARIO'] == 'deny'
    assert not os.environ.get('QA_RELAY_CONTROL') and 'TOKIO_WORKER_THREADS' not in os.environ
    assert os.environ['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk'
    assert 'GH_TOKEN' not in os.environ and 'GITHUB_TOKEN' not in os.environ
    ip = IPv4Address(os.environ.pop('LAN_QA_RELAY_IP'))
    assert any(ip in IPv4Network(net) for net in ('10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16'))
    endpoint = f'{ip}:21117'  # hbbr uses the loopback interface for administration.
    stage = Path(os.environ['RUNNER_TEMP']) / 'lan-builds'
    private = stage.parent / 'lan-private'
    app = Path(os.environ['APPDATA']) / 'RustDesk'
    config = app / 'config'
    config.mkdir()
    assert not (app / 'log').exists() and not list(private.iterdir())
    product = stage / 'candidate/rustdesk.exe'
    active = []
    print('Patched relay runtime: default')

    def launch(name, exe, *args):
        env = os.environ.copy()
        env['RUST_LOG'] = 'debug' if exe == product else 'info'
        for key in ('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY', 'ALWAYS_USE_RELAY',
                    'PORT', 'KEY', 'MASK', 'CONFIG'):
            env.pop(key, None)
        out = private / (name + '.out')
        with out.open('xb') as output:
            proc = subprocess.Popen([exe, *args], cwd=exe.parent if exe == product else private,
                                    stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, env=env)
        active.append(proc)
        return proc, out

    seed = os.urandom(32)
    root = policy.Ed25519PrivateKey.from_private_bytes(seed)
    pub = root.public_key().public_bytes(policy.Encoding.Raw, policy.PublicFormat.Raw)
    key = base64.b64encode(pub).decode('ascii')
    (private / 'id_ed25519').write_bytes(base64.b64encode(seed + pub))
    (private / 'id_ed25519.pub').write_text(key)
    delegated = policy.Ed25519PrivateKey.generate()
    cert = policy.delegation(root, delegated)
    root.public_key().verify(cert[48:], b'RustDesk/LAN/cert/v1\0' + cert[8:48])
    peer = str(100000000 + int.from_bytes(os.urandom(4), 'big') % 900000000)
    password = os.urandom(16).hex()
    conf = config / 'RustDesk.toml'
    conf.write_text(f"id = '{peer}'\npassword = '{password}'\n")
    (config / 'RustDesk2.toml').write_text(f"""[options]
custom-rendezvous-server = '127.0.0.1:21116'
relay-server = '{endpoint}'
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
    (config / 'RustDesk_local.toml').write_text(policy.local_options('deny'))
    denied = []
    hwnd = controller = None
    ui_path = None
    last_report = None
    seen = {}
    started = time.monotonic()

    def report_round(stage_name, r, state, sample):
        key = (stage_name, r)
        info = (state, sample)
        if seen.get(key) != info:
            summary = ' '.join(f'{k}={v}' for k, v in sample.items())
            print(f'SAMPLE t={time.monotonic()-started:.3f} stage={stage_name} round={r} state={state} {summary}')
            seen[key] = info

    def poll(seconds):
        nonlocal ui_path, last_report
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            assert all(p.poll() is None for p in active)
            if hwnd:
                assert window(controller.pid, peer) == hwnd
            try:
                client, _ = listener.accept()
            except TimeoutError:
                pass
            else:
                with client:
                    denied.append(policy.answer(client, cert, delegated, 'deny'))
            host = ui = b''
            for path in (app / 'log').rglob('*.log'):
                data = path.read_bytes()
                if path.parent.name.lower() == 'server':
                    host += data
                elif EVENT.search(data):
                    if ui_path is None:
                        ui_path = path
                    assert path == ui_path
                    ui = data
            safe_route(host, ui)
            trace = events(ui)
            if trace and trace[-1] != last_report:
                r, state, attempt, temporary = last_report = trace[-1]
                assert state in ('connecting', 'auth', 'image', 'ready', 'waiting', 'paused', 'failed', 'legacy')
                print(f'round={r} phase={state} attempt={attempt} temporary={int(temporary)}')
            yield host, ui
        raise TimeoutError

    def start_relay(index):
        from hashlib import sha256
        digest = sha256((stage / 'hbbr.exe').read_bytes()).hexdigest()
        assert digest == (stage / 'patched.sha256').read_text(encoding='ascii')
        print(f'Patched hbbr launch {index} SHA256={digest}')
        proc, path = launch('relay' + str(index), stage / 'hbbr.exe', '-k', '_')
        for _, ui in poll(20):
            if b'Listening on tcp :21117' in path.read_bytes():
                return proc, path, ui

    def settled_display(current, stage_name, previous, baseline=b'', at_listen=b''):
        start = time.monotonic()
        for host, ui in poll(5):
            assert events(ui)[-1][:2] == (current, 'ready')
            if time.monotonic() - start >= 2:
                log = relay_log.read_bytes()
                if displayed(stage_name, host, ui, log, previous, endpoint, report_round, baseline, at_listen) != current:
                    continue
                if stage_name == 'initial':
                    assert policy.evidence('deny', denied, host, ui, log)[0]
                preferences(config, peer, endpoint)
                return ui

    def interrupt(proc, baseline, current):
        assert proc.poll() is None and window(controller.pid, peer) == hwnd
        cut = time.monotonic()
        proc.kill()
        proc.wait(timeout=5)
        active.remove(proc)
        for _, ui in poll(12):
            assert ui.startswith(baseline)
            changes = events(ui[len(baseline):])
            assert not any(e[1] in ('ready', 'failed', 'legacy', 'paused') for e in changes)
            if any(r > current and p == 'connecting' and n >= 1 for r, p, n, _ in changes):
                return cut

    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 21121))
        listener.listen()
        listener.settimeout(0.12)
        phase = 'OSS hbbs and patched relay startup'
        relay, relay_log, _ = start_relay(1)
        _, hbbs = launch('hbbs', stage / 'hbbs.exe', '-r', endpoint, '-k', '_')
        for _ in poll(25):
            if b'Listening on tcp/udp :21116' in hbbs.read_bytes():
                break
        phase = 'registration'
        launch('server', product, '--server')
        for _ in poll(45):
            if b'update_pk ' + peer.encode() + b' ' in hbbs.read_bytes() and b'key_confirmed = true' in conf.read_bytes():
                break
        print('OSS registration and key confirmation verified')
        phase = 'authenticated patched relay, first display and window'
        controller, _ = launch('controller', product, '--connect', peer, '--password', password)
        previous_report = None
        for host, ui in poll(75):
            log = relay_log.read_bytes()
            current = displayed('initial', host, ui, log, 0, endpoint, report_round)
            ok, report = policy.evidence('deny', denied, host, ui, log)
            if report != previous_report:
                print(report)
                previous_report = report
            if ok and current == 1:
                hwnd = window(controller.pid, peer)
                if hwnd:
                    break
        phase = 'initial saved preferences'
        baseline = settled_display(1, 'initial', 0)
        print('PASS: LAN denied; authenticated patched relay, frame and round 1 display; remote HWND bound to --connect')

        phase = 'first relay kill and observed interruption'
        lost = interrupt(relay, baseline, 1)
        phase = 'automatic display recovery'
        relay, relay_log, at_listen = start_relay(2)
        for host, ui in poll(32):
            current = displayed('auto', host, ui, relay_log.read_bytes(), 1, endpoint, report_round, baseline, at_listen)
            if current:
                break
        elapsed = time.monotonic() - lost
        assert elapsed <= 31
        baseline = settled_display(current, 'auto', 1, baseline, at_listen)
        print(f'PASS: new relay pairing and automatic display round={current} after {elapsed:.1f}s; same process and HWND')

        phase = 'sustained relay loss and 30-second failure'
        lost = interrupt(relay, baseline, current)
        for _, ui in poll(35):
            assert ui.startswith(baseline)
            elapsed = time.monotonic() - lost
            failed = budget(ui[len(baseline):], current, elapsed)
            if failed:
                break
        print(f'PASS: continuous outage reached failed after {elapsed:.1f}s; same process and HWND')
        phase = 'no spontaneous retry after budget'
        baseline = ui
        relay, relay_log, _ = start_relay(3)
        restored = time.monotonic()
        for _, ui in poll(5):
            assert ui.startswith(baseline) and not events(ui[len(baseline):])
            log = relay_log.read_bytes()
            assert b' got paired' not in log and b'New relay request ' not in log
            if time.monotonic() - restored >= 2:
                break
        preferences(config, peer, endpoint)
        phase = 'manual one-shot relay control (unverified if inaccessible)'
        result = subprocess.run(['powershell.exe', '-NoProfile', '-NonInteractive', '-File',
                                 Path(__file__).with_name('retry.ps1'), str(hwnd), str(controller.pid)],
                                capture_output=True, timeout=25)
        if result.returncode not in (0, 10):
            print(f'UNVERIFIED: one-shot control not invoked; probe status={result.returncode}')
            sys.exit(2)
        print('One-shot relay control invoked by ' + ('UI Automation' if result.returncode == 0 else 'local OCR'))
        phase = 'manual one-shot relay display'
        for host, ui in poll(32):
            current = displayed('manual', host, ui, relay_log.read_bytes(), failed, endpoint, report_round, baseline)
            if current:
                break
        phase = 'one-shot relay persistence check'
        settled_display(current, 'manual', failed, baseline)
        print(f'PASS: manual temporary relay display round={current}, new pairing, same process and HWND; force-always-relay absent')


if __name__ == '__main__':
    if not __debug__:
        sys.exit('Assertions required')
    try:
        run()
    except Exception as error:
        # Only a fixed phase, exception category and our line number; never child data.
        tb = error.__traceback__
        assert tb is not None
        while tb.tb_next and tb.tb_next.tb_frame.f_code.co_filename == __file__:
            tb = tb.tb_next
        print(f'FAILED: {phase}; {type(error).__name__} at patched.py:{tb.tb_lineno}')
        sys.exit(1)
