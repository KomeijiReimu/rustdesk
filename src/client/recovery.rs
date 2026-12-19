//! One recovery budget per interruption, not one per transport connection.
use std::time::{Duration, Instant};

#[cfg(feature = "flutter")]
mod driver;
#[cfg(feature = "flutter")]
pub(crate) use driver::Controller;

const BUDGET: Duration = Duration::from_secs(30);
const REFRESH: Duration = Duration::from_secs(3);
const NO_IMAGE: Duration = Duration::from_secs(10);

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

struct State {
    round: u32,
    phase: Phase,
    since: Instant,
    last_tick: Option<Instant>,
    attempt: u32,
    delay: u64,
    deadline: Option<Instant>,
    reason: &'static str,
    relay: bool,
    forced_relay: bool,
    allow_lan: bool,
    refreshed: bool,
    restarting: bool,
}

impl State {
    fn new(relay: bool) -> Self {
        Self {
            round: 0,
            phase: Phase::Connecting,
            since: Instant::now(),
            last_tick: None,
            attempt: 0,
            delay: 0,
            deadline: None,
            reason: "",
            relay,
            forced_relay: false,
            allow_lan: true,
            refreshed: false,
            restarting: false,
        }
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
            self.reason = "";
            self.restarting = false;
            self.delay = 0;
        }
    }

    fn begin(&mut self, round: u32, manual: Option<Action>, restarting: bool, now: Instant) {
        self.round = round;
        self.last_tick = None;
        self.restarting = restarting;
        self.allow_lan = round == 1 || manual == Some(Action::Auto);
        self.transition(Phase::Connecting, now);
        if let Some(action) = manual {
            self.relay = match action {
                Action::Auto => false,
                Action::Relay => true,
                _ => self.relay,
            };
            self.reason = "";
            self.delay = 0;
            self.attempt = u32::from(!restarting);
            self.deadline = (!restarting).then_some(now + BUDGET);
        }
    }

    fn interrupted(&mut self, reason: &'static str, try_relay: bool, now: Instant) {
        if self.deadline.is_none() {
            self.deadline = Some(now + BUDGET);
            self.attempt = 0;
        }
        self.reason = reason;
        self.relay |= try_relay;
        self.attempt += 1;
        if self.phase != Phase::Ready {
            self.delay = (self.delay * 2).clamp(1, 8);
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
            Phase::Waiting => self.since + Duration::from_secs(self.delay),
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
