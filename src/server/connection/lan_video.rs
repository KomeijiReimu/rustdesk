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
    collections::HashMap,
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
const KEY_RETRY_LIMIT: u8 = 3;
const SLOW_KEY_RETRY: Duration = Duration::from_secs(15);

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

enum Chain {
    Waiting { requested: Instant, retries: u8 },
    Ready,
}

#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Send,
    Drop,
    Refresh,
}

pub(super) struct Window {
    state: State,
    next_probe: Option<Instant>,
    probed: bool,
    epoch: u64,
    unproductive_resets: u8,
    resumed_at: Option<Instant>,
    chains: HashMap<usize, Chain>,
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
            chains: HashMap::new(),
        }
    }

    pub(super) fn writable(&self) -> bool {
        matches!(self.state, State::Idle | State::One)
    }

    pub(super) fn stalled(&self, timeout: Duration) -> bool {
        matches!(self.state, State::Full(_, since) if since.elapsed() >= timeout)
    }

    pub(super) fn tick(
        &mut self,
        negotiated: bool,
        control_age: Duration,
        transport_stalled: bool,
    ) -> Action {
        if !negotiated {
            return if self.stalled(Duration::from_millis(super::SEND_TIMEOUT_VIDEO)) {
                Action::Timeout
            } else {
                Action::Wait
            };
        }
        // Inbound controls can still arrive while outbound data awaits
        // replay. Give the restored path time to deliver the outstanding ACK.
        if transport_stalled {
            match &mut self.state {
                State::Full(_, since) | State::Recovering { sent: since, .. } => {
                    *since = Instant::now();
                }
                _ => {}
            }
            return Action::Wait;
        }
        if control_age >= RESET_DELAY {
            return Action::Wait;
        }
        let attempts = match self.state {
            State::Full(_, since) if since.elapsed() >= RESET_DELAY => {
                if self.resumed_at.is_some_and(|t| t.elapsed() < RESET_COOLDOWN) {
                    return Action::Wait;
                }
                if self.unproductive_resets >= MAX_UNPRODUCTIVE_RESETS {
                    hbb_common::throttled_log!(RESET_DELAY, warn,
                        "Video credit timeout: epoch={} full_ms={} resets={}",
                        self.epoch, since.elapsed().as_millis(), self.unproductive_resets);
                    return Action::Timeout;
                }
                let Some(next) = self.epoch.checked_add(1) else {
                    return Action::Timeout;
                };
                self.epoch = next;
                self.unproductive_resets += 1;
                hbb_common::throttled_log!(RESET_DELAY, info,
                    "Video reset started: epoch={next} full_ms={} control_age_ms={}",
                    since.elapsed().as_millis(), control_age.as_millis());
                1
            }
            State::Recovering { sent, attempts } if sent.elapsed() >= RESET_DELAY => {
                if attempts >= MAX_RESET_SENDS {
                    hbb_common::throttled_log!(RESET_DELAY, warn,
                        "Video resume timeout: epoch={} attempts={attempts} control_age_ms={}",
                        self.epoch, control_age.as_millis());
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
        let State::Recovering { attempts, .. } = self.state else {
            return false;
        };
        if epoch != self.epoch {
            return false;
        }
        hbb_common::throttled_log!(RESET_DELAY, info,
            "Video resume acknowledged: epoch={epoch} attempts={attempts}; awaiting keyframes");
        self.state = State::Idle;
        self.resumed_at = Some(Instant::now());
        self.chains.clear();
        true
    }

    // SwitchDisplay stays ordered on the same FIFO. Discard all pre-resume
    // video, then wait independently for each display's new prediction chain.
    fn filter(&mut self, queued: Instant, frame: &VideoFrame) -> Frame {
        use video_frame::Union::*;
        let Some(cutoff) = self.resumed_at else {
            return Frame::Send;
        };
        if queued <= cutoff {
            return Frame::Drop;
        }
        let display = frame.display as usize;
        let chain = self.chains.entry(display).or_insert(Chain::Waiting {
            requested: cutoff,
            retries: 0,
        });
        let Chain::Waiting { requested, retries } = chain else {
            return Frame::Send;
        };
        let first = match &frame.union {
            Some(Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f)) => f.frames.first(),
            _ => None,
        };
        let Some(first) = first else { return Frame::Drop };
        if first.key {
            hbb_common::throttled_log!(RESET_DELAY, info,
                "Video keyframe ready: epoch={} display={display} retries={retries} elapsed_ms={}",
                self.epoch, cutoff.elapsed().as_millis());
            *chain = Chain::Ready;
            return Frame::Send;
        }
        // Only fresh deltas drive retries. A quiet display never blocks or
        // disconnects another one, even when its encoder ignores refreshes.
        let interval = if *retries < KEY_RETRY_LIMIT {
            RESET_DELAY
        } else {
            SLOW_KEY_RETRY
        };
        if queued.saturating_duration_since(*requested) < interval {
            return Frame::Drop;
        }
        *requested = Instant::now();
        *retries = retries.saturating_add(1);
        if *retries == KEY_RETRY_LIMIT {
            hbb_common::throttled_log!(RESET_DELAY, warn,
                "Video keyframe still missing: epoch={} display={display} retries={retries}; slowing refreshes",
                self.epoch);
        }
        Frame::Refresh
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
    pub(super) fn accept_video(&mut self, queued: Instant, frame: &VideoFrame) -> bool {
        let Some(window) = self.lan_video.as_mut() else { return true };
        match window.filter(queued, frame) {
            Frame::Send => true,
            Frame::Drop => false,
            Frame::Refresh => {
                let display = frame.display as usize;
                let name = video_service::get_service_name(self.video_source(), display);
                if self.server.upgrade().is_some_and(|s| {
                    s.read().unwrap().services.get(&name)
                        .is_some_and(|v| v.ok() && v.is_subed(self.inner.id))
                }) {
                    self.refresh_video_display(Some(display));
                }
                false
            }
        }
    }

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
        probe, Action, Backlog, Duration, Frame, Instant, VideoFrame, Window, KEY_RETRY_LIMIT,
        MAX_QUEUED, MAX_RESET_SENDS, MAX_UNPRODUCTIVE_RESETS, RESET_COOLDOWN, RESET_DELAY,
        SLOW_KEY_RETRY,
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
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Wait);
        advance(RESET_DELAY).await;
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Reset(1));
        assert_eq!(w.received(), None);
        assert!(!w.resume(0));
        assert!(!w.resume(2));
        assert!(!w.writable());
        advance(RESET_DELAY).await;
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Reset(1));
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
        assert_eq!(w.filter(queued, &key), Frame::Drop);
        assert_eq!(w.filter(fresh, &delta), Frame::Drop);
        assert_eq!(w.filter(fresh, &key), Frame::Send);
        assert_eq!(w.filter(fresh, &delta), Frame::Send);
        delta.display = 1;
        assert_eq!(w.filter(fresh, &delta), Frame::Drop);
        for _ in 0..KEY_RETRY_LIMIT {
            advance(RESET_DELAY).await;
            assert_eq!(w.filter(Instant::now(), &delta), Frame::Refresh);
            assert_eq!(w.filter(Instant::now(), &delta), Frame::Drop);
        }
        advance(RESET_DELAY).await;
        assert_eq!(w.filter(Instant::now(), &delta), Frame::Drop);
        delta.display = 0;
        assert_eq!(w.filter(Instant::now(), &delta), Frame::Send);
        advance(SLOW_KEY_RETRY).await;
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Wait);
        delta.display = 1;
        assert_eq!(w.filter(fresh, &delta), Frame::Drop);
        assert_eq!(w.filter(Instant::now(), &delta), Frame::Refresh);
        key.display = 1;
        assert_eq!(w.filter(Instant::now(), &key), Frame::Send);
        assert_eq!(w.filter(Instant::now(), &delta), Frame::Send);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_defers_to_watchdog_but_live_control_cannot_extend_retries_forever() {
        let mut w = full();
        let mut legacy = full();
        advance(Duration::from_secs(15)).await;
        assert_eq!(legacy.tick(false, Duration::ZERO, false), Action::Timeout);
        for _ in 0..MAX_RESET_SENDS {
            assert_eq!(w.tick(true, RESET_DELAY, false), Action::Wait);
            assert_eq!(w.tick(true, Duration::ZERO, false), Action::Reset(1));
            advance(RESET_DELAY).await;
        }
        assert_eq!(w.tick(true, RESET_DELAY, false), Action::Wait);
        assert_eq!(w.tick(true, Duration::ZERO, true), Action::Wait);
        advance(Duration::from_secs(1)).await;
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Wait);
        advance(RESET_DELAY).await;
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn resuming_without_credits_has_a_cooldown_and_a_budget() {
        let mut w = full();
        advance(RESET_DELAY).await;
        for epoch in 1..=u64::from(MAX_UNPRODUCTIVE_RESETS) {
            assert_eq!(w.tick(true, Duration::ZERO, false), Action::Reset(epoch));
            assert!(!w.resume(epoch - 1));
            assert!(w.resume(epoch));
            w.sent(0);
            w.sent(1);
            advance(RESET_DELAY).await;
            assert_eq!(w.tick(true, Duration::ZERO, false), Action::Wait);
            advance(RESET_COOLDOWN - RESET_DELAY).await;
        }
        assert_eq!(w.tick(true, Duration::ZERO, false), Action::Timeout);
        assert_eq!(w.received(), Some(1));
        w.sent(0);
        advance(RESET_DELAY).await;
        assert_eq!(
            w.tick(true, Duration::ZERO, false),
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
