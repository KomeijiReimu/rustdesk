use super::{InvokeUiSession, Permission, Remote, Stream};
use base::message_proto::{
    back_notification::PrivacyModeState, option_message::BoolOption, Message, OptionMessage, PeerInfo,
    PrivacyStatus, TogglePrivacyMode,
};
use hbb_common::{
    get_version_number,
    tokio::time::{sleep_until, Duration, Instant},
};

const DELAYS: [Duration; 2] = [Duration::from_millis(400), Duration::from_secs(1)];
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

struct Request {
    toggle: TogglePrivacyMode,
    sent_at: Instant,
    retries: usize,
    due: Option<Instant>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) round: u32,
    pub(super) managed: bool,
    pub(super) permission_denied: bool,
    allow_inherited: bool,
    active_impl: Option<String>,
    legacy_restore: Option<TogglePrivacyMode>,
    request: Option<Request>,
    waiting: bool,
}

impl State {
    pub(super) fn sent(&mut self, toggle: &TogglePrivacyMode) {
        self.allow_inherited = false;
        self.legacy_restore = None;
        self.waiting = toggle.request_id != 0;
        self.request = self.waiting.then(|| Request {
            toggle: toggle.clone(),
            sent_at: Instant::now(),
            retries: 0,
            due: None,
        });
    }

    pub(super) fn cancel(&mut self) {
        self.allow_inherited = false;
        self.legacy_restore = None;
        self.waiting = false;
        self.request = None;
    }

    // A queued retry has already consumed the peer's failure. An in-flight
    // request still needs to surface its result, but must not retry after revoke.
    pub(super) fn stop_retries(&mut self) -> Option<String> {
        let request = self.request.as_mut()?;
        request.retries = DELAYS.len();
        request.due?;
        self.request.take().map(|r| r.toggle.impl_key)
    }

    pub(super) fn matching(&self, id: u64) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| request.toggle.request_id == id)
    }

    pub(super) fn retry(&mut self, impl_key: &str, request_id: u64) -> bool {
        if self.managed || !self.waiting || !self.matching(request_id) {
            return false;
        }
        let Some(request) = &mut self.request else {
            return false;
        };
        if !request.toggle.on
            || request.toggle.impl_key != impl_key
            || request.retries == DELAYS.len()
            || request.sent_at.elapsed() >= ATTEMPT_TIMEOUT
        {
            return false;
        }
        // Duplicate failures are handled by the same timer, not a new attempt.
        request.due = Some(request.sent_at + DELAYS[request.retries]);
        true
    }

    pub(super) async fn due(&self, first_frame: bool) {
        // Old peers still restore after frame one, but never hold up its decoder.
        if first_frame && self.legacy_restore.is_some() {
            return;
        }
        match self.request.as_ref().filter(|_| self.waiting) {
            Some(r) => sleep_until(r.due.unwrap_or(r.sent_at + ATTEMPT_TIMEOUT)).await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn take(&mut self) -> Result<Option<TogglePrivacyMode>, String> {
        let Some(request) = self.request.as_mut() else {
            return Ok(None);
        };
        let now = Instant::now();
        if !self.waiting {
            return Ok(None);
        }
        if now.duration_since(request.sent_at) >= ATTEMPT_TIMEOUT {
            // A late acknowledgement can still resolve an unconfirmed in-flight request.
            self.waiting = false;
            let impl_key = request.toggle.impl_key.clone();
            if request.due.is_some() {
                self.cancel();
            }
            return Err(impl_key);
        }
        if !request.due.is_some_and(|deadline| deadline <= now) {
            return Ok(None);
        }
        request.retries += 1;
        // Keep the ID matchable for the final attempt's terminal result.
        request.sent_at = now;
        request.due = None;
        Ok(Some(request.toggle.clone()))
    }

    fn accept(&mut self, status: &PrivacyStatus) -> bool {
        if !self.managed {
            return false;
        }
        if status.request_id == 0 {
            // Older hosts sent untagged stops. A reason-bearing exit belongs
            // to a particular request and cannot supersede a manual switch.
            if !status.reason.is_empty() && (!self.allow_inherited || self.request.is_some()) {
                return false;
            }
            if !self.allow_inherited && !matches!(status.state.as_str(), "stopping" | "off") {
                return false;
            }
        } else if !self.matching(status.request_id) {
            return false;
        }
        if status.state == "off" {
            self.cancel();
        } else {
            self.waiting = matches!(status.state.as_str(), "starting" | "stopping" | "retrying");
            if let Some(request) = &mut self.request {
                request.sent_at = Instant::now();
            }
        }
        true
    }
}

fn privacy_message(toggle: TogglePrivacyMode, legacy: bool) -> Message {
    let mut message = Message::new();
    if legacy {
        let value = if toggle.on {
            BoolOption::Yes
        } else {
            BoolOption::No
        };
        message.mut_misc().set_option(OptionMessage {
            privacy_mode: value.into(),
            ..Default::default()
        });
    } else {
        message.mut_misc().set_toggle_privacy_mode(toggle);
    }
    message
}

fn local_status(state: &str, impl_key: String, on: bool) -> PrivacyStatus {
    PrivacyStatus {
        state: state.into(),
        impl_key,
        on,
        ..Default::default()
    }
}

fn stale_legacy_open(state: PrivacyModeState, requested: &str, reply: &str, peer: &PeerInfo) -> bool {
    use PrivacyModeState::*;
    if requested.is_empty()
        || reply.is_empty()
        || requested == reply
        || get_version_number(&peer.version) < get_version_number("1.2.4")
    {
        return false;
    }
    match state {
        // 1.5.5-12 echoes the requested key on failure, but reports the actual
        // implementation on success. An unadvertised request can legitimately fall back.
        PrvOnFailed | PrvOnFailedDenied | PrvNotSupported => true,
        PrvOnSucceeded => {
            let Ok(extra) = serde_json::from_str::<serde_json::Value>(&peer.platform_additions) else {
                return false;
            };
            extra["supported_privacy_mode_impl"].as_array().is_some_and(|modes| {
                let advertised = |key: &str| modes.iter().any(|m| m[0].as_str() == Some(key));
                advertised(requested) && advertised(reply)
            })
        }
        _ => false,
    }
}

impl<T: InvokeUiSession> Remote<T> {
    fn current_privacy_round(&self) -> bool {
        !self.sent_close_reason
            && !self
                .handler
                .connection_round_state
                .lock()
                .unwrap()
                .is_round_gt(self.privacy_retry.round)
            && self.handler.sender.read().unwrap().is_some()
    }

    fn suppress_privacy_restore(&self) {
        // Initial permission denials precede PeerInfo; only a live session can be revoked.
        if self.is_connected && self.handler.is_default() && self.current_privacy_round() {
            self.handler.lc.write().unwrap().privacy_restore_suppressed = true;
        }
    }

    pub(super) fn privacy_permission_denied(&mut self, permission: Option<Permission>) {
        let revoked = match permission {
            Some(Permission::Keyboard) => *self.handler.server_keyboard_enabled.read().unwrap(),
            Some(Permission::PrivacyMode) => !self.privacy_retry.permission_denied,
            _ => return,
        };
        if revoked {
            self.suppress_privacy_restore();
        }
        self.stop_privacy_retries();
    }

    fn publish_pending(&mut self, state: &str, target: String) {
        // A requested switch is not evidence that the old cover was replaced.
        let active = self.privacy_retry.active_impl.as_ref();
        let status = local_status(state, active.cloned().unwrap_or(target), active.is_some());
        self.publish_privacy(status, false);
    }

    fn publish_privacy(&mut self, status: PrivacyStatus, _activated: bool) {
        if !self.current_privacy_round() {
            return;
        }
        self.privacy_retry.active_impl = status.on.then(|| status.impl_key.clone());
        self.handler.lc.write().unwrap().privacy_on = status.on;
        self.handler.privacy_status(&status);
        #[cfg(feature = "flutter")]
        if (!status.on || _activated) && self.privacy_screen.mode_change(&status.impl_key, status.on) {
            return self.handler.update_privacy_mode_with_image();
        }
        self.handler.update_privacy_mode();
    }

    pub(super) fn begin_privacy(&mut self) {
        if !self.current_privacy_round() {
            return;
        }
        let login = crate::client::PRIVACY_LOGIN.try_with(|slot| slot.borrow().clone()).ok().flatten();
        let inherited = self.handler.lc.read().unwrap().peer_info.as_ref()
            .map(|pi| pi.inherited_privacy_impl.clone())
            .unwrap_or_default();
        let managed = self.privacy_retry.managed;
        if let Some(toggle) = login.as_ref().filter(|_| managed) {
            self.privacy_retry.sent(toggle);
            self.privacy_retry.allow_inherited = true;
            // An opt-out is a capability advertisement, not a request to turn privacy off.
            self.privacy_retry.waiting = toggle.on && inherited.is_empty();
        }
        if !inherited.is_empty() {
            let state = if managed { "unknown" } else { "legacy" };
            self.publish_privacy(local_status(state, inherited, true), !managed);
        } else if let Some(toggle) = login.filter(|t| t.on) {
            if !managed && self.defer_privacy_restore {
                self.publish_privacy(local_status("deferred", toggle.impl_key, false), false);
            } else if !managed
                && toggle.impl_key == crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                && !self.peer_info.is_support_virtual_display()
            {
                self.publish_privacy(local_status("unsupported", toggle.impl_key, false), false);
            } else {
                self.publish_privacy(local_status("starting", toggle.impl_key.clone(), false), false);
                if !managed {
                    self.privacy_retry.legacy_restore = Some(toggle);
                }
            }
        } else {
            self.publish_privacy(local_status("off", String::new(), false), false);
        }
    }

    #[allow(unused_mut)]
    pub(super) async fn send_privacy_request(
        &mut self,
        peer: &mut Stream,
        mut toggle: TogglePrivacyMode,
        manual: bool,
    ) {
        if !self.is_connected || !self.handler.is_default() || !self.current_privacy_round() {
            return;
        }
        if toggle.on
            && (self.privacy_retry.permission_denied
                || !*self.handler.server_keyboard_enabled.read().unwrap()
                || self.handler.lc.read().unwrap().view_only.v)
        {
            self.privacy_retry.cancel();
            self.publish_privacy(local_status("denied", toggle.impl_key, false), false);
            return;
        }
        if manual && toggle.on {
            self.handler.lc.write().unwrap().privacy_restore_suppressed = false;
        }
        #[cfg(feature = "flutter")]
        {
            toggle.image_pending = toggle.on
                && self.handler.privacy_image_pending(&self.handler.lc.read().unwrap(), &toggle.impl_key);
            self.privacy_screen.mode_change("", false);
        }
        self.privacy_retry.sent(&toggle);
        let state = if toggle.on { "starting" } else { "stopping" };
        self.publish_pending(state, toggle.impl_key.clone());
        self.write_privacy(peer, toggle).await;
    }

    async fn write_privacy(&mut self, peer: &mut Stream, toggle: TogglePrivacyMode) {
        let legacy = !self.privacy_retry.managed
            && self.handler.lc.read().unwrap().version < get_version_number("1.2.4");
        let message = privacy_message(toggle, legacy);
        if let Err(error) = peer.send(&message).await {
            hbb_common::throttled_log!(Duration::from_secs(5), warn, "Privacy request failed: {}", error);
            if let Some(request) = self.privacy_retry.request.take() {
                self.publish_pending("failed", request.toggle.impl_key);
            }
        }
    }

    pub(super) fn receive_privacy_status(&mut self, mut status: PrivacyStatus) {
        // accept() consumes the request on off. A capability-only login and an
        // acknowledgement of our own off are not local exits by the host.
        let remote_stop = (status.state == "stopping" || (status.state == "off" && !status.on))
            && (self.privacy_retry.request.as_ref().is_some_and(|r| r.toggle.on)
                || ((status.request_id == 0 || self.privacy_retry.allow_inherited)
                    && self.privacy_retry.active_impl.is_some()));
        if !self.is_connected || !self.handler.is_default() || !self.privacy_retry.accept(&status) {
            return;
        }
        // Terminal repair loss, like PrvOffUnknown, is not a decision to
        // disable restore. Older reasonless stops keep their existing behavior.
        if remote_stop && !(status.state == "off" && status.reason == "lost") {
            self.suppress_privacy_restore();
        }
        if !remote_stop || status.state != "off" || status.on
            || !matches!(status.reason.as_str(), "local" | "revoked" | "lost") {
            status.reason.clear();
        }
        match status.state.as_str() {
            "active" if !status.on || !status.screen || !status.input => {
                status.state = if status.screen || status.input {
                    "partial"
                } else {
                    "unknown"
                }.into();
            }
            "starting" | "deferred" | "login" | "retrying" | "active" | "image_failed"
            | "unsupported" | "denied" | "failed" | "off" | "unknown" | "partial" | "stopping" => {}
            _ => status.state = "unknown".into(),
        }
        let activated = status.on && matches!(status.state.as_str(), "active" | "partial" | "image_failed");
        self.publish_privacy(status, activated);
    }

    fn can_retry_privacy_mode(&self) -> bool {
        #[cfg(all(target_os = "android", feature = "flutter"))]
        return self.is_connected
            && !self.privacy_retry.managed
            && self.peer_info.platform == "Windows"
            && self.current_privacy_round()
            && !self.receiver.is_closed()
            && *self.handler.server_keyboard_enabled.read().unwrap()
            && !self.handler.lc.read().unwrap().view_only.v
            && self.handler.recovery.as_ref().is_some_and(|r| r.can_retry());
        #[cfg(not(all(target_os = "android", feature = "flutter")))]
        false
    }

    pub(super) fn stop_privacy_retries(&mut self) {
        let queued = self.privacy_retry.legacy_restore.take().map(|t| t.impl_key);
        if let Some(key) = queued.or_else(|| self.privacy_retry.stop_retries()) {
            self.publish_privacy(local_status("denied", key, false), false);
        }
    }

    pub(super) async fn privacy_timer(&mut self, peer: &mut Stream) {
        if let Some(toggle) = self.privacy_retry.legacy_restore.take() {
            self.send_privacy_request(peer, toggle, false).await;
            return;
        }
        match self.privacy_retry.take() {
            Ok(Some(toggle)) if self.can_retry_privacy_mode() => self.write_privacy(peer, toggle).await,
            Ok(Some(toggle)) => {
                self.privacy_retry.cancel();
                self.publish_privacy(local_status("denied", toggle.impl_key, false), false);
            }
            Err(key) => self.publish_pending("unknown", key),
            Ok(None) => {}
        }
    }

    pub(super) fn legacy_privacy_status(&mut self, state: PrivacyModeState, mut key: String, id: u64) {
        use PrivacyModeState::*;
        if !self.is_connected
            || !self.handler.is_default()
            || (id != 0 && !self.privacy_retry.matching(id))
        {
            return;
        }
        if self.privacy_retry.managed && !matches!(state, PrvOffByPeer | PrvOffUnknown) {
            return;
        }
        if state == PrvOffByPeer {
            self.suppress_privacy_restore();
        }
        // Old hosts only echo the ID on retryable failure. Ignore acknowledgements
        // for the opposite direction while the latest switch is in flight.
        let opening = self.privacy_retry.request.as_ref().filter(|r| r.toggle.on);
        match state {
            PrvOnSucceeded | PrvOnFailed | PrvOnFailedDenied | PrvOnFailedPlugin
                if opening.is_none() => return,
            PrvOffSucceeded | PrvOffFailed if opening.is_some() => return,
            _ => {}
        }
        if let Some(request) = opening.filter(|_| id == 0) {
            let lc = self.handler.lc.read().unwrap();
            if lc.peer_info.as_ref().is_some_and(|peer| {
                stale_legacy_open(state, &request.toggle.impl_key, &key, peer)
            }) {
                return;
            }
        }
        if state == PrvOnFailed && self.can_retry_privacy_mode() && self.privacy_retry.retry(&key, id) {
            self.publish_privacy(local_status("retrying", key, false), false);
            return;
        }
        let (name, on) = match state {
            PrvOnSucceeded => ("legacy", true),
            PrvNotSupported => ("unsupported", false),
            PrvOnFailedDenied => ("denied", false),
            PrvOnFailedPlugin | PrvOnFailed => ("failed", false),
            PrvOffFailed => ("failed", true),
            PrvOffSucceeded | PrvOffByPeer | PrvOffUnknown => ("off", false),
            _ => ("unknown", false),
        };
        if state == PrvOffFailed {
            key = self.privacy_retry.active_impl.clone().unwrap_or(key);
        }
        if on && key.is_empty() {
            key = crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_MAG.into();
        }
        self.privacy_retry.cancel();
        self.publish_privacy(local_status(name, key, on), state == PrvOnSucceeded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;

    #[test]
    fn legacy_open_rejects_the_previous_explicit_mode_but_allows_fallback() {
        use PrivacyModeState::*;
        let mut peer = PeerInfo {
            version: "1.5.5".into(),
            platform_additions: r#"{"supported_privacy_mode_impl":[["mag",""],["vd",""]]}"#.into(),
            ..Default::default()
        };
        for state in [PrvOnSucceeded, PrvOnFailed, PrvOnFailedDenied, PrvNotSupported] {
            assert!(stale_legacy_open(state, "vd", "mag", &peer));
            assert!(!stale_legacy_open(state, "vd", "vd", &peer));
            assert!(!stale_legacy_open(state, "", "mag", &peer));
            assert!(!stale_legacy_open(state, "vd", "", &peer));
        }
        assert!(!stale_legacy_open(PrvOffByPeer, "vd", "mag", &peer));
        assert!(!stale_legacy_open(PrvOnSucceeded, "unsupported", "mag", &peer));
        peer.platform_additions.clear();
        assert!(!stale_legacy_open(PrvOnSucceeded, "vd", "mag", &peer));
        peer.version = "1.2.3".into();
        assert!(!stale_legacy_open(PrvOnFailed, "vd", "mag", &peer));
    }

    #[test]
    fn legacy_wire_format_uses_explicit_on_and_off() {
        for (on, expected) in [(true, BoolOption::Yes), (false, BoolOption::No)] {
            let request = TogglePrivacyMode { on, request_id: 17, ..Default::default() };
            let old = privacy_message(request.clone(), true);
            assert_eq!(old.misc().option().privacy_mode.enum_value(), Ok(expected));
            let new = privacy_message(request.clone(), false);
            assert_eq!(new.misc().toggle_privacy_mode(), &request);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_exit_is_terminal_only_for_its_own_request() {
        let mut state = State { managed: true, ..Default::default() };
        state.sent(&TogglePrivacyMode { request_id: 2, on: true, ..Default::default() });
        let mut exit = PrivacyStatus { state: "off".into(), reason: "local".into(), ..Default::default() };
        assert!(!state.accept(&exit));
        exit.request_id = 1;
        assert!(!state.accept(&exit));
        exit.request_id = 2;
        assert!(state.accept(&exit));
        assert!(!state.accept(&PrivacyStatus { request_id: 2, state: "active".into(), ..Default::default() }));
    }

    #[tokio::test(start_paused = true)]
    async fn host_managed_status_survives_timeout_but_not_replacement_or_revocation() {
        let mut state = State { managed: true, ..Default::default() };
        let mut request = TogglePrivacyMode { request_id: 1, on: true, ..Default::default() };
        state.sent(&request);
        state.allow_inherited = true;
        let mut status = local_status("active", "mag".into(), true);
        assert!(state.accept(&status));
        tokio::time::advance(ATTEMPT_TIMEOUT).await;
        assert_eq!(state.take(), Ok(None));
        request.request_id = 2;
        state.sent(&request);
        assert!(!state.retry("", 2));
        assert!(!state.accept(&status));
        status.request_id = 1;
        assert!(!state.accept(&status));
        state.due(true).await;
        assert_eq!(state.take(), Err(String::new()));
        status.request_id = 2;
        assert!(state.accept(&status));
        assert!(state.accept(&local_status("off", String::new(), false)));
        assert!(!state.accept(&status));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_from_each_attempt_without_resetting_the_budget() {
        let mut state = State::default();
        let toggle = TogglePrivacyMode {
            on: true,
            image_pending: true,
            request_id: 7,
            ..Default::default()
        };
        state.sent(&toggle);
        assert!(!state.retry("other", 7));
        assert!(!state.retry("", 0));
        for delay in [400, 1000] {
            let start = Instant::now();
            tokio::time::advance(Duration::from_millis(100)).await;
            assert!(state.retry("", 7));
            assert!(state.retry("", 7));
            assert_eq!(state.take(), Ok(None));
            state.due(true).await;
            assert_eq!(start.elapsed(), Duration::from_millis(delay));
            assert_eq!(state.take().unwrap().as_ref(), Some(&toggle));
            assert_eq!(state.take(), Ok(None));
        }
        assert!(state.matching(7));
        assert!(!state.retry("", 7));
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_result_off_and_expiry_stop_retries() {
        let mut state = State::default();
        let mut toggle = TogglePrivacyMode {
            impl_key: "mag".into(),
            on: true,
            ..Default::default()
        };
        state.sent(&toggle);
        assert!(!state.retry("mag", 0));
        toggle.request_id = 1;
        state.sent(&toggle);
        assert!(state.retry("mag", 1));
        toggle.request_id = 2;
        state.sent(&toggle);
        assert!(!state.matching(1));
        assert!(!state.retry("mag", 1));
        assert!(state.retry("mag", 2));
        state.cancel();
        assert!(!state.retry("mag", 2));
        state.sent(&toggle);
        assert!(state.retry("mag", 2));
        state.sent(&TogglePrivacyMode::default());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(state.take(), Ok(None));
        state.sent(&toggle);
        tokio::time::advance(ATTEMPT_TIMEOUT).await;
        assert!(state.matching(2));
        assert!(!state.retry("mag", 2));
        assert_eq!(state.take(), Err("mag".into()));
        assert_eq!(state.take(), Ok(None));
        state.sent(&toggle);
        assert!(state.retry("mag", 2));
        tokio::time::advance(ATTEMPT_TIMEOUT).await;
        assert_eq!(state.take(), Err("mag".into()));
        assert!(!state.matching(2));
        assert_eq!(state.take(), Ok(None));

        state.sent(&toggle);
        assert_eq!(state.stop_retries(), None);
        assert!(state.matching(2));
        assert!(!state.retry("mag", 2));
        state.sent(&toggle);
        assert!(state.retry("mag", 2));
        assert_eq!(state.stop_retries().as_deref(), Some("mag"));
        assert_eq!(state.stop_retries(), None);
        assert!(!state.matching(2));
    }
}
