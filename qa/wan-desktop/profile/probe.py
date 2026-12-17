"""Disposable GitHub Ubuntu runner only. No product process before preflight."""
import json
import os
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import time
import tomllib

EXE = Path('/usr/bin/rustdesk')
UID = 61042
HOME = Path('/home/rdprofile')
IPC = Path(f'/tmp/RustDesk-{UID}/ipc')
AUTH = 'secure-signal-approvals'
MARK = 'qa-profile-marker'
SERVER = '127.0.0.1:21116'
PIN = 'AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE='


def require(ok, message):
    if not ok:
        raise SystemExit('FAIL profile: ' + message)


def preflight():
    for key, value in [('GITHUB_ACTIONS', 'true'), ('RUNNER_OS', 'Linux'), ('IMAGE_OS', 'ubuntu24')]:
        require(os.getenv(key) == value, f'{key} guard')
    require(os.geteuid() == 0 and os.uname().machine == 'x86_64', 'requires namespace root on x86_64')
    require(Path.cwd() == Path('/opt/rd-qa'), 'unexpected working directory')
    for ns in ('pid', 'mnt', 'net'):
        original = os.getenv('ORIGINAL_' + ns.upper(), '')
        current = os.readlink('/proc/self/ns/' + ns)
        require(re.fullmatch(ns + r':\[\d+\]', original) and current != original, f'{ns} not isolated')
        require(os.readlink('/proc/1/ns/' + ns) == current, f'wrong /proc or init {ns}')
    require({name for _, name in socket.if_nameindex()} == {'lo'}, 'non-loopback network')
    mounts = {}
    for line in Path('/proc/self/mountinfo').read_text().splitlines():
        fields = line.split()
        require(not any(f.startswith('shared:') for f in fields[6:]), 'shared mount propagation')
        mounts[fields[4]] = fields[fields.index('-') + 1]
    for path in ('/home', '/root', '/tmp', '/run'):
        require(mounts.get(path) == 'tmpfs', f'expected private tmpfs at {path}')
    for path in [HOME, Path('/root/.config/rustdesk'), IPC.parent, Path('/tmp/RustDesk-0'),
                 Path('/tmp/RustDesk-service'), Path('/run/rd-profile')]:
        require(not os.path.lexists(path), f'pre-existing fixture or configuration: {path}')
    require(EXE.resolve(strict=True) == Path('/usr/share/rustdesk/rustdesk') and os.access(EXE, os.X_OK),
            'missing installed release symlink')
    require(Path('/usr/share/rustdesk/lib/librustdesk.so').is_file(), 'missing bundled core')


def fixture():
    work = Path('/run/rd-profile')
    work.mkdir(mode=0o700)
    for name, suffix in [('group', ':'), ('passwd', f':{UID}::{HOME}:/usr/sbin/nologin')]:
        target = Path('/etc') / name
        original = target.read_text()
        for line in original.splitlines():
            cols = line.split(':')
            require(cols[0] != 'rdprofile' and cols[2] != str(UID), 'fixture UID/GID already used')
        copy = work / name
        copy.write_text(original.rstrip('\n') + f'\nrdprofile:x:{UID}{suffix}\n')
        copy.chmod(0o644)
        subprocess.run(['/usr/bin/mount', '--bind', copy, target], check=True)
    HOME.mkdir(mode=0o700)
    os.chown(HOME, UID, UID)


def seed(base, uid, marker, approval):
    base.mkdir(mode=0o700)
    cfg = base / 'rustdesk'
    cfg.mkdir(mode=0o700)
    primary, secondary = cfg / 'RustDesk.toml', cfg / 'RustDesk2.toml'
    primary.write_text(f'id = "{815000000 + uid}"\n')
    options = {'custom-rendezvous-server': SERVER, 'key': PIN, MARK: marker}
    if approval is not None:
        options[AUTH] = json.dumps({SERVER: {'pin': PIN, 'methods': 3, 'public_stun_v1': approval}})
    secondary.write_text('[options]\n' + ''.join(f'{k} = {json.dumps(v)}\n' for k, v in options.items()))
    for path in (base, cfg, primary, secondary):
        os.chown(path, uid, uid)
    home, user = (HOME, 'rdprofile') if uid else (Path('/root'), 'root')
    env = dict(PATH='/usr/bin:/bin', HOME=str(home), USER=user, LOGNAME=user,
               XDG_CONFIG_HOME=str(base), XDG_SESSION_TYPE='x11', RUSTDESK_FORCED_DISPLAY_SERVER='x11')
    return env, secondary, options.get(AUTH)


def verify(profile, marker):
    _, path, approval = profile
    opts = tomllib.loads(path.read_text())['options']
    require(opts.get(MARK) == marker, f'ordinary setting did not persist: {path}')
    require(opts.get(AUTH) == approval, f'authorization changed: {path}')


def wait_server(proc):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        require(proc.poll() is None, f'--server exited: {proc.returncode}')
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(1)
            try:
                peer.connect(str(IPC))
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.1)
                continue
            pid, uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require((pid, uid) == (proc.pid, UID) and IPC.stat().st_uid == UID, 'wrong socket owner')
            require(EXE.samefile(f'/proc/{pid}/exe'), 'wrong server executable')
            print(f'profile: verified installed --server pid={pid} uid={uid} socket={IPC}')
            return
    raise SystemExit('FAIL profile: server socket timeout')


def probe():
    preflight()
    fixture()
    for i, user_grant in enumerate((True, None)):
        marker = f'active-{i}'
        user = seed(HOME / f'cfg-{i}', UID, marker, user_grant)
        proc = subprocess.Popen([EXE, '--server'], user=UID, group=UID, extra_groups=[],
                                env=user[0], cwd=HOME, start_new_session=True,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_server(proc)
            for j, root_grant in enumerate((False, None) if user_grant else (True,)):
                root = seed(Path(f'/root/rd-profile-{i}-{j}'), 0, 'not-active', root_grant)
                for args in [(MARK,), (MARK, f'changed-{i}-{j}'), (AUTH, ''), (MARK,)]:
                    cli = subprocess.run([EXE, '--option', *args], cwd='/root', env=root[0],
                                         capture_output=True, text=True, timeout=10, check=True)
                    if len(args) == 1:
                        require(marker in cli.stdout.splitlines(), 'CLI did not return active marker')
                    elif args[0] == MARK:
                        marker = args[1]
                    verify(root, marker)
                    verify(user, marker)
                    require(proc.poll() is None, 'server stopped during CLI test')
                print(f'PASS profile: root STUN={root_grant}, user STUN={user_grant}; read/write/clear/read')
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)


if __name__ == '__main__':
    probe()
