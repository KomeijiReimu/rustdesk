"""QA controller for the real RustDesk direct server. No addresses from arguments."""
import asyncio
import hashlib
import json
from pathlib import Path
import secrets
import sys
import time


# The QA peer needs only varints and length-delimited fields of message.proto.
def varint(n):
    b = bytearray()
    while n >= 128:
        b.append((n & 127) | 128)
        n >>= 7
    return bytes(b) + bytes([n])


def field(i, v):
    if isinstance(v, int):
        return varint(i << 3) + varint(v)
    if isinstance(v, str):
        v = v.encode()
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
        raise ValueError('bad protobuf integer')

    while pos < len(buf):
        k = number()
        i, wt = k >> 3, k & 7
        if wt == 0:
            yield i, number()
        else:
            size = number() if wt == 2 else {1: 8, 5: 4}[wt]
            if pos + size > len(buf):
                raise ValueError('bad field length')
            yield i, buf[pos:pos + size]
            pos += size


async def recv(r):
    first = await r.readexactly(1)
    header = first + await r.readexactly(first[0] & 3)
    n = int.from_bytes(header, 'little') >> 2
    if n > 32 * 1024 * 1024:
        raise ValueError('unexpected local QA frame size')
    return dict(fields(await r.readexactly(n)))


async def send(w, kind, body):
    data = field(kind, body)
    size = len(data)
    hl = next(i for i in (1, 2, 3, 4) if size < (1 << (8*i-2)))
    w.write(((size << 2) | (hl-1)).to_bytes(hl, 'little') + data)
    await w.drain()


def sign(password, salt, challenge):
    return hashlib.sha256(hashlib.sha256(password.encode() + salt).digest() + challenge).digest()
