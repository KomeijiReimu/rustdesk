use base::{
    config::keys::OPTION_ALLOW_WEBRTC_CC,
    message_proto::{Message, Misc},
};
use hbb_common::{
    config::Config,
    tokio::time::{sleep_until, Instant},
    ResultType, Stream,
};
use std::{
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

// Capture can resume without a receipt after its shared 3 s timeout. Bound
// the combined display/switch FIFO even if a peer answers only TestDelay.
// Never evict a reference frame and continue with a broken prediction chain.
const MAX_QUEUED: usize = 16;
const PROBE_DELAY: Duration = Duration::from_millis(25);
const PROBE_INTERVAL: Duration = Duration::from_millis(500);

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
enum State {
    #[default]
    Idle,
    One,
    Full(usize, Instant),
}

pub(super) struct Window {
    state: State,
    next_probe: Option<Instant>,
    probed: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self::new(Config::get_bool_option(OPTION_ALLOW_WEBRTC_CC))
    }
}

impl Window {
    fn new(congestion_control: bool) -> Self {
        Self {
            state: State::Idle,
            next_probe: (!congestion_control).then(Instant::now),
            probed: false,
        }
    }

    pub(super) fn writable(&self) -> bool {
        !matches!(self.state, State::Full(..))
    }

    pub(super) fn stalled(&self, timeout: Duration) -> bool {
        matches!(self.state, State::Full(_, since) if since.elapsed() >= timeout)
    }

    // Return the display whose capturer may produce its next frame. The
    // second producer waits for a decoder credit, not a local SCTP write.
    pub(super) fn sent(&mut self, display: usize) -> Option<usize> {
        match self.state {
            State::Idle => {
                self.state = State::One;
                Some(display)
            }
            State::One => {
                self.state = State::Full(display, Instant::now());
                self.probed = false;
                None
            }
            State::Full(..) => None,
        }
    }

    pub(super) fn received(&mut self) -> Option<usize> {
        match std::mem::take(&mut self.state) {
            State::Full(display, _) => {
                self.state = State::One;
                Some(display)
            }
            _ => None,
        }
    }
}

pub(super) async fn probe(window: &mut Option<Window>) {
    if let Some(Window {
        state: State::Full(_, since),
        next_probe: Some(next),
        probed,
    }) = window
    {
        if !*probed {
            sleep_until((*since + PROBE_DELAY).max(*next)).await;
            *probed = true;
            *next = Instant::now() + PROBE_INTERVAL;
            return;
        }
    }
    pending().await
}

pub(super) async fn send_probe(stream: &mut Stream) -> ResultType<()> {
    // No-CC SCTP needs three later acknowledged chunks to fast-retransmit a
    // missing tail. Separate empty Misc messages count even if bundled in UDP.
    let mut message = Message::new();
    message.set_misc(Misc::new());
    for _ in 0..3 {
        stream.send(&message).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{probe, Backlog, Duration, Instant, Window, MAX_QUEUED};
    use hbb_common::tokio::{self, time::timeout};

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
        let mut window = Window::new(false);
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

    #[tokio::test(start_paused = true)]
    async fn probe_once_per_stall_and_throttle_across_credits() {
        let mut window = Some(Window::new(false));
        let w = window.as_mut().unwrap();
        w.sent(0);
        w.sent(2);
        let start = Instant::now();
        assert!(timeout(Duration::from_millis(20), probe(&mut window))
            .await
            .is_err());
        probe(&mut window).await;
        assert_eq!(start.elapsed(), Duration::from_millis(25));
        let first = Instant::now();
        let w = window.as_mut().unwrap();
        assert_eq!(w.received(), Some(2));
        w.sent(1);
        probe(&mut window).await;
        assert_eq!(first.elapsed(), Duration::from_millis(500));
        assert!(timeout(Duration::from_secs(1), probe(&mut window))
            .await
            .is_err());
        assert_eq!(window.as_mut().unwrap().received(), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn no_probe_without_a_full_no_cc_window() {
        let mut cc = Window::new(true);
        cc.sent(0);
        cc.sent(1);
        let mut credited = Window::new(false);
        credited.sent(0);
        credited.sent(1);
        credited.received();
        for mut window in [None, Some(Window::new(false)), Some(credited), Some(cc)] {
            assert!(timeout(Duration::from_secs(1), probe(&mut window))
                .await
                .is_err());
        }
    }
}
