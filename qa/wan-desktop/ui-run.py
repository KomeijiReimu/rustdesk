"""Three fresh DEB processes on a private X display; keep the profile across restart."""
from importlib import import_module
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
import tomllib

ROOT = Path('/opt/rd-qa')
sys.path.insert(0, str(ROOT/'profile'))
probe = import_module('probe')

HOME = probe.HOME
UID = probe.UID
STORE = HOME/'.config/rustdesk/RustDesk2.toml'
OTHER = {'127.0.0.2:21116': {'pin': probe.PIN, 'methods': 4}}
INITIAL = {**OTHER, probe.SERVER: {'pin': probe.PIN, 'methods': 3, 'public_stun_v1': True}}
ENROLLED = {**OTHER, probe.SERVER: {'pin': probe.PIN, 'methods': 0}}
METHODS = ('enable-tcp-punch', 'enable-udp-punch', 'enable-ipv6-punch', 'enable-webrtc')


def verify(expected, key):
    options = tomllib.loads(STORE.read_text())['options']
    assert options['custom-rendezvous-server'] == probe.SERVER and options.get('key', '') == key
    assert json.loads(options[probe.AUTH]) == expected, 'unexpected scoped approvals'
    local = tomllib.loads((STORE.parent/'RustDesk_local.toml').read_text())['options']
    assert all(local[k] == 'N' for k in METHODS), 'global settings changed'


def session(stage):
    assert os.getuid() == UID and Path.home() == HOME and Path.cwd() == HOME
    assert Path('/proc/1/exe').samefile('/usr/bin/timeout') and os.environ['RD_QA_ISOLATED_SETTINGS'] == '1'
    assert {n for _, n in socket.if_nameindex()} == {'lo'} and Path('/etc/resolv.conf').samefile('/dev/null')
    wm = subprocess.Popen(['openbox', '--sm-disable'], stdout=subprocess.DEVNULL)
    end = time.monotonic() + 10
    while b'window id #' not in subprocess.check_output(['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'], timeout=3):
        assert wm.poll() is None and time.monotonic() < end, 'no window manager'
        time.sleep(.1)
    print('UI: private X11 window manager ready')
    server = subprocess.Popen([probe.EXE, '--server'], stdout=subprocess.DEVNULL)
    probe.wait_server(server)
    print('UI: verified installed server PID, UID and IPC socket')
    subprocess.run([sys.executable, '-IBu', ROOT/'settings.py', stage], check=True, timeout=145)
    assert wm.poll() is None and server.poll() is None
    probe.wait_server(server)
    print('UI: original installed server still owns IPC')


def main():
    assert os.getpid() == 1 and Path.cwd() == ROOT and Path('/etc/resolv.conf').samefile('/dev/null')
    probe.preflight()
    probe.fixture()
    env, path, _ = probe.seed(HOME/'.config', UID, 'settings', None)
    assert path == STORE
    for stage, expected in [('revoke', OTHER), ('restart', OTHER), ('enroll', ENROLLED)]:
        key = probe.PIN if stage == 'enroll' else ''
        if stage != 'restart':
            # Only create fixtures between PID namespaces, never edit a live profile.
            if stage == 'enroll':
                verify(OTHER, '')
                (HOME/'.config').rename(HOME/'revoked-profile')
                probe.seed(HOME/'.config', UID, 'settings', None)
            options = {'custom-rendezvous-server': probe.SERVER, 'key': key,
                       probe.AUTH: json.dumps(INITIAL if stage == 'revoke' else OTHER),
                       'enable-lan-discovery': 'N', 'direct-server': 'N',
                       'allow-always-software-render': 'Y', 'api-server': 'http://127.0.0.1:21114'}
            path.write_text('[options]\n' + ''.join(f'{k} = {json.dumps(v)}\n' for k,v in options.items()))
            local = path.parent/'RustDesk_local.toml'
            local.write_text('[options]\nlang = "en"\nenable-check-update = "N"\n' +
                             ''.join(f'{k} = "N"\n' for k in METHODS))
            os.chown(local, UID, UID)
        verify(INITIAL if stage == 'revoke' else OTHER, key)
        runtime = Path('/run')/('settings-' + stage)
        runtime.mkdir(mode=0o700)
        os.chown(runtime, UID, UID)
        print('Settings desktop phase:', stage)
        with (Path('/root')/(stage + '.log')).open('xb') as log, (Path('/root')/(stage + '.err')).open('xb') as err:
            result = subprocess.run([
                'timeout', '--kill-after=4s', '185s',
                'unshare', '-mpf', '--mount-proc', '--propagation', 'private', '--kill-child',
                'bash', '-euc', '''
                    [[ $$ == 1 && $EUID == 0 ]]
                    mount -n -t tmpfs -o mode=1777,nodev,nosuid tmpfs /tmp
                    install -d -m 1777 /tmp/.X11-unix
                    exec setpriv --reuid=61042 --regid=61042 --clear-groups --no-new-privs \
                        timeout --foreground --kill-after=4s 175s xvfb-run -n 93 \
                        -s '-screen 0 1440x1024x24 -dpi 96 -nolisten tcp -noreset +extension GLX' \
                        dbus-run-session -- /usr/bin/python3 -IBu /opt/rd-qa/ui-run.py "$1"
                ''', 'bash', stage], cwd=HOME, stdin=subprocess.DEVNULL, stdout=log, stderr=err,
                env=dict(env, PATH='/usr/sbin:/usr/bin:/sbin:/bin', LANG='C.UTF-8', XDG_RUNTIME_DIR=str(runtime),
                         RD_QA_ISOLATED_SETTINGS='1', GDK_BACKEND='x11', GDK_SCALE='1', GDK_DPI_SCALE='1',
                         NO_AT_BRIDGE='1', LIBGL_ALWAYS_SOFTWARE='1', GALLIUM_DRIVER='llvmpipe', LP_NUM_THREADS='2'))
        lines = Path(log.name).read_text(errors='replace').splitlines()
        for line in lines:
            if line.startswith(('UI: ', 'PASS settings: ')):
                print(line)
        if result.returncode or 'UI: original installed server still owns IPC' not in lines:
            # The namespace and its logs will be destroyed. Keep only fixed markers and QA line numbers.
            text = Path(err.name).read_text(errors='replace') + '\n' + '\n'.join(lines)
            frames = re.findall(r'File "/opt/rd-qa/(ui-run|settings|profile/probe)\.py", line (\d{1,5})', text)
            markers = ('TimeoutError', 'TimeoutExpired', 'AssertionError', 'KeyError', 'TypeError', 'ImportError',
                       'FileNotFoundError', 'ModuleNotFoundError', 'Permission denied', 'Operation not permitted',
                       'Xvfb failed', 'xauth:', 'openbox:', 'no window manager', 'cannot open display', 'dbus-run-session:',
                       'server socket timeout', '--server exited', 'wrong socket owner', 'Failed to start ipc',
                       'error while loading shared libraries', 'GLib-ERROR', 'Gtk-WARNING', 'panicked at')
            print('Settings failure:', stage, 'exit', result.returncode, 'frames', frames[-8:],
                  'markers', [m for m in markers if m in text])
            raise SystemExit(1)
        verify(expected, key)
        print('PASS settings:', stage, 'post-exit disk, unrelated approval and legacy method values verified')


if __name__ == '__main__':
    assert __debug__
    if len(sys.argv) == 1:
        main()
    else:
        assert len(sys.argv) == 2 and sys.argv[1] in ('revoke', 'restart', 'enroll')
        session(sys.argv[1])
