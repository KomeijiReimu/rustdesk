use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

// Capture can resume without a receipt after its shared 3 s timeout. Bound
// the combined display/switch FIFO even if a peer answers only TestDelay.
// Never evict a reference frame and continue with a broken prediction chain.
const MAX_QUEUED: usize = 16;

#[derive(Default)]
pub(super) struct Backlog(AtomicUsize);

impl Backlog {
    pub(super) fn reserve(&self) -> bool {
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n <= MAX_QUEUED).then_some(n + 1)
            })
            .is_ok_and(|n| n < MAX_QUEUED)
    }

    pub(super) fn take(&self) -> bool {
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (1..=MAX_QUEUED).contains(&n).then(|| n - 1)
            })
            .is_ok()
    }
}

// Decoders for different displays can finish out of order. VideoReceived
// returns one connection-wide credit, not an ACK for a specific display.
#[derive(Default)]
pub(super) enum Window {
    #[default]
    Idle,
    One,
    Full(usize, Instant),
}

impl Window {
    pub(super) fn writable(&self) -> bool {
        !matches!(self, Self::Full(..))
    }

    pub(super) fn stalled(&self, timeout: Duration) -> bool {
        matches!(self, Self::Full(_, since) if since.elapsed() >= timeout)
    }

    // Return the display whose capturer may produce its next frame. The
    // second producer waits for a decoder credit, not a local SCTP write.
    pub(super) fn sent(&mut self, display: usize) -> Option<usize> {
        match self {
            Self::Idle => {
                *self = Self::One;
                Some(display)
            }
            Self::One => {
                *self = Self::Full(display, Instant::now());
                None
            }
            Self::Full(..) => None,
        }
    }

    pub(super) fn received(&mut self) -> Option<usize> {
        match std::mem::take(self) {
            Self::Full(display, _) => {
                *self = Self::One;
                Some(display)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Backlog, Window, MAX_QUEUED};

    #[test]
    fn a_slow_connection_cannot_queue_or_resume_after_losing_a_reference_frame() {
        let queue = Backlog::default();
        for _ in 0..MAX_QUEUED {
            assert!(queue.reserve());
        }
        assert!(queue.take());
        assert!(queue.reserve());
        assert!(!queue.reserve());
        assert!(!queue.take());
        assert!(!queue.reserve());
    }

    #[test]
    fn only_two_frames_until_the_peer_reads_one() {
        let mut window = Window::default();
        assert_eq!(window.received(), None);
        assert_eq!(window.sent(0), Some(0));
        assert_eq!(window.sent(2), None);
        assert!(!window.writable());
        assert!(window.stalled(std::time::Duration::ZERO));
        assert_eq!(window.received(), Some(2));
        assert!(window.writable());
        assert!(!window.stalled(std::time::Duration::ZERO));
        assert_eq!(window.sent(0), None);
        assert_eq!(window.received(), Some(0));
        assert_eq!(window.received(), None);
        assert_eq!(window.sent(1), Some(1));
    }
}
