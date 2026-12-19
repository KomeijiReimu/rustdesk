"""LAN authorization for stock OSS hbbs 1.1.16 and the pilot and AUTO builds."""

import base64
from ctypes import CDLL, c_void_p
from datetime import datetime, timezone
import os
from pathlib import Path
import re
from select import select
import socket
import stat
import struct
import subprocess
import sys
import time

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, NoEncryption, PrivateFormat, PublicFormat


DATA = Path('/var/lib/rustdesk-server')
LOG = Path('/var/log/rustdesk-server/hbbs.log')
HANDOFF = Path('/run/rd-lan-policy/delegation')
ADMIN = ('127.0.0.1', 21115)
ALLOW = b'ALWAYS_USE_RELAY: false\n'
LIFETIME = 12 * 3600
RECORD = struct.Struct('!QQ32s112s')
PER_IP_PENDING = 8
MAX_SOURCES = 8192
WINDOW = 60
BAN_SECONDS = 600
STOCK, PILOT, AUTO = range(3)
SERVICE_ENV = frozenset(b'''
    PATH HOME USER LOGNAME SHELL LANG LANGUAGE TZ TERM TMPDIR
    LC_ALL LC_CTYPE LC_NUMERIC LC_TIME LC_COLLATE LC_MONETARY LC_MESSAGES LC_PAPER
    LC_NAME LC_ADDRESS LC_TELEPHONE LC_MEASUREMENT LC_IDENTIFICATION
    INVOCATION_ID JOURNAL_STREAM SYSTEMD_EXEC_PID NOTIFY_SOCKET WATCHDOG_PID WATCHDOG_USEC
    MEMORY_PRESSURE_WATCH MEMORY_PRESSURE_WRITE CREDENTIALS_DIRECTORY RUNTIME_DIRECTORY
    STATE_DIRECTORY CACHE_DIRECTORY LOGS_DIRECTORY CONFIGURATION_DIRECTORY
    XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME XDG_STATE_HOME XDG_RUNTIME_DIR
'''.split())


def check_environment(env, profile):
    if not env.endswith(b'\0'):
        raise ValueError('incomplete hbbs environment')
    if profile == STOCK:
        if any(item.partition(b'=')[0].upper().replace(b'-', b'_') in (
                b'MASK', b'PORT', b'KEY', b'CONFIG', b'BIND',
                b'SECURE_SIGNAL', b'SIGNAL_BUILDS', b'SIGNAL_DEVICES')
                for item in env.split(b'\0')):
            raise ValueError('unexpected hbbs environment')
        return
    if profile not in (PILOT, AUTO):
        raise ValueError('unsupported hbbs profile')
    signal = {}
    for item in env[:-1].split(b'\0'):
        name, sep, value = item.partition(b'=')
        if not sep:
            raise ValueError('invalid hbbs environment')
        if name in SERVICE_ENV:
            continue
        if name not in (b'SECURE_SIGNAL', b'SIGNAL_BUILDS', b'SIGNAL_DEVICES') or name in signal:
            raise ValueError('unexpected hbbs environment')
        signal[name] = value
    if not signal:
        return
    if profile == AUTO and signal == {b'SECURE_SIGNAL': b'AUTO'}:
        return
    if signal.get(b'SECURE_SIGNAL') != b'Y' or signal.get(b'SIGNAL_BUILDS') != b'1.5.5-8':
        raise ValueError('unsupported pilot flags')
    ids, keys = set(), set()
    for entry in signal.get(b'SIGNAL_DEVICES', b'').split(b','):
        device, _, encoded = entry.partition(b':')
        key = base64.b64decode(encoded, validate=True)
        if (not re.fullmatch(rb'[A-Za-z0-9_.-]{1,253}', device) or len(key) != 32
                or base64.b64encode(key) != encoded or device in ids or key in keys):
            raise ValueError('invalid pilot device')
        ids.add(device)
        keys.add(key)
    if len(ids) != 2:
        raise ValueError('unexpected pilot device count')


def start_ticks(pid):
    # Linux proc_pid_stat field 22, after the parenthesized process name.
    return int(Path(f'/proc/{pid}/stat').read_bytes().rsplit(b') ', 1)[1].split()[19])


def checked_hbbs():
    output = subprocess.check_output(
        ['/usr/bin/systemctl', 'show', 'rustdesk-hbbs.service', '--timestamp=us',
         '--property=MainPID,ActiveState,ExecMainStartTimestamp'],
        env={'LC_ALL': 'C', 'TZ': 'UTC'}, timeout=3, text=True)
    fields = dict(line.split('=', 1) for line in output.splitlines())
    pid = int(fields['MainPID'])
    if fields['ActiveState'] != 'active' or pid <= 1:
        raise ValueError('inactive hbbs')
    ticks = start_ticks(pid)
    proc = Path(f'/proc/{pid}')
    if (os.readlink(proc / 'exe') != '/usr/bin/hbbs' or os.readlink(proc / 'cwd') != str(DATA)
            or (proc / 'cmdline').read_bytes() != b'/usr/bin/hbbs\0'):
        raise ValueError('unexpected hbbs launch')
    env = (proc / 'environ').read_bytes()
    try:
        (DATA / '.env').lstat()
    except FileNotFoundError:
        pass
    else:
        raise ValueError('unexpected .env')

    started = datetime.strptime(fields['ExecMainStartTimestamp'], '%a %Y-%m-%d %H:%M:%S.%f UTC')
    return pid, ticks, started.replace(tzinfo=timezone.utc), env


def check_startup(started, public):
    # /proc/environ cannot prove whether hbbs loaded a since-removed .env. Consume
    # only the first startup after systemd's timestamp; never resync on peer text.
    for path, kind in ((LOG.parent, stat.S_ISDIR), (LOG, stat.S_ISREG)):
        meta = path.lstat()
        if meta.st_uid != 0 or not kind(meta.st_mode) or meta.st_mode & 0o022:
            raise ValueError('unsafe startup evidence')
    stock = (
        rb'common\.rs:(?:121\] Private key comes from id_ed25519|'
        rb'147\] Private/public key written to id_ed25519/id_ed25519\.pub)',
        rb'rendezvous_server\.rs:1243\] Key: ' + re.escape(public),
        rb'peer\.rs:84\] DB_URL=.+',
        rb'rendezvous_server\.rs:107\] serial=0',
        rb'common\.rs:45\] rendezvous-servers=.*',
        rb'rendezvous_server\.rs:109\] Listening on tcp/udp :21116',
        rb'rendezvous_server\.rs:110\] Listening on tcp :21115, extra port for NAT test',
        rb'rendezvous_server\.rs:111\] Listening on websocket :21118',
        rb'rendezvous_server\.rs:146\] mask: None',
        rb'rendezvous_server\.rs:147\] local-ip: ""',
        rb'common\.rs:45\] relay-servers=.*',
        rb'rendezvous_server\.rs:161\] ALWAYS_USE_RELAY=[YN]',
        rb'rendezvous_server\.rs:193\] Start',
    )
    pilot = (
        rb'common\.rs:366\] Private key comes from id_ed25519',
        rb'rendezvous_server\.rs:1718\] Key: ' + re.escape(public),
        rb'peer\.rs:91\] DB_URL=\./db_v2\.sqlite3',
        rb'rendezvous_server\.rs:183\] serial=0',
        rb'common\.rs:105\] rendezvous-servers=\[\]',
        rb'rendezvous_server\.rs:230\] mask: None',
        rb'rendezvous_server\.rs:231\] local-ip: ""',
        rb'common\.rs:105\] relay-servers=\[\]',
        rb'rendezvous_server\.rs:238\] Listening on tcp/udp \[::\]:21116',
        rb'rendezvous_server\.rs:239\] Listening on tcp \[::\]:21115, extra port for NAT test',
        rb'rendezvous_server\.rs:243\] Listening on websocket \[::\]:21118',
        rb'rendezvous_server\.rs:248\] ALWAYS_USE_RELAY=N',
        rb'rendezvous_server\.rs:1824\] SECURE_TCP=Y',
        rb'rendezvous_server\.rs:288\] Start',
    )
    auto = (
        pilot[0],
        rb'rendezvous_server\.rs:1728\] Key: ' + re.escape(public),
        *pilot[2:-2],
        rb'rendezvous_server\.rs:1834\] SECURE_TCP=Y',
        pilot[-1],
    )
    profiles = {STOCK: stock, PILOT: pilot, AUTO: auto}
    previous = started
    index = 0
    with LOG.open('rb') as log:
        while line := log.readline(4096):
            record = re.fullmatch(rb'\[([^]]+)\] (.*)\n', line)
            if not record:
                break
            logged = datetime.strptime(record[1].decode('ascii'), '%Y-%m-%d %H:%M:%S.%f %z')
            if not index and logged < started:
                continue
            if logged < previous or (logged - started).total_seconds() >= 2:
                break
            profiles = {name: lines for name, lines in profiles.items()
                        if re.fullmatch(rb'INFO \[src/' + lines[index], record[2])}
            if not profiles:
                break
            previous = logged
            index += 1
            for name, lines in profiles.items():
                if index == len(lines):
                    return name
    raise ValueError('unverified hbbs startup')


def issue():
    if CDLL(None).prctl(4, 0, 0, 0, 0):  # PR_SET_DUMPABLE
        raise RuntimeError('cannot protect issuer')
    pid, ticks, started, env = checked_hbbs()
    private = DATA / 'id_ed25519'
    public = DATA / 'id_ed25519.pub'
    for path in (private, public):
        meta = path.lstat()
        if (meta.st_uid != 0 or not stat.S_ISREG(meta.st_mode) or meta.st_size > 128
                or meta.st_mode & (0o077 if path == private else 0o022)):
            raise ValueError('unsafe identity')
    encoded = public.read_bytes().strip()
    pub = base64.b64decode(encoded, validate=True)
    profile = check_startup(started, encoded)
    check_environment(env, profile)
    raw = base64.b64decode(private.read_bytes().strip(), validate=True)
    root = Ed25519PrivateKey.from_private_bytes(raw[:32])
    if (len(raw) != 64 or raw[32:] != pub
            or root.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw) != pub):
        raise ValueError('inconsistent identity')
    delegated = Ed25519PrivateKey.generate()
    seed = delegated.private_bytes(Encoding.Raw, PrivateFormat.Raw, NoEncryption())
    expiry = struct.pack('!Q', int(time.time()) + LIFETIME)
    body = delegated.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw) + expiry
    cert = b'RDLP0001' + body + root.sign(b'RustDesk/LAN/cert/v1\0' + body)
    owner = HANDOFF.parent.stat()
    if not owner.st_uid or owner.st_mode & 0o077:
        raise ValueError('runtime directory not private')
    with HANDOFF.open('xb') as out:
        out.write(RECORD.pack(pid, ticks, seed, cert))
        out.flush()
        os.fchown(out.fileno(), owner.st_uid, owner.st_gid)


def relay_allows_lan():
    # No request data reaches the admin socket. Require the complete line and EOF.
    deadline = time.monotonic() + 0.3
    with socket.socket() as admin:
        admin.settimeout(0.3)
        admin.connect(ADMIN)
        admin.sendall(b'aur')
        reply = b''
        while len(reply) <= len(ALLOW):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            admin.settimeout(remaining)
            chunk = admin.recv(len(ALLOW) + 1 - len(reply))
            if not chunk:
                return reply == ALLOW
            reply += chunk
    return False


def sign_requests(channel, pidfd, key, cert):
    expiry = int.from_bytes(cert[40:48], 'big')
    channel.settimeout(1)
    channel.sendall(cert)
    while True:
        ready, _, _ = select([pidfd, channel], [], [])
        if pidfd in ready:
            return
        challenge = channel.recv(33)
        if len(challenge) != 32:
            raise ValueError('listener unavailable')
        try:
            allowed = relay_allows_lan()
        except OSError:
            allowed = False
        if select([pidfd], [], [], 0)[0] or not 0 < expiry - time.time() <= LIFETIME:
            return
        channel.sendall(key.sign(b'RustDesk/LAN/allow/v1\0' + challenge) if allowed else b'-')
        time.sleep(0.05)  # Bound admin traffic even if the public endpoint is flooded.


def run():
    if CDLL(None).prctl(4, 0, 0, 0, 0):  # Deny same-UID worker access to the signer via /proc.
        raise RuntimeError('cannot protect signer')
    pid, ticks, seed, cert = RECORD.unpack(HANDOFF.read_bytes())
    HANDOFF.unlink()
    pidfd = os.pidfd_open(pid)
    if start_ticks(pid) != ticks:
        raise ValueError('hbbs replaced')
    key = Ed25519PrivateKey.from_private_bytes(seed)
    signer, worker = socket.socketpair(type=socket.SOCK_SEQPACKET)
    command = [sys.executable, '-I', '-B', __file__, 'listen', str(worker.fileno())]
    with subprocess.Popen(command, pass_fds=(worker.fileno(),)), signer, worker:
        worker.close()
        sign_requests(signer, pidfd, key, cert)


def restrict_listener():
    # The public worker needs accept(), never a new connection to the admin port.
    lib = CDLL('libseccomp.so.2')
    lib.seccomp_init.restype = c_void_p
    ctx = c_void_p(lib.seccomp_init(0x7fff0000))  # SCMP_ACT_ALLOW
    if not ctx:
        raise RuntimeError('seccomp init')
    for name in (b'socket', b'connect', b'io_uring_setup'):
        number = lib.seccomp_syscall_resolve_name(name)
        if number < 0 or lib.seccomp_rule_add(ctx, 0x00050001, number, 0):  # EPERM
            raise RuntimeError('seccomp rule')
    if lib.seccomp_load(ctx):
        raise RuntimeError('seccomp load')
    lib.seccomp_release(ctx)


def listen(channel):
    cert = channel.recv(113)
    if len(cert) != 112:
        return
    bind = os.environ['RDLP_BIND']
    if bind not in ('127.0.0.1', '0.0.0.0'):
        raise ValueError('unexpected bind address')
    with socket.create_server((bind, 21121), backlog=32) as server:
        restrict_listener()
        serve(server, channel, cert)


class SourceLimits:
    def __init__(self):
        self.recent = {}
        self.banned_until = {}
        self.next_cleanup = 0

    def blocked(self, ip, now):
        if now >= self.next_cleanup:
            self.next_cleanup = now + WINDOW
            self.recent = {k: v for k, v in self.recent.items() if v[-1][0] > now - WINDOW}
            self.banned_until = {k: v for k, v in self.banned_until.items() if v > now}
        return self.banned_until.get(ip, 0) > now

    def admit(self, ip, malformed, now):
        # Connections accepted together can still be pending when a ban starts.
        if self.blocked(ip, now):
            return False
        if ip not in self.recent and len(self.recent) + len(self.banned_until) >= MAX_SOURCES:
            return False
        events = [(t, bad) for t, bad in self.recent.get(ip, ()) if t > now - WINDOW]
        events.append((now, malformed))
        invalid = sum(bad for _, bad in events)
        if invalid >= 5 or len(events) - invalid > 60:
            self.recent.pop(ip, None)
            self.banned_until[ip] = now + BAN_SECONDS
            reason = 'malformed' if malformed else 'rate'
            print(f'LAN policy ban ip={ip} reason={reason} seconds={BAN_SECONDS}',
                  file=sys.stderr, flush=True)
            return False
        self.recent[ip] = events
        return not malformed


def serve(server, channel, cert):
    clients = {}
    limits = SourceLimits()
    server.setblocking(False)
    channel.settimeout(1)
    while True:
        watched = [channel, *clients]
        if len(clients) < 32:
            watched.append(server)
        ready, _, _ = select(watched, [], [], 0.2 if clients else None)
        if channel in ready:  # The signer exited.
            return
        if server in ready:
            try:
                client, (ip, _) = server.accept()
            except (BlockingIOError, ConnectionAbortedError):
                continue
            if limits.blocked(ip, time.monotonic()) or sum(
                    addr == ip for addr, _, _ in clients.values()) >= PER_IP_PENDING:
                client.close()
            else:
                client.settimeout(0.1)
                try:
                    client.sendall(cert)
                except OSError:
                    client.close()
                else:
                    clients[client] = ip, time.monotonic() + 2, b''
        for client, (ip, deadline, data) in list(clients.items()):
            if time.monotonic() >= deadline:
                client.close()
                del clients[client]
                continue
            if client not in ready:
                continue
            try:
                chunk = client.recv(33 - len(data))
            except OSError:
                chunk = b''
            data += chunk
            if chunk and len(data) < 32:
                clients[client] = ip, deadline, data
                continue
            del clients[client]
            with client:
                # EOF, resets and partial requests are not evidence of abuse.
                if not chunk or not limits.admit(ip, len(data) > 32, time.monotonic()):
                    continue
                channel.sendall(data)
                answer = channel.recv(65)
                if len(answer) == 64:
                    try:
                        client.sendall(answer)
                    except OSError:
                        pass  # Peer disconnected.


if __name__ == '__main__':
    try:
        if sys.argv[1:] == ['issue'] and os.geteuid() == 0:
            issue()
        elif sys.argv[1:] == ['run'] and os.geteuid() != 0:
            run()
        elif len(sys.argv) == 3 and sys.argv[1] == 'listen' and os.geteuid() != 0:
            listen(socket.socket(fileno=int(sys.argv[2])))
        else:
            raise ValueError('invalid invocation')
    except Exception:
        sys.exit('LAN policy unavailable; refusing authorization')
