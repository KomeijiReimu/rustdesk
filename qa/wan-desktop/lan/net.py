"""Single desktop run in a disposable, already isolated Linux network namespace."""

from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
import threading
import time

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat


SERVER = '11.43.0.1'
PEERS = {'host': ('10.1.0.2', '11.41.0.2'), 'controller': ('10.2.0.2', '11.42.0.2')}
PUBLIC = {wan: name for name, (_, wan) in PEERS.items()}
PRIVATE = {lan: name for name, (lan, _) in PEERS.items()}
POLICY = 21121
COOKIE = 0x2112a442
FRAME_BYTES = 16 * 1024
HANDSHAKE_LIMIT = 8 * 1024


class Lab:
    def __init__(self, issuer):
        self.signer = Ed25519PrivateKey.generate()
        body = self.signer.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
        body += struct.pack('!Q', int(time.time()) + 300)
        self.cert = b'RDLP0001' + body + issuer.sign(b'RustDesk/LAN/cert/v1\0' + body)
        self.digest = self.grant = None
        self.policy_up, self.policy_down = bytearray(), bytearray()
        self.lan_pair = None
        self.stack = ExitStack()
        self.ns = {}
        self.done = threading.Event()
        self.lock = threading.Lock()
        self.error = None
        self.counts = Counter({name + suffix: 0 for name in PEERS
                               for suffix in ('_stun', '_udp', '_up', '_down')})
        self.mapped = set()
        self.nominations = set()
        self.early_tcp = {}
        self.early = {n + d: bytearray() for n in PEERS for d in ('_up', '_down')}
        self.pair = None  # controller, host
        self.confirmed = False
        self.cut = None

    def prefix(self, name):
        return ['nsenter', f'--net=/proc/{self.ns[name].pid}/ns/net', '--']

    def _run(self, name, *args, rules=None):
        prefix = [] if name == 'outer' else self.prefix(name)
        return subprocess.run(prefix + list(args), input=rules, text=True, stdout=-1,
                              check=True, timeout=5).stdout.strip()

    def __enter__(self):
        if (not __debug__ or os.geteuid() or socket.if_nameindex() != [(1, 'lo')]
                or not Path('/etc/resolv.conf').samefile('/dev/null')):
            raise RuntimeError('requires unoptimized Python in isolated loopback-only root namespace')
        try:
            self._setup()
            self.stun = self.stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
            self.stun.bind((SERVER, 3478))
            self.stun.settimeout(1)
            self.policy = self.stack.enter_context(socket.create_server((SERVER, POLICY)))
            self.policy.settimeout(1)
            self.capture = self.stack.enter_context(socket.socket(
                socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3)))
            self.capture.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
            self.capture.settimeout(1)
            self.worker = threading.Thread(target=self._observe, daemon=True)
            self.worker.start()
            self.stack.callback(self._stop)
            return self
        except BaseException:
            self.stack.close()
            raise

    def __exit__(self, *exc):
        self.stack.close()

    def _setup(self):
        run = self._run
        for name in ('host', 'controller', 'hostnat', 'controllernat'):
            p = self.stack.enter_context(subprocess.Popen(
                ['unshare', '-n', 'sh', '-ec', 'echo ready; exec sleep 900'], stdout=-1))
            self.stack.callback(p.kill)
            assert p.stdout is not None
            assert select.select([p.stdout], [], [], 5)[0] and p.stdout.readline() == b'ready\n'
            self.ns[name] = p
        names = ['outer', *self.ns]
        assert len({run(n, 'readlink', '/proc/self/ns/net') for n in names}) == 5
        for name in names:
            run(name, 'ip', 'link', 'set', 'lo', 'up')
        run('outer', 'ip', 'addr', 'add', SERVER + '/32', 'dev', 'lo')
        transit = []
        for name, (lan, wan) in PEERS.items():
            router = name + 'nat'
            other, = PEERS.keys() - {name}
            remote_lan, remote = PEERS[other]
            policy_rule = (f'iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} tcp dport {POLICY} accept'
                           if name == 'host' else '')
            gateway, uplink = lan[:-1] + '1', wan[:-1] + '1'
            for a, b, owner in [(name, 'outside', router), ('inside', 'eth0', name)]:
                run('outer', 'ip', 'link', 'add', a, 'type', 'veth', 'peer', 'name', b)
                run('outer', 'ip', 'link', 'set', b, 'netns', str(self.ns[owner].pid))
            run('outer', 'ip', 'link', 'set', 'inside', 'netns', str(self.ns[router].pid))
            for owner, iface, ip in [(name, 'eth0', lan), (router, 'inside', gateway),
                                     (router, 'outside', wan), ('outer', name, uplink)]:
                run(owner, 'ip', 'addr', 'add', ip + '/30', 'dev', iface)
                run(owner, 'ip', 'link', 'set', iface, 'up')
            for addr in (SERVER, remote, remote_lan):
                run(name, 'ip', 'route', 'add', addr + '/32', 'via', gateway)
                run(router, 'ip', 'route', 'add', addr + '/32', 'via', uplink)
            run('outer', 'ip', 'route', 'add', wan + '/32', 'dev', name, 'src', SERVER)
            run('outer', 'ip', 'route', 'add', lan + '/32', 'via', wan, 'dev', name)
            run(router, 'nft', '-f', '-', rules=f'''table inet edge {{
 chain input {{ type filter hook input priority filter; policy drop; }}
 chain forward {{
  type filter hook forward priority filter; policy drop;
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} tcp dport {{ 21115, 21116, 21117 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} udp dport {{ 3478, 21116 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {remote} udp dport 1024-65535 accept
  {policy_rule}
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {remote_lan} udp sport 49152-65534 udp dport 49152-65534 accept
  iifname "outside" oifname "inside" ip saddr {remote_lan} ip daddr {lan} udp sport 49152-65534 udp dport 49152-65534 accept
  iifname "outside" oifname "inside" ip daddr {lan} ct state established accept
 }}
 chain postrouting {{
  type nat hook postrouting priority srcnat; policy accept;
  oifname "outside" ip saddr {lan} ip daddr {{ {SERVER}, {remote} }} snat ip to {wan}
 }}
}}
''')
            run(router, 'sh', '-ec', 'echo 1 > /proc/sys/net/ipv4/ip_forward')
            transit.append(f'iifname "{name}" oifname "{other}" ip saddr {wan} ip daddr {remote} ip protocol udp accept')
            transit.append(f'iifname "{name}" oifname "{other}" ip saddr {lan} ip daddr {remote_lan} udp sport 49152-65534 udp dport 49152-65534 accept')
        run('outer', 'nft', '-f', '-', rules='''table inet transit {
 chain forward {
  type filter hook forward priority filter; policy drop;
''' + '\n'.join(transit) + '\n }\n}\n')
        Path('/proc/sys/net/ipv4/ip_forward').write_text('1\n')
        for name in names:
            for family in ('-4', '-6'):
                assert not run(name, 'ip', family, 'route', 'show', 'table', 'all', 'default')
        print('net: five isolated namespaces; no default routes; separate SNAT and private UDP-only /32 transit', file=sys.stderr)

    def _issue(self):
        conn, addr = self.policy.accept()
        with conn:
            assert addr[0] == PEERS['host'][1] and self.digest is None, 'unexpected policy request'
            conn.settimeout(.6)
            conn.sendall(self.cert)
            self.digest = conn.recv(32, socket.MSG_WAITALL)
            assert len(self.digest) == 32, 'short policy digest'
            signature = self.signer.sign(b'RustDesk/LAN/allow/v1\0' + self.digest)
            conn.sendall(signature)
            self.grant = self.cert + signature
            self.counts['grants'] += 1

    def _binding(self):
        body, addr = self.stun.recvfrom(65536)
        ip, port = addr
        assert ip in PUBLIC
        if len(body) < 20 or struct.unpack_from('!HHI', body) != (1, len(body) - 20, COOKIE):
            self.counts['other_stun'] += 1
            return
        value = int.from_bytes(socket.inet_aton(ip), 'big') ^ COOKIE
        xor = struct.pack('!HHHHI', 0x20, 8, 1, port ^ (COOKIE >> 16), value)
        self.stun.sendto(struct.pack('!HH', 0x101, len(xor)) + body[4:20] + xor, addr)
        self.mapped.add(addr)
        assert len(self.mapped) <= 128, 'STUN mapping limit'
        self.counts[PUBLIC[ip] + '_stun'] += 1

    def _packet(self):
        pkt, addr = self.capture.recvfrom(65536 + 14)
        if addr[0] not in PEERS or pkt[12:14] != b'\x08\x00' or pkt[23] not in (6, 17):
            return
        src, dst = socket.inet_ntoa(pkt[26:30]), socket.inet_ntoa(pkt[30:34])
        outgoing = addr[2] == socket.PACKET_OUTGOING
        # Observe forwarded datagrams on egress only: ingress also includes blackholed attempts.
        if not outgoing and dst != SERVER:
            return
        end = 14 + int.from_bytes(pkt[16:18], 'big')
        ihl = 14 + (pkt[14] & 15) * 4
        assert ihl >= 34 and end <= len(pkt) and not int.from_bytes(pkt[20:22], 'big') & 0x3fff
        a, b = struct.unpack_from('!HH', pkt, ihl)
        udp = pkt[23] == 17
        start = ihl + (8 if udp else (pkt[ihl + 12] >> 4) * 4)
        size = end - start
        assert size >= 0
        c = self.counts
        if SERVER in (src, dst):
            peer, port = (dst, a) if outgoing else (src, b)
            if not udp and port == 21117:
                leg = PUBLIC[peer] + ('_down' if outgoing else '_up')
                c[leg] += size
                if self.cut is None and size:
                    assert c[leg] < HANDSHAKE_LIMIT, 'early relay data'
                    seq = int.from_bytes(pkt[ihl+4:ihl+8], 'big')
                    self._early_segment(leg, b if outgoing else a, seq, pkt[start:end])
            elif port == POLICY:
                assert not udp and PUBLIC[peer] == 'host', 'unexpected policy peer'
                # Check order on the capture stream, not socket readiness: a
                # single drain may also contain earlier WAN application data.
                assert c['controller_hello'] and c['wake'] and c['host_hello'], 'policy before signaling'
                assert c['host_udp'] and c['controller_udp'], 'policy before WAN DATA'
                leg = 'policy_down' if outgoing else 'policy_up'
                c[leg] += size
                assert c[leg] <= (176 if outgoing else 32), 'excess policy data'
                (self.policy_down if outgoing else self.policy_up).extend(pkt[start:end])
            elif port == 21116:
                # RendezvousMessage field 30: framed TCP SecureSignal HELLO
                # and bare UDP WAKE with a 32-byte ticket. Never log the ticket.
                if not outgoing and not udp and pkt[start:end] == b'\x14\xf2\x01\x02\x08\x01':
                    c[PUBLIC[peer] + '_hello'] += 1
                if outgoing and udp and PUBLIC[peer] == 'host' and size == 39 and pkt[start:start+7] == b'\xf2\x01\x24\x08\x02\x2a\x20':
                    c['wake'] += 1
                c['service_packets'] += 1
            else:
                c['service_packets'] += 1
            return
        local = src in PRIVATE
        names = PRIVATE if local else PUBLIC
        prefix = 'lan_' if local else ''
        assert udp and {src, dst} == names.keys() and names[dst] == addr[0]
        if local:
            assert c['grants'] == 1 and self.policy_down == self.grant and self.policy_up == self.digest, 'private probe before grant'
            assert all(49152 <= port <= 65534 for port in (a, b)), 'unexpected LAN port'
        selected = self.lan_pair if local else self.pair
        c['forwarded'] += 1
        flow = ((src, a), (dst, b))
        body = pkt[start:end]
        assert int.from_bytes(pkt[ihl+4:ihl+6], 'big') == len(body) + 8, 'bad UDP length'
        if body[:4] in (b'RDP?', b'RDP!'):
            raise AssertionError('unexpected KCP punch')
        if not local and not set(flow) <= self.mapped:
            # ICE also checks host candidates. Never credit those to this pair.
            assert not body.startswith(b'\x17\xfe\xfd'), 'unmapped DTLS DATA'
            c['other_udp'] += size
            return
        if size >= 20 and body[4:8] == COOKIE.to_bytes(4, 'big') and body[:2] in (b'\0\1', b'\1\1'):
            assert int.from_bytes(body[2:4], 'big') == size - 20 and size % 4 == 0, 'bad ICE length'
            attrs = {}
            pos = 20
            while pos < size:
                kind, length = struct.unpack_from('!HH', body, pos)
                pos += 4
                assert pos + length <= size and kind not in attrs, 'bad ICE attribute'
                attrs[kind] = body[pos:pos+length]
                pos += (length + 3) & ~3
            assert len(attrs.get(8, b'')) == 20, 'missing ICE MESSAGE-INTEGRITY'
            transaction = body[8:20]
            if body[:2] == b'\0\1':
                c[prefix + names[src] + '_check'] += 1
                # ICE-CONTROLLING + USE-CANDIDATE identifies the nomination.
                if attrs.get(0x25) == b'' and len(attrs.get(0x802a, b'')) == 8 and attrs.get(6):
                    self.nominations.add((flow, transaction))
                    assert len(self.nominations) <= 128, 'nomination limit'
            elif (flow[::-1], transaction) in self.nominations:
                mapped = struct.pack('!HHI', 1, b ^ (COOKIE >> 16), int.from_bytes(socket.inet_aton(dst), 'big') ^ COOKIE)
                assert attrs.get(0x20) == mapped, 'wrong ICE response mapping'
                pair = flow if names[src] == 'controller' else flow[::-1]
                assert selected in (None, pair), 'ambiguous nominated tuple'
                if local:
                    self.lan_pair = pair
                else:
                    self.pair = pair
                c[prefix + 'nominated'] += 1
            return
        if not selected or flow not in (selected, selected[::-1]):
            assert not body.startswith(b'\x17\xfe\xfd'), 'unnominated DTLS DATA'
            c['other_udp'] += size
            return
        # DTLS 1.2 can coalesce records. Count only complete encrypted
        # application_data fragments, never headers, alerts, handshakes or ICE.
        pos = 0
        while pos < size:
            assert pos + 13 <= size, 'truncated DTLS header'
            kind, version, epoch, length = struct.unpack_from('!BHH6xH', body, pos)
            pos += 13
            assert version == 0xfefd and kind in (20, 21, 22, 23), 'unexpected DTLS record'
            assert 0 < length <= size - pos, 'bad DTLS length'
            if kind == 22 and epoch == 0:
                c[prefix + names[src] + '_handshake'] += 1
            if kind == 23:
                assert epoch == 1 and length > 16, 'invalid DTLS DATA'
                assert c[prefix + 'host_handshake'] and c[prefix + 'controller_handshake'], 'missing DTLS handshake'
                c[prefix + names[src] + '_udp'] += length
            pos += length

    def _early_segment(self, leg, port, seq, body):
        # AF_PACKET includes TCP retransmits. Only coalesce identical bytes at
        # the same sequence offset, never equal-length or repeated frames.
        data = self.early[leg]
        peer = leg.split('_')[0]
        assert self.early_tcp.setdefault(peer, port) == port, f'{leg}: multiple early sockets'
        first = self.early_tcp.setdefault(leg, seq)
        pos = (seq - first) & 0xffffffff
        assert pos <= len(data), f'{leg}: early TCP gap'
        overlap = min(len(data) - pos, len(body))
        assert data[pos:pos+overlap] == body[:overlap], f'{leg}: conflicting retransmit'
        data.extend(body[overlap:])

    def _check_early(self):
        import re
        frames = {}
        for leg, data in self.early.items():
            pos = 0
            packets = frames[leg] = []
            try:
                while pos < len(data):
                    width = (data[pos] & 3) + 1
                    length = int.from_bytes(data[pos:pos+width], 'little') >> 2
                    pos += width
                    assert 0 < length <= 256 and width == 1 + (length > 63), 'bad early relay frame'
                    assert pos + length <= len(data), 'truncated early relay frame'
                    packets.append(bytes(data[pos:pos+length]))
                    pos += length
            finally:
                print('early relay:', leg, 'frames', len(packets), 'body lengths', list(map(len, packets)),
                      'TCP duplicate bytes', self.counts[leg] - len(data), file=sys.stderr, flush=True)

        h, c = frames['host_up'], frames['controller_up']
        hd, cd = frames['host_down'], frames['controller_down']
        # Exact RequestRelay envelopes for this fixture: only controller adds
        # the nine-digit target ID. Both requests bind the same UUID and pin.
        request = rb'\x12\x24[0-9a-f-]{36}\x32\x2c[A-Za-z0-9+/]{43}='
        if h:
            assert re.fullmatch(rb'\x92\x01\x54' + request, h[0]), 'bad host RequestRelay'
        if c:
            assert re.fullmatch(rb'\x92\x01\x5f\x0a\x09[0-9]{9}' + request, c[0]), 'bad controller RequestRelay'
        if h and c:
            assert h[0][3:] == c[0][14:], 'unmatched relay requests'
        # hbbr consumes RequestRelay then forwards raw bytes. A losing leg
        # can close early; received frames must be an exact sender prefix.
        assert (not hd or h) and hd == c[1:1+len(hd)], 'unmatched host receive prefix'
        assert (not cd or c) and cd == h[1:1+len(cd)], 'unmatched controller receive prefix'
        if len(h) > 1:
            # SignedId -> 64-byte signature + IdPk(id, 32-byte key, KX v1).
            assert re.fullmatch(rb'\x1a\x71\x0a\x6f.{64}\x0a\x09[0-9]{9}\x12\x20.{32}\x20\x01', h[1], re.S), 'bad SignedId'
            assert not c or h[1][70:79] == c[0][5:14], 'wrong SignedId target'
        assert len(c) <= 2, 'early controller payload'
        if len(c) == 2:
            assert cd and re.fullmatch(rb'\x22\x56\x0a\x20.{32}\x12\x30.{48}\x18\x01', c[1], re.S), 'bad PublicKey'
        if len(h) > 2:
            # No controller byte after PublicKey: a LoginRequest was impossible.
            # Only then bound the opaque host prefix by this fixture's pre-auth
            # sends (connection.rs): Hash, four denied permissions, TestDelay.
            assert hd, 'host ciphertext before key exchange'
            preauth = (60, 21, 23, 23, 23, 18)
            assert tuple(map(len, h[2:])) == preauth[:len(h)-2], 'early host payload'

    def _drain(self):
        deadline = time.monotonic() + 2
        while ready := select.select([self.capture, self.stun, self.policy], [], [], 0)[0]:
            assert time.monotonic() < deadline, 'capture backlog'
            for s in ready:
                if s is self.capture:
                    self._packet()
                elif s is self.policy:
                    self._issue()
                else:
                    self._binding()

    def _observe(self):
        try:
            while not self.done.is_set():
                if select.select([self.capture, self.stun, self.policy], [], [], .03)[0]:
                    with self.lock:
                        self._drain()
        except BaseException as exc:
            self.error = exc

    def _stop(self):
        self.done.set()
        self.worker.join(3)
        assert not self.worker.is_alive(), 'capture shutdown timeout'
        self._snapshot('end')

    def _snapshot(self, phase):
        if self.cut is not None:
            table = json.loads(self._run('outer', 'nft', '-j', 'list', 'table', 'inet', 'blackhole'))
            drops = {x['counter']['name']: x['counter']['packets'] for x in table['nftables'] if 'counter' in x}
            assert drops.keys() == PEERS.keys()
            for name, count in drops.items():
                self.counts[name + '_drops'] = count
        with self.lock:
            try:
                if self.error:
                    raise RuntimeError('network observer failed') from self.error
                self._drain()
                # Linux SOL_PACKET / PACKET_STATISTICS resets the socket drop counter on read.
                _, drops = struct.unpack('II', self.capture.getsockopt(263, 6, 8))
                assert not drops, f'capture lost {drops} packets'
            finally:
                print('net:', phase, dict(self.counts), file=sys.stderr, flush=True)
            if phase in ('direct', 'cut'):
                self._check_early()
            return self.counts.copy()

    def confirm_direct(self):
        assert self.cut is None
        c = self._snapshot('cut' if self.confirmed else 'direct')
        assert c['controller_hello'] and c['wake'] and c['host_hello'], 'missing dedicated signaling'
        assert c['nominated'] and self.pair and set(self.pair) <= self.mapped, 'missing mapped ICE nomination'
        assert 0 < c['host_udp'] < FRAME_BYTES and c['controller_udp'], 'missing WAN DATA or payload stayed on WAN'
        assert c['grants'] == 1 and c['policy_up'] == 32 and c['policy_down'] == 176, 'missing single grant'
        assert c['lan_nominated'] and self.lan_pair, 'missing private ICE nomination'
        assert c['lan_host_udp'] >= FRAME_BYTES and c['lan_controller_udp'], 'insufficient private DTLS DATA'
        assert c['other_udp'] < HANDSHAKE_LIMIT, 'ambiguous peer traffic'
        assert sum(c[n + d] for n in PEERS for d in ('_up', '_down')) < HANDSHAKE_LIMIT, 'early relay data'
        self.confirmed = True
        return c

    def cut_direct(self):
        assert self.confirmed and self.cut is None and self.lan_pair
        rules = []
        for (src, a), (dst, b) in (self.lan_pair, self.lan_pair[::-1]):
            rules.append(f'ip saddr {src} ip daddr {dst} udp sport {a} udp dport {b} counter name {PRIVATE[src]} drop')
        # Atomically block all peer forwarding, including fresh tuples on reconnect.
        self._run('outer', 'nft', '-f', '-', rules='''table inet blackhole {
 counter host {}
 counter controller {}
 chain cut {
  type filter hook forward priority -10; policy accept;
''' + '\n'.join(rules) + '\n ip protocol udp drop\n }\n}\n')
        self.cut = self.confirm_direct()

    def confirm_relay(self):
        assert self.cut is not None
        c = self._snapshot('relay') - self.cut
        print('net: after cut', dict(c), file=sys.stderr, flush=True)
        assert c['host_drops'] or c['controller_drops'], 'no selected LAN UDP dropped'
        assert not c['forwarded'], 'UDP bypass'
        assert not (c['grants'] or c['policy_up'] or c['policy_down']), 'policy repeated during recovery'
        assert c['host_up'] >= FRAME_BYTES and c['controller_down'] >= FRAME_BYTES, 'insufficient relay data'
        assert c['controller_up'] and c['host_down'], 'missing relay return traffic'
