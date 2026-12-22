use super::super::{service::SERVICE_OPTION_VALUE_TRUE, video_service, Server};
use base::{
    config::keys::OPTION_ALLOW_WEBRTC_CC,
    message_proto::{video_frame, Message, Misc, VideoFrame},
};
use hbb_common::{
    config::Config,
    tokio::time::{sleep_until, Instant},
    ResultType, Stream,
};
use std::{
    collections::HashSet,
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
const RESET_DELAY: Duration = Duration::from_secs(3);
const RESET_COOLDOWN: Duration = Duration::from_secs(6);
const MAX_RESET_SENDS: u8 = 3;
const MAX_UNPRODUCTIVE_RESETS: u8 = 3;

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

    // Overflow freezes the counter at MAX_QUEUED + 1 with MAX_QUEUED
    // reservations outstanding. Only a new keyframe boundary makes it safe
    // to drain these reservations after a dropped reference frame.
    fn after_reset(&self) {
        let _ = self.0.compare_exchange(
            MAX_QUEUED + 1,
            MAX_QUEUED,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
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
    Recovering { sent: Instant, attempts: u8 },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Wait,
    Reset(u64),
    Timeout,
}

pub(super) struct Window {
    state: State,
    next_probe: Option<Instant>,
    probed: bool,
    epoch: u64,
    unproductive_resets: u8,
    resumed_at: Option<Instant>,
    keyed: HashSet<usize>,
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
            epoch: 0,
            unproductive_resets: 0,
            resumed_at: None,
            keyed: HashSet::new(),
        }
    }

    pub(super) fn writable(&self) -> bool {
        matches!(self.state, State::Idle | State::One)
    }

    pub(super) fn stalled(&self, timeout: Duration) -> bool {
        matches!(self.state, State::Full(_, since) if since.elapsed() >= timeout)
    }

    pub(super) fn tick(&mut self, negotiated: bool, control_age: Duration) -> Action {
        if !negotiated {
            return if self.stalled(Duration::from_millis(super::SEND_TIMEOUT_VIDEO)) {
                Action::Timeout
            } else {
                Action::Wait
            };
        }
        // No recent inbound packets: leave a transport outage to the
        // independent connection watchdog, including during a reset.
        if control_age >= RESET_DELAY {
            return Action::Wait;
        }
        let attempts = match self.state {
            State::Full(_, since) if since.elapsed() >= RESET_DELAY => {
                if self.resumed_at.is_some_and(|t| t.elapsed() < RESET_COOLDOWN) {
                    return Action::Wait;
                }
                if self.unproductive_resets >= MAX_UNPRODUCTIVE_RESETS {
                    return Action::Timeout;
                }
                let Some(next) = self.epoch.checked_add(1) else {
                    return Action::Timeout;
                };
                self.epoch = next;
                self.unproductive_resets += 1;
                1
            }
            State::Recovering { sent, attempts } if sent.elapsed() >= RESET_DELAY => {
                if attempts >= MAX_RESET_SENDS {
                    return Action::Timeout;
                }
                attempts + 1
            }
            _ => return Action::Wait,
        };
        self.state = State::Recovering {
            sent: Instant::now(),
            attempts,
        };
        Action::Reset(self.epoch)
    }

    fn resume(&mut self, epoch: u64) -> bool {
        if epoch != self.epoch || !matches!(self.state, State::Recovering { .. }) {
            return false;
        }
        self.state = State::Idle;
        self.resumed_at = Some(Instant::now());
        self.keyed.clear();
        true
    }

    // SwitchDisplay stays ordered on the same FIFO. Discard all pre-resume
    // video, then wait independently for each display's new prediction chain.
    pub(super) fn accept(&mut self, queued: Instant, frame: &VideoFrame) -> bool {
        use video_frame::Union::*;
        let Some(cutoff) = self.resumed_at else {
            return true;
        };
        if queued <= cutoff {
            return false;
        }
        let display = frame.display as usize;
        if self.keyed.contains(&display) {
            return true;
        }
        let key = match &frame.union {
            Some(Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f)) => {
                f.frames.first().is_some_and(|e| e.key)
            }
            _ => false,
        };
        key && self.keyed.insert(display)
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
            State::Full(..) | State::Recovering { .. } => None,
        }
    }

    pub(super) fn received(&mut self) -> Option<usize> {
        // Receipts preceding VideoResumed on the ordered stream are old.
        match self.state {
            State::Full(display, _) => {
                self.state = State::One;
                self.unproductive_resets = 0;
                Some(display)
            }
            State::One => {
                self.state = State::Idle;
                self.unproductive_resets = 0;
                None
            }
            _ => None,
        }
    }
}

impl super::Connection<'_> {
    pub(super) fn resume_video(&mut self, epoch: u64) {
        if !self.lan_video.as_mut().is_some_and(|w| w.resume(epoch)) {
            return;
        }
        if let Some(queue) = &self.inner.lan_backlog {
            queue.after_reset();
        }
        // Restart the encoders for this connection's subscriptions only.
        video_service::refresh();
        if let Some(server) = self.server.upgrade() {
            for (name, service) in &server.read().unwrap().services {
                if Server::is_video_service_name(name) && service.is_subed(self.inner.id) {
                    service.set_option(video_service::OPTION_REFRESH, SERVICE_OPTION_VALUE_TRUE);
                }
            }
        }
        video_service::notify_video_frame_fetched_by_conn_id(self.inner.id, None);
    }
}

pub(super) async fn probe(window: &mut Option<Window>) {
    if let Some(Window {
        state: State::Full(_, since),
        next_probe: Some(next),
        probed,
        ..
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
    use super::{
        probe, Action, Backlog, Duration, Instant, VideoFrame, Window, MAX_QUEUED,
        MAX_RESET_SENDS, MAX_UNPRODUCTIVE_RESETS, RESET_COOLDOWN, RESET_DELAY,
    };
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames};
    use hbb_common::tokio::{
        self,
        time::{advance, timeout},
    };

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
        queue.after_reset();
        for _ in 0..MAX_QUEUED {
            assert!(queue.take());
        }
        assert!(!queue.take());
        assert!(queue.reserve());
    }

    fn full() -> Window {
        let mut window = Window::new(false);
        window.sent(0);
        window.sent(1);
        window
    }

    #[tokio::test(start_paused = true)]
    async fn only_matching_resume_reopens_the_window_and_each_display_needs_a_new_key() {
        let mut w = full();
        let queued = Instant::now();
        assert_eq!(w.tick(true, Duration::ZERO), Action::Wait);
        advance(RESET_DELAY).await;
        assert_eq!(w.tick(true, Duration::ZERO), Action::Reset(1));
        assert_eq!(w.received(), None);
        assert!(!w.resume(0));
        assert!(!w.resume(2));
        assert!(!w.writable());
        advance(RESET_DELAY).await;
        assert_eq!(w.tick(true, Duration::ZERO), Action::Reset(1));
        assert!(w.resume(1));
        assert!(w.writable());
        assert!(!w.resume(1));

        let mut key = VideoFrame::new();
        key.set_vp9s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                key: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut delta = VideoFrame::new();
        delta.set_vp9s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame::new()],
            ..Default::default()
        });
        advance(Duration::from_millis(1)).await;
        let fresh = Instant::now();
        assert!(!w.accept(queued, &key));
        assert!(!w.accept(fresh, &delta));
        assert!(w.accept(fresh, &key));
        assert!(w.accept(fresh, &delta));
        delta.display = 1;
        assert!(!w.accept(fresh, &delta));
        key.display = 1;
        assert!(w.accept(fresh, &key));
        assert!(w.accept(fresh, &delta));
    }

    #[tokio::test(start_paused = true)]
    async fn silence_defers_to_watchdog_but_live_control_cannot_extend_retries_forever() {
        let mut w = full();
        let mut legacy = full();
        advance(Duration::from_secs(15)).await;
        assert_eq!(legacy.tick(false, Duration::ZERO), Action::Timeout);
        for _ in 0..MAX_RESET_SENDS {
            assert_eq!(w.tick(true, RESET_DELAY), Action::Wait);
            assert_eq!(w.tick(true, Duration::ZERO), Action::Reset(1));
            advance(RESET_DELAY).await;
        }
        assert_eq!(w.tick(true, RESET_DELAY), Action::Wait);
        assert_eq!(w.tick(true, Duration::ZERO), Action::Timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn resuming_without_credits_has_a_cooldown_and_a_budget() {
        let mut w = full();
        advance(RESET_DELAY).await;
        for epoch in 1..=u64::from(MAX_UNPRODUCTIVE_RESETS) {
            assert_eq!(w.tick(true, Duration::ZERO), Action::Reset(epoch));
            assert!(!w.resume(epoch - 1));
            assert!(w.resume(epoch));
            w.sent(0);
            w.sent(1);
            advance(RESET_DELAY).await;
            assert_eq!(w.tick(true, Duration::ZERO), Action::Wait);
            advance(RESET_COOLDOWN - RESET_DELAY).await;
        }
        assert_eq!(w.tick(true, Duration::ZERO), Action::Timeout);
        assert_eq!(w.received(), Some(1));
        w.sent(0);
        advance(RESET_DELAY).await;
        assert_eq!(
            w.tick(true, Duration::ZERO),
            Action::Reset(u64::from(MAX_UNPRODUCTIVE_RESETS) + 1)
        );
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
