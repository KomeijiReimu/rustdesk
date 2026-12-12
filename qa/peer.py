"""One authorized RustDesk loopback session. No target or credential arguments."""
import asyncio
import hashlib
import json
from pathlib import Path
import secrets
import sys


MODE = b'privacy_mode_impl_exclude_from_capture'
ACK_CATEGORY = {
    b'': 'success',
    b'Privacy screen image not allowed': 'not-allowed',
    b'Invalid privacy screen image request': 'invalid-request',
    b'Invalid privacy screen image offset': 'invalid-offset',
    b'Invalid privacy screen image reset': 'invalid-reset',
    b'Invalid privacy screen image chunk': 'invalid-chunk',
    b'Invalid privacy screen JPEG': 'invalid-jpeg',
    b'Privacy window unavailable': 'window-unavailable',
    b'Privacy screen image update failed': 'update-failed',
    b'Privacy screen image delivery failed': 'delivery-failed',
}


# Direct framing and protobuf subset from the native file-drop loopback helper.
def varint(n):
    b = bytearray()
    while n >= 128:
        b.append((n & 127) | 128)
        n >>= 7
    return bytes(b) + bytes([n])


def field(i, v):
    if isinstance(v, int):
        return varint(i << 3) + varint(v)
    return varint(i << 3 | 2) + varint(len(v)) + v


def fields(buf):
    pos = 0

    def number():
        nonlocal pos
        n = 0
        for shift in range(0, 70, 7):
            c = buf[pos]
            pos += 1
            n |= (c & 127) << shift
            if c < 128:
                return n
        raise ValueError

    while pos < len(buf):
        k = number()
        i, wt = k >> 3, k & 7
        if wt == 0:
            yield i, number()
        else:
            size = number() if wt == 2 else {1: 8, 5: 4}[wt]
            if pos + size > len(buf):
                raise ValueError
            yield i, buf[pos:pos + size]
            pos += size


async def send(w, kind, body):
    data = field(kind, body)
    size = len(data)
    hl = next(i for i in (1, 2, 3, 4) if size < (1 << (8*i-2)))
    w.write(((size << 2) | (hl-1)).to_bytes(hl, 'little') + data)
    await w.drain()


async def receive(r, w, expected, stage, expected_state=None):
    while True:
        first = await r.readexactly(1)
        header = first + await r.readexactly(first[0] & 3)
        n = int.from_bytes(header, 'little') >> 2
        if n > 32 * 1024 * 1024:
            raise ValueError
        msg = dict(fields(await r.readexactly(n)))
        if 5 in msg:
            await send(w, 5, msg[5])  # TestDelay
        if 19 in msg:
            misc = dict(fields(msg[19]))
            if 9 in misc:
                raise CheckFailed('host ended session')
            if 13 not in misc:
                continue
            body = dict(fields(misc[13]))
            if 1 not in body:
                continue
        elif expected in msg:
            return dict(fields(msg[expected]))
        elif 36 not in msg:
            continue
        else:
            raise CheckFailed('unexpected image response')
        if expected != 19 or body[1] != expected_state or body.get(4) != MODE:
            status = body[1] if isinstance(body[1], int) else -1
            raise CheckFailed(f'{stage}: unexpected privacy state status={status}')
        return body


class CheckFailed(Exception):
    pass


async def check(password):
    picture = Path(__file__).with_name('picture.bin').read_bytes()
    if not 65536 < len(picture) <= 131072:
        raise CheckFailed('expected two-chunk picture fixture')
    chunks = [picture[:65536], picture[65536:]]
    r, w = await asyncio.open_connection('127.0.0.1', 21118)

    async def toggle(on):
        await send(w, 19, field(33, field(1, MODE) + field(2, on) + (field(3, 1) if on else b'')))
        stage = 'privacy-on' if on else 'privacy-off'
        await asyncio.wait_for(receive(r, w, 19, stage, 4 if on else 8), 20)
        print('PASS: Mode 1 confirmed', 'on' if on else 'off')

    async def image(seq, chunks, error=b''):
        offset = 0
        for i, data in enumerate(chunks):
            body = field(1, seq) + field(2, offset) + field(3, data)
            await send(w, 36, body + field(4, i == len(chunks)-1) + field(5, not data))
            offset += len(data)
        stage = ('upload', 'invalid-jpeg', 'reset', 'off-state')[seq-1]
        ack = await asyncio.wait_for(receive(r, w, 36, stage), 10)
        if ack.get(1) != seq or ack.get(6) != 1 or ack.get(7, b'') != error:
            category = ACK_CATEGORY.get(ack.get(7, b''), 'unknown')
            raise CheckFailed(f'{stage}: image acknowledgment mismatch category={category}')

    try:
        challenge = await receive(r, w, 9, 'challenge')
        digest = hashlib.sha256(password + challenge[1]).digest()
        proof = hashlib.sha256(digest + challenge[2]).digest()
        options = field(7, 2) + field(8, 2) + field(10, field(1, 1) + field(5, 1))
        login = field(1, b'127.0.0.1') + field(2, proof) + field(4, b'local-qa')
        login += field(5, b'Local QA') + field(6, options) + field(10, secrets.randbits(62))
        await send(w, 7, login + field(11, b'1.5.5') + field(13, b'Windows'))
        response = await receive(r, w, 8, 'login')
        if 2 not in response:
            raise CheckFailed('login refused')
        peer = dict(fields(response[2]))
        caps = json.loads(peer[12])
        if (peer.get(3) != b'Windows' or dict(fields(peer[9])).get(1) != 1 or
                caps.get('privacy_screen_image') is not True or
                not any(key == MODE.decode() for key, _ in caps['supported_privacy_mode_impl'])):
            raise CheckFailed('missing Windows Mode 1 image capability')
        print('PASS: authenticated loopback, Windows Mode 1 and privacy_screen_image advertised')
        await toggle(True)
        try:
            await image(1, chunks)
            print('PASS: two-chunk JPEG acknowledged')
            await image(2, [b'\x01not a JPEG'], b'Invalid privacy screen JPEG')
            print('PASS: invalid JPEG rejected')
            await image(3, [b''])
            print('PASS: explicit reset acknowledged')
        finally:
            await toggle(False)
        await image(4, chunks, b'Privacy screen image not allowed')
        print('PASS: same valid JPEG denied while privacy off')
    finally:
        w.close()
        await w.wait_closed()


if __name__ == '__main__':
    try:
        password = sys.stdin.buffer.readline().strip()
        if len(password) != 32:
            raise CheckFailed('missing disposable credential')
        asyncio.run(asyncio.wait_for(check(password), 80))
    except CheckFailed as exc:
        sys.exit('FAIL: ' + str(exc))
    except Exception as exc:
        # No host details, protocol bytes, identifiers, or tracebacks in runner output.
        sys.exit('FAIL: loopback ' + type(exc).__name__)
