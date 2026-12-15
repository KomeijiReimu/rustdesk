"""Optional, single-purpose LAN authorization for the stock OSS hbbs 1.1.16 unit."""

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
    if not env.endswith(b'\0') or any(
            item.partition(b'=')[0].upper() in (b'MASK', b'PORT', b'KEY', b'CONFIG')
            for item in env.split(b'\0')):
        raise ValueError('unexpected hbbs environment')
    try:
        (DATA / '.env').lstat()
    except FileNotFoundError:
        pass
    else:
        raise ValueError('unexpected .env')

    started = datetime.strptime(fields['ExecMainStartTimestamp'], '%a %Y-%m-%d %H:%M:%S.%f UTC')
    return pid, ticks, started.replace(tzinfo=timezone.utc)


def check_startup(started, public):
    # /proc/environ cannot prove whether hbbs loaded a since-removed .env. Consume
    # only the first startup after systemd's timestamp; never resync on peer text.
    for path, kind in ((LOG.parent, stat.S_ISDIR), (LOG, stat.S_ISREG)):
        meta = path.lstat()
        if meta.st_uid != 0 or not kind(meta.st_mode) or meta.st_mode & 0o022:
            raise ValueError('unsafe startup evidence')
    expected = (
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
            if (logged < previous or (logged - started).total_seconds() >= 2
                    or not re.fullmatch(rb'INFO \[src/' + expected[index], record[2])):
                break
            previous = logged
            index += 1
            if index == len(expected):
                return
    raise ValueError('unverified hbbs startup')


def issue():
    if CDLL(None).prctl(4, 0, 0, 0, 0):  # PR_SET_DUMPABLE
        raise RuntimeError('cannot protect issuer')
    pid, ticks, started = checked_hbbs()
    private = DATA / 'id_ed25519'
    public = DATA / 'id_ed25519.pub'
    for path in (private, public):
        meta = path.lstat()
        if (meta.st_uid != 0 or not stat.S_ISREG(meta.st_mode) or meta.st_size > 128
                or meta.st_mode & (0o077 if path == private else 0o022)):
            raise ValueError('unsafe identity')
    encoded = public.read_bytes().strip()
    pub = base64.b64decode(encoded, validate=True)
    check_startup(started, encoded)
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


def serve(server, channel, cert):
    clients = {}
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
                client, _ = server.accept()
            except (BlockingIOError, ConnectionAbortedError):
                continue
            client.settimeout(0.1)
            try:
                client.sendall(cert)
            except OSError:
                client.close()
            else:
                clients[client] = time.monotonic() + 2, b''
        for client, (deadline, data) in list(clients.items()):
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
                clients[client] = deadline, data
                continue
            del clients[client]
            with client:
                if len(data) != 32:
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
