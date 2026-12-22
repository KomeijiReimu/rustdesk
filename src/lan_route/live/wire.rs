//! One ordered byte stream in each direction. Physical lanes are independent,
//! reliable, ordered, and already authenticated. Never splice a partial write
//! into the other lane or resume a lane with an ambiguous cipher counter.
use super::*;
use hbb_common::bytes::{Buf, BufMut, BytesMut};
use std::collections::VecDeque;

pub(super) const CHUNK: usize = 48 * 1024;
const HEADER: usize = 16 + 1 + 8 + 8;
pub(super) const LIMIT: usize = HEADER + CHUNK + 16;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHUNKS: usize = 256;

pub(super) const DATA: u8 = 1;
pub(super) const ACK: u8 = 2;
pub(super) const PING: u8 = 3;
pub(super) const PONG: u8 = 4;
pub(super) const SELECT: u8 = 5;
pub(super) const ACCEPT: u8 = 6;
pub(super) const RESCUE: u8 = 7;
pub(super) const SIGNAL: u8 = 8;
pub(super) const PIN: u8 = 9;
pub(super) const COMMIT: u8 = 10;
pub(super) const STOP: u8 = 11;
pub(super) const CONFIRMED: u8 = 12;
pub(super) const FINALIZE: u8 = 13;

pub(super) struct Frame {
    pub kind: u8,
    pub seq: u64,
    pub ack: u64,
    pub data: Bytes,
}

impl Frame {
    pub fn encode(&self, id: &[u8; 16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + self.data.len());
        out.extend_from_slice(id);
        out.put_u8(self.kind);
        out.put_u64(self.seq);
        out.put_u64(self.ack);
        out.extend_from_slice(&self.data);
        out
    }

    pub fn decode(mut buf: BytesMut, id: &[u8; 16]) -> ResultType<Self> {
        ensure!(buf.len() >= HEADER && &buf[..16] == id, "Wrong live route");
        buf.advance(16);
        let kind = buf.get_u8();
        let seq = buf.get_u64();
        let ack = buf.get_u64();
        let valid = match kind {
            DATA | SIGNAL => seq != 0 && (1..=CHUNK).contains(&buf.len()),
            ACK => seq == 0 && buf.is_empty(),
            RESCUE => buf.is_empty(),
            SELECT | ACCEPT | PIN | COMMIT | CONFIRMED | FINALIZE => seq != 0 && buf.is_empty(),
            STOP => seq == 0 && buf.len() <= 1024 && std::str::from_utf8(&buf).is_ok(),
            PING | PONG => seq == 0 && (1..=16384).contains(&buf.len()),
            _ => false,
        };
        ensure!(valid, "Invalid live route frame");
        Ok(Self { kind, seq, ack, data: buf.freeze() })
    }
}

// The first unacknowledged byte always begins a complete chunk. No hole is
// ever punched to make room, even for a mouse move, key-up or file record.
#[derive(Default)]
pub(super) struct Window {
    pending: VecDeque<Bytes>,
    bytes: usize,
    pub acked: u64,
    pub sent: u64,
}

impl Window {
    pub fn writable(&self) -> bool {
        self.bytes + CHUNK <= MAX_BYTES && self.pending.len() < MAX_CHUNKS
    }

    pub fn push(&mut self, bytes: Bytes) {
        debug_assert!(self.writable() && bytes.len() <= CHUNK);
        self.bytes += bytes.len();
        self.pending.push_back(bytes);
    }

    pub fn get(&self, seq: u64) -> Option<Bytes> {
        self.pending.get(seq.checked_sub(self.acked + 1)? as usize).cloned()
    }

    pub fn ack(&mut self, through: u64) -> ResultType<()> {
        ensure!(through <= self.sent, "Live route acknowledgement beyond send window");
        // Older frames in flight on the other lane may carry smaller ACKs.
        while self.acked < through {
            self.bytes -= self.pending.pop_front().unwrap().len();
            self.acked += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_is_bounded_by_count_and_bytes_and_rejects_future_acks() {
        for size in [1, CHUNK] {
            let mut window = Window::default();
            while window.writable() {
                window.push(vec![0; size].into());
            }
            assert_eq!(window.pending.len(), MAX_CHUNKS.min(MAX_BYTES / size));
            assert!(window.ack(1).is_err());
            window.sent = 2;
            window.ack(2).unwrap();
            window.ack(1).unwrap();
            assert!(window.writable());
            assert!(window.get(2).is_none());
            assert_eq!(window.get(3).unwrap().len(), size);
        }
    }

    #[test]
    fn reject_cross_session_and_malformed_controls() {
        let mut frame = Frame { kind: ACK, seq: 0, ack: 1, data: Bytes::new() };
        let id = [1; 16];
        let packet = frame.encode(&id);
        assert!(Frame::decode(packet[..].into(), &[9; 16]).is_err());
        assert!(Frame::decode(packet[..HEADER-1].into(), &id).is_err());
        for kind in [SELECT, ACCEPT, PIN, COMMIT, CONFIRMED, FINALIZE] {
            frame.kind = kind;
            assert!(Frame::decode(frame.encode(&id)[..].into(), &id).is_err());
            frame.seq = 1;
            assert_eq!(Frame::decode(frame.encode(&id)[..].into(), &id).unwrap().kind, kind);
            frame.data = vec![1].into();
            assert!(Frame::decode(frame.encode(&id)[..].into(), &id).is_err());
            frame.data = Bytes::new();
            frame.seq = 0;
        }
        frame.kind = PING;
        frame.data = vec![1; 16385].into();
        assert!(Frame::decode(frame.encode(&id)[..].into(), &id).is_err());
    }
}
