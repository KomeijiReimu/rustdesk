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
COOKIE = 0x2112a442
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
                               for suffix in ('_stun', '_udp', '_up', '_down')})
        self.mapped = set()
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
            self.stun = self.stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
            self.stun.bind((SERVER, 3478))
            self.stun.settimeout(1)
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
            remote = PEERS[other][1]
            gateway, uplink = lan[:-1] + '1', wan[:-1] + '1'
            for a, b, owner in [(name, 'outside', router), ('inside', 'eth0', name)]:
                run('outer', 'ip', 'link', 'add', a, 'type', 'veth', 'peer', 'name', b)
                run('outer', 'ip', 'link', 'set', b, 'netns', str(self.ns[owner].pid))
            run('outer', 'ip', 'link', 'set', 'inside', 'netns', str(self.ns[router].pid))
            for owner, iface, ip in [(name, 'eth0', lan), (router, 'inside', gateway),
                                     (router, 'outside', wan), ('outer', name, uplink)]:
                run(owner, 'ip', 'addr', 'add', ip + '/30', 'dev', iface)
                run(owner, 'ip', 'link', 'set', iface, 'up')
            for addr in (SERVER, remote):
                run(name, 'ip', 'route', 'add', addr + '/32', 'via', gateway)
                run(router, 'ip', 'route', 'add', addr + '/32', 'via', uplink)
            run('outer', 'ip', 'route', 'add', wan + '/32', 'dev', name, 'src', SERVER)
            run(router, 'nft', '-f', '-', rules=f'''table inet edge {{
 chain input {{ type filter hook input priority filter; policy drop; }}
 chain forward {{
  type filter hook forward priority filter; policy drop;
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} tcp dport {{ 21115, 21116, 21117 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} udp dport {{ 3478, 21116 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {remote} udp dport 1024-65535 accept
  iifname "outside" oifname "inside" ip daddr {lan} ct state established accept
 }}
 chain postrouting {{
  type nat hook postrouting priority srcnat; policy accept;
  oifname "outside" ip saddr {lan} snat ip to {wan}
 }}
}}
''')
            run(router, 'sh', '-ec', 'echo 1 > /proc/sys/net/ipv4/ip_forward')
            transit.append(f'iifname "{name}" oifname "{other}" ip saddr {wan} ip daddr {remote} ip protocol udp accept')
        run('outer', 'nft', '-f', '-', rules='''table inet transit {
 chain forward {
  type filter hook forward priority filter; policy drop;
''' + '\n'.join(transit) + '\n }\n}\n')
        Path('/proc/sys/net/ipv4/ip_forward').write_text('1\n')
        for name in names:
            for family in ('-4', '-6'):
                assert not run(name, 'ip', family, 'route', 'show', 'table', 'all', 'default')
        print('net: five isolated namespaces; no default routes; public UDP transit only', file=sys.stderr)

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
                c[PUBLIC[peer] + ('_down' if outgoing else '_up')] += size
            else:
                c['service_packets'] += 1
            return
        assert udp and {src, dst} == PUBLIC.keys() and PUBLIC[dst] == addr[0]
        c['forwarded'] += 1
        flow = ((src, a), (dst, b))
        if not size:
            c['empty'] += 1
        elif size == 12 and pkt[start:start + 4] == b'RDP?' and PUBLIC[src] == 'controller':
            self.punches.add((flow, pkt[start + 4:end]))
            assert len(self.punches) <= 128, 'punch limit'
            c['punch'] += 1
        elif (size == 12 and pkt[start:start + 4] == b'RDP!' and
              (flow[::-1], pkt[start + 4:end]) in self.punches and set(flow) <= self.mapped):
            assert self.pair in (None, flow[::-1]), 'ambiguous STUN-mapped ACK'
            self.pair = flow[::-1]
            c['ack'] += 1
        elif size > 12 and self.pair and flow in (self.pair, self.pair[::-1]):
            c[PUBLIC[src] + '_udp'] += size
        else:
            c['other_udp'] += size

    def _drain(self):
        deadline = time.monotonic() + 2
        while ready := select.select([self.capture, self.stun], [], [], 0)[0]:
            assert time.monotonic() < deadline, 'capture backlog'
            for s in ready:
                if s is self.capture:
                    self._packet()
                else:
                    self._binding()

    def _observe(self):
        try:
            while not self.done.is_set():
                if select.select([self.capture, self.stun], [], [], .03)[0]:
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
            return self.counts.copy()

    def confirm_direct(self):
        assert self.cut is None
        c = self._snapshot('cut' if self.confirmed else 'direct')
        assert c['ack'], 'missing STUN-mapped punch/ACK'
        assert c['host_udp'] >= FRAME_BYTES and c['controller_udp'], 'insufficient post-ACK data'
        assert c['other_udp'] < HANDSHAKE_LIMIT, 'ambiguous peer traffic'
        assert sum(c[n + d] for n in PEERS for d in ('_up', '_down')) < HANDSHAKE_LIMIT, 'early relay data'
        self.confirmed = True
        return c

    def cut_direct(self):
        assert self.confirmed and self.cut is None and self.pair
        rules = []
        for (src, a), (dst, b) in (self.pair, self.pair[::-1]):
            rules.append(f'ip saddr {src} ip daddr {dst} udp sport {a} udp dport {b} counter name {PUBLIC[src]} drop')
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
        assert c['host_drops'] or c['controller_drops'], 'no selected peer UDP dropped'
        assert not c['forwarded'], 'UDP bypass'
        assert c['host_up'] >= FRAME_BYTES and c['controller_down'] >= FRAME_BYTES, 'insufficient relay data'
        assert c['controller_up'] and c['host_down'], 'missing relay return traffic'
