"""Only the stock TCP backstop, not direct WAN signaling or settings UI."""
import json
import tomllib


SERVER = '127.0.0.1:21116'
OFF = {f'enable-{name}': 'N' for name in ('tcp-punch', 'udp-punch', 'ipv6-punch', 'webrtc')}


def install(config, key):
    # Consent::changed stores a JSON string in Config2, not the virtual UI options.
    approval = json.dumps({SERVER: {'pin': key, 'methods': 0}}, separators=(',', ':'))
    with (config / 'RustDesk2.toml').open('a') as f:
        f.write(f"secure-signal-approvals = '{approval}'\n")
    (config / 'RustDesk_local.toml').write_text(
        '[options]\n' + ''.join(f"{name} = '{value}'\n" for name, value in OFF.items()))
    verify(config, key)


def verify(config, key):
    opts = tomllib.loads((config / 'RustDesk2.toml').read_text(encoding='utf-8-sig'))['options']
    assert opts['custom-rendezvous-server'] == SERVER and opts['key'] == key
    assert opts['direct-server'] == 'N' and opts['ice-servers'] == 'stun:127.0.0.1:3478'
    assert json.loads(opts['secure-signal-approvals']) == {SERVER: {'pin': key, 'methods': 0}}
    local = tomllib.loads((config / 'RustDesk_local.toml').read_text(encoding='utf-8-sig'))['options']
    assert OFF.items() <= local.items()


def displayed(policy, events, host, ui, relay):
    # The green stock TCP oracle excludes relay pairing, LAN policy and upgrades.
    ok, report = policy.evidence('old', [], host, ui, relay)
    if not ok or not events or events[-1][1] != 'ready':
        return False, report
    assert events[0] == (1, 'connecting', 0, False) and events[-1] == (1, 'ready', 0, False)
    assert all(r == 1 and phase in ('connecting', 'auth', 'image', 'ready') for r, phase, _, _ in events)
    markers = (b'phase=connecting', policy.TCP + b'TCP punch', b'TCP punch secure_connection ok',
               policy.FRAME, b'phase=ready')
    positions = [ui.find(m) for m in markers]
    assert min(positions) >= 0 and positions == sorted(positions) and ui.count(b'used to establish ') == 1
    return True, report
