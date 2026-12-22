//! One recovery budget per interruption, not one per transport connection.
use crate::lan_route::live::{Link, Status};
use std::time::{Duration, Instant};

#[cfg(feature = "flutter")]
mod driver;
#[cfg(feature = "flutter")]
pub(crate) use driver::Controller;

const BUDGET: Duration = Duration::from_secs(30);
const ANDROID_RECOVERY: Duration = Duration::from_secs(120);
pub(super) const RENDEZVOUS_DIAL_MS: u64 = 8_000;
const TRANSPORT_LIMIT: Duration = Duration::from_millis(hbb_common::config::CONNECT_TIMEOUT);
const REFRESH: Duration = Duration::from_secs(3);
const NO_IMAGE: Duration = Duration::from_secs(10);
const VIDEO_NOTICE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Connecting,
    Auth,
    Image,
    Ready,
    Waiting,
    Paused,
    Failed,
    Legacy,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Auth => "auth",
            Self::Image => "image",
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Failed => "failed",
            Self::Legacy => "legacy",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Auto,
    Retry,
    Relay,
    Cancel,
    Frame,
    Sync,
    Close,
    Changed,
}

#[derive(Default)]
struct AndroidRecovery {
    established: bool,
    route: Option<&'static str>,
    expedited_round: Option<u32>,
}

#[derive(Default)]
struct LiveRound {
    link: Option<Link>,
    state: &'static str,
    video_until: Option<Instant>,
    #[cfg(any(target_os = "android", test))]
    last_network: Option<Instant>,
}

struct State {
    android: Option<AndroidRecovery>,
    round: u32,
    phase: Phase,
    since: Instant,
    last_tick: Option<Instant>,
    attempt: u32,
    delay: u64,
    deadline: Option<Instant>,
    reason: &'static str,
    relay: bool,
    // A retry may need relay without the user having pinned it.
    pinned_relay: bool,
    live: LiveRound,
    forced_relay: bool,
    allow_lan: bool,
    refreshed: bool,
    restarting: bool,
}

impl State {
    fn new(relay: bool) -> Self {
        Self {
            android: None,
            round: 0,
            phase: Phase::Connecting,
            since: Instant::now(),
            last_tick: None,
            attempt: 0,
            delay: 0,
            deadline: None,
            reason: "",
            relay,
            pinned_relay: relay,
            live: LiveRound::default(),
            forced_relay: false,
            allow_lan: true,
            refreshed: false,
            restarting: false,
        }
    }

    fn accepts_live(&self, round: u32) -> bool {
        round != 0 && round == self.round && self.phase == Phase::Ready && !self.forced_relay
    }

    fn observe_link(&mut self, status: Option<Status>, now: Instant) -> bool {
        let previous = (self.pinned_relay, self.live.state);
        if let Some(status) = status {
            if self.pinned_relay != status.pinned {
                self.pinned_relay = status.pinned;
                self.relay = status.pinned;
            }
        }
        let route = status.map_or("", |s| s.state);
        self.live.state = match route {
            "" | "unstable" if self.live.video_until.is_some_and(|end| now < end) => "video",
            _ => route,
        };
        previous != (self.pinned_relay, self.live.state)
    }

    fn refresh_link(&mut self, now: Instant) -> bool {
        self.observe_link(self.live.link.as_ref().map(Link::status), now)
    }

    fn end_live(&mut self) {
        // Catch a confirmed selection even if the stream ended between status ticks.
        self.refresh_link(Instant::now());
        self.live = LiveRound::default();
    }

    #[cfg(any(target_os = "android", test))]
    fn network_changed(&mut self, now: Instant) -> bool {
        if !self.accepts_live(self.round)
            || self.android.is_none()
            || self
                .live
                .last_network
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(2))
        {
            return false;
        }
        self.live.last_network = Some(now);
        true
    }

    fn accepts(&self, action: Action, round: u32) -> bool {
        if round != self.round && round != 0 {
            return false;
        }
        match action {
            Action::Frame => round != 0 && self.phase == Phase::Image,
            Action::Retry | Action::Relay | Action::Auto | Action::Cancel => {
                round != 0 || self.round == 1
            }
            _ => true,
        }
    }

    fn transition(&mut self, phase: Phase, now: Instant) {
        if self.phase == Phase::Auth {
            if let Some(end) = self.deadline.as_mut() {
                *end += now.duration_since(self.since);
            }
        }
        self.phase = phase;
        self.since = now;
        self.refreshed = false;
        if matches!(
            phase,
            Phase::Ready | Phase::Legacy | Phase::Paused | Phase::Failed
        ) {
            self.deadline = None;
        }
        if phase == Phase::Ready {
            if let Some(android) = &mut self.android {
                android.established = true;
                android.expedited_round = None;
            }
            self.reason = "";
            self.restarting = false;
            self.delay = 0;
        }
    }

    fn budget(&self) -> Duration {
        if self.android.as_ref().is_some_and(|a| a.established) {
            ANDROID_RECOVERY
        } else {
            BUDGET
        }
    }

    #[cfg(any(target_os = "android", test))]
    fn transport_connected(&mut self, round: u32, route: &'static str) -> bool {
        if self.round != round || self.phase != Phase::Connecting {
            return false;
        }
        let Some(android) = &mut self.android else {
            return false;
        };
        android.route = Some(route);
        true
    }

    // A validated default network can advance one existing backoff. It must
    // never cancel a transport, submit a login or replenish the interruption.
    #[cfg(any(target_os = "android", test))]
    fn network_restored(&mut self, now: Instant) -> bool {
        let Some(android) = &mut self.android else {
            return false;
        };
        if self.restarting
            || self.round == 0
            || android.expedited_round.is_some()
            || !self.deadline.is_some_and(|end| now < end)
        {
            return false;
        }
        match self.phase {
            Phase::Waiting if matches!(self.reason, "network" | "timeout") => {}
            Phase::Connecting if android.route.is_none() => {}
            _ => return false,
        }
        android.expedited_round = Some(self.round);
        true
    }

    fn waiting_delay(&self) -> Duration {
        let delay = Duration::from_secs(self.delay);
        if let Some(android) = &self.android {
            if android.expedited_round == Some(self.round)
                && matches!(self.reason, "network" | "timeout")
            {
                return delay.min(Duration::from_secs(1));
            }
        }
        delay
    }

    fn begin(&mut self, round: u32, manual: Option<Action>, restarting: bool, now: Instant) {
        self.round = round;
        self.last_tick = None;
        self.restarting = restarting;
        self.allow_lan = round == 1 || manual == Some(Action::Auto);
        self.transition(Phase::Connecting, now);
        if let Some(android) = &mut self.android {
            android.route = None;
            if manual.is_some() {
                android.expedited_round = None;
            }
        }
        if let Some(action) = manual {
            if matches!(action, Action::Auto | Action::Relay) {
                self.relay = action == Action::Relay;
                self.pinned_relay = self.relay;
            }
            self.reason = "";
            self.delay = 0;
            self.attempt = u32::from(!restarting);
            self.deadline = (!restarting).then_some(now + self.budget());
        }
    }

    fn interrupted(&mut self, reason: &'static str, try_relay: bool, now: Instant) {
        if self.deadline.is_none() {
            self.deadline = Some(now + self.budget());
            self.attempt = 0;
        }
        self.reason = reason;
        self.relay |= try_relay;
        self.attempt += 1;
        if self.phase != Phase::Ready {
            self.delay = (self.delay * 2).clamp(1, 8);
            // A shorter TCP dial must not turn a black hole into faster polling.
            let elapsed = now.duration_since(self.since);
            if self.phase == Phase::Connecting
                && self.android.as_ref().is_some_and(|a| a.route.is_none())
                && matches!(reason, "timeout" | "network")
                && elapsed >= Duration::from_millis(RENDEZVOUS_DIAL_MS)
            {
                self.delay += TRANSPORT_LIMIT.as_secs().saturating_sub(elapsed.as_secs());
            }
        }
        self.transition(Phase::Waiting, now);
    }

    fn wake_at(&self) -> Option<Instant> {
        // The restart flow owns connection attempts, not post-login rendering or
        // an interruption budget already started by the image watchdog.
        if self.restarting && self.phase == Phase::Connecting && self.deadline.is_none() {
            return None;
        }
        let next = match self.phase {
            // Before the peer loop starts an insecure-connection confirmation
            // has no heartbeat. In the loop, user deliberation never stops it.
            Phase::Auth => return self.last_tick.map(|tick| tick + BUDGET),
            Phase::Image => self.since + if self.refreshed { NO_IMAGE } else { REFRESH },
            Phase::Waiting if self.deadline.is_none() => return None,
            Phase::Waiting => self.since + self.waiting_delay(),
            Phase::Connecting if self.android.as_ref().is_some_and(|a| a.route.is_none()) => {
                self.since + TRANSPORT_LIMIT
            }
            Phase::Connecting => self.since + BUDGET,
            Phase::Ready => self.last_tick.unwrap_or(self.since) + BUDGET,
            _ => return self.deadline,
        };
        Some(self.deadline.map_or(next, |end| next.min(end)))
    }
}

// Only transport errors may bypass the normal error dialog. In particular a
// rendezvous refusal, a peer close reason or a failed identity check is final.
pub(super) fn transport_reason(error: &str) -> Option<&'static str> {
    let text = error.to_ascii_lowercase();
    if [
        "denied",
        "not allowed",
        "mismatch",
        "restricted",
        "rejected",
        "mitm",
        "identity",
        "handshake id",
        "incoming only",
        "key overuse",
    ]
    .iter()
    .any(|key| text.contains(key))
    {
        None
    } else if text == "remote desktop is offline" {
        Some("offline")
    } else if text.contains("timeout") || text.contains("timed out") || text.contains("deadline") {
        Some("timeout")
    } else if [
        "failed to connect via rendezvous server",
        "failed to connect to ",
        "failed to make direct connection",
        "connection reset",
        "connection refused",
        "connection aborted",
        "reset by the peer",
        "network is unreachable",
        "no route to host",
        "broken pipe",
        "unexpected eof",
        "early eof",
        "failed to lookup address",
        "failed to look up host",
        "failed to resolve",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Some("network")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_manual_relay_selection_pins_recovery() {
        let now = Instant::now();
        let mut s = State::new(true);
        s.begin(1, None, false, now);
        assert!(s.pinned_relay);
        s.begin(2, Some(Action::Auto), false, now);
        s.transition(Phase::Ready, now);
        s.interrupted("network", true, now);
        s.begin(3, None, false, now);
        s.transition(Phase::Ready, now);
        let mut status = Status::default();
        s.observe_link(Some(status), now);
        assert!(s.relay && !s.pinned_relay);
        status.pinned = true;
        assert!(s.observe_link(Some(status), now));
        s.end_live();
        s.interrupted("network", false, now);
        s.begin(4, None, false, now);
        assert!(s.relay && s.pinned_relay);
        s.transition(Phase::Ready, now);
        status.pinned = false;
        assert!(s.observe_link(Some(status), now));
        assert!(!s.relay && !s.pinned_relay);
    }

    #[test]
    fn live_actions_require_current_ready_round_and_network_hints_are_debounced() {
        let now = Instant::now();
        let mut s = State {
            android: Some(AndroidRecovery::default()),
            ..State::new(false)
        };
        s.begin(2, Some(Action::Relay), false, now);
        s.transition(Phase::Image, now);
        assert!(!s.accepts_live(2));
        assert!(!s.network_changed(now));
        assert_eq!(s.wake_at(), Some(now + REFRESH));
        s.transition(Phase::Ready, now);
        assert!(!s.accepts_live(0));
        assert!(!s.accepts_live(1));
        assert!(s.accepts_live(2));
        s.forced_relay = true;
        assert!(!s.accepts_live(2));
        assert!(!s.network_changed(now));
        s.forced_relay = false;
        assert!(s.network_changed(now));
        assert!(!s.network_changed(now + Duration::from_secs(1)));
        assert!(s.network_changed(now + Duration::from_secs(2)));
        assert!(s.pinned_relay);
        assert_eq!(s.wake_at(), Some(now + BUDGET));
        s.interrupted("network", false, now + REFRESH);
        assert!(!s.network_changed(now + REFRESH));
        assert_eq!(s.deadline, Some(now + REFRESH + ANDROID_RECOVERY));
    }

    #[test]
    fn video_notice_expires_without_masking_a_live_switch_or_leaking_to_next_round() {
        let now = Instant::now();
        let mut s = State::new(false);
        s.begin(1, None, false, now);
        s.transition(Phase::Ready, now);
        s.live.video_until = Some(now + VIDEO_NOTICE);
        assert!(s.refresh_link(now));
        assert_eq!(s.live.state, "video");
        let switching = Status {
            state: "switching",
            ..Default::default()
        };
        assert!(s.observe_link(Some(switching), now));
        assert_eq!(s.live.state, "switching");
        assert!(s.refresh_link(now + VIDEO_NOTICE));
        assert_eq!(s.live.state, "");
        s.live.video_until = Some(now + VIDEO_NOTICE * 2);
        s.end_live();
        s.begin(2, None, false, now + VIDEO_NOTICE);
        s.transition(Phase::Ready, now + VIDEO_NOTICE);
        assert!(!s.refresh_link(now + VIDEO_NOTICE));
        assert_eq!(s.live.state, "");
    }

    #[test]
    fn android_relay_survives_long_outage_without_restarting_the_budget() {
        let mut s = State {
            android: Some(AndroidRecovery::default()),
            ..State::new(false)
        };
        let start = Instant::now();
        s.begin(1, None, false, start);
        s.transition(Phase::Image, start);
        s.transition(Phase::Ready, start);
        s.interrupted("network", true, start);
        assert_eq!(s.wake_at(), Some(start));
        let mut now = start;
        for round in 2..=3 {
            s.begin(round, None, false, now);
            assert!(s.relay && !s.allow_lan);
            assert_eq!(s.wake_at(), Some(now + TRANSPORT_LIMIT));
            s.interrupted("timeout", false, now + Duration::from_millis(RENDEZVOUS_DIAL_MS));
            assert!(s.wake_at().unwrap() >= now + TRANSPORT_LIMIT);
            now = s.wake_at().unwrap();
        }
        assert!(now > start + BUDGET);
        let restored = now - Duration::from_secs(2);
        assert!(s.network_restored(restored));
        assert!(s.wake_at().unwrap() <= restored);
        s.begin(4, None, false, restored);
        assert!(s.relay && !s.allow_lan);
        assert!(!s.network_restored(restored));
        assert!(!s.transport_connected(3, "P2P"));
        assert!(s.transport_connected(4, "Relay"));
        assert_eq!(s.wake_at(), Some(restored + BUDGET));
        let end = start + ANDROID_RECOVERY;
        s.interrupted("network", false, restored + BUDGET);
        s.begin(5, None, false, end - REFRESH);
        assert_eq!(s.wake_at(), Some(end));
        assert!(!s.network_restored(end));
    }

    #[test]
    fn android_network_change_does_not_override_prompts_pause_or_manual_routing() {
        let mut s = State {
            android: Some(AndroidRecovery::default()),
            ..State::new(false)
        };
        let now = Instant::now();
        s.begin(1, None, false, now);
        assert!(!s.network_restored(now));
        s.interrupted("network", false, now);
        assert_eq!(s.deadline, Some(now + BUDGET));
        s.begin(2, Some(Action::Relay), false, now);
        s.transition(Phase::Auth, now);
        assert!(!s.network_restored(now));
        assert_eq!(s.wake_at(), None);
        s.transition(Phase::Image, now);
        assert!(!s.network_restored(now));
        assert_eq!(s.wake_at(), Some(now + REFRESH));
        s.transition(Phase::Paused, now);
        assert!(!s.network_restored(now));
        assert_eq!(s.wake_at(), None);
        s.begin(3, Some(Action::Retry), false, now);
        assert!(s.network_restored(now));
        assert_eq!(s.wake_at(), Some(now + TRANSPORT_LIMIT));
        s.interrupted("timeout", false, now + TRANSPORT_LIMIT);
        s.begin(4, None, false, now + TRANSPORT_LIMIT + Duration::from_secs(1));
        assert!(s.relay && !s.allow_lan);
        assert_eq!(s.wake_at(), Some(now + BUDGET));
        s.transition(Phase::Failed, now + BUDGET);
        assert!(!s.network_restored(now + BUDGET));
        assert_eq!(s.wake_at(), None);
    }

    #[test]
    fn backoff_and_image_wait_share_a_deadline_until_rendered() {
        let mut s = State::new(false);
        let start = Instant::now();
        let mut now = start;
        for (i, seconds) in [1, 2, 4, 8, 8, 7].into_iter().enumerate() {
            s.interrupted("network", false, now);
            assert_eq!(s.wake_at(), Some(now + Duration::from_secs(seconds)));
            now = s.wake_at().unwrap();
            s.begin(i as u32 + 2, None, false, now);
            assert!(!s.allow_lan);
            s.transition(Phase::Image, now);
            assert_eq!(s.wake_at(), Some((now + REFRESH).min(start + BUDGET)));
            s.refreshed = true;
            assert_eq!(s.wake_at(), Some((now + NO_IMAGE).min(start + BUDGET)));
        }
        assert_eq!(now, start + BUDGET);
    }

    #[test]
    fn restart_grace_does_not_suspend_render_or_recovery_timers() {
        let mut s = State::new(false);
        let now = Instant::now();
        s.begin(2, Some(Action::Retry), true, now);
        assert_eq!(s.wake_at(), None);
        s.transition(Phase::Image, now);
        assert_eq!(s.wake_at(), Some(now + REFRESH));
        s.refreshed = true;
        assert_eq!(s.wake_at(), Some(now + NO_IMAGE));
        let lost = now + NO_IMAGE;
        s.interrupted("no_image", false, lost);
        assert_eq!(s.wake_at(), Some(lost + Duration::from_secs(1)));
        s.begin(3, None, true, lost + Duration::from_secs(1));
        assert_eq!(s.wake_at(), Some(lost + BUDGET));
    }

    #[test]
    fn auth_pauses_and_only_current_image_ack_resets_the_budget() {
        let now = Instant::now();
        let mut s = State::new(false);
        s.begin(2, Some(Action::Relay), false, now);
        s.transition(Phase::Auth, now + REFRESH);
        assert_eq!(s.wake_at(), None);
        s.last_tick = Some(now + BUDGET);
        assert_eq!(s.wake_at(), Some(now + BUDGET * 2));
        assert!(!s.accepts(Action::Frame, 2));
        s.transition(Phase::Image, now + BUDGET + REFRESH);
        assert_eq!(s.deadline, Some(now + BUDGET * 2));
        assert!(!s.accepts(Action::Frame, 0));
        assert!(!s.accepts(Action::Frame, 1));
        assert!(s.accepts(Action::Frame, 2));
        s.transition(Phase::Ready, now + BUDGET + REFRESH);
        assert_eq!(s.deadline, None);
        assert!(!s.accepts(Action::Frame, 2));
        s.interrupted("network", false, now + BUDGET + REFRESH);
        assert_eq!(s.attempt, 1);
        assert_eq!(s.wake_at(), Some(now + BUDGET + REFRESH));
        s.transition(Phase::Paused, now + BUDGET + REFRESH);
        assert_eq!(s.wake_at(), None);
        s.begin(3, Some(Action::Retry), false, now + BUDGET + REFRESH);
        assert!(s.relay && !s.allow_lan);
        s.begin(4, Some(Action::Auto), false, now + BUDGET + REFRESH);
        assert!(!s.relay && s.allow_lan);
        s.transition(Phase::Ready, now + BUDGET + REFRESH);
        s.transition(Phase::Waiting, now + BUDGET + REFRESH);
        assert_eq!(
            s.wake_at(),
            None,
            "manual close must wait for the transport"
        );
        assert!(!s.accepts(Action::Frame, 4));
    }

    #[test]
    fn transport_errors_exclude_policy_and_authentication_failures() {
        assert_eq!(
            transport_reason("Remote desktop is offline"),
            Some("offline")
        );
        assert_eq!(transport_reason("deadline has elapsed"), Some("timeout"));
        assert_eq!(
            transport_reason("Failed to connect to relay server: Please try later"),
            Some("network")
        );
        assert_eq!(
            transport_reason("Failed to connect to 127.0.0.1:21117: os error 10061"),
            Some("network")
        );
        for error in [
            "Incoming only mode",
            "Key mismatch",
            "ID does not exist",
            "Failed to connect via relay server: Access denied: Please try later",
            "WebRTC handshake id mismatch (possible MITM)",
        ] {
            assert_eq!(transport_reason(error), None);
        }
    }
}
