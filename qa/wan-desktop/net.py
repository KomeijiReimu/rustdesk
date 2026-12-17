"""Single desktop run in a disposable, already isolated Linux network namespace."""

from collections import Counter
from contextlib import ExitStack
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
FRAME_BYTES = 16 * 1024


class Lab:
    def __init__(self):
        self.stack = ExitStack()
        self.ns = {}
        self.done = threading.Event()
        self.lock = threading.Lock()
        self.error = None
        self.counts = Counter({name + suffix: 0 for name in PEERS for suffix in ('_up', '_down')})
        self._latest = {}
        self._reused = set()
        self._flows = []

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
        # A retry after the last pattern still fails. Teardown itself may send FIN/RST.
        if exc[0] is None:
            assert all(f['seq'] == 1 for f in self._flows), 'relay connection changed'

    def relay_flows(self):
        """First-seen order, per-side sequence, payload byte totals and TCP flag counts (including SYN+ACK)."""
        with self.lock:
            return [f.copy() for f in self._flows]

    def relay_seq(self, side, remote_port) -> int:
        """Return the unique per-side sequence, or zero for unknown or reused endpoints."""
        with self.lock:
            key = (side, remote_port)
            flow = self._latest.get(key)
            return 0 if flow is None or key in self._reused else flow['seq']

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
            run(name, 'ip', 'route', 'add', SERVER + '/32', 'via', gateway)
            run(router, 'ip', 'route', 'add', SERVER + '/32', 'via', uplink)
            for node in (name, router):
                assert not run(node, 'ip', '-4', 'route', 'show', 'table', 'all', 'match', remote)
            run('outer', 'ip', 'route', 'add', wan + '/32', 'dev', name, 'src', SERVER)
            run(router, 'nft', '-f', '-', rules=f'''table inet edge {{
 chain input {{ type filter hook input priority filter; policy drop; }}
 chain forward {{
  type filter hook forward priority filter; policy drop;
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} tcp dport {{ 21115, 21116, 21117 }} accept
  iifname "inside" oifname "outside" ip saddr {lan} ip daddr {SERVER} udp dport 21116 accept
  iifname "outside" oifname "inside" ip daddr {lan} ct state established accept
 }}
 chain postrouting {{
  type nat hook postrouting priority srcnat; policy accept;
  oifname "outside" ip saddr {lan} snat ip to {wan}
 }}
}}
''')
            run(router, 'sh', '-ec', 'echo 1 > /proc/sys/net/ipv4/ip_forward')
        run('outer', 'nft', '-f', '-', rules='''table inet transit {
 chain forward {
  type filter hook forward priority filter; policy drop;
 }
}
''')
        for name in names:
            for family in ('-4', '-6'):
                assert not run(name, 'ip', family, 'route', 'show', 'table', 'all', 'default')
        print('net: five isolated namespaces; two NATs; no default or peer routes; transit denied', file=sys.stderr)

    def _packet(self):
        pkt, addr = self.capture.recvfrom(65536 + 14)
        if addr[0] not in PEERS or pkt[12:14] != b'\x08\x00' or pkt[23] not in (6, 17):
            return
        src, dst = socket.inet_ntoa(pkt[26:30]), socket.inet_ntoa(pkt[30:34])
        outgoing = addr[2] == socket.PACKET_OUTGOING
        assert (src if outgoing else dst) == SERVER, 'non-server traffic'
        assert PUBLIC.get(dst if outgoing else src) == addr[0], 'wrong NAT'
        end = 14 + int.from_bytes(pkt[16:18], 'big')
        ihl = 14 + (pkt[14] & 15) * 4
        assert ihl >= 34 and end <= len(pkt) and not int.from_bytes(pkt[20:22], 'big') & 0x3fff
        a, b = struct.unpack_from('!HH', pkt, ihl)
        udp = pkt[23] == 17
        header = 8 if udp else (pkt[ihl + 12] >> 4) * 4
        assert udp or header >= 20
        start = ihl + header
        size = end - start
        assert size >= 0
        port, remote = (a, b) if outgoing else (b, a)
        if not udp and port == 21117:
            name = addr[0]
            direction = 'down' if outgoing else 'up'
            flags = pkt[ihl + 13]
            key = (name, remote)
            flow = self._latest.get(key)
            if flow is None or (flags & 0x12 == 0x02 and (flow['fin'] or flow['rst'])):
                if flow is not None:
                    self._reused.add(key)
                seq = 1 + sum(f['side'] == name for f in self._flows)
                flow = dict(side=name, seq=seq, order=len(self._flows) + 1,
                            up=0, down=0, syn=0, fin=0, rst=0)
                self._flows.append(flow)
                self._latest[key] = flow
            flow[direction] += size
            flow['syn'] += bool(flags & 0x02)
            flow['fin'] += bool(flags & 0x01)
            flow['rst'] += bool(flags & 0x04)
            if flags & 0x05:  # FIN/RST
                self.counts['closed'] += 1
            self.counts[name + '_' + direction] += size
        else:
            assert port == 21116 or (not udp and port == 21115), 'unexpected service'
            self.counts['service_packets'] += 1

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
                if phase == 'end':
                    for flow in self._flows:
                        print('net: relay flow', flow, file=sys.stderr, flush=True)
            return self.counts.copy()

    def baseline(self):
        before = self._snapshot('before connect')
        assert not self.relay_flows(), 'early relay connection'
        return before

    def has_return_traffic(self, before):
        with self.lock:
            return all(self.counts[k] > before[k] for k in ('controller_up', 'host_down'))

    def confirm_relay(self, before):
        after = self._snapshot('relay')
        flows = self.relay_flows()
        assert len(flows) == len(PEERS) and all(f['seq'] == 1 for f in flows), 'relay connection changed'
        assert not after['closed'], 'relay disconnected'
        c = after - before
        print('net: pattern delta', dict(c), file=sys.stderr, flush=True)
        assert c['host_up'] >= FRAME_BYTES and c['controller_down'] >= FRAME_BYTES, 'insufficient relay data'
        assert c['controller_up'] and c['host_down'], 'missing relay return traffic'
        return after
