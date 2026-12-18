use base::message_proto::TogglePrivacyMode;
use hbb_common::tokio::time::{sleep_until, Duration, Instant};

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
    request: Option<Request>,
}

impl State {
    pub(super) fn sent(&mut self, toggle: &TogglePrivacyMode) {
        self.request = (toggle.on && toggle.request_id != 0).then(|| Request {
            toggle: toggle.clone(),
            sent_at: Instant::now(),
            retries: 0,
            due: None,
        });
    }

    pub(super) fn cancel(&mut self) {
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
        if !self.matching(request_id) {
            return false;
        }
        let Some(request) = &mut self.request else {
            return false;
        };
        if request.toggle.impl_key != impl_key
            || request.retries == DELAYS.len()
            || request.sent_at.elapsed() >= ATTEMPT_TIMEOUT
        {
            return false;
        }
        // Duplicate failures are handled by the same timer, not a new attempt.
        request.due = Some(request.sent_at + DELAYS[request.retries]);
        true
    }

    pub(super) async fn due(&self) {
        match self.request.as_ref().and_then(|r| r.due) {
            Some(deadline) => sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn take(&mut self) -> Result<Option<TogglePrivacyMode>, String> {
        let Some(request) = self.request.as_mut() else {
            return Ok(None);
        };
        let now = Instant::now();
        if !request.due.is_some_and(|deadline| deadline <= now) {
            return Ok(None);
        }
        if now.duration_since(request.sent_at) >= ATTEMPT_TIMEOUT {
            let impl_key = std::mem::take(&mut request.toggle.impl_key);
            self.cancel();
            return Err(impl_key);
        }
        request.retries += 1;
        // Keep the ID matchable for the final attempt's terminal result.
        request.sent_at = now;
        request.due = None;
        Ok(Some(request.toggle.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;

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
            state.due().await;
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
