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
    sync::{Arc, Mutex},
    time::Duration,
};

// Capture can resume without a receipt after its shared 3 s timeout. With
// recovery, switches have a separate allowance in the same ordered FIFO.
const MAX_QUEUED: usize = 16;
const PROBE_DELAY: Duration = Duration::from_millis(25);
const PROBE_INTERVAL: Duration = Duration::from_millis(500);
const RESET_DELAY: Duration = Duration::from_secs(3);
const RESET_COOLDOWN: Duration = Duration::from_secs(6);
const MAX_RESET_SENDS: u8 = 3;
const MAX_UNPRODUCTIVE_RESETS: u8 = 3;
const KEY_RETRY_LIMIT: u8 = 3;
const SLOW_KEY_RETRY: Duration = Duration::from_secs(15);

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Clean,
    Lost,
    Draining,
    Failed,
}

#[derive(Default)]
struct Queue {
    frames: usize,
    switches: usize,
    phase: Phase,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pop {
    Send,
    Discard,
    Refresh,
    Failed,
}

pub(super) struct Backlog {
    recovery: bool,
    inner: Mutex<Queue>,
}

impl Backlog {
    pub(super) fn new(recovery: bool) -> Self {
        Self {
            recovery,
            inner: Default::default(),
        }
    }

    pub(super) fn send(&self, tx: &super::Sender, msg: Arc<Message>) {
        // Serialize admission AND publication with the reset boundary. No
        // reservation may be published late by another display's capturer.
        let mut q = self.inner.lock().unwrap();
        let video = msg.has_video_frame();
        if q.phase == Phase::Failed || (video && q.phase != Phase::Clean) {
            return;
        }
        if (!self.recovery && q.frames + q.switches >= MAX_QUEUED)
            || (!video && q.switches >= MAX_QUEUED)
        {
            // A lost switch is not repairable by a decoder reset.
            q.phase = Phase::Failed;
            if self.recovery {
                hbb_common::throttled_log!(RESET_DELAY, warn, "Display switch FIFO exhausted");
            }
            return;
        }
        if video && q.frames >= MAX_QUEUED {
            q.phase = Phase::Lost;
            hbb_common::throttled_log!(RESET_DELAY, warn,
                "Video queue overflow; waiting for a decoder reset");
            return;
        }
        if tx.send((Instant::now(), msg)).is_err() {
            hbb_common::log::trace!("Video receiver closed");
        } else if video {
            q.frames += 1;
        } else {
            q.switches += 1;
        }
    }

    pub(super) fn take(&self, msg: &Message) -> Pop {
        let mut q = self.inner.lock().unwrap();
        let video = msg.has_video_frame();
        let count = if video { &mut q.frames } else { &mut q.switches };
        // recv() already removed this item, even if a producer hit the
        // limit between recv() and this lock acquisition.
        let Some(left) = count.checked_sub(1) else { return Pop::Failed };
        *count = left;
        match q.phase {
            Phase::Failed => Pop::Failed,
            Phase::Draining if video && left == 0 => {
                q.phase = Phase::Clean;
                Pop::Refresh
            }
            Phase::Lost | Phase::Draining if video => Pop::Discard,
            _ => Pop::Send,
        }
    }

    fn after_reset(&self) -> bool {
        let mut q = self.inner.lock().unwrap();
        if q.phase == Phase::Failed {
            return false;
        }
        // Keep the producer gate shut until the last stale frame actually
        // leaves the FIFO. Otherwise the requested key can itself overflow.
        q.phase = if q.frames == 0 { Phase::Clean } else { Phase::Draining };
        q.phase == Phase::Clean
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
    Overflow(Instant),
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

    // Observe drops even when the window is full (no recv) or a late
    // receipt arrives before the next timer tick. Only resume clears loss.
    pub(super) fn observe_queue(&mut self, queue: Option<&Backlog>) -> bool {
        let Some(queue) = queue.filter(|q| q.recovery) else { return true };
        match queue.inner.lock().unwrap().phase {
            Phase::Failed => return false,
            Phase::Lost => match self.state {
                State::Idle | State::One => self.state = State::Overflow(Instant::now()),
                State::Full(_, since) => self.state = State::Overflow(since),
                State::Overflow(_) | State::Recovering { .. } => {}
            },
            _ => {}
        }
        true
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
                State::Full(_, since) | State::Overflow(since) | State::Recovering { sent: since, .. } => {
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
            State::Full(_, since) | State::Overflow(since) if since.elapsed() >= RESET_DELAY => {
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
            State::Full(..) | State::Overflow(_) | State::Recovering { .. } => None,
        }
    }

    pub(super) fn credit(&mut self, queue: Option<&Backlog>) -> Option<usize> {
        if !self.observe_queue(queue) {
            return None;
        }
        self.received()
    }

    fn received(&mut self) -> Option<usize> {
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
        if self.inner.lan_backlog.as_ref().is_some_and(|q| !q.after_reset()) {
            return;
        }
        self.refresh_recovered_video();
    }

    pub(super) fn refresh_recovered_video(&self) {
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
        probe, Action, Arc, Backlog, Duration, Frame, Instant, Message, Misc, Pop, VideoFrame,
        Window, KEY_RETRY_LIMIT, MAX_QUEUED, MAX_RESET_SENDS, MAX_UNPRODUCTIVE_RESETS,
        RESET_COOLDOWN, RESET_DELAY, SLOW_KEY_RETRY,
    };
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, SwitchDisplay};
    use hbb_common::tokio::{
        self,
        sync::mpsc,
        time::{advance, timeout},
    };

    fn video() -> Arc<Message> {
        let mut msg = Message::new();
        msg.set_video_frame(VideoFrame::new());
        Arc::new(msg)
    }

    fn switch(display: i32) -> Arc<Message> {
        let mut misc = Misc::new();
        misc.set_switch_display(SwitchDisplay { display, ..Default::default() });
        let mut msg = Message::new();
        msg.set_misc(misc);
        Arc::new(msg)
    }

    #[test]
    fn legacy_overflow_and_switch_exhaustion_fail_closed() {
        for recovery in [false, true] {
            let queue = Backlog::new(recovery);
            let (tx, mut rx) = mpsc::unbounded_channel();
            for _ in 0..MAX_QUEUED {
                queue.send(&tx, if recovery { switch(0) } else { video() });
            }
            queue.send(&tx, switch(1));
            assert_eq!(rx.len(), MAX_QUEUED);
            assert_eq!(queue.take(&rx.try_recv().unwrap().1), Pop::Failed);
            assert!(!queue.after_reset());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn overflow_requires_resume_even_after_a_late_credit_and_drains_exactly_once() {
        let queue = Backlog::new(true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut w = full();
        for epoch in 1..=2 {
            for _ in 0..MAX_QUEUED {
                queue.send(&tx, video());
            }
            assert_eq!(rx.len(), MAX_QUEUED);
            queue.send(&tx, switch(1));
            let remaining = if epoch == 1 {
                // Full window: the late credit arrives before the timer or recv.
                queue.send(&tx, video());
                assert_eq!(w.credit(Some(&queue)), None);
                MAX_QUEUED
            } else {
                // A producer sees a full count after recv but before take.
                let popped = rx.try_recv().unwrap().1;
                queue.send(&tx, video());
                assert_eq!(queue.take(&popped), Pop::Discard);
                assert!(w.observe_queue(Some(&queue)));
                MAX_QUEUED - 1
            };
            queue.send(&tx, switch(2));
            assert_eq!(w.credit(Some(&queue)), None);
            assert!(!w.writable());
            assert_eq!(w.tick(true, Duration::ZERO, true), Action::Wait);
            advance(RESET_COOLDOWN).await;
            assert_eq!(w.tick(true, Duration::ZERO, false), Action::Reset(epoch));
            assert!(!w.resume(epoch - 1));
            assert_eq!(w.credit(Some(&queue)), None);
            assert!(w.resume(epoch));
            assert!(!queue.after_reset());
            for _ in 0..MAX_QUEUED {
                queue.send(&tx, video());
            }
            queue.send(&tx, switch(3));
            for _ in 1..remaining {
                assert_eq!(queue.take(&rx.try_recv().unwrap().1), Pop::Discard);
            }
            assert_eq!(queue.take(&rx.try_recv().unwrap().1), Pop::Refresh);
            for display in 1..=3 {
                let msg = rx.try_recv().unwrap().1;
                assert_eq!(queue.take(&msg), Pop::Send);
                assert_eq!(msg.misc().switch_display().display, display);
            }
            assert!(rx.is_empty());
        }
        queue.send(&tx, video());
        assert_eq!(queue.take(&rx.try_recv().unwrap().1), Pop::Send);
    }

    #[test]
    fn concurrent_capturers_cannot_consume_the_switch_allowance() {
        let queue = Backlog::new(true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..MAX_QUEUED {
                        queue.send(&tx, video());
                    }
                });
            }
            for display in 0..MAX_QUEUED {
                queue.send(&tx, switch(display as i32));
            }
        });
        assert_eq!(rx.len(), 2 * MAX_QUEUED);
        let mut display = 0;
        while let Ok((_, msg)) = rx.try_recv() {
            if msg.has_video_frame() {
                assert_eq!(queue.take(&msg), Pop::Discard);
            } else {
                assert_eq!(queue.take(&msg), Pop::Send);
                assert_eq!(msg.misc().switch_display().display, display);
                display += 1;
            }
        }
        assert_eq!(display as usize, MAX_QUEUED);
        assert!(queue.after_reset());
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
