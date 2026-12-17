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


SERVER = '11.43.0.1'
PEERS = {'host': ('10.1.0.2', '11.41.0.2'), 'controller': ('10.2.0.2', '11.42.0.2')}
PUBLIC = {wan: name for name, (_, wan) in PEERS.items()}
IPV6 = {'host': '2600:7711:41::2', 'controller': '2600:7711:42::2'}
PROBE = '2001:4860:4860::8888'  # src/secure_signal/kcp.rs: discover(KCP6)
FRAME_BYTES = 16 * 1024
HANDSHAKE_LIMIT = 8 * 1024


class Lab:
    def __init__(self):
        self.stack = ExitStack()
        self.ns = {}
        self.done = threading.Event()
        self.lock = threading.Lock()
        self.error = None
        self.counts = Counter({name + suffix: 0 for name in PEERS
                               for suffix in ('_push', '_up', '_down')})
        self.conv = None
        self.seen = set()
        self.early_tcp = {}
        self.early = {n + d: bytearray() for n in PEERS for d in ('_up', '_down')}
        self.relay = {}
        self.punches = set()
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
            local, remote = IPV6[name], IPV6[other]
            gateway, uplink = lan[:-1] + '1', wan[:-1] + '1'
            for a, b, owner in [(name, 'outside', router), ('inside', 'eth0', name)]:
                run('outer', 'ip', 'link', 'add', a, 'type', 'veth', 'peer', 'name', b)
                run('outer', 'ip', 'link', 'set', b, 'netns', str(self.ns[owner].pid))
            run('outer', 'ip', 'link', 'set', 'inside', 'netns', str(self.ns[router].pid))
            for owner, iface, ip in [(name, 'eth0', lan), (router, 'inside', gateway),
                                     (router, 'outside', wan), ('outer', name, uplink)]:
                run(owner, 'ip', 'addr', 'add', ip + '/30', 'dev', iface)
                run(owner, 'ip', 'link', 'set', iface, 'up')
            run(name, 'ip', 'route', 'add', SERVER + '/32', 'via', gateway)
            run(router, 'ip', 'route', 'add', SERVER + '/32', 'via', uplink)
            run('outer', 'ip', 'route', 'add', wan + '/32', 'dev', name, 'src', SERVER)
            run(router, 'nft', '-f', '-', rules=f'''table inet edge {{
 chain input {{ type filter hook input priority filter; policy drop; }}
 chain forward {{
  type filter hook forward priority filter; policy drop;
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} tcp dport {{ 21115, 21116, 21117 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} udp dport 21116 accept
  iifname "outside" oifname "inside" ip saddr {SERVER} ip daddr {lan} ct state established accept
 }}
 chain postrouting {{
  type nat hook postrouting priority srcnat; policy accept;
  oifname "outside" ip saddr {lan} snat ip to {wan}
 }}
}}
''')
            run(router, 'sh', '-ec', 'echo 1 > /proc/sys/net/ipv4/ip_forward')
            gw6 = local[:-1] + '1'
            run('outer', 'ip', 'link', 'add', name + '6', 'type', 'veth', 'peer', 'name', 'data6')
            run('outer', 'ip', 'link', 'set', 'data6', 'netns', str(self.ns[name].pid))
            for owner, link, ip in [('outer', name + '6', gw6), (name, 'data6', local)]:
                run(owner, 'ip', '-6', 'addr', 'add', ip + '/126', 'dev', link, 'nodad')
                run(owner, 'ip', 'link', 'set', link, 'up')
            run(name, 'ip', '-6', 'route', 'add', remote + '/128', 'via', gw6, 'dev', 'data6', 'src', local)
            # UDP connect() selects a source but must not send even one byte to the lookup address.
            run(name, 'ip', '-6', 'route', 'add', 'local', PROBE + '/128', 'dev', 'lo', 'src', local, 'table', 'local')
            run(name, 'nft', '-f', '-', rules=f'''table inet guard {{
 counter forbidden {{}}
 chain output {{
  type filter hook output priority -10; policy drop;
  meta l4proto ipv6-icmp icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert }} accept
  ip6 daddr {PROBE} counter name forbidden drop
  meta l4proto {{ tcp, udp }} th dport {{ 53, 3478, 5349, 5353, 5355, 19302, 21118, 21121 }} counter name forbidden drop
  oifname "lo" ip daddr 127.0.0.1 tcp dport 1-65535 accept
  oifname "eth0" ip saddr {lan} ip daddr {SERVER} tcp dport {{ 21115, 21116, 21117 }} accept
  oifname "eth0" ip saddr {lan} ip daddr {SERVER} udp dport 21116 accept
  oifname "data6" ip6 saddr {local} ip6 daddr {remote} ip6 nexthdr udp udp sport 1024-65535 udp dport 1024-65535 accept
  meta l4proto {{ tcp, udp }} counter name forbidden drop
 }}
}}
''')
            transit.append(f'iifname "{name}6" oifname "{other}6" ip6 saddr {local} ip6 daddr {remote} ip6 nexthdr udp udp sport 1024-65535 udp dport 1024-65535 accept')
            lookup = run(name, 'ip', '-6', 'route', 'get', PROBE).split()
            peer = run(name, 'ip', '-6', 'route', 'get', remote).split()
            assert lookup[:2] == ['local', PROBE] and lookup[lookup.index('dev') + 1] == 'lo'
            assert peer[0] == remote and peer[peer.index('dev') + 1] == 'data6'
            assert all(r[r.index('src') + 1] == local for r in (lookup, peer))
        run('outer', 'nft', '-f', '-', rules='''table inet transit {
 counter forbidden {}
 chain output {
  type filter hook output priority filter; policy drop;
  meta l4proto ipv6-icmp accept
  oifname "lo" udp dport 21116 accept
  oifname "lo" udp sport 21116 accept
  ip saddr 11.43.0.1 tcp sport { 21115, 21116, 21117 } accept
  ip saddr 11.43.0.1 udp sport 21116 accept
  meta l4proto { tcp, udp } counter name forbidden drop
 }
 chain forward {
  type filter hook forward priority filter; policy drop;
''' + '\n'.join(transit) + '\n counter name forbidden drop\n }\n}\n')
        Path('/proc/sys/net/ipv4/ip_forward').write_text('0\n')
        Path('/proc/sys/net/ipv6/conf/all/forwarding').write_text('1\n')
        for name in names:
            for family in ('-4', '-6'):
                assert not run(name, 'ip', family, 'route', 'show', 'table', 'all', 'default')
        print('net: five isolated namespaces; no defaults; service-only IPv4; local-only IPv6 lookup matches data6 source on both peers', file=sys.stderr)

    def _packet(self):
        pkt, addr = self.capture.recvfrom(65536 + 14)
        outgoing = addr[2] == socket.PACKET_OUTGOING
        if addr[0] in ('host6', 'controller6') and pkt[12:14] == b'\x86\xdd':
            # Ingress includes dropped packets. Credit only egress toward the destination.
            if outgoing and pkt[20] == 17:
                receiver = addr[0][:-1]
                sender, = IPV6.keys() - {receiver}
                assert pkt[22:38] == socket.inet_pton(socket.AF_INET6, IPV6[sender])
                assert pkt[38:54] == socket.inet_pton(socket.AF_INET6, IPV6[receiver])
                a, b, length = struct.unpack_from('!HHH', pkt, 54)
                assert 8 <= length == int.from_bytes(pkt[18:20], 'big') <= len(pkt) - 54
                self._peer(sender, ((IPV6[sender], a), (IPV6[receiver], b)), pkt[62:54+length])
            return
        if addr[0] not in PEERS or pkt[12:14] != b'\x08\x00' or pkt[23] not in (6, 17):
            return
        src, dst = socket.inet_ntoa(pkt[26:30]), socket.inet_ntoa(pkt[30:34])
        assert (src if outgoing else dst) == SERVER, 'unexpected IPv4 peer traffic'
        assert PUBLIC[dst if outgoing else src] == addr[0]
        end = 14 + int.from_bytes(pkt[16:18], 'big')
        ihl = 14 + (pkt[14] & 15) * 4
        assert ihl >= 34 and end <= len(pkt) and not int.from_bytes(pkt[20:22], 'big') & 0x3fff
        a, b = struct.unpack_from('!HH', pkt, ihl)
        udp = pkt[23] == 17
        start = ihl + (8 if udp else (pkt[ihl + 12] >> 4) * 4)
        size = end - start
        assert size >= 0
        c = self.counts
        name = addr[0]
        port, client = (a, b) if outgoing else (b, a)
        assert port in ((21116,) if udp else (21115, 21116, 21117)), 'unexpected service'
        body = pkt[start:end]
        if port != 21117:
            c['service_packets'] += 1
            if port == 21116 and not outgoing and not udp and body == b'\x14\xf2\x01\x02\x08\x01':
                c[name + '_hello'] += 1
            if outgoing and udp and name == 'host' and size == 39 and body[:7] == b'\xf2\x01\x24\x08\x02\x2a\x20':
                c['wake'] += 1
            return
        leg = name + ('_down' if outgoing else '_up')
        c[leg] += size
        if self.cut is None:
            assert c[leg] < HANDSHAKE_LIMIT, 'early relay data'
            if size:
                seq = int.from_bytes(pkt[ihl+4:ihl+8], 'big')
                self._early_segment(leg, client, seq, body)
        elif not outgoing and pkt[ihl+13] & 0x12 == 0x02:
            self.relay[name, client] = (bytearray(), bytearray())
            assert len(self.relay) <= 32, 'relay connection limit'
        elif size and (name, client) in self.relay:
            # Keep only bounded, in-memory prefixes of TCP streams opened after the cut.
            prefix = self.relay[name, client][int(outgoing)]
            prefix.extend(body[:FRAME_BYTES + 512 - len(prefix)])

    def _peer(self, sender, flow, body):
        c = self.counts
        c['forwarded'] += 1
        assert self.cut is None, 'IPv6 bypass'
        assert self.pair is None or flow in (self.pair, self.pair[::-1]), 'unexpected IPv6 tuple'
        if len(body) == 12 and body[:4] in (b'RDP?', b'RDP!'):
            if sender == 'controller' and body[:4] == b'RDP?':
                self.punches.add((flow, body[4:]))
                assert len(self.punches) <= 128, 'punch limit'
                c['punch'] += 1
            elif sender == 'host' and body[:4] == b'RDP!':
                assert (flow[::-1], body[4:]) in self.punches, 'unmatched punch ACK'
                self.pair = flow[::-1]
                c['ack'] += 1
            return
        assert self.pair and len(body) >= 14, 'unexpected peer payload'
        # kcp-sys 938eda3: packed 14-byte envelope. Only DATA|ACK carries
        # ikcp segments. Never count probes, pings, ACKs or retransmitted PUSH.
        if len(body) == 14:
            c['control'] += 1
            return
        conv = int.from_bytes(body[:4], 'little')
        assert body[12:14] == b'\x0a\x00' and self.conv in (None, conv), 'unexpected KCP envelope'
        self.conv = conv
        pos = 14
        while pos < len(body):
            assert pos + 24 <= len(body), 'truncated KCP segment'
            inner, cmd, sn, length = struct.unpack_from('<IB7xI4xI', body, pos)
            pos += 24 + length
            assert inner == conv and cmd in (81, 82, 83, 84) and pos <= len(body), 'invalid KCP segment'
            if cmd == 81 and (sender, sn) not in self.seen:
                c[sender + '_push'] += length
                self.seen.add((sender, sn))
                assert len(self.seen) <= 65536, 'KCP segment limit'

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
        while select.select([self.capture], [], [], 0)[0]:
            assert time.monotonic() < deadline, 'capture backlog'
            self._packet()

    def _observe(self):
        try:
            while not self.done.is_set():
                if select.select([self.capture], [], [], .03)[0]:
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
        for name in ('outer', *PEERS):
            table = 'transit' if name == 'outer' else 'guard'
            data = json.loads(self._run(name, 'nft', '-j', 'list', 'counter', 'inet', table, 'forbidden'))
            counter, = [x['counter'] for x in data['nftables'] if 'counter' in x]
            self.counts[name + '_forbidden'] = counter['packets']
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
                assert not any(self.counts[n + '_forbidden'] for n in ('outer', *PEERS)), 'forbidden traffic'
            finally:
                print('net:', phase, dict(self.counts), file=sys.stderr, flush=True)
            if phase in ('direct', 'cut'):
                self._check_early()
            return self.counts.copy()

    def confirm_direct(self):
        assert self.cut is None
        c = self._snapshot('cut' if self.confirmed else 'direct')
        assert c['controller_hello'] and c['wake'] and c['host_hello'], 'missing dedicated signaling'
        assert c['ack'] and self.pair, 'missing IPv6 punch/ACK'
        assert c['host_push'] >= FRAME_BYTES and c['controller_push'] >= 192, 'insufficient bidirectional KCP PUSH'
        assert sum(c[n + d] for n in PEERS for d in ('_up', '_down')) < HANDSHAKE_LIMIT, 'early relay data'
        self.confirmed = True
        return c

    def cut_direct(self):
        assert self.confirmed and self.cut is None and self.pair
        rules = []
        for name, ((src, a), (dst, b)) in zip(('controller', 'host'), (self.pair, self.pair[::-1])):
            rules.append(f'ip6 saddr {src} ip6 daddr {dst} udp sport {a} udp dport {b} counter name {name} drop')
        # Atomically block all peer forwarding, including fresh tuples on reconnect.
        self._run('outer', 'nft', '-f', '-', rules='''table inet blackhole {
 counter host {}
 counter controller {}
 chain cut {
  type filter hook forward priority -10; policy drop;
''' + '\n'.join(rules) + '\n }\n}\n')
        self.cut = self.confirm_direct()

    def confirm_relay(self, fresh):
        assert self.cut is not None
        c = self._snapshot('relay') - self.cut
        print('net: after cut', dict(c), file=sys.stderr, flush=True)
        assert c['host_drops'] and c['controller_drops'], 'missing selected IPv6 drops'
        assert not c['forwarded'], 'IPv6 bypass'
        assert c['host_up'] >= FRAME_BYTES and c['controller_down'] >= FRAME_BYTES, 'insufficient relay data'
        assert c['controller_up'] >= 192 and c['host_down'] >= 192, 'missing relay return traffic'
        # Match each framed RequestRelay to a fresh hbbr pairing. The independent
        # raw TCP relay copies subsequent bytes unchanged in both directions.
        streams = {}
        with self.lock:
            for (name, _), (up, down) in self.relay.items():
                if not up:
                    continue
                width = (up[0] & 3) + 1
                end = width + (int.from_bytes(up[:width], 'little') >> 2)
                assert end <= min(len(up), 512) and up[width:width+2] == b'\x92\x01', 'bad relay request'
                for uuid in fresh:
                    if uuid in up[width:end]:
                        assert (uuid, name) not in streams, 'ambiguous relay connection'
                        streams[uuid, name] = (up[end:], down[:])
        for uuid in fresh:
            if not all((uuid, n) in streams for n in PEERS):
                continue
            hu, hd = streams[uuid, 'host']
            cu, cd = streams[uuid, 'controller']
            if (len(cd) >= FRAME_BYTES and hu[:FRAME_BYTES] == cd[:FRAME_BYTES]
                    and len(hd) >= 192 and cu[:192] == hd[:192]):
                print('net: fresh hbbr UUID matched both new streams; payload prefixes match both ways', file=sys.stderr)
                return
        raise AssertionError('unmatched relay payload or pairing')
